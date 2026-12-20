// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The environment the driver runs in under host tests: the services [`SmmuEnv`] reaches in
//! place of the kernel's.
//!
//! [`SmmuEnv`]: super::env::SmmuEnv
//!
//! - **Physical memory.** Each page has two views: what the CPU sees (its data cache) and what
//!   is in memory (the point of coherency, which is what SMMU hardware reads). A store by the
//!   driver lands in the CPU view only; [`clean_dcache_range`] copies it to memory. A page's
//!   physical address is the host address of its CPU view, so the physmap is the identity.
//! - **Register frames.** Accesses to a registered frame go to its handler (a hardware model).
//!   Accesses anywhere else are plain volatile memory accesses, which lets a unit test use an
//!   array as a register frame.
//! - **Interrupts**, **pinned VMOs**, and the **`kernel.arm64.smmu-mode` boot option**.
//! - **Locks.** [`HostSpinLock`] and [`HostMutex`] stand in for the kernel's spinlock and
//!   mutex. A spinlock counts how many the thread holds, so that the page allocator and a mutex
//!   can refuse to be used with one held, as the kernel's do.
//! - **Threads.** A test can run the driver on several threads which take turns in an order
//!   chosen by a seed: [`run_concurrently`].
//!
//! # One environment per test
//!
//! Each thread has an environment of its own. The standard test harness runs each test on its
//! own thread, so every test starts with an empty environment and tests can run in parallel.
//! The driver never starts a thread on the host, and hardware models call its interrupt
//! handlers synchronously, so "this thread's environment" is the right one. The threads a test
//! starts with [`run_concurrently`] are given the environment of the thread which started
//! them, and only one of them runs at a time.
//!
//! Note that the driver's instance registries (`v2::smmu::INSTANCES` and `v3::smmu::INSTANCES`)
//! are process-global rather than thread-local: parallel host tests that register SMMU instances
//! must use distinct fake `mmio_phys` addresses (to avoid `Status::ALREADY_BOUND` collisions),
//! and tests that invoke `console_cmd` (which iterates global `INSTANCES`) must not run
//! concurrently with other tests registering instances in separate thread-local environments.
//!
//! Observers and handlers are called with no borrow of the environment outstanding: they call
//! back into it (a hardware model reads memory from its write observer).

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use std::alloc::{Layout, alloc, dealloc};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::vec::Vec;

use zx_status::Status;
use zx_status::sys::ZX_OK;

use super::constants::{PAGE_MASK, PAGE_SIZE_USIZE};

#[cfg(not(miri))]
unsafe extern "C" {
    fn fflush(stream: *mut c_void) -> core::ffi::c_int;
}

/// Flushes Rust `stdout`/`stderr` and all open C `stdio` output streams (`kprint` writes via C
/// `printf`, whose piped buffer would otherwise be lost if an `extern "C"` boundary aborts).
pub fn flush_host_stdio() {
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    #[cfg(not(miri))]
    // SAFETY: Passing null to ISO C `fflush` flushes all open output streams cleanly.
    unsafe {
        let _ = fflush(core::ptr::null_mut());
    }
}

fn ensure_panic_flush_hook() {
    if std::thread::panicking() {
        return;
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // `std::panic::update_hook` is still unstable (`panic_update_hook`, rust-lang/rust#92649)
        // and disallowed under `-Zallow-features=`, so chain via `take_hook` + `set_hook`.
        let prev = std::panic::take_hook();
        std::panic::set_hook(std::boxed::Box::new(move |info| {
            flush_host_stdio();
            prev(info);
            flush_host_stdio();
        }));
    });
}

/// What a freshly allocated page is filled with, in both views, so that a page the driver forgot
/// to initialize does not look like a page of zeroes.
pub const FRESH_PAGE_FILL: u8 = 0xa5;

/// The `level` passed to the write observer when the writer did not say which translation table
/// level it believes it is writing (a bulk zero-fill).
pub const PTE_LEVEL_UNKNOWN: u32 = u32::MAX;

/// Offset of a register frame's virtual address from its physical address.
const MMIO_VADDR_OFFSET: u64 = 0x1000_0000;

/// Number of independent interrupt tables. A test which drives two SMMU instances side by side
/// gives each its own.
const NUM_IRQ_SLOTS: usize = 2;

/// Nanoseconds added to `now_ns` on each simulated [`monotonic_ns`] read.
const HOST_CLOCK_READ_STEP_NS: i64 = 100;

/// Nanoseconds added to `now_ns` on each simulated [`yield_thread`] call.
const HOST_YIELD_STEP_NS: i64 = 1_000_000;

/// Observer of a store into a tracked page: `(ctx, page_pa, index, old_val, new_val, level)`.
pub type WriteObserver = unsafe extern "C" fn(*mut c_void, u64, u32, u64, u64, u32);
/// Observer of a cache clean: `(ctx, page_pa, offset, size)`.
pub type CacheCleanObserver = unsafe extern "C" fn(*mut c_void, u64, usize, usize);
/// Observer of a page being allocated or freed: `(ctx, page_pa)`.
pub type PageObserver = unsafe extern "C" fn(*mut c_void, u64);
/// Observer of a translation table page cache: `(ctx, event code, page paddr, which cache)`.
pub type TableCacheObserver = unsafe extern "C" fn(*mut c_void, u32, u64, usize);

/// Register frame handler entry points: `(ctx, offset[, val])`.
pub type MmioRead32 = unsafe extern "C" fn(*mut c_void, u64) -> u32;
/// See [`MmioRead32`].
pub type MmioWrite32 = unsafe extern "C" fn(*mut c_void, u64, u32);
/// See [`MmioRead32`].
pub type MmioRead64 = unsafe extern "C" fn(*mut c_void, u64) -> u64;
/// See [`MmioRead32`].
pub type MmioWrite64 = unsafe extern "C" fn(*mut c_void, u64, u64);

/// A page descriptor. Its first two words are the intrusive list node `SmmuPage` links pages
/// with (see `HostVmPage` in `env.rs`).
#[repr(C)]
struct PageRec {
    queue_node: UnsafeCell<[*mut c_void; 2]>,
    cpu: *mut u8,
    poc: *mut u8,
    // For a page allocated as part of a contiguous run, the physical address of the run's first
    // page. The run's memory is one allocation, released when its last page is freed.
    run_base: Option<u64>,
}

zr::static_assert!(core::mem::offset_of!(PageRec, queue_node) == 0);
zr::static_assert!(core::mem::size_of::<UnsafeCell<[*mut c_void; 2]>>() == 16);
zr::static_assert!(core::mem::align_of::<UnsafeCell<[*mut c_void; 2]>>() == 8);

/// Reads `rec.cpu` via raw projection without forming `&PageRec`.
///
/// # Safety
///
/// `rec` must point to a live, initialized `PageRec`.
#[inline]
unsafe fn page_rec_cpu(rec: NonNull<PageRec>) -> *mut u8 {
    // SAFETY: Caller guarantees `rec` points to a live, initialized `PageRec`; `cpu` is immutable
    // for the lifetime of the descriptor.
    unsafe { (&raw const (*rec.as_ptr()).cpu).read() }
}

/// Reads `rec.poc` via raw projection without forming `&PageRec`.
///
/// # Safety
///
/// `rec` must point to a live, initialized `PageRec`.
#[inline]
unsafe fn page_rec_poc(rec: NonNull<PageRec>) -> *mut u8 {
    // SAFETY: Caller guarantees `rec` points to a live, initialized `PageRec`; `poc` is immutable
    // for the lifetime of the descriptor.
    unsafe { (&raw const (*rec.as_ptr()).poc).read() }
}

/// Reads `rec.run_base` via raw projection without forming `&PageRec`.
///
/// # Safety
///
/// `rec` must point to a live, initialized `PageRec`.
#[inline]
unsafe fn page_rec_run_base(rec: NonNull<PageRec>) -> Option<u64> {
    // SAFETY: Caller guarantees `rec` points to a live, initialized `PageRec`; `run_base` is
    // immutable for the lifetime of the descriptor.
    unsafe { (&raw const (*rec.as_ptr()).run_base).read() }
}

/// Reads `rec.queue_node` via raw projection without forming `&PageRec` or `&UnsafeCell`.
///
/// # Safety
///
/// `rec` must point to a live, initialized `PageRec` with no concurrent mutable access to
/// `queue_node`.
#[inline]
unsafe fn page_rec_queue_node(rec: NonNull<PageRec>) -> [*mut c_void; 2] {
    // SAFETY: Caller guarantees `rec` points to a live, initialized `PageRec` and `queue_node`
    // is not concurrently written.
    unsafe { UnsafeCell::raw_get(&raw const (*rec.as_ptr()).queue_node).read() }
}

/// A run of physically contiguous pages, allocated as one block per view.
struct Run {
    cpu: *mut u8,
    poc: *mut u8,
    layout: Layout,
    pages_left: usize,
}

#[derive(Clone, Copy)]
struct Observers {
    ctx: *mut c_void,
    on_write: Option<WriteObserver>,
    on_cache_clean: Option<CacheCleanObserver>,
    on_page_free: Option<PageObserver>,
    on_page_alloc: Option<PageObserver>,
    on_page_unpinned: Option<PageObserver>,
    on_table_cache: Option<TableCacheObserver>,
}

impl Default for Observers {
    fn default() -> Self {
        Self {
            ctx: core::ptr::null_mut(),
            on_write: None,
            on_cache_clean: None,
            on_page_free: None,
            on_page_alloc: None,
            on_page_unpinned: None,
            on_table_cache: None,
        }
    }
}

#[derive(Clone, Copy)]
struct MmioRegion {
    paddr_base: u64,
    vaddr_base: u64,
    size: u64,
    ctx: *mut c_void,
    read32: Option<MmioRead32>,
    write32: Option<MmioWrite32>,
    read64: Option<MmioRead64>,
    write64: Option<MmioWrite64>,
}

#[derive(Clone, Copy)]
struct IrqState {
    trigger_mode: u32,
    polarity: u32,
    configured: bool,
    masked: bool,
    cookie: *mut c_void,
    handler: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Default for IrqState {
    fn default() -> Self {
        Self {
            trigger_mode: 0,
            polarity: 0,
            configured: false,
            masked: true,
            cookie: core::ptr::null_mut(),
            handler: None,
        }
    }
}

/// A quarantine warning the driver logged: which BTI, why, and the totals it reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuarantineWarning {
    /// The BTI's ID.
    pub bti_id: u64,
    /// The BTI's NUL-padded debug name.
    pub bti_name: [u8; super::constants::ZX_MAX_NAME_LEN],
    /// Why pages were quarantined or reported leaked.
    pub reason: super::constants::BtiPageLeakReason,
    /// Total pages the BTI has quarantined.
    pub pages: u64,
    /// Total PMTs the BTI has quarantined.
    pub pmts: usize,
}

/// What a pinned VMO is backed by.
enum VmoPages {
    Contiguous { base_pa: u64, num_pages: usize },
    Discontiguous(Vec<u64>),
}

/// A pinned range of a test VMO.
pub(crate) struct HostPinnedVmo {
    pages: VmoPages,
    offset: u64,
    size: u64,
}

impl HostPinnedVmo {
    fn new(pages: VmoPages, pin_offset: u64, pin_size: u64) -> Self {
        let vmo = Self { pages, offset: pin_offset, size: pin_size };
        with_env(|env| {
            for pa in vmo_pinned_pages(&vmo) {
                *env.pin_counts.entry(pa).or_insert(0) += 1;
            }
        });
        vmo
    }

    /// Constructs a pin of `[pin_offset, pin_offset + pin_size)` of a VMO backed by `total_pages`
    /// contiguous pages at `base_pa`.
    pub(crate) fn new_contiguous(
        base_pa: u64,
        total_pages: usize,
        pin_offset: u64,
        pin_size: u64,
    ) -> Self {
        Self::new(VmoPages::Contiguous { base_pa, num_pages: total_pages }, pin_offset, pin_size)
    }

    /// Constructs a pin of `[pin_offset, pin_offset + pin_size)` of a VMO backed by `page_paddrs`.
    pub(crate) fn new_discontiguous(page_paddrs: &[u64], pin_offset: u64, pin_size: u64) -> Self {
        Self::new(VmoPages::Discontiguous(page_paddrs.to_vec()), pin_offset, pin_size)
    }

    /// Returns the starting byte offset within the underlying VMO.
    #[inline]
    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    /// Returns the size in bytes of the pinned VMO range.
    #[inline]
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Looks up the contiguous physical address for `[offset, offset + size)` in this VMO.
    pub(crate) fn lookup_contiguous(&self, offset: u64, size: u64) -> Result<u64, Status> {
        assert_no_spinlock_held("pinned VMO queried");
        let Ok(offset) = usize::try_from(offset) else {
            return Err(Status::OUT_OF_RANGE);
        };
        let Ok(size) = usize::try_from(size) else {
            return Err(Status::OUT_OF_RANGE);
        };
        if !offset.is_multiple_of(PAGE_SIZE_USIZE)
            || size == 0
            || !size.is_multiple_of(PAGE_SIZE_USIZE)
        {
            return Err(Status::INVALID_ARGS);
        }
        let Some(total_size) = (match &self.pages {
            VmoPages::Contiguous { num_pages, .. } => num_pages.checked_mul(PAGE_SIZE_USIZE),
            VmoPages::Discontiguous(pages) => pages.len().checked_mul(PAGE_SIZE_USIZE),
        }) else {
            return Err(Status::OUT_OF_RANGE);
        };
        if offset >= total_size || size > total_size - offset {
            return Err(Status::OUT_OF_RANGE);
        }
        match &self.pages {
            VmoPages::Contiguous { base_pa, .. } => {
                base_pa.checked_add(offset as u64).ok_or(Status::OUT_OF_RANGE)
            }
            VmoPages::Discontiguous(pages) => {
                let start = offset / PAGE_SIZE_USIZE;
                let first = pages[start];
                for i in 1..size / PAGE_SIZE_USIZE {
                    let Some(expected) = first.checked_add((i * PAGE_SIZE_USIZE) as u64) else {
                        return Err(Status::NOT_FOUND);
                    };
                    if pages[start + i] != expected {
                        return Err(Status::NOT_FOUND);
                    }
                }
                Ok(first)
            }
        }
    }
}

impl Drop for HostPinnedVmo {
    fn drop(&mut self) {
        // In the kernel this unpins the pages, which takes the VMO's lock.
        assert_no_spinlock_held("pinned VMO released");
        // Pages no pin holds any more go back to their VMO, and from there to the PMM.
        let (released, mut observers) = with_env(|env| {
            let mut released = Vec::new();
            for pa in vmo_pinned_pages(self) {
                let count = env.pin_counts.get_mut(&pa).expect("released page was pinned");
                *count -= 1;
                if *count == 0 {
                    env.pin_counts.remove(&pa);
                    released.push(pa);
                }
            }
            (released, env.observers)
        });
        let _guard = UnbarrieredStoreGuard::save();
        for pa in released {
            let Some(on_page_unpinned) = observers.on_page_unpinned else {
                break;
            };
            // SAFETY: Registered together with `ctx` by `register_pmm_observers` /
            // `set_unpin_observer`, which guarantees `on_page_unpinned(ctx, pa)` is sound and does
            // not unwind foreign exceptions.
            unsafe {
                on_page_unpinned(observers.ctx, pa);
            }
            observers = with_env(|env| env.observers);
        }
    }
}

impl Drop for HostEnv {
    fn drop(&mut self) {
        let layout = page_layout();
        for (_, rec) in self.pages.drain() {
            // SAFETY: Each entry in `self.pages` was allocated with `Box::into_non_null` in
            // `pmm_alloc_page` or `pmm_alloc_contiguous` and has not been reclaimed yet.
            let (cpu, poc, run_base) =
                unsafe { (page_rec_cpu(rec), page_rec_poc(rec), page_rec_run_base(rec)) };
            if run_base.is_none() {
                // SAFETY: Any standalone page remaining in `pages` when the environment is
                // dropped was allocated with `page_layout()` in `pmm_alloc_page` and never freed
                // by `pmm_free_page`.
                unsafe {
                    dealloc(cpu, layout);
                    dealloc(poc, layout);
                }
            }
            // SAFETY: `rec` came from `Box::into_non_null` and is no longer referenced after
            // `drop`.
            unsafe { drop(std::boxed::Box::from_raw(rec.as_ptr())) };
        }
        for run in self.runs.values() {
            // SAFETY: Any contiguous run remaining in `runs` when the environment is dropped was
            // allocated with `run.layout` in `pmm_alloc_contiguous` and never freed.
            unsafe {
                dealloc(run.cpu, run.layout);
                dealloc(run.poc, run.layout);
            }
        }
    }
}

static NEXT_ENV_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

struct HostEnv {
    // Unique identifier for this `HostEnv` instance.
    env_id: u64,
    // Keyed by physical address. Raw heap pointers keep descriptor addresses stable and avoid
    // `Box` `Unique`/`noalias` retagging while callers mutate `PageRec::queue_node`.
    pages: HashMap<u64, NonNull<PageRec>>,
    // Keyed by the physical address of the run's first page.
    runs: HashMap<u64, Run>,
    // How many live pins cover each page of a test VMO, keyed by physical address.
    pin_counts: HashMap<u64, u32>,
    alloc_limit: Option<u64>,
    max_ram_paddr_exclusive: Option<u64>,
    msi_setspi_doorbell_paddr: Option<u64>,
    observers: Observers,
    regions: Vec<MmioRegion>,
    irq_slots: [HashMap<u32, IrqState>; NUM_IRQ_SLOTS],
    active_irq_slot: usize,
    boot_option_mode: Vec<u8>,
    // Work handed to a thread by an interrupt handler, and not yet run: `(worker_id, func, arg)`.
    deferred_work: Vec<(usize, unsafe extern "C" fn(*const c_void), *const c_void)>,
    // The `worker_id`s of the work which is being run now. A worker is one thread: its function is
    // never run twice at once.
    running_work: Vec<usize>,
    // Queued work is left for a thread which calls `run_deferred_work_as_worker`.
    work_has_own_thread: bool,
    // How many of the next calls to `unmask_interrupt` fail.
    unmask_failures: u32,
    // `configure_interrupt` refuses any polarity but high, as Zircon's GICv3 driver does.
    reject_low_polarity: bool,
    // The monotonic clock, which only moves when it is read, backed off, or yielded.
    now_ns: i64,
    deny_regions: Vec<(u64, usize, u32)>,
    quarantine_warnings: Vec<QuarantineWarning>,
    v3_translation_fault_logs: u32,
    // What tests have asked to have run inside a driver operation, and has not run yet.
    test_hooks: Vec<TestHook>,
}

impl HostEnv {
    fn new() -> Self {
        ensure_panic_flush_hook();
        Self {
            env_id: NEXT_ENV_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            pages: HashMap::new(),
            pin_counts: HashMap::new(),
            runs: HashMap::new(),
            alloc_limit: None,
            max_ram_paddr_exclusive: None,
            msi_setspi_doorbell_paddr: None,
            observers: Observers::default(),
            regions: Vec::new(),
            irq_slots: [HashMap::new(), HashMap::new()],
            active_irq_slot: 0,
            boot_option_mode: b"enforced".to_vec(),
            deferred_work: Vec::new(),
            running_work: Vec::new(),
            work_has_own_thread: false,
            unmask_failures: 0,
            reject_low_polarity: false,
            now_ns: 0,
            deny_regions: Vec::new(),
            quarantine_warnings: Vec::new(),
            v3_translation_fault_logs: 0,
            test_hooks: Vec::new(),
        }
    }

    fn region_for(&self, vaddr: u64, width: u64) -> Option<(MmioRegion, u64)> {
        self.regions
            .iter()
            .find(|r| range_contains(r.vaddr_base, r.size, vaddr, width))
            .map(|r| (*r, vaddr - r.vaddr_base))
    }
}

/// An environment, and the scheduler of the threads which share it.
struct SharedEnv {
    state: Mutex<HostEnv>,
    sched: Sched,
}

// SAFETY: An environment holds raw pointers to pages and to hardware models, and test-hook
// closures. It is reached by the thread of the test which made it and by the threads that test
// starts with `run_concurrently`, of which one runs at a time; `state` serializes the rest.
// Non-`Send` test hooks (`add_test_hook`) are rejected inside `run_concurrently` and asserted
// absent on entry to `run_concurrently`, so any hook invoked or dropped on a worker thread was
// registered via `add_send_test_hook` (`FnOnce() + Send`).
unsafe impl Send for SharedEnv {}
// SAFETY: As above.
unsafe impl Sync for SharedEnv {}

std::thread_local! {
    static ENV: RefCell<Arc<SharedEnv>> = RefCell::new(Arc::new(SharedEnv {
        state: Mutex::new(HostEnv::new()),
        sched: Sched::new(),
    }));
    static IRQ_DEPTH: Cell<usize> = const { Cell::new(0) };
    static DEFERRED_WORK_DEPTH: Cell<usize> = const { Cell::new(0) };
    static SPINLOCKS_HELD: Cell<u32> = const { Cell::new(0) };
    // A store into hardware-visible memory, or a clean, has been made by this thread since its
    // last explicit memory barrier. Per thread, as a barrier is per CPU: one thread's store says
    // nothing about what another may publish.
    static UNBARRIERED_HW_STORE: Cell<bool> = const { Cell::new(false) };
    // Which of the threads of a `run_concurrently` this is, if it is one.
    static SCHED_SLOT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn with_env<R>(f: impl FnOnce(&mut HostEnv) -> R) -> R {
    ENV.with(|env| {
        let env = env.borrow();
        // A panic with the environment borrowed has been reported by whoever panicked.
        let mut state = env.state.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut state)
    })
}

fn page_layout() -> Layout {
    Layout::from_size_align(PAGE_SIZE_USIZE, PAGE_SIZE_USIZE).expect("page layout")
}

// ------------------------------------------------------------------
// Locks
// ------------------------------------------------------------------

/// What is under both of the driver's kinds of lock on the host.
///
/// It is a lock of our own, not the host's mutex, so that a thread of a [`run_concurrently`]
/// which cannot have it gives way to another through the scheduler: such a thread blocking in
/// the operating system would stop every thread, since it is the one whose turn it is.
pub struct HostRawLock {
    locked: AtomicBool,
}

impl HostRawLock {
    const fn new() -> Self {
        Self { locked: AtomicBool::new(false) }
    }

    fn try_lock(&self) -> bool {
        self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    fn addr(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    fn lock(&self) {
        if SCHED_SLOT.get().is_some() {
            schedule_point("lock", false);
            while !self.try_lock() {
                sched_block_on(self.addr());
            }
        } else {
            // Tests which drive a driver instance take turns (`with_driver` in the host tests),
            // so outside a `run_concurrently` a lock is as good as never contended.
            while !self.try_lock() {
                std::thread::yield_now();
            }
        }
    }

    /// # Safety
    ///
    /// The current thread must hold the lock.
    unsafe fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
        if SCHED_SLOT.get().is_some() && !std::thread::panicking() {
            sched_unblock(self.addr());
            schedule_point("unlock", false);
        }
    }
}

// SAFETY: `HostRawLock` is a 1-byte `AtomicBool` (non-zero-sized) whose address uniquely
// identifies the lock storage.
unsafe impl ksync::RawLock for HostRawLock {
    type DefaultPolicy = HostSpinLockPolicy;

    #[inline]
    unsafe fn init(
        _class_id: *const c_void,
    ) -> impl ksync::pin_init::PinInit<Self, core::convert::Infallible> {
        // SAFETY: The closure initializes `slot` and returns `Ok`.
        unsafe {
            ksync::pin_init::pin_init_from_closure(move |slot: *mut Self| {
                slot.write(Self::new());
                Ok(())
            })
        }
    }

    #[inline]
    fn as_mut_ptr(&self) -> *mut c_void {
        core::ptr::from_ref(self).cast_mut().cast()
    }
}

impl ksync::ConstRawLock for HostRawLock {
    const INIT: Self = Self::new();
}

/// How a [`HostSpinLock`] is acquired and released.
pub struct HostSpinLockPolicy;

// SAFETY: `acquire` and `reacquire` take the underlying `HostRawLock`, and it keeps every
// other thread out until `release` releases it.
unsafe impl ksync::LockPolicy<HostRawLock> for HostSpinLockPolicy {
    type AcquireArgs = ();
    type GuardState = ();

    #[inline]
    unsafe fn acquire(lock: &HostRawLock, _state: &mut Self::GuardState, _args: ()) {
        lock.lock();
        SPINLOCKS_HELD.with(|held| held.set(held.get() + 1));
    }

    #[inline]
    unsafe fn reacquire(lock: &HostRawLock, state: &mut Self::GuardState) {
        // SAFETY: The caller upholds the requirements of `acquire`.
        unsafe { Self::acquire(lock, state, ()) };
    }

    #[inline]
    unsafe fn release(lock: &HostRawLock, _state: &mut Self::GuardState) {
        SPINLOCKS_HELD.with(|held| {
            held.set(
                held.get()
                    .checked_sub(1)
                    .expect("HostSpinLock released with no spinlock counted as held"),
            );
        });
        // SAFETY: The caller guarantees the current thread holds the lock.
        unsafe { lock.unlock() };
    }
}

// SAFETY: `HostSpinLockPolicy` enforces exclusive mutual exclusion on `HostRawLock`.
unsafe impl ksync::ExclusiveLockPolicy<HostRawLock> for HostSpinLockPolicy {}

/// What the driver's spinlocks are on the host: a lock which keeps count of how many of them
/// the current thread holds.
///
/// In the kernel, allocating or freeing a page takes a mutex, which must not be done with a
/// spinlock held (interrupts are off and the thread cannot block); the kernel asserts on it.
/// A plain lock here would let a host test do exactly that without complaint.
pub type HostSpinLock =
    ksync::LockdepTracked<HostRawLock, HostSpinLockPolicy, { ksync::LOCK_FLAGS_IRQ_SAFE }>;

/// What the driver's mutexes are on the host.
///
/// Taking one with a spinlock held, or from an interrupt handler, is refused, as the kernel
/// refuses it.
#[repr(transparent)]
pub struct HostMutex(HostRawLock);

impl HostMutex {
    /// Lock validation flags (unused on host).
    pub const LOCK_FLAGS: ksync::LockFlags = 0;

    /// Returns an unlocked mutex. (`class_id` is what lock validation would use.)
    pub const fn const_init(_class_id: *const c_void) -> Self {
        Self(HostRawLock::new())
    }
}

/// How a [`HostMutex`] is acquired and released.
pub struct HostMutexPolicy;

// SAFETY: `acquire` and `reacquire` take the lock which `HostMutex` wraps, and it keeps every other
// thread out until `release` releases it.
unsafe impl ksync::LockPolicy<HostMutex> for HostMutexPolicy {
    type AcquireArgs = ();
    type GuardState = ();

    #[inline]
    unsafe fn acquire(lock: &HostMutex, _state: &mut Self::GuardState, _args: ()) {
        assert_no_spinlock_held("mutex taken");
        lock.0.lock();
    }

    #[inline]
    unsafe fn reacquire(lock: &HostMutex, state: &mut Self::GuardState) {
        // SAFETY: The caller upholds the requirements of `acquire`.
        unsafe { Self::acquire(lock, state, ()) };
    }

    #[inline]
    unsafe fn release(lock: &HostMutex, _state: &mut Self::GuardState) {
        // SAFETY: The caller guarantees the current thread holds the lock.
        unsafe { lock.0.unlock() };
    }
}

// SAFETY: `HostMutexPolicy` enforces exclusive mutual exclusion on `HostMutex`.
unsafe impl ksync::ExclusiveLockPolicy<HostMutex> for HostMutexPolicy {}

// SAFETY: `HostMutex` wraps a lock which is not zero-sized, and `as_mut_ptr` is `self`'s own
// address.
unsafe impl ksync::RawLock for HostMutex {
    type DefaultPolicy = HostMutexPolicy;

    #[inline]
    unsafe fn init(
        class_id: *const c_void,
    ) -> impl ksync::pin_init::PinInit<Self, core::convert::Infallible> {
        // SAFETY: The closure initializes `slot` and returns `Ok`.
        unsafe {
            ksync::pin_init::pin_init_from_closure(move |slot: *mut Self| {
                slot.write(Self::const_init(class_id));
                Ok(())
            })
        }
    }

    #[inline]
    fn as_mut_ptr(&self) -> *mut c_void {
        core::ptr::from_ref(self).cast_mut().cast()
    }
}

/// Returns how many [`HostSpinLock`]s the current thread holds.
pub fn spinlocks_held() -> u32 {
    SPINLOCKS_HELD.with(Cell::get)
}

fn assert_no_spinlock_held(what: &str) {
    let held = spinlocks_held();
    assert!(
        held == 0,
        "{what} with {held} spinlock(s) held (or at interrupt time): in the kernel this blocks or \
         takes a mutex, which must not be done there"
    );
}

// ------------------------------------------------------------------
// Physical memory
// ------------------------------------------------------------------

/// Allocates a page, writing its descriptor to `*out_page`.
///
/// # Safety
///
/// `out_page` must be null or properly aligned, non-aliasing, and valid for a write of
/// `*mut c_void`.
pub unsafe fn pmm_alloc_page(_alloc_flags: u32, out_page: *mut *mut c_void) -> i32 {
    if out_page.is_null() {
        return Status::INVALID_ARGS.into_raw();
    }
    assert_no_spinlock_held("page allocated");
    schedule_point("alloc", false);
    let limited = with_env(|env| match env.alloc_limit.as_mut() {
        Some(0) => true,
        Some(left) => {
            *left -= 1;
            false
        }
        None => false,
    });
    if limited {
        return Status::NO_MEMORY.into_raw();
    }

    // SAFETY: `page_layout()` has non-zero size `PAGE_SIZE_USIZE`.
    let (cpu, poc) = unsafe { (alloc(page_layout()), alloc(page_layout())) };
    assert!(!cpu.is_null() && !poc.is_null(), "host out of memory");
    // SAFETY: Both buffers were just allocated with `PAGE_SIZE_USIZE` bytes.
    unsafe {
        core::ptr::write_bytes(cpu, FRESH_PAGE_FILL, PAGE_SIZE_USIZE);
        core::ptr::write_bytes(poc, FRESH_PAGE_FILL, PAGE_SIZE_USIZE);
    }
    let pa = cpu.expose_provenance() as u64;
    let rec_ptr = std::boxed::Box::into_non_null(std::boxed::Box::new(PageRec {
        queue_node: UnsafeCell::new([core::ptr::null_mut(); 2]),
        cpu,
        poc,
        run_base: None,
    }));
    let observers = with_env(|env| {
        assert!(env.pages.insert(pa, rec_ptr).is_none(), "duplicate page paddr {pa:#x}");
        env.observers
    });
    // SAFETY: Checked non-null above; the caller guarantees `out_page` is aligned and writable.
    unsafe { *out_page = rec_ptr.as_ptr().cast() };
    if let Some(on_alloc) = observers.on_page_alloc {
        let _guard = UnbarrieredStoreGuard::save();
        // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
        // `on_alloc(ctx, pa)` is sound and does not unwind foreign exceptions.
        unsafe { on_alloc(observers.ctx, pa) };
    }
    ZX_OK
}

/// Returns a page to the allocator. It must be zero in both views: anything else means the
/// driver either left data behind or never cleaned its last stores to memory.
///
/// # Safety
///
/// `page` must be null or a live descriptor from [`pmm_alloc_page`] or [`paddr_to_vm_page`]
/// (including pages of a [`pmm_alloc_contiguous`] run) owned by the calling thread's environment,
/// not yet freed, with no concurrent access to the descriptor or its page views.
pub unsafe fn pmm_free_page(page: *mut c_void) {
    let Some(rec) = NonNull::new(page.cast::<PageRec>()) else {
        return;
    };
    assert_no_spinlock_held("page freed");
    schedule_point("free", false);
    // SAFETY: The caller guarantees `page` is a live descriptor with no concurrent access.
    let (pa, cpu, poc, run_base, queue_node) = unsafe {
        let cpu = page_rec_cpu(rec);
        let poc = page_rec_poc(rec);
        let run_base = page_rec_run_base(rec);
        let queue_node = page_rec_queue_node(rec);
        (cpu.addr() as u64, cpu, poc, run_base, queue_node)
    };
    // The kernel's allocator puts the page on a list of its own, which asserts that it is on
    // no other. A page freed while a driver list still links it leaves that list dangling.
    assert!(
        queue_node == [core::ptr::null_mut(); 2],
        "Page at paddr {pa:#x} freed while still linked into a list ({queue_node:?})"
    );
    for i in 0..PAGE_SIZE_USIZE {
        // SAFETY: Both buffers are `PAGE_SIZE_USIZE` bytes and live until deallocated below.
        let (c, p) = unsafe { (*cpu.add(i), *poc.add(i)) };
        assert!(
            c == 0,
            "Page at paddr {pa:#x} not zeroed in CPU cache view at offset {i:#x} (val={c:#x})"
        );
        assert!(
            p == 0,
            "Page at paddr {pa:#x} not cleaned/zeroed in PoC DRAM view at offset {i:#x} \
             (val={p:#x}) before PMM free"
        );
    }
    let observers = with_env(|env| env.observers);
    if let Some(on_free) = observers.on_page_free {
        let _guard = UnbarrieredStoreGuard::save();
        // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
        // `on_free(ctx, pa)` is sound, does not free `page`, and does not unwind foreign
        // exceptions. The page remains in `env.pages` during the callback.
        unsafe { on_free(observers.ctx, pa) };
    }
    let (removed, finished_run) = with_env(|env| {
        assert!(
            env.pages.get(&pa).is_some_and(|entry| *entry == rec),
            "free of a page at paddr {pa:#x} which is not allocated"
        );
        let removed = env.pages.remove(&pa).expect("checked present above");
        let finished_run = match run_base {
            None => None,
            Some(base) => {
                // The run's memory goes when its last page does.
                let run = env.runs.get_mut(&base).expect("page belongs to a live run");
                run.pages_left -= 1;
                if run.pages_left == 0 { env.runs.remove(&base) } else { None }
            }
        };
        (removed, finished_run)
    });
    // SAFETY: `removed` came from `Box::into_non_null` and was just removed from `env.pages`.
    unsafe { drop(std::boxed::Box::from_raw(removed.as_ptr())) };
    match run_base {
        None => {
            // SAFETY: Both buffers came from `alloc(page_layout())` and are no longer referenced.
            unsafe {
                dealloc(cpu, page_layout());
                dealloc(poc, page_layout());
            }
        }
        Some(_) => {
            if let Some(run) = finished_run {
                // SAFETY: Both blocks came from `alloc(run.layout)`, and no page of the run is
                // referenced any more.
                unsafe {
                    dealloc(run.cpu, run.layout);
                    dealloc(run.poc, run.layout);
                }
            }
        }
    }
}

/// Allocates `count` physically contiguous pages aligned to `1 << align_log2` bytes, returning
/// the physical address of the first. Each page is then an ordinary page: it has a descriptor,
/// and is freed on its own with [`pmm_free_page`].
pub fn pmm_alloc_contiguous(count: usize, align_log2: u8) -> Result<u64, Status> {
    if count == 0 || align_log2 as u32 >= usize::BITS - 1 {
        return Err(Status::INVALID_ARGS);
    }
    let size = count.checked_mul(PAGE_SIZE_USIZE).ok_or(Status::INVALID_ARGS)?;
    let align = PAGE_SIZE_USIZE.max(1usize << align_log2);
    let layout = Layout::from_size_align(size, align).map_err(|_| Status::INVALID_ARGS)?;
    assert_no_spinlock_held("pages allocated");
    schedule_point("alloc", false);
    let limited = with_env(|env| match env.alloc_limit.as_mut() {
        Some(left) if *left < count as u64 => true,
        Some(left) => {
            *left -= count as u64;
            false
        }
        None => false,
    });
    if limited {
        return Err(Status::NO_MEMORY);
    }
    // SAFETY: `count != 0` and `checked_mul` succeeded, so `layout.size() == size > 0`.
    let (cpu, poc) = unsafe { (alloc(layout), alloc(layout)) };
    assert!(!cpu.is_null() && !poc.is_null(), "host out of memory");
    // SAFETY: Both blocks were just allocated with `size` bytes.
    unsafe {
        core::ptr::write_bytes(cpu, FRESH_PAGE_FILL, size);
        core::ptr::write_bytes(poc, FRESH_PAGE_FILL, size);
    }
    let base = cpu.expose_provenance() as u64;
    let mut observers = with_env(|env| {
        assert!(env.runs.insert(base, Run { cpu, poc, layout, pages_left: count }).is_none());
        for i in 0..count {
            // SAFETY: `i * PAGE_SIZE_USIZE < size`, so both offsets are within their allocations.
            let (page_cpu, page_poc) =
                unsafe { (cpu.add(i * PAGE_SIZE_USIZE), poc.add(i * PAGE_SIZE_USIZE)) };
            let pa = page_cpu.expose_provenance() as u64;
            let rec_ptr = std::boxed::Box::into_non_null(std::boxed::Box::new(PageRec {
                queue_node: UnsafeCell::new([core::ptr::null_mut(); 2]),
                cpu: page_cpu,
                poc: page_poc,
                run_base: Some(base),
            }));
            assert!(env.pages.insert(pa, rec_ptr).is_none(), "duplicate page paddr {pa:#x}");
        }
        env.observers
    });
    let _guard = UnbarrieredStoreGuard::save();
    for i in 0..count {
        let Some(on_alloc) = observers.on_page_alloc else {
            break;
        };
        // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
        // `on_alloc(ctx, pa)` is sound and does not unwind foreign exceptions.
        unsafe {
            on_alloc(observers.ctx, base + (i * PAGE_SIZE_USIZE) as u64);
        }
        observers = with_env(|env| env.observers);
    }
    Ok(base)
}

/// Returns the descriptor of the allocated page at `pa`, or null.
pub fn paddr_to_vm_page(pa: u64) -> *mut c_void {
    with_env(|env| {
        env.pages.get(&pa).map_or(core::ptr::null_mut(), |rec| rec.as_ptr().cast::<c_void>())
    })
}

/// Returns the physical address of the page `page` describes.
///
/// # Safety
///
/// `page` must be a non-null, live descriptor from [`pmm_alloc_page`] or [`paddr_to_vm_page`]
/// (including pages of a [`pmm_alloc_contiguous`] run) owned by the calling thread's environment.
pub unsafe fn vm_page_paddr(page: *const c_void) -> u64 {
    debug_assert!(!page.is_null());
    // SAFETY: The caller guarantees `page` is a non-null live `PageRec` descriptor.
    let rec = unsafe { NonNull::new_unchecked(page.cast::<PageRec>().cast_mut()) };
    // SAFETY: `rec` points to a live, initialized `PageRec`.
    unsafe { page_rec_cpu(rec) }.expose_provenance() as u64
}

/// Converts a physical address to the address the CPU accesses it at (the identity).
#[inline]
pub fn paddr_to_physmap(pa: u64) -> usize {
    pa as usize
}

/// Converts an address the CPU accesses memory at back to a physical address (the identity).
#[inline]
pub fn physmap_to_paddr(vaddr: usize) -> u64 {
    vaddr as u64
}

/// Returns the number of pages currently allocated.
pub fn pmm_allocated_page_count() -> usize {
    with_env(|env| env.pages.len())
}

/// Makes the allocator fail once `limit` more pages have been allocated.
pub fn pmm_set_allocation_limit(limit: u64) {
    with_env(|env| env.alloc_limit = Some(limit));
}

/// Removes the allocation limit.
pub fn pmm_clear_allocation_limit() {
    with_env(|env| env.alloc_limit = None);
}

/// Returns how many more pages may be allocated, if a limit is set.
pub fn pmm_get_allocation_limit() -> Option<u64> {
    with_env(|env| env.alloc_limit)
}

/// Returns the configured exclusive upper bound of system PMM RAM physical addresses (`0` when
/// unset).
pub fn max_ram_paddr_exclusive() -> u64 {
    with_env(|env| env.max_ram_paddr_exclusive.unwrap_or(0))
}

/// Sets or clears the simulated exclusive upper bound of system PMM RAM physical addresses.
pub fn set_max_ram_paddr_exclusive(limit: Option<u64>) {
    with_env(|env| env.max_ram_paddr_exclusive = limit);
}

/// Returns the simulated 32-bit SPI set-pending MSI doorbell physical address (`GICD_SETSPI_NSR`),
/// or `None` when the simulated interrupt controller does not support message-based SPIs.
pub fn msi_setspi_doorbell_paddr() -> Option<u64> {
    with_env(|env| env.msi_setspi_doorbell_paddr)
}

/// Sets or clears the simulated 32-bit SPI set-pending MSI doorbell physical address.
pub fn set_msi_setspi_doorbell_paddr(paddr: Option<u64>) {
    with_env(|env| env.msi_setspi_doorbell_paddr = paddr);
}

/// Resets the calling thread's environment to its initial state between test runs.
///
/// If a failing test leaked pages, their descriptors remain in `pages` so any dangling driver
/// state cannot use-after-free them and the next `run()` still catches the non-empty PMM.
pub fn reset() {
    assert!(SCHED_SLOT.get().is_none(), "host_env::reset called inside run_concurrently");
    SPINLOCKS_HELD.set(0);
    UNBARRIERED_HW_STORE.set(false);
    let hooks = with_env(|env| {
        let pages = core::mem::take(&mut env.pages);
        let runs = core::mem::take(&mut env.runs);
        let pin_counts = core::mem::take(&mut env.pin_counts);
        let hooks = core::mem::take(&mut env.test_hooks);
        *env = HostEnv::new();
        if !pages.is_empty() {
            env.pages = pages;
            env.runs = runs;
            env.pin_counts = pin_counts;
        }
        hooks
    });
    drop(hooks);
}

fn read_view(pa: u64, poc: bool) -> Option<u64> {
    let offset = (pa & PAGE_MASK) as usize;
    if !offset.is_multiple_of(8) {
        return None;
    }
    with_env(|env| {
        let rec = *env.pages.get(&(pa & !PAGE_MASK))?;
        // SAFETY: `rec` is a live `PageRec` in `env.pages`.
        let base = unsafe { if poc { page_rec_poc(rec) } else { page_rec_cpu(rec) } };
        // SAFETY: `offset` is 8-aligned and below `PAGE_SIZE_USIZE`, so the read is within the
        // buffer.
        Some(unsafe { base.add(offset).cast::<u64>().read_volatile() })
    })
}

/// Reads a 64-bit word as it is in memory (what SMMU hardware would read), or `None` if `pa` is
/// not in an allocated page.
pub fn pmm_read_poc_dram64(pa: u64) -> Option<u64> {
    read_view(pa, true)
}

/// Reads an entire 4 KiB page (512 64-bit words) as it is in memory (what SMMU hardware would
/// read), or `None` if `page_pa` is not page-aligned or is not an allocated page.
pub fn pmm_read_poc_dram_page(page_pa: u64) -> Option<[u64; PAGE_SIZE_USIZE / 8]> {
    if (page_pa & PAGE_MASK) != 0 {
        return None;
    }
    with_env(|env| {
        let rec = *env.pages.get(&page_pa)?;
        let mut buf = [0u64; PAGE_SIZE_USIZE / 8];
        // SAFETY: `rec` is a live `PageRec`, `poc` points to a live, page-aligned
        // `PAGE_SIZE_USIZE`-byte allocation in `env` whose entire `PAGE_SIZE_USIZE` bytes were
        // initialized at allocation (so every aligned 8-byte slot is a valid `u64`), `env`'s lock
        // is held for the entire copy (serializing all `poc` writes), and `buf` is a disjoint
        // `[u64; 512]` of equal byte length.
        unsafe {
            core::ptr::copy_nonoverlapping(
                page_rec_poc(rec).cast::<u64>(),
                buf.as_mut_ptr(),
                PAGE_SIZE_USIZE / 8,
            );
        }
        Some(buf)
    })
}

/// Compares the CPU's view of the allocated page at `page_pa` with memory, and returns the offset
/// and the two values (CPU's, memory's) of the first 64-bit word which differs: a store which was
/// never cleaned, or one a device made which the CPU has not picked up. `None` if the views
/// agree or the page is not allocated.
pub fn pmm_first_view_mismatch(page_pa: u64) -> Option<(usize, u64, u64)> {
    with_env(|env| {
        let rec = *env.pages.get(&page_pa)?;
        // SAFETY: `rec` is a live `PageRec`, and both views of an allocated page are
        // `PAGE_SIZE_USIZE` bytes, page aligned.
        let (cpu, poc) = unsafe {
            (
                core::slice::from_raw_parts(page_rec_cpu(rec).cast::<u64>(), PAGE_SIZE_USIZE / 8),
                core::slice::from_raw_parts(page_rec_poc(rec).cast::<u64>(), PAGE_SIZE_USIZE / 8),
            )
        };
        if cpu == poc {
            return None;
        }
        let word = cpu.iter().zip(poc).position(|(c, p)| c != p)?;
        Some((word * 8, cpu[word], poc[word]))
    })
}

/// Reads a 64-bit word as the CPU sees it, or `None` if `pa` is not in an allocated page.
pub fn pmm_read_cpu_cache64(pa: u64) -> Option<u64> {
    read_view(pa, false)
}

/// Writes a 64-bit word into the `host_env` PoC DRAM view only, as a device (not the CPU) would.
/// The CPU does not see it until its view of the range is invalidated. Returns `false` if `pa` is
/// not 8-byte aligned or not in an allocated page.
pub fn pmm_write_poc_dram64(pa: u64, val: u64) -> bool {
    let offset = (pa & PAGE_MASK) as usize;
    if !offset.is_multiple_of(8) {
        return false;
    }
    with_env(|env| match env.pages.get(&(pa & !PAGE_MASK)) {
        Some(&rec) => {
            // SAFETY: `rec` is a live `PageRec`, and `offset` is 8-aligned and below
            // `PAGE_SIZE_USIZE`, so the write is in the buffer.
            unsafe { page_rec_poc(rec).add(offset).cast::<u64>().write_volatile(val) };
            true
        }
        None => false,
    })
}

/// Cache-line granularity modeled by [`invalidate_dcache_range`], matching arm64 `dc ivac` on a
/// 64-byte data cache line (`CTR_EL0.DminLine`).
const HOST_DCACHE_LINE_SIZE: usize = 64;

/// Replaces the `HOST_DCACHE_LINE_SIZE`-aligned span covering `[start, start + len)` of the CPU
/// view with what is in memory, as an arm64 `dc ivac` loop does. Any uncleaned store by the CPU
/// sharing an invalidated cache line is lost.
pub fn invalidate_dcache_range(start: usize, len: usize) {
    if len == 0 {
        return;
    }
    let page_pa = (start as u64) & !PAGE_MASK;
    let offset = start & (PAGE_SIZE_USIZE - 1);
    assert!(
        len <= PAGE_SIZE_USIZE - offset,
        "invalidate_dcache_range({start:#x}, {len:#x}) crosses page boundary"
    );
    let line_start = offset & !(HOST_DCACHE_LINE_SIZE - 1);
    let line_end = (offset + len).next_multiple_of(HOST_DCACHE_LINE_SIZE);
    debug_assert!(line_end <= PAGE_SIZE_USIZE);
    with_env(|env| {
        let rec = *env.pages.get(&page_pa).unwrap_or_else(|| {
            panic!("invalidate_dcache_range on unallocated page paddr {page_pa:#x}")
        });
        // SAFETY: `rec` is a live `PageRec` in `env.pages`, and `PAGE_SIZE_USIZE` is a multiple of
        // `HOST_DCACHE_LINE_SIZE`, so `[line_start, line_end)` is within both disjoint
        // `PAGE_SIZE_USIZE`-byte buffers.
        unsafe {
            core::ptr::copy_nonoverlapping(
                page_rec_poc(rec).add(line_start),
                page_rec_cpu(rec).add(line_start),
                line_end - line_start,
            );
        }
    });
}

/// Copies `[start, start + len)` of the CPU view to memory, as a data cache clean does.
///
/// Intentionally does not round out to `HOST_DCACHE_LINE_SIZE` (64-byte) cache lines: cleaning
/// only the requested byte range is stricter and catches a driver relying on a neighbor's clean.
pub fn clean_dcache_range(start: usize, len: usize) {
    if len == 0 {
        return;
    }
    schedule_point("clean", false);
    set_unbarriered_hw_store(true);
    let page_pa = (start as u64) & !PAGE_MASK;
    let offset = start & (PAGE_SIZE_USIZE - 1);
    assert!(
        len <= PAGE_SIZE_USIZE - offset,
        "clean_dcache_range({start:#x}, {len:#x}) crosses page boundary"
    );
    let observers = with_env(|env| {
        let rec = *env
            .pages
            .get(&page_pa)
            .unwrap_or_else(|| panic!("clean_dcache_range on unallocated page paddr {page_pa:#x}"));
        // SAFETY: `rec` is a live `PageRec` in `env.pages`, and `[offset, offset + len)` is
        // within both disjoint `PAGE_SIZE_USIZE`-byte buffers.
        unsafe {
            core::ptr::copy_nonoverlapping(
                page_rec_cpu(rec).add(offset),
                page_rec_poc(rec).add(offset),
                len,
            );
        }
        env.observers
    });
    if let Some(on_clean) = observers.on_cache_clean {
        let _guard = UnbarrieredStoreGuard::save();
        // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
        // `on_clean(ctx, ...)` is sound and does not unwind foreign exceptions.
        unsafe {
            on_clean(observers.ctx, page_pa, offset, len);
        }
    }
}

/// Returns the unique identifier of the calling thread's active [`HostEnv`].
pub(crate) fn current_env_id() -> u64 {
    with_env(|env| env.env_id)
}

/// Reports that `new_val` is about to be stored into the 64-bit slot at `slot_vaddr` (either a
/// translation-table descriptor or an SMMUv3 structure/command-queue doubleword), which currently
/// holds `old_val`.
pub fn on_pte_write(slot_vaddr: usize, old_val: u64, new_val: u64, level: u32) {
    let slot_pa = slot_vaddr as u64;
    assert!(slot_pa.is_multiple_of(8), "on_pte_write slot {slot_pa:#x} is not 8-byte aligned");
    let table_pa = slot_pa & !PAGE_MASK;
    let index = ((slot_pa & PAGE_MASK) / 8) as u32;
    schedule_point("store", false);
    let observers = with_env(|env| {
        assert!(
            env.pages.contains_key(&table_pa),
            "Hardware-visible write on unallocated page paddr {table_pa:#x} (level {level:#x})"
        );
        UNBARRIERED_HW_STORE.set(true);
        env.observers
    });
    let Some(on_write) = observers.on_write else {
        return;
    };
    let _guard = UnbarrieredStoreGuard::save();
    // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
    // `on_write(ctx, ...)` is sound and does not unwind foreign exceptions.
    unsafe {
        on_write(observers.ctx, table_pa, index, old_val, new_val, level);
    }
}

/// Reports that `len` bytes of 64-bit slots at `table_vaddr` are about to be zero-filled.
/// Observers see it as a clear of every non-zero slot, at [`PTE_LEVEL_UNKNOWN`].
///
/// # Safety
///
/// `[table_vaddr, table_vaddr + len)` must be an 8-byte-aligned run of initialized 64-bit slots
/// within one live allocated page owned by the calling thread's environment, with no concurrent
/// conflicting writes.
pub unsafe fn on_table_zero(table_vaddr: usize, len: usize) {
    let table_pa = (table_vaddr as u64) & !PAGE_MASK;
    let offset = table_vaddr & (PAGE_SIZE_USIZE - 1);
    assert!(
        offset.is_multiple_of(8) && len.is_multiple_of(8) && len <= PAGE_SIZE_USIZE - offset,
        "on_table_zero({table_vaddr:#x}, {len:#x}) is not a run of descriptors within one page"
    );
    schedule_point("zero", false);
    let (cpu, mut observers) = with_env(|env| {
        let rec = *env
            .pages
            .get(&table_pa)
            .unwrap_or_else(|| panic!("Zero-fill of unallocated page table paddr {table_pa:#x}"));
        UNBARRIERED_HW_STORE.set(true);
        // SAFETY: `rec` is a live `PageRec` in `env.pages`.
        (unsafe { page_rec_cpu(rec) }, env.observers)
    });
    if observers.on_write.is_none() {
        return;
    }
    let _guard = UnbarrieredStoreGuard::save();
    // SAFETY: `offset < PAGE_SIZE_USIZE`, 8-byte aligned, and within the `PAGE_SIZE_USIZE`-byte
    // CPU view allocation.
    let slots = unsafe { cpu.add(offset) }.cast::<u64>();
    for i in 0..len / 8 {
        let Some(on_write) = observers.on_write else {
            break;
        };
        // SAFETY: `offset + i * 8 + 8 <= PAGE_SIZE_USIZE`, and `on_write` is prohibited from
        // freeing the reported page.
        let old_val = unsafe { slots.add(i).read_volatile() };
        if old_val != 0 {
            // SAFETY: Registered together with `ctx` by `register_pmm_observers`, which guarantees
            // `on_write(ctx, ...)` is sound, does not free the reported page, and does not unwind
            // foreign exceptions.
            unsafe {
                on_write(
                    observers.ctx,
                    table_pa,
                    (offset / 8 + i) as u32,
                    old_val,
                    0,
                    PTE_LEVEL_UNKNOWN,
                );
            }
            observers = with_env(|env| env.observers);
        }
    }
}

/// Installs the observers of physical memory, replacing any already installed.
///
/// # Safety
///
/// - Each provided callback must be sound to invoke with `ctx` until
///   [`unregister_pmm_observers`], a subsequent [`register_pmm_observers`], or [`reset`] clears
///   or replaces it.
/// - Callbacks must not unwind foreign (e.g., C++) exceptions across the `extern "C"` boundary.
/// - `on_page_free` and `on_write` must not free the reported page.
pub unsafe fn register_pmm_observers(
    ctx: *mut c_void,
    on_write: Option<WriteObserver>,
    on_cache_clean: Option<CacheCleanObserver>,
    on_page_free: Option<PageObserver>,
    on_page_alloc: Option<PageObserver>,
) {
    with_env(|env| {
        env.observers = Observers {
            ctx,
            on_write,
            on_cache_clean,
            on_page_free,
            on_page_alloc,
            on_page_unpinned: None,
            on_table_cache: None,
        };
    });
}

/// Adds, to the observers registered by [`register_pmm_observers`], one which is told when the
/// last pin of a page of a test VMO is released: from then on the page is the PMM's to hand to
/// anyone, exactly as a freed page is.
///
/// # Safety
///
/// As for [`register_pmm_observers`], with whose `ctx` the callback is called.
pub unsafe fn set_unpin_observer(on_page_unpinned: Option<PageObserver>) {
    with_env(|env| env.observers.on_page_unpinned = on_page_unpinned);
}

/// Adds, to the observers registered by [`register_pmm_observers`], one which is told what the
/// driver's translation table page caches do. See `SmmuEnv::observe_table_cache`.
///
/// # Safety
///
/// [`register_pmm_observers`] must already be active, and `on_table_cache` must be sound to invoke
/// with its registered `ctx` pointer whenever a table cache event occurs until
/// [`unregister_pmm_observers`] or a subsequent `set_table_cache_observer(None)` clears it.
pub unsafe fn set_table_cache_observer(on_table_cache: Option<TableCacheObserver>) {
    with_env(|env| env.observers.on_table_cache = on_table_cache);
}

/// Reports a translation table page cache event to the observer, if there is one.
pub fn on_table_cache_event(code: u32, page_pa: u64, cache: usize) {
    let observers = with_env(|env| env.observers);
    if let Some(on_table_cache) = observers.on_table_cache {
        let _guard = UnbarrieredStoreGuard::save();
        // SAFETY: `on_table_cache` was registered via `set_table_cache_observer` while
        // `register_pmm_observers` was active, `observers.ctx` was registered with it, and
        // `with_env`'s lock has been released.
        unsafe {
            on_table_cache(observers.ctx, code, page_pa, cache);
        }
    }
}

/// Removes the observers of physical memory.
pub fn unregister_pmm_observers() {
    with_env(|env| env.observers = Observers::default());
}

/// Removes the observers of physical memory if they were registered with `ctx`.
pub fn unregister_pmm_observers_for_ctx(ctx: *const c_void) {
    with_env(|env| {
        if env.observers.ctx.cast_const() == ctx {
            env.observers = Observers::default();
        }
    });
}

// ------------------------------------------------------------------
// Register frames
// ------------------------------------------------------------------

/// Routes accesses to the register frame of `mmio_size` bytes at physical address
/// `mmio_phys_base` to the given handler, replacing any handler already there.
///
/// # Safety
///
/// - Each provided callback must be sound to invoke with `ctx` until
///   [`unregister_mmio_handler`], a subsequent [`register_mmio_handler`] for `mmio_phys_base`,
///   or [`reset`] clears or replaces it.
/// - Callbacks must not unwind foreign (e.g., C++) exceptions across the `extern "C"` boundary.
pub unsafe fn register_mmio_handler(
    mmio_phys_base: u64,
    mmio_size: u64,
    ctx: *mut c_void,
    read32: Option<MmioRead32>,
    write32: Option<MmioWrite32>,
    read64: Option<MmioRead64>,
    write64: Option<MmioWrite64>,
) {
    let vaddr_base =
        mmio_phys_base.checked_add(MMIO_VADDR_OFFSET).expect("MMIO virtual address base overflow");
    assert!(mmio_phys_base.checked_add(mmio_size).is_some(), "MMIO physical range overflow");
    assert!(vaddr_base.checked_add(mmio_size).is_some(), "MMIO virtual range overflow");
    with_env(|env| {
        env.regions.retain(|r| r.paddr_base != mmio_phys_base);
        env.regions.push(MmioRegion {
            paddr_base: mmio_phys_base,
            vaddr_base,
            size: mmio_size,
            ctx,
            read32,
            write32,
            read64,
            write64,
        });
    });
}

/// Stops routing accesses to the register frame at `mmio_phys_base`.
pub fn unregister_mmio_handler(mmio_phys_base: u64) {
    with_env(|env| env.regions.retain(|r| r.paddr_base != mmio_phys_base));
}

/// Stops routing accesses to the register frame at `mmio_phys_base` only if it is still owned by
/// `ctx`, preventing a dropped model from unregistering a replacement model's frame at the same
/// base address.
pub fn unregister_mmio_handler_for_ctx(mmio_phys_base: u64, ctx: *mut c_void) {
    with_env(|env| env.regions.retain(|r| !(r.paddr_base == mmio_phys_base && r.ctx == ctx)));
}

/// Returns `true` if the half-open range `[addr, addr + len)` is non-empty, does not wrap, and
/// lies entirely within `[range_base, range_base + range_len)` without wrapping.
fn range_contains(range_base: u64, range_len: u64, addr: u64, len: u64) -> bool {
    if len == 0 || addr < range_base {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let Some(range_end) = range_base.checked_add(range_len) else {
        return false;
    };
    end <= range_end
}

/// Returns the virtual address of peripheral physical address `paddr`, or `0` if no register
/// frame covers it.
pub fn periph_paddr_to_vaddr(paddr: u64) -> usize {
    periph_paddr_range_to_vaddr(paddr, 1)
}

/// Returns the virtual base address of peripheral physical range `[paddr, paddr + len)`, or `0`
/// if `len == 0`, `paddr + len` wraps, or no single register frame covers the entire range.
pub fn periph_paddr_range_to_vaddr(paddr: u64, len: usize) -> usize {
    let len = len as u64;
    with_env(|env| {
        env.regions
            .iter()
            .find(|r| {
                r.vaddr_base.checked_add(r.size).is_some()
                    && range_contains(r.paddr_base, r.size, paddr, len)
            })
            .map_or(0, |r| (r.vaddr_base + (paddr - r.paddr_base)) as usize)
    })
}

/// Returns the physical address of peripheral virtual address `vaddr`, or `0` if no register
/// frame covers it.
pub fn periph_vaddr_to_paddr(vaddr: usize) -> u64 {
    let vaddr = vaddr as u64;
    with_env(|env| {
        env.regions
            .iter()
            .find(|r| range_contains(r.vaddr_base, r.size, vaddr, 1))
            .map_or(0, |r| r.paddr_base + (vaddr - r.vaddr_base))
    })
}

/// Reads the 32-bit register at `base + offset`.
///
/// # Safety
///
/// If no registered frame covers `base + offset`, that address must be 4-byte aligned,
/// initialized, non-aliasing, and valid for a volatile `u32` read with exposed provenance.
pub unsafe fn mmio_read32(base: usize, offset: u32) -> u32 {
    let vaddr = (base as u64).checked_add(offset as u64).expect("MMIO address overflow");
    let was_registered = at_mmio_test_point(vaddr, false);
    schedule_point("read", false);
    match with_env(|env| env.region_for(vaddr, 4)) {
        Some((r, off)) => r.read32.map_or(0, |f| {
            let _guard = UnbarrieredStoreGuard::save();
            // SAFETY: Registered together with `ctx` by `register_mmio_handler`, which guarantees
            // `f(ctx, off)` is sound and does not unwind foreign exceptions.
            unsafe { f(r.ctx, off) }
        }),
        None => {
            assert!(
                !was_registered,
                "MMIO handler for {vaddr:#x} was unregistered by a test hook during mmio_read32"
            );
            // SAFETY: No registered frame covers `vaddr`; the caller guarantees `vaddr` is a
            // 4-byte-aligned, initialized address valid for a volatile `u32` read with exposed
            // provenance.
            unsafe { core::ptr::with_exposed_provenance::<u32>(vaddr as usize).read_volatile() }
        }
    }
}

/// Writes the 32-bit register at `base + offset`.
///
/// # Safety
///
/// If no registered frame covers `base + offset`, that address must be 4-byte aligned,
/// non-aliasing, and valid for a volatile `u32` write with exposed provenance.
pub unsafe fn mmio_write32(base: usize, offset: u32, val: u32) {
    let vaddr = (base as u64).checked_add(offset as u64).expect("MMIO address overflow");
    let was_registered = at_mmio_test_point(vaddr, true);
    schedule_point("write", false);
    match with_env(|env| env.region_for(vaddr, 4)) {
        Some((r, off)) => {
            if let Some(f) = r.write32 {
                let _guard = UnbarrieredStoreGuard::save();
                // SAFETY: Registered together with `ctx` by `register_mmio_handler`, which
                // guarantees `f(ctx, off, val)` is sound and does not unwind foreign exceptions.
                unsafe { f(r.ctx, off, val) };
            }
        }
        None => {
            assert!(
                !was_registered,
                "MMIO handler for {vaddr:#x} was unregistered by a test hook during mmio_write32"
            );
            // SAFETY: No registered frame covers `vaddr`; the caller guarantees `vaddr` is a
            // 4-byte-aligned address valid for a volatile `u32` write with exposed provenance.
            unsafe {
                core::ptr::with_exposed_provenance_mut::<u32>(vaddr as usize).write_volatile(val);
            }
        }
    }
}

/// Reads the 64-bit register at `base + offset`.
///
/// # Safety
///
/// If no registered frame covers `base + offset`, that address must be 8-byte aligned,
/// initialized, non-aliasing, and valid for a volatile `u64` read with exposed provenance.
pub unsafe fn mmio_read64(base: usize, offset: u32) -> u64 {
    let vaddr = (base as u64).checked_add(offset as u64).expect("MMIO address overflow");
    let was_registered = at_mmio_test_point(vaddr, false);
    schedule_point("read", false);
    match with_env(|env| env.region_for(vaddr, 8)) {
        Some((r, off)) => r.read64.map_or(0, |f| {
            let _guard = UnbarrieredStoreGuard::save();
            // SAFETY: Registered together with `ctx` by `register_mmio_handler`, which guarantees
            // `f(ctx, off)` is sound and does not unwind foreign exceptions.
            unsafe { f(r.ctx, off) }
        }),
        None => {
            assert!(
                !was_registered,
                "MMIO handler for {vaddr:#x} was unregistered by a test hook during mmio_read64"
            );
            // SAFETY: No registered frame covers `vaddr`; the caller guarantees `vaddr` is an
            // 8-byte-aligned, initialized address valid for a volatile `u64` read with exposed
            // provenance.
            unsafe { core::ptr::with_exposed_provenance::<u64>(vaddr as usize).read_volatile() }
        }
    }
}

/// Writes the 64-bit register at `base + offset`.
///
/// # Safety
///
/// If no registered frame covers `base + offset`, that address must be 8-byte aligned,
/// non-aliasing, and valid for a volatile `u64` write with exposed provenance.
pub unsafe fn mmio_write64(base: usize, offset: u32, val: u64) {
    let vaddr = (base as u64).checked_add(offset as u64).expect("MMIO address overflow");
    let was_registered = at_mmio_test_point(vaddr, true);
    schedule_point("write", false);
    match with_env(|env| env.region_for(vaddr, 8)) {
        Some((r, off)) => {
            if let Some(f) = r.write64 {
                let _guard = UnbarrieredStoreGuard::save();
                // SAFETY: Registered together with `ctx` by `register_mmio_handler`, which
                // guarantees `f(ctx, off, val)` is sound and does not unwind foreign exceptions.
                unsafe { f(r.ctx, off, val) };
            }
        }
        None => {
            assert!(
                !was_registered,
                "MMIO handler for {vaddr:#x} was unregistered by a test hook during mmio_write64"
            );
            // SAFETY: No registered frame covers `vaddr`; the caller guarantees `vaddr` is an
            // 8-byte-aligned address valid for a volatile `u64` write with exposed provenance.
            unsafe {
                core::ptr::with_exposed_provenance_mut::<u64>(vaddr as usize).write_volatile(val);
            }
        }
    }
}

// ------------------------------------------------------------------
// Interrupts
// ------------------------------------------------------------------

fn with_irq<R>(vector: u32, f: impl FnOnce(&mut IrqState) -> R) -> R {
    with_env(|env| {
        let slot = env.active_irq_slot;
        f(env.irq_slots[slot].entry(vector).or_default())
    })
}

/// Records the trigger mode and polarity of `vector`, unless
/// [`interrupt_mock_reject_low_polarity`] says to refuse them.
pub fn configure_interrupt(vector: u32, trigger_mode: u32, polarity: u32) -> i32 {
    if polarity != super::constants::InterruptPolarity::High as u32
        && with_env(|env| env.reject_low_polarity)
    {
        return Status::NOT_SUPPORTED.into_raw();
    }
    with_irq(vector, |irq| {
        irq.trigger_mode = trigger_mode;
        irq.polarity = polarity;
        irq.configured = true;
    });
    ZX_OK
}

/// Masks `vector`.
pub fn mask_interrupt(vector: u32) -> i32 {
    schedule_point("mask", false);
    with_irq(vector, |irq| irq.masked = true);
    ZX_OK
}

/// Unmasks `vector`, unless [`interrupt_mock_fail_unmasks`] says that this call fails.
pub fn unmask_interrupt(vector: u32) -> i32 {
    schedule_point("unmask", false);
    let fail = with_env(|env| {
        let fail = env.unmask_failures != 0;
        env.unmask_failures = env.unmask_failures.saturating_sub(1);
        fail
    });
    if fail {
        return Status::NOT_SUPPORTED.into_raw();
    }
    with_irq(vector, |irq| irq.masked = false);
    ZX_OK
}

/// Makes [`configure_interrupt`] refuse a polarity other than high with
/// `Status::NOT_SUPPORTED`, as Zircon's GICv3 driver does, or stops it doing so.
pub fn interrupt_mock_reject_low_polarity(reject: bool) {
    with_env(|env| env.reject_low_polarity = reject);
}

/// Makes the next `count` calls to [`unmask_interrupt`] fail with `Status::NOT_SUPPORTED`,
/// leaving their vector masked.
pub fn interrupt_mock_fail_unmasks(count: u32) {
    with_env(|env| env.unmask_failures = count);
}

/// Installs `handler(cookie)` for `vector` in the active IRQ slot, or removes the handler if
/// `handler` is `None`.
///
/// If a handler is already installed for `vector` and `handler` is `Some(_)`, returns
/// `Status::ALREADY_BOUND` and leaves the existing handler and cookie untouched (matching
/// `register_int_handler_common` in the kernel). The mock does not model permanent handlers.
///
/// # Safety
///
/// - If `handler` is `Some(f)`, `f(cookie)` must be sound to invoke whenever `vector` is
///   triggered in the currently active IRQ slot until [`unregister_int_handler`], a replacement
///   [`register_int_handler`], [`interrupt_mock_reset`], or [`reset`] clears it.
/// - `f` must not unwind foreign (e.g., C++) exceptions across the `extern "C"` boundary.
pub unsafe fn register_int_handler(
    vector: u32,
    cookie: *mut c_void,
    handler: Option<unsafe extern "C" fn(*mut c_void)>,
) -> i32 {
    with_irq(vector, |irq| {
        if handler.is_some() && irq.handler.is_some() {
            return Status::ALREADY_BOUND.into_raw();
        }
        irq.cookie = if handler.is_some() { cookie } else { core::ptr::null_mut() };
        irq.handler = handler;
        ZX_OK
    })
}

/// Removes the handler of `vector`.
///
/// If `vector` is not registered in the currently selected IRQ slot, falls back to clearing it in
/// any other slot. This cross-slot fallback only resolves unique vectors; callers sharing vector
/// numbers across slots must select their slot with [`interrupt_mock_select_slot`] before
/// unregistering.
pub fn unregister_int_handler(vector: u32) -> i32 {
    with_env(|env| {
        let active = env.active_irq_slot;
        let cleared_active = env.irq_slots[active].get_mut(&vector).is_some_and(|irq| {
            let had = irq.handler.is_some();
            irq.cookie = core::ptr::null_mut();
            irq.handler = None;
            had
        });
        if !cleared_active {
            for (slot_idx, slot) in env.irq_slots.iter_mut().enumerate() {
                if slot_idx != active
                    && let Some(irq) = slot.get_mut(&vector)
                {
                    irq.cookie = core::ptr::null_mut();
                    irq.handler = None;
                }
            }
        }
    });
    ZX_OK
}

/// Selects which interrupt table the functions above act on.
pub fn interrupt_mock_select_slot(slot: u32) {
    assert!((slot as usize) < NUM_IRQ_SLOTS, "IRQ slot {slot} out of range");
    with_env(|env| {
        env.active_irq_slot = slot as usize;
    });
}

/// Empties the selected interrupt table.
pub fn interrupt_mock_reset() {
    with_env(|env| {
        let slot = env.active_irq_slot;
        env.irq_slots[slot].clear();
    });
}

/// Returns `(trigger_mode, polarity)` if `vector` has been configured in the active IRQ slot,
/// or `None` otherwise.
pub fn interrupt_mock_config(vector: u32) -> Option<(u32, u32)> {
    with_env(|env| {
        env.irq_slots[env.active_irq_slot]
            .get(&vector)
            .filter(|irq| irq.configured)
            .map(|irq| (irq.trigger_mode, irq.polarity))
    })
}

/// Returns whether `vector` is masked. A vector nothing has touched is.
pub fn interrupt_mock_is_masked(vector: u32) -> bool {
    with_env(|env| env.irq_slots[env.active_irq_slot].get(&vector).is_none_or(|irq| irq.masked))
}

/// Returns whether a handler is currently registered on `vector` (regardless of mask state).
pub fn interrupt_mock_has_handler(vector: u32) -> bool {
    with_env(|env| {
        env.irq_slots[env.active_irq_slot].get(&vector).is_some_and(|irq| irq.handler.is_some())
    })
}

/// RAII guard marking the current thread as running at interrupt time for the duration of an
/// interrupt handler call, decrementing `SPINLOCKS_HELD` even if the handler panics.
struct AtInterruptTime;

impl AtInterruptTime {
    fn new() -> Self {
        SPINLOCKS_HELD.with(|held| held.set(held.get() + 1));
        Self
    }
}

impl Drop for AtInterruptTime {
    fn drop(&mut self) {
        SPINLOCKS_HELD.with(|held| {
            held.set(
                held.get()
                    .checked_sub(1)
                    .expect("AtInterruptTime dropped with no spinlock counted as held"),
            );
        });
    }
}

fn dispatch_irq_handler(vector: u32, ignore_mask: bool) -> bool {
    let handler = with_env(|env| {
        env.irq_slots[env.active_irq_slot]
            .get(&vector)
            .filter(|irq| ignore_mask || !irq.masked)
            .and_then(|irq| irq.handler.map(|h| (h, irq.cookie)))
    });
    match handler {
        Some((handler, cookie)) => {
            IRQ_DEPTH.set(IRQ_DEPTH.get() + 1);
            let _depth = zr::defer(|| IRQ_DEPTH.set(IRQ_DEPTH.get().saturating_sub(1)));
            // A handler runs at interrupt time, where the page allocator may no more be called
            // than under a spinlock. Count it as one for as long as the handler runs, and isolate
            // its barrier tracking from the interrupted context.
            let _irq_guard = AtInterruptTime::new();
            let _unbarriered_guard = UnbarrieredStoreGuard::save();
            // SAFETY: Registered together with `cookie` by `register_int_handler`, which
            // guarantees `handler(cookie)` is sound and does not unwind foreign exceptions.
            unsafe { handler(cookie) };
            true
        }
        None => false,
    }
}

/// Calls the interrupt handler of `vector` regardless of whether `vector` is masked, without
/// draining deferred work, returning whether a handler was registered.
pub(crate) fn interrupt_mock_force_trigger_handler(vector: u32) -> bool {
    dispatch_irq_handler(vector, true)
}

/// Calls the handler of `vector` when `vector` is unmasked, returning whether a handler ran.
pub fn interrupt_mock_trigger(vector: u32) -> bool {
    let ran = interrupt_mock_trigger_handler(vector);
    if ran {
        // What the handler handed to a thread runs once the outermost IRQ handler (and any
        // currently running deferred worker turn) has returned.
        if IRQ_DEPTH.get() == 0 && DEFERRED_WORK_DEPTH.get() == 0 {
            run_deferred_work();
        }
    }
    ran
}

/// As [`interrupt_mock_trigger`], but what the handler hands to a thread is left queued, for
/// [`run_deferred_work`]: the interrupt has been taken, and the thread which deals with it has
/// not run yet.
pub fn interrupt_mock_trigger_handler(vector: u32) -> bool {
    dispatch_irq_handler(vector, false)
}

// ------------------------------------------------------------------
// Pinned VMOs
// ------------------------------------------------------------------
//
// `SmmuPinnedVmo` owns `Option<Box<HostPinnedVmo>>` directly on the host. The raw 3-word FFI
// helpers below remain for standalone `host_env` self-tests.

fn vmo_slot(storage: *mut c_void) -> *mut *mut HostPinnedVmo {
    storage.cast()
}

/// # Safety
///
/// `storage` must be non-null, pointer-aligned, and point to 3 pointer-sized words of
/// provenance-preserving storage initialized by [`vmo_create`] (or zeroed/reset) that remains
/// valid and unmutated for `'a`.
unsafe fn vmo_ref<'a>(storage: *const c_void) -> Option<&'a HostPinnedVmo> {
    // SAFETY: The caller guarantees `storage` is pointer-aligned, initialized with either null
    // or a live `Box::into_raw` `HostPinnedVmo` pointer, and valid for `'a`.
    unsafe { (*storage.cast::<*const HostPinnedVmo>()).as_ref() }
}

// Returns the physical addresses of the pages a pin holds: those of `[offset, offset + size)`
// which the VMO has.
fn vmo_pinned_pages(vmo: &HostPinnedVmo) -> Vec<u64> {
    let first = (vmo.offset as usize) / PAGE_SIZE_USIZE;
    let count = (vmo.size as usize).div_ceil(PAGE_SIZE_USIZE);
    (first..first.saturating_add(count))
        .filter_map(|i| match &vmo.pages {
            VmoPages::Contiguous { base_pa, num_pages } => {
                (i < *num_pages).then(|| base_pa + (i * PAGE_SIZE_USIZE) as u64)
            }
            VmoPages::Discontiguous(pages) => pages.get(i).copied(),
        })
        .collect()
}

/// # Safety
///
/// `out_pinned_vmo` must be a non-null, pointer-aligned, non-aliasing pointer writable for 3
/// pointer-sized words of provenance-preserving storage (e.g., `[*mut c_void; 3]` or
/// 8-byte-aligned `[MaybeUninit<u8>; 24]`, not `[usize; 3]` or `[u8; 24]`).
unsafe fn vmo_create(pages: VmoPages, pin_offset: u64, pin_size: u64, out_pinned_vmo: *mut c_void) {
    debug_assert!(!out_pinned_vmo.is_null());
    let vmo = std::boxed::Box::new(HostPinnedVmo::new(pages, pin_offset, pin_size));
    // SAFETY: The caller guarantees `out_pinned_vmo` is 3 pointer-aligned, writable words of
    // provenance-preserving storage.
    unsafe {
        core::ptr::write_bytes(out_pinned_vmo.cast::<*mut c_void>(), 0, 3);
        *vmo_slot(out_pinned_vmo) = std::boxed::Box::into_raw(vmo);
    }
}

/// Constructs, in the storage at `out_pinned_vmo`, a pin of `[pin_offset, pin_offset +
/// pin_size)` of a VMO backed by `total_pages` contiguous pages at `base_pa`.
///
/// # Safety
///
/// `out_pinned_vmo` must be a non-null, pointer-aligned, non-aliasing pointer to 3 pointer-sized
/// words of uninitialized provenance-preserving storage (e.g., `[*mut c_void; 3]` or
/// 8-byte-aligned `[MaybeUninit<u8>; 24]`, not `[usize; 3]` or `[u8; 24]`).
pub unsafe fn create_contiguous_pinned_vmo(
    base_pa: u64,
    total_pages: usize,
    pin_offset: u64,
    pin_size: u64,
    out_pinned_vmo: *mut c_void,
) {
    // SAFETY: The caller guarantees `out_pinned_vmo` is 3 pointer-aligned, writable words of
    // provenance-preserving storage.
    unsafe {
        vmo_create(
            VmoPages::Contiguous { base_pa, num_pages: total_pages },
            pin_offset,
            pin_size,
            out_pinned_vmo,
        );
    }
}

/// Constructs, in the storage at `out_pinned_vmo`, a pin of `[pin_offset, pin_offset +
/// pin_size)` of a VMO backed by the `num_pages` pages listed at `page_paddrs`.
///
/// # Safety
///
/// - `out_pinned_vmo` must be a non-null, pointer-aligned, non-aliasing pointer to 3
///   pointer-sized words of uninitialized provenance-preserving storage (e.g., `[*mut c_void; 3]`
///   or 8-byte-aligned `[MaybeUninit<u8>; 24]`, not `[usize; 3]` or `[u8; 24]`).
/// - If `page_paddrs` is non-null and `num_pages > 0`, `page_paddrs` must be 8-byte aligned and
///   valid for reading `num_pages` initialized `u64` values within one allocation
///   (`num_pages * size_of::<u64>() <= isize::MAX`).
pub unsafe fn create_discontiguous_pinned_vmo(
    page_paddrs: *const u64,
    num_pages: usize,
    pin_offset: u64,
    pin_size: u64,
    out_pinned_vmo: *mut c_void,
) {
    let pages = if page_paddrs.is_null() || num_pages == 0 {
        Vec::new()
    } else {
        // SAFETY: Checked non-null and non-zero above; the caller guarantees `page_paddrs` is
        // 8-byte aligned and valid for `num_pages` initialized `u64` reads within one allocation.
        unsafe { core::slice::from_raw_parts(page_paddrs, num_pages) }.to_vec()
    };
    // SAFETY: The caller guarantees `out_pinned_vmo` is 3 pointer-aligned, writable words of
    // provenance-preserving storage.
    unsafe { vmo_create(VmoPages::Discontiguous(pages), pin_offset, pin_size, out_pinned_vmo) };
}

/// Returns the offset of the pin within its VMO (`0` if empty).
///
/// # Safety
///
/// `pinned_vmo` must be non-null, pointer-aligned, and point to initialized provenance-preserving
/// pinned-VMO storage with no concurrent mutable access.
pub unsafe fn pinned_vmo_offset(pinned_vmo: *const c_void) -> u64 {
    // SAFETY: The caller guarantees `pinned_vmo` is pointer-aligned, initialized, and valid for
    // the duration of this call.
    unsafe { vmo_ref(pinned_vmo) }.map_or(0, |vmo| vmo.offset)
}

/// Returns the size of the pin in bytes (`0` if empty).
///
/// # Safety
///
/// `pinned_vmo` must be non-null, pointer-aligned, and point to initialized provenance-preserving
/// pinned-VMO storage with no concurrent mutable access.
pub unsafe fn pinned_vmo_size(pinned_vmo: *const c_void) -> u64 {
    // SAFETY: The caller guarantees `pinned_vmo` is pointer-aligned, initialized, and valid for
    // the duration of this call.
    unsafe { vmo_ref(pinned_vmo) }.map_or(0, |vmo| vmo.size)
}

/// Looks up the physical address of `[offset, offset + size)` of the VMO, which must be
/// physically contiguous.
///
/// # Safety
///
/// - `pinned_vmo` must be null or pointer-aligned and point to initialized provenance-preserving
///   pinned-VMO storage with no concurrent mutable access.
/// - `out_paddr` must be null or 8-byte aligned, non-aliasing, and valid for a `u64` write.
pub unsafe fn pinned_vmo_lookup_contiguous(
    pinned_vmo: *const c_void,
    offset: u64,
    size: usize,
    out_paddr: *mut u64,
) -> i32 {
    assert_no_spinlock_held("pinned VMO queried");
    if pinned_vmo.is_null() || out_paddr.is_null() {
        return Status::INVALID_ARGS.into_raw();
    }
    // SAFETY: Checked non-null above; the caller guarantees `pinned_vmo` is pointer-aligned,
    // initialized, and valid for the duration of this call.
    let Some(vmo) = (unsafe { vmo_ref(pinned_vmo) }) else {
        return Status::INVALID_ARGS.into_raw();
    };
    let paddr = match vmo.lookup_contiguous(offset, size as u64) {
        Ok(pa) => pa,
        Err(status) => return status.into_raw(),
    };
    // SAFETY: Checked non-null above; the caller guarantees `out_paddr` is aligned and writable.
    unsafe { *out_paddr = paddr };
    ZX_OK
}

/// Empties the pin in place.
///
/// # Safety
///
/// `pinned_vmo` must be null or pointer-aligned, non-aliasing, and point to initialized
/// provenance-preserving pinned-VMO storage.
pub unsafe fn pinned_vmo_reset(pinned_vmo: *mut c_void) {
    if pinned_vmo.is_null() {
        return;
    }
    // SAFETY: Checked non-null above; the caller guarantees `pinned_vmo` is pointer-aligned,
    // initialized, and exclusively accessible. Any non-null slot came from `Box::into_raw`.
    unsafe {
        let slot = vmo_slot(pinned_vmo);
        if !(*slot).is_null() {
            let ptr = core::ptr::replace(slot, core::ptr::null_mut());
            drop(std::boxed::Box::from_raw(ptr));
        }
    }
}

// ------------------------------------------------------------------
// The rest
// ------------------------------------------------------------------

/// Maximum non-NUL length of `kernel.arm64.smmu-mode` in Zircon (`SmallString = std::array<char, 160>`
/// with a trailing NUL terminator).
const MAX_BOOT_OPTION_MODE_LEN: usize = 159;

/// Copies the `kernel.arm64.smmu-mode` boot option into `out_buf`, returning its length.
///
/// # Safety
///
/// If `out_buf` is non-null and `out_cap > 0`, `out_buf` must be non-aliasing and valid for
/// writing `out_cap` bytes within one allocation (`out_cap <= isize::MAX`).
pub unsafe fn get_boot_option_mode(out_buf: *mut u8, out_cap: usize) -> usize {
    if out_buf.is_null() || out_cap == 0 {
        return 0;
    }
    with_env(|env| {
        let len = env.boot_option_mode.len().min(out_cap);
        // SAFETY: `len <= out_cap`, `out_buf` is non-null and valid for `out_cap` non-overlapping
        // writes, and `env.boot_option_mode` is valid for `len` reads.
        unsafe { core::ptr::copy_nonoverlapping(env.boot_option_mode.as_ptr(), out_buf, len) };
        len
    })
}

/// Sets the `kernel.arm64.smmu-mode` boot option. As in the kernel (`SmallString =
/// std::array<char, 160>` with a trailing NUL), it holds at most [`MAX_BOOT_OPTION_MODE_LEN`]
/// (159) non-NUL bytes.
///
/// # Safety
///
/// If `mode_ptr` is non-null and `mode_len > 0`, `mode_ptr` must be valid for reading all
/// `mode_len` initialized bytes (not only up to the first NUL) within one allocation
/// (`mode_len <= isize::MAX`).
pub unsafe fn set_boot_option_mode(mode_ptr: *const u8, mode_len: usize) {
    let mode = if mode_ptr.is_null() || mode_len == 0 {
        Vec::new()
    } else {
        // SAFETY: Checked non-null and non-zero above; the caller guarantees all `mode_len` bytes
        // are initialized and readable within one allocation.
        let bytes = unsafe { core::slice::from_raw_parts(mode_ptr, mode_len) };
        let end =
            bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len()).min(MAX_BOOT_OPTION_MODE_LEN);
        bytes[..end].to_vec()
    };
    with_env(|env| env.boot_option_mode = mode);
}

/// Records a region the driver asked to have denied to user mode.
pub fn root_resource_filter_add_deny_region(base: u64, size: usize, kind: u32) {
    with_env(|env| env.deny_regions.push((base, size, kind)));
}

/// Returns how many regions the driver has asked to have denied to user mode.
pub fn root_resource_filter_deny_region_count() -> usize {
    with_env(|env| env.deny_regions.len())
}

/// Records a quarantine warning the driver logged.
pub fn record_quarantine_warning(warning: QuarantineWarning) {
    assert_no_spinlock_held("quarantine warning logged");
    with_env(|env| env.quarantine_warnings.push(warning));
}

/// Returns the quarantine warnings logged since the last call, oldest first.
pub fn take_quarantine_warnings() -> Vec<QuarantineWarning> {
    with_env(|env| core::mem::take(&mut env.quarantine_warnings))
}

/// Records that `SmmuV3Bti` logged a hardware translation fault.
pub fn record_v3_translation_fault_log() {
    assert_no_spinlock_held("translation fault logged");
    with_env(|env| env.v3_translation_fault_logs = env.v3_translation_fault_logs.saturating_add(1));
}

/// Returns and clears the count of SMMUv3 hardware translation faults logged since the last call.
pub fn take_v3_translation_fault_logs() -> u32 {
    with_env(|env| core::mem::take(&mut env.v3_translation_fault_logs))
}

fn set_unbarriered_hw_store(val: bool) {
    UNBARRIERED_HW_STORE.set(val);
}

/// Saves and restores [`unbarriered_hw_store`] across observer and MMIO callbacks so nested
/// simulator or hook activity cannot perturb the outer driver code's barrier tracking, while
/// leaving the outer value readable to the callback on entry.
struct UnbarrieredStoreGuard(bool);

impl UnbarrieredStoreGuard {
    #[inline]
    fn save() -> Self {
        Self(unbarriered_hw_store())
    }
}

impl Drop for UnbarrieredStoreGuard {
    #[inline]
    fn drop(&mut self) {
        set_unbarriered_hw_store(self.0);
    }
}

/// An explicit memory barrier (`dsb sy` in the kernel): every store and clean made so far is
/// complete before anything after it.
///
/// The barrier which ends an arm64 cache clean is deliberately not counted here. The driver
/// keeps an explicit barrier before each register write which lets the hardware read memory, so
/// that the order does not depend on how the clean is implemented, and this is what lets a
/// hardware model hold it to that.
pub fn device_memory_barrier() {
    set_unbarriered_hw_store(false);
}

/// Returns `true` if a store into hardware-visible memory, or a clean, has been made since the
/// last [`device_memory_barrier`].
pub fn unbarriered_hw_store() -> bool {
    UNBARRIERED_HW_STORE.get()
}

/// Panics if a spinlock is held or an interrupt handler is running.
pub(crate) fn assert_may_block(what: &str) {
    assert_no_spinlock_held(what);
}

/// Panics if a spinlock is held or an interrupt handler is running, enforcing a documented
/// thread-context contract (e.g. `SmmuWaitEvent::signal` / `unsignal`).
pub(crate) fn assert_thread_context(what: &str) {
    let held = spinlocks_held();
    assert!(
        held == 0,
        "{what} with {held} spinlock(s) held (or at interrupt time): violates documented \
         thread-context contract"
    );
}

/// Queues `func(arg)` for `worker_id` to be run in thread context by [`run_deferred_work`]. Work
/// already queued for the same `worker_id` is not queued again.
///
/// # Safety
///
/// - `func(arg)` must be sound to invoke whenever [`run_one_deferred_work`],
///   [`run_deferred_work`], [`run_deferred_work_as_worker`], or [`interrupt_mock_trigger`]
///   executes it unless cancelled first via [`cancel_deferred_work`] or cleared by [`reset`].
/// - `func` must not unwind foreign (e.g., C++) exceptions across the `extern "C"` boundary.
pub(crate) unsafe fn defer_work(
    worker_id: usize,
    func: unsafe extern "C" fn(*const c_void),
    arg: *const c_void,
) {
    with_env(|env| {
        if !env.deferred_work.iter().any(|e| e.0 == worker_id) {
            env.deferred_work.push((worker_id, func, arg));
        }
    });
}

/// Drops any queued work for `worker_id` and waits until any active turn of `worker_id` on
/// another thread has finished.
pub(crate) fn cancel_deferred_work(worker_id: usize) {
    assert_no_spinlock_held("worker stopped");
    loop {
        let running = with_env(|env| {
            env.deferred_work.retain(|e| e.0 != worker_id);
            env.running_work.contains(&worker_id)
        });
        if !running {
            break;
        }
        if in_concurrent_run() {
            sched_wait_for_other("worker_stop");
        } else {
            panic!(
                "cancel_deferred_work({worker_id}) called while worker {worker_id} is running on \
                 the same thread"
            );
        }
    }
}

/// Has queued work wait for a call to [`run_deferred_work_as_worker`], or stops that. For a
/// test in which the driver's worker is a thread beside the one which takes its interrupts.
pub fn set_work_has_own_thread(own_thread: bool) {
    with_env(|env| env.work_has_own_thread = own_thread);
}

fn run_one_deferred_work_as_worker() -> bool {
    if DEFERRED_WORK_DEPTH.get() > 0 {
        return false;
    }
    assert_no_spinlock_held("deferred work run");
    let next = with_env(|env| {
        let at = env.deferred_work.iter().position(|w| !env.running_work.contains(&w.0))?;
        let work = env.deferred_work.remove(at);
        env.running_work.push(work.0);
        Some(work)
    });
    if let Some((worker_id, func, arg)) = next {
        DEFERRED_WORK_DEPTH.set(DEFERRED_WORK_DEPTH.get() + 1);
        let _depth = zr::defer(|| {
            DEFERRED_WORK_DEPTH.set(DEFERRED_WORK_DEPTH.get().saturating_sub(1));
        });
        let _guard = UnbarrieredStoreGuard::save();
        // SAFETY: Registered together with `arg` by `defer_work`, which guarantees `func(arg)`
        // is sound and does not unwind foreign exceptions, and not cancelled beforehand.
        unsafe { func(arg) };
        with_env(|env| env.running_work.retain(|running| *running != worker_id));
        true
    } else {
        false
    }
}

/// Runs a single queued work item without draining items queued during or after that turn,
/// returning `true` if one ran. Does nothing while [`set_work_has_own_thread`] is active or a
/// deferred worker turn is already active on this thread.
pub(crate) fn run_one_deferred_work() -> bool {
    assert_no_spinlock_held("deferred work run");
    if with_env(|env| env.work_has_own_thread) { false } else { run_one_deferred_work_as_worker() }
}

/// Runs queued work until there is none, including any it queues itself.
///
/// Does nothing while a test has a thread of its own for this
/// ([`set_work_has_own_thread`]).
pub fn run_deferred_work() {
    if !with_env(|env| env.work_has_own_thread) {
        run_deferred_work_as_worker();
    }
}

/// As [`run_deferred_work`], whatever [`set_work_has_own_thread`] says. Work whose worker is
/// already running on another thread is left queued: that thread runs it again when it is done.
pub fn run_deferred_work_as_worker() {
    assert_no_spinlock_held("deferred work run");
    while run_one_deferred_work_as_worker() {}
}

/// Reads the monotonic clock, which advances by [`HOST_CLOCK_READ_STEP_NS`] each time it is read.
pub(crate) fn monotonic_ns() -> i64 {
    with_env(|env| {
        env.now_ns += HOST_CLOCK_READ_STEP_NS;
        env.now_ns
    })
}

/// Returns a stable per-thread pseudo-CPU number for host tests (distinct across concurrent host
/// threads, identical on same-thread re-entry).
pub(crate) fn curr_cpu_num() -> u32 {
    static NEXT_HOST_CPU: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    std::thread_local! {
        static HOST_CPU_ID: u32 = NEXT_HOST_CPU.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    HOST_CPU_ID.with(|&id| id)
}

/// Moves the monotonic clock forward by a non-negative `ns`, for a test of something which waits.
pub(crate) fn advance_clock(ns: i64) {
    assert!(ns >= 0, "advance_clock requires non-negative ns ({ns})");
    with_env(|env| env.now_ns += ns);
}

/// Stands in for giving up a time slice: [`HOST_YIELD_STEP_NS`] passes.
pub(crate) fn yield_thread() {
    assert_no_spinlock_held("thread yielded");
    schedule_point("yield", true);
    with_env(|env| env.now_ns += HOST_YIELD_STEP_NS);
}

/// Stands in for a bounded poll backoff sleep: yields to the concurrent scheduler if active and
/// advances the monotonic clock by `delay_ns`.
pub(crate) fn poll_backoff(delay_ns: i64) {
    assert_no_spinlock_held("poll backoff");
    assert!(delay_ns > 0, "poll_backoff requires positive delay_ns ({delay_ns})");
    schedule_point("poll_backoff", true);
    with_env(|env| env.now_ns += delay_ns);
}

// ------------------------------------------------------------------
// Threads
// ------------------------------------------------------------------
//
// A test can have several threads use the driver at once: [`run_concurrently`]. They are real
// threads which share the test's environment, but only one of them runs at any moment, and a
// scheduler seeded by the test chooses which, at each *schedule point*: wherever the driver
// enters this environment (a register access, a store to hardware-visible memory, a clean, a
// page allocated or freed, an interrupt line masked or unmasked, a named test point), wherever
// it takes or releases a lock, and wherever it sleeps or yields. So a seed is a schedule, and a
// failure can be run again. (On the same build: change the driver, a model or a test and the
// schedule points move, and the seed is a different schedule.)
//
// What this cannot show is anything finer than a schedule point. Two threads which use the same
// memory under no lock, with no schedule point between one's read and its write, are never
// interleaved there.
//
// A thread which waits for a lock another holds gives way through the scheduler, which is how
// a deadlock is seen: no thread can run. That, and a panic on one of the threads, end the test
// run, with the seed: the other threads are stopped in the middle of the driver and cannot be
// unwound.

/// The most threads a [`run_concurrently`] can have.
pub const MAX_CONCURRENT_THREADS: usize = 8;

/// How many of the latest schedule points are kept for the report of a failure.
const SCHED_TRACE_LEN: usize = 48;

/// How many schedule points one run may pass. A thread which waits for something which never
/// happens passes them for ever.
const SCHED_POINT_LIMIT: u64 = 50_000_000;

#[derive(Clone, Copy)]
struct SchedThread {
    // The lock this thread cannot have, by address, until whoever holds it lets go.
    waiting_for: Option<usize>,
    finished: bool,
}

struct SchedState {
    seed: u64,
    rng: u64,
    // A thread carries on past an ordinary schedule point unless one in this many says not.
    switch_odds: u64,
    threads: Vec<SchedThread>,
    // The thread whose turn it is.
    current: usize,
    points: u64,
    switches: u64,
    trace: VecDeque<(usize, &'static str)>,
}

struct Sched {
    state: Mutex<SchedState>,
    turn: [Condvar; MAX_CONCURRENT_THREADS],
    all_finished: Condvar,
}

impl Sched {
    fn new() -> Self {
        Self {
            state: Mutex::new(SchedState {
                seed: 0,
                rng: 0,
                switch_odds: 1,
                threads: Vec::new(),
                current: 0,
                points: 0,
                switches: 0,
                trace: VecDeque::new(),
            }),
            turn: [const { Condvar::new() }; MAX_CONCURRENT_THREADS],
            all_finished: Condvar::new(),
        }
    }
}

impl SchedState {
    // SplitMix64.
    fn next_random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    // One of the threads which could run now, other than `me`, chosen at random.
    fn another_runnable(&mut self, me: usize) -> Option<usize> {
        let runnable = |(i, t): (usize, &SchedThread)| {
            (i != me && !t.finished && t.waiting_for.is_none()).then_some(i)
        };
        let count = self.threads.iter().enumerate().filter_map(runnable).count();
        if count == 0 {
            return None;
        }
        let nth = (self.next_random() % count as u64) as usize;
        self.threads.iter().enumerate().filter_map(runnable).nth(nth)
    }

    fn note(&mut self, thread: usize, what: &'static str) {
        if self.trace.len() == SCHED_TRACE_LEN {
            self.trace.pop_front();
        }
        self.trace.push_back((thread, what));
    }

    fn report(&self, why: &str) -> std::string::String {
        use core::fmt::Write;
        let mut out = std::string::String::new();
        let _ = writeln!(
            out,
            "host_env: {why}\n  in a run of {} threads with schedule seed {:#x}, after {} schedule \
             points and {} switches",
            self.threads.len(),
            self.seed,
            self.points,
            self.switches
        );
        for (i, t) in self.threads.iter().enumerate() {
            let state = match (t.finished, t.waiting_for) {
                (true, _) => std::string::String::from("finished"),
                (false, Some(lock)) => std::format!("waiting for the lock at {lock:#x}"),
                (false, None) if i == self.current => std::string::String::from("running"),
                (false, None) => std::string::String::from("runnable"),
            };
            let _ = writeln!(out, "  thread {i}: {state}");
        }
        let _ = write!(out, "  latest schedule points (thread:what):");
        for (thread, what) in &self.trace {
            let _ = write!(out, " {thread}:{what}");
        }
        out
    }
}

// Ends the test run. Written past the test harness's capture of output, which is lost when
// the process ends this way.
fn sched_fatal(report: &str) -> ! {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "\n{report}\nEnding the test run.");
    std::process::abort();
}

fn with_sched<R>(f: impl FnOnce(&Sched) -> R) -> R {
    ENV.with(|env| f(&env.borrow().sched))
}

fn sched_lock(sched: &Sched) -> std::sync::MutexGuard<'_, SchedState> {
    sched.state.lock().unwrap_or_else(PoisonError::into_inner)
}

// Gives the turn to `next` and waits for it to come back to `me`.
fn sched_switch<'a>(
    sched: &'a Sched,
    mut state: std::sync::MutexGuard<'a, SchedState>,
    me: usize,
    next: usize,
) {
    state.current = next;
    state.switches += 1;
    sched.turn[next].notify_one();
    while state.current != me {
        state = sched.turn[me].wait(state).unwrap_or_else(PoisonError::into_inner);
    }
}

/// A schedule point: if this is one of the threads of a [`run_concurrently`], another of them
/// may run from here until its own next schedule point chooses this one again. With
/// `give_way`, another does run if any can: for a thread which is waiting for something only
/// another thread will do.
pub(crate) fn schedule_point(what: &'static str, give_way: bool) {
    if std::thread::panicking() {
        return;
    }
    let Some(me) = SCHED_SLOT.get() else {
        return;
    };
    with_sched(|sched| {
        let mut state = sched_lock(sched);
        state.points += 1;
        state.note(me, what);
        if state.points > SCHED_POINT_LIMIT {
            sched_fatal(&state.report(
                "livelock: the threads have passed more schedule points than any test needs",
            ));
        }
        if !give_way && !state.next_random().is_multiple_of(state.switch_odds) {
            return;
        }
        if let Some(next) = state.another_runnable(me) {
            sched_switch(sched, state, me, next);
        }
    });
}

/// Yields to another runnable thread in a [`run_concurrently`] run, aborting immediately if no
/// other thread is runnable (deadlock).
pub(crate) fn sched_wait_for_other(what: &'static str) {
    let Some(me) = SCHED_SLOT.get() else {
        return;
    };
    if std::thread::panicking() {
        with_sched(|sched| {
            let state = sched_lock(sched);
            sched_fatal(
                &state.report(&std::format!("thread {me} waited at {what} while unwinding")),
            );
        });
    }
    with_sched(|sched| {
        let mut state = sched_lock(sched);
        state.points += 1;
        state.note(me, what);
        if state.points > SCHED_POINT_LIMIT {
            sched_fatal(&state.report(
                "livelock: the threads have passed more schedule points than any test needs",
            ));
        }
        let Some(next) = state.another_runnable(me) else {
            sched_fatal(&state.report(&std::format!(
                "deadlock: thread {me} is waiting at {what} with no other runnable thread"
            )));
        };
        sched_switch(sched, state, me, next);
    });
}

// The current thread cannot have the lock at `lock`: another runs until the lock is released
// and this thread is chosen again.
fn sched_block_on(lock: usize) {
    let me = SCHED_SLOT.get().expect("a thread of a concurrent run");
    if std::thread::panicking() {
        with_sched(|sched| {
            let state = sched_lock(sched);
            sched_fatal(
                &state
                    .report(&std::format!("thread {me} blocked on lock {lock:#x} while unwinding")),
            );
        });
    }
    with_sched(|sched| {
        let mut state = sched_lock(sched);
        state.points += 1;
        state.note(me, "blocked");
        state.threads[me].waiting_for = Some(lock);
        let Some(next) = state.another_runnable(me) else {
            sched_fatal(&state.report("deadlock: every thread is waiting for a lock"));
        };
        sched_switch(sched, state, me, next);
    });
}

// The lock at `lock` has been released: whoever was waiting for it can try again.
fn sched_unblock(lock: usize) {
    with_sched(|sched| {
        for thread in &mut sched_lock(sched).threads {
            if thread.waiting_for == Some(lock) {
                thread.waiting_for = None;
            }
        }
    });
}

/// What a [`run_concurrently`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConcurrentRun {
    /// How many schedule points its threads passed.
    pub points: u64,
    /// At how many of them the turn went to another thread.
    pub switches: u64,
}

/// Runs `bodies`, each on a thread of its own, in this thread's environment, one at a time, in
/// an order chosen by `seed` (see "Threads" above), and returns when all have returned.
///
/// A body which panics, or a deadlock, ends the test run.
pub fn run_concurrently(
    seed: u64,
    bodies: Vec<std::boxed::Box<dyn FnOnce() + Send + '_>>,
) -> ConcurrentRun {
    assert!(SCHED_SLOT.get().is_none(), "run_concurrently from inside one");
    assert!(bodies.len() <= MAX_CONCURRENT_THREADS, "too many threads");
    assert_no_spinlock_held("threads started");
    assert!(
        with_env(|env| env.test_hooks.iter().all(|h| h.is_send)),
        "non-Send test hooks cannot be pending on entry to run_concurrently; use add_send_test_hook"
    );
    if bodies.is_empty() {
        return ConcurrentRun { points: 0, switches: 0 };
    }
    let env = ENV.with(|env| env.borrow().clone());
    {
        let mut state = sched_lock(&env.sched);
        state.seed = seed;
        state.rng = seed;
        // Some runs switch at nearly every point and some hardly at all: a thread which is
        // rarely interrupted gets far into an operation before another starts, and one which
        // is always interrupted never does.
        state.switch_odds = [1, 2, 4, 8, 32, 128][(state.next_random() % 6) as usize];
        state.threads = std::vec![SchedThread { waiting_for: None, finished: false }; bodies.len()];
        state.points = 0;
        state.switches = 0;
        state.trace.clear();
        // Nobody's turn until every thread is waiting for it.
        state.current = usize::MAX;
    }
    std::thread::scope(|scope| {
        for (me, body) in bodies.into_iter().enumerate() {
            let env = env.clone();
            scope.spawn(move || {
                ENV.with(|mine| *mine.borrow_mut() = env.clone());
                SCHED_SLOT.set(Some(me));
                {
                    let mut state = sched_lock(&env.sched);
                    while state.current != me {
                        state =
                            env.sched.turn[me].wait(state).unwrap_or_else(PoisonError::into_inner);
                    }
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
                let mut state = sched_lock(&env.sched);
                if let Err(panic) = result {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|s| std::string::String::from(*s))
                        .or_else(|| panic.downcast_ref::<std::string::String>().cloned())
                        .unwrap_or_default();
                    sched_fatal(&state.report(&std::format!("thread {me} panicked: {message}")));
                }
                let leaked_spinlocks = SPINLOCKS_HELD.get();
                if leaked_spinlocks != 0 {
                    sched_fatal(&state.report(&std::format!(
                        "thread {me} finished while holding {leaked_spinlocks} spinlock(s)"
                    )));
                }
                state.threads[me].finished = true;
                state.note(me, "finished");
                if state.threads.iter().all(|t| t.finished) {
                    env.sched.all_finished.notify_one();
                } else if let Some(next) = state.another_runnable(me) {
                    state.current = next;
                    state.switches += 1;
                    env.sched.turn[next].notify_one();
                } else {
                    sched_fatal(&state.report(
                        "deadlock: a thread finished holding a lock the others are waiting for",
                    ));
                }
            });
        }
        let mut state = sched_lock(&env.sched);
        let first = (state.next_random() % state.threads.len() as u64) as usize;
        state.current = first;
        env.sched.turn[first].notify_one();
        while !state.threads.iter().all(|t| t.finished) {
            state = env.sched.all_finished.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    });
    let state = sched_lock(&env.sched);
    ConcurrentRun { points: state.points, switches: state.switches }
}

/// Returns a number for the current thread which no other thread of the same
/// [`run_concurrently`] has, and which is zero outside one. For a hardware model which has to
/// tell what one thread is in the middle of from what another is.
pub fn concurrent_thread_id() -> usize {
    SCHED_SLOT.get().map_or(0, |slot| slot + 1)
}

/// Returns whether the current thread is one of the threads of a [`run_concurrently`].
pub fn in_concurrent_run() -> bool {
    SCHED_SLOT.get().is_some()
}

// ------------------------------------------------------------------
// Test hooks
// ------------------------------------------------------------------
//
// The tests have one thread. What another thread, or another CPU's interrupt handler, would do
// in the middle of a driver operation is tested by having it done at a chosen point inside the
// operation, on the same thread: a test names a point and gives a closure, and the closure runs
// when the driver next reaches the point.
//
// Two things such a closure cannot do, both because there is only one thread. It cannot take a
// lock which the operation it interrupts holds at that point, and it cannot wait for something
// which only that operation will do. Either would never return, so a watchdog ends the test
// run with a message instead (`TEST_HOOK_TIMEOUT`). The first of the two is also a fact
// about the driver: that interleaving cannot happen.

/// A place inside a driver operation at which a test can have something run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestPoint {
    /// A call to `SmmuEnv::test_point` with this name.
    Named(&'static str),
    /// Just before the register at this physical address is read (`write: false`) or written.
    Mmio { paddr: u64, write: bool },
    /// The driver putting its thread to sleep, which is how it waits for another thread.
    Sleep,
}

struct TestHook {
    point: TestPoint,
    /// How many times the point is to be passed before the hook runs.
    skip: u32,
    /// For the watchdog's message.
    what: &'static str,
    /// Whether `action` was registered as `Send` (safe to invoke or drop on worker threads).
    is_send: bool,
    action: std::boxed::Box<dyn FnOnce()>,
}

/// How long a test hook may run before it is taken to be stuck.
const TEST_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Has `action` run the next time the driver reaches `point`, or the time after `skip` such
/// times. It runs once. Several given for the same time run in the order they were given.
/// `what` describes it, for the message if it never returns.
///
/// Only for single-threaded tests (`!in_concurrent_run()`); use [`add_send_test_hook`] for hooks
/// that may fire inside [`run_concurrently`].
pub fn add_test_hook(
    point: TestPoint,
    skip: u32,
    what: &'static str,
    action: std::boxed::Box<dyn FnOnce()>,
) {
    assert!(
        !in_concurrent_run(),
        "add_test_hook called inside run_concurrently; use add_send_test_hook"
    );
    with_env(|env| env.test_hooks.push(TestHook { point, skip, what, is_send: false, action }));
}

/// Like [`add_test_hook`], but requires `action: Send` so it may safely be invoked or dropped by
/// worker threads inside [`run_concurrently`].
pub fn add_send_test_hook(
    point: TestPoint,
    skip: u32,
    what: &'static str,
    action: std::boxed::Box<dyn FnOnce() + Send>,
) {
    with_env(|env| env.test_hooks.push(TestHook { point, skip, what, is_send: true, action }));
}

/// Returns how many test hooks have not run. A test which set one and whose operation never
/// reached the point has not tested what it meant to.
pub fn pending_test_hooks() -> usize {
    with_env(|env| env.test_hooks.len())
}

/// Forgets every test hook which has not run.
pub fn clear_test_hooks() {
    let hooks = with_env(|env| core::mem::take(&mut env.test_hooks));
    drop(hooks);
}

/// The driver has reached `point`: runs the hooks waiting for it whose turn has come, in the
/// order they were added.
pub fn at_test_point(point: TestPoint) {
    if let TestPoint::Named(name) = point {
        schedule_point(name, false);
    }
    let due = with_env(|env| {
        let mut due = Vec::new();
        let mut at = 0;
        while at < env.test_hooks.len() {
            if env.test_hooks[at].point != point {
                at += 1;
            } else if env.test_hooks[at].skip > 0 {
                env.test_hooks[at].skip -= 1;
                at += 1;
            } else {
                due.push(env.test_hooks.remove(at));
            }
        }
        due
    });
    for hook in due {
        run_test_hook(point, hook);
    }
}

fn run_test_hook(point: TestPoint, hook: TestHook) {
    // What runs here stands for another thread or another CPU, which holds none of the
    // spinlocks this one does and has its own barrier tracking. Save both before spawning the
    // watchdog, and restore them + wake the watchdog in a `Drop` guard so a panicking hook
    // unwinds cleanly without triggering a delayed watchdog `abort()`.
    struct HookExitGuard {
        state: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        watchdog: Option<std::thread::JoinHandle<()>>,
        saved_spinlocks: u32,
        saved_unbarriered: bool,
    }
    impl Drop for HookExitGuard {
        fn drop(&mut self) {
            {
                let (lock, cvar) = &*self.state;
                let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
                cvar.notify_all();
            }
            if let Some(watchdog) = self.watchdog.take() {
                let _ = watchdog.join();
            }
            set_unbarriered_hw_store(self.saved_unbarriered);
            let leaked = SPINLOCKS_HELD.with(|count| count.replace(self.saved_spinlocks));
            if !std::thread::panicking() {
                assert_eq!(leaked, 0, "test hook leaked {leaked} spinlock(s)");
            }
        }
    }

    let saved_spinlocks = SPINLOCKS_HELD.with(|held| held.replace(0));
    let saved_unbarriered = unbarriered_hw_store();
    set_unbarriered_hw_store(false);

    let state = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let watchdog_state = state.clone();
    let what = hook.what;
    let watchdog = std::thread::spawn(move || {
        let (lock, cvar) = &*watchdog_state;
        let done = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (done, _) = cvar
            .wait_timeout_while(done, TEST_HOOK_TIMEOUT, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        if *done {
            return;
        }
        std::eprintln!(
            "host_env: the test hook \"{what}\" at {point:?} has not returned. It needs a lock \
             which the operation it runs inside holds there, or waits for something only that \
             operation does. Ending the test run."
        );
        flush_host_stdio();
        std::process::abort();
    });

    let _exit =
        HookExitGuard { state, watchdog: Some(watchdog), saved_spinlocks, saved_unbarriered };
    (hook.action)();
}

fn at_mmio_test_point(vaddr: u64, write: bool) -> bool {
    // Nearly always: no hooks, and nothing to look up.
    if with_env(|env| env.test_hooks.is_empty()) {
        return false;
    }
    let paddr = periph_vaddr_to_paddr(vaddr as usize);
    if paddr != 0 {
        at_test_point(TestPoint::Mmio { paddr, write });
        return true;
    }
    false
}

// ------------------------------------------------------------------
// Self-tests
// ------------------------------------------------------------------
//
// The hardware models' checks rest on the properties tested here. Each test runs on a thread of
// its own, and so in an environment of its own.

/// Tests of this module, as `(name, test)` pairs.
pub const SELF_TESTS: &[(&str, fn() -> bool)] = &[
    ("fresh_page_is_filled_in_both_views", test_fresh_page_is_filled_in_both_views),
    ("store_reaches_memory_only_when_cleaned", test_store_reaches_memory_only_when_cleaned),
    ("free_requires_zero_in_both_views", test_free_requires_zero_in_both_views),
    ("allocation_limit", test_allocation_limit),
    ("write_observer_sees_stores_first", test_write_observer_sees_stores_first),
    ("page_observers", test_page_observers),
    ("reads_outside_allocated_pages", test_reads_outside_allocated_pages),
    ("register_frames", test_register_frames),
    ("interrupts", test_interrupts),
    ("pinned_vmos", test_pinned_vmos),
    ("boot_option_mode", test_boot_option_mode),
    ("environments_are_per_thread", test_environments_are_per_thread),
    ("no_page_allocation_under_spinlock", test_no_page_allocation_under_spinlock),
    ("device_writes_and_cache_invalidate", test_device_writes_and_cache_invalidate),
    ("contiguous_runs", test_contiguous_runs),
    ("test_hooks", test_test_hooks),
    ("concurrent_threads", test_concurrent_threads),
];

macro_rules! check {
    ($cond:expr) => {
        if !$cond {
            std::eprintln!("host_env check failed at line {}: {}", line!(), stringify!($cond));
            return false;
        }
    };
}

fn alloc_for_test() -> (*mut c_void, u64) {
    let mut page = core::ptr::null_mut();
    // SAFETY: `page` is a valid out-parameter.
    let status = unsafe { pmm_alloc_page(0, &raw mut page) };
    assert_eq!(status, ZX_OK);
    // SAFETY: `page` was just returned by `pmm_alloc_page`.
    (page, unsafe { vm_page_paddr(page) })
}

/// # Safety
///
/// `page` must be a live descriptor from [`pmm_alloc_page`] or [`paddr_to_vm_page`] for the
/// page at `pa` in the calling thread's environment, with no concurrent access.
unsafe fn zero_and_free_for_test(page: *mut c_void, pa: u64) {
    // SAFETY: Caller guarantees `pa` is the CPU view of a live `PAGE_SIZE_USIZE`-byte page.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(pa as usize),
            0,
            PAGE_SIZE_USIZE,
        );
    }
    clean_dcache_range(pa as usize, PAGE_SIZE_USIZE);
    // SAFETY: Caller guarantees `page` is a live descriptor not yet freed.
    unsafe {
        pmm_free_page(page);
    }
}

fn test_fresh_page_is_filled_in_both_views() -> bool {
    let (page, pa) = alloc_for_test();
    let fill = u64::from_ne_bytes([FRESH_PAGE_FILL; 8]);
    for offset in [0u64, 8, 2048, 4088] {
        check!(pmm_read_cpu_cache64(pa + offset) == Some(fill));
        check!(pmm_read_poc_dram64(pa + offset) == Some(fill));
    }
    check!(paddr_to_vm_page(pa) == page);
    check!(paddr_to_physmap(pa) as u64 == pa && physmap_to_paddr(pa as usize) == pa);
    check!(pmm_allocated_page_count() == 1);
    // SAFETY: `(page, pa)` was just allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    check!(pmm_allocated_page_count() == 0);
    check!(paddr_to_vm_page(pa).is_null());
    true
}

fn test_store_reaches_memory_only_when_cleaned() -> bool {
    let (page, pa) = alloc_for_test();
    let fill = u64::from_ne_bytes([FRESH_PAGE_FILL; 8]);
    let slots = core::ptr::with_exposed_provenance_mut::<u64>(pa as usize);
    // SAFETY: The page is live and 512 slots long.
    unsafe {
        slots.add(3).write_volatile(0x1111);
        slots.add(4).write_volatile(0x2222);
    }
    check!(pmm_read_cpu_cache64(pa + 24) == Some(0x1111));
    check!(pmm_read_poc_dram64(pa + 24) == Some(fill));
    // Cleaning one slot leaves its neighbor behind.
    clean_dcache_range(pa as usize + 24, 8);
    check!(pmm_read_poc_dram64(pa + 24) == Some(0x1111));
    check!(pmm_read_cpu_cache64(pa + 32) == Some(0x2222));
    check!(pmm_read_poc_dram64(pa + 32) == Some(fill));
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    true
}

fn test_free_requires_zero_in_both_views() -> bool {
    // Left as allocated: the CPU view was never zeroed.
    let dirty_cpu = std::thread::spawn(|| {
        let (page, _pa) = alloc_for_test();
        // SAFETY: `page` is live.
        unsafe { pmm_free_page(page) };
    })
    .join();
    check!(dirty_cpu.is_err());
    // Zero in memory, but the CPU has since stored to it.
    let stale_cpu = std::thread::spawn(|| {
        let (page, pa) = alloc_for_test();
        // SAFETY: `pa` is the CPU view of a live `PAGE_SIZE_USIZE`-byte page.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(pa as usize),
                0,
                PAGE_SIZE_USIZE,
            );
        }
        clean_dcache_range(pa as usize, PAGE_SIZE_USIZE);
        // SAFETY: `pa` is a live page and `page` is its live descriptor.
        unsafe {
            core::ptr::with_exposed_provenance_mut::<u64>(pa as usize).add(7).write_volatile(1);
            pmm_free_page(page);
        }
    })
    .join();
    check!(stale_cpu.is_err());
    // A page still linked into a list.
    let linked = std::thread::spawn(|| {
        let (page, pa) = alloc_for_test();
        // SAFETY: `pa` is the CPU view of a live `PAGE_SIZE_USIZE`-byte page.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(pa as usize),
                0,
                PAGE_SIZE_USIZE,
            );
        }
        clean_dcache_range(pa as usize, PAGE_SIZE_USIZE);
        // SAFETY: `page` is a live `PageRec` descriptor whose first word is `queue_node`.
        unsafe {
            page.cast::<*mut c_void>().write(core::ptr::without_provenance_mut(0x1000));
            pmm_free_page(page);
        }
    })
    .join();
    check!(linked.is_err());
    // Zeroed, but the zeroes never reached memory.
    let dirty_poc = std::thread::spawn(|| {
        let (page, pa) = alloc_for_test();
        // SAFETY: `pa` is the CPU view of a live `PAGE_SIZE_USIZE`-byte page.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::with_exposed_provenance_mut::<u8>(pa as usize),
                0,
                PAGE_SIZE_USIZE,
            );
        }
        clean_dcache_range(pa as usize, PAGE_SIZE_USIZE - 8);
        // SAFETY: `page` is a live descriptor.
        unsafe {
            pmm_free_page(page);
        }
    })
    .join();
    check!(dirty_poc.is_err());
    true
}

fn test_allocation_limit() -> bool {
    check!(pmm_get_allocation_limit().is_none());
    pmm_set_allocation_limit(2);
    let (page_a, pa_a) = alloc_for_test();
    check!(pmm_get_allocation_limit() == Some(1));
    let (page_b, pa_b) = alloc_for_test();
    check!(pmm_get_allocation_limit() == Some(0));
    let mut page = core::ptr::null_mut();
    // SAFETY: `page` is a valid out-parameter.
    check!(unsafe { pmm_alloc_page(0, &raw mut page) } == Status::NO_MEMORY.into_raw());
    check!(page.is_null());
    // Freeing does not give allowance back; clearing the limit does.
    // SAFETY: `(page_a, pa_a)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page_a, pa_a) };
    // SAFETY: `page` is a valid out-parameter.
    check!(unsafe { pmm_alloc_page(0, &raw mut page) } == Status::NO_MEMORY.into_raw());
    pmm_clear_allocation_limit();
    let (page_c, pa_c) = alloc_for_test();
    // SAFETY: `(page_b, pa_b)` and `(page_c, pa_c)` were allocated by `alloc_for_test`.
    unsafe {
        zero_and_free_for_test(page_b, pa_b);
        zero_and_free_for_test(page_c, pa_c);
    }
    // SAFETY: A null out-parameter is rejected.
    check!(unsafe { pmm_alloc_page(0, core::ptr::null_mut()) } == Status::INVALID_ARGS.into_raw());
    true
}

#[derive(Default)]
struct Recorder {
    writes: Vec<(u64, u32, u64, u64, u32, Option<u64>)>,
    cleans: Vec<(u64, usize, usize)>,
    allocs: Vec<u64>,
    // The page address and whether memory was still readable when the free was reported.
    frees: Vec<(u64, bool)>,
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `Recorder` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn rec_write(ctx: *mut c_void, pa: u64, idx: u32, old: u64, new: u64, lvl: u32) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `Recorder`.
    let rec = unsafe { &mut *ctx.cast::<Recorder>() };
    // What the CPU sees at the time of the report: the store has not been made yet.
    rec.writes.push((pa, idx, old, new, lvl, pmm_read_cpu_cache64(pa + idx as u64 * 8)));
    // Mutating barrier state inside an observer must not clear the outer thread's unbarriered
    // store tracking.
    device_memory_barrier();
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `Recorder` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn rec_clean(ctx: *mut c_void, pa: u64, offset: usize, size: usize) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `Recorder`.
    unsafe { &mut *ctx.cast::<Recorder>() }.cleans.push((pa, offset, size));
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `Recorder` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn rec_alloc(ctx: *mut c_void, pa: u64) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `Recorder`.
    unsafe { &mut *ctx.cast::<Recorder>() }.allocs.push(pa);
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `Recorder` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn rec_free(ctx: *mut c_void, pa: u64) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `Recorder`.
    unsafe { &mut *ctx.cast::<Recorder>() }.frees.push((pa, pmm_read_poc_dram64(pa).is_some()));
}

fn test_write_observer_sees_stores_first() -> bool {
    let mut rec = Recorder::default();
    // SAFETY: `rec` outlives the registration, which is unconditionally removed by `_unreg`.
    unsafe {
        register_pmm_observers((&raw mut rec).cast(), Some(rec_write), Some(rec_clean), None, None);
    }
    let _unreg = zr::defer(unregister_pmm_observers);
    let (page, pa) = alloc_for_test();
    let slots = core::ptr::with_exposed_provenance_mut::<u64>(pa as usize);
    // SAFETY: The page is live; the slots are zeroed, reported, then stored.
    unsafe {
        core::ptr::write_bytes(
            core::ptr::with_exposed_provenance_mut::<u8>(pa as usize),
            0,
            PAGE_SIZE_USIZE,
        );
        on_pte_write(slots.add(5).addr(), slots.add(5).read_volatile(), 0xabc, 2);
        slots.add(5).write_volatile(0xabc);
        slots.add(9).write_volatile(0xdef);
    }
    check!(rec.writes.len() == 1);
    check!(rec.writes[0] == (pa, 5, 0, 0xabc, 2, Some(0)));
    check!(unbarriered_hw_store());
    device_memory_barrier();
    check!(!unbarriered_hw_store());
    // A bulk zero is reported as a clear of each non-zero slot in the range, and of no other.
    // SAFETY: The range is within the live page.
    unsafe { on_table_zero(pa as usize + 32, 64) };
    check!(unbarriered_hw_store());
    check!(rec.writes.len() == 3);
    check!(rec.writes[1] == (pa, 5, 0xabc, 0, PTE_LEVEL_UNKNOWN, Some(0xabc)));
    check!(rec.writes[2] == (pa, 9, 0xdef, 0, PTE_LEVEL_UNKNOWN, Some(0xdef)));

    // `HwVisibleWrite::Structure` delivers `kind.level_code()` to the write observer.
    device_memory_barrier();
    check!(!unbarriered_hw_store());
    // SAFETY: `slots.add(6)` is a valid 8-byte-aligned slot in the live page.
    unsafe {
        crate::arm_smmu::common::SmmuEnv::observe_hw_visible_write(
            slots.add(6).addr(),
            crate::arm_smmu::common::env::HwVisibleWrite::Structure {
                kind: crate::arm_smmu::common::env::HwStructKind::StreamEntry,
                old_val: slots.add(6).read_volatile(),
                new_val: 0x1234,
            },
        );
    }
    check!(unbarriered_hw_store());
    check!(rec.writes.len() == 4);
    check!(
        rec.writes[3]
            == (
                pa,
                6,
                0,
                0x1234,
                crate::arm_smmu::common::env::HwStructKind::StreamEntry.level_code(),
                Some(0)
            )
    );

    // `clean_dcache_range` sets `unbarriered_hw_store()`, and a clean observer that calls
    // `device_memory_barrier()` does not clear the caller's flag.
    unsafe extern "C" fn rec_clean_with_dmb(ctx: *mut c_void, pa: u64, offset: usize, size: usize) {
        device_memory_barrier();
        // SAFETY: `ctx` is the `Recorder` the test registered.
        unsafe { &mut *ctx.cast::<Recorder>() }.cleans.push((pa, offset, size));
    }
    // SAFETY: `rec` outlives the registration, which is removed below.
    unsafe {
        register_pmm_observers(
            (&raw mut rec).cast(),
            Some(rec_write),
            Some(rec_clean_with_dmb),
            None,
            None,
        );
    }
    device_memory_barrier();
    check!(!unbarriered_hw_store());
    clean_dcache_range(pa as usize + 40, 16);
    check!(unbarriered_hw_store());
    check!(rec.cleans == [(pa, 40, 16)]);

    // MMIO read/write callbacks also preserve `unbarriered_hw_store()` across an internal DMB.
    unsafe extern "C" fn dmb_read32(_ctx: *mut c_void, _offset: u64) -> u32 {
        device_memory_barrier();
        0
    }
    unsafe extern "C" fn dmb_write32(_ctx: *mut c_void, _offset: u64, _val: u32) {
        device_memory_barrier();
    }
    const DMB_MMIO_BASE: u64 = 0x0910_0000;
    // SAFETY: Null context is unused by `dmb_read32`/`dmb_write32`; unregistered immediately below.
    unsafe {
        register_mmio_handler(
            DMB_MMIO_BASE,
            0x1000,
            core::ptr::null_mut(),
            Some(dmb_read32),
            Some(dmb_write32),
            None,
            None,
        );
        let base = periph_paddr_to_vaddr(DMB_MMIO_BASE);
        let _ = mmio_read32(base, 0);
        check!(unbarriered_hw_store());
        mmio_write32(base, 0, 1);
        check!(unbarriered_hw_store());
    }
    unregister_mmio_handler(DMB_MMIO_BASE);
    device_memory_barrier();
    check!(!unbarriered_hw_store());

    unregister_pmm_observers();
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    check!(rec.cleans.len() == 1);
    true
}

fn test_page_observers() -> bool {
    let mut rec = Recorder::default();
    // SAFETY: `rec` outlives the registration, which is unconditionally removed by `_unreg`.
    unsafe {
        register_pmm_observers((&raw mut rec).cast(), None, None, Some(rec_free), Some(rec_alloc));
    }
    let _unreg = zr::defer(unregister_pmm_observers);
    let (page, pa) = alloc_for_test();
    check!(rec.allocs == [pa]);
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    // The free is reported while the page can still be read.
    check!(rec.frees == [(pa, true)]);
    let other = Recorder::default();
    unregister_pmm_observers_for_ctx((&raw const other).cast());
    let (page2, pa2) = alloc_for_test();
    // SAFETY: `(page2, pa2)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page2, pa2) };
    check!(rec.allocs.len() == 2 && rec.frees.len() == 2);
    unregister_pmm_observers_for_ctx((&raw const rec).cast());
    let (page, pa) = alloc_for_test();
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    check!(rec.allocs.len() == 2 && rec.frees.len() == 2);
    true
}

fn test_reads_outside_allocated_pages() -> bool {
    check!(pmm_read_poc_dram64(0x1234_5000).is_none());
    check!(pmm_read_cpu_cache64(0x1234_5000).is_none());
    let (page, pa) = alloc_for_test();
    // Not aligned to a word.
    check!(pmm_read_poc_dram64(pa + 4).is_none());
    check!(pmm_read_cpu_cache64(pa + 4).is_none());
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    // Freed pages are gone, not zero.
    check!(pmm_read_poc_dram64(pa).is_none());
    check!(pmm_read_cpu_cache64(pa).is_none());
    true
}

#[derive(Default)]
struct FakeFrame {
    log: Vec<(u64, u64, bool)>,
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `FakeFrame` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn frame_read32(ctx: *mut c_void, offset: u64) -> u32 {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `FakeFrame`.
    unsafe { &mut *ctx.cast::<FakeFrame>() }.log.push((offset, 0, false));
    0x3200_0000 | offset as u32
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `FakeFrame` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn frame_write32(ctx: *mut c_void, offset: u64, val: u32) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `FakeFrame`.
    unsafe { &mut *ctx.cast::<FakeFrame>() }.log.push((offset, val as u64, true));
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `FakeFrame` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn frame_read64(ctx: *mut c_void, offset: u64) -> u64 {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `FakeFrame`.
    unsafe { &mut *ctx.cast::<FakeFrame>() }.log.push((offset, 0, false));
    0x6400_0000_0000_0000 | offset
}

/// # Safety
///
/// `ctx` must be a non-null, aligned pointer to a live `FakeFrame` with exclusive access for this
/// callback invocation.
unsafe extern "C" fn frame_write64(ctx: *mut c_void, offset: u64, val: u64) {
    // SAFETY: Caller guarantees `ctx` points to a live, exclusively accessible `FakeFrame`.
    unsafe { &mut *ctx.cast::<FakeFrame>() }.log.push((offset, val, true));
}

fn test_register_frames() -> bool {
    const BASE: u64 = 0x0900_0000;
    check!(periph_paddr_to_vaddr(BASE) == 0);
    let mut frame = FakeFrame::default();
    // SAFETY: `frame` outlives the registration, which is unconditionally removed by `_unreg`.
    unsafe {
        register_mmio_handler(
            BASE,
            0x1000,
            (&raw mut frame).cast(),
            Some(frame_read32),
            Some(frame_write32),
            Some(frame_read64),
            Some(frame_write64),
        );
    }
    let _unreg = zr::defer(|| unregister_mmio_handler(BASE));
    let vaddr = periph_paddr_to_vaddr(BASE + 0x10);
    check!(vaddr != 0);
    check!(periph_vaddr_to_paddr(vaddr) == BASE + 0x10);
    check!(periph_paddr_to_vaddr(BASE + 0x1000) == 0);
    let base = periph_paddr_to_vaddr(BASE);
    // SAFETY: These addresses are in the registered frame, so no memory is touched.
    unsafe {
        check!(mmio_read32(base, 0x20) == 0x3200_0020);
        mmio_write32(base, 0x24, 7);
        check!(mmio_read64(base, 0x28) == 0x6400_0000_0000_0028);
        mmio_write64(base, 0x30, 9);
    }
    check!(frame.log == [(0x20, 0, false), (0x24, 7, true), (0x28, 0, false), (0x30, 9, true)]);
    unregister_mmio_handler(BASE);
    check!(periph_paddr_to_vaddr(BASE) == 0);

    // With no frame registered, an access is an ordinary memory access.
    let mut backing = [0u64; 4];
    let raw = (&raw mut backing).expose_provenance();
    // SAFETY: The accesses are within `backing`.
    unsafe {
        mmio_write64(raw, 8, 0x1122_3344_5566_7788);
        mmio_write32(raw, 16, 0xaabb_ccdd);
        check!(mmio_read64(raw, 8) == 0x1122_3344_5566_7788);
        check!(mmio_read32(raw, 16) == 0xaabb_ccdd);
    }
    check!(backing[1] == 0x1122_3344_5566_7788);
    true
}

/// # Safety
///
/// `cookie` must be a non-null, 4-byte-aligned pointer to a live `u32` with exclusive access for
/// this callback invocation.
unsafe extern "C" fn count_irq(cookie: *mut c_void) {
    // SAFETY: Caller guarantees `cookie` points to a live, aligned, exclusively accessible `u32`.
    unsafe { *cookie.cast::<u32>() += 1 };
}

fn test_interrupts() -> bool {
    let mut count = 0u32;
    let cookie = (&raw mut count).cast::<c_void>();
    check!(interrupt_mock_config(40).is_none());
    check!(interrupt_mock_is_masked(40));
    check!(!interrupt_mock_trigger(40));
    check!(configure_interrupt(40, 1, 0) == 0);
    check!(interrupt_mock_config(40) == Some((1, 0)));
    // SAFETY: `count` outlives the registration, which is unconditionally removed in slot 0 by
    // `_unreg`.
    check!(unsafe { register_int_handler(40, cookie, Some(count_irq)) } == 0);
    let _unreg = zr::defer(|| {
        interrupt_mock_select_slot(0);
        let _ = unregister_int_handler(40);
    });
    // Registering a second handler without unregistering first returns `ALREADY_BOUND`.
    // SAFETY: `count` outlives the registration (and this duplicate registration is rejected).
    check!(
        unsafe { register_int_handler(40, cookie, Some(count_irq)) }
            == Status::ALREADY_BOUND.into_raw()
    );
    check!(interrupt_mock_has_handler(40));
    check!(interrupt_mock_is_masked(40));
    check!(!interrupt_mock_trigger(40));
    check!(count == 0);
    check!(unmask_interrupt(40) == 0);
    check!(!interrupt_mock_is_masked(40));
    check!(interrupt_mock_trigger(40));
    check!(count == 1);
    // The other table knows nothing of it.
    interrupt_mock_select_slot(1);
    check!(interrupt_mock_config(40).is_none());
    check!(interrupt_mock_is_masked(40));
    check!(!interrupt_mock_trigger(40));
    interrupt_mock_select_slot(0);
    check!(interrupt_mock_trigger(40));
    check!(mask_interrupt(40) == 0);
    check!(interrupt_mock_is_masked(40));
    check!(!interrupt_mock_trigger(40));
    check!(count == 2);
    // Unregistering while another slot is selected still clears the slot that holds `vector`.
    interrupt_mock_select_slot(1);
    check!(unregister_int_handler(40) == 0);
    interrupt_mock_select_slot(0);
    check!(!interrupt_mock_has_handler(40));
    check!(!interrupt_mock_trigger(40));
    check!(count == 2);
    check!(unmask_interrupt(40) == 0);
    interrupt_mock_reset();
    check!(interrupt_mock_config(40).is_none());
    check!(interrupt_mock_is_masked(40));
    true
}

struct TestPinnedVmo([*mut c_void; 3]);

impl Default for TestPinnedVmo {
    fn default() -> Self {
        Self([core::ptr::null_mut(); 3])
    }
}

impl TestPinnedVmo {
    fn as_ptr(&self) -> *const c_void {
        (&raw const self.0).cast()
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        (&raw mut self.0).cast()
    }
}

impl Drop for TestPinnedVmo {
    fn drop(&mut self) {
        // SAFETY: `self.0` is initialized provenance-preserving pinned-VMO storage.
        unsafe { pinned_vmo_reset(self.as_mut_ptr()) };
    }
}

// Two threads each add one to a counter `rounds` times, with a schedule point between reading
// it and writing it back, under `lock` if there is one. Returns the counter, and the order in
// which the threads made their additions.
fn count_concurrently(seed: u64, rounds: u32, lock: Option<&HostMutex>) -> (u32, Vec<u8>) {
    use core::sync::atomic::AtomicU32;
    use ksync::LockPolicy;
    let counter = AtomicU32::new(0);
    let order = Mutex::new(Vec::new());
    let body = |me: u8| {
        let (counter, order) = (&counter, &order);
        std::boxed::Box::new(move || {
            for _ in 0..rounds {
                let mut entry = ();
                if let Some(lock) = lock {
                    // SAFETY: `entry` is the lock's (empty) entry and outlives the release.
                    unsafe { HostMutexPolicy::acquire(lock, &mut entry, ()) };
                }
                let seen = counter.load(Ordering::Relaxed);
                let _ = mask_interrupt(0x7000 + me as u32);
                counter.store(seen + 1, Ordering::Relaxed);
                order.lock().unwrap().push(me);
                if let Some(lock) = lock {
                    // SAFETY: This thread holds `lock`, acquired above with `entry`.
                    unsafe { HostMutexPolicy::release(lock, &mut entry) };
                }
            }
        }) as std::boxed::Box<dyn FnOnce() + Send + '_>
    };
    let run = run_concurrently(seed, std::vec![body(0), body(1)]);
    assert!(run.points >= 2 * rounds as u64);
    (counter.load(Ordering::Relaxed), order.into_inner().unwrap())
}

fn test_concurrent_threads() -> bool {
    check!(!in_concurrent_run());
    // The threads are in this thread's environment: a page one of them allocates is here
    // afterwards, and they see what this thread set.
    pmm_set_allocation_limit(5);
    let page = Mutex::new((0usize, 0u64));
    let saw = Mutex::new((false, None));
    let run = run_concurrently(
        1,
        std::vec![
            std::boxed::Box::new(|| {
                let (p, pa) = alloc_for_test();
                *page.lock().unwrap() = (p.expose_provenance(), pa);
            }) as std::boxed::Box<dyn FnOnce() + Send + '_>,
            std::boxed::Box::new(|| {
                *saw.lock().unwrap() = (in_concurrent_run(), pmm_get_allocation_limit());
            }),
        ],
    );
    check!(run.points >= 1);
    let saw = *saw.lock().unwrap();
    check!(saw.0);
    check!(matches!(saw.1, Some(4 | 5)));
    check!(pmm_allocated_page_count() == 1);
    pmm_clear_allocation_limit();
    let (page_addr, pa) = *page.lock().unwrap();
    let page = core::ptr::with_exposed_provenance_mut::<c_void>(page_addr);
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test` in the concurrent run.
    unsafe { zero_and_free_for_test(page, pa) };
    check!(!in_concurrent_run());

    // A seed is a schedule; and the schedules differ, and some of them interleave the threads
    // between a read and its write.
    const ROUNDS: u32 = 50;
    let mut lost_updates = 0;
    let mut orders = Vec::new();
    for seed in 0..24u64 {
        let (count, order) = count_concurrently(seed, ROUNDS, None);
        check!(count <= 2 * ROUNDS);
        check!(order.len() == 2 * ROUNDS as usize);
        if count < 2 * ROUNDS {
            lost_updates += 1;
        }
        check!(count_concurrently(seed, ROUNDS, None) == (count, order.clone()));
        if !orders.contains(&order) {
            orders.push(order);
        }
    }
    check!(lost_updates >= 12);
    check!(orders.len() >= 12);

    // A lock keeps the threads apart, whatever the schedule, and they still take turns.
    let lock = HostMutex::const_init(core::ptr::null());
    let mut orders = Vec::new();
    for seed in 0..24u64 {
        let (count, order) = count_concurrently(seed, ROUNDS, Some(&lock));
        check!(count == 2 * ROUNDS);
        if !orders.contains(&order) {
            orders.push(order);
        }
    }
    check!(orders.len() >= 12);
    let _ = interrupt_mock_reset();
    true
}

fn test_test_hooks() -> bool {
    use std::rc::Rc;
    let _cleanup = zr::defer(|| {
        clear_test_hooks();
        cancel_deferred_work(1);
        cancel_deferred_work(2);
        interrupt_mock_reset();
    });
    let log = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let note = |what: &'static str| -> Box<dyn FnOnce()> {
        let log = log.clone();
        Box::new(move || log.borrow_mut().push(what))
    };

    // A named point: nothing without a hook, then once, the time after `skip` passes.
    at_test_point(TestPoint::Named("here"));
    add_test_hook(TestPoint::Named("here"), 2, "named", note("named"));
    add_test_hook(TestPoint::Named("here"), 2, "second", note("second"));
    add_test_hook(TestPoint::Named("here"), 3, "third", note("third"));
    at_test_point(TestPoint::Named("elsewhere"));
    at_test_point(TestPoint::Named("here"));
    at_test_point(TestPoint::Named("here"));
    check!(log.borrow().is_empty());
    check!(pending_test_hooks() == 3);
    at_test_point(TestPoint::Named("here"));
    check!(*log.borrow() == ["named", "second"]);
    at_test_point(TestPoint::Named("here"));
    at_test_point(TestPoint::Named("here"));
    check!(*log.borrow() == ["named", "second", "third"]);
    check!(pending_test_hooks() == 0);
    log.borrow_mut().truncate(1);

    // A register: before the access, for the right direction only, by physical address.
    const BASE: u64 = 0x0900_0000;
    let mut frame = FakeFrame::default();
    // SAFETY: `frame` outlives the registration, which is removed by the `zr::defer!` below.
    unsafe {
        register_mmio_handler(
            BASE,
            0x1000,
            (&raw mut frame).cast(),
            Some(frame_read32),
            Some(frame_write32),
            Some(frame_read64),
            Some(frame_write64),
        );
    }
    let _unregister = zr::defer(|| unregister_mmio_handler(BASE));
    let base = periph_paddr_to_vaddr(BASE);
    add_test_hook(TestPoint::Mmio { paddr: BASE + 0x24, write: true }, 0, "write", note("write"));
    // SAFETY: These addresses are in the registered frame, so no memory is touched.
    unsafe {
        mmio_read32(base, 0x24);
        mmio_write32(base, 0x20, 1);
        check!(log.borrow().len() == 1);
        mmio_write32(base, 0x24, 7);
    }
    check!(*log.borrow() == ["named", "write"]);

    // A sleep, the driver's interrupt handler and its worker apart, and a hook from a hook.
    /// # Safety
    /// `arg` must be non-null, aligned, and point to a valid `AtomicU32`.
    unsafe extern "C" fn work(arg: *const c_void) {
        // SAFETY: By the caller's `# Safety` contract, `arg` points to a live `AtomicU32`.
        unsafe { &*arg.cast::<core::sync::atomic::AtomicU32>() }
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    /// # Safety
    /// `arg` must be non-null, aligned, and point to a valid `SmmuWaitEvent`.
    unsafe extern "C" fn signal_work(arg: *const c_void) {
        // SAFETY: By the caller's `# Safety` contract, `arg` points to a live `SmmuWaitEvent`.
        unsafe { &*arg.cast::<super::env::SmmuWaitEvent>() }.signal();
    }
    extern "C" fn handler(arg: *mut c_void) {
        // SAFETY: `handler` is only registered with `worked`'s pointer, which outlives the
        // deferred work queue (cancelled by `zr::defer!` above).
        unsafe { defer_work(1, work, arg.cast_const()) };
    }
    let worked = core::sync::atomic::AtomicU32::new(0);
    let cookie = (&raw const worked).cast_mut().cast::<c_void>();
    check!(configure_interrupt(41, 1, 0) == 0);
    // SAFETY: `worked` outlives the registration and deferred work (cleaned up by `zr::defer!`).
    check!(unsafe { register_int_handler(41, cookie, Some(handler)) } == 0);
    check!(!interrupt_mock_trigger_handler(41));
    check!(unmask_interrupt(41) == 0);
    check!(interrupt_mock_trigger_handler(41));
    check!(worked.load(core::sync::atomic::Ordering::Relaxed) == 0);
    pin_init::stack_pin_init!(let wait_event = super::env::SmmuWaitEvent::init());
    let wait_event_ptr = core::ptr::from_ref(&*wait_event);
    let inner = note("inner");
    add_test_hook(
        TestPoint::Sleep,
        0,
        "worker",
        Box::new(move || {
            add_test_hook(TestPoint::Named("later"), 0, "inner", inner);
            run_deferred_work();
            // SAFETY: `wait_event` lives on `test_test_hooks`'s stack frame across `wait()`.
            unsafe { &*wait_event_ptr }.signal();
        }),
    );
    wait_event.wait();
    check!(worked.load(core::sync::atomic::Ordering::Relaxed) == 1);
    wait_event.unsignal();
    // SAFETY: `wait_event` outlives `wait()` below and `cancel_deferred_work(2)` runs on exit.
    unsafe { defer_work(2, signal_work, (&raw const *wait_event).cast()) };
    wait_event.wait();
    check!(worked.load(core::sync::atomic::Ordering::Relaxed) == 1);
    check!(pending_test_hooks() == 1);
    // One which is never reached is still there to be counted, and can be dropped.
    clear_test_hooks();
    check!(pending_test_hooks() == 0);
    at_test_point(TestPoint::Named("later"));
    check!(*log.borrow() == ["named", "write"]);

    // Hooks isolate `unbarriered_hw_store` and cancel their watchdog cleanly even on panic.
    set_unbarriered_hw_store(true);
    add_test_hook(
        TestPoint::Named("panic_point"),
        0,
        "panicking hook",
        Box::new(|| {
            assert!(!unbarriered_hw_store());
            panic!("expected test hook panic");
        }),
    );
    let caught = std::panic::catch_unwind(|| {
        at_test_point(TestPoint::Named("panic_point"));
    });
    check!(caught.is_err());
    check!(unbarriered_hw_store());
    device_memory_barrier();

    true
}

fn test_pinned_vmos() -> bool {
    let page = PAGE_SIZE_USIZE as u64;
    let mut storage = TestPinnedVmo::default();
    let mut pa = 0u64;
    // SAFETY: `storage` is 3 pointer-sized words of provenance-preserving storage, initialized
    // by each `create_*` call before subsequent queries and cleaned up by `Drop`.
    unsafe {
        create_contiguous_pinned_vmo(0x8000_0000, 4, page, 2 * page, storage.as_mut_ptr());
        // Moving `[*mut c_void; 3]` via `core::mem::take` must preserve pointer provenance.
        let mut moved = core::mem::take(&mut storage);
        check!(pinned_vmo_size(storage.as_ptr()) == 0);
        check!(
            pinned_vmo_offset(moved.as_ptr()) == page
                && pinned_vmo_size(moved.as_ptr()) == 2 * page
        );
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), page, 2 * PAGE_SIZE_USIZE, &raw mut pa)
                == 0
        );
        check!(pa == 0x8000_1000);
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), 12, PAGE_SIZE_USIZE, &raw mut pa)
                == Status::INVALID_ARGS.into_raw()
        );
        check!(
            pinned_vmo_lookup_contiguous(
                moved.as_ptr(),
                3 * page,
                2 * PAGE_SIZE_USIZE,
                &raw mut pa
            ) == Status::OUT_OF_RANGE.into_raw()
        );

        pinned_vmo_reset(moved.as_mut_ptr());
        check!(pinned_vmo_size(moved.as_ptr()) == 0);
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), 0, PAGE_SIZE_USIZE, &raw mut pa)
                == Status::INVALID_ARGS.into_raw()
        );
        pinned_vmo_reset(moved.as_mut_ptr());

        let pages = [0x10_0000u64, 0x10_1000, 0x30_0000];
        create_discontiguous_pinned_vmo(
            pages.as_ptr(),
            pages.len(),
            0,
            3 * page,
            moved.as_mut_ptr(),
        );
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), 0, 2 * PAGE_SIZE_USIZE, &raw mut pa) == 0
        );
        check!(pa == 0x10_0000);
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), 2 * page, PAGE_SIZE_USIZE, &raw mut pa)
                == 0
        );
        check!(pa == 0x30_0000);
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), page, 2 * PAGE_SIZE_USIZE, &raw mut pa)
                == Status::NOT_FOUND.into_raw()
        );
        pinned_vmo_reset(moved.as_mut_ptr());

        // Near-`u64::MAX` discontiguous pages must not wrap and appear contiguous.
        let wrap_pages = [u64::MAX - page + 1, 0];
        create_discontiguous_pinned_vmo(
            wrap_pages.as_ptr(),
            wrap_pages.len(),
            0,
            2 * page,
            moved.as_mut_ptr(),
        );
        check!(
            pinned_vmo_lookup_contiguous(moved.as_ptr(), 0, 2 * PAGE_SIZE_USIZE, &raw mut pa)
                == Status::NOT_FOUND.into_raw()
        );
    }
    true
}

fn boot_option_mode_for_test() -> std::string::String {
    let mut buf = [0u8; 200];
    // SAFETY: `buf` is valid for `buf.len()` writes.
    let len = unsafe { get_boot_option_mode(buf.as_mut_ptr(), buf.len()) };
    std::string::String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn test_boot_option_mode() -> bool {
    check!(boot_option_mode_for_test() == "enforced");
    let mode = b"passthru";
    // SAFETY: `mode` is valid for `mode.len()` reads.
    unsafe { set_boot_option_mode(mode.as_ptr(), mode.len()) };
    check!(boot_option_mode_for_test() == "passthru");
    let mut small = [0u8; 4];
    // SAFETY: `small` is valid for `small.len()` writes.
    check!(unsafe { get_boot_option_mode(small.as_mut_ptr(), small.len()) } == 4);
    check!(&small == b"pass");
    // As in the kernel (`SmallString = std::array<char, 160>`), the option holds at most 159
    // non-NUL bytes.
    let long = [b'x'; 300];
    // SAFETY: `long` is valid for `long.len()` reads.
    unsafe { set_boot_option_mode(long.as_ptr(), long.len()) };
    check!(boot_option_mode_for_test().len() == MAX_BOOT_OPTION_MODE_LEN);
    // SAFETY: Null with length 0 clears the option.
    unsafe { set_boot_option_mode(core::ptr::null(), 0) };
    check!(boot_option_mode_for_test().is_empty());
    root_resource_filter_add_deny_region(0x1000, 0x1000, 0);
    pmm_set_allocation_limit(3);
    reset();
    check!(boot_option_mode_for_test() == "enforced");
    check!(root_resource_filter_deny_region_count() == 0);
    check!(pmm_get_allocation_limit().is_none());
    true
}

fn test_environments_are_per_thread() -> bool {
    let (page, pa) = alloc_for_test();
    let mode = b"disabled";
    // SAFETY: The pointer is valid for the length given.
    unsafe { set_boot_option_mode(mode.as_ptr(), mode.len()) };
    pmm_set_allocation_limit(0);
    let other = std::thread::spawn(move || {
        pmm_allocated_page_count() == 0
            && pmm_get_allocation_limit().is_none()
            && boot_option_mode_for_test() == "enforced"
            && pmm_read_poc_dram64(pa).is_none()
    })
    .join();
    check!(matches!(other, Ok(true)));
    check!(pmm_allocated_page_count() == 1);
    pmm_clear_allocation_limit();
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    true
}

#[ksync::guarded]
struct TestSpinLock {
    #[mutex]
    spin: ksync::KMutex<HostSpinLock>,
}

fn test_no_page_allocation_under_spinlock() -> bool {
    /// # Safety
    ///
    /// `cookie` must be a non-null, 4-byte-aligned pointer to a live `u32` with exclusive access
    /// for this callback invocation.
    unsafe extern "C" fn record_held(cookie: *mut c_void) {
        // SAFETY: Caller guarantees `cookie` points to a live, aligned, exclusively accessible
        // `u32`.
        unsafe { *cookie.cast::<u32>() = spinlocks_held() };
    }
    check!(spinlocks_held() == 0);
    let (page, pa) = alloc_for_test();
    let _free_page = zr::defer(|| {
        // SAFETY: `(page, pa)` was allocated by `alloc_for_test` and is freed only after `_guard`
        // releases the spinlock (when the inner block exits or on early return).
        unsafe { zero_and_free_for_test(page, pa) };
    });
    // Both directions are refused. Each attempt runs on its own thread to isolate the expected
    // panic.
    let panic_contains = |err: &Box<dyn core::any::Any + Send>, needle: &str| -> bool {
        if let Some(s) = err.downcast_ref::<String>() {
            s.contains(needle)
        } else if let Some(s) = err.downcast_ref::<&str>() {
            s.contains(needle)
        } else {
            false
        }
    };
    {
        pin_init::stack_pin_init!(let lock = pin_init::pin_init!(TestSpinLock {
            spin <- ksync::KMutex::init(),
        }));
        ksync::lock!(let _guard = lock.lock_spin());
        check!(spinlocks_held() == 1);
        let alloc_under_lock = std::thread::spawn(|| {
            pin_init::stack_pin_init!(let lock = pin_init::pin_init!(TestSpinLock {
                spin <- ksync::KMutex::init(),
            }));
            ksync::lock!(let _guard = lock.lock_spin());
            let _ = alloc_for_test();
        })
        .join();
        check!(alloc_under_lock.as_ref().is_err_and(|e| panic_contains(e, "page allocated")));
        let free_under_lock = std::thread::spawn(|| {
            let (page, pa) = alloc_for_test();
            pin_init::stack_pin_init!(let lock = pin_init::pin_init!(TestSpinLock {
                spin <- ksync::KMutex::init(),
            }));
            ksync::lock!(let _guard = lock.lock_spin());
            // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
            unsafe { zero_and_free_for_test(page, pa) };
        })
        .join();
        check!(free_under_lock.as_ref().is_err_and(|e| panic_contains(e, "page freed")));
    }
    check!(spinlocks_held() == 0);
    drop(_free_page);

    // An interrupt handler runs with `spinlocks_held() == 1`, and the count returns to 0 after.
    let mut observed_held = 0u32;
    let cookie = (&raw mut observed_held).cast::<c_void>();
    // SAFETY: `observed_held` outlives the registration, which is unconditionally removed by
    // `_unreg`.
    check!(unsafe { register_int_handler(41, cookie, Some(record_held)) } == 0);
    let _unreg = zr::defer(|| {
        let _ = unregister_int_handler(41);
        interrupt_mock_reset();
    });
    check!(unmask_interrupt(41) == 0);
    let triggered = interrupt_mock_trigger(41);
    drop(_unreg);
    check!(triggered);
    check!(observed_held == 1);
    check!(spinlocks_held() == 0);
    true
}

fn test_device_writes_and_cache_invalidate() -> bool {
    let (page, pa) = alloc_for_test();
    let fill = u64::from_ne_bytes([FRESH_PAGE_FILL; 8]);
    // A device's write is in memory, and not yet visible to the CPU.
    check!(pmm_write_poc_dram64(pa + 16, 0x77));
    check!(pmm_read_poc_dram64(pa + 16) == Some(0x77));
    check!(pmm_read_cpu_cache64(pa + 16) == Some(fill));
    // Uncleaned CPU stores: one inside `[pa + 16, pa + 32)`, one outside that sub-range but in the
    // same 64-byte cache line (`pa + 40`), and one in the next 64-byte cache line (`pa + 64`).
    // SAFETY: The page is live.
    unsafe {
        let base = core::ptr::with_exposed_provenance_mut::<u64>(pa as usize);
        base.add(3).write_volatile(0x99);
        base.add(5).write_volatile(0xaa);
        base.add(8).write_volatile(0xbb);
    }
    // Zero-length invalidate is a no-op (unlike raw arm64 `dc ivac` without a `len == 0` guard).
    invalidate_dcache_range(pa as usize + 64, 0);
    check!(pmm_read_cpu_cache64(pa + 64) == Some(0xbb));
    // Invalidating `[pa + 16, pa + 32)` rounds outward to `[pa, pa + 64)`, showing the CPU the
    // device's write and discarding uncleaned CPU stores in that 64-byte line while preserving
    // the adjacent cache line.
    invalidate_dcache_range(pa as usize + 16, 16);
    check!(pmm_read_cpu_cache64(pa + 16) == Some(0x77));
    check!(pmm_read_cpu_cache64(pa + 24) == Some(fill));
    check!(pmm_read_cpu_cache64(pa + 40) == Some(fill));
    check!(pmm_read_cpu_cache64(pa + 64) == Some(0xbb));
    check!(!pmm_write_poc_dram64(pa + 4, 1));
    check!(!pmm_write_poc_dram64(0x1234_5000, 1));
    // SAFETY: `(page, pa)` was allocated by `alloc_for_test`.
    unsafe { zero_and_free_for_test(page, pa) };
    true
}

fn test_contiguous_runs() -> bool {
    check!(pmm_alloc_contiguous(0, 0) == Err(Status::INVALID_ARGS));
    let Ok(base) = pmm_alloc_contiguous(4, 14) else {
        return false;
    };
    check!(base.is_multiple_of(1 << 14));
    check!(pmm_allocated_page_count() == 4);
    let fill = u64::from_ne_bytes([FRESH_PAGE_FILL; 8]);
    for i in 0..4u64 {
        let pa = base + i * PAGE_SIZE_USIZE as u64;
        check!(!paddr_to_vm_page(pa).is_null());
        check!(pmm_read_poc_dram64(pa) == Some(fill));
    }
    // The pages are freed one at a time, in any order.
    for i in [2u64, 0, 3, 1] {
        let pa = base + i * PAGE_SIZE_USIZE as u64;
        // SAFETY: `pa` is a live page of the run allocated above.
        unsafe { zero_and_free_for_test(paddr_to_vm_page(pa), pa) };
    }
    check!(pmm_allocated_page_count() == 0);
    // Invalid arguments must fail with `INVALID_ARGS` without consuming allocation budget.
    pmm_set_allocation_limit(3);
    check!(pmm_alloc_contiguous(1usize << (usize::BITS - 12), 12) == Err(Status::INVALID_ARGS));
    check!(pmm_alloc_contiguous(1, (usize::BITS - 1) as u8) == Err(Status::INVALID_ARGS));
    check!(pmm_get_allocation_limit() == Some(3));
    // The limit counts every page of a run, and a run is all or nothing.
    check!(pmm_alloc_contiguous(4, 12) == Err(Status::NO_MEMORY));
    check!(pmm_get_allocation_limit() == Some(3));
    let Ok(base) = pmm_alloc_contiguous(3, 12) else {
        return false;
    };
    check!(pmm_get_allocation_limit() == Some(0));
    pmm_clear_allocation_limit();
    for i in 0..3u64 {
        let pa = base + i * PAGE_SIZE_USIZE as u64;
        // SAFETY: `pa` is a live page of the run allocated above.
        unsafe { zero_and_free_for_test(paddr_to_vm_page(pa), pa) };
    }
    true
}
