// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Global pool for [`OwnedWaitQueue`] objects.

use crate::counters::define_kcounter;
use crate::kernel::owned_wait_queue::OwnedWaitQueue;
use crate::object_cache::{ObjectCache, UniquePtr};
use core::convert::Infallible;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};
use fbl::DoublyLinkedList;
use ksync::{KMutex, LockToken, PhantomMutex};
use lazy_init::LazyInit;
use pin_init::{InPlaceWrite, PinInit, init_from_closure, pin_data, pin_init};
use zx_status::Status;

define_kcounter!(OWQ_POOL_EXCESS_CAPACITY, "owned_wait_queue.pool.excess_capacity", Sum);

crate::ksync_kernel::declare_singleton_spinlock!(
    /// Global lock for [`OwnedWaitQueuePool`].
    ///
    /// If this lock will be held at the same time as [`OwnedWaitQueue`]'s lock, then
    /// [`OwnedWaitQueue`]'s lock must be acquired first.
    pub OwnedWaitQueuePoolLock
);

static G_POOL: LazyInit<OwnedWaitQueuePool> = LazyInit::uninit();

fn owned_wait_queue_pool_init(_level: init::LkInitLevel) {
    // SAFETY: Called once during single-threaded early boot at `LK_INIT_LEVEL_THREADING - 1`
    // before any concurrent access to `G_POOL`, and `G_POOL` is a `static LazyInit` accessed only
    // via shared references after initialization and never dropped.
    let _ = unsafe { Pin::static_ref(&G_POOL).init_pin(OwnedWaitQueuePool::new()) };
}

init::lk_init_hook!(
    owq_pool,
    owned_wait_queue_pool_init,
    init::LkInitLevel(init::LK_INIT_LEVEL_THREADING.0 - 1)
);

/// Global pool for [`OwnedWaitQueue`] objects.
#[ksync::guarded]
#[pin_data]
pub struct OwnedWaitQueuePool {
    #[pin]
    cache: ObjectCache<OwnedWaitQueue>,

    #[mutex(OwnedWaitQueuePoolLock)]
    lock: KMutex<PhantomMutex>,

    /// Use a [`DoublyLinkedList`] so that we can reuse OWQ's existing storage and mitigate
    /// contention from optimistic concurrency by pushing/popping from opposite ends.
    /// [`OwnedWaitQueue::assert_safe_for_pooling`] is used to ensure that we can safely reuse the
    /// storage.
    #[pin]
    #[guarded_by(lock)]
    free_list: DoublyLinkedList<NonNull<OwnedWaitQueue>>,

    active_threads: AtomicU32,
    total_allocated: AtomicU32,
}

// SAFETY: `OwnedWaitQueuePool` contains `ObjectCache<OwnedWaitQueue>` (which is `Send + Sync`),
// atomic counters, and `free_list` guarded by `OwnedWaitQueuePoolLock`. The `NonNull` pointers in
// `free_list` refer to `OwnedWaitQueue` instances which are `Send + Sync`.
unsafe impl Send for OwnedWaitQueuePool {}
// SAFETY: All interior mutation of `free_list` is synchronized by `OwnedWaitQueuePoolLock`, and
// `cache`, `active_threads`, and `total_allocated` are thread-safe (`Sync`).
unsafe impl Sync for OwnedWaitQueuePool {}

impl OwnedWaitQueuePool {
    /// Creates an in-place initializer for an [`OwnedWaitQueuePool`].
    ///
    /// # Safety
    ///
    /// The caller must ensure every `OwnedWaitQueue` allocated via [`Self::grow`] is destroyed,
    /// and the completion of its deallocation (`UniquePtr::drop`, including any triggered slab
    /// release) happens-before the pool (or any enclosing value) begins dropping (so no
    /// deallocation runs during an enclosing `Drop`, `PinnedDrop`, or `StackInit::drop`). In
    /// addition, after the first allocation via [`Self::grow`], no `&mut` or `Pin<&mut>` borrow of
    /// the pool or an enclosing value may be created while any slab of the internal cache remains
    /// alive (including while any allocated queue exists or a `grow` or deallocation is in flight)
    /// until all allocations and deallocations have completed and the pool (or an enclosing value
    /// whose remaining teardown does not access it) begins dropping.
    pub unsafe fn new() -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            // SAFETY: `cache` is private and only allocated from in `Self::grow` (which leaves no
            // allocation on `Err`, and `OwnedWaitQueuePool` exposes no `&mut` methods and has no
            // `Drop` impl touching `cache`); forwarded from `OwnedWaitQueuePool::new`'s `# Safety`
            // contract.
            cache <- unsafe { ObjectCache::new(0) },
            lock: KMutex::new(PhantomMutex),
            free_list <- ksync::kcell_init(DoublyLinkedList::new()),
            active_threads: AtomicU32::new(0),
            total_allocated: AtomicU32::new(0),
        })
    }

    /// Returns the global singleton instance.
    #[inline]
    pub fn get() -> &'static Self {
        G_POOL.get()
    }

    /// Increases the pool size by one if the number of active threads exceeds the current pool
    /// capacity.
    ///
    /// May block the caller.
    ///
    /// Must be called during [`Thread`](crate::kernel::thread::Thread) construction to ensure pool
    /// invariants are upheld.
    ///
    /// Returns `Err(Status::NO_MEMORY)` if allocation fails.
    pub fn grow(&self) -> Result<(), Status> {
        OWQ_POOL_EXCESS_CAPACITY.add(-1);
        // Ordering: `AcqRel` synchronizes with `Release` updates to `active_threads` and
        // `total_allocated` across threads.
        let active = self.active_threads.fetch_add(1, Ordering::AcqRel) + 1;
        // Ordering: `Acquire` pairs with the `Release` increment of `total_allocated` after a
        // newly allocated queue is recycled into the pool.
        let capacity = self.total_allocated.load(Ordering::Acquire);

        if active <= capacity {
            return Ok(());
        }
        core::hint::cold_path();

        // SAFETY: `slot` points to valid, aligned, uninitialized storage in the `ObjectCache` slab
        // that is initialized in place by `OwnedWaitQueue::init()` and never moved before being
        // dropped in place by `UniquePtr::drop`.
        let result = self.cache.allocate_init(unsafe {
            init_from_closure(|slot: *mut OwnedWaitQueue| -> Result<(), Status> {
                let slot = &mut *slot.cast::<MaybeUninit<OwnedWaitQueue>>();
                let _ = slot.write_pin_init(OwnedWaitQueue::init());
                Ok(())
            })
        });
        let queue = match result {
            Ok(queue) => queue,
            Err(status) => {
                core::hint::cold_path();
                // Ordering: `Release` orders prior operations before rolling back the active thread
                // count.
                self.active_threads.fetch_sub(1, Ordering::Release);
                OWQ_POOL_EXCESS_CAPACITY.add(1);
                return Err(status);
            }
        };

        ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
        // SAFETY: `queue` was just allocated and initialized by `self.cache.allocate_init` with no
        // owner and no waiters, and is not in any list. `UniquePtr::into_raw` is non-null.
        unsafe {
            self.recycle_locked(
                NonNull::new_unchecked(UniquePtr::into_raw(queue)),
                guard.as_mut().token_mut(),
            );
        }
        // Ordering: `Release` ensures that recycling the queue into `free_list` happens-before
        // `total_allocated` is observed by `Acquire` loads.
        self.total_allocated.fetch_add(1, Ordering::Release);
        OWQ_POOL_EXCESS_CAPACITY.add(1);
        Ok(())
    }

    /// Decreases the active thread count.
    ///
    /// Must be called during [`Thread`](crate::kernel::thread::Thread) destruction or resource
    /// cleanup.
    ///
    /// Note that this does not currently shrink the size of the pool, it shrinks the number of
    /// active threads tracked by the pool. This allows new threads in the future to reuse already
    /// allocated [`OwnedWaitQueue`]s.
    #[inline]
    pub fn shrink(&self) {
        // Ordering: `Release` synchronizes with the `AcqRel` increment of `active_threads` in
        // `grow`.
        let old_active = self.active_threads.fetch_sub(1, Ordering::Release);
        debug_assert!(old_active > 0, "old_active must be greater than 0, got {old_active}");
        OWQ_POOL_EXCESS_CAPACITY.add(1);

        // This would be a reasonable place to free unneeded OWQs, but we lack a mechanism to
        // guarantee that no thread exit frees a queue from the pool that is still being used by a
        // stale chainlock transaction.
        // TODO(https://fxbug.dev/488166372) actually free excess OWQs
    }

    /// Borrow a queue from the pool.
    #[inline]
    pub fn borrow_locked(
        &self,
        token: &mut LockToken<'_, OwnedWaitQueuePoolLock>,
    ) -> NonNull<OwnedWaitQueue> {
        // SAFETY: `OwnedWaitQueuePoolLock` is the global lock protecting `self.free_list`, and
        // `self` is pinned by its `PinInit` construction invariant.
        let mut guard = unsafe { self.guard_lock_mut(token) };
        let queue = guard.free_list_mut().pop_front();
        assert!(queue.is_some(), "Pool cannot be empty.");
        queue.unwrap()
    }

    /// Recycle a queue back to the pool.
    ///
    /// The queue must be in a clean state (no owner, no waiters).
    ///
    /// # Safety
    ///
    /// `queue` must point to a valid, pinned [`OwnedWaitQueue`] allocated from this pool's cache
    /// in a clean state (no owner, no waiters, and no concurrent mutation of its owner or waiter
    /// fields) that is not currently in any list, and must remain valid and unmoved while in the
    /// pool.
    #[inline]
    pub unsafe fn recycle_locked(
        &self,
        queue: NonNull<OwnedWaitQueue>,
        token: &mut LockToken<'_, OwnedWaitQueuePoolLock>,
    ) {
        // SAFETY: The caller guarantees `queue` points to a valid `OwnedWaitQueue` with no
        // concurrent mutation of its owner or waiter fields.
        unsafe {
            queue.as_ref().assert_safe_for_pooling();
        }

        // Pushing a recycled queue onto the back of the list means that we are much less likely to
        // immediately hand the same queue back out in a `borrow_locked` call while another thread
        // still sees the pointer in its `LazyOwnedWaitQueue`. Mutex code checks that it still has
        // the same pointer in its `LazyOwnedWaitQueue` *after* acquiring the OWQ's lock which means
        // that a just-recycled OWQ's lock may be briefly acquired after being recycled before the
        // caller realizes that the OWQ pointer is stale. We don't want those accesses to contend
        // with legitimate attempts to lock the queue from other threads that just allocated the
        // queue for themselves from the front of the list.
        // SAFETY: `OwnedWaitQueuePoolLock` is the global lock protecting `self.free_list`, `self`
        // is pinned by its `PinInit` construction invariant, and the caller guarantees `queue` is
        // valid, pinned, and not currently in any list.
        unsafe {
            let mut guard = self.guard_lock_mut(token);
            guard.free_list_mut().push_back_raw(queue);
        }
    }

    /// Returns the value of the excess capacity OWQ kcounter.
    #[inline]
    pub fn get_excess_capacity_for_test(&self) -> i64 {
        OWQ_POOL_EXCESS_CAPACITY.sum_across_all_cpus()
    }
}

/// Tests for [`OwnedWaitQueuePool`].
#[cfg(ktest)]
#[unittest::suite(name = "owned_wait_queue_pool_rust")]
mod tests {
    use super::{OwnedWaitQueue, OwnedWaitQueuePool, OwnedWaitQueuePoolLock, UniquePtr};
    use crate::kernel::thread::{self, DEFAULT_PRIORITY, ThreadPtr};
    use crate::platform_rs::timer::InstantMono;
    use core::ffi::c_void;
    use core::mem::DropGuard;
    use pin_init::stack_pin_init;
    use unittest::{expect_eq, unwrap_ok, unwrap_some};
    use zx_types::ZX_OK;

    /// Pops and frees `count` queues from a stack-local pool outside `OwnedWaitQueuePoolLock`.
    ///
    /// # Safety
    ///
    /// - `pool` must contain at least `count` uniquely owned queues currently in `free_list`, each
    ///   allocated via `UniquePtr::into_raw` in `pool.grow()`.
    /// - `pool` must remain alive until this call returns, and no concurrent thread may access
    ///   those queues.
    unsafe fn drain_pool(pool: &OwnedWaitQueuePool, count: usize) {
        for _ in 0..count {
            let queue = {
                ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
                pool.borrow_locked(guard.as_mut().token_mut())
            };
            // SAFETY: By this function's contract, `queue` was allocated via `UniquePtr::into_raw`
            // in `pool.grow()`, is no longer in `free_list`, and is dropped outside the spinlock
            // while `pool` remains alive.
            unsafe {
                drop(UniquePtr::<OwnedWaitQueue>::from_raw(queue.as_ptr()));
            }
        }
    }

    /// Verifies `grow`, `borrow_locked`, FIFO `recycle_locked`, and reuse after `shrink`.
    #[test]
    fn grow_borrow_recycle_test() {
        // SAFETY: Single-threaded test. Every successful allocation in `grow()` increments
        // `allocated` (an `Err` allocates nothing, and the post-`shrink()` `grow()` reuses
        // existing capacity). `allocated` is declared after `stack_pool` and drains queued entries
        // on every exit; `b1` and `b2` are freed explicitly below after zeroing `*allocated` with
        // no intervening early returns. `stack_pool` is accessed only via shared references (no
        // `&mut` or `Pin<&mut>` reborrow) after `stack_pin_init!`.
        stack_pin_init!(let stack_pool = unsafe { OwnedWaitQueuePool::new() });
        let pool_ref: &OwnedWaitQueuePool = &stack_pool;
        let mut allocated = DropGuard::new(0usize, move |count| {
            // SAFETY: `count` queues allocated by `pool_ref.grow()` remain in `pool_ref`'s free
            // list, and `pool_ref` stays alive until this guard finishes dropping.
            unsafe { drain_pool(pool_ref, count) };
        });
        unwrap_ok!(stack_pool.grow());
        *allocated += 1;
        unwrap_ok!(stack_pool.grow());
        *allocated += 1;

        let pair = {
            ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
            let q1 = stack_pool.borrow_locked(guard.as_mut().token_mut());
            let q2 = stack_pool.borrow_locked(guard.as_mut().token_mut());
            if q1 == q2 {
                // SAFETY: `q1` was just borrowed from `stack_pool` and has no owner or waiters.
                unsafe { stack_pool.recycle_locked(q1, guard.as_mut().token_mut()) };
                *allocated = 1;
                None
            } else {
                // Recycle `q1` then `q2`; `recycle_locked` pushes to the back and `borrow_locked`
                // pops from the front, so borrowing again must return `q1` followed by `q2`.
                // SAFETY: `q1` and `q2` were just borrowed from `stack_pool` and have no owner or
                // waiters.
                unsafe {
                    stack_pool.recycle_locked(q1, guard.as_mut().token_mut());
                    stack_pool.recycle_locked(q2, guard.as_mut().token_mut());
                }

                let b1 = stack_pool.borrow_locked(guard.as_mut().token_mut());
                let b2 = stack_pool.borrow_locked(guard.as_mut().token_mut());
                expect_eq!(q1.as_ptr(), b1.as_ptr());
                expect_eq!(q2.as_ptr(), b2.as_ptr());

                // SAFETY: `b1` and `b2` were just borrowed from `stack_pool` and have no owner or
                // waiters.
                unsafe {
                    stack_pool.recycle_locked(b1, guard.as_mut().token_mut());
                    stack_pool.recycle_locked(b2, guard.as_mut().token_mut());
                }
                Some((q1, q2))
            }
        };
        let (q1, q2) = unwrap_some!(pair, "borrowed queues must be distinct");

        // Shrinking and then growing reuses the existing allocated capacity without allocating
        // another queue.
        stack_pool.shrink();
        unwrap_ok!(stack_pool.grow());

        let (b1, b2) = {
            ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
            let b1 = stack_pool.borrow_locked(guard.as_mut().token_mut());
            let b2 = stack_pool.borrow_locked(guard.as_mut().token_mut());
            (b1, b2)
        };
        *allocated = 0;
        expect_eq!(q1.as_ptr(), b1.as_ptr());
        expect_eq!(q2.as_ptr(), b2.as_ptr());
        // SAFETY: `b1` and `b2` were originally allocated via `UniquePtr::into_raw` in
        // `stack_pool.grow()`, are no longer in `free_list`, and `stack_pool` remains alive on
        // this thread. Dropped outside the pool lock because `ObjectCache` deallocation acquires
        // internal spinlocks and may free slab pages to the PMM.
        unsafe {
            drop(UniquePtr::<OwnedWaitQueue>::from_raw(b1.as_ptr()));
            drop(UniquePtr::<OwnedWaitQueue>::from_raw(b2.as_ptr()));
        }
    }

    /// Verifies excess capacity kcounter updates across `grow` and `shrink`.
    #[test]
    fn pool_counters_test() {
        // SAFETY: Single-threaded test. An `Err` from `grow()` leaves no allocation, the second
        // `grow()` after `shrink()` reuses the single existing queue, and `allocated` (declared
        // after `stack_pool`) drains and frees it on every exit before `stack_pool` drops.
        // `stack_pool` is accessed only via shared references (no `&mut` or `Pin<&mut>` reborrow)
        // after `stack_pin_init!`.
        stack_pin_init!(let stack_pool = unsafe { OwnedWaitQueuePool::new() });
        let pool_ref: &OwnedWaitQueuePool = &stack_pool;
        let mut allocated = DropGuard::new(0usize, move |count| {
            // SAFETY: `count` queues allocated by `pool_ref.grow()` remain in `pool_ref`'s free
            // list, and `pool_ref` stays alive until this guard finishes dropping.
            unsafe { drain_pool(pool_ref, count) };
        });

        let initial = stack_pool.get_excess_capacity_for_test();

        unwrap_ok!(stack_pool.grow());
        *allocated += 1;
        let after_grow = stack_pool.get_excess_capacity_for_test();
        expect_eq!(initial, after_grow);

        stack_pool.shrink();
        let after_shrink = stack_pool.get_excess_capacity_for_test();
        expect_eq!(after_grow + 1, after_shrink);

        // Growing again reuses the excess capacity and restores the counter to `initial`.
        unwrap_ok!(stack_pool.grow());
        expect_eq!(initial, stack_pool.get_excess_capacity_for_test());
    }

    /// Stress-tests concurrent `borrow_locked` and `recycle_locked` operations across threads.
    #[test]
    fn pool_stress_test() {
        const NUM_THREADS: usize = 16;
        const ITERATIONS: usize = 5000;

        // SAFETY: All allocations occur on this thread via `grow()` (an `Err` allocates nothing).
        // Workers are resumed only after all are created, every started worker is joined (or the
        // test panics) before returning, and `allocated` (declared after `stack_pool`) drains and
        // frees every allocated queue on all exits before `stack_pool` drops. `stack_pool` is
        // accessed only via shared references (no `&mut` or `Pin<&mut>` reborrow) after
        // `stack_pin_init!`.
        stack_pin_init!(let stack_pool = unsafe { OwnedWaitQueuePool::new() });
        let pool_ref: &OwnedWaitQueuePool = &stack_pool;
        let mut allocated = DropGuard::new(0usize, move |count| {
            // SAFETY: No worker is running, `count` queues allocated by `pool_ref.grow()` are in
            // `pool_ref`'s free list, and `pool_ref` stays alive until this guard finishes
            // dropping.
            unsafe { drain_pool(pool_ref, count) };
        });
        for _ in 0..NUM_THREADS {
            unwrap_ok!(stack_pool.grow());
            *allocated += 1;
        }

        extern "C" fn worker(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to `stack_pool`, which outlives all worker threads.
            let pool = unsafe { &*arg.cast::<OwnedWaitQueuePool>() };
            for _ in 0..ITERATIONS {
                let queue = {
                    ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
                    pool.borrow_locked(guard.as_mut().token_mut())
                };
                {
                    ksync::lock!(let mut guard = OwnedWaitQueuePoolLock::lock());
                    // SAFETY: `queue` was borrowed above by this thread and remains in a clean
                    // state with no owner and no waiters.
                    unsafe {
                        pool.recycle_locked(queue, guard.as_mut().token_mut());
                    }
                }
            }
            0
        }

        // Create all threads before resuming any so partial creation failure leaves no live worker
        // referencing `stack_pool`.
        let mut threads: [Option<ThreadPtr>; NUM_THREADS] = [None; NUM_THREADS];
        let mut create_result = Ok(());
        for slot in threads.iter_mut() {
            // SAFETY: `worker` only accesses `stack_pool`, and every thread created here is either
            // forgotten without being started or joined (or the test panics) before returning.
            match unsafe {
                thread::create_with_priority(
                    c"pool_rust_stress_worker".as_ptr(),
                    worker,
                    core::ptr::from_ref(&*stack_pool).cast_mut().cast(),
                    DEFAULT_PRIORITY,
                )
            } {
                Ok(t) => *slot = Some(t),
                Err(status) => {
                    create_result = Err(status);
                    break;
                }
            }
        }
        if create_result.is_err() {
            for t in threads.into_iter().flatten() {
                // SAFETY: `t` was created above and has never been started.
                unsafe { t.forget() };
            }
        }
        unwrap_ok!(create_result);

        for t in threads.into_iter().flatten() {
            // SAFETY: `t` was just created and has not been resumed or joined yet.
            unsafe { t.resume() };
        }

        for t in threads.into_iter().flatten() {
            // SAFETY: `t` has not been joined yet.
            match unsafe { t.join(InstantMono::INFINITE) } {
                Ok(ret) => {
                    expect_eq!(ZX_OK, ret);
                }
                Err(status) => panic!("Failed to join a worker thread: {status:?}"),
            }
        }
    }
}
