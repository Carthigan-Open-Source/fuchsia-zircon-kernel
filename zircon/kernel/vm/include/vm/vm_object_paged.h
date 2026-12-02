// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_

#include <assert.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/array.h>
#include <fbl/canary.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/macros.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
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
extern "C" void cpp_vm_object_paged_free(VmObjectPaged* vmo);

// the main VM object type, based on a copy-on-write set of pages.
// LINT.IfChange
class VmObjectPaged final : private VmObject {
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
  //   //zircon/kernel/vm/vm_object_paged.rs:VmObjectPagedLayout,
  // )
 public:
  using VmObject::AttributionCounts;
  using VmObject::ChildType;
  using VmObject::EvictionHint;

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

  uint64_t size_locked() const TA_REQ(lock()) {
    // If this VmObject has a limit to the pages it references from |cow_pages_|, then that limit
    // determines the size of this object rather than the size of the whole |cow_pages_| object.
    return ktl::min(cow_pages_locked()->size_locked(), cow_range_.len);
  }
  uint64_t size() const TA_EXCL(lock()) {
    Guard<CriticalMutex> guard{lock()};
    return size_locked();
  }

  // Returns true if the object is backed by a contiguous range of physical
  // memory.
  bool is_contiguous() const { return (options_ & kContiguous); }
  // Returns true if the object size can be changed.
  bool is_resizable() const { return (options_ & kResizable); }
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

  AttributionCounts GetAttributedMemoryInRange(uint64_t offset_bytes, uint64_t len_bytes) const
      TA_EXCL(lock());

  // Returns the number of physical bytes currently attributed to this VMO's parent when this VMO
  // is a reference.
  AttributionCounts GetAttributedMemoryInReferenceOwner() const TA_EXCL(lock());

  AttributionCounts GetAttributedMemoryRangeInReferenceOwner(uint64_t offset, uint64_t len) const
      TA_EXCL(lock());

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

  // Dirties pages in the vmo in the range [offset, offset + len).
  zx_status_t DirtyPages(uint64_t offset, uint64_t len);

  void Dump(uint depth, bool verbose) const {
    Guard<CriticalMutex> guard{lock()};
    DumpLocked(depth, verbose);
  }

  // create a copy-on-write clone vmo at the page-aligned offset and length
  // note: it's okay to start or extend past the size of the parent
  zx_status_t CreateClone(Resizability resizable, SnapshotType type, uint64_t offset, uint64_t size,
                          bool copy_name, fbl::RefPtr<VmObject>* child_vmo);

  arch_mmu_flags_t GetMappingCachePolicyLocked() const TA_REQ(lock()) {
    return self_locked()->GetMappingCachePolicyLocked();
  }

  zx_status_t CreateChildSlice(uint64_t offset, uint64_t size, bool copy_name,
                               fbl::RefPtr<VmObject>* child_vmo);

  // TODO(adanis): use a zx::result return instead of multiple out parameters and be consistent with
  // the other Create* methods.
  zx_status_t CreateChildReference(Resizability resizable, uint64_t offset, uint64_t size,
                                   bool copy_name, bool* first_child,
                                   fbl::RefPtr<VmObject>* child_vmo);

  // Exposed for testing.
  fbl::RefPtr<VmCowPages> DebugGetCowPages() const {
    Guard<CriticalMutex> guard{lock()};
    return cow_pages_;
  }

  // Hint how the specified range is intended to be used, so that the hint can be taken into
  // consideration when reclaiming pages under memory pressure (if applicable).
  // May block on user pager requests and must be called without locks held.
  zx_status_t HintRange(uint64_t offset, uint64_t len, EvictionHint hint);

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
  // The Rust `VmObjectPaged` mirrors this layout (see vm_object_paged_layout.h).
  friend struct VmObjectPagedLayout;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmObjectPaged);

  // Helper for the destructor as by default destructors do not require locks to be held under the
  // assumption the destructor runs when no other entities can see the object. This is not true here
  // and locking is still relevant, so having the cleanup logic in a separate method allows for full
  // static analysis to happen while still inlining into ~VmObjectPaged() to avoid an extra frame.
  __ALWAYS_INLINE void DestructorHelper();
  __NO_INLINE void ClearOrMoveReferencesOnDestroyLocked() TA_REQ(lock());
  __NO_INLINE void RehomeChildrenOnDestroy();

  zx_status_t CreateChildReferenceCommon(uint32_t options, VmCowRange range, bool allow_uncached,
                                         bool copy_name, bool* first_child,
                                         fbl::RefPtr<VmObject>* child_vmo);

  // Unified function that implements both CommitRange and CommitRangePinned
  zx_status_t CommitRangeInternal(uint64_t offset, uint64_t len, bool pin, bool write);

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

  // LINT.IfChange(VmObjectPagedLayout)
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
  // only read and used specifically when requested by the user. See Rust
  // VmObjectPaged::set_user_stream_size().
  fbl::RefPtr<StreamSizeManager> user_stream_size_ TA_GUARDED(lock());
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
  //   //zircon/kernel/vm/vm_object_paged.rs:VmObjectPagedLayout,
  // )
};

static_assert(!ktl::is_polymorphic_v<VmObjectPaged>, "VmObjectPaged must not have a vtable");

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
