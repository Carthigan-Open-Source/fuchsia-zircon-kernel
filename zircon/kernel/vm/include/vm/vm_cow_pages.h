// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_

#include <assert.h>
#include <lib/page/size.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/array.h>
#include <fbl/canary.h>
#include <fbl/enum_bits.h>
#include <fbl/macros.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <vm/page_source.h>
#include <vm/pmm.h>
#include <vm/pmm_node.h>
#include <vm/stream_size_manager.h>
#include <vm/vm.h>
#include <vm/vm_aspace.h>
#include <vm/vm_constants.h>
#include <vm/vm_object.h>
#include <vm/vm_page_list.h>

// Forward declare these so VmCowPages helpers can accept references.
class VmObjectPaged;
class DiscardableVmoTracker;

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

  // Internal-only flags:
  kHidden = (1u << 3),

  kInternalOnlyMask = kHidden,
};
FBL_ENABLE_ENUM_BITS(VmCowPagesOptions)

// The Rust `VmCowRange` in vm_cow_pages.rs is a `#[repr(C)]` layout-compatible mirror
// of this struct. Do not change its size or layout without updating both sides.
struct VmCowRange {
  uint64_t offset;
  uint64_t len;

  constexpr VmCowRange() : offset(0), len(0) {}
  constexpr VmCowRange(uint64_t offset, uint64_t len) : offset(offset), len(len) {}

  bool is_empty() const { return len == 0; }
  bool is_page_aligned() const { return IsPageRounded(offset) && IsPageRounded(len); }

  // Returns the minimal range that covers both |this| and |other|. If these ranges are disjoint
  // then the returned range will be larger than combined length of |this| and |other| in order to
  // span both using a single range.
  VmCowRange Cover(VmCowRange other) const {
    if (is_empty()) {
      return other;
    }
    if (other.is_empty()) {
      return *this;
    }
    const uint64_t start = ktl::min(offset, other.offset);
    const uint64_t end = ktl::max(offset + len, other.offset + other.len);
    return VmCowRange(start, end - start);
  }
  bool IsBoundedBy(uint64_t max) const;
};

enum class PageSourceType : uint8_t {
  // The VmCowPages is not directly backed by a page_source().
  Anonymous = 0,
  // The VmCowPages is directly backed by a contiguous page source. That has the following
  // implications:
  // * The direct page source provides specific physical pages.
  // * The direct page source (possibly with the help of the VmCowPages) provides zeroed pages.
  Contiguous,
  // The VmCowPages is directly backed by a user pager. That has the following implications:
  // * The direct page source is responsible for freeing the page content.
  // * The VmCowPages must implement dirty tracking.
  UserPager,
};

class VmCowPages;

// TODO(https://fxbug.dev/531878739): Remove once VmCowPages creation is ported to Rust.
extern "C" VmCowPages* cpp_vm_cow_pages_create(uint32_t options, uint32_t pmm_alloc_flags,
                                               uint64_t size, uint64_t lock_order);
extern "C" void cpp_vm_cow_pages_free(VmCowPages* cow);
extern "C" void* cpp_vm_cow_pages_state(VmCowPages* cow);
extern "C" __PURE DiscardableVmoTracker* cpp_vm_cow_pages_discardable_tracker(
    const VmCowPages* cow);

// Implements a copy-on-write hierarchy of pages in a VmPageList.
// VmCowPages have a life cycle where they start in an Init state to allow them to have
// initialization finished outside the constructor. A VmCowPages in the Init state may be
// destructed, although it is not allowed to have any pages put in it.
// Once transitioned to the Alive state the VmCowPages may generally be used, and must be
// explicitly transitioned to the Dead state prior to being destructed. The explicit transition
// ensures that a VmCowPages does not own any pages whilst in its destructor, and hence while the
// object is unreachable due to having a ref count of 0.
class VmCowPages final : public fbl::RefCountedUpgradeable<VmCowPages> {
 public:
  static zx_status_t Create(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                            ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker,
                            fbl::RefPtr<VmCowPages>* cow_pages);

  static zx_status_t CreateExternal(fbl::RefPtr<PageSource> src, VmCowPagesOptions options,
                                    uint64_t size, fbl::RefPtr<VmCowPages>* cow_pages);

  // Define the lock retrieval functions differently depending on whether we should be returning a
  // local lock instance, or the common one in the hierarchy_state_ptr. Due to the TA_RET_CAP
  // statements we cannot perform |if constexpr| or equivalent indirection in the function body, and
  // must have two completely different function definitions.
  // In the absence of a local lock it is assumed, and enforced in vm_object_lock.h, that there is a
  // shared lock in the hierarchy state. If there is both a local and a shared lock then the local
  // lock is to be used for the improved lock tracking.
  Lock<CriticalMutex>* lock() const TA_RET_CAP(lock_) { return &lock_; }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(lock_) { return lock_; }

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

  bool is_discardable() const { return !!discardable_tracker_; }

  // Sets the VmObjectPaged backlink for this copy-on-write node.
  // Currently it is assumed that all nodes always have backlinks with the 1:1 hierarchy mapping,
  // unless this is a hidden node.
  void set_paged_backlink_locked(VmObjectPaged* ref) TA_REQ(lock()) { paged_ref_ = ref; }

  VmObjectPaged* get_paged_backlink_locked() const TA_REQ(lock()) { return paged_ref_; }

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

  // Walks all the descendants in a preorder traversal. Stops if func returns anything other than
  // ZX_OK.
  using DebugForEachDescendantFunction =
      fit::inline_function<zx_status_t(VmCowPages* cow, uint depth)>;
  zx_status_t DebugForEachDescendant(DebugForEachDescendantFunction visit);

  bool DebugIsPage(uint64_t offset) const;
  bool DebugIsMarker(uint64_t offset) const;
  uint32_t DebugGetMarkerShareCount(uint64_t offset) const;
  bool DebugIsParentContent(uint64_t offset) const;
  bool DebugIsEmpty(uint64_t offset) const;
  vm_page_t* DebugGetPage(uint64_t offset) const TA_EXCL(lock());

  // Exposed for testing.
  DiscardableVmoTracker* DebugGetDiscardableTracker() const { return discardable_tracker_.get(); }

  bool DebugIsHighMemoryPriority() const TA_EXCL(lock());

  // See DiscardableVmoTracker::DebugDiscardablePageCounts().
  struct DiscardablePageCounts {
    uint64_t locked;
    uint64_t unlocked;
  };

  // Returns the parent of this cow pages, may be null. Generally the parent should never be
  // directly accessed externally, but this exposed specifically for tests.
  fbl::RefPtr<VmCowPages> DebugGetParent() const TA_EXCL(lock());

  // Potentially transitions from Alive->Dead if the cow pages is unreachable (i.e. has no
  // paged_ref_ and no children), iteratively transitioning any newly unreachable ancestors. Used by
  // VmObjectPaged when it unlinks the paged_ref_, prior to dropping the RefPtr.
  // TODO(https://fxbug.dev/531878739): Remove once VmObjectPaged::DestructorHelper is ported to
  // Rust.
  void MaybeDeadTransition() TA_EXCL(lock());

  // Returns an appropriate PmmOptDelayReuse value for use when freeing pages from this object.
  PmmOptDelayReuse should_delay_reuse_on_free() const;

  // Test-only interface to get the current populated slots count.
  //
  // This method panics if the kernel is built without support for the functional continuous
  // attribution tracker (EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED).
  uint32_t DebugGetPopulatedSlotsCount() const;

 private:
  // private constructor (use Create...())
  VmCowPages(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
             fbl::RefPtr<PageSource> page_source,
             ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker, uint64_t lock_order);

  ~VmCowPages();

  friend class fbl::RefPtr<VmCowPages>;
  friend VmCowPages* ::cpp_vm_cow_pages_create(uint32_t options, uint32_t pmm_alloc_flags,
                                               uint64_t size, uint64_t lock_order);
  friend void ::cpp_vm_cow_pages_free(VmCowPages*);
  friend void* ::cpp_vm_cow_pages_state(VmCowPages* cow);
  friend DiscardableVmoTracker* ::cpp_vm_cow_pages_discardable_tracker(const VmCowPages* cow);

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmCowPages);

  // A hidden VmCowPages has no associated VMO.
  bool is_hidden() const;

  PageSourceType page_source_type() const;

  VmCowPagesOptions options() const;
  void AssertCanary() const;
  OpaqueStorage<kVmCowPagesStateSize, kVmCowPagesStateAlign> opaque_storage_;

  mutable LOCK_DEP_INSTRUMENT(VmCowPages, CriticalMutex, lockdep::LockFlagsNestable) lock_;

  // When acquiring multiple locks they must be acquired in order from lowest to highest. To support
  // unidirectional clones, where nodes gain new children, and bidirectional clones, where nodes
  // gain new parents, lock ordering is determined using the following scheme:
  //  * A node with a page source, as it will always be the root, is given the highest order of
  //    kLockOrderRoot.
  //  * The first anonymous node in a chain is given the a lock order in the middle of
  //    kLockOrderFirstAnon. This is nodes such as:
  //    - Direct child of a root page source node.
  //    - Direct Child of a hidden node.
  //    - New anonymous root node.
  //  * Children of visible anonymous nodes, i.e. unidirectional clones of a non-hidden non pager
  //    backed node, take their parents lock order minus the kLockOrderDelta.
  //  * Hidden nodes take either kLockOrderRoot, if they are becoming the root node, or their
  //    parents lock order minus the kLockOrderDelta.
  // The goal of this scheme is to provide room in the numbering for both unidirectional children
  // to grow down at the bottom, and hidden nodes to grow down in the middle, without colliding. If
  // children of hidden nodes did not start at kLockOrderFirstAnon, but instead just took a minimum
  // lock order, then a collision would occur if:
  //  1. A pager backed node is created that then has a hidden node below it, with two anonymous
  //     leaf nodes below it.
  //  2. A new clone is created from one of those leafs that can hang directly off the hidden node.
  //  3. Both the original leaf nodes are closed, merging the remaining child with the hidden node.
  //  4. A unidirectional clone is now created from what is now a unidirectional hierarchy.
  // Here, space is needed to grow down, as we have effectively found a way to promote a leaf child
  // of a hidden node to being part of a unidirectional clone chain.
  //
  // Having a non-contiguous numbering allows for using an alternate lock ordering scheme during
  // clone construction and dead transitions. When creating new nodes since there are no other
  // references the lock cannot be held and so we cannot deadlock. However we still need to provide
  // a lock order to satisfy lockdep. Here the gaps created by kLockOrderDelta can be used as the
  // order for these newly created nodes.
  //
  // During a dead transition we potentially need to hold locks of three nodes: the parent node and
  // two of its children. Here the order is that the children must be acquired in list order, and
  // then the parent. When acquiring the second child, since its lock order would be equal to the
  // first child, the guaranteed gap between the first child and the parent lock order is used
  // instead.
  static constexpr uint64_t kLockOrderDelta = 3;
  static constexpr uint64_t kLockOrderRoot = UINT64_MAX - kLockOrderDelta;
  static constexpr uint64_t kLockOrderFirstAnon = UINT64_MAX / 2;

  // Parent of this node (may be null). The reference itself is owned by the Rust state.
  VmCowPages* parent_locked() const TA_REQ(lock());
  // The page source, if any.
  PageSource* page_source() const;

  const VmPageList& page_list_locked() const TA_REQ(lock());

  // Reference back to a VmObjectPaged, which should be valid at all times after creation until the
  // VmObjectPaged has been destroyed, unless this is a hidden node. We use this in places where we
  // have access to the VmCowPages and need to look up the "owning" VmObjectPaged for some
  // information, e.g. when deduping zero pages, for performing cache or mapping updates, for
  // inserting references to the reference list.
  //
  // This is a raw pointer to avoid circular references, the VmObjectPaged destructor needs to
  // update it.
  VmObjectPaged* paged_ref_ TA_GUARDED(lock()) = nullptr;

  // Non-null if this is a discardable VMO.
  const ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker_;

  uint64_t parent_offset_locked() const TA_REQ(lock());
  uint64_t parent_limit_locked() const TA_REQ(lock());

  uint32_t children_list_len_locked() const TA_REQ(lock());
  bool pager_stats_modified_locked() const TA_REQ(lock());
  void set_pager_stats_modified_locked(bool v) TA_REQ(lock());
  bool ever_pinned() const;
};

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
void rust_vm_cow_pages_state_init(void* storage, uint32_t pmm_alloc_flags, uint32_t options,
                                  uint64_t size, PageSource* page_source, uint64_t lock_order);
void rust_vm_cow_pages_destruct(VmCowPages* cow);
// TODO(https://fxbug.dev/531878739): Remove once VmObjectPaged::DestructorHelper is ported to Rust.
void rust_vm_cow_pages_maybe_dead_transition(VmCowPages* cow);
void rust_vm_cow_pages_assert_canary(const VmCowPages* cow);
__PURE uint32_t rust_vm_cow_pages_options(const VmCowPages* cow);
__PURE uint64_t rust_vm_cow_pages_size_locked(const VmCowPages* cow);
__PURE uint64_t rust_vm_cow_pages_parent_offset_locked(const VmCowPages* cow);
__PURE uint64_t rust_vm_cow_pages_parent_limit_locked(const VmCowPages* cow);
const VmPageList* rust_vm_cow_pages_page_list_locked(const VmCowPages* cow);
__PURE uint32_t rust_vm_cow_pages_children_list_len_locked(const VmCowPages* cow);
__PURE bool rust_vm_cow_pages_pager_stats_modified_locked(const VmCowPages* cow);
void rust_vm_cow_pages_set_pager_stats_modified_locked(const VmCowPages* cow, bool v);
bool rust_vm_cow_pages_ever_pinned(const VmCowPages* cow);
__PURE bool rust_vm_cow_pages_has_no_children_locked(const VmCowPages* cow);
void rust_vm_cow_pages_transition_to_alive_locked(const VmCowPages* cow);
__PURE bool rust_vm_cow_pages_is_hidden(const VmCowPages* cow);
// |visit_fn| points at the C++ VmCowPages::DebugForEachDescendantFunction, which Rust invokes
// through cpp_vm_cow_pages_call_descendant_fn.
zx_status_t rust_vm_cow_pages_debug_for_each_descendant(VmCowPages* cow, void* visit_fn);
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
bool rust_vm_cow_pages_debug_is_page(const VmCowPages* cow, uint64_t offset);
bool rust_vm_cow_pages_debug_is_marker(const VmCowPages* cow, uint64_t offset);
uint32_t rust_vm_cow_pages_debug_get_marker_share_count(const VmCowPages* cow, uint64_t offset);
bool rust_vm_cow_pages_debug_is_parent_content(const VmCowPages* cow, uint64_t offset);
bool rust_vm_cow_pages_debug_is_empty(const VmCowPages* cow, uint64_t offset);
vm_page_t* rust_vm_cow_pages_debug_get_page(const VmCowPages* cow, uint64_t offset);
bool rust_vm_cow_pages_debug_is_high_memory_priority(const VmCowPages* cow);
uint32_t rust_vm_cow_pages_debug_get_populated_slots_count(const VmCowPages* cow);
PmmOptDelayReuse rust_vm_cow_pages_should_delay_reuse_on_free(const VmCowPages* cow);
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
__PURE VmCowPages* rust_vm_cow_pages_parent_locked(const VmCowPages* cow);
__PURE PageSource* rust_vm_cow_pages_page_source(const VmCowPages* cow);
__PURE PageSourceType rust_vm_cow_pages_page_source_type(const VmCowPages* cow);
VmCowPages* rust_vm_cow_pages_debug_get_parent(const VmCowPages* cow);
}

inline void VmCowPages::AssertCanary() const { rust_vm_cow_pages_assert_canary(this); }
inline VmCowPagesOptions VmCowPages::options() const {
  return static_cast<VmCowPagesOptions>(rust_vm_cow_pages_options(this));
}

inline uint32_t VmCowPages::children_list_len_locked() const {
  return rust_vm_cow_pages_children_list_len_locked(this);
}
inline uint64_t VmCowPages::size_locked() const { return rust_vm_cow_pages_size_locked(this); }
inline uint64_t VmCowPages::parent_offset_locked() const {
  return rust_vm_cow_pages_parent_offset_locked(this);
}
inline uint64_t VmCowPages::parent_limit_locked() const {
  return rust_vm_cow_pages_parent_limit_locked(this);
}
inline const VmPageList& VmCowPages::page_list_locked() const {
  return *rust_vm_cow_pages_page_list_locked(this);
}
inline bool VmCowPages::pager_stats_modified_locked() const {
  return rust_vm_cow_pages_pager_stats_modified_locked(this);
}
inline void VmCowPages::set_pager_stats_modified_locked(bool v) {
  rust_vm_cow_pages_set_pager_stats_modified_locked(this, v);
}
inline bool VmCowPages::ever_pinned() const { return rust_vm_cow_pages_ever_pinned(this); }
inline void VmCowPages::TransitionToAliveLocked() {
  rust_vm_cow_pages_transition_to_alive_locked(this);
}
inline void VmCowPages::MaybeDeadTransition() { rust_vm_cow_pages_maybe_dead_transition(this); }
inline bool VmCowPages::has_no_children_locked() const {
  return rust_vm_cow_pages_has_no_children_locked(this);
}
inline bool VmCowPages::is_hidden() const { return rust_vm_cow_pages_is_hidden(this); }
inline zx_status_t VmCowPages::DebugForEachDescendant(DebugForEachDescendantFunction visit) {
  return rust_vm_cow_pages_debug_for_each_descendant(this, &visit);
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
inline bool VmCowPages::DebugIsPage(uint64_t offset) const {
  return rust_vm_cow_pages_debug_is_page(this, offset);
}
inline bool VmCowPages::DebugIsMarker(uint64_t offset) const {
  return rust_vm_cow_pages_debug_is_marker(this, offset);
}
inline uint32_t VmCowPages::DebugGetMarkerShareCount(uint64_t offset) const {
  return rust_vm_cow_pages_debug_get_marker_share_count(this, offset);
}
inline bool VmCowPages::DebugIsParentContent(uint64_t offset) const {
  return rust_vm_cow_pages_debug_is_parent_content(this, offset);
}
inline bool VmCowPages::DebugIsEmpty(uint64_t offset) const {
  return rust_vm_cow_pages_debug_is_empty(this, offset);
}
inline vm_page_t* VmCowPages::DebugGetPage(uint64_t offset) const {
  return rust_vm_cow_pages_debug_get_page(this, offset);
}
inline bool VmCowPages::DebugIsHighMemoryPriority() const {
  return rust_vm_cow_pages_debug_is_high_memory_priority(this);
}
inline uint32_t VmCowPages::DebugGetPopulatedSlotsCount() const {
  return rust_vm_cow_pages_debug_get_populated_slots_count(this);
}
inline PmmOptDelayReuse VmCowPages::should_delay_reuse_on_free() const {
  return rust_vm_cow_pages_should_delay_reuse_on_free(this);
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
inline VmCowPages* VmCowPages::parent_locked() const {
  return rust_vm_cow_pages_parent_locked(this);
}
inline PageSource* VmCowPages::page_source() const { return rust_vm_cow_pages_page_source(this); }
inline PageSourceType VmCowPages::page_source_type() const {
  return rust_vm_cow_pages_page_source_type(this);
}
inline fbl::RefPtr<VmCowPages> VmCowPages::DebugGetParent() const {
  return fbl::ImportFromRawPtr(rust_vm_cow_pages_debug_get_parent(this));
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
