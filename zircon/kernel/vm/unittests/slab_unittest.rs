// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Slab allocator unit tests.
#[cfg(ktest)]
#[unittest::suite]
mod slab_rs {
    use crate::kernel::thread;
    use crate::platform_rs::timer::InstantMono;
    use crate::vm::page::VmPage;
    use crate::vm::page_slab_allocator::{
        BaseSlabProvider, FixedIdSlabAllocator, FixedIdSlabProvider, IdSlabAllocator,
        IdSlabProvider, PageSlabAllocator, SlabAllocationError, SlabProvider, SyncSlabProvider,
        TwoLevelIdSlabAllocator,
    };
    use crate::vm::page_state::VmPageState;
    use core::convert::Infallible;
    use core::ffi::c_void;
    use core::mem::size_of;
    use core::pin::Pin;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicPtr, Ordering};
    use kalloc::Box;
    use kalloc::prelude::*;
    use pin_init::{PinInit, pin_data, pin_init, stack_pin_init};
    use rand::rngs::SmallRng;
    use rand::seq::SliceRandom;
    use rand::{RngExt as _, SeedableRng as _};
    use unittest::{expect_eq, expect_le, expect_lt, expect_true, unwrap_ok, unwrap_some};

    struct TestObject {
        _data: [u64; 32],
    }

    const OBJECTS_PER_SLAB: usize =
        PageSlabAllocator::<{ size_of::<TestObject>() }, BaseSlabProvider>::ALLOCS_PER_SLAB;

    struct TestSlabProvider {
        base: BaseSlabProvider,
        allocated: usize,
        freed: usize,
    }

    // SAFETY: Delegates all slab allocation and deallocation directly to `BaseSlabProvider`, which
    // satisfies `SlabProvider`'s validity, provenance, exclusivity, and cross-thread `Send`
    // requirements, and only maintains `usize` counters on `self`.
    unsafe impl SlabProvider for TestSlabProvider {
        fn alloc_slab(self: Pin<&mut Self>) -> Result<NonNull<VmPage>, SlabAllocationError> {
            let this = self.get_mut();
            let slab = Pin::new(&mut this.base).alloc_slab()?;
            this.allocated += 1;
            Ok(slab)
        }

        unsafe fn free_slab(self: Pin<&mut Self>, slab: NonNull<VmPage>) {
            let this = self.get_mut();
            let base = Pin::new(&mut this.base);
            // SAFETY: Caller guarantees `slab` was allocated by `alloc_slab` and has not
            // been freed.
            unsafe {
                base.free_slab(slab);
            }
            this.freed += 1;
        }
    }

    #[pin_data(PinnedDrop)]
    struct TestSlabAllocator {
        #[pin]
        allocator: PageSlabAllocator<{ size_of::<TestObject>() }, TestSlabProvider>,
    }

    impl TestSlabAllocator {
        fn new() -> impl PinInit<Self, Infallible> {
            pin_init!(Self {
                allocator <- PageSlabAllocator::new_with(pin_init::init!(TestSlabProvider {
                    base: BaseSlabProvider {},
                    allocated: 0,
                    freed: 0,
                })),
            })
        }

        fn slabs_allocated(&self) -> usize {
            self.allocator.provider().allocated
        }

        fn slabs_freed(&self) -> usize {
            self.allocator.provider().freed
        }

        fn active_slabs(&self) -> usize {
            self.allocator.provider().allocated - self.allocator.provider().freed
        }

        const fn slabs_required(num_allocs: usize) -> usize {
            PageSlabAllocator::<{ size_of::<TestObject>() }, TestSlabProvider>::slabs_required(
                num_allocs,
            )
        }

        fn as_allocator(
            self: Pin<&mut Self>,
        ) -> Pin<&mut PageSlabAllocator<{ size_of::<TestObject>() }, TestSlabProvider>> {
            self.project().allocator
        }
    }

    #[pin_init::pinned_drop]
    impl PinnedDrop for TestSlabAllocator {
        fn drop(self: Pin<&mut Self>) {
            // SAFETY: `self` is being dropped, so no allocation from it is used again.
            unsafe { self.project().allocator.debug_free_all_slabs() };
        }
    }

    /// Smoke test allocating and freeing a single object from a slab allocator.
    #[test]
    fn slab_smoke_test() {
        stack_pin_init!(
            let alloc = PageSlabAllocator::<{ size_of::<TestObject>() }, _>::new_with(
                pin_init::init!(BaseSlabProvider {})
            )
        );
        let obj: NonNull<TestObject> = unwrap_ok!(alloc.as_mut().allocate_object());
        // SAFETY: `obj` is valid for writing TestObject.
        unsafe {
            obj.write(TestObject { _data: [0; 32] });
        }
        // SAFETY: `obj` was allocated by `alloc`.
        unsafe {
            alloc.as_mut().deallocate_bytes(obj.cast());
        }
    }

    /// Tests that emptying a slab returns it to the provider.
    #[test]
    fn slab_return_slab_test() {
        stack_pin_init!(let alloc = TestSlabAllocator::new());

        // Allocate one slab worth of objects.
        for _ in 0..OBJECTS_PER_SLAB {
            unwrap_ok!(alloc.as_mut().as_allocator().allocate_bytes());
        }
        expect_eq!(alloc.active_slabs(), 1);

        // Allocate a second slab worth of objects.
        let mut objects: [NonNull<TestObject>; OBJECTS_PER_SLAB] =
            [NonNull::dangling(); OBJECTS_PER_SLAB];
        for object in &mut objects {
            let obj: NonNull<TestObject> =
                unwrap_ok!(alloc.as_mut().as_allocator().allocate_object());
            // SAFETY: `obj` points to valid uninitialized memory allocated by `alloc`.
            unsafe {
                obj.write(TestObject { _data: [0; 32] });
            }
            *object = obj;
        }
        expect_eq!(alloc.active_slabs(), 2);

        // Allocate into a third slab.
        unwrap_ok!(alloc.as_mut().as_allocator().allocate_bytes());
        expect_eq!(alloc.active_slabs(), 3);

        // Free all the objects on the second slab and ensure the slab was returned.
        for object in objects {
            expect_eq!(alloc.active_slabs(), 3);
            // SAFETY: `object` was allocated by `alloc`.
            unsafe {
                alloc.as_mut().as_allocator().deallocate_bytes(object.cast());
            }
        }
        expect_eq!(alloc.active_slabs(), 2);
    }

    /// Tests that active slabs do not exceed the maximum required under churn.
    #[test]
    fn slab_no_leak_test() {
        // Continually allocate and free a range of objects, ensuring that the number of slabs
        // allocated at one time is never more than required to store all the objects.
        const NUM_OBJECTS: usize = 400;
        let max_slabs = TestSlabAllocator::slabs_required(NUM_OBJECTS);

        stack_pin_init!(let alloc = TestSlabAllocator::new());
        let mut allocated = 0;
        let mut objects: [NonNull<TestObject>; NUM_OBJECTS] = [NonNull::dangling(); NUM_OBJECTS];

        let mut r = SmallRng::seed_from_u64(42);

        for _ in 0..10000 {
            // Allocate some number of objects.
            let to_alloc = r.random_range(0..NUM_OBJECTS - allocated);
            for _ in 0..to_alloc {
                let object: NonNull<TestObject> =
                    unwrap_ok!(alloc.as_mut().as_allocator().allocate_object());
                // SAFETY: `object` is valid for writing TestObject.
                unsafe {
                    object.write(TestObject { _data: [0; 32] });
                }
                objects[allocated] = object;
                allocated += 1;
            }
            expect_le!(alloc.active_slabs(), max_slabs);

            // Randomize the objects.
            objects[..allocated].shuffle(&mut r);

            // Free some subset if there are any allocations.
            let to_free = if allocated > 0 { r.random_range(0..allocated) } else { 0 };
            for _ in 0..to_free {
                allocated -= 1;
                // SAFETY: `objects[allocated]` was allocated by `alloc`.
                unsafe {
                    alloc.as_mut().as_allocator().deallocate_bytes(objects[allocated].cast());
                }
            }
        }

        // Free any that are left.
        for object in &objects[..allocated] {
            // SAFETY: `*object` was allocated by `alloc`.
            unsafe {
                alloc.as_mut().as_allocator().deallocate_bytes(object.cast());
            }
        }

        expect_eq!(alloc.active_slabs(), 0);
    }

    /// Tests ID allocation and exhaustion in an IdSlabAllocator.
    #[test]
    fn slab_max_id_test() {
        // Every top level slab requires an allocation in the bottom level slab. To completely
        // fill one bottom level slab then requires `page::SIZE / size_of::<NonNull<VmPage>>()`
        // top level slabs, each requiring `page::SIZE / size_of::<TestObject>()` objects to fill.
        //
        // For this test we want enough objects for two bottom level slabs.
        type TestIdAllocator = IdSlabAllocator<{ size_of::<TestObject>() }, FixedIdSlabProvider<2>>;
        const NUM_OBJECTS: usize = TestIdAllocator::MAX_ALLOCS;

        stack_pin_init!(let alloc = TestIdAllocator::new());

        // Track every allocation so that they can be freed without their IDs if any ID is invalid.
        let mut objects =
            unwrap_some!(Box::<[NonNull<c_void>]>::try_new_uninit_slice(NUM_OBJECTS).ok());
        let mut by_id = unwrap_some!(
            Box::<[Option<NonNull<c_void>>]>::try_new_zeroed_init_slice(NUM_OBJECTS).ok()
        );
        let mut ids_valid = true;
        let mut allocated = 0;

        // Allocate all the objects we are supposed to be able to have.
        for slot in objects.iter_mut() {
            let Ok(object) = alloc.as_mut().allocate_bytes() else {
                expect_true!(false, "allocate_bytes failed before reaching MAX_ALLOCS");
                break;
            };
            slot.write(object);
            allocated += 1;
            // SAFETY: `object` was just allocated by `alloc` and has not been freed.
            let id = unsafe { alloc.alloc_to_id(object) } as usize;
            expect_lt!(id, NUM_OBJECTS);
            if id < NUM_OBJECTS {
                let is_new = by_id[id].is_none();
                expect_true!(is_new);
                by_id[id].get_or_insert(object);
                ids_valid &= is_new;
            } else {
                ids_valid = false;
            }
        }

        // Attempting another allocation should fail, as we are out of IDs.
        if allocated == NUM_OBJECTS {
            let object: Result<NonNull<TestObject>, _> = alloc.as_mut().allocate_object();
            expect_true!(object.is_err());
            if let Ok(extra) = object {
                // SAFETY: `extra` was just allocated by `alloc` and has not been freed.
                unsafe {
                    alloc.as_mut().deallocate_object(extra);
                }
            }
        }

        // Verify `id_to_alloc` for all live IDs before freeing, if every ID was valid.
        if ids_valid && allocated == NUM_OBJECTS {
            for (i, expected) in by_id.iter().enumerate() {
                // SAFETY: `ids_valid` verified that every ID is below `NUM_OBJECTS` and distinct
                // across all `NUM_OBJECTS` live allocations, so `i` is a live ID.
                let resolved: NonNull<c_void> = unsafe { alloc.id_to_alloc(i as u32) };
                expect_true!(Some(resolved) == *expected);
            }
        }

        // Free all the objects using the tracked pointers, so that a bad `id_to_alloc` result
        // cannot corrupt deallocation.
        for slot in &objects[..allocated] {
            // SAFETY: `objects[..allocated]` were all written in the allocation loop above.
            let tracked = unsafe { slot.assume_init() };
            // SAFETY: `tracked` was allocated by `alloc` and is freed once.
            unsafe {
                alloc.as_mut().deallocate_bytes(tracked);
            }
        }
    }

    /// Tests slab exhaustion, slab reuse and `debug_free_all_slabs` in a FixedIdSlabAllocator.
    #[test]
    fn slab_fixed_id_test() {
        type TestFixedIdAllocator = FixedIdSlabAllocator<{ size_of::<TestObject>() }, 3>;
        const NUM_OBJECTS: usize = TestFixedIdAllocator::MAX_ALLOCS;
        const ALLOCS_PER_SLAB: usize = TestFixedIdAllocator::ALLOCS_PER_SLAB;

        stack_pin_init!(let alloc = TestFixedIdAllocator::new());
        let mut objects: [NonNull<c_void>; NUM_OBJECTS] = [NonNull::dangling(); NUM_OBJECTS];
        let mut allocated = 0;

        // Allocate all the objects we are supposed to be able to have.
        for object in &mut objects {
            let Ok(new_object) = alloc.as_mut().allocate_bytes() else {
                expect_true!(false, "allocate_bytes failed before reaching MAX_ALLOCS");
                break;
            };
            *object = new_object;
            allocated += 1;
        }
        expect_eq!(alloc.allocated_slabs(), 3);

        // Attempting another allocation should fail, as we are out of slabs.
        expect_true!(alloc.as_mut().allocate_bytes().is_err());

        if allocated == NUM_OBJECTS {
            // Free all the objects in the first slab and ensure the slab was returned.
            for object in &objects[..ALLOCS_PER_SLAB] {
                // SAFETY: `*object` was allocated by `alloc` and is freed once.
                unsafe {
                    alloc.as_mut().deallocate_bytes(*object);
                }
            }
            expect_eq!(alloc.allocated_slabs(), 2);

            // Allocate them again, which reallocates the slab.
            let mut reallocated = 0;
            for object in &mut objects[..ALLOCS_PER_SLAB] {
                let Ok(new_object) = alloc.as_mut().allocate_bytes() else {
                    expect_true!(false, "allocate_bytes failed after a slab was freed");
                    break;
                };
                *object = new_object;
                reallocated += 1;
            }
            expect_eq!(alloc.allocated_slabs(), 3);

            // Check that the ID of every object resolves back to it.
            if reallocated == ALLOCS_PER_SLAB {
                for object in &objects {
                    // SAFETY: `*object` is a live allocation of `alloc`.
                    let id = unsafe { alloc.alloc_to_id(*object) };
                    expect_lt!(id as usize, NUM_OBJECTS);
                    // SAFETY: `id` was returned by `alloc_to_id` for the live allocation `*object`.
                    let resolved: NonNull<c_void> = unsafe { alloc.id_to_alloc(id) };
                    expect_true!(resolved == *object);
                }
            }
        }

        // Free all the slabs without freeing the objects.
        // SAFETY: No allocation from `alloc` is used after this call.
        unsafe { alloc.as_mut().debug_free_all_slabs() };
        expect_eq!(alloc.allocated_slabs(), 0);
    }

    /// Smoke test allocating, converting and freeing an object in a TwoLevelIdSlabAllocator.
    #[test]
    fn slab_two_level_id_smoke_test() {
        type TestTwoLevelIdAllocator = TwoLevelIdSlabAllocator<{ size_of::<TestObject>() }, 1>;

        stack_pin_init!(
            let alloc = TestTwoLevelIdAllocator::new_with(
                IdSlabProvider::new_with(IdSlabAllocator::new())
            )
        );

        // Allocate and free twice, so that the slabs at every level are freed and reallocated.
        for _ in 0..2 {
            let object: NonNull<c_void> = unwrap_ok!(alloc.as_mut().allocate_bytes());
            expect_eq!(alloc.allocated_slabs(), 1);
            // SAFETY: `object` was just allocated by `alloc` and has not been freed.
            let id = unsafe { alloc.alloc_to_id(object) };
            expect_lt!(id as usize, TestTwoLevelIdAllocator::MAX_ALLOCS);
            // SAFETY: `id` was returned by `alloc_to_id` for the live allocation `object`.
            let resolved: NonNull<c_void> = unsafe { alloc.id_to_alloc(id) };
            expect_true!(resolved == object);
            // SAFETY: `object` was allocated by `alloc` and is freed once.
            unsafe {
                alloc.as_mut().deallocate_bytes(object);
            }
            expect_eq!(alloc.memory_usage(), 0);
        }
    }

    /// Tests concurrent and cross-thread slab allocation and freeing via SyncSlabProvider.
    #[test]
    fn slab_sync_provider_test() {
        const COUNT: usize = 8;

        struct Shared {
            provider: BaseSlabProvider,
            to_worker: [AtomicPtr<VmPage>; COUNT],
            to_main: [AtomicPtr<VmPage>; COUNT],
        }

        impl Drop for Shared {
            fn drop(&mut self) {
                for slot in self.to_worker.iter_mut().chain(self.to_main.iter_mut()) {
                    if let Some(page) = NonNull::new(core::mem::take(slot.get_mut())) {
                        // SAFETY: Each non-null slot holds an unfreed, unlinked, unloaned
                        // `SLAB`-state page returned by `self.provider.alloc_slab()` with
                        // exclusive ownership, and `Shared` is only dropped after `worker` is
                        // joined (or if `worker` was never spawned).
                        unsafe {
                            self.provider.free_slab(page);
                        }
                    }
                }
            }
        }

        let shared = Shared {
            provider: BaseSlabProvider {},
            to_worker: [const { AtomicPtr::new(core::ptr::null_mut()) }; COUNT],
            to_main: [const { AtomicPtr::new(core::ptr::null_mut()) }; COUNT],
        };

        for slot in &shared.to_worker {
            let page = unwrap_ok!(shared.provider.alloc_slab());
            // SAFETY: `page` was freshly returned by `alloc_slab` in `SLAB` state.
            expect_true!(unsafe { page.as_ref().state() } == VmPageState::SLAB);
            slot.store(page.as_ptr(), Ordering::Release);
        }

        extern "C" fn worker(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `shared`, which lives until this thread is joined.
            let shared = unsafe { &*arg.cast::<Shared>() };
            for slot in &shared.to_worker {
                let raw = slot.swap(core::ptr::null_mut(), Ordering::AcqRel);
                let Some(page) = NonNull::new(raw) else {
                    return 1;
                };
                // SAFETY: `page` was allocated by `shared.provider` on the main thread and
                // transferred exclusively to this thread.
                unsafe {
                    shared.provider.free_slab(page);
                }
            }
            for slot in &shared.to_main {
                let Ok(page) = shared.provider.alloc_slab() else {
                    return 2;
                };
                slot.store(page.as_ptr(), Ordering::Release);
            }
            0
        }

        let arg: *mut c_void = (&raw const shared).cast_mut().cast();
        // SAFETY: `worker` is a valid entry point, `arg` points to `shared`, and `t` is joined
        // before `shared` is dropped.
        let t = unwrap_ok!(unsafe { thread::spawn(c"sync-slab-prov".as_ptr(), worker, arg) });
        // SAFETY: Thread has not yet been joined.
        let ret = unwrap_ok!(unsafe { t.join(InstantMono::INFINITE) });
        expect_eq!(0, ret);

        for slot in &shared.to_main {
            let page =
                unwrap_some!(NonNull::new(slot.swap(core::ptr::null_mut(), Ordering::AcqRel)));
            // SAFETY: `page` was allocated by `shared.provider` on the worker thread and
            // transferred exclusively to this thread.
            unsafe {
                shared.provider.free_slab(page);
            }
        }
    }

    /// Tests u16 slot indexing (>255 slots/slab) and narrowed-provenance frees on small entries.
    #[test]
    fn slab_small_u16_entry_test() {
        type SmallAlloc = PageSlabAllocator<2, BaseSlabProvider>;
        const PER_SLAB: usize = SmallAlloc::ALLOCS_PER_SLAB;
        expect_true!(PER_SLAB > u8::MAX as usize);

        stack_pin_init!(let alloc = SmallAlloc::new_with(pin_init::init!(BaseSlabProvider {})));

        // Allocate > 1 full slab of 1-byte `u8` objects and free via narrowed shared references to
        // verify exposed-provenance free-list writes and u16 slot indices above 255.
        let count = PER_SLAB + 17;
        let mut ptrs = unwrap_ok!(Box::<[NonNull<u8>]>::try_new_uninit_slice(count));
        for (i, slot) in ptrs.iter_mut().enumerate() {
            let p = unwrap_ok!(alloc.as_mut().allocate_object::<u8>());
            // SAFETY: `p` is a uniquely owned 2-byte slab slot aligned for `u8`.
            unsafe { p.write((i & 0xFF) as u8) };
            slot.write(p);
        }
        expect_eq!(alloc.allocated_slabs(), 2);

        for (i, slot) in ptrs.iter().enumerate() {
            // SAFETY: Every slot in `ptrs` was initialized above.
            let p = unsafe { slot.assume_init() };
            // SAFETY: `p` is still live and initialized with `(i & 0xFF) as u8`.
            let val_ref: &u8 = unsafe { p.as_ref() };
            expect_eq!(*val_ref, (i & 0xFF) as u8);
            let narrowed = NonNull::from(val_ref);
            // SAFETY: `narrowed` has the base address of a live allocation from `alloc`, and no
            // references to it remain after this call.
            unsafe { alloc.as_mut().deallocate_object(narrowed) };
        }
        expect_eq!(alloc.allocated_slabs(), 0);

        // Also exercise ZST `()` allocation and deallocation through `PageSlabAllocator<2, _>`.
        let zst = unwrap_ok!(alloc.as_mut().allocate_object::<()>());
        // SAFETY: `zst` was returned by `allocate_object` above and is freed once.
        unsafe { alloc.as_mut().deallocate_object(zst) };
        expect_eq!(alloc.allocated_slabs(), 0);
    }
}
