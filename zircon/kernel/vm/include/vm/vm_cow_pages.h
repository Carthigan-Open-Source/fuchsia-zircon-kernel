// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_

#include <assert.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/enum_bits.h>
#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/type_traits.h>
#include <vm/page_source.h>
#include <vm/pmm.h>
#include <vm/vm.h>
#include <vm/vm_object.h>
#include <vm/vm_page_list.h>

// Forward declare this so VmCowPages helpers can accept pointers.
class VmObjectPaged;

enum class VmCowPagesOptions : uint32_t {
  // Externally-usable flags:
  kNone = 0u,
  kUserPagerBackedRoot = (1u << 0),
  kPageSourceRoot = (1u << 1),

  // With this clear, zeroing a page tries to decommit the page.  With this set, zeroing never
  // decommits the page.  Currently this is only set for contiguous VMOs.
  //
  // TODO(dustingreen): Once we're happy with the reliability of page borrowing, we should be able
  // to relax this restriction.  We may still need to flush zeroes to RAM during reclaim to mitigate
  // a hypothetical client incorrectly assuming that cache-clean status will remain intact while
  // pages aren't pinned, but that mitigation should be sufficient (even assuming such a client) to
  // allow implicit decommit when zeroing or when zero scanning, as long as no clients are doing DMA
  // to/from contiguous while not pinned.
  kCannotDecommitZeroPages = (1u << 2),

  // Bit 3 is reserved for a flag that is internal to the implementation (vm_cow_pages/mod.rs).
};
FBL_ENABLE_ENUM_BITS(VmCowPagesOptions)

// The Rust `VmCowRange` in vm_cow_pages/mod.rs is a `#[repr(C)]` layout-compatible mirror
// of this struct. Do not change its size or layout without updating both sides.
struct VmCowRange {
  uint64_t offset;
  uint64_t len;

  constexpr VmCowRange() : offset(0), len(0) {}
  constexpr VmCowRange(uint64_t offset, uint64_t len) : offset(offset), len(len) {}
};

class VmCowPages;

// Size and alignment of the lock of the Rust `VmCowPages` (vm_cow_pages/mod.rs), which C++ uses
// as `Lock<CriticalMutex>`. Rust asserts both values.
constexpr size_t kVmCowPagesLockSize = sizeof(Lock<CriticalMutex>);
constexpr size_t kVmCowPagesLockAlign = alignof(Lock<CriticalMutex>);

// Size and alignment of the reference count at the start of the Rust `VmCowPages`
// (vm_cow_pages/mod.rs), which C++ uses as `fbl::RefCountedUpgradeable<VmCowPages>`. Rust asserts
// both values.
constexpr size_t kVmCowPagesRefCountedSize = sizeof(fbl::RefCountedUpgradeable<VmCowPages>);
constexpr size_t kVmCowPagesRefCountedAlign = alignof(fbl::RefCountedUpgradeable<VmCowPages>);

// Implements a copy-on-write hierarchy of pages in a VmPageList.
// VmCowPages have a life cycle where they start in an Init state to allow them to have
// initialization finished outside the constructor. A VmCowPages in the Init state may be
// destructed, although it is not allowed to have any pages put in it.
// Once transitioned to the Alive state the VmCowPages may generally be used, and must be
// explicitly transitioned to the Dead state prior to being destructed. The explicit transition
// ensures that a VmCowPages does not own any pages whilst in its destructor, and hence while the
// object is unreachable due to having a ref count of 0.
//
// The VmCowPages is implemented in Rust (vm_cow_pages/mod.rs). This class is the C++ view of it:
// C++ only uses the reference count at its start directly, and reaches everything else through the
// methods below.
class VmCowPages final : public fbl::RefCountedUpgradeable<VmCowPages>,
                         public fbl::Recyclable<VmCowPages> {
 public:
  // Creates a VmCowPages with no page source. If |discardable| is set it tracks the state of a
  // discardable VMO.
  static zx_status_t Create(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                            bool discardable, fbl::RefPtr<VmCowPages>* cow_pages);

  static zx_status_t CreateExternal(fbl::RefPtr<PageSource> src, VmCowPagesOptions options,
                                    uint64_t size, fbl::RefPtr<VmCowPages>* cow_pages);

  Lock<CriticalMutex>* lock() const;
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(lock()) { return *lock(); }

  uint64_t lock_order() const;

  class DeferredOps;

  // Creates a copy-on-write clone with the desired parameters. This can fail due to various
  // internal states not being correct.
  //
  // On success |on_created|, a callable taking the new clone as an fbl::RefPtr<VmCowPages>, is
  // called exactly once. It is not called on failure. The callback runs in the blockable context
  // of the caller, with both the lock of this node and the lock of the clone held. It may call the
  // methods of the clone that require its lock, which re-enter the Rust implementation, but it
  // must not release either lock or adopt the lock of the clone: that lock is owned by the Rust
  // implementation, which releases it once the callback has returned, and only then drops its own
  // reference to the clone.
  // TODO(https://fxbug.dev/531878739): Remove the callback once VmObjectPaged::CreateClone is
  // ported to Rust.
  template <typename Fn>
  zx_status_t CreateCloneLocked(SnapshotType type, bool require_unidirectional, VmCowRange range,
                                DeferredOps& ops, Fn on_created) TA_REQ(lock());

  // VmCowPages are initially created in the Init state and need to be transitioned to Alive prior
  // to being used. This is exposed for VmObjectPaged to call after ensuring that creation is
  // successful, i.e. after it can guarantee that it will transition this cow pages to Dead prior to
  // it being destroyed.
  void TransitionToAliveLocked() TA_REQ(lock());

  // Returns the size in bytes of this cow pages range. This will always be a multiple of the page
  // size.
  uint64_t size_locked() const TA_REQ(lock());

  // TODO(https://github.com/rust-lang/rust/issues/163911): The options()-derived predicates below
  // (through can_root_source_evict()) are deliberately C++ inlines over options() rather than
  // forwarders to Rust: rustc currently omits `zeroext` on `extern "C"` bool returns on x86-64, so
  // a bit-0 flag test can reach C++ with bits 1..7 of %al set and read as true.

  // Returns whether this cow pages node is ultimately backed by a user pager to fulfill initial
  // content, and not zero pages.  Contiguous VMOs have page_source_ set, but are not pager backed
  // in this sense.
  //
  // This should only be used to report to user mode whether a VMO is user-pager backed, not for any
  // other purpose.
  bool is_root_source_user_pager_backed() const {
    return !!(options() & VmCowPagesOptions::kUserPagerBackedRoot);
  }

  bool has_no_children_locked() const TA_REQ(lock());

  // Sets the VmObjectPaged backlink for this copy-on-write node.
  // Currently it is assumed that all nodes always have backlinks with the 1:1 hierarchy mapping,
  // unless this is a hidden node.
  void set_paged_backlink_locked(VmObjectPaged* ref) TA_REQ(lock());

  // Returns the VmObjectPaged backlink, which should be valid at all times after creation until
  // the VmObjectPaged has been destroyed, unless this is a hidden node.
  VmObjectPaged* get_paged_backlink_locked() const TA_REQ(lock());

  // Controls the type of VmPageOrMarker slot in |this| VmCowPages' page_list_ that can be
  // overwritten by the Add[New]Page[s]Locked functions. It is the caller's responsibility to ensure
  // that the previous content is dealt with correctly (e.g. any pages and compressed
  // references are freed).
  enum class CanOverwriteSlot : uint8_t {
    // Only overwrite empty slots.
    Empty,
    // Can overwrite parent content markers (in addition to empty slots).
    EmptyOrParent,
    // Can overwrite zero page markers and zero intervals (in addition to empty slots and
    // parent content markers).
    ZeroMarkerOrInterval,
    // Can overwrite pages and compressed references (in addition to empty slots, parent content
    // markers, zero markers and intervals), i.e. can overwrite all VmPageOrMarker types.
    PageOrRef,
  };
  // Adds an allocated page to this cow pages at the specified offset, can be optionally zeroed and
  // any mappings invalidated. If an error is returned the caller retains ownership of |page|.
  // Offset must be page aligned. Mappings being invalidated is controlled by |deferred| where if
  // a nullptr is passed then no mappings, in this object or any child, will be invalidated. If
  // |deferred| is non-null then mappings will be invalidated if necessary, both immediately in this
  // object, and via |deferred| for the children.
  //
  // |overwrite| controls how the function handles pre-existing content at |offset|. If |overwrite|
  // does not permit replacing the content, ZX_ERR_ALREADY_EXISTS will be returned. If a page is
  // released from the page list as a result of overwriting, it is returned through |released_page|
  // and the caller takes ownership of this page. If the |overwrite| action is such that a page
  // cannot be released, it is valid for the caller to pass in nullptr for |released_page|.
  zx_status_t AddNewPageLocked(uint64_t offset, vm_page_t* page, CanOverwriteSlot overwrite,
                               VmPageOrMarker* released_page, bool zero, DeferredOps* deferred)
      TA_REQ(lock());

  // Adds a set of pages consecutively starting from the given offset. Regardless of the return
  // result ownership of the pages is taken. Pages are assumed to be in the ALLOC state and can be
  // optionally zeroed before inserting. start_offset must be page aligned.
  //
  // |overwrite| controls how the function handles pre-existing content in the range, however it is
  // not valid to specify the |CanOverwriteSlot::PageOrRef| option, as any pages or compressed
  // references that would get released as a consequence cannot be returned.
  zx_status_t AddNewPagesLocked(uint64_t start_offset, VmPageDoublyLinkedList* pages,
                                CanOverwriteSlot overwrite, bool zero, DeferredOps* deferred)
      TA_REQ(lock());

  // Increases the pin count of the range of pages given by |offset| and |len|. The full range must
  // already be committed and this either pins all pages in the range, or pins no pages and returns
  // an error. The caller can assume that on success len / kPageSize pages were pinned.
  // The |offset| and |len| are assumed to be page aligned and within the range of |size_|.
  // All pages in the specified range are assumed to be non-loaned pages, so the caller is expected
  // to replace any loaned pages beforehand if required.
  zx_status_t PinRangeLocked(VmCowRange range) TA_REQ(lock());

  void DumpLocked(uint depth, bool verbose) const TA_REQ(lock());

  // Dumps this node and all of its descendants in a preorder traversal.
  void DebugDumpTree() const TA_EXCL(lock());

  // Returns the parent of this cow pages, may be null. Generally the parent should never be
  // directly accessed externally, but this exposed specifically for tests.
  fbl::RefPtr<VmCowPages> DebugGetParent() const TA_EXCL(lock());

 private:
  VmCowPages() = delete;
  ~VmCowPages() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmCowPages);

  friend class fbl::Recyclable<VmCowPages>;
  void fbl_recycle();

  VmCowPagesOptions options() const;
};

static_assert(ktl::is_standard_layout_v<VmCowPages>);
static_assert(ktl::is_empty_v<fbl::Recyclable<VmCowPages>>);
// The reference count is the only state of a VmCowPages that C++ lays out.
static_assert(sizeof(VmCowPages) == kVmCowPagesRefCountedSize);

// Helper object for finishing VmCowPages operations that must occur after the lock is dropped. This
// is necessary due to some operations being externally locked. It is expected that this object is
// stack allocated using the __UNINITIALIZED tag in a sequence like this:
//
//     __UNINITIALIZED VmCowPages::DeferredOps deferred(cow_object_);
//     Guard<CriticalMutex> guard{cow_object_->lock()};
//     cow_object_->DoOperationLocked(&deferred);
//
// The destruction order will then allow |deferred| to perform its actions after |guard| is
// destructed and the lock is dropped.
// This class it not thread safe.
class VmCowPages::DeferredOps {
 public:
  // Construct a DeferredOps for the given VmCowPages. Must be constructed, and deconstructed,
  // without the lock held. It is the callers responsibility to ensure the pointer remains valid
  // over the lifetime of the object.
  explicit DeferredOps(VmCowPages* self) TA_EXCL(self->lock());
  ~DeferredOps();

  DeferredOps(const DeferredOps&) = delete;
  DeferredOps(DeferredOps&&) = delete;
  DeferredOps& operator=(const DeferredOps&) = delete;
  DeferredOps& operator=(DeferredOps&&) = delete;

 private:
#if defined(LOCK_DEP_ENABLED_FEATURE_LEVEL) && LOCK_DEP_ENABLED_FEATURE_LEVEL >= 2
  [[maybe_unused]] OpaqueStorage<128, 8> storage_{};
#else
  [[maybe_unused]] OpaqueStorage<88, 8> storage_{};
#endif
};

extern "C" {
// On success an owned pointer to the new VmCowPages is written to |out_cow|, which the caller must
// adopt.
zx_status_t rust_vm_cow_pages_create(uint32_t options, uint32_t pmm_alloc_flags, uint64_t size,
                                     bool discardable, VmCowPages** out_cow);
// Takes over the reference of |src|, which must have been exported from a non-null
// fbl::RefPtr<PageSource>. On success an owned pointer to the new VmCowPages is written to
// |out_cow|, which the caller must adopt.
zx_status_t rust_vm_cow_pages_create_external(PageSource* src, uint32_t options, uint64_t size,
                                              VmCowPages** out_cow);
void rust_vm_cow_pages_recycle(VmCowPages* cow);
__PURE Lock<CriticalMutex>* rust_vm_cow_pages_lock(const VmCowPages* cow);
void rust_vm_cow_pages_set_paged_backlink_locked(VmCowPages* cow, VmObjectPaged* paged);
__PURE VmObjectPaged* rust_vm_cow_pages_get_paged_backlink_locked(const VmCowPages* cow);
void rust_vm_cow_pages_dump_locked(const VmCowPages* cow, uint32_t depth, bool verbose);
void rust_vm_cow_pages_debug_dump_tree(const VmCowPages* cow);
__PURE uint32_t rust_vm_cow_pages_options(const VmCowPages* cow);
__PURE uint64_t rust_vm_cow_pages_size_locked(const VmCowPages* cow);
__PURE bool rust_vm_cow_pages_has_no_children_locked(const VmCowPages* cow);
void rust_vm_cow_pages_transition_to_alive_locked(const VmCowPages* cow);
// On success |on_created| is called once with |ctx| and a borrowed pointer to the new clone, with
// the locks of |cow| and of the clone held. Because the clone is already linked into its parent's
// children list, |on_created| must take its own reference to the clone and ensure it is
// transitioned to Alive and unlinked via DeadTransition or MaybeDeadTransition before dropping
// that reference. See VmCowPages::CreateCloneLocked for what the callback may do.
// TODO(https://fxbug.dev/531878739): Remove once VmObjectPaged::CreateClone is ported to Rust.
zx_status_t rust_vm_cow_pages_create_clone_locked(VmCowPages* cow, SnapshotType type,
                                                  bool require_unidirectional, VmCowRange range,
                                                  VmCowPages::DeferredOps* deferred,
                                                  void (*on_created)(void*, VmCowPages*),
                                                  void* ctx);
void rust_vm_cow_pages_deferred_ops_init(VmCowPages::DeferredOps* ops, VmCowPages* cow);
void rust_vm_cow_pages_deferred_ops_destroy(VmCowPages::DeferredOps* ops);
zx_status_t rust_vm_cow_pages_add_new_page_locked(VmCowPages* cow, uint64_t offset, vm_page_t* page,
                                                  VmCowPages::CanOverwriteSlot overwrite,
                                                  VmPageOrMarker* released_page, bool zero,
                                                  VmCowPages::DeferredOps* deferred);
zx_status_t rust_vm_cow_pages_add_new_pages_locked(VmCowPages* cow, uint64_t start_offset,
                                                   VmPageDoublyLinkedList* pages,
                                                   VmCowPages::CanOverwriteSlot overwrite,
                                                   bool zero, VmCowPages::DeferredOps* deferred);
zx_status_t rust_vm_cow_pages_pin_range_locked(VmCowPages* cow, VmCowRange range);
__PURE uint64_t rust_vm_cow_pages_lock_order(const VmCowPages* cow);
VmCowPages* rust_vm_cow_pages_debug_get_parent(const VmCowPages* cow);
}

inline zx_status_t VmCowPages::Create(VmCowPagesOptions options, uint32_t pmm_alloc_flags,
                                      uint64_t size, bool discardable,
                                      fbl::RefPtr<VmCowPages>* cow_pages) {
  VmCowPages* cow = nullptr;
  zx_status_t status = rust_vm_cow_pages_create(static_cast<uint32_t>(options), pmm_alloc_flags,
                                                size, discardable, &cow);
  if (status != ZX_OK) {
    return status;
  }
  *cow_pages = fbl::ImportFromRawPtr(cow);
  return ZX_OK;
}
inline zx_status_t VmCowPages::CreateExternal(fbl::RefPtr<PageSource> src,
                                              VmCowPagesOptions options, uint64_t size,
                                              fbl::RefPtr<VmCowPages>* cow_pages) {
  ASSERT(src);
  VmCowPages* cow = nullptr;
  zx_status_t status = rust_vm_cow_pages_create_external(
      fbl::ExportToRawPtr(&src), static_cast<uint32_t>(options), size, &cow);
  if (status != ZX_OK) {
    return status;
  }
  *cow_pages = fbl::ImportFromRawPtr(cow);
  return ZX_OK;
}
inline void VmCowPages::fbl_recycle() { rust_vm_cow_pages_recycle(this); }
inline Lock<CriticalMutex>* VmCowPages::lock() const { return rust_vm_cow_pages_lock(this); }
inline VmCowPagesOptions VmCowPages::options() const {
  return static_cast<VmCowPagesOptions>(rust_vm_cow_pages_options(this));
}
inline void VmCowPages::set_paged_backlink_locked(VmObjectPaged* ref) {
  rust_vm_cow_pages_set_paged_backlink_locked(this, ref);
}
inline VmObjectPaged* VmCowPages::get_paged_backlink_locked() const {
  return rust_vm_cow_pages_get_paged_backlink_locked(this);
}
inline void VmCowPages::DumpLocked(uint depth, bool verbose) const {
  rust_vm_cow_pages_dump_locked(this, depth, verbose);
}
inline void VmCowPages::DebugDumpTree() const { rust_vm_cow_pages_debug_dump_tree(this); }
inline uint64_t VmCowPages::size_locked() const { return rust_vm_cow_pages_size_locked(this); }
inline void VmCowPages::TransitionToAliveLocked() {
  rust_vm_cow_pages_transition_to_alive_locked(this);
}
inline bool VmCowPages::has_no_children_locked() const {
  return rust_vm_cow_pages_has_no_children_locked(this);
}
template <typename Fn>
zx_status_t VmCowPages::CreateCloneLocked(SnapshotType type, bool require_unidirectional,
                                          VmCowRange range, DeferredOps& ops, Fn on_created) {
  auto trampoline = [](void* ctx, VmCowPages* child) {
    (*static_cast<Fn*>(ctx))(fbl::RefPtr<VmCowPages>(child));
  };
  return rust_vm_cow_pages_create_clone_locked(this, type, require_unidirectional, range, &ops,
                                               +trampoline, &on_created);
}
inline VmCowPages::DeferredOps::DeferredOps(VmCowPages* self) {
  DEBUG_ASSERT(self);
  rust_vm_cow_pages_deferred_ops_init(this, self);
}
inline VmCowPages::DeferredOps::~DeferredOps() { rust_vm_cow_pages_deferred_ops_destroy(this); }
inline zx_status_t VmCowPages::AddNewPageLocked(uint64_t offset, vm_page_t* page,
                                                CanOverwriteSlot overwrite,
                                                VmPageOrMarker* released_page, bool zero,
                                                DeferredOps* deferred) {
  return rust_vm_cow_pages_add_new_page_locked(this, offset, page, overwrite, released_page, zero,
                                               deferred);
}
inline zx_status_t VmCowPages::AddNewPagesLocked(uint64_t start_offset,
                                                 VmPageDoublyLinkedList* pages,
                                                 CanOverwriteSlot overwrite, bool zero,
                                                 DeferredOps* deferred) {
  return rust_vm_cow_pages_add_new_pages_locked(this, start_offset, pages, overwrite, zero,
                                                deferred);
}
inline zx_status_t VmCowPages::PinRangeLocked(VmCowRange range) {
  return rust_vm_cow_pages_pin_range_locked(this, range);
}
inline uint64_t VmCowPages::lock_order() const { return rust_vm_cow_pages_lock_order(this); }
inline fbl::RefPtr<VmCowPages> VmCowPages::DebugGetParent() const {
  return fbl::ImportFromRawPtr(rust_vm_cow_pages_debug_get_parent(this));
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
