// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_

#include <assert.h>
#include <lib/page/size.h>
#include <lib/user_copy/user_ptr.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/errors.h>
#include <zircon/syscalls-next.h>
#include <zircon/types.h>

#include <fbl/array.h>
#include <fbl/canary.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/macros.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <kernel/range_check.h>
#include <ktl/type_traits.h>
#include <vm/page_source.h>
#include <vm/pmm.h>
#include <vm/stream_size_manager.h>
#include <vm/vm.h>
#include <vm/vm_aspace.h>
#include <vm/vm_cow_pages.h>
#include <vm/vm_object.h>

class VmObjectPaged;
extern "C" const VmCowPages* cpp_vm_object_paged_cow_pages(const VmObjectPaged* vmo);
extern "C" bool cpp_vm_object_paged_get_cow_range(const VmObjectPaged* vmo, uint64_t offset,
                                                  uint64_t len,
                                                  ffi::Uninitialized<VmCowRange>* out);
extern "C" void cpp_vm_object_paged_free(VmObjectPaged* vmo);

// the main VM object type, based on a copy-on-write set of pages.
class VmObjectPaged final : private VmObject {
 public:
  using VmObject::AttributionCounts;
  using VmObject::CacheOpType;
  using VmObject::ChildType;
  using VmObject::DirtyRangeEnumerateFunction;
  using VmObject::EvictionHint;
  using VmObject::LookupFunction;
  using VmObject::OnWriteBytesTransferredCallback;
  using VmObject::RangeChangeOp;

  // |VmObject::options_| bitmask is extended with:
  static constexpr uint32_t kResizable = (1u << 1);
  static constexpr uint32_t kContiguous = (1u << 2);
  static constexpr uint32_t kSlice = (1u << 3);
  static constexpr uint32_t kDiscardable = (1u << 4);
  static constexpr uint32_t kAlwaysPinned = (1u << 5);
  static constexpr uint32_t kReference = (1u << 6);
  static constexpr uint32_t kCanBlockOnPageRequests = (1u << 31);

  // Reference counting is inherited from the private `VmObject` base, so
  // `fbl::RefPtr<VmObjectPaged>` and `fbl::RefPtr<VmObject>` share a single reference count.
  using VmObject::AddRef;
  using VmObject::AddRefMaybeInDestructor;
  using VmObject::Adopt;
  using VmObject::ref_count_debug;
  using VmObject::Release;

  VmObject& vmo() { return *this; }
  const VmObject& vmo() const { return *this; }
  static fbl::RefPtr<VmObject> into_vm_object(fbl::RefPtr<VmObjectPaged> vmo) {
    if (vmo) {
      return fbl::ImportFromRawPtr(static_cast<VmObject*>(fbl::ExportToRawPtr(&vmo)));
    }
    return nullptr;
  }
  static VmObjectPaged* FromVmObject(VmObject* vmo) {
    DEBUG_ASSERT(vmo && vmo->is_paged());
    return static_cast<VmObjectPaged*>(vmo);
  }
  static const VmObjectPaged* FromVmObject(const VmObject* vmo) {
    DEBUG_ASSERT(vmo && vmo->is_paged());
    return static_cast<const VmObjectPaged*>(vmo);
  }

  Lock<CriticalMutex>* lock() const TA_RET_CAP(cow_pages_->lock_ref()) {
    return cow_pages_->lock();
  }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(cow_pages_->lock_ref()) {
    return cow_pages_->lock_ref();
  }
  uint64_t lock_order() const { return cow_pages_->lock_order(); }

  VmObject* self_locked() TA_REQ(lock()) TA_ASSERT(self_locked()->lock()) { return this; }
  const VmObject* self_locked() const TA_REQ(lock()) TA_ASSERT(self_locked()->lock()) {
    return this;
  }

  static zx_status_t Create(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                            fbl::RefPtr<VmObjectPaged>* vmo);

  // Create a VMO backed by a contiguous range of physical memory.  The
  // returned vmo has all of its pages committed, and does not allow
  // decommitting them.
  static zx_status_t CreateContiguous(uint32_t pmm_alloc_flags, uint64_t size,
                                      uint8_t alignment_log2, fbl::RefPtr<VmObjectPaged>* vmo);

  // Creates a VMO from wired pages.
  //
  // Creating a VMO using this method is destructive. Once the VMO is released, its
  // pages will be released into the general purpose page pool, so it is not possible
  // to create multiple VMOs for the same region using this method.
  //
  // |exclusive| indicates whether or not the created vmo should have exclusive access to
  // the pages. If exclusive is true, then [data, data + size) will be unmapped from the
  // kernel address space (unless they lie in the physmap).
  static zx_status_t CreateFromWiredPages(const void* data, size_t size, bool exclusive,
                                          fbl::RefPtr<VmObjectPaged>* vmo);

  static zx_status_t CreateExternal(fbl::RefPtr<PageSource> src, uint32_t options, uint64_t size,
                                    fbl::RefPtr<VmObjectPaged>* vmo);

  zx_status_t Resize(uint64_t size);

  uint64_t size_locked() const TA_REQ(lock()) {
    // If this VmObject has a limit to the pages it references from |cow_pages_|, then that limit
    // determines the size of this object rather than the size of the whole |cow_pages_| object.
    return ktl::min(cow_pages_locked()->size_locked(), cow_range_.len);
  }
  uint64_t size() const TA_EXCL(lock()) {
    Guard<CriticalMutex> guard{lock()};
    return size_locked();
  }

  // Queries the user defined stream size, which is distinct from the VMO size. Stream size is
  // byte-aligned and is not guaranteed to be in the range of the VMO. The lock does not not guard
  // the user changing the value via a syscall, so multiple calls under the same lock acquisition
  // can have different results.
  ktl::optional<uint64_t> user_stream_size_locked() TA_REQ(lock()) {
    if (!user_stream_size_) {
      return ktl::nullopt;
    }

    return user_stream_size_->GetStreamSize();
  }

  // Calculates the minimum of the VMO size and the page-aligned user stream size.
  ktl::optional<uint64_t> saturating_stream_size_locked() TA_REQ(lock()) {
    if (!user_stream_size_) {
      return ktl::nullopt;
    }

    uint64_t user_stream_size = user_stream_size_->GetStreamSize();
    uint64_t vmo_size = size_locked();

    // If user stream size is larger, trim to the VMO.
    // TODO(https://fxbug.dev/380960681): remove check when stream size <= VMO size invariant is
    // enforced.
    if (user_stream_size > vmo_size) {
      return vmo_size;
    }

    return RoundUpPageSize(user_stream_size);
  }

  // Returns true if the object is backed by a contiguous range of physical
  // memory.
  bool is_contiguous() const { return (options_ & kContiguous); }
  // Returns true if the object size can be changed.
  bool is_resizable() const { return (options_ & kResizable); }
  // Returns true if the object's pages are discardable by the kernel.
  bool is_discardable() const { return (options_ & kDiscardable); }
  // Returns true if the VMO was created via CreatePagerVmo().
  bool is_user_pager_backed() const { return cow_pages_->is_root_source_user_pager_backed(); }
  // Returns true if the VMO's pages require dirty bit tracking.
  bool is_dirty_tracked() const { return cow_pages_->is_dirty_tracked(); }

  // Marks the VMO as modified if the VMO tracks modified state (only supported for pager-backed
  // VMOs).
  void mark_modified_locked() TA_REQ(lock()) { cow_pages_locked()->mark_modified_locked(); }
  ChildType child_type() const {
    // Slices are implemented as references internally so for the purposes of reporting the
    // expected type back to the user the slice check must be done before the plain reference check.
    if (is_slice()) {
      return ChildType::kSlice;
    }
    if (is_reference()) {
      return ChildType::kReference;
    }
    Guard<CriticalMutex> guard{VmObject::ChildListLock::Get()};
    return parent_ ? ChildType::kCowClone : ChildType::kNotChild;
  }
  bool is_slice() const { return options_ & kSlice; }
  bool is_reference() const { return (options_ & kReference); }
  uint64_t parent_user_id() const TA_NO_THREAD_SAFETY_ANALYSIS {
    Guard<CriticalMutex> guard{VmObject::ChildListLock::Get()};
    if (parent_) {
      return parent_->user_id();
    }
    return 0;
  }

  AttributionCounts GetAttributedMemoryInRange(uint64_t offset_bytes, uint64_t len_bytes) const {
    Guard<CriticalMutex> guard{lock()};
    return GetAttributedMemoryInRangeLocked(offset_bytes, len_bytes);
  }

  // Returns the number of physical bytes currently attributed to this VMO's parent when this VMO
  // is a reference.
  AttributionCounts GetAttributedMemoryInReferenceOwner() const {
    DEBUG_ASSERT(is_reference());
    Guard<CriticalMutex> guard{lock()};
    auto cow_range = GetCowRange(0, size_locked());
    DEBUG_ASSERT(cow_range.has_value());
    return cow_pages_locked()->GetAttributedMemoryInRangeLocked(cow_range.value());
  }

  AttributionCounts GetAttributedMemoryRangeInReferenceOwner(uint64_t offset, uint64_t len) const {
    DEBUG_ASSERT(is_reference());
    Guard<CriticalMutex> guard{lock()};
    return cow_pages_locked()->GetAttributedMemoryInRangeLocked(VmCowRange(offset, len));
  }

  // Does this VMO have any children that can see pages owned by this VMO (i.e. pages held by its
  // VmCowPages page list).
  bool children_cannot_access_pages() const {
    // If this is a reference whose parent has gone away, then the reference_list_ can contain
    // sibling references. Only consider actual children for this check.
    DEBUG_ASSERT(!is_reference());
    Guard<CriticalMutex> guard{lock()};
    // There are two cases to consider here:
    // - If there is a hidden node above this node in the parent chain, this node can only be a leaf
    // in the VmCowPages hierarchy tree. So its page list can only be seen by any references/slices,
    // hence the check for reference_list_.is_empty(). cow_pages_locked()->has_no_children_locked()
    // will always be true for this case.
    // - If there is no hidden node, then a CoW clone can exist below this node and can see its
    // pages, so we need to check for all types of children, both children represented in the CoW
    // tree, and also the reference list.
    return reference_list_.is_empty() && cow_pages_locked()->has_no_children_locked();
  }

  // find physical pages to back the range of the object
  // May block on user pager requests and must be called without locks held.
  zx_status_t CommitRange(uint64_t offset, uint64_t len) {
    return CommitRangeInternal(offset, len, /*pin=*/false, /*write=*/false);
  }

  // find physical pages to back the range of the object and pin them.
  // |len| must be non-zero. |write| indicates whether the range is being pinned for a write or a
  // read.
  // May block on user pager requests and must be called without locks held.
  zx_status_t CommitRangePinned(uint64_t offset, uint64_t len, bool write) {
    return CommitRangeInternal(offset, len, /*pin=*/true, write);
  }

  // Fetches content in the given range of the object. This should operate logically equivalent to
  // reading such that future reads are quicker.
  // May block on user pager requests and must be called without locks held.
  zx_status_t PrefetchRange(uint64_t offset, uint64_t len);

  // free a range of the vmo back to the default state
  zx_status_t DecommitRange(uint64_t offset, uint64_t len);

  // Zero a range of the VMO. May release physical pages in the process.
  // May block on user pager requests and must be called without locks held.
  zx_status_t ZeroRange(uint64_t offset, uint64_t len) {
    return ZeroRangeInternal(offset, len, /*dirty_track=*/true);
  }

  // Zero a range of the VMO and also untrack it from any kind of dirty tracking. For committed
  // pages, this means that they are released. And any kind of zero markers or intervals that are
  // inserted will not subscribe to dirty tracking.
  zx_status_t ZeroRangeUntracked(uint64_t offset, uint64_t len) {
    // We don't expect any committed pages to remain at the end of this call, so we should be
    // operating on whole pages.
    if (!IsPageRounded(offset) || !IsPageRounded(len)) {
      return ZX_ERR_INVALID_ARGS;
    }
    return ZeroRangeInternal(offset, len, /*dirty_track=*/false);
  }

  // Unpin the given range of the vmo. This asserts if it tries to unpin a
  // page that is already not pinned (do not expose this function to
  // usermode).
  void Unpin(uint64_t offset, uint64_t len) {
    __UNINITIALIZED VmCowPages::DeferredOps deferred(cow_pages_.get());
    Guard<CriticalMutex> guard{lock()};
    auto cow_range = GetCowRange(offset, len);
    ASSERT(cow_range);
    cow_pages_locked()->UnpinLocked(*cow_range, &deferred);
  }

  // Checks if all pages in the provided range are pinned.
  // This is only intended to be used for debugging checks.
  bool DebugIsRangePinned(uint64_t offset, uint64_t len) {
    Guard<CriticalMutex> guard{lock()};
    if (auto cow_range = GetCowRange(offset, len)) {
      return cow_pages_locked()->DebugIsRangePinnedLocked(*cow_range);
    }
    return false;
  }

  // Lock a range from being discarded by the kernel. Guaranteed to succeed. |lock_state_out| is
  // populated with relevant information about the locked and discarded ranges.
  zx_status_t LockRange(uint64_t offset, uint64_t len, zx_vmo_lock_state_t* lock_state_out);
  // Lock a range from being discarded by the kernel. Can fail if the range was already discarded.
  zx_status_t TryLockRange(uint64_t offset, uint64_t len);
  // Unlock a range, making it available for the kernel to discard. The range could have been locked
  // either by |TryLockRange| or |LockRange|.
  zx_status_t UnlockRange(uint64_t offset, uint64_t len);

  // read/write operators against kernel pointers only
  // May block on user pager requests and must be called without locks held.
  zx_status_t Read(void* ptr, uint64_t offset, size_t len);
  zx_status_t Write(const void* ptr, uint64_t offset, size_t len);

  // execute lookup_fn on a given range of physical addresses within the vmo. Only pages that are
  // present and writable in this VMO will be enumerated. Any copy-on-write pages in our parent
  // will not be enumerated. The physical addresses given to the lookup_fn should not be retained in
  // any way unless the range has also been pinned by the caller. Offsets provided will be in
  // relation to the object being queried, even if pages are actually from a parent object where
  // this is a slice.
  // Ranges of length zero are considered invalid and will return ZX_ERR_INVALID_ARGS. The lookup_fn
  // can terminate iteration early by returning ZX_ERR_STOP.
  zx_status_t Lookup(uint64_t offset, uint64_t len, VmObject::LookupFunction lookup_fn);

  // Attempts to lookup the given range in the VMO. If it exists and is physically contiguous
  // returns the paddr of the start of the range. The offset must be page aligned.
  // Ranges of length zero are considered invalid and will return ZX_ERR_INVALID_ARGS.
  // A null |paddr| may be passed to just check for contiguity.
  zx_status_t LookupContiguous(uint64_t offset, uint64_t len, paddr_t* out_paddr);

  // read/write operators against user space pointers only
  //
  // The number of bytes successfully processed is always returned, even upon error. This allows for
  // callers to still pass on this bytes transferred if a particular error was expected.
  //
  // May block on user pager requests and must be called without locks held.
  //
  // Bytes are guaranteed to be transferred in order from low to high offset.
  ktl::pair<zx_status_t, size_t> ReadUser(user_out_ptr<char> ptr, uint64_t offset, size_t len,
                                          VmObjectReadWriteOptions options);

  // |OnWriteBytesTransferredCallback| is guaranteed to be called after bytes have been successfully
  // transferred from the user source to the VMO and will be called before the VMO lock is dropped.
  // As a result, operations performed within the callback should not take any other locks or be
  // long-running.
  ktl::pair<zx_status_t, size_t> WriteUser(
      user_in_ptr<const char> ptr, uint64_t offset, size_t len, VmObjectReadWriteOptions options,
      const OnWriteBytesTransferredCallback& on_bytes_transferred);

  // Removes the pages from this vmo in the range [offset, offset + len) and returns
  // them in pages.  This vmo must be a paged vmo with no parent, and it cannot have any
  // pinned pages in the source range. |offset| and |len| must be page aligned.
  zx_status_t TakePages(uint64_t offset, uint64_t len, VmPageSpliceList* pages);

  // Supplies this vmo with pages for the range [offset, offset + len). If this vmo
  // already has pages in the target range, the |options| field will dictate what happens:
  // If options is SupplyOptions::TransferData, the pages in the target range will be overwritten,
  // Otherwise, the corresponding pages in |pages| will be freed.
  // |offset| and |len| must be page aligned.
  zx_status_t SupplyPages(uint64_t offset, uint64_t len, VmPageSpliceList* pages,
                          SupplyOptions options);

  // Indicates that page requests in the range [offset, offset + len) could not be fulfilled.
  // |error_status| specifies the error encountered. |offset| and |len| must be page aligned.
  zx_status_t FailPageRequests(uint64_t offset, uint64_t len, zx_status_t error_status) {
    Guard<CriticalMutex> guard{lock()};
    if (auto cow_range = GetCowRange(offset, len)) {
      return cow_pages_locked()->FailPageRequestsLocked(*cow_range, error_status);
    }
    return ZX_ERR_OUT_OF_RANGE;
  }

  // Dirties pages in the vmo in the range [offset, offset + len).
  zx_status_t DirtyPages(uint64_t offset, uint64_t len);

  // Enumerates dirty ranges in the range [offset, offset + len) in ascending order, updating any
  // relevant VMO internal state required to perform the enumeration, and calls |dirty_range_fn| on
  // each dirty range (spanning [range_offset, range_offset + range_len) where |range_is_zero|
  // indicates whether the range is all zeros). |dirty_range_fn| can return ZX_ERR_NEXT to continue
  // with the enumeration, ZX_ERR_STOP to terminate the enumeration successfully, and any other
  // error code to terminate the enumeration early with that error code.
  zx_status_t EnumerateDirtyRanges(uint64_t offset, uint64_t len,
                                   DirtyRangeEnumerateFunction&& dirty_range_fn);

  void ResetPagerVmoStats() {
    Guard<CriticalMutex> guard{lock()};
    cow_pages_locked()->ResetPagerVmoStatsLocked();
  }

  // Indicates start of writeback for the range [offset, offset + len). Any Dirty pages in the range
  // are transitioned to AwaitingClean, in preparation for transition to Clean when the writeback is
  // done (See VmCowPages::DirtyState for details of these states). |offset| and |len| must be page
  // aligned. |is_zero_range| specifies whether the caller intends to write back the specified range
  // as zeros.
  zx_status_t WritebackBegin(uint64_t offset, uint64_t len, bool is_zero_range) {
    Guard<CriticalMutex> guard{lock()};
    if (auto cow_range = GetCowRange(offset, len)) {
      return cow_pages_locked()->WritebackBeginLocked(*cow_range, is_zero_range);
    }
    return ZX_ERR_OUT_OF_RANGE;
  }

  // Indicates end of writeback for the range [offset, offset + len). Any AwaitingClean pages in the
  // range are transitioned to Clean (See VmCowPages::DirtyState for details of these states).
  // |offset| and |len| must be page aligned.
  zx_status_t WritebackEnd(uint64_t offset, uint64_t len) {
    Guard<CriticalMutex> guard{lock()};
    if (auto cow_range = GetCowRange(offset, len)) {
      return cow_pages_locked()->WritebackEndLocked(*cow_range);
    }
    return ZX_ERR_OUT_OF_RANGE;
  }

  // Provides the VMO with a user defined queryable byte aligned size. This provided size can then
  // be referenced in other operations, but otherwise has no effect. The VMO will never read or act
  // on this value unless instructed by user operations, and it is therefore the responsibility of
  // the user to ensure any synchronization of the reported value with the operation being
  // requested.
  void SetUserStreamSize(fbl::RefPtr<StreamSizeManager> ssm) {
    Guard<CriticalMutex> guard{lock()};
    user_stream_size_ = ktl::move(ssm);
  }

  void Dump(uint depth, bool verbose) const {
    Guard<CriticalMutex> guard{lock()};
    DumpLocked(depth, verbose);
  }

  uint32_t DebugLookupDepth() const {
    Guard<CriticalMutex> guard{lock()};
    return cow_pages_locked()->DebugLookupDepthLocked();
  }

  // Get a pointer to the page structure and/or physical address at the specified offset.
  // valid flags are VMM_PF_FLAG_*.
  //
  // |page_request| must be non-null if any flags in VMM_PF_FLAG_FAULT_MASK are set.
  //
  // Returns ZX_ERR_SHOULD_WAIT if the caller should try again after waiting on the
  // PageRequest.
  //
  // Returns ZX_ERR_NEXT if |page_request| supports batching and the current request
  // can be batched. The caller should continue to make successive GetPage requests
  // until this returns ZX_ERR_SHOULD_WAIT. If the caller runs out of requests, it
  // should finalize the request with PageSource::FinalizeRequest.
  zx_status_t GetPage(uint64_t offset, uint pf_flags, MultiPageRequest* page_request,
                      vm_page_t** page, paddr_t* pa);

  // Gets a reference to a LookupCursor for the specified range in the VMO. The returned cursor and
  // all the items returned by the cursor are only valid as long as the lock is contiguous held.
  //
  // The requested range must be fully inside the VMO, and if a cursor is returned the caller can
  // assume that all offsets up to |max_len| can be queried. Pages returned by the cursor itself
  // might be from this VMO or a parent, depending on actual cursor methods used.
  //
  // See |VmCowPages::LookupCursor|.
  zx::result<VmCowPages::LookupCursor> GetLookupCursorLocked(uint64_t offset, uint64_t max_len)
      TA_REQ(lock()) {
    auto cow_range = GetCowRange(offset, max_len);
    if (likely(cow_range)) {
      return cow_pages_locked()->GetLookupCursorLocked(*cow_range);
    }
    return zx::error{ZX_ERR_OUT_OF_RANGE};
  }

  // create a copy-on-write clone vmo at the page-aligned offset and length
  // note: it's okay to start or extend past the size of the parent
  zx_status_t CreateClone(Resizability resizable, SnapshotType type, uint64_t offset, uint64_t size,
                          bool copy_name, fbl::RefPtr<VmObject>* child_vmo);

  // perform a cache maintenance operation against the vmo.
  zx_status_t CacheOp(uint64_t offset, uint64_t len, CacheOpType type);

  arch_mmu_flags_t GetMappingCachePolicyLocked() const TA_REQ(lock()) {
    return self_locked()->GetMappingCachePolicyLocked();
  }
  zx_status_t SetMappingCachePolicy(arch_mmu_flags_t cache_policy);

  zx_status_t CreateChildSlice(uint64_t offset, uint64_t size, bool copy_name,
                               fbl::RefPtr<VmObject>* child_vmo);

  // TODO(adanis): use a zx::result return instead of multiple out parameters and be consistent with
  // the other Create* methods.
  zx_status_t CreateChildReference(Resizability resizable, uint64_t offset, uint64_t size,
                                   bool copy_name, bool* first_child,
                                   fbl::RefPtr<VmObject>* child_vmo);

  // Returns whether or not zero pages can be safely deduped from this VMO. Zero pages cannot be
  // deduped if the VMO is in use for kernel mappings, or if the pages cannot be accessed from the
  // physmap due to not being cached.
  bool CanDedupZeroPagesLocked() TA_REQ(lock());

  // Exposed for testing.
  fbl::RefPtr<VmCowPages> DebugGetCowPages() const {
    Guard<CriticalMutex> guard{lock()};
    return cow_pages_;
  }

  vm_page_t* DebugGetPage(uint64_t offset) const {
    Guard<CriticalMutex> guard{lock()};
    if (auto cow_range = GetCowRange(offset, kPageSize)) {
      return cow_pages_locked()->DebugGetPageLocked(cow_range->offset);
    }
    return nullptr;
  }

  // Apply the specified operation to all mappings in the given range.
  //
  // Preconditions
  // * This range may not include pages mapped in the kernel address space without the
  //   VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING flag.
  // * |range| must be page-aligned.
  void RangeChangeUpdateLocked(VmCowRange range, RangeChangeOp op) TA_REQ(lock());

  // Apply the specified operation to all mappings in the given range, forwarded to the original
  // owner of the VmCowPages. In the case of references and slices, this ensures that all VMOs in
  // the reference list of the original, cloned VMO are included.
  //
  // |offset| and |len| must be page-rounded.
  void ForwardRangeChangeUpdateLocked(uint64_t offset, uint64_t len, RangeChangeOp op)
      TA_REQ(lock());

  // Hint how the specified range is intended to be used, so that the hint can be taken into
  // consideration when reclaiming pages under memory pressure (if applicable).
  // May block on user pager requests and must be called without locks held.
  zx_status_t HintRange(uint64_t offset, uint64_t len, EvictionHint hint);

  // Performs any page commits necessary for a VMO with high memory priority over the given range.
  // This method is always safe to call as it will internally check the memory priority status and
  // skip if necessary, so the caller does not need to worry about races with the VMO no longer
  // being high priority.
  // As this may need to acquire the lock even to check the memory priority, if the caller knows
  // they have not caused this VMO to become high priority (i.e. they have not called
  // ChangeHighPriorityCountLocked with a positive value), then calling this should be skipped for
  // performance.
  // This method has no return value as it is entirely best effort and no part of its operation is
  // needed for correctness.
  void CommitHighPriorityPages(uint64_t offset, uint64_t len);

  // See the comments on |PriorityChanger| for how to use this object.
  PriorityChanger MakePriorityChanger(int64_t delta) {
    return PriorityChanger(delta, cow_pages_.get());
  }

  // Constructs and returns a |DeferredOps| that can be passed into other methods on this VMO that
  // require one.
  VmCowPages::DeferredOps MakeDeferredOps() { return VmCowPages::DeferredOps(cow_pages_.get()); }

 private:
  // private constructor (use Create())
  VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages);
  VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages, VmCowRange range);

  static zx_status_t CreateCommon(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                                  fbl::RefPtr<VmObjectPaged>* vmo);
  static zx_status_t CreateWithSourceCommon(fbl::RefPtr<PageSource> src, uint32_t pmm_alloc_flags,
                                            uint32_t options, uint64_t size,
                                            fbl::RefPtr<VmObjectPaged>* obj);

  // private destructor, only called from refptr / VmObject::fbl_recycle
  ~VmObjectPaged();
  friend fbl::RefPtr<VmObjectPaged>;
  friend class VmObject;
  friend void ::cpp_vm_object_paged_free(VmObjectPaged* vmo);
  friend const VmCowPages* ::cpp_vm_object_paged_cow_pages(const VmObjectPaged* vmo);
  friend bool ::cpp_vm_object_paged_get_cow_range(const VmObjectPaged* vmo, uint64_t offset,
                                                  uint64_t len,
                                                  ffi::Uninitialized<VmCowRange>* out);

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmObjectPaged);

  // Helper for the destructor as by default destructors do not require locks to be held under the
  // assumption the destructor runs when no other entities can see the object. This is not true here
  // and locking is still relevant, so having the cleanup logic in a separate method allows for full
  // static analysis to happen while still inlining into ~VmObjectPaged() to avoid an extra frame.
  __ALWAYS_INLINE void DestructorHelper();
  __NO_INLINE void UnpinAlwaysPinnedOnDestroy();
  __NO_INLINE void ClearOrMoveReferencesOnDestroyLocked() TA_REQ(lock());
  __NO_INLINE void RehomeChildrenOnDestroy();

  zx_status_t CreateChildReferenceCommon(uint32_t options, VmCowRange range, bool allow_uncached,
                                         bool copy_name, bool* first_child,
                                         fbl::RefPtr<VmObject>* child_vmo);

  // Unified function that implements both CommitRange and CommitRangePinned
  zx_status_t CommitRangeInternal(uint64_t offset, uint64_t len, bool pin, bool write);

  // see GetAttributedMemoryInRange
  AttributionCounts GetAttributedMemoryInRangeLocked(uint64_t offset_bytes,
                                                     uint64_t len_bytes) const TA_REQ(lock());

  // internal read/write routine that takes a templated copy function to help share some code
  template <typename T>
  ktl::pair<zx_status_t, size_t> ReadWriteInternal(uint64_t offset, size_t len, bool write,
                                                   VmObjectReadWriteOptions options, T copyfunc);

  // Zeroes a partial range in a page. The page to zero is looked up using page_base_offset, and
  // will be committed if needed. The range of [zero_start_offset, zero_end_offset) is relative to
  // the page and so [0, kPageSize) would zero the entire page.
  zx_status_t ZeroPartialPage(uint64_t page_base_offset, uint64_t zero_start_offset,
                              uint64_t zero_end_offset);

  // Internal helper for ZeroRange*.
  zx_status_t ZeroRangeInternal(uint64_t offset, uint64_t len, bool dirty_track);

  // Internal implementations that assume lock is already held.
  void DumpLocked(uint depth, bool verbose) const TA_REQ(lock());

  // Convenience wrapper that returns cow_pages_ whilst asserting that the lock is held.
  VmCowPages* cow_pages_locked() const TA_REQ(lock()) TA_ASSERT(cow_pages_locked()->lock()) {
    AssertHeld(cow_pages_->lock_ref());
    return cow_pages_.get();
  }

  // Translate a range in this VmObject to a VmCowRange in |cow_pages_|.
  //
  // The translated range might extend beyond the end of the cow_pages_ object. This function will
  // return |ktl::nullopt| if the translated range might have included pages in cow_pages_ that
  // should not be referenced by this VmObject (e.g., if this VmObject is a slice reference).
  ktl::optional<VmCowRange> GetCowRange(uint64_t offset, uint64_t len) const {
    if (likely(InRange(offset, len, cow_range_.len))) {
      return VmCowRange(offset + cow_range_.offset, len);
    }
    return ktl::nullopt;
  }

  // Similar to GetCowRange, but also checks for being within the range of the cow pages size.
  ktl::optional<VmCowRange> GetCowRangeSizeCheckLocked(uint64_t offset, uint64_t len) const
      TA_REQ(lock()) {
    if (likely(InRange(offset, len, size_locked()))) {
      return VmCowRange(offset + cow_range_.offset, len);
    }
    return ktl::nullopt;
  }

  // This is a debug only state that is used to simplify assertions and validations around blocking
  // on page requests. If false no operations on this VMO will ever fill out the PageRequest
  // that is passed in, and will never block in ops like Commit that say they might block. This
  // creates a carve-out that is necessary as kernel internals need to call VMO operations that
  // might block on VMOs that they know won't block, and not have assertions spuriously trip. This
  // acts as the union of user pager backed VMOs, as well as VMOs that might wait on internal kernel
  // page sources.
  bool can_block_on_page_requests() const { return options_ & kCanBlockOnPageRequests; }

  using ReferenceListNodeState = fbl::DoublyLinkedListNodeState<VmObjectPaged*>;
  struct ReferenceListTraits {
    static ReferenceListNodeState& node_state(VmObjectPaged& vmo) {
      return vmo.reference_list_node_state_;
    }
  };
  friend struct ReferenceListTraits;
  ReferenceListNodeState reference_list_node_state_;
  using ReferenceList = fbl::DoublyLinkedListCustomTraits<VmObjectPaged*, ReferenceListTraits>;

  // list of every reference child
  ReferenceList reference_list_ TA_GUARDED(lock());

  // parent pointer (may be null). This is a raw pointer as we have no need to hold our parent alive
  // once they want to go away.
  VmObjectPaged* parent_ TA_GUARDED(VmObject::ChildListLock::Get()) = nullptr;

  const fbl::RefPtr<VmCowPages> cow_pages_;

  // The range in |cow_pages_| that this VmObject references.
  //
  // This range can be less than the whole VmCowPage for a slice reference.
  const VmCowRange cow_range_;

  // A user supplied stream size that can be queried. By itself this has no semantic meaning and is
  // only read and used specifically when requested by the user. See SetUserStreamSize().
  fbl::RefPtr<StreamSizeManager> user_stream_size_ TA_GUARDED(lock());
};

static_assert(!ktl::is_polymorphic_v<VmObjectPaged>, "VmObjectPaged must not have a vtable");

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
