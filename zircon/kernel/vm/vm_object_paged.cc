// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object_paged.h"

#include <assert.h>
#include <inttypes.h>
#include <lib/console.h>
#include <lib/fit/defer.h>
#include <lib/page/size.h>
#include <stdlib.h>
#include <string.h>
#include <trace.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <new>

#include <fbl/alloc_checker.h>
#include <ktl/utility.h>
#include <vm/discardable_vmo_tracker.h>
#include <vm/page_source.h>
#include <vm/physical_page_provider.h>
#include <vm/physmap.h>
#include <vm/vm.h>
#include <vm/vm_cow_pages.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

extern "C" {
void rust_vm_object_paged_unpin_always_pinned_on_destroy(const VmObjectPaged* vmo);
zx_status_t rust_vm_object_paged_commit_range_pinned(const VmObjectPaged* vmo, uint64_t offset,
                                                     uint64_t len, bool write);
void rust_vm_object_paged_get_attributed_memory_in_range(const VmObjectPaged* vmo,
                                                         uint64_t offset_bytes, uint64_t len_bytes,
                                                         VmObject::AttributionCounts* out);
void rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
    const VmObjectPaged* vmo, uint64_t offset, uint64_t len, VmObject::AttributionCounts* out);
}

VmObjectPaged::VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages, VmCowRange range)
    : VmObject(options | VmObject::kPaged), cow_pages_(ktl::move(cow_pages)), cow_range_(range) {
  LTRACEF("%p\n", this);
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
  static_assert(offsetof(VmObjectPaged, canary_) == offsetof(VmObject, canary_),
                "VmObject base subobject must be at offset 0 of VmObjectPaged");
#pragma GCC diagnostic pop
  rust_vm_object_expose_provenance(this);
}

VmObjectPaged::VmObjectPaged(uint32_t options, fbl::RefPtr<VmCowPages> cow_pages)
    : VmObjectPaged(options, ktl::move(cow_pages), VmCowRange(0, UINT64_MAX)) {}

VmObjectPaged::~VmObjectPaged() {
  canary_.Assert();

  LTRACEF("%p\n", this);

  // VmObjectPaged initialize must always complete and is not allowed to fail, as such it should
  // always end up in the global list (asserted by RemoveFromGlobalList() in DestructorHelper()).
  DestructorHelper();
}

void VmObjectPaged::ClearOrMoveReferencesOnDestroyLocked() {
  // Only clear the backlink if we are not a reference. A reference does not "own" the VmCowPages,
  // so in the typical case, the VmCowPages will not have its backlink set to a reference. There
  // does exist an edge case where the backlink can be a reference, which is handled by the else
  // block below.
  if (!is_reference()) {
    cow_pages_locked()->set_paged_backlink_locked(nullptr);
  } else {
    // If this is a reference, we need to remove it from the original (parent) VMO's reference
    // list.
    VmObjectPaged* root_ref = cow_pages_locked()->get_paged_backlink_locked();
    // The VmCowPages will have a valid backlink, either to the original VmObjectPaged or a
    // reference VmObjectPaged, as long as there is a reference that is alive. We know that this
    // is a reference.
    DEBUG_ASSERT(root_ref);
    if (likely(root_ref != this)) {
      AssertHeld(root_ref->lock_ref());
      VmObjectPaged* removed = root_ref->reference_list_.erase(*this);
      DEBUG_ASSERT(removed == this);
    } else {
      // It is possible for the backlink to point to |this| if the original parent went away at
      // some point and the rest of the reference list had to be re-homed to |this|, and the
      // backlink set to |this|. The VmCowPages was pointing to us, so clear the backlink. The
      // backlink will get reset below if other references remain.
      cow_pages_locked()->set_paged_backlink_locked(nullptr);
    }
  }

  // If this VMO had references, pick one of the references as the paged backlink from the shared
  // VmCowPages. Also, move the remainder of the reference list to the chosen reference. Note that
  // we're only moving the reference list over without adding the references to the children list;
  // we do not want these references to be counted as children of the chosen VMO. We simply want a
  // safe way to propagate mapping updates and VmCowPages changes on hidden node addition.
  if (!reference_list_.is_empty()) {
    // We should only be attempting to reset the backlink if the owner is going away and has reset
    // the backlink above.
    DEBUG_ASSERT(cow_pages_locked()->get_paged_backlink_locked() == nullptr);
    VmObjectPaged* paged_backlink = reference_list_.pop_front();
    cow_pages_locked()->set_paged_backlink_locked(paged_backlink);
    AssertHeld(paged_backlink->lock_ref());
    paged_backlink->reference_list_.splice(paged_backlink->reference_list_.end(), reference_list_);
  }
}

void VmObjectPaged::RehomeChildrenOnDestroy() {
  // MUST remain declared outside child_guard's scope so any final parent reference is dropped and
  // queued after releasing ChildListLock.
  fbl::RefPtr<VmObjectPaged> maybe_parent;

  // Re-home all our children with any parent that we have.
  {
    Guard<CriticalMutex> child_guard{VmObject::ChildListLock::Get()};
    while (!children_list_.is_empty()) {
      VmObject* c = &children_list_.front();
      children_list_.pop_front();
      VmObjectPaged* child = VmObjectPaged::FromVmObject(c);
      child->parent_ = parent_;
      if (parent_) {
        // Ignore the return since 'this' is a child so we know we are not transitioning from 0->1
        // children.
        [[maybe_unused]] bool notify = parent_->AddChildLocked(c);
        DEBUG_ASSERT(!notify);
      }
    }

    if (parent_) {
      // As parent_ is a raw pointer we must ensure that if we call a method on it that it lives
      // long enough. To do so we attempt to upgrade it to a refptr, which could fail if it's
      // already slated for deletion.
      maybe_parent = fbl::MakeRefPtrUpgradeFromRaw(parent_, child_guard);
      if (maybe_parent) {
        // Holding refptr, can safely pass in the guard to RemoveChild.
        parent_->RemoveChild(this, child_guard.take());
      } else {
        // parent is up for deletion and so there's no need to use RemoveChild since there is no
        // user dispatcher to notify anyway and so just drop ourselves to keep the hierarchy
        // correct.
        parent_->DropChildLocked(this);
      }
    }
  }
  // Drop maybe_parent outside ChildListLock. RehomeChildrenOnDestroy is only called from
  // ~VmObjectPaged via DeferredDeleter's drain loop, which keeps an active DeferredDeleteScope
  // installed on the current thread (including during enqueue_without_scope's synchronous fallback
  // when no entry-point scope was present), so a 1->0 downref always appends to that scope rather
  // than recursing into ~VmObjectPaged.
  maybe_parent.reset();
}

void VmObjectPaged::DestructorHelper() {
  RemoveFromGlobalList();

  if (unlikely(options_ & kAlwaysPinned)) {
    rust_vm_object_paged_unpin_always_pinned_on_destroy(this);
  }

  {
    Guard<CriticalMutex> guard{lock()};
    if (!is_reference() && reference_list_.is_empty()) {
      cow_pages_locked()->set_paged_backlink_locked(nullptr);
    } else {
      ClearOrMoveReferencesOnDestroyLocked();
    }
    DEBUG_ASSERT(reference_list_.is_empty());
  }
  cow_pages_->MaybeDeadTransition();

  RehomeChildrenOnDestroy();
}

VmObject::AttributionCounts VmObjectPaged::GetAttributedMemoryInRange(uint64_t offset_bytes,
                                                                      uint64_t len_bytes) const {
  AttributionCounts counts{};
  rust_vm_object_paged_get_attributed_memory_in_range(this, offset_bytes, len_bytes, &counts);
  return counts;
}

VmObject::AttributionCounts VmObjectPaged::GetAttributedMemoryRangeInReferenceOwner(
    uint64_t offset, uint64_t len) const {
  AttributionCounts counts{};
  rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(this, offset, len, &counts);
  return counts;
}

zx_status_t VmObjectPaged::CreateCommon(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                                        fbl::RefPtr<VmObjectPaged>* obj) {
  DEBUG_ASSERT(!(options & (kContiguous | kCanBlockOnPageRequests)));

  // Cannot be resizable and pinned, otherwise we will lose track of the pinned range.
  if ((options & kResizable) && (options & kAlwaysPinned)) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (pmm_alloc_flags & PMM_ALLOC_FLAG_CAN_WAIT) {
    options |= kCanBlockOnPageRequests;
  }

  // make sure size is page aligned
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  fbl::AllocChecker ac;

  ktl::unique_ptr<DiscardableVmoTracker> discardable = nullptr;
  if (options & kDiscardable) {
    discardable = ktl::make_unique<DiscardableVmoTracker>(&ac);
    if (!ac.check()) {
      return ZX_ERR_NO_MEMORY;
    }
  }

  // This function isn't used to create slices or pager-backed VMOs, so VmCowPageOptions can be
  // kNone.
  fbl::RefPtr<VmCowPages> cow_pages;
  zx_status_t status = VmCowPages::Create(VmCowPagesOptions::kNone, pmm_alloc_flags, size,
                                          ktl::move(discardable), &cow_pages);
  if (status != ZX_OK) {
    return status;
  }

  auto vmo = fbl::AdoptRef<VmObjectPaged>(new (&ac) VmObjectPaged(options, ktl::move(cow_pages)));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  // This creation has succeeded. Must wire up the cow pages and *then* place in the globals list.
  {
    Guard<CriticalMutex> guard{vmo->lock()};
    vmo->cow_pages_locked()->set_paged_backlink_locked(vmo.get());
    vmo->cow_pages_locked()->TransitionToAliveLocked();
  }
  vmo->AddToGlobalList();

  // The object is now 'fully created' and can now fulfill any kAlwaysPinned request. Although this
  // allows anyone who is walking the AllVmosList to see this VMO prior to its pages being
  // committed, this is fine as they are not the user depending on the pinning. If this fails we can
  // still tear down the whole object and the VmObjectPaged destructor explicitly handles the case
  // of destruction without successfully committing and pinning our pages.
  if (options & kAlwaysPinned) {
    status = rust_vm_object_paged_commit_range_pinned(vmo.get(), 0, size, /*write=*/true);
    if (status != ZX_OK) {
      return status;
    }
  }

  *obj = ktl::move(vmo);

  return ZX_OK;
}

zx_status_t VmObjectPaged::Create(uint32_t pmm_alloc_flags, uint32_t options, uint64_t size,
                                  fbl::RefPtr<VmObjectPaged>* obj) {
  if (options & (kContiguous | kCanBlockOnPageRequests)) {
    // Force callers to use CreateContiguous() instead.
    return ZX_ERR_INVALID_ARGS;
  }

  return CreateCommon(pmm_alloc_flags, options, size, obj);
}

zx_status_t VmObjectPaged::CreateContiguous(uint32_t pmm_alloc_flags, uint64_t size,
                                            uint8_t alignment_log2,
                                            fbl::RefPtr<VmObjectPaged>* obj) {
  DEBUG_ASSERT(alignment_log2 < sizeof(uint64_t) * 8);
  // make sure size is page aligned
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  // For contiguous VMOs, we need a PhysicalPageProvider to reclaim specific loaned physical pages
  // on commit.
  PhysicalPageProvider* physical_page_provider_ptr = nullptr;
  zx::result<fbl::RefPtr<PageSource>> page_source_result =
      PhysicalPageProvider::CreatePageSource(size, &physical_page_provider_ptr);
  if (page_source_result.is_error()) {
    return ZX_ERR_NO_MEMORY;
  }
  fbl::RefPtr<PageSource> page_source = ktl::move(page_source_result.value());
  auto* page_source_ptr = page_source.get();

  fbl::RefPtr<VmObjectPaged> vmo;
  zx_status_t status =
      CreateWithSourceCommon(page_source, pmm_alloc_flags, kContiguous, size, &vmo);
  if (status != ZX_OK) {
    // Ensure to close the page source we created, as it will not get closed by the VmCowPages since
    // that creation failed.
    page_source->Close();
    return status;
  }

  if (size == 0) {
    *obj = ktl::move(vmo);
    return ZX_OK;
  }

  VmPageDoublyLinkedList page_list;

  size_t num_pages = size / kPageSize;
  paddr_t pa;
  status = pmm_alloc_contiguous(num_pages, pmm_alloc_flags, alignment_log2, &pa, &page_list);
  if (status != ZX_OK) {
    LTRACEF("failed to allocate enough pages (asked for %zu)\n", num_pages);
    return ZX_ERR_NO_MEMORY;
  }
  Guard<CriticalMutex> guard{vmo->lock()};
  // Add them to the appropriate range of the object, this takes ownership of all the pages
  // regardless of outcome.
  // This is a newly created VMO with a page source, so we don't expect to be overwriting anything
  // in its page list.
  status = vmo->cow_pages_locked()->AddNewPagesLocked(
      0, &page_list, VmCowPages::CanOverwriteSlot::Empty, true, nullptr);
  if (status != ZX_OK) {
    return status;
  }

  physical_page_provider_ptr->Init(vmo->cow_pages_locked(), page_source_ptr, pa);

  *obj = ktl::move(vmo);
  return ZX_OK;
}

zx_status_t VmObjectPaged::CreateFromWiredPages(const void* data, size_t size, bool exclusive,
                                                fbl::RefPtr<VmObjectPaged>* obj) {
  LTRACEF("data %p, size %zu\n", data, size);

  fbl::RefPtr<VmObjectPaged> vmo;
  zx_status_t status = CreateCommon(PMM_ALLOC_FLAG_ANY, 0, size, &vmo);
  if (status != ZX_OK) {
    return status;
  }

  if (size > 0) {
    ASSERT(IsPageRounded(size));
    ASSERT(IsPageRounded(reinterpret_cast<uintptr_t>(data)));

    // Do a direct lookup of the physical pages backing the range of
    // the kernel that these addresses belong to and jam them directly
    // into the VMO.
    //
    // NOTE: This relies on the kernel not otherwise owning the pages.
    // If the setup of the kernel's address space changes so that the
    // pages are attached to a kernel VMO, this will need to change.

    paddr_t start_paddr = vaddr_to_paddr(data);
    ASSERT(start_paddr != 0);

    Guard<CriticalMutex> guard{vmo->lock()};

    for (size_t count = 0; count < size / kPageSize; count++) {
      paddr_t pa = start_paddr + count * kPageSize;
      vm_page_t* page = paddr_to_vm_page(pa);
      ASSERT(page);

      if (page->state() == vm_page_state::WIRED) {
        pmm_unwire_page(page);
      } else {
        // This function is only valid for memory in the boot image,
        // which should all be wired.
        panic("page used to back static vmo in unusable state: paddr %#" PRIxPTR " state %zu\n", pa,
              VmPageStateIndex(page->state()));
      }
      // This is a newly created anonymous VMO, so we expect to be overwriting zeros. A newly
      // created anonymous VMO with no committed pages has all its content implicitly zero.
      status = vmo->cow_pages_locked()->AddNewPageLocked(
          count * kPageSize, page, VmCowPages::CanOverwriteSlot::Empty, nullptr, false, nullptr);
      ASSERT_MSG(status == ZX_OK,
                 "AddNewPageLocked failed on page %zu of %zu at %#" PRIx64 " from [%#" PRIx64
                 ", %#" PRIx64 ")",
                 count, size / kPageSize, pa, start_paddr, start_paddr + size);
      DEBUG_ASSERT(!page->is_loaned());
    }

    if (exclusive && !is_physmap_addr(data)) {
      // unmap it from the kernel
      // NOTE: this means the image can no longer be referenced from original pointer
      status = VmAspace::kernel_aspace()->arch_aspace().Unmap(
          reinterpret_cast<vaddr_t>(data), size / kPageSize, ArchVmAspace::ArchUnmapOptions::None);
      ASSERT(status == ZX_OK);
    }
    if (!exclusive) {
      // Pin all the pages as we must never decommit any of them since they are shared elsewhere.
      ASSERT(vmo->cow_range_.offset == 0);
      status = vmo->cow_pages_locked()->PinRangeLocked(VmCowRange(0, size));
      ASSERT(status == ZX_OK);
    }
  }

  *obj = ktl::move(vmo);

  return ZX_OK;
}

zx_status_t VmObjectPaged::CreateExternal(fbl::RefPtr<PageSource> src, uint32_t options,
                                          uint64_t size, fbl::RefPtr<VmObjectPaged>* obj) {
  if (options & (kDiscardable | kCanBlockOnPageRequests | kAlwaysPinned)) {
    return ZX_ERR_INVALID_ARGS;
  }

  // make sure size is page aligned
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  // External VMOs always support delayed PMM allocations, since they already have to tolerate
  // arbitrary waits for pages due to the PageSource.
  return CreateWithSourceCommon(ktl::move(src), PMM_ALLOC_FLAG_ANY | PMM_ALLOC_FLAG_CAN_WAIT,
                                options | kCanBlockOnPageRequests, size, obj);
}

zx_status_t VmObjectPaged::CreateWithSourceCommon(fbl::RefPtr<PageSource> src,
                                                  uint32_t pmm_alloc_flags, uint32_t options,
                                                  uint64_t size, fbl::RefPtr<VmObjectPaged>* obj) {
  // Caller must check that size is page aligned.
  DEBUG_ASSERT(IsPageRounded(size));
  DEBUG_ASSERT(!(options & kAlwaysPinned));

  fbl::AllocChecker ac;

  // The cow pages will have a page source, so blocking is always possible.
  options |= kCanBlockOnPageRequests;

  VmCowPagesOptions cow_options = VmCowPagesOptions::kNone;
  cow_options |= VmCowPagesOptions::kPageSourceRoot;

  if (options & kContiguous) {
    cow_options |= VmCowPagesOptions::kCannotDecommitZeroPages;
  }

  if (src->properties().is_user_pager) {
    cow_options |= VmCowPagesOptions::kUserPagerBackedRoot;
  }

  fbl::RefPtr<VmCowPages> cow_pages;
  zx_status_t status = VmCowPages::CreateExternal(ktl::move(src), cow_options, size, &cow_pages);
  if (status != ZX_OK) {
    return status;
  }

  auto vmo = fbl::AdoptRef<VmObjectPaged>(new (&ac) VmObjectPaged(options, ktl::move(cow_pages)));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  // This creation has succeeded. Must wire up the cow pages and *then* place in the globals list.
  {
    Guard<CriticalMutex> guard{vmo->lock()};
    vmo->cow_pages_locked()->set_paged_backlink_locked(vmo.get());
    vmo->cow_pages_locked()->TransitionToAliveLocked();
  }
  vmo->AddToGlobalList();

  *obj = ktl::move(vmo);

  return ZX_OK;
}

zx_status_t VmObjectPaged::CreateChildSlice(uint64_t offset, uint64_t size, bool copy_name,
                                            fbl::RefPtr<VmObject>* child_vmo) {
  LTRACEF("vmo %p offset %#" PRIx64 " size %#" PRIx64 "\n", this, offset, size);

  canary_.Assert();

  // Offset must be page aligned.
  if (!IsPageRounded(offset)) {
    return ZX_ERR_INVALID_ARGS;
  }

  // Make sure size is page aligned.
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  // Slice must be wholly contained. |size()| will read the size holding the lock. This extra
  // acquisition is correct as we must drop the lock in order to perform the allocations.
  VmCowRange range;
  {
    Guard<CriticalMutex> guard{lock()};
    auto cow_range = GetCowRangeSizeCheckLocked(offset, size);
    if (!cow_range) {
      return ZX_ERR_INVALID_ARGS;
    }
    range = *cow_range;
  }

  // Forbid creating children of resizable VMOs. This restriction may be lifted in the future.
  if (is_resizable()) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint32_t options = kSlice;
  if (is_contiguous()) {
    options |= kContiguous;
  }

  // If this VMO is contiguous then we allow creating an uncached slice.  When zeroing pages that
  // are reclaimed from having been loaned from a contiguous VMO, we will zero the pages and flush
  // the zeroes to RAM.
  const bool allow_uncached = is_contiguous();
  return CreateChildReferenceCommon(options, range, allow_uncached, copy_name, nullptr, child_vmo);
}

zx_status_t VmObjectPaged::CreateChildReference(Resizability resizable, uint64_t offset,
                                                uint64_t size, bool copy_name, bool* first_child,
                                                fbl::RefPtr<VmObject>* child_vmo) {
  LTRACEF("vmo %p offset %#" PRIx64 " size %#" PRIx64 "\n", this, offset, size);

  canary_.Assert();

  // A reference spans the entirety of the parent. The specified range has no meaning, require it
  // to be zero.
  if (offset != 0 || size != 0) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (is_slice()) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  ASSERT(cow_range_.offset == 0);

  // Not supported for contiguous VMOs. Can use slices instead as contiguous VMOs are non-resizable
  // and support slices.
  if (is_contiguous()) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  if (resizable == Resizability::Resizable) {
    // Cannot create a resizable reference from a non-resizable VMO.
    if (!is_resizable()) {
      return ZX_ERR_NOT_SUPPORTED;
    }
  }

  uint32_t options = 0;

  // Reference inherits resizability from parent.
  if (is_resizable()) {
    options |= kResizable;
  }

  return CreateChildReferenceCommon(options, VmCowRange(0, UINT64_MAX), false, copy_name,
                                    first_child, child_vmo);
}

zx_status_t VmObjectPaged::CreateChildReferenceCommon(uint32_t options, VmCowRange range,
                                                      bool allow_uncached, bool copy_name,
                                                      bool* first_child,
                                                      fbl::RefPtr<VmObject>* child_vmo) {
  canary_.Assert();

  options |= kReference;

  if (can_block_on_page_requests()) {
    options |= kCanBlockOnPageRequests;
  }

  // Reference shares the same VmCowPages as the parent.
  fbl::RefPtr<VmObjectPaged> vmo;
  {
    Guard<CriticalMutex> guard{lock()};

    // We know that we are not contiguous so we should not be uncached either.
    if (self_locked()->GetMappingCachePolicyLocked() != ARCH_MMU_FLAG_CACHED && !allow_uncached) {
      return ZX_ERR_BAD_STATE;
    }

    // Once all fallible checks are performed, construct the VmObjectPaged.
    fbl::AllocChecker ac;
    vmo = fbl::AdoptRef<VmObjectPaged>(new (&ac) VmObjectPaged(options, cow_pages_, range));
    if (!ac.check()) {
      return ZX_ERR_NO_MEMORY;
    }
    AssertHeld(vmo->lock_ref());

    // There's no way good way to convince the static analysis that the vmo->lock() that we hold is
    // also the VmObject::lock() in vmo and so we disable analysis to set the cache_policy_;
    [&vmo, cache_policy = GetMappingCachePolicyLocked()]() TA_REQ(vmo->lock())
        TA_NO_THREAD_SAFETY_ANALYSIS { vmo->cache_policy_ = cache_policy; }();
    {
      Guard<CriticalMutex> child_guard{VmObject::ChildListLock::Get()};
      vmo->parent_ = this;
      const bool first = AddChildLocked(vmo.get());
      if (first_child) {
        *first_child = first;
      }
    }

    // Also insert into the reference list. The reference should only be inserted in the list of the
    // object that the cow_pages_locked() has the backlink to, i.e. the notional "owner" of the
    // VmCowPages.
    // As a consequence of this, in the case of nested references, the reference relationship can
    // look different from the parent->child relationship, which instead mirrors the child creation
    // calls as specified by the user (this is true for all child types).
    VmObjectPaged* paged_owner = cow_pages_locked()->get_paged_backlink_locked();
    // The VmCowPages we point to should have a valid backlink, either to us or to our parent (if we
    // are a reference).
    DEBUG_ASSERT(paged_owner);
    // If this object is not a reference, the |paged_owner| we computed should be the same as
    // |this|.
    DEBUG_ASSERT(is_reference() || paged_owner == this);
    AssertHeld(paged_owner->lock_ref());
    paged_owner->reference_list_.push_back(vmo.get());

    if (copy_name) {
      vmo->self_locked()->CopyNameLocked(self_locked());
    }
  }

  // Add to the global list now that fully initialized.
  vmo->AddToGlobalList();

  *child_vmo = VmObjectPaged::into_vm_object(ktl::move(vmo));

  return ZX_OK;
}

zx_status_t VmObjectPaged::CreateClone(Resizability resizable, SnapshotType type, uint64_t offset,
                                       uint64_t size, bool copy_name,
                                       fbl::RefPtr<VmObject>* child_vmo) {
  LTRACEF("vmo %p offset %#" PRIx64 " size %#" PRIx64 "\n", this, offset, size);

  canary_.Assert();

  // Copy-on-write clones of contiguous VMOs do not have meaningful semantics, so forbid them.
  if (is_contiguous()) {
    return ZX_ERR_INVALID_ARGS;
  }

  // offset must be page aligned
  if (!IsPageRounded(offset)) {
    return ZX_ERR_INVALID_ARGS;
  }

  // size must be page aligned and not too large.
  if (!IsPageRounded(size)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (size > VmObject::MAX_SIZE) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  auto cow_range = GetCowRange(offset, size);
  if (!cow_range) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  // Pre-allocate storage for VmObjectPaged before CreateCloneLocked links the new VmCowPages into
  // the hierarchy so that wrapping the child VmCowPages cannot fail on OOM.
  static_assert(alignof(VmObjectPaged) <= __STDCPP_DEFAULT_NEW_ALIGNMENT__);
  fbl::AllocChecker ac;
  void* vmo_mem = ::operator new(sizeof(VmObjectPaged), ac);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  auto free_vmo_mem = fit::defer([vmo_mem] { ::operator delete(vmo_mem, sizeof(VmObjectPaged)); });

  fbl::RefPtr<VmObjectPaged> vmo;

  {
    VmCowPages::DeferredOps deferred(cow_pages_.get());
    Guard<CriticalMutex> guard{AssertOrderedLock, lock(), cow_pages_->lock_order()};
    // check that we're not uncached in some way
    if (self_locked()->GetMappingCachePolicyLocked() != ARCH_MMU_FLAG_CACHED) {
      return ZX_ERR_BAD_STATE;
    }

    // If we are a slice we require a unidirection clone, as performing a bi-directional clone
    // through a slice does not yet have defined semantics.
    const bool require_unidirection = is_slice();
    // On success the callback runs with the lock of the new child held, which is released once it
    // returns.
    zx_status_t status = cow_pages_locked()->CreateCloneLocked(
        type, require_unidirection, *cow_range, deferred, [&](fbl::RefPtr<VmCowPages> child) {
          AssertHeld(lock_ref());

          uint32_t options = 0;
          if (resizable == Resizability::Resizable) {
            options |= kResizable;
          }
          if (can_block_on_page_requests()) {
            options |= kCanBlockOnPageRequests;
          }
          free_vmo_mem.cancel();
          vmo =
              fbl::AdoptRef<VmObjectPaged>(new (vmo_mem) VmObjectPaged(options, ktl::move(child)));
          AssertHeld(vmo->lock_ref());
          DEBUG_ASSERT(vmo->self_locked()->GetMappingCachePolicyLocked() == ARCH_MMU_FLAG_CACHED);

          // Now that everything has succeeded we can wire up cow pages references. VMO will be
          // placed in the global list later once lock has been dropped.
          vmo->cow_pages_locked()->set_paged_backlink_locked(vmo.get());
          vmo->cow_pages_locked()->TransitionToAliveLocked();

          // Install the parent.
          {
            Guard<CriticalMutex> list_guard{VmObject::ChildListLock::Get()};
            vmo->parent_ = this;

            // add the new vmo as a child before we do anything, since its
            // dtor expects to find it in its parent's child list
            AddChildLocked(vmo.get());
          }

          if (copy_name) {
            vmo->self_locked()->CopyNameLocked(self_locked());
          }
        });
    if (status != ZX_OK) {
      return status;
    }
  }

  // Add to the global list now that fully initialized.
  vmo->AddToGlobalList();

  *child_vmo = VmObjectPaged::into_vm_object(ktl::move(vmo));

  return ZX_OK;
}

void VmObjectPaged::DumpLocked(uint depth, bool verbose) const {
  canary_.Assert();

  uint64_t parent_id = 0;
  // Cache the parent value as a void* as it's not safe to dereference once the ChildListLock is
  // dropped, but we can still print out its value.
  void* parent;
  {
    Guard<CriticalMutex> guard{VmObject::ChildListLock::Get()};
    parent = parent_;
    if (parent_) {
      parent_id = parent_->user_id();
    }
  }

  for (uint i = 0; i < depth; ++i) {
    printf("  ");
  }
  printf("vmo %p/k%" PRIu64 " ref %d parent %p/k%" PRIu64 "\n", this, user_id_.load(),
         ref_count_debug(), parent, parent_id);

  char name[ZX_MAX_NAME_LEN];
  self_locked()->get_name_locked(name, sizeof(name));
  if (strlen(name) > 0) {
    for (uint i = 0; i < depth + 1; ++i) {
      printf("  ");
    }
    printf("name %s\n", name);
  }

  cow_pages_locked()->DumpLocked(depth, verbose);
}
