// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "vm/vm_cow_pages.h"

#include <lib/arch/intrin.h>
#include <lib/fit/defer.h>
#include <stdio.h>

#include <cstdint>

#include <kernel/range_check.h>
#include <ktl/utility.h>
#include <vm/compression.h>
#include <vm/discardable_vmo_tracker.h>
#include <vm/fault.h>
#include <vm/page.h>
#include <vm/pmm.h>
#include <vm/vm_object_paged.h>
#include <vm/vm_page_list.h>

#include "ktl/optional.h"

#include <ktl/enforce.h>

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
