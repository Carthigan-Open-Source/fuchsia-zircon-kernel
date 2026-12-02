// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::{DropGuard, MaybeUninit};
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use crate::counters::define_kcounter;
use crate::kernel::deadline::{Deadline, TimerSlack};
use crate::kernel::event::Event;
use crate::kernel::types::PAddr;
use crate::platform_rs::timer::DurationMono;
use crate::vm::anonymous_page_request::AnonymousPageRequest;
use crate::vm::page::{VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_source::{
    PageProvider, PageProviderTag, PageRequest, PageRequestType, PageSource, PageSourceProperties,
};
use crate::vm::page_state::VmPageState;
use crate::vm::physical_page_borrowing_config::PhysicalPageBorrowingConfig;
use crate::vm::pmm_node::PmmOptDelayReuse;
use crate::vm::vm_cow_pages::{DeferredOps, ReplaceTarget, SupplyOptions, VmCowPages, VmCowRange};
use crate::vm::vm_page_list::VmPageSpliceList;
use crate::vm::{physmap, pmm};

use crate::ksync_kernel::TrackedMutex;
use fbl::{DoublyLinkedList, DoublyLinkedListContainable, Recyclable, RefPtr, ref_counted};
use ksync::{KMutex, LockToken, guarded, kcell_init};
use page_bindings::vm_page_state;
use pin_init::{pin_data, pinned_drop, stack_pin_init};
use vm_cow_pages_bindings::VmCowPages as CppVmCowPages;
use zx_status::Status;
use zx_types::{ZX_OK, zx_status_t};

const LOCAL_TRACE: u32 = 0;

define_kcounter!(PHYSICAL_RECLAIM_TOTAL_REQUESTS, "physical.reclaim.total_requests", Sum);
define_kcounter!(PHYSICAL_RECLAIM_SUCCEEDED_REQUESTS, "physical.reclaim.succeeded_requests", Sum);
define_kcounter!(PHYSICAL_RECLAIM_FAILED_REQUESTS, "physical.reclaim.failed_requests", Sum);

/// Page provider implementation that provides requested loaned physical pages.
///
/// This is used by contiguous VMOs which have had pages decommitted, when the pages are again
/// committed. The reason we use a PageProvider for this is it lines up well with the pager model in
/// the sense that a page request can be processed while not holding the contiguous VMO's lock.
///
/// PhysicalPageProvider always operates async (similar to PagerProxy), because we'd like to (in
/// typical non-overlapping commit/decommit usage) have one batch that covers the entire commit,
/// regardless of the fact that some of the pages may already be free and therefore could be
/// immediately obtained. Quite often at least one page will be presently owned by a different
/// VMO, so we may as well always do one big async batch that deals with all the presently
/// non-FREE pages.
#[guarded]
#[ref_counted]
#[derive(Recyclable)]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct PhysicalPageProvider {
    #[mutex]
    mtx: KMutex<TrackedMutex>,

    /// Loaned pages should only have their loaned state manipulated by their 'owner', and should
    /// only have their loaned state inspected when it is known to be stable. Due to the
    /// cancellable nature of page requests we generally cannot know when inspecting a page if it
    /// is actually loaned out, or was previously loaned out but this is an old page requests and
    /// we could be racing with it no longer being loaned (or potentially be loaned again). As such
    /// we use this lock to ensure that, whenever we cannot be certain that there is no other actor
    /// that could be manipulating or inspecting the loaned state, we force a serialization.
    #[mutex]
    loaned_state_lock: KMutex<TrackedMutex>,

    /// Serializes request processing in `wait_on_event` (and `unloan_range_locked`).
    ///
    /// Because a `PageRequest` may be cancelled while already dequeued and in flight, a second
    /// overlapping request can be queued and dequeued while an earlier `unloan_range_locked` has
    /// dropped `loaned_state_lock` across `call_unlocked`, or while unloaned pages are still in
    /// transit to `supply_pages_locked` / re-loaning on failure. Holding this lock across the
    /// request-processing loop ensures at most one thread is unloaning or supplying pages for this
    /// provider at a time, while `loaned_state_lock` continues to serialize loaned-state
    /// transitions with `free_pages`.
    #[mutex]
    request_processing_lock: KMutex<TrackedMutex>,

    /// Only written once, under `mtx`, just after construction.  Reads after that don't need to be
    /// under `mtx`.
    ///
    /// This is set to the physical base address of the associated VmCowPages.  We track this here
    /// and not in VmCowPages because VmCowPages intentionally doesn't directly know about
    /// contiguous concerns such as `phys_base`.
    ///
    /// The write-once-then-read-unlocked discipline is expressed with an atomic: `init_ptrs`
    /// stores with `Release` and every unlocked read loads with `Acquire`.
    phys_base: AtomicU64,

    /// Set to the total size in bytes of the associated VmCowPages, to allow for asserts that
    /// requests are in range.  While we could ask VmCowPages each time, the `size` doesn't change
    /// for contiguous VMOs, so caching here keeps things simpler (for now).
    size: u64,

    /// Same write-once discipline as `phys_base`.
    ///
    /// The pointee is only guaranteed live until our `PageSource` has been detached (see
    /// `init_ptrs`); the remaining deref sites, `free_pages`, `on_detach` (debug builds only) and
    /// `wait_on_event`, each document why it is live there. It must never be dereferenced in
    /// `drop`: a `PageRequest` can keep our `PageSource` (and hence us) alive past the
    /// `VmCowPages` lifetime (https://fxbug.dev/565516649).
    cow_pages: AtomicPtr<CppVmCowPages>,

    /// Same write-once discipline as `phys_base`.
    page_source: AtomicPtr<PageSource>,

    /// To cease loaning pages all pages first become owned by the physical page provider and get
    /// collected in `free_list`, upon which they can be returned (i.e. freed) to the PMM.
    #[guarded_by(mtx)]
    #[pin]
    free_list: VmPageDoublyLinkedList,

    /// Queue of `PageRequest`s that have been sent to us and not yet processed. `wait_on_event`
    /// drains this queue before waiting on the event it was given.
    #[guarded_by(mtx)]
    #[pin]
    pending_requests: DoublyLinkedList<NonNull<PageRequest>, PageProviderTag>,

    /// Modifications to `detached` are guarded by both our lock and the `cow_pages` lock to provide
    /// us a way to synchronize the processing of requests (which happen in a different thread
    /// context) with becoming detached, as these can otherwise happen concurrently. Through the
    /// use of `detached` the `wait_on_event` logic can ensure that when it calls back into the
    /// `cow_pages` it is not racing with dead transition and potentially supply pages to closed or
    /// closing VMO. See comments in `wait_on_event` and `on_detach` for more.
    #[guarded_by(mtx)]
    detached: bool,

    #[guarded_by(mtx)]
    closed: bool,
}

// SAFETY: All mutable state is guarded by `mtx` or is atomic, and `size` is never modified. The
// pointers in `pending_requests` refer to page requests that their `PageSource` keeps alive while
// they are queued, `free_list` holds pages this provider owns, and `cow_pages` and `page_source`
// are only dereferenced where the pointee is known to be live (see the fields).
unsafe impl Send for PhysicalPageProvider {}
// SAFETY: See the `Send` implementation above.
unsafe impl Sync for PhysicalPageProvider {}

impl PhysicalPageProvider {
    /// Sentinel value representing an uninitialized `phys_base`.
    const INVALID_PHYS_BASE: u64 = u64::MAX;

    /// Creates a `PhysicalPageProvider` for a contiguous VMO of `size` bytes.
    pub fn create(size: u64) -> Result<RefPtr<Self>, Status> {
        debug::ltracef!("\n");
        fbl::pin_make_ref_counted!(Self {
            mtx <- KMutex::init(),
            loaned_state_lock <- KMutex::init(),
            request_processing_lock <- KMutex::init(),
            phys_base: AtomicU64::new(Self::INVALID_PHYS_BASE),
            size,
            cow_pages: AtomicPtr::new(core::ptr::null_mut()),
            page_source: AtomicPtr::new(core::ptr::null_mut()),
            free_list <- kcell_init(VmPageDoublyLinkedList::new()),
            pending_requests <- kcell_init(DoublyLinkedList::new()),
            detached: false.into(),
            closed: false.into(),
        })
        .map_err(|_: kalloc::AllocError| Status::NO_MEMORY)
    }

    /// Creates a `PhysicalPageProvider` for a contiguous VMO of `size` bytes together with the
    /// `PageSource` that forwards page requests to it.
    ///
    /// Returns the `PageSource` and a pointer to the provider, which the `PageSource` owns and so
    /// keeps alive.
    pub fn create_page_source(size: u64) -> Result<(RefPtr<PageSource>, NonNull<Self>), Status> {
        let page_provider = Self::create(size)?;
        // SAFETY: `RefPtr::as_ptr` returns the non-null pointer the `RefPtr` holds.
        let provider_ptr =
            unsafe { NonNull::new_unchecked(RefPtr::as_ptr(&page_provider).cast_mut()) };
        let page_source = PageSource::create(page_provider)?;
        Ok((page_source, provider_ptr))
    }

    /// Initializes associated pointers and physical base address.
    ///
    /// Called shortly after construction, before any use.
    ///
    /// # Safety
    ///
    /// Must be called at most once. `cow_pages` must be the `VmCowPages` this provider is attached
    /// to and `page_source` the non-null `PageSource` that owns this provider. `cow_pages` must
    /// stay live until `page_source` has been detached (by `PageSource::detach` or
    /// `PageSource::close`), and that detach must happen with the `cow_pages` lock held.
    /// `page_source` must stay live for at least as long as `cow_pages` does. `phys_base` must be
    /// the page-aligned base of the contiguous range of `size` bytes of allocated pages owned by
    /// that `VmCowPages`, since the provider returns that whole range to the PMM when it is
    /// dropped.
    unsafe fn init_ptrs(
        &self,
        cow_pages: *mut CppVmCowPages,
        page_source: *mut PageSource,
        phys_base: u64,
    ) {
        debug_assert!(!cow_pages.is_null());
        debug_assert!(!page_source.is_null());
        debug_assert!(!::page::is_aligned(Self::INVALID_PHYS_BASE as usize));
        debug_assert!(::page::is_aligned(phys_base as usize));
        debug_assert!(self.cow_pages.load(Ordering::Acquire).is_null());
        debug_assert_eq!(self.phys_base.load(Ordering::Acquire), Self::INVALID_PHYS_BASE);
        ksync::lock!(let _guard = self.lock_mtx());
        self.cow_pages.store(cow_pages, Ordering::Release);
        self.page_source.store(page_source, Ordering::Release);
        self.phys_base.store(phys_base, Ordering::Release);
    }

    /// Dequeues the next pending request from the queue, returning (offset, length).
    ///
    /// If there are no more requests in `pending_requests`, returns `None`.
    ///
    /// If `pending_requests` has another request, returns `Some((request_offset,
    /// request_length))`, where `request_offset` is the offset of that request and
    /// `request_length` is its length.
    fn dequeue_request(&self) -> Option<(u64, u64)> {
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        // `closed` can be true here, but if `closed` is true, then `pending_requests` is also
        // empty, so we won't process any more requests once `closed` is true. However, there is
        // also no point in processing requests if we have detached, as these requests will be
        // cancelled anyhow.
        debug_assert!(!*fields.closed || fields.pending_requests.is_empty());
        if fields.pending_requests.is_empty() || *fields.detached {
            // Done with all requests (or remaining requests cancelled).
            return None;
        }
        let request = fields.pending_requests.pop_front();
        debug_assert!(request.is_some());
        // SAFETY: We just checked there is a pending request.
        let request = unsafe { request.unwrap_unchecked() };
        // SAFETY: `pop_front` yields a request that was queued by `send_async_request` and that
        // `PageSource` keeps alive at least until it is cleared from the queue, which cannot
        // happen while we hold `mtx`.
        let request = unsafe { request.as_ref() };
        debug_assert_eq!(Self::get_request_type(request), PageRequestType::Read);
        let offset = Self::get_request_offset(request);
        let length = Self::get_request_len(request);
        debug_assert!(range_check::in_range_max(offset, length, self.size));
        Some((offset, length))
    }

    /// Helper that unloans any loaned pages in the specified range and puts them, in offset
    /// order, in `pages`. Any pages that are not loaned will not be returned, and the caller must
    /// tolerate gaps in the list.
    ///
    /// Requires `request_processing_lock` to be held so that no concurrent unloan can race across
    /// the `loaned_state_lock` `call_unlocked` window between `cancel_loan` and `end_loan`.
    fn unloan_range_locked(
        &self,
        _request_token: &LockToken<'_, PhysicalPageProviderRequestProcessingLockClass>,
        range_offset: u64,
        length: u64,
        pages: Pin<&mut VmPageDoublyLinkedList>,
    ) {
        self.unloan_range_impl(range_offset, length, pages);
    }

    /// Exclusive-access entry point for `PinnedDrop::drop`.
    ///
    /// Because `Pin<&mut Self>` guarantees exclusive ownership, no concurrent `wait_on_event` can
    /// exist and `request_processing_lock` must not be acquired here:
    /// `PageSource::populate_request` can drop a stale `RefPtr<PageSource>` while holding another
    /// VMO's locks, which would invert lock ordering with `request_processing_lock`.
    fn unloan_range_mut(
        self: Pin<&mut Self>,
        range_offset: u64,
        length: u64,
        pages: Pin<&mut VmPageDoublyLinkedList>,
    ) {
        self.as_ref().get_ref().unloan_range_impl(range_offset, length, pages);
    }

    /// Shared implementation of `unloan_range_locked` and `unloan_range_mut`.
    ///
    /// Callers must guarantee exclusive request-processing access via either
    /// `request_processing_lock` or `Pin<&mut Self>`.
    fn unloan_range_impl(
        &self,
        range_offset: u64,
        length: u64,
        mut pages: Pin<&mut VmPageDoublyLinkedList>,
    ) {
        // Notify borrowing config that an unloan is starting. This temporarily disables background
        // page borrowing/sweeping in ProcessLruQueue to avoid lock contention on the borrowing
        // VMOs' `paged_vmo_lock` (which are part of the active working set) between the LRU thread
        // and this unloaning thread.
        PhysicalPageBorrowingConfig::get().notify_unloan_started();
        let _cleanup =
            DropGuard::new((), |()| PhysicalPageBorrowingConfig::get().notify_unloan_finished());

        let phys_base = self.phys_base.load(Ordering::Acquire);
        debug_assert_ne!(phys_base, Self::INVALID_PHYS_BASE);

        ksync::lock!(let mut loaned_guard = self.lock_loaned_state_lock());

        // Evict needed physical pages from other VMOs, so that needed physical pages become free.
        // This is iterating over the destination offset in `cow_pages`.  The needed pages can be
        // scattered around in various VMOs and offsets of those VMOs and, by the time we get to
        // looking at them, could even already be returned to the PMM and free.
        let range_end = range_offset.wrapping_add(length);
        let mut offset = range_offset;
        while offset < range_end {
            let paddr = PAddr((phys_base + offset) as usize);
            offset += ::page::SIZE as u64;

            let page_ptr = pmm::paddr_to_vm_page(paddr);
            debug_assert!(page_ptr.is_some());
            let page_ptr = page_ptr.unwrap();
            // Page should never have entered the regular FREE state as it should either be
            // loaned out in a VMO, in the FREE_LOANED state, or owned by us in our VmCowPages.
            // SAFETY: `page_ptr` is a valid page whose state we are serialized against by the
            // `loaned_state_lock`.
            debug_assert!(!unsafe { page_ptr.is_free() });

            // If the page is not currently loaned out, then skip, our work here is done.
            // SAFETY: `page_ptr` is a valid page whose loaned state we hold the
            // `loaned_state_lock` for.
            if !unsafe { page_ptr.is_loaned() } {
                continue;
            }

            // SAFETY: `page_ptr` is a valid allocated page.
            unsafe {
                // Cancel the loan allowing us to track the page down.
                pmm::node().cancel_loan(page_ptr);
            }

            // Cancelling the loan took the loaned pages lock and so just prior to that
            // completing we knew that every page was either:
            //  1. Found in the LOANED_FREE state, and is therefore still in that state.
            //  2. Completely installed in a VMO with a valid backlink.
            // SAFETY: `page_ptr` is a valid page.
            if !unsafe { page_ptr.is_free_loaned() } {
                // Between cancelling the loan and now, the page could be in the progress of
                // migrating back to the PMM. If we just perform `get_cow_for_loaned_page` then we
                // could observe a scenario where the page is still in the OBJECT state, but
                // has its backlink cleared. To avoid this we perform the lookup under the
                // loaned pages lock, ensuring we either see the page while it is still in the
                // VMO, with a valid backlink, or after it has fully migrated back to the PMM.
                let mut maybe_vmo_backlink = None;
                pmm::node().with_loaned_page(page_ptr, |page| {
                    // SAFETY: `page` is held in the loaned state by `with_loaned_page`, and we
                    // just cancelled its loan, so its state is not changing under us.
                    maybe_vmo_backlink =
                        unsafe { pmm::page_queues().get_cow_for_loaned_page(page) };
                });
                // Either we got a backlink, or the page is already back in the PMM.
                // SAFETY: `page_ptr` is a valid page.
                debug_assert!(maybe_vmo_backlink.is_some() || unsafe { page_ptr.is_free_loaned() });
                if let Some(vmo_backlink) = maybe_vmo_backlink {
                    let backlink_offset = vmo_backlink.offset;
                    // A backlink for a loaned page always carries a cow.
                    let cow_container = vmo_backlink.cow.expect("backlink without a cow");
                    // As we will be calling back into the VMO we want to drop the loaned state
                    // lock to both avoid lock ordering issues, and to not excessively hold the
                    // lock. During this section we are not modifying or inspecting the loaned
                    // state so the lock is not needed. The cow page we call may inspect the loaned
                    // state, but it does so iff it knows it is the owner and so it may safely do
                    // so.
                    loaned_guard.as_mut().call_unlocked(|| {
                        // SAFETY: `page_ptr` is a valid object-associated page.
                        debug_assert!(!unsafe { page_ptr.is_always_need() });
                        let mut needs_evict = true;

                        // Check if we should attempt to replace the page to avoid eviction.
                        if PhysicalPageBorrowingConfig::get().is_replace_on_unloan_enabled() {
                            let mut page_request = AnonymousPageRequest::new();
                            let replace_result = cow_container.replace_page(
                                page_ptr,
                                backlink_offset,
                                ReplaceTarget::NonLoaned(&mut page_request),
                            );
                            // If replacement failed for any reason, fall back to eviction. If
                            // replacement succeeded then the page got directly returned to the
                            // pmm.
                            needs_evict = replace_result.is_err();
                            if replace_result == Err(Status::SHOULD_WAIT) {
                                page_request.cancel();
                            }
                            // If replacement succeeded, i.e. we are not going to fall back to
                            // eviction, then the page should be back in the PMM.
                            // SAFETY: `page_ptr` is a valid page.
                            debug_assert!(needs_evict || unsafe { page_ptr.is_free_loaned() });
                        }
                        if needs_evict {
                            // SAFETY: Per `PageQueues::get_cow_for_loaned_page`'s
                            // `# Safety-usable invariant`, `cow_container.can_evict()` holds. For
                            // the lock context, `unloan_range` releases `loaned_state_lock` for
                            // this closure and holds no other lock, and both callers
                            // (`wait_on_event` via `PageRequest::wait`, which asserts no locks
                            // held, and `PhysicalPageProvider::drop` when the last
                            // `RefPtr<PageSource>` drops unlocked; per `PageRequest::wait`'s
                            // `# Safety-usable invariant`, `wait` drops `src` after
                            // `assert_no_locks_held`, and `PageSource::populate_request` asserts
                            // against cross-`PageSource` reuse while `src` is populated so it
                            // never drops a foreign `RefPtr<PageSource>` under VM locks) run in a
                            // blockable context with no `VmCowPages` lock, `paged_vmo_lock`,
                            // spinlock, current-thread lock, or active `ChainLockTransaction`
                            // held.
                            let reclaimed = unsafe {
                                cow_container.evict_loaned_page(page_ptr, backlink_offset)
                            };
                            // Either we succeeded eviction, or another thread raced and did it
                            // first. If another thread did it first then it would have done so
                            // under the VMO lock, which we have since acquired, and so we know
                            // the page is either on the way (in a FreeLoanedPagesHolder) or in
                            // the PMM. We can ensure the page is fully migrated to the PMM by
                            // waiting for any holding to be concluded.
                            // SAFETY: `page_ptr` is a valid page.
                            debug_assert!(
                                reclaimed.is_err() || unsafe { page_ptr.is_free_loaned() }
                            );
                            // SAFETY: `page_ptr` is a valid page.
                            if !unsafe { page_ptr.is_free_loaned() } {
                                // The empty closure is deliberate: this synchronizes with any
                                // pending free holder without inspecting the page.
                                pmm::node().with_loaned_page(page_ptr, |_| {});
                                // SAFETY: `page_ptr` is a valid page.
                                debug_assert!(unsafe { page_ptr.is_free_loaned() });
                            }
                        }
                    });
                }
                // For all the scenarios, no backlink, successful replacement or eviction attempts,
                // the page must have ended up in the PMM.
                // SAFETY: `page_ptr` is a valid page.
                assert!(unsafe { page_ptr.is_free_loaned() });
            }

            // Now that the page is definitely in the FREE_LOANED state, gain ownership from the
            // PMM.
            // SAFETY: `page_ptr` is in FREE_LOANED state and gaining ownership from PMM.
            unsafe {
                pmm::node().end_loan(page_ptr);
            }
            debug_assert_eq!(page_ptr.state(), VmPageState(vm_page_state::ALLOC));
            // SAFETY: `page_ptr` is a valid allocated page pointer that we now own, and the page
            // outlives its membership in `pages`.
            unsafe { pages.as_mut().push_back_raw(page_ptr.as_non_null()) };
        } // for pages of request
    }

    /// Processes all queued page requests while holding `request_processing_lock`.
    ///
    /// Holding `request_processing_lock` across the entire loop ensures at most one thread is
    /// unloaning, supplying, or re-loaning pages for this provider at a time even if a request is
    /// cancelled while already dequeued.
    fn process_pending_requests(
        &self,
        cow_ref: &VmCowPages,
        page_source: &PageSource,
        phys_base: u64,
    ) {
        ksync::lock!(let request_guard = self.lock_request_processing_lock());
        while let Some((request_offset, request_length)) = self.dequeue_request() {
            debug_assert!(
                request_offset.checked_add(request_length).is_some_and(|end| end > request_offset)
            );
            stack_pin_init!(let unloaned_pages = VmPageDoublyLinkedList::new());
            // These are ordered by `cow_pages` offsets (destination offsets), but may have gaps
            // due to not all the pages being loaned.
            self.unloan_range_locked(
                request_guard.token(),
                request_offset,
                request_length,
                unloaned_pages.as_mut(),
            );

            stack_pin_init!(let contiguous_pages = VmPageDoublyLinkedList::new());
            // Process all the loaned pages by finding any contiguous runs and processing those as
            // a batch. There is no correctness reason to process them in batches, but it is more
            // efficient for the `cow_pages` to receive a run where possible instead of repeatedly
            // being given single pages.
            while !unloaned_pages.is_empty() {
                let next_paddr = unloaned_pages.front().unwrap().paddr().0;
                if contiguous_pages.is_empty()
                    || (contiguous_pages.back().unwrap().paddr().0 + ::page::SIZE) == next_paddr
                {
                    let page = unloaned_pages.as_mut().pop_front().unwrap();
                    // SAFETY: `page` is a valid page popped from `unloaned_pages`.
                    unsafe { contiguous_pages.as_mut().push_back_raw(page) };
                    // Generally want to keep trying to find more contiguous pages, unless there
                    // are no more pages.
                    if !unloaned_pages.is_empty() {
                        continue;
                    }
                }

                // An interfering decommit can occur after we've moved these pages into VmCowPages,
                // but not yet moved the entire commit request into VmCowPages.  If not all pages
                // end up present in `cow_pages` on return to the user from the present commit, due
                // to concurrent decommit, that's just normal commit semantics.
                //
                // Supply the pages we got to `cow_pages`.  Also tell it what range to claim is
                // supplied now for convenience.
                //
                // If there's an interfering decommit, then that decommit can only interfere after
                // we've added the pages to VmCowPages, so isn't an immediate concern here.
                //
                // We want to use `VmCowPages::supply_pages` to avoid a proliferation of VmCowPages
                // code that calls `on_pages_supplied` / `on_pages_failed`, so to call
                // `supply_pages` we need a VmPageSpliceList.  We put all the pages in the "head"
                // portion of the VmPageSpliceList since there are no VmPageListNode(s) involved in
                // this path.  We also zero the pages here, since `supply_pages` doesn't do that.
                //
                // We can zero the pages before we supply them, which avoids holding the
                // `VmCowPages::lock` while zeroing, and also allows us to flush the zeroes to RAM
                // here just in case any client is (incorrectly) assuming that non-pinned pages
                // necessarily remain cache clean once they are cache clean.
                let mut supply_length = 0u64;
                for p in contiguous_pages.iter() {
                    let vaddr = physmap::paddr_to_physmap(p.paddr());
                    debug_assert_ne!(vaddr.0, 0);
                    // SAFETY: `vaddr` points to valid physical memory mapped in physmap.
                    unsafe {
                        crate::arch_rs::ops::zero_page(vaddr);
                        crate::arch_rs::cache::arch_clean_invalidate_cache_range(
                            vaddr.0,
                            ::page::SIZE,
                        );
                    }
                    supply_length += ::page::SIZE as u64;
                }
                let first_paddr = contiguous_pages.front().unwrap().paddr().0 as u64;
                let supply_offset = first_paddr - phys_base;

                stack_pin_init!(let splice_list = VmPageSpliceList::new());

                // Any pages that do not get supplied for any reason, due to failures from supply
                // or because we got detached, should be re-loaned.
                let mut guard = DropGuard::new(
                    (splice_list.as_mut(), contiguous_pages.as_mut()),
                    move |(mut splice_list, mut contiguous_pages)| {
                        // Pop all remaining content off of this splice list, appending any pages
                        // to `contiguous_pages`.
                        while !splice_list.is_processed() {
                            let mut page_or_marker = splice_list.as_mut().pop();
                            if page_or_marker.is_page() {
                                let p = page_or_marker.release_page();
                                // SAFETY: `p` was just released from the splice list, which had
                                // sole ownership of it, so it is a valid page that nothing else
                                // references.
                                let page = unsafe { p.as_ref() };
                                debug_assert!(!page.get_node().in_container());
                                // SAFETY: `p` is a valid page that is not in any container, and
                                // the pages backing `VmPage`s outlive their membership in
                                // `contiguous_pages`.
                                unsafe { contiguous_pages.as_mut().push_back_raw(p.as_non_null()) };
                            }
                        }

                        if !contiguous_pages.is_empty() {
                            ksync::lock!(let _guard = self.lock_loaned_state_lock());
                            // We're about to return these pages to the PMM.  There is no need to
                            // delay their reuse because we know these pages would have never been
                            // involved in a DMA, because they have never been pinned, because we
                            // don't pin loaned pages.  See
                            // `VmCowPages::replace_pages_with_non_loaned_locked`.
                            let delay_reuse = PmmOptDelayReuse::Default;
                            // SAFETY: The pages in `contiguous_pages` are valid and owned by us.
                            unsafe {
                                pmm::node().begin_loan(contiguous_pages.as_mut(), delay_reuse);
                            }
                        }
                    },
                );

                let (splice_list, contiguous_pages) = &mut *guard;
                let status = VmPageSpliceList::create_from_page_list(
                    supply_length,
                    contiguous_pages.as_mut(),
                    splice_list.as_mut(),
                );
                if let Err(status) = status {
                    // Only possible error is out of memory.
                    assert_eq!(status, Status::NO_MEMORY);
                    debug_assert!(PageSource::is_valid_internal_failure_code(status));
                    page_source.on_pages_failed(supply_offset, supply_length, status);
                    // Do not attempt to then supply the pages, move to the next range.
                    continue;
                }
                debug_assert!(contiguous_pages.is_empty());

                // First take the VMO lock before taking our lock to ensure lock ordering is
                // correct. As we hold a reference we know that even if racing with `on_close` this
                // is a valid object.
                //
                // `deferred` is declared before the lock guard so that it is destructed after the
                // guard releases the lock, which is what lets it perform its deferred actions
                // unlocked.
                stack_pin_init!(let deferred = DeferredOps::new(cow_ref));
                {
                    ksync::lock!(let mut cow_lock = cow_ref.lock());
                    // Now take our lock and check to see if we have been detached.
                    let detached = {
                        ksync::lock!(let provider_guard = self.lock_mtx());
                        *provider_guard.fields().detached
                    };
                    // We can use the cached value of `detached` since `on_detach` only runs with
                    // the VMO lock held, which we presently hold. This means that if detached is
                    // false we can safely call VMO methods knowing that we are not racing with any
                    // detach or close attempts.
                    if !detached {
                        // The splice list being inserted only contains true `VmPage`s, so we
                        // don't need to call `process_pages_for_supply` to dereference them.
                        // SAFETY: `cow_lock` holds `cow_ref`'s own lock, so `token_mut()` witnesses
                        // ownership of `cow_ref`'s own lock. `supply_offset` and `supply_length`
                        // are page-aligned, and
                        // `deferred` was constructed for `cow_ref`. `cow_ref` is the non-hidden
                        // root VMO this provider backs (so it has no ancestors, and this thread is
                        // blockable with no spinlocks or active `ChainLockTransaction`), and this
                        // provider is not a user pager (see `properties`), so `cow_ref` is not
                        // user-pager backed. `splice_list` is finalized at position 0 with
                        // length `supply_length` and contains the pages that `unloan_range_locked`
                        // just unloaned for this request and no references: `ALLOC`-state pages of
                        // the range of `cow_ref`, so belonging to it, that are no longer loaned,
                        // each owned by its one slot of the splice list.
                        // `cow_ref` was `LifeCycle::Alive` when `deferred` was constructed above.
                        // It was past `LifeCycle::Init`: the `cow_pages` pointer it was upgraded
                        // from is only set by `init_ptrs`, which `VmObjectPaged::CreateContiguous`
                        // calls after the creation of the VMO has made it `Alive`. And it had not
                        // begun its dead transition, as that sets `LifeCycle::Dying` and runs
                        // `on_detach` (through `PageSource::close`) under one hold of the lock of
                        // the VMO, and `detached` is still false here under that lock. So
                        // `deferred` holds the `paged_vmo_lock` that freeing a page that could not
                        // be supplied needs.
                        // This function took the lock of `cow_ref` itself (`cow_lock`), runs no
                        // raw traversal of its page list and holds no reference into it.
                        let supply_result = unsafe {
                            cow_ref.supply_pages_locked(
                                cow_lock.as_mut().token_mut(),
                                VmCowRange::new(supply_offset, supply_length),
                                splice_list.as_mut(),
                                SupplyOptions::PhysicalPageProvider,
                                deferred.as_mut(),
                                None,
                            )
                        };
                        if let Err(supply_result) = supply_result {
                            // Supply can only fail due to being out of memory as we currently
                            // hold the lock and know that it cannot be racing with a detach for
                            // close.
                            debug_assert_eq!(supply_result, Status::NO_MEMORY);
                            debug_assert!(PageSource::is_valid_internal_failure_code(
                                supply_result
                            ));
                            page_source.on_pages_failed(
                                supply_offset,
                                supply_length,
                                supply_result,
                            );
                        }
                    }
                }
            }
            debug_assert!(contiguous_pages.is_empty() && unloaned_pages.is_empty());
        } // while have requests to process
    }
}

impl PageProvider for PhysicalPageProvider {
    /// Returns the static page source properties.
    fn properties(&self) -> PageSourceProperties {
        PageSourceProperties { is_user_pager: false, supports_request_type: [true, false, false] }
    }

    /// Queues an asynchronous read request.
    ///
    /// Called under lock of contiguous VMO that needs the pages.  The request is later processed
    /// at the start of `wait_on_event`.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::send_async_request`].
    unsafe fn send_async_request(&self, request: &PageRequest) {
        debug_assert_ne!(self.phys_base.load(Ordering::Acquire), Self::INVALID_PHYS_BASE);
        debug_assert_eq!(Self::get_request_type(request), PageRequestType::Read);
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        assert!(!*fields.closed);

        // PhysicalPageProvider always operates async (similar to PagerProxy), because we'd like
        // to (in typical non-overlapping commit/decommit usage) have one batch that covers the
        // entire commit, regardless of the fact that some of the pages may already be free and
        // therefore could be immediately obtained.  Quite often at least one page will be
        // presently owned by a different VMO, so we may as well always do one big async batch
        // that deals with all the presently non-FREE_LOANED pages.
        //
        // At this point the page may be FREE_LOANED, or in use by a different VMO. Allocation of
        // a new page to a VMO has an interval during which the page is not free, but also isn't
        // state == OBJECT yet.  During processing we rely on that interval occurring only under
        // the other VMO's lock, but we can't acquire the other VMO's lock here since we're
        // already currently holding the underlying owning contiguous VMO's lock.
        // SAFETY: The caller guarantees `request` is not in any `PageProviderTag` list and stays
        // live, pinned and owned by this provider until it is cleared or swapped out, both of
        // which remove it from `pending_requests` under `mtx`.
        unsafe { fields.pending_requests.push_back_raw(NonNull::from(request)) };
    }

    /// Removes a previously queued asynchronous request.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::clear_async_request`].
    unsafe fn clear_async_request(&self, request: &PageRequest) {
        debug_assert_ne!(self.phys_base.load(Ordering::Acquire), Self::INVALID_PHYS_BASE);
        debug_assert_eq!(Self::get_request_type(request), PageRequestType::Read);
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        assert!(!*fields.closed);
        // SAFETY: `mtx` is held, serializing access to this provider's `PageProviderTag` list.
        if unsafe { request.in_container() } {
            // SAFETY: The caller guarantees `request` is owned by this provider, so if it is in a
            // `PageProviderTag` list, that list is this `pending_requests`.
            let _ = unsafe { fields.pending_requests.erase(request) };
        }

        // No need to chase down any currently-processing request here, since before processing
        // a request, we stash the values of all fields we need from the PageRequest under the
        // lock.  So any currently-processing request is independent from the PageRequest that
        // started it.
    }

    /// Swaps an old request node with a new request node in the pending queue.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::swap_async_request`].
    unsafe fn swap_async_request(&self, old: &PageRequest, new_req: &PageRequest) {
        debug_assert_ne!(self.phys_base.load(Ordering::Acquire), Self::INVALID_PHYS_BASE);
        debug_assert_eq!(Self::get_request_type(old), PageRequestType::Read);
        debug_assert_eq!(Self::get_request_type(new_req), PageRequestType::Read);
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        assert!(!*fields.closed);
        // SAFETY: `mtx` is held, serializing access to this provider's `PageProviderTag` list.
        if unsafe { old.in_container() } {
            let mut pending_requests = fields.pending_requests;
            // SAFETY: The caller guarantees `old` is owned by this provider, so it is in this
            // `pending_requests`, and that `new_req` is not in any `PageProviderTag` list and
            // stays live, pinned and owned by this provider until it is cleared or swapped out.
            unsafe {
                pending_requests.as_mut().cursor_at(old).insert_before_raw(NonNull::from(new_req));
                let _ = pending_requests.erase(old);
            }
        }
    }

    /// Frees pages back to PMM or queues them into `free_list` if detached.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::free_pages`].
    unsafe fn free_pages(&self, mut pages: Pin<&mut VmPageDoublyLinkedList>) {
        {
            // Check if we are detached, and if so put the pages straight in the `free_list` instead
            // of loaning them out, since we will be being closed soon and will only have to go and
            // retrieve them.
            // Also check for the case where we're not fully initialized yet. It's possible to fail
            // partway through inserting pages during creation, which will require freeing any
            // already inserted pages back to the PMM.
            ksync::lock!(let mut guard = self.lock_mtx());
            let fields = guard.as_mut().fields_mut();
            if *fields.detached || self.phys_base.load(Ordering::Acquire) == Self::INVALID_PHYS_BASE
            {
                fields.free_list.splice(pages.as_mut());
                return;
            }
        }
        // This should always be called in a way that is serialized with other operations on our
        // cow_pages, otherwise there is a race where an operation on the cow_pages could observe an
        // absence of pages, but then be unable to retrieve them because it is not synchronized with
        // this free_pages call. Both parties using the paged_vmo_lock serves to create a
        // synchronization that avoids this scenario.
        let page_source = self.page_source.load(Ordering::Acquire);
        assert!(!page_source.is_null());
        // SAFETY: `page_source` is written exactly once by `init_ptrs` and never modified
        // afterwards, so it is the `PageSource` that owns this provider, which the caller
        // guarantees is live (see `PageProvider::free_pages`).
        let page_source = unsafe { &*page_source };
        debug_assert!(page_source.paged_vmo_lock_is_held());
        // This marks the pages loaned, and makes them FREE_LOANED for potential use by other
        // clients that are ok with getting loaned pages when allocating. Must hold the
        // `loaned_state_lock` as we are manipulating the loaned state of pages that could get
        // inspected by `unloan_range_locked` due to interactions with cancelled page requests.
        ksync::lock!(let _guard = self.lock_loaned_state_lock());
        let cow_pages = self.cow_pages.load(Ordering::Acquire);
        let delay_reuse = if cow_pages.is_null() {
            PmmOptDelayReuse::Default
        } else {
            // SAFETY: `cow_pages` is written exactly once by `init_ptrs` and never modified
            // afterwards, so it is the owning `VmCowPages`, which the caller guarantees is live
            // (see `PageProvider::free_pages`).
            unsafe { VmCowPages::from_raw_ref(cow_pages) }.should_delay_reuse_on_free()
        };
        // SAFETY: `pages` contains valid allocated pages that we own.
        unsafe {
            pmm::node().begin_loan(pages, delay_reuse);
        }
    }

    /// Validates that `page` matches `phys_base + offset` for debugging.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::debug_is_page_ok`].
    unsafe fn debug_is_page_ok(&self, page: VmPagePtr, offset: u64) -> bool {
        ksync::lock!(let _guard = self.lock_mtx());
        let cow_pages = self.cow_pages.load(Ordering::Acquire);
        let phys_base = self.phys_base.load(Ordering::Acquire);
        debug_assert_eq!(!cow_pages.is_null(), phys_base != Self::INVALID_PHYS_BASE);
        // Assume pages added before we know the `cow_pages` or `phys_base` are ok.
        if cow_pages.is_null() {
            return true;
        }
        // SAFETY: Per `# Safety`, `page` points to a live `VmPage`.
        let paddr = unsafe { page.paddr().0 } as u64;
        paddr.checked_sub(phys_base) == Some(offset)
    }

    /// Called when the provider is detached from `VmCowPages`.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::on_detach`].
    unsafe fn on_detach(&self) {
        // It's possible for destruction to happen prior to initialization completing, and this can
        // lead to `on_detach` being called from what would be the `cow_pages`, but prior to
        // `init_ptrs` being called and the `cow_pages` pointer being setup. In this case we can
        // safely ignore locking requirements and just set detached.
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        assert!(!*fields.closed);
        if self.phys_base.load(Ordering::Acquire) == Self::INVALID_PHYS_BASE {
            assert!(self.cow_pages.load(Ordering::Acquire).is_null());
            *fields.detached = true;
        } else {
            // The current synchronization strategy relies on `on_detach` being called with the VMO
            // lock being held. This allows us to assume that the `detached` flag only transitions
            // under the `VmCowPages` lock.
            #[cfg(debug_assertions)]
            {
                // SAFETY: `cow_pages` is written exactly once by `init_ptrs` and never modified
                // afterwards, and it is non-null here because `phys_base` has been initialized.
                // The caller of `init_ptrs` guarantees the pointee stays live until our
                // `PageSource` has been detached, and `on_detach` is called during that detach.
                let cow_pages =
                    unsafe { VmCowPages::from_raw_ref(self.cow_pages.load(Ordering::Acquire)) };
                debug_assert!(cow_pages.lock_is_held());
            }
            *fields.detached = true;
        }
    }

    /// Called when the provider is closed.
    ///
    /// # Safety
    ///
    /// See [`PageProvider::on_close`].
    unsafe fn on_close(&self) {
        ksync::lock!(let mut guard = self.lock_mtx());
        let fields = guard.as_mut().fields_mut();
        assert!(!*fields.closed);
        *fields.closed = true;
    }

    /// Processes all queued page requests and then waits on `event`.
    ///
    /// Before actually waiting on the event, uses the calling thread (which isn't holding any
    /// locks) to process all the requests in `pending_requests`.
    // TODO(https://fxbug.dev/42084841): Reason about the use of `suspendable`, ignored for now.
    fn wait_on_event(&self, event: &Event, _suspendable: bool) -> Result<(), Status> {
        // Before processing any events we synchronize with `on_detach` and retrieve a reference to
        // the `cow_pages`. This ensures we can safely dereference the `cow_pages` later on,
        // knowing we are not racing with its destructor.
        let cow_ref = {
            ksync::lock!(let guard = self.lock_mtx());
            if *guard.fields().detached {
                return Ok(());
            }
            let cow_pages = self.cow_pages.load(Ordering::Acquire);
            assert!(!cow_pages.is_null());
            // SAFETY: `detached` is false and we hold `mtx`, which `on_detach` takes, so our
            // `PageSource` has not finished detaching and `cow_pages` is still live (see
            // `init_ptrs`).
            let cow = unsafe { VmCowPages::upgrade_from_raw(cow_pages) };
            // As we hold the lock, and had not yet detached, the `cow_pages` must not have run its
            // dead transition, and so it must still be possible to get a ref to it.
            cow.expect("cow_pages is live but could not be upgraded")
        };
        // SAFETY: `page_source` is written exactly once by `init_ptrs`, together with the non-null
        // `cow_pages` we just upgraded, and is non-null. `cow_ref` keeps that `VmCowPages` live,
        // and the caller of `init_ptrs` guarantees `page_source` lives at least as long.
        let page_source = unsafe { &*self.page_source.load(Ordering::Acquire) };
        let phys_base = self.phys_base.load(Ordering::Acquire);

        // When `wait_on_event` is called, we know that the event being waited on is associated
        // with a request that's already been queued, so we can use this thread to process _all_
        // the queued requests first, and then wait on the event which then won't have any reason
        // to block this thread, since every page of every request that existed on entry to this
        // method has been succeeded or failed by the time we wait on the passed-in event.
        //
        // `request_processing_lock` is held inside `process_pending_requests` and released before
        // blocking on `event`.
        self.process_pending_requests(&cow_ref, page_source, phys_base);

        PHYSICAL_RECLAIM_TOTAL_REQUESTS.add(1);
        // The event now should be in one of three states:
        //  1. We processed the related request above in the loop, and the event got signaled as a
        //     consequence of the pages we supplied.
        //  2. A different thread dequeued and processed the request before we acquired
        //     `request_processing_lock`.
        //  3. The request is in the process of being cancelled (e.g. via `PageSource::detach`) and
        //     the underlying request packet got dequeued, and the event has or will be signaled.
        // In all cases it is a *kernel* thread under our control that should signal the thread,
        // and so although we may need to wait, only a kernel bug should cause this to block
        // indefinitely.
        // To attempt to detect such bugs we wait with a generous timeout before making some noise.
        const REPORT_WAIT_TIME: DurationMono = DurationMono::from_seconds(60);
        let mut waited: u32 = 0;
        let wait_result = loop {
            let deadline = Deadline::after_mono(REPORT_WAIT_TIME, TimerSlack::none());
            match event.wait(&deadline) {
                Err(Status::TIMED_OUT) => {
                    waited += 1;
                    kprint::kprintln!(
                        "WARNING: PhysicalPageProvider has waited {} seconds on event.",
                        (REPORT_WAIT_TIME * (waited as i64)).into_seconds()
                    );
                }
                res => break res,
            }
        };
        if wait_result.is_ok() {
            PHYSICAL_RECLAIM_SUCCEEDED_REQUESTS.add(1);
        } else {
            PHYSICAL_RECLAIM_FAILED_REQUESTS.add(1);
        }
        wait_result
    }

    /// Dumps debug state using `DepthPrinter`.
    fn dump(&self, depth: u32, max_items: u32) {
        ksync::lock!(let guard = self.lock_mtx());
        let fields = guard.fields();
        let mut printer = dump::DepthPrinter::console(depth as usize);
        dump::emit!(
            printer,
            "physical_page_provider {:p} cow_pages_ {:p} phys_base_ 0x{:x} closed {}",
            self,
            self.cow_pages.load(Ordering::Acquire),
            self.phys_base.load(Ordering::Acquire),
            if *fields.closed { 1 } else { 0 }
        );
        printer.begin_list(max_items as usize);
        for req in fields.pending_requests.iter() {
            debug_assert_eq!(Self::get_request_type(req), PageRequestType::Read);
            dump::emit!(
                printer,
                "  pending req [0x{:x}, 0x{:x})",
                Self::get_request_offset(req),
                Self::get_request_len(req)
            );
        }
        printer.end_list();
    }
}

#[pinned_drop]
impl PinnedDrop for PhysicalPageProvider {
    fn drop(self: Pin<&mut Self>) {
        debug::ltracef!("PhysicalPageProvider::drop: {:p}\n", self.as_ref().get_ref());
        let mut this = self;
        let phys_base = *this.as_mut().project().phys_base.get_mut();
        // Possible we were destructed without being initialized and in error paths we can destruct
        // without `detached` or `closed` becoming true, so cannot check for those.
        if phys_base == Self::INVALID_PHYS_BASE {
            let free_list = this.project().free_list.get_pinned_mut();
            // If a failure is encountered during creation, we might have accumulated some pages
            // which need to be returned to the PMM. Initialization isn't complete and these pages
            // haven't been used yet, so no need to unloan and no need to delay reuse either.
            if !free_list.is_empty() {
                core::hint::cold_path();
                // SAFETY: Returning uninitialized creation pages to PMM.
                unsafe {
                    pmm::node().free_list(free_list, PmmOptDelayReuse::Default);
                }
            }
            return;
        }

        stack_pin_init!(let free_list = VmPageDoublyLinkedList::new());
        // Move the cached pages into a locally pinned list to avoid borrow checker conflicts when
        // passing the free_list into `unloan_range_mut`.
        free_list.as_mut().splice(this.as_mut().project().free_list.get_pinned_mut());

        // To return our pages first retrieve any pages that are loaned, before returning
        // everything to the PMM. This is inefficient as instead of retrieving the loaned page
        // only to put it back in the PMM we could unloan the page 'in place' where it is, however
        // contiguous VMOs that are loaning pages are not expected to be destructed often (or at
        // all) and so this is not presently a needed optimization.
        let size = this.size;
        this.as_mut().unloan_range_mut(0, size, free_list.as_mut());
        assert_eq!(free_list.iter().count() as u64, this.size / (::page::SIZE as u64));

        // The `VmCowPages` may already have been destroyed, as a `PageRequest` can hold a reference
        // to our `PageSource` (and hence to us) beyond the `VmCowPages` lifetime, so `cow_pages`
        // must not be dereferenced here (https://fxbug.dev/565516649). Unconditionally request
        // delayed reuse: contiguous VMOs are used for DMA in practice, so `ever_pinned_` is almost
        // certainly set anyway.
        // SAFETY: Returning loaned pages to PMM.
        unsafe {
            pmm::node().free_list(free_list, PmmOptDelayReuse::Yes);
        }
    }
}

/// FFI for `PhysicalPageProvider::create_page_source`.
///
/// `out_provider` and `out_source` are written only on success.
#[unsafe(no_mangle)]
pub extern "C" fn rust_physical_page_provider_create_page_source(
    size: u64,
    out_provider: &mut MaybeUninit<*mut PhysicalPageProvider>,
    out_source: &mut MaybeUninit<*mut PageSource>,
) -> zx_status_t {
    match PhysicalPageProvider::create_page_source(size) {
        Ok((page_source, provider)) => {
            out_provider.write(provider.as_ptr());
            out_source.write(RefPtr::into_raw(page_source).cast_mut());
            ZX_OK
        }
        Err(status) => status.into_raw(),
    }
}

/// FFI for `PhysicalPageProvider::init_ptrs`.
///
/// # Safety
///
/// See `PhysicalPageProvider::init_ptrs`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_physical_page_provider_init_ptrs(
    provider: &PhysicalPageProvider,
    cow_pages: *mut CppVmCowPages,
    page_source: *mut PageSource,
    phys_base: u64,
) {
    // SAFETY: The caller upholds the whole `init_ptrs` contract: a single call, the attached
    // `cow_pages` (kept live until `page_source` is detached under its lock), the owning non-null
    // `page_source` (live at least as long as `cow_pages`), and a `phys_base` range owned by that
    // `VmCowPages`.
    unsafe { provider.init_ptrs(cow_pages, page_source, phys_base) };
}

#[cfg(ktest)]
/// Unit tests for `PhysicalPageProvider`.
#[unittest::suite(name = "physical_page_provider")]
mod tests {
    use super::PhysicalPageProvider;
    use crate::vm::page_source::PageProvider;
    use crate::vm::pmm;
    use unittest::{expect_false, expect_true, unwrap_ok};

    /// Tests that properties returns non-user pager and read-only request support.
    #[test]
    fn test_properties() {
        let provider = unwrap_ok!(PhysicalPageProvider::create(4096));
        let props = provider.properties();
        expect_false!(props.is_user_pager);
        expect_true!(props.supports_request_type[0]);
        expect_false!(props.supports_request_type[1]);
        expect_false!(props.supports_request_type[2]);
    }

    /// Tests that initialization and page validation work properly.
    #[test]
    fn test_init_and_debug_page_ok() {
        let provider = unwrap_ok!(PhysicalPageProvider::create(8192));
        let (page, _) = unwrap_ok!(pmm::alloc_page(pmm::ALLOC_FLAG_ANY));
        // SAFETY: `page` was just allocated, so it points to a live `VmPage`.
        expect_true!(unsafe { provider.debug_is_page_ok(page, 0) });
        // SAFETY: `page` was allocated above, is exclusively owned here, and is in no page queue.
        unsafe { pmm::free_page(page) };
    }

    /// Tests that on_detach and on_close succeed on uninitialized provider.
    #[test]
    fn test_detach_and_close() {
        let provider = unwrap_ok!(PhysicalPageProvider::create(4096));
        // SAFETY: `on_detach` and `on_close` are each called once, in order, on a provider that
        // was never sent a request, and `provider` holds a reference across `on_close`.
        unsafe {
            provider.on_detach();
            provider.on_close();
        }
    }
}
