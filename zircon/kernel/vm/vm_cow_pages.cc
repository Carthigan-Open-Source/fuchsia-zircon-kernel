// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_cow_pages.h"

#include <lib/arch/intrin.h>
#include <lib/fit/defer.h>
#include <lib/page/size.h>
#include <trace.h>

#include <cstdint>

#include <kernel/range_check.h>
#include <ktl/type_traits.h>
#include <ktl/utility.h>
#include <vm/compression.h>
#include <vm/discardable_vmo_tracker.h>
#include <vm/fault.h>
#include <vm/page.h>
#include <vm/pmm.h>
#include <vm/vm_object.h>
#include <vm/vm_object_paged.h>
#include <vm/vm_page_list.h>

#include "ktl/optional.h"
#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

#define CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(x)                                 \
  do {                                                                              \
    if (LK_DEBUGLEVEL > 2 && EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED) { \
      ASSERT(x);                                                                    \
    }                                                                               \
  } while (0)

namespace {

template <typename T>
uint32_t GetShareCount(T p) {
  DEBUG_ASSERT(p->IsPageOrRef() || p->IsMarker());

  uint32_t share_count = 0;
  if (p->IsPage()) {
    share_count = p->Page()->object.share_count;
  } else if (p->IsReference()) {
    share_count = Pmm::Node().GetPageCompression()->GetMetadata(p->Reference());
  } else if (p->IsMarker()) {
    share_count = p->GetMarkerShareCount();
  }

  return share_count;
}

void InitializeVmPage(vm_page_t* p) { rust_vm_cow_pages_initialize_vm_page(p); }

inline uint64_t CheckedAdd(uint64_t a, uint64_t b) {
  uint64_t result;
  bool overflow = add_overflow(a, b, &result);
  DEBUG_ASSERT(!overflow);
  return result;
}

inline uint64_t ClampedLimit(uint64_t offset, uint64_t limit, uint64_t max_limit) {
  // Return a clamped `limit` value such that `offset + clamped_limit <= max_limit`.
  // If `offset > max_limit` to begin with, then clamp `limit` to 0 to avoid underflow.
  //
  // This is typically used to update a child node's parent limit when its parent is resized or the
  // child moves to a new parent. This guaranatees that the child cannot see any ancestor content
  // beyond what it could before the resize or move operation.
  uint64_t offset_limit = CheckedAdd(offset, limit);
  return ktl::max(ktl::min(offset_limit, max_limit), offset) - offset;
}

ktl::optional<vm_page_t*> MaybeDecompressReference(VmCompression* compression,
                                                   VmCompression::CompressedRef ref) {
  if (auto maybe_page_and_metadata = compression->MoveReference(ref)) {
    InitializeVmPage(maybe_page_and_metadata->page);
    // Ensure the share count is propagated from the compressed page.
    maybe_page_and_metadata->page->object.share_count = maybe_page_and_metadata->metadata;

    return maybe_page_and_metadata->page;
  }

  return ktl::nullopt;
}

void FreeReference(VmPageOrMarker::ReferenceValue content) {
  VmCompression* compression = Pmm::Node().GetPageCompression();
  DEBUG_ASSERT(compression);
  compression->Free(content);
}

}  // namespace

// Helper for walking up a VmCowPages hierarchy where the start node is locked, and the immediate
// parent may or may not be locked.
class LockedParentWalker {
 public:
  // Construct the parent walker with a reference to a LockedPtr of any locked parent. The
  // referenced LockedPtr can be empty if the immediate parent is either not locked, or does not
  // exist. It is the callers responsibility to ensure the LockedPtr lives long enough.
  explicit LockedParentWalker(const VmCowPages::LockedPtr& maybe_locked_parent)
      : pre_locked_parent_(maybe_locked_parent) {}

  // Returns a locked reference to the current node in the walk. The TA_ASSERT is deemed correct as
  // all code paths return a `LockedPtr::locked*` method, that themselves have a TA_ASSERT.
  VmCowPages& current(VmCowPages* self) const TA_REQ(self->lock()) TA_ASSERT(current(self).lock()) {
    if (current_is_pre_locked_parent_) {
      return pre_locked_parent_.locked();
    }
    return current_.locked_or(self);
  }
  const VmCowPages& current(const VmCowPages* self) const TA_REQ(self->lock())
      TA_ASSERT(current(self).lock()) {
    if (current_is_pre_locked_parent_) {
      return pre_locked_parent_.locked();
    }
    return current_.locked_or(self);
  }

  // Resets the walker to its initial state, allowing for a new walk.
  void reset() {
    current_.release();
    current_is_pre_locked_parent_ = false;
  }

  // Walk up the hierarchy, changing the current node to the current nodes parent. It is an error to
  // call this if current has no parent.
  void WalkUp(const VmCowPages* self) TA_REQ(self->lock()) {
    VmCowPages* next = current(self).parent_locked();
    DEBUG_ASSERT(next);
    // If the next node in the chain matches the pre locked parent, then use that, otherwise move
    // current_ up and acquire the lock.
    if (next == pre_locked_parent_.get()) {
      // Double check that the pre_locked_parent_ is actually the immediate parent.
      DEBUG_ASSERT(self->parent_locked() == next);
      current_is_pre_locked_parent_ = true;
    } else {
      current_is_pre_locked_parent_ = false;
      current_ = VmCowPages::LockedPtr(next, next->lock_order());
    }
  }

 private:
  // Tracks whether a call to |current| should return the |pre_locked_locked_parent_|, or the normal
  // |current_| tracker.
  bool current_is_pre_locked_parent_ = false;
  const VmCowPages::LockedPtr& pre_locked_parent_;
  VmCowPages::LockedPtr current_;
};

// Helper class for collecting pages to performed batched Removes from the page queue to not incur
// its spinlock overhead for every single page. Pages that it removes from the page queue get placed
// into a provided list. Note that pages are not moved into the list until *after* Flush has been
// called and Flush must be called prior to object destruction.
//
// This class has a large internal array and should be marked uninitialized.
class BatchPQRemove {
 public:
  explicit BatchPQRemove(ScopedPageFreedList& freed_list) : freed_list_(freed_list) {}
  ~BatchPQRemove() { DEBUG_ASSERT(count_ == 0); }
  DISALLOW_COPY_AND_ASSIGN_ALLOW_MOVE(BatchPQRemove);

  // Add a page to the batch set. Automatically calls |Flush| if the limit is reached.
  void Push(vm_page_t* page) {
    DEBUG_ASSERT(page);
    ASSERT(page->object.pin_count == 0);
    DEBUG_ASSERT(count_ < kMaxPages);
    if (count_ != 0 && page->is_loaned() != is_loaned_) {
      Flush();
    }
    if (count_ == 0) {
      is_loaned_ = page->is_loaned();
    }

    pages_[count_] = page;
    count_++;
    if (count_ == kMaxPages) {
      Flush();
    }
  }

  // Removes any content from the supplied |page_or_marker| and either calls |Push| or otherwise
  // frees it. Always leaves the |page_or_marker| in the empty state.
  // Automatically calls |Flush| if the limit on pages is reached.
  void PushContent(VmPageOrMarker* page_or_marker) {
    if (page_or_marker->IsPage()) {
      Push(page_or_marker->ReleasePage());
    } else if (page_or_marker->IsReference()) {
      // TODO(https://fxbug.dev/42138396): Consider whether it is worth batching these.
      FreeReference(page_or_marker->ReleaseReference());
    } else {
      *page_or_marker = VmPageOrMarker::Empty();
    }
  }

  // Performs |Remove| on any pending pages. This allows you to know that all pages are in the
  // original list so that you can do operations on the list.
  void Flush() {
    if (count_ > 0) {
      if (is_loaned_) {
        Pmm::Node().BeginFreeLoanedArray(
            pages_, count_,
            [](vm_page_t** pages, size_t count, VmPageDoublyLinkedList* free_list) {
              pmm_page_queues()->RemoveArrayIntoList(pages, count, free_list);
            },
            freed_list_.Flph());
      } else {
        pmm_page_queues()->RemoveArrayIntoList(pages_, count_, freed_list_.List());
        freed_count_ += count_;
      }
      count_ = 0;
    }
  }

  // Returns the number of pages that were added to |freed_list_| by calls to Flush(). The
  // |freed_count_| counter keeps a running count of freed pages as they are removed and added to
  // |freed_list_|, avoiding having to walk |freed_list_| to compute its length.
  size_t freed_count() const { return freed_count_; }

 private:
  // The value of 32 was chosen as there is minimal performance gains originally measured by using
  // higher values. There is an incentive on this being as small as possible due to this typically
  // being created on the stack, and our stack space is limited.
  static constexpr size_t kMaxPages = 32;

  size_t count_ = 0;
  size_t freed_count_ = 0;
  vm_page_t* pages_[kMaxPages];
  ScopedPageFreedList& freed_list_;
  bool is_loaned_ = false;
};

// Helper class for collecting pages to perform batched calls of |ChangeObjectOffset| on the page
// queue in order to avoid incurring its spinlock overhead for every single page. Note that pages
// are not modified until *after* Flush has been called and Flush must be called prior to object
// destruction.
//
// This class has a large internal array and should be marked uninitialized.
class BatchPQUpdateBacklink {
 public:
  explicit BatchPQUpdateBacklink(VmCowPages* object) : object_(object) {}
  ~BatchPQUpdateBacklink() { DEBUG_ASSERT(count_ == 0); }
  DISALLOW_COPY_AND_ASSIGN_ALLOW_MOVE(BatchPQUpdateBacklink);

  // Add a page to the batch set. Automatically calls |Flush| if the limit is reached.
  void Push(vm_page_t* page, uint64_t offset) {
    DEBUG_ASSERT(page);
    DEBUG_ASSERT(count_ < kMaxPages);

    pages_[count_] = page;
    offsets_[count_] = offset;
    count_++;

    if (count_ == kMaxPages) {
      Flush();
    }
  }

  // Performs |ChangeObjectOffset| on any pending pages.
  void Flush() {
    if (count_ > 0) {
      pmm_page_queues()->ChangeObjectOffsetArray(pages_, object_, offsets_, count_);
      count_ = 0;
    }
  }

 private:
  // Batch size is selected to balance performance and size of the object that gets allocated on the
  // stack.
  static constexpr size_t kMaxPages = 64;

  VmCowPages* object_ = nullptr;

  size_t count_ = 0;
  vm_page_t* pages_[kMaxPages];
  uint64_t offsets_[kMaxPages];
};

bool VmCowRange::IsBoundedBy(uint64_t max) const { return InRange(offset, len, max); }

VmCowPages::VmCowPages(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                       fbl::RefPtr<PageSource> page_source,
                       ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker,
                       uint64_t lock_order)
    : discardable_tracker_(ktl::move(discardable_tracker)) {
  rust_vm_cow_pages_state_init(&opaque_storage_, pmm_alloc_flags, static_cast<uint32_t>(options),
                               size, fbl::ExportToRawPtr(&page_source), lock_order);
}

void VmCowPages::MaybeDeadTransition() {
  Guard<CriticalMutex> guard{AssertOrderedLock, lock(), lock_order()};
  // With the lock now held check if we even need to do a dead transition.
  if (!should_dead_transition_locked()) {
    return;
  }
  // If no parent, then there can be no sibling, so we can transition directly without allocating
  // parent/sibling LockedPtrs or walking ancestors.
  if (likely(!parent_locked())) {
    DeadTransitionRootLocked();
    return;
  }
  MaybeDeadTransitionWithParent(guard.take());
}

void VmCowPages::MaybeDeadTransitionWithParent(Guard<CriticalMutex>::Adoptable adopt) {
  bool retry = false;
  fbl::RefPtr<VmCowPages> deferred = MaybeDeadTransitionWithParentSingle(ktl::move(adopt), &retry);
  VmCowPages* cur = retry ? this : deferred.get();
  while (cur) {
    Guard<CriticalMutex> guard{AssertOrderedLock, cur->lock(), cur->lock_order()};
    if (!cur->should_dead_transition_locked()) {
      return;
    }
    if (!cur->parent_locked()) {
      cur->DeadTransitionRootLocked();
      return;
    }
    retry = false;
    fbl::RefPtr<VmCowPages> next = cur->MaybeDeadTransitionWithParentSingle(guard.take(), &retry);
    if (!retry) {
      deferred = ktl::move(next);
      cur = deferred.get();
    }
  }
}

fbl::RefPtr<VmCowPages> VmCowPages::MaybeDeadTransitionWithParentSingle(
    Guard<CriticalMutex>::Adoptable adopt, bool* out_retry) {
  // We perform a dead transition if |should_dead_transition_locked| is true, but in order to do the
  // transition we require holding multiple locks. Due to races with either other attempts at dead
  // transitions, or other creation and deletions modifying the tree, the caller may need to retry
  // the lock acquisitions until we can get a stable snapshot.
  // The purpose of acquiring all the locks here is to ensure that once we begin a dead transition
  // we can continuously hold all the locks that lead to that decision (namely our own), otherwise
  // we would need to reason about our state potentially changing mid way through after dropping our
  // lock.
  // The locks we need to be holding to do a dead transition are: our own, our parent (if we have
  // one) and our sibling (if we have one). The sibling is a bit nuanced as we generally only want
  // the right sibling (i.e. next in parents child list), and if no right sibling can skip. The
  // exception being when our parent is hidden and has exactly two children, in which case the left
  // sibling is required to perform the hidden parent merge step.
  fbl::RefPtr<VmCowPages> sibling_ref;
  VmCowPages* parent_raw;
  // Use a subscope as we potentially need to drop and then reacquire the locks.
  {
    Guard<CriticalMutex> guard{AdoptLock, lock(), ktl::move(adopt)};
    // Callers verify |should_dead_transition_locked()| and |parent_| under |lock()| and transfer
    // the held lock here without dropping it.
    DEBUG_ASSERT(should_dead_transition_locked());
    DEBUG_ASSERT(parent_locked());
    LockedPtr parent(parent_locked());
    // If we are the only child, then no need to check for siblings.
    if (parent.locked().children_list_len_locked() == 1) {
      return DeadTransitionLocked(parent, LockedPtr());
    }
    // First check if there is a sibling to our right.
    VmCowPages* next_sibling = parent.locked().next_sibling_locked(this);
    if (next_sibling) {
      // We found a sibling to our right, and so we can acquire its lock without dropping our own.
      // However, we do need to drop the parent lock to do so. To do this we take a RefPtr to the
      // sibling to ensure it stays alive, before dropping the parent lock, acquiring the sibling
      // lock and reacquiring the parent lock. A new LockedPtr is used for the parent acquisition
      // simply to allow the default destruction order to correctly release the locks in order.
      sibling_ref = fbl::MakeRefPtrUpgradeFromRaw(next_sibling, parent.locked().lock());
      parent.release();
      LockedPtr sibling = LockedPtr(sibling_ref.get(), lock_order() + 1);
      LockedPtr parent2(parent_locked());
      // We have continuously held our lock, so we know that parent_ is unchanged for us, but
      // check if this is still our sibling or not by recalculating and comparing.
      next_sibling = parent2.locked().next_sibling_locked(this);
      if (!next_sibling || sibling.get() != next_sibling) {
        // We raced and this sibling has gone away. Signal the caller to retry from the top.
        *out_retry = true;
        return nullptr;
      }
      return DeadTransitionLocked(parent2, sibling);
    }
    // There is no right sibling, so check if we need to get the left sibling. The left sibling is
    // needed only if the parent is hidden and we are one of exactly two children.
    if (!parent->is_hidden() || parent.locked().children_list_len_locked() != 2) {
      return DeadTransitionLocked(parent, LockedPtr());
    }
    // Create a RefPtr to hold the sibling alive and stash the current raw value of parent_ (so we
    // can detect any races later) then drop all the locks.
    sibling_ref =
        fbl::MakeRefPtrUpgradeFromRaw(parent.locked().first_child_locked(), parent.locked().lock());
    DEBUG_ASSERT(sibling_ref.get() != this);
    parent_raw = parent_locked();
  }

  // Reacquire the locks, sibling first as it is to the 'left' in list order.
  LockedPtr sibling = LockedPtr(sibling_ref.get());
  // We could have the same lock order as our sibling, so we use the gap in the lock orders to
  // acquire.
  Guard<CriticalMutex> guard{AssertOrderedLock, lock(), sibling_ref->lock_order() + 1};
  // With our lock reacquired, check that this still needs a dead transition, as it could already
  // have been done by someone else.
  if (!should_dead_transition_locked()) {
    return nullptr;
  }

  // With both us and our sibling locked check that they are indeed still our sibling by ensuring
  // we both have the same original parent. This check failing would imply that our sibling got
  // dead transitioned and we merged with the parent. We might still need a dead transition, but
  // the locks we need are now all different so we just retry from the top.
  if (parent_locked() != parent_raw || sibling.locked().parent_locked() != parent_raw) {
    *out_retry = true;
    return nullptr;
  }
  LockedPtr parent(parent_locked());
  // Even if parent didn't change it could have gained new children and we might be needing to
  // acquire a right sibling instead. For simplicity just retry.
  if (parent.locked().children_list_len_locked() != 2) {
    *out_retry = true;
    return nullptr;
  }

  return DeadTransitionLocked(parent, sibling);
}

void VmCowPages::DeadTransitionRootLocked() {
  // Root-only fast path of DeadTransitionLocked; see DeadTransitionLocked for general lifecycle
  // and locking details.
  DEBUG_ASSERT(!parent_locked());
  AssertCanary();
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Alive);
  set_life_cycle_locked(LifeCycle::Dying);

  // Close any PageSource before removing pages (see DeadTransitionLocked).
  if (PageSource* ps = page_source()) {
    ps->Close();
  }

  // With no mappings or children referencing us, our priority count must be zero.
  DEBUG_ASSERT(high_priority_count_locked() == 0);
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  if (!is_hidden()) {
    // Clear out all pages and references in our page list.
    __UNINITIALIZED ScopedPageFreedList freed_list;
    ReleaseAllOwnedPagesRootLocked(freed_list);
    freed_list.FreePages(this);
    DEBUG_ASSERT(page_list_locked().IsEmpty());
  } else {
    // All pages, references, and markers should have been cleaned up when this hidden node's
    // children went away (or merged into its remaining child).
    DEBUG_ASSERT(page_list_locked().HasNoPageRefOrMarker());
    page_list_locked().Clear();
  }

  // Unlike DeadTransitionLocked where RemoveChildLocked cleans up any cursors, here we have no
  // parent and must erase from any cursor lists directly. As we have no parent and cannot have
  // children the root and current cursor lists must be equivalent, so we only need to process one.
  rust_vm_cow_pages_cursors_erase_locked(this);
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Dying);
  set_life_cycle_locked(LifeCycle::Dead);
}

fbl::RefPtr<VmCowPages> VmCowPages::DeadTransitionLocked(const LockedPtr& parent,
                                                         const LockedPtr& sibling) {
  AssertCanary();
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Alive);
  // Change our life cycle to the dying state so that if we need to drop the lock no other attempts
  // are made at performing a DeadTransition.
  set_life_cycle_locked(LifeCycle::Dying);

  // Close any PageSource. It does not matter if we do this before or after removing the pages, as
  // we hold the lock continuously, but it makes more sense (and is slightly more efficient for the
  // PhysicalPageProvider) to notify the close before.
  if (PageSource* ps = page_source()) {
    ps->Close();
  }

  // To prevent races with a hidden parent creation or merging, it is necessary to hold the lock
  // over the is_hidden and parent_ check and into the subsequent removal call.

  // At the point of destruction we should no longer have any mappings or children still
  // referencing us, and by extension our priority count must therefore be back to zero.
  DEBUG_ASSERT(high_priority_count_locked() == 0);
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  if (!is_hidden()) {
    // Clear out all content that we can see. This means dropping references to any pages in our
    // parents, as well as removing any pages in our own page list.
    __UNINITIALIZED ScopedPageFreedList freed_list;
    ReleaseOwnedPagesLocked(0, parent, freed_list);
    freed_list.FreePages(this);
    DEBUG_ASSERT(page_list_locked().IsEmpty());
  } else {
    // All pages, references, and markers should have been cleaned up when this hidden node's
    // children went away (or merged into its remaining child).
    DEBUG_ASSERT(page_list_locked().HasNoPageRefOrMarker());
    page_list_locked().Clear();
  }

  DEBUG_ASSERT(parent_locked());
  DEBUG_ASSERT(parent.get() == parent_locked());
  parent.locked().RemoveChildLocked(this, sibling);

  // We removed a child from the parent, and so it may also need to be cleaned.
  // Avoid recursing destructors and dead transitions when we delete our parent by using the
  // deferred deletion method, i.e. return the parent_ and have the caller call dead transition
  // on it.
  fbl::RefPtr<VmCowPages> deferred = take_parent_locked();

  rust_vm_cow_pages_debug_assert_cursor_lists_empty_locked(this);

  // Due to the potential lock dropping earlier double check our life_cycle_ is what we expect.
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Dying);
  set_life_cycle_locked(LifeCycle::Dead);
  return deferred;
}

VmCowPages::~VmCowPages() {
  // Most of the explicit cleanup happens in DeadTransition() with asserts and some remaining
  // cleanup happening here in the destructor.
  AssertCanary();
  DEBUG_ASSERT(page_list_locked().HasNoPageRefOrMarker());
  DEBUG_ASSERT(pending_child_range_updates_locked() == 0);

  if constexpr (EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED) {
    const uint32_t tracked_slots = continuous_attribution_tracker_locked().FetchCurrent();
    // This assertion is likely to fail when there is untracked removal of content: removal of
    // pages, references, or parent content markers from the page_list_ that are not paired with
    // updates to the continuous_attribution_tracker_.
    DEBUG_ASSERT_MSG(tracked_slots == 0, "found nonzero tracked slots count %" PRIu32,
                     tracked_slots);
  }

  // A cow pages can only be destructed if it is either still in the Init state, suggesting
  // something when wrong with completing construction, or if it is fully in the Dead state, nothing
  // in between.
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Init || life_cycle_locked() == LifeCycle::Dead);
  // The discardable tracker is unlinked explicitly in the destructor to ensure that no RefPtrs can
  // be constructed to the VmCowPages from here. See comment in
  // DiscardableVmoTracker::DebugDiscardablePageCounts that depends upon this being here instead of
  // during the dead transition.
  if (discardable_tracker_) {
    Guard<CriticalMutex> guard{lock()};
    discardable_tracker_->RemoveFromDiscardableListLocked(lock_ref());
  }
  rust_vm_cow_pages_destruct(&opaque_storage_);
}

template <typename T>
zx_status_t VmCowPages::ForEveryOwnedMutableHierarchyPageInRangeLocked(T func, uint64_t offset,
                                                                       uint64_t size,
                                                                       const LockedPtr& parent) {
  return ForEveryOwnedHierarchyPageInRange<VmPageOrMarkerRef>(this, func, offset, size, parent);
}

template <typename T>
zx_status_t VmCowPages::RemoveOwnedHierarchyPagesInRangeLocked(T func, uint64_t offset,
                                                               uint64_t size,
                                                               const LockedPtr& parent) {
  return ForEveryOwnedHierarchyPageInRange<VmPageOrMarker*>(this, func, offset, size, parent);
}

template <typename P, typename S, typename T>
zx_status_t VmCowPages::ForEveryOwnedHierarchyPageInRange(S* self, T func, uint64_t offset,
                                                          uint64_t size, const LockedPtr& parent) {
  DEBUG_ASSERT(IsPageRounded(offset));
  DEBUG_ASSERT(IsPageRounded(size));

  uint64_t start_in_self = offset;
  uint64_t end_in_self = CheckedAdd(offset, size);
  uint64_t start_in_cur = start_in_self;
  uint64_t end_in_cur = end_in_self;

  LockedParentWalker walker(parent);

  while (start_in_self < end_in_self) {
    bool stopped_early = false;
    uint64_t parent_content_start = UINT64_MAX;
    uint64_t parent_content_end = 0;
    auto page_callback = [&](auto p, uint64_t page_offset) {
      AssertHeld(self->lock_ref());
      uint64_t cur_to_self = start_in_cur - start_in_self;
      // If we had started tracking a run of contiguous parent content then we must walk up once it
      // stops, either due to a gap or a switch to some other entry type.
      if (parent_content_end != 0 && (page_offset != parent_content_end || !p->IsParentContent())) {
        return ZX_ERR_STOP;
      }
      if (p->IsParentContent()) {
        // ParentContent markers can exist spuriously (see explanation on
        // tree_has_parent_content_markers) and so only consider walking up if within the
        // parent_limit_.
        if (page_offset < walker.current(self).parent_limit_locked()) {
          // Either adding to or starting a new contiguous parent content run.
          parent_content_start = ktl::min(parent_content_start, page_offset);
          parent_content_end = page_offset + kPageSize;
        }
        return ZX_ERR_NEXT;
      }
      zx_status_t status = func(p, &walker.current(self), page_offset - cur_to_self, page_offset);
      if (status == ZX_ERR_STOP) {
        stopped_early = true;
      }
      return status;
    };
    // For efficiency of the gap_callback we pre-calculate whether or not gaps need to be considered
    // at all. Although we could use a different kind of page_list_ iteration when not considering
    // gaps, doing so creates a code branch that causes two usages of the page_callback, which
    // greatly hurts inlining and code generation.
    // If can see into a hidden parent, and cannot use content markers to optimize the walk up, then
    // we need to consider any gaps.
    const bool consider_gaps = walker.current(self).is_parent_hidden_locked() &&
                               start_in_cur < walker.current(self).parent_limit_locked() &&
                               !walker.current(self).node_has_parent_content_markers();

    auto gap_callback = [&](uint64_t gap_start_offset, uint64_t gap_end_offset) {
      if (!consider_gaps) {
        return ZX_ERR_NEXT;
      }
      // The gap is empty, so walk up if the parent is accessible from any part of it.
      // Mark the range immediately preceding the gap as processed.
      AssertHeld(self->lock_ref());
      // Gaps will never be considered on nodes that have parent content markers, so should never be
      // in the middle of calculating a parent content run.
      DEBUG_ASSERT(parent_content_end == 0);
      if (gap_start_offset < walker.current(self).parent_limit_locked()) {
        parent_content_start = gap_start_offset;
        parent_content_end = gap_end_offset;
        return ZX_ERR_STOP;
      }
      return ZX_ERR_NEXT;
    };

    zx_status_t status = ZX_OK;
    if constexpr (ktl::is_same_v<P, VmPageOrMarker*>) {
      status = walker.current(self).page_list_locked().RemovePagesAndIterateGaps(
          page_callback, gap_callback, start_in_cur, end_in_cur);
    } else if constexpr (ktl::is_same_v<P, VmPageOrMarkerRef>) {
      status = walker.current(self).page_list_locked().ForEveryPageAndGapInRangeMutable(
          page_callback, gap_callback, start_in_cur, end_in_cur);
    } else {
      status = walker.current(self).page_list_locked().ForEveryPageAndGapInRange(
          page_callback, gap_callback, start_in_cur, end_in_cur);
    }
    if (status != ZX_OK) {
      return status;
    }

    // If the page callback wanted to stop early, then do so.
    if (stopped_early) {
      return ZX_OK;
    }

    if (parent_content_end != 0) {
      // If we found a run of parent content, either via parent content markers or from a gap, then
      // need to walk up and look for it.
      start_in_self += parent_content_start - start_in_cur;
      start_in_cur = parent_content_start + walker.current(self).parent_offset_locked();
      end_in_cur = ktl::min(parent_content_end, walker.current(self).parent_limit_locked()) +
                   walker.current(self).parent_offset_locked();
      walker.WalkUp(self);
    } else {
      // If not walk up, then mark the entire range as processed and begin another walk up from
      // `self`.
      start_in_self += end_in_cur - start_in_cur;
      start_in_cur = start_in_self;
      end_in_cur = end_in_self;
      walker.reset();
    }
  }

  return ZX_OK;
}

zx_status_t VmCowPages::Create(VmCowPagesOptions options, uint32_t pmm_alloc_flags, uint64_t size,
                               ktl::unique_ptr<DiscardableVmoTracker> discardable_tracker,
                               fbl::RefPtr<VmCowPages>* cow_pages) {
  DEBUG_ASSERT(!(options & VmCowPagesOptions::kInternalOnlyMask));
  fbl::AllocChecker ac;
  auto cow = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(options, pmm_alloc_flags, size, nullptr,
                                                            ktl::move(discardable_tracker),
                                                            kLockOrderFirstAnon));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  if (cow->discardable_tracker_) {
    cow->discardable_tracker_->InitCowPages(cow.get());
  }

  *cow_pages = ktl::move(cow);
  return ZX_OK;
}

zx_status_t VmCowPages::CreateExternal(fbl::RefPtr<PageSource> src, VmCowPagesOptions options,
                                       uint64_t size, fbl::RefPtr<VmCowPages>* cow_pages) {
  DEBUG_ASSERT(!(options & VmCowPagesOptions::kInternalOnlyMask));
  fbl::AllocChecker ac;
  auto cow = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(
      options, PMM_ALLOC_FLAG_CAN_WAIT, size, ktl::move(src), nullptr, kLockOrderRoot));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  *cow_pages = ktl::move(cow);
  return ZX_OK;
}

VmCowPages::ParentAndRange VmCowPages::FindParentAndRangeForCloneLocked(
    uint64_t offset, uint64_t size, bool parent_must_be_hidden) {
  DEBUG_ASSERT(!is_hidden());

  // The clone's parent limit starts out equal to its size, but it can't exceed the parent's size.
  // This ensures that any clone pages beyond the parent's range get initialized from zeroes.
  uint64_t parent_limit = ClampedLimit(offset, size, size_locked());

  LockedPtr parent;
  LockedPtr grandparent;

  // Walk up the hierarchy until we find the last node which can correctly be the clone's parent.
  while (VmCowPages* next_parent = parent.locked_or(this).parent_locked()) {
    grandparent = LockedPtr(next_parent);

    // `parent` will always satisfy `parent_must_be_hidden` at this point.
    //
    // If `next_parent` doesn't satisfy `parent_must_be_hidden` then we must use `parent` as the
    // clone's parent, even if it doesn't have any pages for the clone to snapshot.
    if (parent_must_be_hidden && !next_parent->is_hidden()) {
      break;
    }

    // If `parent` owns any pages in the clone's range then we muse use it as the clone's parent.
    // If we continued iterating, the clone couldn't snapshot all ancestor pages that it would be
    // able to if `this` had been the parent.
    // This will specifically walk through any parent content markers, since they indicate the
    // presence of content *above* this node, not held specifically by this node.
    if (parent_limit > 0 &&
        parent.locked_or(this).page_list_locked().AnyOwnedPagesOrIntervalsInRange(
            offset, offset + parent_limit)) {
      break;
    }

    // Before the loop the caller validated that the clone's offsets cannot overflow when projected
    // onto the root. Verify this will remain true.
    //
    // Each iteration of this loop must leave the clone's ultimate `root_parent_offset_` unchanged.
    // We will increase the clone's `offset` by the current parent's `parent_offset_` but the new
    // parent's `root_parent_offset_` is smaller by the same amount.
    DEBUG_ASSERT(CheckedAdd(grandparent.locked().root_parent_offset_locked(),
                            parent.locked_or(this).parent_offset_locked()) ==
                 parent.locked_or(this).root_parent_offset_locked());

    // To move to `next_parent` we need to translate the clone's window to be relative to it.
    //
    // The clone's last visible offset into `next_parent` cannot exceed `parent`'s parent limit, as
    // it shouldn't be able to see more pages than it could see if `parent` had been the parent.
    parent_limit = ClampedLimit(offset, parent_limit, parent.locked_or(this).parent_limit_locked());
    offset = CheckedAdd(parent.locked_or(this).parent_offset_locked(), offset);

    parent = ktl::move(grandparent);
  }

  return ParentAndRange{ktl::move(parent), ktl::move(grandparent), offset, parent_limit, size};
}

zx::result<VmCowPages::LockedRefPtr> VmCowPages::CloneNewHiddenParentLocked(
    uint64_t offset, uint64_t limit, uint64_t size, VmPageList& initial_page_list,
    AttributionTracker&& initial_page_list_tracker, const LockedPtr& parent) {
  AssertCanary();

  const VmCowPagesOptions options = inheritable_options();

  fbl::AllocChecker ac;
  LockedRefPtr cow_clone;
  // Use a sub-scope to limit visibility of cow_clone_ref as it's just a temporary.
  {
    auto cow_clone_ref = fbl::AdoptRef<VmCowPages>(new (&ac) VmCowPages(
        options, pmm_alloc_flags(), size, nullptr, nullptr, kLockOrderFirstAnon));
    if (!ac.check()) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    // As this node was just constructed we know the lock is free, use one of the lock order gap
    // values to acquire without a lockdep violation. If we have a parent, and hence hold its lock,
    // then we must set the lock order after it.
    DEBUG_ASSERT(parent_locked() == parent.get());
    const uint64_t order = (parent ? parent->lock_order() : lock_order()) + 1;
    cow_clone = LockedRefPtr(ktl::move(cow_clone_ref), order);
  }

  DEBUG_ASSERT(!is_hidden());
  // If `parent` is to be the new child's parent then it must become hidden first.
  // That requires creating a new hidden node and rotating `parent` to be its child.
  DEBUG_ASSERT(life_cycle_locked() == LifeCycle::Alive);
  DEBUG_ASSERT(children_list_len_locked() == 0);

  // Invalidate everything, both the pages the clone will and will not be able to see. As hidden
  // nodes are immutable, even for pages that the clone cannot see we want the parent_clone to
  // move them back out before modifying them.
  // Note: We could eagerly move these pages into the parent_clone instead.
  // Bi-directional clones may not themselves already have children, so we are able to assume an
  // absence here when performing the range update.
  RangeChangeUpdateLocked(VmCowRange(0, size_locked()), RangeChangeOp::RemoveWrite, nullptr);

  LockedRefPtr hidden_parent;
  // Use a sub-scope to limit visibility of hidden_parent_ref as it's just a temporary.
  {
    // Lock order for a new hidden parent is either derived from its parent, or if no parent
    // starts kLockOrderRoot. Cow creation rules state that our parent is either hidden, or a page
    // root node ensuring that our derived lock order will still be in the hidden range.
    DEBUG_ASSERT(!parent_locked() || parent_locked()->is_hidden() ||
                 parent_locked()->page_source());
    const uint64_t hidden_lock_order =
        parent_locked() ? parent_locked()->lock_order() - kLockOrderDelta : kLockOrderRoot;
    auto hidden_parent_ref = fbl::AdoptRef<VmCowPages>(
        new (&ac) VmCowPages(options | VmCowPagesOptions::kHidden, pmm_alloc_flags(), size_locked(),
                             nullptr, nullptr, hidden_lock_order));
    if (!ac.check()) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    // If we have a parent (which will become the parent of the new hidden node) then since its
    // lock is already acquired we cannot acquire the new hidden parent using its normal lock
    // order. As we just created this node we know that no one else can be acquiring it, so we use
    // the gap in the regular lock orders, taking into account that the new leaf node was already
    // acquired into the same gap.
    const uint64_t order = parent ? parent->lock_order() + 2 : hidden_parent_ref->lock_order();
    hidden_parent = LockedRefPtr(ktl::move(hidden_parent_ref), order);
  }

  // Create a temporary page list collect the parent content markers we might need to make. This
  // will eventually become our page_list_, but not until we've updated the backlinks and moved it
  // into the hidden parent.
  VmPageList temp_list;
  AttributionTracker temp_list_tracker;
  if (tree_has_parent_content_markers()) {
    // How many parent content markers are in the new page list
    uint32_t temp_list_populated_slots_count = 0;
    VmPageList::BatchInserter inserter(temp_list);
    zx_status_t status =
        page_list_locked().ForEveryPage([&](const VmPageOrMarker* p, uint64_t offset) {
          // If a tree is using parent content markers then, since we are a leaf node, we know that
          // there can be no markers and no intervals, hence this is either content, or a parent
          // marker. In either case we need to retain a ParentContent marker in |this|, and since
          // the page list being iterated will be moved into |hidden_parent|, add a slot to the
          // |temp_list|.
          DEBUG_ASSERT(node_has_parent_content_markers());
          DEBUG_ASSERT(p->IsParentContent() || p->IsPageOrRef());
          auto slot = inserter.LookupOrAllocate(offset);
          if (!slot) {
            return ZX_ERR_NO_MEMORY;
          }
          ++temp_list_populated_slots_count;
          *slot = VmPageOrMarker::ParentContent();

          return ZX_ERR_NEXT;
        });
    // If allocating the parent content slots failed we can abort now before we've changed anything.
    if (status != ZX_OK) {
      // Only reason for failure should be out of memory.
      ASSERT(status == ZX_ERR_NO_MEMORY);
      return zx::error(status);
    }
    if (temp_list_populated_slots_count > 0) {
      temp_list_tracker.Increment(temp_list_populated_slots_count);
    }
  }

  {
    VmCompression* compression = Pmm::Node().GetPageCompression();
    __UNINITIALIZED BatchPQUpdateBacklink page_backlink_updater(&hidden_parent.locked());
    uint32_t populated_slots_removed_from_this = 0;
    zx_status_t status = page_list_locked().RemovePages(
        [&](VmPageOrMarker* p, uint64_t offset) {
          if (tree_has_parent_content_markers()) {
            // The parent content marker was already allocated in temp_list previously, just need to
            // potentially update |p| now.
            if (p->IsParentContent()) {
              // Hidden nodes do not themselves have parent content markers, as we have effectively
              // moved this to ourselves can clear this slot and continue.
              ++populated_slots_removed_from_this;
              *p = VmPageOrMarker::Empty();
              return ZX_ERR_NEXT;
            }
          }
          if (p->IsReference()) {
            // A regular reference we can move, a temporary reference we need to turn back into
            // its page so we can move it. To determine if we have a temporary reference we can
            // just attempt to move it, and if it was a temporary reference we will get a page
            // returned.
            if (auto maybe_page = MaybeDecompressReference(compression, p->Reference())) {
              // For simplicity, since this is a very uncommon edge case, just update the page in
              // place in this page list, then move it as a regular page.
              AssertHeld(lock_ref());
              SetNotPinnedLocked(*maybe_page, offset);
              VmPageOrMarker::ReferenceValue ref = p->SwapReferenceForPage(*maybe_page);
              ASSERT(compression->IsTempReference(ref));
            }
          }
          // Not an else-if to intentionally perform this if the previous block turned a reference
          // into a page.
          if (p->IsPage()) {
            page_backlink_updater.Push(p->Page(), offset);
          }
          return ZX_ERR_NEXT;
        },
        0, size_locked());

    ASSERT(status == ZX_OK);
    page_backlink_updater.Flush();
    if (populated_slots_removed_from_this > 0) {
      continuous_attribution_tracker_locked().Decrement(populated_slots_removed_from_this);
    }
  }

  // Move our pagelist before adding ourselves as its child, because we cannot be added as a child
  // unless we have no pages.
  hidden_parent.locked().page_list_locked() = ktl::move(page_list_locked());
  hidden_parent.locked().continuous_attribution_tracker_locked() =
      ktl::move(continuous_attribution_tracker_locked());

  hidden_parent.locked().TransitionToAliveLocked();

  // If the current object is not the root of the tree, then we need to replace ourselves in our
  // parent's child list with the new hidden node before we can becomes its child.
  if (parent_locked()) {
    DEBUG_ASSERT(parent && parent.get() == parent_locked());
    // Copy the offsets and limits from the current node to the newly created parent.
    // This logic is similar to AddChildLocked, except that we don't need to recompute these
    // values.
    hidden_parent.locked().set_root_parent_offset_locked(root_parent_offset_locked());
    hidden_parent.locked().set_parent_offset_locked(parent_offset_locked());
    hidden_parent.locked().set_parent_limit_locked(parent_limit_locked());

    // We do not need to set high_priority_count_ because the called to AddChildLocked below
    // will initialize high_priority_count_ for hidden_parent.

    parent.locked().ReplaceChildLocked(this, &hidden_parent.locked());
    hidden_parent.locked().set_parent_locked(take_parent_locked());

    // We have lost our parent, which means we could now be violating the invariant that
    // parent_limit_ being non-zoer implies we have a parent. In practice this assignment
    // shouldn't matter because we are about to add ourselves as a child of `hidden_parent`.
    set_parent_offset_locked(0);
    set_parent_limit_locked(0);
  }

  // Add the children and then populate their initial page lists.
  hidden_parent.locked().AddChildLocked(this, 0, size_locked());
  hidden_parent.locked().AddChildLocked(&cow_clone.locked(), offset, limit);
  page_list_locked() = ktl::move(temp_list);
  continuous_attribution_tracker_locked() = ktl::move(temp_list_tracker);
  cow_clone.locked().page_list_locked() = ktl::move(initial_page_list);
  cow_clone.locked().continuous_attribution_tracker_locked() = ktl::move(initial_page_list_tracker);

  // Hidden parent immediately inherits the once-pinned pages, so it must carry the ever_pinned_
  // flag. Propagation to the sibling clone is delayed until the once-pinned pages are actually
  // migrated into it (or merged during parent collapse). As all pages have been moved to the
  // hidden parent, we also clear the flag on the current node.
  if (ever_pinned_locked()) {
    hidden_parent.locked().set_ever_pinned_locked(true);
    set_ever_pinned_locked(false);
  }

  // Checking this node's hierarchy will also check the parent's hierarchy.
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  return zx::ok(ktl::move(cow_clone));
}

zx::result<VmCowPages::LockedRefPtr> VmCowPages::CloneChildLocked(
    uint64_t offset, uint64_t limit, uint64_t size, VmPageList& initial_page_list,
    AttributionTracker&& initial_page_list_tracker, const LockedPtr& parent) {
  AssertCanary();

  VmCowPagesOptions options = inheritable_options();

  LockedRefPtr cow_clone;
  // Use a sub-scope to limit visibility of cow_clone_ref as it's just a temporary.
  {
    fbl::AllocChecker ac;
    // We are either constructing the first visible anonymous node in a chain, which gets
    // kLockOrderFirstAnon, or this is part of a unidirectional clone chain and takes a lock order
    // derived from ourselves. In full these possibilities are:
    //  * This is userpager root (we have no parent and are not hidden), we are creating first
    //    visible anonymous node
    //  * This is a hidden node, we are creating first visible anonymous node
    //  * Unidirectional clone chain (we have parent and are not hidden), creating derived visible
    //    anonymous node.
    // See comment above kLockOrderDelta definition for more details.
    const uint64_t clone_order =
        (parent_locked() && !is_hidden()) ? lock_order() - kLockOrderDelta : kLockOrderFirstAnon;
    auto cow_clone_ref = fbl::AdoptRef<VmCowPages>(
        new (&ac) VmCowPages(options, pmm_alloc_flags(), size, nullptr, nullptr, clone_order));
    if (!ac.check()) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    // As this node was just constructed we know the lock is free, use one of the lock order gap
    // values to acquire without a lockdep violation. If we have a parent, and hence hold its lock,
    // then we must set the lock order after it.
    DEBUG_ASSERT(parent_locked() == parent.get());
    cow_clone =
        LockedRefPtr(ktl::move(cow_clone_ref), (parent ? parent->lock_order() : lock_order()) + 1);
  }

  AddChildLocked(&cow_clone.locked(), offset, limit);
  // If given a non-empty initial_page_list then place it in the clone.
  if (!initial_page_list.IsEmpty()) {
    cow_clone.locked().page_list_locked() = ktl::move(initial_page_list);
    cow_clone.locked().continuous_attribution_tracker_locked() =
        ktl::move(initial_page_list_tracker);
  }

  // Checking this node's hierarchy will also check the parent's hierarchy.
  // It will not check the child's page sharing however, so check that independently.
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  return zx::ok(ktl::move(cow_clone));
}

zx::result<VmCowPages::LockedRefPtr> VmCowPages::CreateCloneLocked(SnapshotType type,
                                                                   bool require_unidirectional,
                                                                   VmCowRange range,
                                                                   DeferredOps& ops) {
  AssertCanary();

  // When creating a clone the DeferredOps is not used beyond acting to serialize operations on
  // pager backed hierarchies via the page_source_lock that it holds. For why this is important see
  // the comments in ::Resize.
  DEBUG_ASSERT(ops.self() == this);

  LTRACEF("vmo %p offset %#" PRIx64 " size %#" PRIx64 "\n", this, range.offset, range.len);

  DEBUG_ASSERT(range.is_page_aligned());
  DEBUG_ASSERT(!is_hidden());
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  // A full snapshot is not compatible with there being a root page source. More specifically a
  // full snapshot requires that there be no unidirectional clones in the tree, and this invariant
  // is maintained by limiting unidirectional clones to only existing if there *is* a root page
  // source. Any unidirectional clones in the tree would be able to introduce / modify content,
  // which is not compatible with the notion of a full snapshot.
  if (type == SnapshotType::Full && can_root_source_evict()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // Determine whether the snapshot type is requiring a bidirectional clone or not.
  const bool require_bidirectional = [&]() TA_REQ(lock()) {
    switch (type) {
      case SnapshotType::Full:
        // As per the above check, a full snapshot is incompatible with unidirectional clones, and
        // so this type insists on bidirectional.
        return true;
      case SnapshotType::Modified:
        // If there is a parent then a bidirectional clone is required in order to produce a
        // snapshot of any of the pages we have modified with respect to our parent. In the absence
        // of a parent there is no restriction.
        return !!parent_locked();
      case SnapshotType::OnWrite:
        // Any kind of clone implements on copy-on-write, so no restriction.
        return false;
    }
    return false;
  }();

  // Offsets within the new clone must not overflow when projected onto the root.
  {
    uint64_t child_root_parent_offset;
    bool overflow;
    overflow = add_overflow(root_parent_offset_locked(), range.offset, &child_root_parent_offset);
    if (overflow) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    uint64_t child_root_parent_end;
    overflow = add_overflow(child_root_parent_offset, range.len, &child_root_parent_end);
    if (overflow) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  }

  if (require_bidirectional && require_unidirectional) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  const bool unidirectional = !require_bidirectional && can_unidirectional_clone_locked();

  // Only contiguous VMOs have a source that handles free, and those may not have cow clones made of
  // them. Once there is a cow hierarchy tracking exactly what node a page was from to free it is
  // not performed, and it is assumed that therefore that we do not need to free owned pages to
  // their 'correct' object.
  ASSERT(page_source_type() == PageSourceType::Anonymous ||
         page_source_type() == PageSourceType::UserPager);

  if (unidirectional) {
    ParentAndRange child_range = FindParentAndRangeForCloneLocked(range.offset, range.len, false);
    VmPageList empty_page_list;

    return child_range.parent.locked_or(this).CloneChildLocked(
        child_range.parent_offset, child_range.parent_limit, child_range.size, empty_page_list,
        AttributionTracker(), child_range.grandparent);
  }

  if (require_unidirectional) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // If this is non-zero, that means that there are pages which hardware can
  // touch, so the vmo can't be safely cloned.
  // TODO: consider immediately forking these pages.
  if (pinned_page_count_locked()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }

  VmCompression* compression = Pmm::Node().GetPageCompression();

  // For any content that we have part or full ownership of in the range to be cloned, then the
  // child, regardless of what actual node it ends up hanging of, will gain part ownership of said
  // content. Therefore we first want to find all such content, incrementing the share counts, and
  // populating a new page list with parent content markers if needed.
  // We explicitly need to do this *before* walking up because, if using parent content markers, the
  // content we are able to see is possibly determined by content markers in *this* node, even if we
  // will be able to mechanically hang the new node higher up.
  VmPageList page_list;

  // To account for any errors that result in needing to roll back we remember the range we have
  // processed the share counts for.
  uint64_t shared_end = range.offset;
  auto rollback = fit::defer([this, &range, &shared_end, &page_list, compression]() {
    AssertHeld(lock_ref());

    // Decrement the share count on all pages. As every page we can see is also owned by this, and
    // we have continuously held our lock, no page should need to be freed as a result.
    zx_status_t status = RemoveOwnedHierarchyPagesInRangeLocked(
        [&](VmPageOrMarker* p, const VmCowPages* owner, uint64_t this_offset,
            uint64_t owner_offset) {
          if (p->IsPage()) {
            vm_page_t* page = p->Page();
            DEBUG_ASSERT(page->object.share_count > 0);
            page->object.share_count--;
          } else if (p->IsReference()) {
            const uint32_t share_count = compression->GetMetadata(p->Reference());
            DEBUG_ASSERT(share_count > 0);
            compression->SetMetadata(p->Reference(), share_count - 1);
          } else if (p->IsMarker()) {
            // In non-PCM trees, all visible markers had their share count incremented below. In
            // PCM trees, a slot that was already a marker was not incremented, but a Page or
            // Reference that we incremented (and recorded as ParentContent in `page_list`) may
            // have been concurrently converted into a Marker by zero-page dedup or compression
            // while the ancestor's lock was dropped. Note that `Lookup()` returns a non-null empty
            // slot whenever another offset in the same page list node was populated, so we must
            // explicitly check `IsParentContent()`.
            const VmPageOrMarker* slot = tree_has_parent_content_markers()
                                             ? page_list.Lookup(this_offset - range.offset)
                                             : nullptr;
            if (!tree_has_parent_content_markers() || (slot && slot->IsParentContent())) {
              DEBUG_ASSERT(p->GetMarkerShareCount() > 0);
              p->DecrementMarkerShareCount();
            }
          }
          return ZX_ERR_NEXT;
        },
        range.offset, shared_end - range.offset, LockedPtr());
    DEBUG_ASSERT(status == ZX_OK);
  });

  // Tracks parent content markers in the new page list
  AttributionTracker page_list_tracker;
  {
    uint32_t page_list_populated_slots_count = 0;
    // Update any share counts for content the clone will be able to see, and populate a temporary
    // page list with any parent content markers if needed.
    VmPageList::BatchInserter inserter(page_list);
    zx_status_t status = ForEveryOwnedMutableHierarchyPageInRangeLocked(
        [&](VmPageOrMarkerRef p, VmCowPages* owner, uint64_t cow_clone_offset,
            uint64_t owner_offset) {
          if (tree_has_parent_content_markers() && p->IsPageOrRef()) {
            const uint64_t off = cow_clone_offset - range.offset;
            auto slot = inserter.LookupOrAllocate(off);
            if (!slot) {
              return ZX_ERR_NO_MEMORY;
            }
            ++page_list_populated_slots_count;
            *slot = VmPageOrMarker::ParentContent();
          }
          if (p->IsPage()) {
            vm_page_t* page = p->Page();
            ASSERT(page->object.share_count < VmPageOrMarker::kMaxMarkerShareCount);
            page->object.share_count++;
          } else if (p->IsReference()) {
            VmPageOrMarker::ReferenceValue ref = p->Reference();
            const uint32_t share_count = compression->GetMetadata(ref);
            ASSERT(share_count < VmPageOrMarker::kMaxMarkerShareCount);
            compression->SetMetadata(ref, share_count + 1);
          } else if (p->IsMarker() && !tree_has_parent_content_markers()) {
            // Only increment marker share counts when the clone will actually see the marker.
            // When `tree_has_parent_content_markers()` is true, we did not insert a ParentContent
            // marker in the clone's page list above, so the clone's empty slot already represents
            // zero and does not reference this hidden ancestor's marker.
            p.IncrementMarkerShareCount();
          }
          shared_end = cow_clone_offset + kPageSize;

          return ZX_ERR_NEXT;
        },
        range.offset, range.len, LockedPtr());

    if (status != ZX_OK) {
      // However far we got is recorded in |shared_end|, and |rollback| will clean it up.
      return zx::error(status);
    }
    if (page_list_populated_slots_count > 0) {
      page_list_tracker.Increment(page_list_populated_slots_count);
    }
  }

  ParentAndRange child_range = FindParentAndRangeForCloneLocked(range.offset, range.len, true);

  // The bidirectional clone check requires looking at the parent of where we want to hang the
  // node, which is represented by |child_range.grandparent|.
  if (!can_bidirectional_clone_locked(child_range.grandparent)) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // If we found a hidden node to be our parent, then we can just hang a new node under that,
  // otherwise we need to also create a new hidden node to place this and the new child under.
  auto result = child_range.parent.locked_or(this).is_hidden()
                    ? child_range.parent.locked().CloneChildLocked(
                          child_range.parent_offset, child_range.parent_limit, child_range.size,
                          page_list, ktl::move(page_list_tracker), child_range.grandparent)
                    : child_range.parent.locked_or(this).CloneNewHiddenParentLocked(
                          child_range.parent_offset, child_range.parent_limit, child_range.size,
                          page_list, ktl::move(page_list_tracker), child_range.grandparent);
  // If everything went well then we can finally cancel the rollback and let the clone own the
  // content we added the share counts for.
  if (result.is_ok()) {
    rollback.cancel();
  }
  return result;
}

void VmCowPages::RemoveChildLocked(VmCowPages* removed, const LockedPtr& sibling) {
  AssertCanary();

  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());

  // If we have a sibling to the right of the removed node then update any cursors to point there,
  // otherwise find the next valid sibling starting from our parent, which we already hold the lock
  // for.
  // We only want to move the cursors to the sibling if it is the sibling immediately to the right
  // of the removed node. If the sibling is to the left (which can happen when deleting the right
  // child of a hidden parent), we should instead move the cursors to the parent's sibling.
  const VmCowPages* next_sibling = next_sibling_locked(removed);
  const bool is_right_sibling = sibling && next_sibling && sibling.get() == next_sibling;
  if (is_right_sibling) {
    rust_vm_cow_pages_cursors_move_to_sibling_locked(removed, &sibling.locked());
  } else {
    rust_vm_cow_pages_cursors_move_to_sibling_of_parent_locked(removed, this);
  }
  // Moving the cursors should have implicitly cleared any root references since cursors can never
  // be positioned outside their subtree.
  rust_vm_cow_pages_debug_assert_cursor_lists_empty_locked(removed);

  // Note that due to a previous failed merge a hidden vmo could have a single child, which will
  // also result in just calling DropChildLocked. Only attempt to merge if exactly 2 children.
  //
  // Additionally the merge must be skipped if there are any pending child range updates on this
  // node. Such an update was recorded by an operation on this node (e.g. zero page deduplication or
  // compression) that has since dropped our lock, and will later walk our children to remove any
  // mappings to content it changed or freed. Merging would move our content into the remaining
  // child, without updating its mappings, and detach the child from us, preventing the range update
  // from finding it, leaving the child with a mapping to a page that may be freed. Leaving the
  // hidden node with a single child is valid, it will just be an inefficient extra node in the tree
  // until the remaining child goes away.
  if (!is_hidden() || children_list_len_locked() != 2 ||
      pending_child_range_updates_locked() != 0) {
    DropChildLocked(removed);
    // Things should be consistent after dropping the child.
    CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());
    return;
  }

  DropChildLocked(removed);
  if (!MergeContentWithChildLocked()) {
    // Merge failed, leave the hidden parent. It will get cleaned up once the child goes away, there
    // will just be an inefficient extra node in the tree until then.
    return;
  }

  DEBUG_ASSERT(sibling.get() == first_child_locked());

  // The child which removed itself and led to the invocation should have a reference
  // to us, in addition to child.parent_ which we are about to clear.
  DEBUG_ASSERT(ref_count_debug() >= 2);

  // We can have a priority count of at most 1, and only if the remaining child is the one
  // contributing to it.
  DEBUG_ASSERT(
      high_priority_count_locked() == 0 ||
      (high_priority_count_locked() == 1 && sibling.locked().high_priority_count_locked() > 0));
  // Similarly if we have a priority count, and we have a parent, then our parent must have a
  // non-zero count.
  LockedPtr locked_parent;
  if (VmCowPages* parent = parent_locked()) {
    locked_parent = LockedPtr(parent);
  }
  if (locked_parent) {
    DEBUG_ASSERT(high_priority_count_locked() == 0 ||
                 locked_parent.locked().high_priority_count_locked() != 0);
  }
  // If our child has a non-zero count, then it is propagating a +1 count to us, and we in turn are
  // propagating a +1 count to our parent. In the final arrangement after ReplaceChildLocked then
  // the +1 count child was giving to us needs to go to parent, but as we were already giving a +1
  // count to parent, everything is correct.
  // Although the final hierarchy has correct counts, there is still an assertion in our destructor
  // that our count is zero, so subtract of any count that we might have.

  if (is_high_memory_priority_locked()) {
    rust_vm_cow_pages_change_single_high_priority_count_locked(this, -high_priority_count_locked());
  }

  // Drop the child from our list, but don't recurse back into this function. Then
  // remove ourselves from the clone tree and dead transition ourselves.
  DropChildLocked(&sibling.locked());
  if (locked_parent) {
    locked_parent.locked().ReplaceChildLocked(this, &sibling.locked());
  }
  sibling.locked().set_parent_locked(take_parent_locked());
  // We just removed our parent, and so we have no parent and no sibling. Performing this dead
  // transition here ensures that we are not in an alive state, despite being detached from the
  // rest of the tree.
  DeadTransitionRootLocked();

  // Things should be consistent after dropping one child and merging with the other.
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(DebugValidateContinuousAttribution());
  CONTINUOUS_ATTRIBUTION_VALIDATION_ASSERT(sibling.locked().DebugValidateContinuousAttribution());
}

bool VmCowPages::MergeContentWithChildLocked() {
  AssertCanary();

  DEBUG_ASSERT(is_hidden());
  // There's no technical reason why this merging code cannot be run if there is a page source,
  // however a bi-directional clone will never have a page source and so in case there are any
  // consequence that have no been considered, ensure we are not in this case.
  DEBUG_ASSERT(page_source_type() == PageSourceType::Anonymous);

  DEBUG_ASSERT(children_list_len_locked() == 1);
  DEBUG_ASSERT(pending_child_range_updates_locked() == 0);

  VmCowPages& child = *first_child_locked();
  AssertHeld(child.lock_ref());
  // We don't check the hierarchy because it is inconsistent at this point.
  // It will be made consistent by the caller and checked then.

  const uint64_t merge_start_offset = child.parent_offset_locked();
  const uint64_t merge_end_offset = child.parent_offset_locked() + child.parent_limit_locked();
  VmCompression* compression = Pmm::Node().GetPageCompression();

  uint32_t removed_from_src_page_list = 0;
  uint32_t added_to_dst_page_list = 0;
  uint32_t removed_from_dst_page_list = 0;

  __UNINITIALIZED BatchPQUpdateBacklink page_backlink_updater(&child);
  bool all_merged = page_list_locked().MergeRangeOnto(
      [&](VmPageOrMarker* src, VmPageOrMarker* dst, uint64_t off) __ALWAYS_INLINE {
        // Never overwrite any actual content or zero marker in the destination.
        if (dst->IsPageOrRef() || dst->IsMarker()) {
          return;
        }

        // Account for the edits we will make to the page list.
        DEBUG_ASSERT(!src->IsParentContent() && !dst->IsPageOrRef() && !dst->IsMarker());
        const bool src_populated = src->IsPageOrRef();
        const bool dst_populated = dst->IsParentContent();
        if (src_populated) {
          // Will empty the slot.
          ++removed_from_src_page_list;
        }
        if (!dst_populated && src_populated) {
          ++added_to_dst_page_list;
        } else if (dst_populated && !src_populated) {
          ++removed_from_dst_page_list;
        }

        // If using parent content markers then any marker we are moving from src can become an
        // empty slot in the destination. We already know that dst does not have any page, ref, or
        // marker so clearing dst is guaranteed to not delete content.
        if (src->IsMarker() && child.node_has_parent_content_markers()) {
          DEBUG_ASSERT(dst->IsEmpty() || dst->IsParentContent());
          DEBUG_ASSERT(src->GetMarkerShareCount() == 0);
          *dst = VmPageOrMarker::Empty();
          *src = VmPageOrMarker::Empty();
          return;
        }

        // Moving content that the child was referring to in the parent from the parent into the
        // child.
        DEBUG_ASSERT(dst->IsEmpty() || dst->IsParentContent());
        if (src->IsReference()) {
          // A regular reference we can move, a temporary reference we need to turn back into its
          // page so we can move it. To determine if we have a temporary reference we can just
          // attempt to move it, and if it was a temporary reference we will get a page returned.
          if (auto maybe_page = MaybeDecompressReference(compression, src->Reference())) {
            // For simplicity, since this is a very uncommon edge case, just update the page in
            // place in this page list, then move it as a regular page.
            AssertHeld(lock_ref());
            SetNotPinnedLocked(*maybe_page, off);
            VmPageOrMarker::ReferenceValue ref = src->SwapReferenceForPage(*maybe_page);
            ASSERT(compression->IsTempReference(ref));
          }
        }
        // Not an else-if to intentionally perform this if the previous block turned a reference
        // into a page.
        if (src->IsPage()) {
          // Look up the vm_page_t once. Page() is an out-of-line call in some configurations, so
          // calling it again for the share count assertion adds a per-page call to this hot loop.
          vm_page_t* page = src->Page();
          DEBUG_ASSERT(child.is_hidden() || page->object.share_count == 0);
          page_backlink_updater.Push(page, off);
        } else {
          DEBUG_ASSERT(child.is_hidden() || GetShareCount(src) == 0);
        }
        *dst = ktl::move(*src);
      },
      child.page_list_locked(), merge_start_offset, merge_end_offset);

  page_backlink_updater.Flush();

  if (removed_from_src_page_list > 0) {
    continuous_attribution_tracker_locked().Decrement(removed_from_src_page_list);
  }
  if (added_to_dst_page_list > 0) {
    child.continuous_attribution_tracker_locked().Increment(added_to_dst_page_list);
  }
  if (removed_from_dst_page_list > 0) {
    child.continuous_attribution_tracker_locked().Decrement(removed_from_dst_page_list);
  }

  // During parent collapse/merge, any remaining once-pinned pages from the parent are migrated to
  // the child, so the child must inherit the ever_pinned_ flag. Propagate even if the merge failed
  // partway, as MergeRangeOnto does not roll back and some pages may already have moved.
  if (ever_pinned_locked()) {
    child.set_ever_pinned_locked(true);
  }

  // If MergeRangeOnto failed then there is still relevant content in our page_list_ and we cannot
  // proceed with the rest of the merge. Both page lists are in a consistent state, so we can just
  // inform our caller that the hidden node should be retained for the time being.
  if (!all_merged) {
    return false;
  }

  if constexpr (DEBUG_ASSERT_IMPLEMENTED && EXPERIMENTAL_CONTINUOUS_PER_VMO_ATTRIBUTION_ENABLED) {
    // Ensure Clear below won't change the populated slots count.
    page_list_locked().ForEveryPage([](const VmPageOrMarker* p, uint64_t) {
      // Clear won't leak content.
      DEBUG_ASSERT(!p->IsPageOrRef());
      // This is a hidden VMO. There are no parent content markers.
      DEBUG_ASSERT(!p->IsParentContent());
      return ZX_ERR_NEXT;
    });
  }

  // All pages, references, and markers should have been merged into the child or already removed;
  // clear any remaining empty page list nodes.
  DEBUG_ASSERT(page_list_locked().HasNoPageRefOrMarker());
  page_list_locked().Clear();

  // Merge any cursors into the remaining child only after the merge is guaranteed to succeed, and
  // before updating the child's parent_offset_locked() (which the merge reads to adjust the
  // cumulative parent offset of each cursor).
  rust_vm_cow_pages_cursors_merge_to_child_locked(this, &child);

  // Adjust the child's offset and limit so it will still see the correct range after it replaces
  // this node. The limit must be adjusted before the offset.
  child.set_parent_limit_locked(ClampedLimit(child.parent_offset_locked(),
                                             child.parent_limit_locked(), parent_limit_locked()));
  child.set_parent_offset_locked(CheckedAdd(parent_offset_locked(), child.parent_offset_locked()));

  // The child's last visible offset into this node's parent must be no larger than this node's last
  // visible offset, unless the child can't see anything in this node's parent - in which case its
  // limit will be 0.
  DEBUG_ASSERT(child.parent_limit_locked() == 0 ||
               (parent_offset_locked() + parent_limit_locked() >=
                child.parent_offset_locked() + child.parent_limit_locked()));

  // We don't check the hierarchy because it is inconsistent at this point.
  // It will be made consistent by the caller and checked then.

  // Merge succeeded.
  return true;
}

void VmCowPages::DumpLocked(uint depth, bool verbose) const {
  AssertCanary();

  size_t page_count = 0;
  size_t compressed_count = 0;
  page_list_locked().ForEveryPage([&page_count, &compressed_count](const auto* p, uint64_t) {
    if (p->IsPage()) {
      page_count++;
    } else if (p->IsReference()) {
      compressed_count++;
    }
    return ZX_ERR_NEXT;
  });

  const char* node_type = "";
  if (is_hidden()) {
    node_type = "(hidden) ";
  }

  for (uint i = 0; i < depth; ++i) {
    printf("  ");
  }
  printf("cow_pages %p %ssize %#" PRIx64 " offset %#" PRIx64 " limit %#" PRIx64
         " content pages %zu compressed pages %zu ref %d parent %p num children %u\n",
         this, node_type, size_locked(), parent_offset_locked(), parent_limit_locked(), page_count,
         compressed_count, ref_count_debug(), parent_locked(), children_list_len_locked());

  if (PageSource* ps = page_source()) {
    for (uint i = 0; i < depth + 1; ++i) {
      printf("  ");
    }
    printf("page_source is user pager %d\n", page_source_type() == PageSourceType::UserPager);
    ps->Dump(depth + 1, UINT32_MAX);
  }

  if (verbose) {
    auto f = [depth](const auto* p, uint64_t offset) {
      for (uint i = 0; i < depth + 1; ++i) {
        printf("  ");
      }
      if (p->IsMarker()) {
        printf("offset %#" PRIx64 " share %" PRIu32 " zero page marker\n", offset,
               p->GetMarkerShareCount());
      } else if (p->IsPage()) {
        vm_page_t* page = p->Page();
        printf("offset %#" PRIx64 " page %p paddr %#" PRIxPTR " share %" PRIu32 "(%c)\n", offset,
               page, page->paddr(), page->object.share_count, page->object.always_need ? 'A' : '.');
      } else if (p->IsReference()) {
        const uint64_t cookie = p->Reference().value();
        printf("offset %#" PRIx64 " reference %#" PRIx64 " share %" PRIu32 "\n", offset, cookie,
               Pmm::Node().GetPageCompression()->GetMetadata(p->Reference()));
      } else if (p->IsIntervalStart()) {
        printf("offset %#" PRIx64 " page interval start\n", offset);
      } else if (p->IsIntervalEnd()) {
        printf("offset %#" PRIx64 " page interval end\n", offset);
      } else if (p->IsIntervalSlot()) {
        printf("offset %#" PRIx64 " single page interval slot\n", offset);
      } else if (p->IsParentContent()) {
        printf("offset %#" PRIx64 " parent content marker\n", offset);
      }
      return ZX_ERR_NEXT;
    };
    page_list_locked().ForEveryPage(f);
  }
}

void VmCowPages::ReleaseAllOwnedPagesRootLocked(ScopedPageFreedList& freed_list) {
  DEBUG_ASSERT(!is_hidden());
  DEBUG_ASSERT(!parent_locked());
  DEBUG_ASSERT(parent_limit_locked() == 0);

  uint32_t populated_slots_removed_from_this = 0;
  // Must record these to the continuous_attribution_tracker_ before returning.
  auto do_record = fit::defer([&] {
    if (populated_slots_removed_from_this > 0) {
      AssertHeld(lock_ref());
      continuous_attribution_tracker_locked().Decrement(populated_slots_removed_from_this);
    }
  });

  __UNINITIALIZED BatchPQRemove page_remover(freed_list);
  page_list_locked().RemoveAllContent([&](VmPageOrMarker&& p) {
    if (p.IsPageOrRef() || p.IsParentContent()) {
      ++populated_slots_removed_from_this;
    }
    page_remover.PushContent(&p);
  });
  page_remover.Flush();
}
