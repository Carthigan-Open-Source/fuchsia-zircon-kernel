// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Hypervisor guest trap map and blocking port packet allocator.

use crate::ksync_kernel::{KSpinlock, TrackedSpinlock};
use core::convert::Infallible;
use core::ffi::c_void;
use core::mem::offset_of;
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{
    Recyclable, RefPtr, UniquePtr, WavlTree, WavlTreeContainable, WavlTreeKeyable, WavlTreeNode,
    pin_make_ref_counted, ref_counted,
};
use ksync::{KCell, LockClass};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use range_check::intersects_offset_len;
use zx_status::Status;
#[cfg(target_arch = "x86_64")]
use zx_types::ZX_GUEST_TRAP_IO;
use zx_types::{ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_MEM, zx_gpaddr_t, zx_port_packet_t};

use crate::kernel::deadline::Deadline;
use crate::kernel::semaphore::Semaphore;
use crate::object::{PortAllocator, PortDispatcher, PortPacket};
use crate::object_cache::{self, ObjectCache};

use super::ktrace::{VcpuBlockOp, VcpuMeta, ktrace_vcpu};
use super::state_invalidator::Invalidate;

const MAX_PACKETS_PER_RANGE: usize = 256;

/// Number of empty slabs each [`BlockingPortAllocator`] retains in its [`ObjectCache`].
///
/// Large enough to hold all `MAX_PACKETS_PER_RANGE` packets, so slabs backing packets are not
/// returned to the PMM until the `Trap` is destroyed: once a trap has had a given number of
/// packets outstanding, later allocations up to that count cannot fail with `Status::NO_MEMORY`.
const PACKET_CACHE_RESERVE_SLABS: usize =
    MAX_PACKETS_PER_RANGE.div_ceil(ObjectCache::<PortPacket>::OBJECTS_PER_SLAB);

#[allow(clippy::needless_bool)]
#[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))]
fn valid_range(kind: u32, addr: zx_gpaddr_t, len: usize) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    #[cfg(target_arch = "x86_64")]
    if kind == ZX_GUEST_TRAP_IO && end > u16::MAX as usize {
        return false;
    }
    true
}

/// Blocks on allocation if all `MAX_PACKETS_PER_RANGE` packets are outstanding.
///
/// Reference-counted independently of [`Trap`] so that any `PortPacket` already unlinked by a
/// concurrent `PortDispatcher` operation (`dequeue`, `cancel_key`, or `on_zero_handles`) keeps
/// this allocator alive until [`PortPacket::free`] -> [`Self::free_packet`] completes.
#[ref_counted]
#[derive(Recyclable)]
#[pin_data]
#[repr(C)]
struct BlockingPortAllocator {
    allocator: PortAllocator,
    #[pin]
    semaphore: Semaphore,
    #[pin]
    cache: ObjectCache<PortPacket>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BlockingPortAllocator>();
};

impl BlockingPortAllocator {
    /// Allocates and pin-initializes a new reference-counted `BlockingPortAllocator`.
    fn try_new() -> Result<RefPtr<Self>, Status> {
        pin_make_ref_counted!(Self {
            allocator: PortAllocator::new(Self::free_packet),
            semaphore <- Semaphore::new(MAX_PACKETS_PER_RANGE as i64),
            // SAFETY: `cache` is private and allocated only in `Self::alloc` (per its
            // `# Safety-usable invariant`). Every `PortPacket` carries a transferred strong
            // `RefPtr<Self>` (leaked packets keep `Self` alive so `cache` never drops),
            // `free_packet` finishes dropping `UniquePtr<PortPacket>` before dropping
            // `RefPtr<Self>`, and `RefCounted::release`'s release/acquire synchronization ensures
            // every deallocation happens-before `Self` drops. `BlockingPortAllocator` is accessed
            // solely via shared `RefPtr<Self>` references (no `&mut` or `Pin<&mut>` borrow) until
            // the final `RefPtr` drops after all allocations and deallocations complete, and its
            // other fields do not access `cache` during drop.
            cache <- unsafe { ObjectCache::new(PACKET_CACHE_RESERVE_SLABS) },
        })
        .map_err(|_| Status::NO_MEMORY)
    }

    /// Callback invoked by [`PortPacket::free`] when a packet allocated by this
    /// `BlockingPortAllocator` is released.
    ///
    /// # Safety
    ///
    /// - `allocator` must point to the `allocator` field of a live, adopted
    ///   `BlockingPortAllocator`, carrying full-allocation provenance as produced by
    ///   [`Self::alloc`], and the caller must be releasing the strong reference transferred into
    ///   `port_packet` by [`Self::alloc`].
    /// - `port_packet` must have been allocated by that `BlockingPortAllocator` and not yet freed,
    ///   must not be linked in any list, must be exclusively owned by the caller, and must not be
    ///   accessed again afterwards.
    unsafe extern "C" fn free_packet(
        allocator: *const PortAllocator,
        port_packet: NonNull<PortPacket>,
    ) {
        let this_ptr = allocator.wrapping_byte_sub(offset_of!(Self, allocator)).cast::<Self>();
        // SAFETY: Per this function's contract, `allocator` points to the `allocator` field of a
        // live, adopted `BlockingPortAllocator` with full-allocation provenance and carries the
        // strong reference transferred by `Self::alloc`, so `this_ptr` satisfies
        // `RefPtr::from_raw`.
        let this = unsafe { RefPtr::from_raw(this_ptr) };
        // SAFETY: Per this function's contract, `port_packet` was returned by `Self::alloc` (which
        // leaked an `object_cache::UniquePtr<PortPacket>` allocated from `this.cache`), has not
        // yet been freed, is unlinked and exclusively owned, and is not accessed again afterwards.
        drop(unsafe { object_cache::UniquePtr::<PortPacket>::from_raw(port_packet.as_ptr()) });
        this.semaphore.post(None);
        // Release the packet's strong reference only after both cache slot return and
        // `semaphore.post` have completed; this may destroy `BlockingPortAllocator`.
        drop(this);
    }

    #[cold]
    #[inline(never)]
    fn restore_permit(&self) {
        self.semaphore.post(None);
    }

    /// Waits on the semaphore and allocates a `PortPacket` from the cache.
    ///
    /// Restores the consumed semaphore permit if [`Self::alloc`] fails with out-of-memory.
    ///
    /// # Safety-usable invariant
    ///
    /// Preserves [`Self::alloc`]'s safety-usable invariant for any returned `Some(packet)`.
    fn alloc_blocking(this: &RefPtr<Self>) -> Option<NonNull<PortPacket>> {
        ktrace_vcpu(VcpuBlockOp::Block, VcpuMeta::Port);
        let result = this.semaphore.wait(&Deadline::infinite());
        ktrace_vcpu(VcpuBlockOp::Unblock, VcpuMeta::Port);
        if result.is_err() {
            core::hint::cold_path();
            return None;
        }
        match Self::alloc(this) {
            Some(packet) => Some(packet),
            None => {
                this.restore_permit();
                None
            }
        }
    }

    /// Allocates a `PortPacket` from the cache without waiting on the semaphore.
    ///
    /// Transfers one strong reference to `this` into the returned `PortPacket`; the caller must
    /// eventually release it via [`PortPacket::free`] (either directly on error or via
    /// `PortDispatcher`).
    ///
    /// # Safety-usable invariant
    ///
    /// On `Some(packet)`, `packet` points to a valid, initialized, unlinked, uniquely-owned
    /// `PortPacket` allocated from `this.cache` whose `allocator` field points to `this.allocator`
    /// with full-allocation provenance and carries one transferred strong `RefPtr<Self>`.
    fn alloc(this: &RefPtr<Self>) -> Option<NonNull<PortPacket>> {
        // Capture only `self_raw` (8B) and derive both `handle` and `allocator` inside the closure
        // from `RefPtr::as_ptr(this)` (not `&self`) so `free_packet` retains full-allocation
        // provenance when reconstructing `RefPtr<Self>` via `RefPtr::from_raw`, without growing the
        // out-of-line `ObjectCache::allocate_init` frame or copying an 88B `PortPacket` by value.
        let self_raw = RefPtr::as_ptr(this);
        // SAFETY: `ObjectCache::allocate_init` supplies a valid, properly aligned, exclusively
        // writable uninitialized `slot: *mut PortPacket` pinned in the slab; the closure
        // initializes every field via `slot.write(...)` and returns `Ok(())`.
        let init = unsafe {
            pin_init::init_from_closure(move |slot: *mut PortPacket| -> Result<(), Status> {
                let handle_ptr = self_raw.cast::<c_void>();
                let allocator_ptr = self_raw
                    .wrapping_byte_add(offset_of!(Self, allocator))
                    .cast_mut()
                    .cast::<PortAllocator>();
                slot.write(PortPacket::new(handle_ptr, allocator_ptr));
                Ok(())
            })
        };
        let packet = this.cache.allocate_init(init).ok()?;
        let raw = NonNull::new(object_cache::UniquePtr::into_raw(packet))?;
        // Transfer one strong reference to the allocated `PortPacket`; reclaimed in `free_packet`.
        let _ = RefPtr::into_raw(this.clone());
        Some(raw)
    }

    fn as_handle_ptr(this: &RefPtr<Self>) -> NonNull<c_void> {
        // SAFETY: `RefPtr::as_ptr` is always non-null.
        unsafe { NonNull::new_unchecked(RefPtr::as_ptr(this).cast_mut().cast()) }
    }
}

/// Port and blocking packet allocator paired for asynchronous traps.
struct PortTrap {
    port: RefPtr<PortDispatcher>,
    allocator: RefPtr<BlockingPortAllocator>,
}

/// Describes a single trap within a guest.
#[derive(Recyclable, WavlTreeContainable)]
#[pin_data(PinnedDrop)]
pub struct Trap {
    #[pin]
    #[wavl_node]
    wavl_node: WavlTreeNode<Trap>,
    // Safety invariant: Holds the non-null root `SharedReadWrite` allocation pointer of this
    // pinned `Trap` instance; for any `Trap` inserted in a `TrapMap`, the allocation remains live
    // with no `&mut Trap` aliases until that `TrapMap` is dropped.
    self_ptr: NonNull<Trap>,
    kind: u32,
    addr: zx_gpaddr_t,
    len: usize,
    port: Option<PortTrap>,
    key: u64, // Key for packets in this port range.
}

// SAFETY: `Trap` is synchronized internally (`PortDispatcher` is thread-safe and
// `BlockingPortAllocator` synchronizes via `Semaphore` and `ObjectCache`'s internal locks).
unsafe impl Send for Trap {}
// SAFETY: Shared references to `Trap` only read immutable fields or call thread-safe methods on
// `PortDispatcher` and `BlockingPortAllocator`.
unsafe impl Sync for Trap {}

impl WavlTreeKeyable<zx_gpaddr_t> for Trap {
    type Key<'a> = zx_gpaddr_t;

    unsafe fn get_key(&self) -> zx_gpaddr_t {
        self.addr
    }
}

#[pinned_drop]
impl PinnedDrop for Trap {
    fn drop(self: Pin<&mut Self>) {
        if let Some(port_trap) = self.port.as_ref() {
            // Cancel any still-queued packets promptly so they do not keep `port_trap.allocator`
            // alive if `port_trap.port` outlives this `Trap`. Any packet already unlinked by a
            // concurrent `PortDispatcher` operation holds its own strong
            // `RefPtr<BlockingPortAllocator>` until `free_packet` finishes.
            let _ = port_trap.port.cancel_queued_handle(
                BlockingPortAllocator::as_handle_ptr(&port_trap.allocator),
                self.key,
            );
        }
    }
}

#[allow(clippy::len_without_is_empty)]
impl Trap {
    /// Creates an in-place pinned initializer for `Trap`.
    fn new(
        kind: u32,
        addr: zx_gpaddr_t,
        len: usize,
        port: Option<PortTrap>,
        key: u64,
    ) -> impl PinInit<Self, Infallible> {
        pin_init!(&this in Self {
            wavl_node: WavlTreeNode::new(),
            self_ptr: this,
            kind,
            addr,
            len,
            port,
            key,
        })
    }

    /// Releases a packet that failed to enqueue and maps `Status::BAD_HANDLE` to
    /// `Status::BAD_STATE`.
    ///
    /// # Safety
    ///
    /// `port_packet` must satisfy [`PortPacket::free`]'s preconditions (point to a valid,
    /// unlinked, exclusively owned `PortPacket` allocated from a live `PortAllocator` whose `free`
    /// callback preconditions hold, with no port lock held) and must not be accessed again
    /// afterwards.
    #[cold]
    #[inline(never)]
    unsafe fn finish_queue_error(port_packet: NonNull<PortPacket>, err: Status) -> Status {
        // SAFETY: Per this function's contract, `port_packet` satisfies `PortPacket::free`'s
        // preconditions (valid, unlinked, exclusively owned, live allocator with satisfied `free`
        // callback preconditions, no port lock held) and is not accessed again afterwards.
        unsafe {
            PortPacket::free(port_packet.as_ptr());
        }
        if err == Status::BAD_HANDLE {
            // If the last handle to the port has been closed, then we're in a bad state.
            Status::BAD_STATE
        } else {
            err
        }
    }

    /// Queues `packet` on the trap's port, optionally invalidating `invalidator` first.
    pub fn queue(
        &self,
        packet: &zx_port_packet_t,
        invalidator: Option<&mut dyn Invalidate>,
    ) -> Result<(), Status> {
        if let Some(invalidator) = invalidator {
            invalidator.invalidate();
        }
        let Some(port_trap) = self.port.as_ref() else {
            core::hint::cold_path();
            return Err(Status::NOT_FOUND);
        };
        let Some(mut port_packet) = BlockingPortAllocator::alloc_blocking(&port_trap.allocator)
        else {
            core::hint::cold_path();
            return Err(Status::NO_MEMORY);
        };
        // SAFETY: `port_packet` is uniquely owned by this caller prior to `port.queue`.
        unsafe { port_packet.as_mut() }.set_packet(packet);
        // SAFETY: By `BlockingPortAllocator::alloc_blocking`'s safety-usable invariant,
        // `port_packet` is a valid, initialized, unlinked packet allocated from
        // `port_trap.allocator` and carries a strong `RefPtr<BlockingPortAllocator>` that keeps
        // the allocator alive until `PortPacket::free` completes.
        if let Err(err) = unsafe { port_trap.port.queue(port_packet) } {
            // SAFETY: `port.queue` failed, so by its `# Safety` postcondition ownership of
            // `port_packet` remains with the caller. Combined with
            // `BlockingPortAllocator::alloc_blocking`'s safety-usable invariant, `port_packet` is
            // valid, unlinked, exclusively owned, carries its transferred strong reference into a
            // live `BlockingPortAllocator` satisfying `free_packet`'s preconditions, is not
            // accessed again afterwards, and no port lock is held.
            return Err(unsafe { Self::finish_queue_error(port_packet, err) });
        }
        Ok(())
    }

    /// Returns `true` if `val` falls within `[addr, addr + len)`.
    #[inline]
    pub fn contains(&self, val: zx_gpaddr_t) -> bool {
        val >= self.addr && val < self.addr + self.len
    }

    /// Returns `true` if this trap has an associated port.
    #[inline]
    pub fn has_port(&self) -> bool {
        self.port.is_some()
    }

    /// Returns the trap kind (`ZX_GUEST_TRAP_*`).
    #[inline]
    pub fn kind(&self) -> u32 {
        self.kind
    }

    /// Returns the starting address of the trap range.
    #[inline]
    pub fn addr(&self) -> zx_gpaddr_t {
        self.addr
    }

    /// Returns the length of the trap range.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns the port packet key for this trap range.
    #[inline]
    pub fn key(&self) -> u64 {
        self.key
    }
}

type TrapTree = WavlTree<zx_gpaddr_t, UniquePtr<Trap>>;

/// Lock class tag for [`TrapMap`]'s spinlock.
#[derive(Debug, Default, Copy, Clone)]
struct TrapMapLockClass;

ksync::declare_interned_string!(TRAP_MAP_LOCK_STRING_REG, "TrapMap::lock");

#[unsafe(link_section = "rust_lock_classes")]
#[used]
static TRAP_MAP_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        TRAP_MAP_LOCK_STRING_REG,
        <TrapMapLockClass as LockClass>::FLAGS,
    );

impl LockClass for TrapMapLockClass {
    const ID: *mut c_void = TRAP_MAP_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedSpinlock::LOCK_FLAGS;
}

/// Contains all the traps within a guest.
#[pin_data]
pub struct TrapMap {
    #[pin]
    lock: KSpinlock<TrapMapLockClass>,
    #[pin]
    mem_traps: KCell<TrapTree, TrapMapLockClass>,
    #[cfg(target_arch = "x86_64")]
    #[pin]
    io_traps: KCell<TrapTree, TrapMapLockClass>,
}

// SAFETY: `TrapMap` uniquely owns all `UniquePtr<Trap>` entries in `mem_traps` (and `io_traps` on
// x86_64), where `Trap: Send + Sync` and `Trap::recycle` frees via `kalloc`'s cross-thread
// allocator after thread-safe `PortDispatcher` cancellation; `KSpinlock` is `Send + Sync`.
unsafe impl Send for TrapMap {}
// SAFETY: Shared references synchronize all `mem_traps`/`io_traps` accesses via `self.lock`, and
// `find_trap` only projects `&Trap` (`Trap: Sync`) for entries that remain live and unremoved
// until `TrapMap` is exclusively dropped.
unsafe impl Sync for TrapMap {}

impl TrapMap {
    /// Creates an in-place pinned initializer for `TrapMap`.
    pub fn new() -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            lock <- KSpinlock::init(),
            mem_traps <- KCell::pin_init(TrapTree::new()),
            #[cfg(target_arch = "x86_64")]
            io_traps <- KCell::pin_init(TrapTree::new()),
        })
    }

    /// Inserts a new trap range into the map.
    pub fn insert_trap(
        &self,
        kind: u32,
        addr: zx_gpaddr_t,
        len: usize,
        port: Option<RefPtr<PortDispatcher>>,
        key: u64,
    ) -> Result<(), Status> {
        if !valid_range(kind, addr, len) {
            return Err(Status::OUT_OF_RANGE);
        }
        let traps = self.tree_of(kind).ok_or(Status::INVALID_ARGS)?;

        let port_trap = match port {
            Some(port) => Some(PortTrap { port, allocator: BlockingPortAllocator::try_new()? }),
            None => None,
        };
        let uninit = kalloc::Box::<Trap>::try_new_uninit().map_err(|_| Status::NO_MEMORY)?;
        let ptr = kalloc::Box::into_raw_with_allocator(uninit).0.cast::<Trap>();
        // SAFETY: `ptr` is the non-null, aligned, exclusively writable root heap allocation
        // pointer from `kalloc::Box::into_raw_with_allocator`, which remains pinned until dropped
        // in place via `Trap::recycle`. Taking the raw pointer before initializing avoids moving
        // a `Box<Trap>` after `Trap::new` captures `self_ptr`, so `self_ptr` and `UniquePtr` share
        // identical root allocation provenance.
        let Ok(()) = unsafe { Trap::new(kind, addr, len, port_trap, key).__pinned_init(ptr) };
        // SAFETY: `ptr` was just fully initialized above, is uniquely owned, and was allocated via
        // `kalloc::Box` matching `Trap::recycle` (`UniquePtr::deref_mut` is never called on
        // `range` or by `WavlTree`).
        let range = unsafe { UniquePtr::from_raw(ptr) };

        let insert_result = {
            ksync::lock!(let mut guard = self.lock.lock());
            // SAFETY: `guard` holds `self.lock`, which guards `traps`, and we hold exclusive
            // mutable access to its lock token. `traps` is a `#[pin]` field of `TrapMap`, which is
            // only ever constructed in place via `TrapMap::new()` and never moved, so the tree
            // stays pinned.
            let mut traps = unsafe { traps.get_pinned_mut_locked(guard.as_mut().token_mut()) };
            let intersects = |trap: &Trap| {
                intersects_offset_len(
                    addr as u64,
                    len as u64,
                    trap.addr() as u64,
                    trap.len() as u64,
                )
            };
            let mut iter = traps.upper_bound(&addr);
            // If `upper_bound()` does not return `end()`, check if the range intersects.
            if iter.get().is_some_and(intersects) {
                Err(range)
            } else {
                // Decrement the iterator, and check if the previous range intersects.
                iter.move_prev();
                if iter.get().is_some_and(intersects) {
                    Err(range)
                } else {
                    traps.as_mut().insert(range);
                    Ok(())
                }
            }
        };
        if let Err(range) = insert_result {
            // Drop outside `self.lock`: `Trap`'s `PinnedDrop` acquires `PortDispatcher::lock` (a
            // sleeping mutex), and `BlockingPortAllocator` teardown frees retained slab pages to
            // the PMM.
            drop(range);
            return Err(Status::ALREADY_EXISTS);
        }
        Ok(())
    }

    /// Finds the trap containing `addr` for the given `kind`.
    pub fn find_trap(&self, kind: u32, addr: zx_gpaddr_t) -> Result<&Trap, Status> {
        let Some(traps) = self.tree_of(kind) else {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        };

        let found_ptr = {
            ksync::lock!(let guard = self.lock.lock());
            // SAFETY: `guard` holds `self.lock`, which guards `traps`.
            let traps = unsafe { traps.get(guard.token()) };
            let mut iter = traps.upper_bound(&addr);
            iter.move_prev();
            let Some(trap) = iter.get() else {
                core::hint::cold_path();
                return Err(Status::NOT_FOUND);
            };
            trap.self_ptr
        };
        // SAFETY: By `Trap::self_ptr`'s safety invariant, `found_ptr` is the pinned root heap
        // allocation pointer created in `Trap::new` (not derived from the lock-guarded `&TrapTree`
        // reference, which has already been dropped). Traps are never removed from
        // `TrapMap` until `TrapMap` itself is dropped, and `WavlTree` only mutates the intrusive
        // `wavl_node` (which has interior mutability via `UnsafeCell`), so forming `&Trap` with
        // the lifetime of `&self` is sound.
        let found = unsafe { found_ptr.as_ref() };
        if !found.contains(addr) {
            core::hint::cold_path();
            return Err(Status::NOT_FOUND);
        }
        Ok(found)
    }

    fn tree_of(&self, kind: u32) -> Option<&KCell<TrapTree, TrapMapLockClass>> {
        match kind {
            ZX_GUEST_TRAP_BELL | ZX_GUEST_TRAP_MEM => Some(&self.mem_traps),
            #[cfg(target_arch = "x86_64")]
            ZX_GUEST_TRAP_IO => Some(&self.io_traps),
            _ => None,
        }
    }
}

/// Unit tests for `TrapMap`.
#[cfg(ktest)]
#[unittest::suite(name = "trap_map_rust")]
mod tests {
    use crate::kernel::deadline::{DurationMono, TimerSlack};
    use crate::kernel::event::AutounsignalEvent;
    use crate::kernel::thread;
    use crate::object::{Dispatcher, EventDispatcher, HandleOwner};
    use crate::platform_rs::timer::InstantMono;
    use core::cell::UnsafeCell;
    use core::ffi::CStr;
    use core::mem::MaybeUninit;
    use core::sync::atomic::{AtomicBool, Ordering};
    use fbl::HasRefCount;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, assert_true, expect_eq, expect_err, expect_ok, expect_true, subtest, unwrap_ok,
        unwrap_some,
    };
    use zx_types::{ZX_EVENT_SIGNALED, zx_packet_type_t};

    /// Verifies that freeing all `MAX_PACKETS_PER_RANGE` packets retains the cache's slabs.
    #[test]
    fn blocking_port_allocator_retains_slabs() {
        let allocator = unwrap_ok!(BlockingPortAllocator::try_new());
        let mut packets =
            unwrap_ok!(kalloc::Box::try_new([None::<NonNull<PortPacket>>; MAX_PACKETS_PER_RANGE]));
        for slot in packets.iter_mut() {
            let packet = unwrap_some!(BlockingPortAllocator::alloc_blocking(&allocator));
            // SAFETY: `packet` was just allocated and is exclusively owned by this test.
            let packet_ref = unsafe { packet.as_ref() };
            expect_true!(packet_ref.is_ephemeral());
            expect_eq!(
                packet_ref.handle(),
                BlockingPortAllocator::as_handle_ptr(&allocator).as_ptr().cast_const()
            );
            *slot = Some(packet);
        }
        let slab_count = allocator.cache.slab_count();
        expect_eq!(PACKET_CACHE_RESERVE_SLABS, slab_count);

        for packet in packets.iter_mut().filter_map(Option::take) {
            // SAFETY: `packet` was allocated by `allocator` above, is unlinked and exclusively
            // owned by this test, and is freed exactly once.
            unsafe {
                PortPacket::free(packet.as_ptr());
            }
        }
        // All slabs are retained, so reallocating up to the high-water mark cannot fail with
        // `Status::NO_MEMORY`.
        expect_eq!(slab_count, allocator.cache.slab_count());
    }

    const TRAP_POISON_BYTE: u8 = 0xde;
    const POISON_BOX_COUNT: usize = 32;

    /// Allocates `POISON_BOX_COUNT` heap slots matching `T`'s exact size and alignment and fills
    /// each in place with non-canonical `TRAP_POISON_BYTE` bytes so any UAF read faults even
    /// without KASAN or `cmpct_debug` free-fill.
    fn poison_slots<T>()
    -> Result<[Option<kalloc::Box<MaybeUninit<T>>>; POISON_BOX_COUNT], kalloc::AllocError> {
        let mut poison = [const { None }; POISON_BOX_COUNT];
        for slot in &mut poison {
            let mut boxed = kalloc::Box::<T>::try_new_uninit()?;
            // SAFETY: `boxed.as_mut_ptr()` points to a freshly allocated, exclusively writable
            // `MaybeUninit<T>` buffer of `size_of::<T>()` bytes, and filling `MaybeUninit<T>` with
            // arbitrary bytes is valid (dropping `MaybeUninit<T>` does not drop `T`).
            unsafe {
                boxed.as_mut_ptr().cast::<u8>().write_bytes(TRAP_POISON_BYTE, size_of::<T>());
            }
            *slot = Some(boxed);
        }
        Ok(poison)
    }

    fn race_wait_deadline() -> Deadline {
        Deadline::after_mono(DurationMono::from_seconds(30), TimerSlack::none())
    }

    #[pin_data]
    struct RaceWorker<T, F> {
        payload: UnsafeCell<Option<T>>,
        step: UnsafeCell<F>,
        #[pin]
        start: AutounsignalEvent,
        #[pin]
        started: AutounsignalEvent,
        #[pin]
        done: AutounsignalEvent,
        stop: AtomicBool,
        ok: AtomicBool,
    }

    struct RaceDriver<'a, T, F> {
        state: &'a RaceWorker<T, F>,
        round_active: bool,
    }

    impl<T: Send, F: FnMut(T) -> bool + Send> RaceDriver<'_, T, F> {
        fn start_round(&mut self, payload: T) -> bool {
            (subtest!(|| {
                assert_true!(!self.round_active);
                // SAFETY: `round_active` is false, so either no round has started or the previous
                // `finish_round` waited on `done` (happens-after the worker consumed the prior
                // payload); the worker is blocked on `start` and will not read `payload` until we
                // signal `start` below.
                unsafe {
                    *self.state.payload.get() = Some(payload);
                }
                self.round_active = true;
                self.state.start.signal();
                assert_ok!(self.state.started.wait(&race_wait_deadline()));
            }))()
        }

        fn finish_round(&mut self) -> bool {
            (subtest!(|| {
                assert_true!(self.round_active);
                assert_ok!(self.state.done.wait(&race_wait_deadline()));
                self.round_active = false;
                assert_true!(self.state.ok.load(Ordering::Acquire));
            }))()
        }
    }

    fn with_race_worker<T: Send, F: FnMut(T) -> bool + Send>(
        name: &'static CStr,
        step: F,
        body: impl FnOnce(&mut RaceDriver<'_, T, F>) -> bool,
    ) -> bool {
        extern "C" fn worker_entry<T: Send, F: FnMut(T) -> bool + Send>(arg: *mut c_void) -> i32 {
            // SAFETY: `arg` points to a stack-pinned `RaceWorker<T, F>` in `with_race_worker`
            // that stays live until `_join_worker` joins this thread before `state` drops.
            let state = unsafe { &*arg.cast::<RaceWorker<T, F>>() };
            let passed = (subtest!(|| {
                loop {
                    assert_ok!(state.start.wait(&race_wait_deadline()));
                    if state.stop.load(Ordering::Acquire) {
                        break;
                    }
                    // SAFETY: The parent wrote `payload` before signaling `start` and will not
                    // access `payload` again until we signal `done`.
                    let payload = unwrap_some!(unsafe { (*state.payload.get()).take() });
                    state.started.signal();
                    // SAFETY: Only this worker thread ever accesses `step` after `start` is
                    // signaled, and `F: Send`.
                    let step_ok = unsafe { (&mut *state.step.get())(payload) };
                    assert_true!(step_ok);
                    state.done.signal();
                }
            }))();
            if !passed {
                state.ok.store(false, Ordering::Release);
                state.started.signal();
                state.done.signal();
            }
            i32::from(passed)
        }

        (subtest!(|| {
            stack_pin_init!(let state = pin_init!(RaceWorker {
                payload: UnsafeCell::new(None),
                step: UnsafeCell::new(step),
                start <- AutounsignalEvent::init_unsignaled(),
                started <- AutounsignalEvent::init_unsignaled(),
                done <- AutounsignalEvent::init_unsignaled(),
                stop: AtomicBool::new(false),
                ok: AtomicBool::new(true),
            }));

            let state_ptr = core::ptr::from_ref(&*state).cast_mut().cast::<c_void>();
            // SAFETY: `name` is a valid NUL-terminated static C string; `worker_entry` accesses
            // `state` via synchronized interior mutability (`AutounsignalEvent` / `AtomicBool`,
            // `start`/`done`-synchronized `payload` with `T: Send`, and worker-exclusive `step`
            // with `F: Send`); `_join_worker` stops and joins the worker before `state` drops; and
            // kernel unit tests run in a blockable thread context with no locks or active
            // `ChainLockTransaction`.
            let worker = unwrap_ok!(unsafe {
                thread::create(name.as_ptr(), worker_entry::<T, F>, state_ptr)
            });
            // SAFETY: `worker` is a newly created, non-idle, non-detached thread in
            // `ThreadStateKind::Initial` that has not been resumed, joined, or destroyed (with no
            // concurrent start or free), and `num_spinlocks_held() == 0` with no active
            // `ChainLockTransaction`.
            unsafe {
                worker.resume();
            }
            let _join_worker = zr::defer(|| {
                state.stop.store(true, Ordering::Release);
                state.start.signal();
                // SAFETY: `worker` is valid, non-detached, not yet joined or forgotten (with no
                // concurrent join/detach/forget), and not the current thread; no `&Thread`
                // references remain live across `join` and `worker` is consumed here; neither
                // `worker`'s lock nor `Thread::get_list_lock()` is held; blocking is permitted with
                // no locks or active `ChainLockTransaction`. Panic via `expect` on `Err` so `state`
                // cannot drop while the worker could still dereference `arg`.
                unsafe { worker.join(InstantMono::INFINITE) }.expect("worker.join failed");
            });

            let mut driver = RaceDriver { state: &state, round_active: false };
            assert_true!(body(&mut driver));
        }))()
    }

    /// Verifies that an outstanding packet keeps `BlockingPortAllocator` alive after owner drop.
    #[test]
    fn blocking_port_allocator_outlives_owner_until_packet_free() {
        let allocator = unwrap_ok!(BlockingPortAllocator::try_new());
        let packet = unwrap_some!(BlockingPortAllocator::alloc_blocking(&allocator));
        // Drop the owner's `RefPtr` while the packet is still outstanding (as when `Trap` drops
        // while `PortDispatcher` holds an unlinked packet outside `port.lock`).
        drop(allocator);

        let poison = unwrap_ok!(poison_slots::<BlockingPortAllocator>());

        // SAFETY: `packet` was allocated by `allocator`, is unlinked and exclusively owned by this
        // test, and holds its own strong reference keeping `BlockingPortAllocator` alive until
        // `PortPacket::free` completes.
        unsafe {
            PortPacket::free(packet.as_ptr());
        }
        drop(poison);
    }

    /// Verifies that `Trap::queue` on a closed port frees the packet, refcount, and permit.
    #[test]
    fn trap_queue_closed_port_releases_allocator_and_permit() {
        const KEY: u64 = 0x7b;
        let (port_handle, _) = unwrap_ok!(PortDispatcher::create(0));
        let port = port_handle.dispatcher().clone();
        stack_pin_init!(let trap_map = TrapMap::new());
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_BELL, 0x1000, 0x1000, Some(port), KEY));
        let trap = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_BELL, 0x1800));
        let allocator = &unwrap_some!(trap.port.as_ref()).allocator;
        expect_eq!(allocator.ref_count().ref_count_debug(), 1);
        expect_eq!(allocator.semaphore.count(), MAX_PACKETS_PER_RANGE as i64);

        // Close the last handle to the port so `PortDispatcher::queue` fails with
        // `Status::BAD_HANDLE`.
        drop(port_handle);

        let packet = zx_port_packet_t {
            key: KEY,
            packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL,
            status: 0,
            union: [0; 32],
        };
        // Exceed `MAX_PACKETS_PER_RANGE` to prove semaphore permits are restored on every error.
        for _ in 0..=MAX_PACKETS_PER_RANGE {
            expect_err!(trap.queue(&packet, None), Status::BAD_STATE);
            expect_eq!(allocator.ref_count().ref_count_debug(), 1);
            expect_eq!(allocator.semaphore.count(), MAX_PACKETS_PER_RANGE as i64);
        }
    }

    /// Verifies that dropping a `Trap` cancels and frees the packets it queued on its port.
    #[test]
    fn trap_drop_cancels_queued_packets() {
        const KEY: u64 = 0x7a;
        let (handle, _) = unwrap_ok!(PortDispatcher::create(0));
        let port = handle.dispatcher();
        {
            stack_pin_init!(let trap_map = TrapMap::new());
            expect_ok!(trap_map.insert_trap(
                ZX_GUEST_TRAP_BELL,
                0x1000,
                0x1000,
                Some(port.clone()),
                KEY
            ));
            let trap = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_BELL, 0x1800));
            let packet = zx_port_packet_t {
                key: KEY,
                packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL,
                status: 0,
                union: [0; 32],
            };
            for _ in 0..3 {
                expect_ok!(trap.queue(&packet, None));
            }
        }
        // Dropping `trap_map` recycled the `Trap`, which canceled its queued packets and freed
        // them back to its cache before the cache itself was dropped.
        expect_err!(port.cancel_key(KEY), Status::NOT_FOUND);
    }

    /// Races `TrapMap` teardown against `PortDispatcher::cancel_key` with observers.
    #[test]
    fn trap_drop_races_cancel_key_with_observers() {
        const KEY: u64 = 0x5893_1507;
        const OBSERVER_COUNT: usize = 2048;
        const ITERATIONS: usize = 16;

        let (port_handle, _) = unwrap_ok!(PortDispatcher::create(0));
        let port = port_handle.dispatcher();
        let (event_disp, event_rights) = unwrap_ok!(EventDispatcher::create());
        let event = unwrap_some!(HandleOwner::make(event_disp, event_rights));
        let worker_port = port.clone();

        let packet = zx_port_packet_t {
            key: KEY,
            packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL,
            status: 0,
            union: [0; 32],
        };

        assert_true!(with_race_worker(
            c"trap-cancel-race",
            move |()| (subtest!(|| {
                assert_ok!(worker_port.cancel_key(KEY));
            }))(),
            |driver| (subtest!(|| {
                for iter in 0..ITERATIONS {
                    for _ in 0..OBSERVER_COUNT {
                        assert_ok!(Dispatcher::make_port_observer(
                            0,
                            event.as_ref(),
                            ZX_EVENT_SIGNALED,
                            KEY,
                            port,
                        ));
                    }
                    {
                        stack_pin_init!(let trap_map = TrapMap::new());
                        assert_ok!(trap_map.insert_trap(
                            ZX_GUEST_TRAP_BELL,
                            0x1000,
                            0x1000,
                            Some(port.clone()),
                            KEY,
                        ));
                        let trap = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_BELL, 0x1800));
                        assert_ok!(trap.queue(&packet, None));

                        assert_true!(driver.start_round(()));
                        // Briefly yield so the worker acquires `port.lock` and unlinks the trap
                        // packet before `trap_map` drops during the observer-teardown loop.
                        for _ in 0..(iter % 8) {
                            thread::r#yield();
                        }
                    }

                    // Reclaim freed `Trap`- and `BlockingPortAllocator`-sized slots and keep them
                    // poisoned until `cancel_key` finishes.
                    let trap_poison = unwrap_ok!(poison_slots::<Trap>());
                    let alloc_poison = unwrap_ok!(poison_slots::<BlockingPortAllocator>());

                    let finished = driver.finish_round();
                    drop(trap_poison);
                    drop(alloc_poison);
                    assert_true!(finished);
                    expect_err!(port.cancel_key(KEY), Status::NOT_FOUND);
                }
            }))(),
        ));
    }

    /// Races `TrapMap` teardown against `PortDispatcher::on_zero_handles`.
    #[test]
    fn trap_drop_races_port_on_zero_handles() {
        const KEY: u64 = 0x5893_1508;
        const PACKETS_PER_ITER: usize = 32;
        const ITERATIONS: usize = 32;

        let packet = zx_port_packet_t {
            key: KEY,
            packet_type: zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL,
            status: 0,
            union: [0; 32],
        };

        assert_true!(with_race_worker(
            c"trap-close-race",
            |port_handle| {
                drop(port_handle);
                true
            },
            |driver| (subtest!(|| {
                for _ in 0..ITERATIONS {
                    let (port_handle, _) = unwrap_ok!(PortDispatcher::create(0));
                    let port = port_handle.dispatcher().clone();
                    {
                        stack_pin_init!(let trap_map = TrapMap::new());
                        assert_ok!(trap_map.insert_trap(
                            ZX_GUEST_TRAP_BELL,
                            0x1000,
                            0x1000,
                            Some(port),
                            KEY,
                        ));
                        let trap = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_BELL, 0x1800));
                        for _ in 0..PACKETS_PER_ITER {
                            assert_ok!(trap.queue(&packet, None));
                        }
                        assert_true!(driver.start_round(port_handle));
                    }

                    let trap_poison = unwrap_ok!(poison_slots::<Trap>());
                    let alloc_poison = unwrap_ok!(poison_slots::<BlockingPortAllocator>());

                    let finished = driver.finish_round();
                    drop(trap_poison);
                    drop(alloc_poison);
                    assert_true!(finished);
                }
            }))(),
        ));
    }

    /// Verifies that `TrapMap::insert_trap` rejects intersecting ranges.
    #[test]
    fn trap_map_insert_trap_intersecting() {
        stack_pin_init!(let trap_map = TrapMap::new());
        // Add traps:
        // 1. [10, 19]
        // 2. [20, 29]
        // 3. [35, 5]
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 10, 10, None, 0));
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 20, 10, None, 0));
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 35, 5, None, 0));
        // Trap at [0, 10] intersects with trap 1.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 0, 11, None, 0),
            Status::ALREADY_EXISTS
        );
        // Trap at [10, 19] intersects with trap 1.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 10, 10, None, 0),
            Status::ALREADY_EXISTS
        );
        // Trap at [11, 18] intersects with trap 1.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 11, 8, None, 0),
            Status::ALREADY_EXISTS
        );
        // Trap at [15, 24] intersects with trap 1 and trap 2.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 15, 10, None, 0),
            Status::ALREADY_EXISTS
        );
        // Trap at [30, 39] intersects with trap 3.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 30, 10, None, 0),
            Status::ALREADY_EXISTS
        );
        // Trap at [36, 40] intersects with trap 3.
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 36, 5, None, 0),
            Status::ALREADY_EXISTS
        );

        // Add a trap at the beginning.
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 0, 10, None, 0));
        // In the gap.
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 30, 5, None, 0));
        // And at the end.
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 40, 10, None, 0));
    }

    /// Verifies that `TrapMap::insert_trap` rejects out-of-range trap intervals.
    #[test]
    fn trap_map_insert_trap_out_of_range() {
        stack_pin_init!(let trap_map = TrapMap::new());
        expect_err!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 0, 0, None, 0), Status::OUT_OF_RANGE);
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_MEM, u32::MAX as usize, usize::MAX, None, 0),
            Status::OUT_OF_RANGE
        );
        #[cfg(target_arch = "x86_64")]
        expect_err!(
            trap_map.insert_trap(ZX_GUEST_TRAP_IO, 0, u32::MAX as usize, None, 0),
            Status::OUT_OF_RANGE
        );
    }

    /// Verifies `TrapMap::find_trap` range hits and misses across trap kinds.
    #[test]
    fn trap_map_find_trap() {
        stack_pin_init!(let trap_map = TrapMap::new());
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_MEM, 0x1000, 0x1000, None, 11));
        expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_BELL, 0x3000, 0x1000, None, 22));

        // Misses below first trap, in gap, past end, and invalid kind.
        expect_err!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x0fff), Status::NOT_FOUND);
        expect_err!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x2000), Status::NOT_FOUND);
        expect_err!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x4000), Status::NOT_FOUND);
        expect_err!(trap_map.find_trap(u32::MAX, 0x1000), Status::INVALID_ARGS);

        // Hits at start, interior, and last byte (MEM and BELL share `mem_traps`).
        let trap1 = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x1000));
        expect_eq!(trap1.kind(), ZX_GUEST_TRAP_MEM);
        expect_eq!(trap1.key(), 11);
        expect_eq!(unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x1800)).key(), 11);
        expect_eq!(unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x1fff)).key(), 11);

        let trap2 = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_BELL, 0x3000));
        expect_eq!(trap2.kind(), ZX_GUEST_TRAP_BELL);
        expect_eq!(trap2.key(), 22);
        expect_eq!(unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_MEM, 0x3fff)).key(), 22);

        #[cfg(target_arch = "x86_64")]
        {
            expect_ok!(trap_map.insert_trap(ZX_GUEST_TRAP_IO, 0x3f8, 8, None, 33));
            expect_err!(trap_map.find_trap(ZX_GUEST_TRAP_IO, 0x3f7), Status::NOT_FOUND);
            expect_err!(trap_map.find_trap(ZX_GUEST_TRAP_IO, 0x400), Status::NOT_FOUND);
            let io_trap = unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_IO, 0x3f8));
            expect_eq!(io_trap.kind(), ZX_GUEST_TRAP_IO);
            expect_eq!(io_trap.key(), 33);
            expect_eq!(unwrap_ok!(trap_map.find_trap(ZX_GUEST_TRAP_IO, 0x3ff)).key(), 33);
        }
    }
}
