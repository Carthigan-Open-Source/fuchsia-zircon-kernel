// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::types::VAddr;
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr, VmPageSlabState};
use crate::vm::page_state::VmPageState;
use crate::vm::{heap, physmap, pmm};
use core::alloc::Layout;
use core::convert::Infallible;
use core::error::Error;
use core::ffi::c_void;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::{fmt, mem};
use fbl::DoublyLinkedListContainable;
use pin_init::{PinInit, pin_data, pin_init};
use zx_status::Status;

#[derive(Debug)]
pub struct SlabAllocationError(());

impl fmt::Display for SlabAllocationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("failed to allocate slab")
    }
}

impl Error for SlabAllocationError {}

impl From<SlabAllocationError> for Status {
    fn from(_: SlabAllocationError) -> Self {
        Status::NO_MEMORY
    }
}

/// Provides the slab pages used by a [`PageSlabAllocator`].
///
/// # Safety
///
/// Implementors must ensure that:
///
/// - Each `Ok(slab)` returned by `alloc_slab` points to a valid, exclusively owned, unlinked
///   `VmPage` in the [`VmPageState::SLAB`] state.
/// - Until `slab` is passed back to `free_slab`, the `VmPage` remains valid, and its `queue_node`,
///   the allocator's `state_union.slab` fields (`remote_state`, `free_slot`, `peak_allocated`, and
///   `allocated`), and its entire `page::SIZE`-byte physmap backing page at
///   `physmap::paddr_to_physmap(slab.paddr())` remain valid and exclusively usable by the caller
///   (those `state_union.slab` fields and the backing page may be uninitialized on return from
///   `alloc_slab`, so callers must initialize them before reading), with
///   `pmm::paddr_to_vm_page(slab.paddr())` resolving back to `slab` and the backing physmap page's
///   provenance exposed for `with_exposed_provenance` / `with_exposed_provenance_mut` (including
///   `NonNull::with_exposed_provenance`).
/// - If `Self: Send`, any slab returned by `alloc_slab` must remain usable as above and safe to
///   pass to `free_slab` from any thread after `self` is moved across threads.
pub unsafe trait SlabProvider {
    fn alloc_slab(self: Pin<&mut Self>) -> Result<NonNull<VmPage>, SlabAllocationError>;
    /// # Safety
    ///
    /// - `slab` must have been previously returned by `alloc_slab` on `self` and not already freed.
    /// - The caller must transfer exclusive ownership of `slab` and its backing physmap page back
    ///   to `self`, with no live references, no concurrent or subsequent raw-pointer or atomic
    ///   accesses (including to `state_union.slab.remote_state`), and no duplicate or concurrent
    ///   frees.
    /// - `slab` must not be linked into any intrusive list, its state must still be
    ///   `VmPageState::SLAB`, it must not have been loaned while in `SLAB` state, and the caller
    ///   must have written only the `state_union.slab` fields that `self` makes usable by the
    ///   caller.
    unsafe fn free_slab(self: Pin<&mut Self>, slab: NonNull<VmPage>);
}

/// Thread-safe counterpart to [`SlabProvider`] for allocators that allocate and free slab pages
/// concurrently through `&self`.
///
/// # Safety
///
/// Implementors must uphold all per-slab validity, provenance, and exclusivity requirements of
/// [`SlabProvider`] (including exclusive ownership of `queue_node`,
/// `state_union.slab.{remote_state, free_slot, peak_allocated, allocated}`, and the exposed
/// backing physmap page) for concurrent calls through shared `&self` references across threads. In
/// addition, any slab returned by `alloc_slab(&self)` on one thread must unconditionally remain
/// usable as specified and safe to pass to `free_slab(&self, slab)` from any other thread
/// concurrently through `&self`.
pub unsafe trait SyncSlabProvider: Sync {
    /// Allocates a slab page for the caller.
    fn alloc_slab(&self) -> Result<NonNull<VmPage>, SlabAllocationError>;

    /// Releases a slab page previously returned by [`Self::alloc_slab`].
    ///
    /// # Safety
    ///
    /// - `slab` must have been previously returned by `alloc_slab` on `self` and not already freed.
    /// - The caller must transfer exclusive ownership of `slab` and its backing physmap page back
    ///   to `self`, with no live references, no concurrent or subsequent raw-pointer or atomic
    ///   accesses (including to `state_union.slab.remote_state`), and no duplicate or concurrent
    ///   frees.
    /// - `slab` must not be linked into any intrusive list, its state must still be
    ///   `VmPageState::SLAB`, it must not have been loaned while in `SLAB` state, and the caller
    ///   must have written only the `state_union.slab` fields that `self` makes usable by the
    ///   caller.
    unsafe fn free_slab(&self, slab: NonNull<VmPage>);
}

/// A [`SlabProvider`] and [`SyncSlabProvider`] that allocates each slab as a non-loaned page from
/// the `pmm`.
///
/// Besides the fields that [`SlabProvider`] and [`SyncSlabProvider`] make usable by the caller
/// (`queue_node` and `state_union.slab.{remote_state, free_slot, peak_allocated, allocated}`), the
/// caller may also exclusively use `state_union.slab.id`. Only `state_union.slab.profile_cookie`
/// is initialized by `alloc_slab`; `id`, the allocator's `state_union.slab` fields, and the
/// backing physmap page are left uninitialized and must be initialized by the caller before
/// reading.
pub struct BaseSlabProvider {}

// SAFETY: `alloc_slab` allocates a fresh, non-loaned, unlinked PMM page via `pmm::alloc_page(0)`,
// sets its state to `SLAB`, records only `profile_cookie` via a raw field pointer (leaving `id`
// and all allocator `slab` fields for callers), and transfers exclusive ownership of the `VmPage`
// and its physmap backing page (whose provenance is exposed since the physmap is mapped outside
// Rust's abstract machine, and for which `pmm::paddr_to_vm_page(slab.paddr())` resolves back to
// `slab`) to the caller until `free_slab` returns it to `pmm::free_page`. PMM pages,
// `pmm::alloc_page`, `pmm::free_page`, and `heap::profile_track_*` are thread-safe and
// thread-agnostic, so concurrent calls through `&self` from any thread are sound.
unsafe impl SyncSlabProvider for BaseSlabProvider {
    fn alloc_slab(&self) -> Result<NonNull<VmPage>, SlabAllocationError> {
        let (page, _pa) = pmm::alloc_page(0).map_err(|_status| SlabAllocationError(()))?;
        let page = page.as_non_null();
        // There is not enough space to store a cookie per allocation in the slab, so amortize it
        // and record a per-slab cookie. On average this should have every different call site
        // using this allocator get proportional blame.
        let cookie = heap::profile_track_alloc(page::SIZE);
        // SAFETY: `page` was just allocated from the PMM with exclusive ownership, is unlinked,
        // and is not visible to any other thread yet, so setting its state to `SLAB` and writing
        // `profile_cookie` through a raw field pointer is sound.
        unsafe {
            page.as_ref().set_state(VmPageState::SLAB);
            (*slab_state_mut(page)).profile_cookie = cookie;
        }
        Ok(page)
    }

    unsafe fn free_slab(&self, slab: NonNull<VmPage>) {
        // SAFETY: Caller transfers exclusive ownership of the live, unlinked `SLAB`-state `slab`
        // with no live references or concurrent accesses, so reading `state()` and
        // `profile_cookie` through a raw field pointer is sound.
        let cookie = unsafe {
            debug_assert_eq!(slab.as_ref().state(), VmPageState::SLAB);
            (*slab_state_mut(slab)).profile_cookie
        };
        heap::profile_track_free(cookie, page::SIZE);

        let page_ptr = VmPagePtr::new(slab);
        // SAFETY: `slab` was returned by `BaseSlabProvider::alloc_slab` (which obtains a valid,
        // non-loaned PMM page from `pmm::alloc_page(0)`), and the caller guarantees `slab` has
        // not already been freed, remains unlinked in `SLAB` state (not loaned while in `SLAB`
        // state), and transfers exclusive ownership with no remaining or subsequent uses.
        unsafe {
            pmm::free_page(page_ptr);
        }
    }
}

// SAFETY: Delegates directly to `SyncSlabProvider for BaseSlabProvider` (`alloc_slab` and
// `free_slab`), preserving all `SlabProvider` guarantees including cross-thread `Send` usability.
unsafe impl SlabProvider for BaseSlabProvider {
    fn alloc_slab(self: Pin<&mut Self>) -> Result<NonNull<VmPage>, SlabAllocationError> {
        <Self as SyncSlabProvider>::alloc_slab(&*self)
    }

    unsafe fn free_slab(self: Pin<&mut Self>, slab: NonNull<VmPage>) {
        // SAFETY: `SlabProvider::alloc_slab` delegates to `SyncSlabProvider::alloc_slab`, and all
        // remaining preconditions are forwarded verbatim from `SlabProvider::free_slab`.
        unsafe {
            <Self as SyncSlabProvider>::free_slab(&*self, slab);
        }
    }
}

/// Returns a raw pointer to `slab`'s `state_union.slab` metadata without creating an intermediate
/// `&UnsafeCell` reference.
///
/// # Safety
///
/// `slab` must point to a valid, live `VmPage`. Dereferencing any field through the returned
/// pointer additionally requires that `slab` is in `VmPageState::SLAB` and that access to each
/// field is properly synchronized (concurrent callers must project individual fields via
/// `&raw const`/`&raw mut` - using `AtomicU64::from_ptr` for `remote_state` - and must not form
/// `&VmPageSlabState`/`&mut VmPageSlabState` or copy the packed struct as a whole).
#[inline]
unsafe fn slab_state_mut(slab: NonNull<VmPage>) -> *mut VmPageSlabState {
    // SAFETY: Caller guarantees `slab` points to a valid live `VmPage`, so projecting to the
    // `state_union` field via `&raw const`, obtaining its interior raw pointer via
    // `UnsafeCell::raw_get`, and projecting to the `slab` union field stays in bounds without
    // reading or creating any reference to the packed union.
    unsafe {
        let state_union = core::cell::UnsafeCell::raw_get(&raw const (*slab.as_ptr()).state_union);
        &raw mut (*state_union).slab
    }
}

union Entry<const ALLOC_SIZE: usize> {
    next: u16,
    storage: [u8; ALLOC_SIZE],
}

/// Simple slab allocator that uses a `VmPage` as its slab to perform allocations out of. This makes
/// the allocator only suitable for small allocations, preferably ones that divide evenly into a
/// page.
///
/// All per-slab metadata is stored in the `VmPage` itself and, by default, the only dependency of
/// the allocator is the `pmm` to allocate and free pages from. The heap is not needed for any other
/// metadata allocations.
///
/// Free regions are tracked in a two level list with each slab having an internal list of free
/// regions, and the allocator itself having a list of slabs that have at least one free region.
///
/// Slabs that become fully empty are able to be returned to the `pmm`, although allocations
/// cannot be moved between slabs, so fragmentation can still occur.
///
/// The contained slab provider can be edited to control the actual allocation and freeing of
/// the slabs themselves.
///
/// This type is `Send` when its provider is, but not `Sync`; concurrent use requires external
/// synchronization.
#[pin_data(PinnedDrop)]
pub struct PageSlabAllocator<const ALLOC_SIZE: usize, A> {
    #[pin]
    full_slabs: VmPageDoublyLinkedList,
    #[pin]
    available_slabs: VmPageDoublyLinkedList,
    /// Track the total number of allocated slabs (i.e. pages), both full and available.
    allocated_slabs: usize,
    /// This is permitted to be an address-sensitive type.
    #[pin]
    inner: A,
}

// SAFETY: The allocator is only `!Send` because its slab lists hold raw `VmPage` pointers. Those
// slab pages are owned jointly by the allocator and its provider `A`: they come from
// `A::alloc_slab` and go back through `A::free_slab`, and moving the allocator moves that ownership
// with it. The per-slab metadata lives in the pages themselves (`state_union.slab`) and is only
// modified through `Pin<&mut Self>`. Requiring `A: Send` ensures that the provider can be moved
// across threads, and whenever `A: SlabProvider` (the only case in which slabs can be allocated
// into the lists), the `unsafe trait SlabProvider` contract guarantees that any slabs it returned
// remain usable and freeable from the destination thread. The allocator keeps no other thread- or
// CPU-affine state. It remains `!Sync`, so sharing it still requires external synchronization
// (e.g. a lock via `KCell`).
unsafe impl<const ALLOC_SIZE: usize, A: Send> Send for PageSlabAllocator<ALLOC_SIZE, A> {}

impl<const ALLOC_SIZE: usize, A> PageSlabAllocator<ALLOC_SIZE, A> {
    pub const ALLOCS_PER_SLAB: usize = page::SIZE / ALLOC_SIZE;
    /// 14-bit sentinel index (`0x3FFF`) indicating the end of an intra-slab free list.
    ///
    /// Capped at 14 bits rather than `u16::MAX` so slot indices and counts share a single 64-bit
    /// `VmPageSlabState::remote_state` word alongside lifecycle state and generation bits.
    const END_OF_LIST: u16 = (1 << 14) - 1;

    pub fn new_with(inner: impl PinInit<A, Infallible>) -> impl PinInit<Self, Infallible> {
        const {
            assert!(mem::size_of::<Entry<ALLOC_SIZE>>() == ALLOC_SIZE);
            assert!(ALLOC_SIZE <= page::SIZE / 2);
            assert!(Self::ALLOCS_PER_SLAB < Self::END_OF_LIST as usize);
        }

        pin_init!(Self {
            full_slabs <- VmPageDoublyLinkedList::new(),
            available_slabs <- VmPageDoublyLinkedList::new(),
            allocated_slabs: 0,
            inner <- inner,
        })
    }

    /// Allocates an area of uninitialized memory of `ALLOC_SIZE` bytes and returns a pointer to
    /// it, or returns an error.
    pub fn allocate_bytes(self: Pin<&mut Self>) -> Result<NonNull<c_void>, SlabAllocationError>
    where
        A: SlabProvider,
    {
        let entry = self.allocate()?;
        Ok(entry.cast())
    }

    /// Allocates an area of uninitialized memory capable of holding a single object of type `T`.
    /// This is largely a convenience wrapper around `allocate_bytes` that validates `T` is
    /// compatible with the size and alignment of the allocations.
    ///
    /// Returns an error on failure.
    pub fn allocate_object<T>(self: Pin<&mut Self>) -> Result<NonNull<T>, SlabAllocationError>
    where
        A: SlabProvider,
    {
        const {
            let layout = Layout::new::<T>();
            // T must fit inside the size of the allocation.
            assert!(layout.size() <= ALLOC_SIZE);
            // Allocations must have at least equivalent alignment.
            assert!(layout.align() <= Self::entry_align());
        }
        let entry = self.allocate()?;
        Ok(entry.cast())
    }

    /// Deallocates the storage referenced by `ptr`, which must be a pointer obtained by an earlier
    /// call to `allocate_object` or `allocate_bytes`.
    ///
    /// # Safety
    ///
    /// `ptr` must be the base pointer of a live allocation obtained from this allocator and not
    /// yet deallocated. No references to the allocation may exist, and no pointer or ID for the
    /// allocation may be used or freed during or after this call.
    pub unsafe fn deallocate_bytes(self: Pin<&mut Self>, ptr: NonNull<c_void>)
    where
        A: SlabProvider,
    {
        // SAFETY: Caller guarantees `ptr` is the base pointer of a live, unfreed allocation of
        // this allocator with no active references and no concurrent or subsequent uses.
        unsafe {
            self.free(ptr);
        }
    }

    /// Typed convenience wrapper around `deallocate_bytes`. Assumes the object at `ptr` has already
    /// been destructed.
    ///
    /// # Safety
    ///
    /// `ptr` must be the base pointer of a live allocation obtained from this allocator and not
    /// yet deallocated. No references to the allocation may exist, and no pointer or ID for the
    /// allocation may be used or freed during or after this call.
    pub unsafe fn deallocate_object<T>(self: Pin<&mut Self>, ptr: NonNull<T>)
    where
        A: SlabProvider,
    {
        let ptr: NonNull<c_void> = ptr.cast();
        // SAFETY: `ptr.cast()` preserves the base address of the allocation, and the caller
        // guarantees it is live, unfreed, unreferenced, and unused during or after this call.
        unsafe {
            self.free(ptr);
        }
    }

    pub fn allocated_slabs(&self) -> usize {
        self.allocated_slabs
    }

    /// Helper to return the number of slabs this allocator would allocate to store the specified
    /// number of allocations.
    pub const fn slabs_required(num_allocs: usize) -> usize {
        num_allocs.div_ceil(Self::ALLOCS_PER_SLAB)
    }

    const fn entry_align() -> usize {
        1usize << mem::size_of::<Entry<ALLOC_SIZE>>().trailing_zeros()
    }

    /// # Safety
    ///
    /// `ptr` must be the base pointer of a live allocation obtained from this allocator and not
    /// yet deallocated.
    unsafe fn alloc_to_slab<T>(ptr: NonNull<T>) -> (NonNull<VmPage>, u16) {
        let ptr: usize = ptr.addr().into();
        let offset = ptr % page::SIZE;
        let page = pmm::paddr_to_vm_page(physmap::physmap_to_paddr(VAddr(ptr)))
            .expect("allocated pointer maps to valid vm_page");
        let page: NonNull<VmPage> = page.as_non_null();
        // SAFETY: By the caller's guarantee, `ptr` is a live allocation of this allocator, so it
        // lies in a slab of this allocator, and `page`, the `vm_page` of that slab, is valid.
        let page_ref = unsafe { page.as_ref() };
        // Use `assert!` rather than `assert_eq!`, which takes the address of its operands and
        // forces a stack spill on this hot path.
        assert!(page_ref.state() == VmPageState::SLAB, "allocation is not in a SLAB state page");
        debug_assert!(page_ref.get_node().in_container());
        debug_assert!(offset.is_multiple_of(ALLOC_SIZE));
        (page, (offset / ALLOC_SIZE) as u16)
    }

    /// # Safety
    ///
    /// `slab` must be a live slab of this allocator in the `SLAB` state, and
    /// `(index as usize) < Self::ALLOCS_PER_SLAB`.
    unsafe fn get_entry(slab: NonNull<VmPage>, index: u16) -> NonNull<Entry<ALLOC_SIZE>> {
        // SAFETY: Caller guarantees `slab` is a live slab of this allocator, so it is valid.
        let page = unsafe { slab.as_ref() };
        // Use `assert!` rather than `assert_eq!`, which takes the address of its operands and
        // forces a stack spill on this hot path.
        assert!(page.state() == VmPageState::SLAB, "slab page is not in the SLAB state");
        debug_assert!((index as usize) < Self::ALLOCS_PER_SLAB);
        let ptr = physmap::paddr_to_physmap(page.paddr());
        let ptr = ptr::with_exposed_provenance_mut::<Entry<ALLOC_SIZE>>(ptr.0);
        // SAFETY: The caller guarantees `slab` is a live slab in the `SLAB` state, so its page is
        // mapped in the physmap, and `index < ALLOCS_PER_SLAB`, so the `index`th entry, which is
        // `ALLOC_SIZE` bytes, lies within that page and the result is non-null.
        unsafe { NonNull::new_unchecked(ptr.add(index as usize)) }
    }

    fn add_slab(self: Pin<&mut Self>) -> Result<(), SlabAllocationError>
    where
        A: SlabProvider,
    {
        let this = self.project();
        // Allocate a new slab.
        let slab = this.inner.alloc_slab()?;

        // SAFETY: We own the freshly allocated slab and `slab_state` is valid for writes.
        unsafe {
            let slab_state = slab_state_mut(slab);
            (*slab_state).free_slot = Self::END_OF_LIST;
            (*slab_state).peak_allocated = 0;
            (*slab_state).allocated = 0;
        }

        // Insert it into the available slabs.
        // SAFETY: `slab` is valid for insertion and not in any other list.
        unsafe {
            this.available_slabs.push_front_raw(slab);
        }

        *this.allocated_slabs += 1;
        Ok(())
    }

    fn allocate(mut self: Pin<&mut Self>) -> Result<NonNull<Entry<ALLOC_SIZE>>, SlabAllocationError>
    where
        A: SlabProvider,
    {
        // See if there are any slabs available.
        if self.available_slabs.is_empty() {
            // Most allocations are satisfied from an existing slab, so keep the slab allocation
            // path out of line of the common case.
            core::hint::cold_path();
            self.as_mut().add_slab()?;
        }

        let this = self.project();

        let mut cursor = this.available_slabs.cursor_front_mut();

        let page = NonNull::from(cursor.get().expect("available slabs list has elements"));

        let entry;
        // SAFETY: `page` is valid for reads.
        let free_slot = unsafe { (*slab_state_mut(page)).free_slot };

        if free_slot == Self::END_OF_LIST {
            // SAFETY: `page` is valid for reads.
            let peak = unsafe { (*slab_state_mut(page)).peak_allocated };
            debug_assert!((peak as usize) < Self::ALLOCS_PER_SLAB);

            // SAFETY: `page` is the front of `available_slabs`, so it is a live slab of this
            // allocator in the `SLAB` state, and `peak < ALLOCS_PER_SLAB` because a slab whose free
            // list is empty and whose `peak_allocated` reached `ALLOCS_PER_SLAB` is moved to
            // `full_slabs` below.
            entry = unsafe { Self::get_entry(page, peak) };

            // SAFETY: `page` is valid for writes.
            unsafe {
                (*slab_state_mut(page)).peak_allocated += 1;
            }
        } else {
            // SAFETY: `page` is a live slab in the `SLAB` state as above, and `free_slot`, which is
            // not `END_OF_LIST`, is the index of an entry that `free` previously released in this
            // slab, so it is below `ALLOCS_PER_SLAB`.
            entry = unsafe { Self::get_entry(page, free_slot) };

            // SAFETY: `page` is valid for writes and `entry` is valid for reads.
            unsafe {
                (*slab_state_mut(page)).free_slot = (*entry.as_ptr()).next;
            }
        }

        // SAFETY: `page` is valid for writes.
        unsafe {
            (*slab_state_mut(page)).allocated += 1;
        }

        // SAFETY: `page` is valid for reads.
        let free_slot = unsafe { (*slab_state_mut(page)).free_slot };
        // SAFETY: `page` is valid for reads.
        let peak = unsafe { (*slab_state_mut(page)).peak_allocated };
        // SAFETY: `page` is valid for reads.
        let allocated = unsafe { (*slab_state_mut(page)).allocated };

        if free_slot == Self::END_OF_LIST && (peak as usize) == Self::ALLOCS_PER_SLAB {
            debug_assert!(allocated as usize == Self::ALLOCS_PER_SLAB);
            let page = cursor.erase().unwrap();
            // SAFETY: `page` is valid for insertion and not in any list.
            unsafe {
                this.full_slabs.push_front_raw(page);
            }
        } else {
            debug_assert!((allocated as usize) < Self::ALLOCS_PER_SLAB);
        }

        Ok(entry)
    }

    /// # Safety
    ///
    /// `ptr` must be the base pointer of a live allocation obtained from this allocator and not
    /// yet deallocated. No references to the allocation may exist, and no pointer or ID for the
    /// allocation may be used or freed during or after this call.
    unsafe fn free(mut self: Pin<&mut Self>, ptr: NonNull<c_void>)
    where
        A: SlabProvider,
    {
        let this = self.as_mut().project();
        let mut available_slabs = this.available_slabs;
        let full_slabs = this.full_slabs;

        // Lookup the slab this was allocated in.
        // SAFETY: Caller guarantees `ptr` is a live allocation of this allocator.
        let (slab, index) = unsafe { Self::alloc_to_slab(ptr) };

        // SAFETY: `slab` is valid for reads.
        let free_slot = unsafe { (*slab_state_mut(slab)).free_slot };
        // SAFETY: `slab` is valid for reads.
        let allocated = unsafe { (*slab_state_mut(slab)).allocated };

        // This will only catch the most egregious kinds of double-frees, but is better than
        // nothing. As in `get_entry`, avoid `debug_assert_ne!` on this hot path.
        debug_assert!(free_slot != index);
        debug_assert!(allocated > 0);

        if allocated == 1 {
            // Most frees leave other allocations in the slab, so keep freeing an empty slab out of
            // line of the common case.
            core::hint::cold_path();
            // Slab has become empty, can free it.
            // SAFETY: `slab` is valid for removal, and it is in `available_slabs` because it holds
            // one allocation and `new_with` ensures `ALLOCS_PER_SLAB >= 2`.
            unsafe {
                available_slabs.as_mut().erase(slab.as_ref());
            }
            *this.allocated_slabs -= 1;
            // SAFETY: `slab` was returned by `this.inner.alloc_slab()`, was just removed from
            // `available_slabs`, remains in `SLAB` state and unloaned with only allocator fields
            // modified, and is no longer referenced or accessed after this call.
            unsafe {
                this.inner.free_slab(slab);
            }
            return;
        }

        if allocated as usize == Self::ALLOCS_PER_SLAB {
            // Slab is going from full to having space available, move to the correct list. We place
            // at the back of the list to encourage allocations, which happen on the head, to fill
            // up a page instead of constantly bouncing allocations into different, partially full,
            // pages.
            // SAFETY: `slab` is valid for list transfer from `full_slabs` to `available_slabs`.
            unsafe {
                full_slabs.erase(slab.as_ref());
                available_slabs.as_mut().push_back_raw(slab);
            }
        }

        // Update the free list for this slab directly from `ptr`'s address using exposed physmap
        // provenance, avoiding `get_entry`'s physmap calculation while preserving full
        // `Entry<ALLOC_SIZE>` write provenance even if the caller narrowed `ptr` (e.g., to a
        // 1-byte or ZST `T` or a shared reference).
        let entry = NonNull::<Entry<ALLOC_SIZE>>::with_exposed_provenance(ptr.addr());
        // SAFETY: `slab` is a live `SLAB` page and `index < ALLOCS_PER_SLAB`.
        debug_assert!(entry == unsafe { Self::get_entry(slab, index) });

        // SAFETY:
        // - `slab` is a live `SLAB`-state page owned exclusively by `&mut self`, so updating its
        //   `allocated` and `free_slot` fields through `slab_state_mut(slab)` does not race.
        // - `entry` points to the `index`th `ALLOC_SIZE`-byte slot of `slab`'s physmap backing
        //   page (which is exposed and mapped for reads/writes); `new_with` asserts
        //   `size_of::<Entry<ALLOC_SIZE>>() == ALLOC_SIZE` (so `ALLOC_SIZE` is a multiple of
        //   `align_of::<u16>() == 2`) and `page::SIZE` is a power of two, guaranteeing `entry` is
        //   properly aligned for `Entry<ALLOC_SIZE>` and its `next: u16` field.
        // - The caller transferred exclusive ownership of this slot with no live references or
        //   concurrent/subsequent accesses.
        unsafe {
            let slab_state = slab_state_mut(slab);
            (*slab_state).allocated -= 1;

            (*entry.as_ptr()).next = (*slab_state).free_slot;
            (*slab_state).free_slot = index;
        }
    }

    /// Support for assigning a numerical ID to each allocation in lieu of a pointer, and
    /// converting between them. These conversion methods are available when provider `A`
    /// implements [`IdToSlab`], whose slab IDs are in `[0, A::MAX_SLABS)`, so every ID is below
    /// `Self::MAX_ALLOCS`, which the conversion methods assert at compile time fits in a `u32`.
    ///
    /// The size of the ID is fixed at 32 bits, and not variable, since a 16-bit limit is
    /// unlikely to be useful in practice, and a 64-bit limit has no value since the pointer is
    /// already a 64-bit ID.
    ///
    /// # Safety
    ///
    /// `ptr` must be the base pointer of a live allocation obtained from this allocator and not
    /// yet deallocated.
    pub unsafe fn alloc_to_id<T>(&self, ptr: NonNull<T>) -> u32
    where
        A: IdToSlab,
    {
        const { assert!(Self::MAX_ALLOCS <= 1usize << 32) };
        // SAFETY: Caller guarantees `ptr` is a live allocation of this allocator.
        let (slab, slab_index) = unsafe { Self::alloc_to_slab(ptr) };
        // SAFETY: The caller guarantees `ptr` is a live allocation of `self`, so `slab` is a live
        // slab of `self` in the `SLAB` state whose `id` was initialized by `A: IdToSlab`.
        // `PageSlabAllocator` is `!Sync` and `&self` excludes `&mut self`, so reading `id` via a
        // raw field pointer cannot race with concurrent writes.
        let id = unsafe { (*slab_state_mut(slab)).id };
        (id * Self::ALLOCS_PER_SLAB as u32) + slab_index as u32
    }

    /// # Safety
    ///
    /// `id` must be an ID that `alloc_to_id` returned for a live allocation of this allocator.
    pub unsafe fn id_to_alloc<T>(&self, id: u32) -> NonNull<T>
    where
        A: IdToSlab,
    {
        const { assert!(Self::MAX_ALLOCS <= 1usize << 32) };
        // SAFETY: The caller guarantees `id` is live, so `id / Self::ALLOCS_PER_SLAB` is the ID of
        // a slab that `self.inner` returned from `alloc_slab` and has not freed.
        let slab = unsafe { self.inner.id_to_slab(id / Self::ALLOCS_PER_SLAB as u32) };
        // SAFETY: `slab` is the live slab of `self` that holds `id`, which is in the `SLAB` state,
        // and `id % Self::ALLOCS_PER_SLAB` is below `Self::ALLOCS_PER_SLAB`.
        let alloc = unsafe { Self::get_entry(slab, (id % Self::ALLOCS_PER_SLAB as u32) as u16) };
        alloc.cast()
    }

    pub fn provider(&self) -> &A {
        &self.inner
    }

    /// Frees all slabs owned by this allocator through its provider, without deallocating
    /// individual objects.
    ///
    /// # Safety
    ///
    /// No references to any allocation from this allocator may exist, and no allocation pointer
    /// or ID from this allocator may be used or freed during or after calling this method.
    #[cfg(ktest)]
    pub unsafe fn debug_free_all_slabs(self: Pin<&mut Self>)
    where
        A: SlabProvider,
    {
        let mut this = self.project();
        for mut list in [this.full_slabs, this.available_slabs] {
            while let Some(slab) = list.as_mut().cursor_front_mut().erase() {
                // SAFETY: `slab` was allocated by `this.inner`, was just erased from `list`,
                // remains in `SLAB` state and unloaned with only allocator fields modified, and
                // the caller guarantees nothing uses its allocations afterwards.
                unsafe { this.inner.as_mut().free_slab(slab) };
            }
        }
        *this.allocated_slabs = 0;
    }
}

impl<const ALLOC_SIZE: usize, A: IdToSlab> PageSlabAllocator<ALLOC_SIZE, A> {
    /// Every ID handed out by this allocator is in `[0, MAX_ALLOCS)`, so at most `MAX_ALLOCS`
    /// allocations can be live at once.
    pub const MAX_ALLOCS: usize = A::MAX_SLABS * Self::ALLOCS_PER_SLAB;
}

#[pin_init::pinned_drop]
impl<const ALLOC_SIZE: usize, A> PinnedDrop for PageSlabAllocator<ALLOC_SIZE, A> {
    fn drop(self: Pin<&mut Self>) {
        assert!(self.full_slabs.is_empty());
        assert!(self.available_slabs.is_empty());
    }
}

/// # Safety
///
/// Implementors must ensure that:
///
/// - For every slab returned by `SlabProvider::alloc_slab`, `self` initializes `page.id` to an
///   ID in `[0, MAX_SLABS)` before returning it, does not mutate `page.id` while the slab is
///   live, and returns that same slab from `id_to_slab` for that ID until `free_slab`.
/// - Every slab ID written to a slab's `page.id` is in `[0, MAX_SLABS)`.
pub unsafe trait IdToSlab {
    /// Every slab ID this provider produces is in `[0, MAX_SLABS)`.
    const MAX_SLABS: usize;

    /// Returns the live slab that `self` assigned `slab_id`.
    ///
    /// # Safety
    ///
    /// `slab_id` must be the ID of a slab that `self` returned from `alloc_slab` and has not freed.
    unsafe fn id_to_slab(&self, slab_id: u32) -> NonNull<VmPage>;
}

/// A [`SlabProvider`] and [`IdToSlab`] implementation that supports a fixed number of slabs,
/// statically pre-allocating an array of `MAX_SLABS` slab pointers (8 bytes per slab).
#[pin_data(PinnedDrop)]
pub struct FixedIdSlabProvider<const MAX_SLABS: usize> {
    slabs: [Option<NonNull<VmPage>>; MAX_SLABS],
    #[pin]
    inner: BaseSlabProvider,
}

impl<const MAX_SLABS: usize> FixedIdSlabProvider<MAX_SLABS> {
    pub fn new() -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            slabs: [None; MAX_SLABS],
            inner <- pin_init::init!(BaseSlabProvider {}),
        })
    }
}

// SAFETY: Delegates allocation and deallocation to `BaseSlabProvider`, preserving the returned
// `VmPage`'s `SLAB` state, unlinked status, exposed physmap provenance, and exclusive ownership of
// its list node, allocator `slab` fields, and physmap backing page until `free_slab` (only setting
// `page.id`, which `BaseSlabProvider` leaves to its caller, and recording the pointer in
// `self.slabs` without dereferencing it in between). `free_slab` callers preserve the `SLAB`
// state, unloaned status, and `page.id`. `FixedIdSlabProvider` is `!Send` due to its
// `NonNull<VmPage>` array, so the `Self: Send` clause holds vacuously.
unsafe impl<const MAX_SLABS: usize> SlabProvider for FixedIdSlabProvider<MAX_SLABS> {
    fn alloc_slab(self: Pin<&mut Self>) -> Result<NonNull<VmPage>, SlabAllocationError> {
        // `id as u32` below must not truncate.
        const { assert!(MAX_SLABS <= 1usize << 32) };
        let this = self.project();
        // Find an unused slot/id.
        let id = this.slabs.iter().position(|p| p.is_none()).ok_or(SlabAllocationError(()))?;
        let slab = this.inner.alloc_slab()?;

        // SAFETY: `slab` was just returned by `BaseSlabProvider::alloc_slab` in `SLAB` state with
        // exclusive ownership of `state_union.slab.id`, so writing it via a raw field pointer is
        // sound.
        unsafe {
            (*slab_state_mut(slab)).id = id as u32;
        }
        this.slabs[id] = Some(slab);
        Ok(slab)
    }

    unsafe fn free_slab(self: Pin<&mut Self>, slab: NonNull<VmPage>) {
        // SAFETY: Caller promises we own slab now.
        let page = unsafe { slab.as_ref() };
        debug_assert_eq!(page.state(), VmPageState::SLAB);

        // SAFETY: Caller transfers exclusive ownership of `slab` in `SLAB` state, and `alloc_slab`
        // initialized `state_union.slab.id`, so reading it via a raw field pointer is sound.
        let id = unsafe { (*slab_state_mut(slab)).id } as usize;
        let this = self.project();
        debug_assert_eq!(this.slabs[id], Some(slab));
        this.slabs[id] = None;

        // SAFETY: `slab` was allocated by `this.inner`, and the caller forwards exclusive
        // ownership of the unlinked, unloaned `SLAB`-state page with only `id` (written by
        // `alloc_slab`) and allocator fields modified.
        unsafe {
            this.inner.free_slab(slab);
        }
    }
}

#[pin_init::pinned_drop]
impl<const MAX_SLABS: usize> PinnedDrop for FixedIdSlabProvider<MAX_SLABS> {
    fn drop(self: Pin<&mut Self>) {
        let all_free = self.slabs.iter().all(|slab| slab.is_none());
        assert!(all_free);
    }
}

// SAFETY: `alloc_slab` sets `page.id` to the position `id` of a free entry of the `MAX_SLABS`-entry
// `slabs` array, so it is in `[0, MAX_SLABS)`, before returning the slab, and records the slab at
// `slabs[id]`. `SlabProvider` callers may not write `page.id`, so nothing else writes it while the
// slab is live, and `free_slab` clears `slabs[id]` only when freeing it, so `id_to_slab` returns
// that slab for that ID until then.
unsafe impl<const MAX_SLABS: usize> IdToSlab for FixedIdSlabProvider<MAX_SLABS> {
    const MAX_SLABS: usize = MAX_SLABS;

    unsafe fn id_to_slab(&self, slab_id: u32) -> NonNull<VmPage> {
        let slab = self.slabs[slab_id as usize];
        slab.expect("slab for id is allocated")
    }
}

/// A [`PageSlabAllocator`] backed by [`FixedIdSlabProvider`] that guarantees all allocated IDs
/// are within `[0, Self::MAX_ALLOCS)`.
///
/// Due to the static overhead per potential slab required by [`FixedIdSlabProvider`], this object
/// can become quite large as `MAX_SLABS` grows. Users should check the resulting size of the
/// allocator based on `MAX_SLABS` to ensure it is within acceptable limits.
///
/// In most cases [`IdSlabAllocator`] is preferable, as it allocates slab metadata dynamically.
pub type FixedIdSlabAllocator<const ALLOC_SIZE: usize, const MAX_SLABS: usize> =
    PageSlabAllocator<ALLOC_SIZE, FixedIdSlabProvider<MAX_SLABS>>;

impl<const ALLOC_SIZE: usize, const MAX_SLABS: usize> FixedIdSlabAllocator<ALLOC_SIZE, MAX_SLABS> {
    pub fn new() -> impl PinInit<Self, Infallible> {
        PageSlabAllocator::new_with(FixedIdSlabProvider::new())
    }
}

#[pin_data]
pub struct IdSlabProvider<Slab> {
    #[pin]
    base: BaseSlabProvider,
    /// The slab id allocator both allocates our unique slab ids, and provides the storage / mapping
    /// from slab_id -> NonNull<VmPage>. Importantly it guarantees that its IDs are in
    /// `[0, Self::MAX_SLABS)`, which `PageSlabAllocator` needs to guarantee that its final IDs
    /// are in `[0, PageSlabAllocator::MAX_ALLOCS)`.
    #[pin]
    slab_id_allocator: PageSlabAllocator<{ mem::size_of::<NonNull<VmPage>>() }, Slab>,
}

impl<Slab> IdSlabProvider<Slab> {
    pub fn new_with(
        slab_id_allocator: impl PinInit<
            PageSlabAllocator<{ mem::size_of::<NonNull<VmPage>>() }, Slab>,
            Infallible,
        >,
    ) -> impl PinInit<Self, Infallible> {
        pin_init::pin_init!(Self {
            base <- pin_init::init!(BaseSlabProvider {}),
            slab_id_allocator <- slab_id_allocator,
        })
    }

    pub fn slab_id_allocator(
        &self,
    ) -> &PageSlabAllocator<{ mem::size_of::<NonNull<VmPage>>() }, Slab> {
        &self.slab_id_allocator
    }
}

// SAFETY: `alloc_slab` sets `page.id` to the ID of the `slab_id_allocator` slot that it stores the
// slab in, before returning the slab. That ID is below `slab_id_allocator`'s `MAX_ALLOCS`, which is
// `MAX_SLABS`, because `Slab` upholds `IdToSlab`. `SlabProvider` callers may not write `page.id`,
// so nothing else writes it while the slab is live, and `free_slab` releases the slot only when
// freeing the slab, so `id_to_slab` reads the slot and returns that slab for that ID until then.
unsafe impl<Slab> IdToSlab for IdSlabProvider<Slab>
where
    Slab: IdToSlab,
{
    const MAX_SLABS: usize =
        PageSlabAllocator::<{ mem::size_of::<NonNull<VmPage>>() }, Slab>::MAX_ALLOCS;

    unsafe fn id_to_slab(&self, slab_id: u32) -> NonNull<VmPage> {
        // SAFETY: The caller guarantees `slab_id` is live, which is a live slot ID.
        let ptr: NonNull<NonNull<VmPage>> = unsafe { self.slab_id_allocator.id_to_alloc(slab_id) };
        // SAFETY: `slab_id_allocator` stores NonNull<VmPage> at this slot.
        unsafe { ptr.read() }
    }
}

// SAFETY: Delegates slab allocation and deallocation to `BaseSlabProvider`, preserving the returned
// `VmPage`'s `SLAB` state, unlinked status, exposed physmap provenance, and exclusive ownership of
// its list node, allocator `slab` fields, and physmap backing page until `free_slab` (only writing
// `page.id`, which `BaseSlabProvider` leaves to its caller, and storing the pointer value in
// `slab_id_allocator` without dereferencing it in between). `free_slab` callers preserve the
// `SLAB` state, unloaned status, and `page.id`. `IdSlabProvider` is `Send` only when
// `slab_id_allocator: Send` (i.e. `Slab: Send`), in which case `BaseSlabProvider`'s `SlabProvider`
// contract guarantees slabs are usable and freeable from any thread and `slab_id_allocator` can
// deallocate the ID slot on any thread.
unsafe impl<Slab> SlabProvider for IdSlabProvider<Slab>
where
    Slab: SlabProvider + IdToSlab,
{
    fn alloc_slab(self: Pin<&mut Self>) -> Result<NonNull<VmPage>, SlabAllocationError> {
        let mut this = self.project();
        // Allocate a new slot to store the slab from the id allocator.
        let slab_ref: NonNull<NonNull<VmPage>> =
            this.slab_id_allocator.as_mut().allocate_object()?;
        let slab: NonNull<VmPage> = this.base.as_mut().alloc_slab().inspect_err(|_| {
            // SAFETY: We just allocated slab_ref.
            unsafe { this.slab_id_allocator.as_mut().deallocate_object(slab_ref) };
        })?;
        // SAFETY: `slab_ref` is valid for writes.
        unsafe {
            slab_ref.write(slab);
        }
        // The object id of our slot is our slab id, allowing us to go from id -> NonNull<VmPage>
        // later.
        // SAFETY: `slab_ref` is a live allocation of `this.slab_id_allocator`.
        let slab_id = unsafe { this.slab_id_allocator.as_mut().alloc_to_id(slab_ref) };
        // SAFETY: `slab` was just returned by `BaseSlabProvider::alloc_slab` in `SLAB` state with
        // exclusive ownership of `state_union.slab.id`, so writing it via a raw field pointer is
        // sound.
        unsafe {
            (*slab_state_mut(slab)).id = slab_id;
        }
        Ok(slab)
    }

    unsafe fn free_slab(self: Pin<&mut Self>, slab: NonNull<VmPage>) {
        // Return the slot used to store slab to the slab id allocator.
        // SAFETY: Caller transfers exclusive ownership of `slab` in `SLAB` state, and `alloc_slab`
        // initialized `state_union.slab.id`, so reading it via a raw field pointer is sound.
        let slab_id = unsafe { (*slab_state_mut(slab)).id };

        let mut this = self.project();
        // SAFETY: `slab` is live, so its ID is a live slot of `slab_id_allocator`.
        let slab_ref: NonNull<NonNull<VmPage>> =
            unsafe { this.slab_id_allocator.id_to_alloc(slab_id) };
        // SAFETY: `slab_ref` is valid for reads.
        debug_assert_eq!(unsafe { slab_ref.read() }, slab);
        // SAFETY: `slab_ref` is the base pointer of a live, unfreed slot of
        // `this.slab_id_allocator` with no active references and is not used after this call.
        unsafe {
            this.slab_id_allocator.as_mut().deallocate_object(slab_ref);
        }
        // SAFETY: `slab` was allocated by `this.base`, and the caller forwards exclusive ownership
        // of the unlinked, unloaned `SLAB`-state page with only `id` (written by `alloc_slab`) and
        // allocator fields modified.
        unsafe {
            this.base.free_slab(slab);
        }
    }
}

/// Slab allocator that can convert each allocation to/from a numerical ID, with the guarantee
/// that all IDs fall within `[0, Self::MAX_ALLOCS)`, where `MAX_ALLOCS` is derived from
/// `Slab::MAX_SLABS` and `ALLOC_SIZE`. Only up to `Self::MAX_ALLOCS` allocations can be live at
/// once.
///
/// The properties of this allocator are otherwise the same as the `PageSlabAllocator`, with the
/// only dependency being direct PMM allocations, and slabs able to be cleaned up if they become
/// fully free.
///
/// This slab allocator uses the `FixedIdSlabAllocator` internally to allocate slab IDs when built
/// with `new()`. This works as follows:
///
/// 1. Whenever this slab allocator allocates a slab, the `NonNull<VmPage>` pointing to that slab is
///    stored in the `FixedIdSlabAllocator`.
///
/// 2. By construction, each slab in the `FixedIdSlabAllocator` has an ID that we can convert into a
///    slab. Thus, using the `alloc_to_id` function allows us to convert the
///    `NonNull<NonNull<VmPage>>` into a stable ID that we can assign as the slab's ID in this
///    allocator.
///
/// We do this to minimize the amount of metadata needed to store the IDs. Notice that using a
/// `FixedIdSlabAllocator` directly would increase the allocation size by
/// `size_of::<NonNull<VmPage>>()` bytes for every slab we allocate. By introducing this level of
/// indirection, we are able to add a slab to the `FixedIdSlabAllocator` only when we have
/// `(size_of::<NonNull<VmPage>>() / page::SIZE)` slabs allocated in this allocator. We can fit
/// `(ALLOC_SIZE / page::SIZE)` allocations in each slab in this allocator, so this means that the
/// size of the underlying `FixedIdSlabAllocator` will grow at a rate of
/// `(size_of::<NonNull<VmPage>>() * ALLOC_SIZE) / (page::SIZE * page::SIZE)` bytes per allocation
/// added.
///
/// The rate of growth of the static metadata can be further reduced by adding additional levels
/// of indirection by nesting `IdSlabProvider`, as demonstrated by [`TwoLevelIdSlabAllocator`].
pub type IdSlabAllocator<const ALLOC_SIZE: usize, Slab> =
    PageSlabAllocator<ALLOC_SIZE, IdSlabProvider<Slab>>;

impl<const ALLOC_SIZE: usize, const MAX_ID_SLABS: usize>
    IdSlabAllocator<ALLOC_SIZE, FixedIdSlabProvider<MAX_ID_SLABS>>
{
    pub fn new() -> impl PinInit<Self, Infallible> {
        PageSlabAllocator::new_with(IdSlabProvider::new_with(FixedIdSlabAllocator::new()))
    }
}

impl<const ALLOC_SIZE: usize, Slab> IdSlabAllocator<ALLOC_SIZE, Slab> {
    /// Total memory usage, in bytes, including any unused portions of slabs, not including the size
    /// of `self`.
    pub fn memory_usage(&self) -> usize {
        (self.allocated_slabs() + self.provider().slab_id_allocator().allocated_slabs())
            * page::SIZE
    }
}

/// An example of nesting `IdSlabProvider` to provide an additional level of indirection for
/// the ID allocation, limiting the growth of metadata by another multiple of the `page::SIZE`.
pub type TwoLevelIdSlabAllocator<const ALLOC_SIZE: usize, const MAX_L2_ID_SLABS: usize> =
    IdSlabAllocator<ALLOC_SIZE, IdSlabProvider<FixedIdSlabProvider<MAX_L2_ID_SLABS>>>;
