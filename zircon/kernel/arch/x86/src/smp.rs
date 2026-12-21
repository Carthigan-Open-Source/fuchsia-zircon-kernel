// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! x86 SMP initialization and AP bringup.

use core::cell::UnsafeCell;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicU32, Ordering};

use debug::{dprintf, tracef};
use kprint::kprintln;
use libarch::x86::thread_memory_barrier;
use zx_status::Status;

use super::apic::ApicInterruptDeliveryMode;
use super::bootstrap16::{X86ApBootstrapData, x86_bootstrap16_acquire, x86_bootstrap16_release};
use super::lapic::apic_send_ipi;
use super::mp::{allocate_ap_structures, apic_id_to_cpu_num};
use super::smp_ffi::X86_SECONDARY_CPU_LONG_MODE_ENTRY;
use crate::kernel::mp::{self, cpu_mask_t, cpu_num_t};
use crate::kernel::scheduler;
use crate::kernel::thread::{self, Thread};
use crate::kernel::types::remove_cpu_from_mask;
use crate::platform_rs::timer::DurationMono;
use crate::top::main::lk_init_secondary_cpus;
use crate::vm::kstack::KernelStack;

const MB: usize = 1024 * 1024;

/// Per-CPU bootstrap `Thread` and `KernelStack` for an Application Processor.
///
/// `construct_first_thread::<false>` initializes `Thread` in place with an empty `KernelStack`
/// without tearing down any prior stack state, so the bootstrap `KernelStack` is owned here
/// alongside the heap-allocated `Thread` and torn down on the next start of the same CPU.
#[derive(Default)]
struct ApInitSlot {
    thread: *mut Thread,
    stack: KernelStack,
}

impl ApInitSlot {
    const fn new() -> Self {
        Self { thread: core::ptr::null_mut(), stack: KernelStack::new() }
    }

    /// Tears down the bootstrap stack and deletes the bootstrap `Thread` held in this slot.
    ///
    /// # Safety
    ///
    /// `self.thread` must be null or a `Thread` allocated via `Thread::create_empty` that is no
    /// longer executing on `self.stack`, is off all lists and wait queues, and is unreferenced.
    unsafe fn teardown(&mut self) -> Result<(), Status> {
        self.stack.teardown()?;
        let thread = core::mem::take(&mut self.thread);
        // SAFETY: Caller guarantees `thread` is null or an unreferenced `Thread` off all lists and
        // wait queues, and `self.stack` was torn down above.
        unsafe { Thread::delete(thread) };
        Ok(())
    }
}

struct ApInitSlotArray([UnsafeCell<ApInitSlot>; mp::SMP_MAX_CPUS - 1]);

impl ApInitSlotArray {
    const fn new() -> Self {
        Self([const { UnsafeCell::new(ApInitSlot::new()) }; mp::SMP_MAX_CPUS - 1])
    }

    /// Returns a shared reference to slot `idx`.
    ///
    /// # Safety
    ///
    /// `idx` must be less than `SMP_MAX_CPUS - 1`, and no concurrent mutable reference to slot
    /// `idx` may exist for the duration of the returned borrow.
    #[cfg(sanitize = "safestack")]
    #[inline(always)]
    unsafe fn slot_ref(&self, idx: usize) -> &ApInitSlot {
        // SAFETY: Caller guarantees `idx < SMP_MAX_CPUS - 1` and no concurrent mutation of slot
        // `idx`.
        unsafe { &*self.0[idx].get() }
    }

    /// Returns an exclusive reference to slot `idx`.
    ///
    /// # Safety
    ///
    /// `idx` must be less than `SMP_MAX_CPUS - 1`, and the caller must have exclusive access to
    /// slot `idx` for the duration of the returned borrow.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    unsafe fn slot_mut(&self, idx: usize) -> &mut ApInitSlot {
        debug_assert!(idx < mp::SMP_MAX_CPUS - 1);
        // SAFETY: Caller guarantees `idx < SMP_MAX_CPUS - 1` and exclusive access to slot `idx`.
        unsafe { &mut *self.0[idx].get() }
    }
}

// SAFETY: `ApInitSlotArray` is module-private and exposes no safe `&self` accessors to its
// `UnsafeCell` elements; callers synchronize all element access through its `unsafe` accessors.
unsafe impl Sync for ApInitSlotArray {}

/// Persistent per-CPU bootstrap thread and stack for each secondary CPU, indexed by `cpu_num - 1`.
///
/// Protected by `BOOTSTRAP_LOCK` (acquired via [`x86_bootstrap16_acquire`]) and only updated by an
/// AP in [`claim_ap_init_slot`] before clearing its bit in `APS_STILL_BOOTING`.
static AP_INIT_SLOTS: ApInitSlotArray = ApInitSlotArray::new();

/// Staging slots indexed by the `start16.S` atomic counter (`0..count`) during a single
/// [`x86_bringup_aps`] call. Each waking AP claims a staging slot by atomic increment in
/// `start16.S` and moves it into `AP_INIT_SLOTS[cpu_num - 1]` once its Local APIC ID is known.
static STAGING_SLOTS: ApInitSlotArray = ApInitSlotArray::new();

/// Returns the unsafe stack top of staging slot `staging_idx`.
///
/// # Safety
///
/// `staging_idx` must be less than `SMP_MAX_CPUS - 1`, `BOOTSTRAP_LOCK` must remain held by
/// [`x86_bringup_aps`], and `STAGING_SLOTS[staging_idx]` must be uniquely owned by the calling AP
/// with no concurrent mutable access before [`claim_ap_init_slot`].
#[cfg(sanitize = "safestack")]
#[sanitize(safestack = "off")]
pub(super) unsafe fn staging_unsafe_stack_top(staging_idx: usize) -> usize {
    // SAFETY: Caller guarantees `staging_idx < SMP_MAX_CPUS - 1` and exclusive AP ownership with
    // no concurrent mutation.
    unsafe { STAGING_SLOTS.slot_ref(staging_idx) }.stack.unsafe_top()
}

/// Moves the bootstrap `Thread` and `KernelStack` claimed by `cpu_num` in `start16.S` from
/// `STAGING_SLOTS[staging_idx]` into `AP_INIT_SLOTS[cpu_num - 1]` and returns `thread`.
///
/// # Safety
///
/// Must be called once on `cpu_num` (`0 < cpu_num < SMP_MAX_CPUS`) during AP bringup while
/// `BOOTSTRAP_LOCK` is held by [`x86_bringup_aps`] and before `cpu_num` clears its bit in
/// `APS_STILL_BOOTING`, with `staging_idx < SMP_MAX_CPUS - 1` being the unique staging index
/// claimed by this AP via `bootstrap_data.cpu_id_counter` and `AP_INIT_SLOTS[cpu_num - 1]` empty
/// and exclusively accessible to this AP.
pub(super) unsafe fn claim_ap_init_slot(cpu_num: cpu_num_t, staging_idx: usize) -> *mut Thread {
    let idx = (cpu_num as usize) - 1;
    debug_assert!(idx < mp::SMP_MAX_CPUS - 1);
    debug_assert!(staging_idx < mp::SMP_MAX_CPUS - 1);
    // SAFETY: Caller guarantees `staging_idx < SMP_MAX_CPUS - 1` and exclusive access to this AP's
    // uniquely claimed `STAGING_SLOTS` entry.
    let slot = core::mem::take(unsafe { STAGING_SLOTS.slot_mut(staging_idx) });
    let thread = slot.thread;
    // SAFETY: `idx < SMP_MAX_CPUS - 1`, and `x86_bringup_aps` tore down `AP_INIT_SLOTS[idx]` under
    // `BOOTSTRAP_LOCK` before starting `cpu_num`; only `cpu_num` accesses `AP_INIT_SLOTS[idx]`
    // before clearing its bit in `APS_STILL_BOOTING`.
    let dst = unsafe { AP_INIT_SLOTS.slot_mut(idx) };
    debug_assert!(dst.thread.is_null() && dst.stack.base() == 0);
    *dst = slot;
    thread
}

/// Registers all of the CPUs in the system (`x86_init_smp`).
///
/// Must be called only once.
///
/// # Safety
///
/// The caller must ensure that `apic_ids` points to a live (not freed) allocation of `num_cpus`
/// valid APIC IDs (including the bootstrap processor) and that this function is called once during
/// single-threaded boot.
pub unsafe fn x86_init_smp(apic_ids: *const u32, num_cpus: u32) {
    assert!(num_cpus >= 1 && num_cpus <= u32::from(u8::MAX));
    // SAFETY: Caller guarantees `apic_ids` points to `num_cpus` valid APIC IDs.
    if unsafe { allocate_ap_structures(apic_ids, num_cpus as u8) }.is_err() {
        tracef!("Failed to allocate structures for APs");
        return;
    }

    // SAFETY: Single-threaded SMP initialization after AP structures are allocated.
    unsafe { lk_init_secondary_cpus(num_cpus - 1) };
}

/// Bring all of the specified APs up and hand them over to the kernel.
///
/// This function must not be called before `x86_init_smp`.
///
/// May be called by any running CPU. Due to requiring use of the very limited
/// low 1MB of memory, this function is not re-entrant. It should not be executed
/// more than once concurrently.
///
/// # Safety
///
/// - `apic_ids` must point to a live (not freed) allocation of at least `count` valid `u32`
///   elements (when `count > 0`), and `x86_init_smp` must already have completed.
/// - Must be called in a thread context where blocking (`thread::sleep_relative`) is permitted.
/// - The caller must serialize this call with every other start, hotplug, and unplug of the target
///   CPUs, and each target CPU must be fully stopped: either never started, or its previous
///   bootstrap thread has exited and switched off its stack and the CPU has halted.
pub unsafe fn x86_bringup_aps(apic_ids: *const u32, count: u32) -> Result<(), Status> {
    static APS_STILL_BOOTING: AtomicU32 = AtomicU32::new(0);

    // if being asked to bring up 0 cpus, move on
    if count == 0 {
        return Ok(());
    }
    if (count as usize) > mp::SMP_MAX_CPUS - 1 {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: Caller guarantees `apic_ids` points to `count` valid `u32` elements.
    let apic_ids_slice = unsafe { core::slice::from_raw_parts(apic_ids, count as usize) };

    // Sanity check the given ids
    let mut waiting_mask: cpu_mask_t = 0;
    for &apic_id in apic_ids_slice {
        let cpu = apic_id_to_cpu_num(apic_id);
        debug_assert!(cpu > 0 && (cpu as usize) < mp::SMP_MAX_CPUS);
        if cpu <= 0 || (cpu as usize) >= mp::SMP_MAX_CPUS {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if mp::is_cpu_online(cpu as cpu_num_t) {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        let mask = mp::cpu_num_to_mask(cpu as cpu_num_t);
        if (waiting_mask & mask) != 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        waiting_mask |= mask;
    }

    let entry64 = (&raw const X86_SECONDARY_CPU_LONG_MODE_ENTRY).addr();
    let (bootstrap_aperture, bootstrap_instr_ptr) = x86_bootstrap16_acquire(entry64)?;
    let mut cleanup_all = zr::defer(move || {
        for i in 0..(count as usize) {
            // SAFETY: `i < count <= SMP_MAX_CPUS - 1`, `BOOTSTRAP_LOCK` is held, and no AP was
            // started yet (`STAGING_SLOTS` are empty before the allocation loop below).
            let slot = unsafe { STAGING_SLOTS.slot_mut(i) };
            // SAFETY: `slot.thread` is null or was allocated via `Thread::create_empty` and never
            // entered by an AP, so it is off all lists and wait queues and unreferenced.
            let status = unsafe { slot.teardown() };
            debug_assert!(status.is_ok(), "staging stack teardown failed: {status:?}");
        }
        // SAFETY: `bootstrap_aperture` was acquired above and no AP was started yet.
        unsafe { x86_bootstrap16_release(bootstrap_aperture) };
    });

    // Tear down any bootstrap stack and thread left over from a previous start of these CPUs.
    let mut teardown_mask = waiting_mask;
    while teardown_mask != 0 {
        let cpu = remove_cpu_from_mask(&mut teardown_mask);
        let idx = (cpu as usize) - 1;
        // SAFETY: Every bit in `waiting_mask` was validated to satisfy `0 < cpu < SMP_MAX_CPUS`
        // above, and `BOOTSTRAP_LOCK` is held via `x86_bootstrap16_acquire` before any AP in
        // `waiting_mask` is started, so nothing else accesses `AP_INIT_SLOTS[idx]`.
        let slot = unsafe { AP_INIT_SLOTS.slot_mut(idx) };
        // SAFETY: The caller guarantees each target CPU is fully stopped (see `# Safety`): its
        // previous bootstrap thread (created via `Thread::create_empty`, or null on first start)
        // has exited, which removed it from `THREAD_LIST` without queuing a free DPC, and has
        // switched off `slot.stack`. So `slot.thread` is unreferenced and off all lists and wait
        // queues.
        unsafe { slot.teardown() }?;
    }

    APS_STILL_BOOTING.store(waiting_mask, Ordering::SeqCst);
    let bootstrap_data = bootstrap_aperture.cast::<X86ApBootstrapData>();

    // SAFETY: `bootstrap_data` points to the page-aligned 2nd page of the mapped bootstrap
    // aperture.
    unsafe {
        addr_of_mut!((*bootstrap_data).cpu_id_counter).write_unaligned(0);
        addr_of_mut!((*bootstrap_data).cpu_waiting_mask)
            .write_unaligned(core::ptr::addr_of!(APS_STILL_BOOTING));
        // Zero the per-CPU bootstrap entries so an AP that claims an index at or past `count`
        // reads a zero stack top rather than stale data from a previous bringup.
        core::ptr::write_bytes(addr_of_mut!((*bootstrap_data).per_cpu), 0, 1);
    }

    // Allocate kstacks and threads for all processors
    for i in 0..(count as usize) {
        let thread = Thread::create_empty().ok_or(Status::NO_MEMORY)?.as_ptr();
        // SAFETY: `i < count <= SMP_MAX_CPUS - 1`, `BOOTSTRAP_LOCK` is held, and no AP was started
        // yet.
        let slot = unsafe { STAGING_SLOTS.slot_mut(i) };
        debug_assert!(slot.thread.is_null() && slot.stack.base() == 0);
        // Store `thread` before `stack.init()` so `cleanup_all` deletes it if `init()` fails.
        slot.thread = thread;
        slot.stack.init()?;
        let kstack_top = slot.stack.top();
        // SAFETY: `i < count <= SMP_MAX_CPUS - 1`, and `bootstrap_data` is writable.
        unsafe {
            addr_of_mut!((*bootstrap_data).per_cpu[i].kstack_top).write_unaligned(kstack_top);
            addr_of_mut!((*bootstrap_data).per_cpu[i].staging_idx).write_unaligned(i);
        }
    }
    cleanup_all.cancel();

    // Memory fence to ensure all writes to the bootstrap region are
    // visible on the APs when they come up
    thread_memory_barrier();

    dprintf!(INFO, "booting apic ids: ");
    for &apic_id in apic_ids_slice {
        dprintf!(INFO, "{:#x} ", apic_id);
        apic_send_ipi(0, apic_id, ApicInterruptDeliveryMode::Init);
    }
    dprintf!(INFO, "\n");

    // Wait 10 ms and then send the startup signals
    let _ = thread::sleep_relative(DurationMono::from_millis(10));

    // Actually send the startups
    debug_assert!(bootstrap_instr_ptr.0 < MB && page::is_page_rounded(bootstrap_instr_ptr.0));
    let vec = (bootstrap_instr_ptr.0 >> page::SHIFT) as u8;
    // Try up to two times per CPU, as Intel 3A recommends.
    for _tries in 0..2 {
        for &apic_id in apic_ids_slice {
            // This will cause the APs to begin executing at
            // |bootstrap_instr_ptr| in physical memory.
            apic_send_ipi(vec, apic_id, ApicInterruptDeliveryMode::Startup);
        }

        if APS_STILL_BOOTING.load(Ordering::SeqCst) == 0 {
            break;
        }
        // Wait 1ms for cores to boot.  The docs recommend 200us between STARTUP
        // IPIs.
        let _ = thread::sleep_relative(DurationMono::from_millis(1));
    }

    // The docs recommend waiting 200us for cores to boot.  We do a bit more
    // work before the cores report in, so wait longer (up to 1 second).
    let mut tries_left = 200;
    while APS_STILL_BOOTING.load(Ordering::SeqCst) != 0 && tries_left > 0 {
        let _ = thread::sleep_relative(DurationMono::from_millis(5));
        tries_left -= 1;
    }

    let mut failed_aps = APS_STILL_BOOTING.swap(0, Ordering::SeqCst);
    if failed_aps != 0 {
        core::hint::cold_path();
        kprintln!("Failed to boot CPUs: mask {:x}", failed_aps);
        for &apic_id in apic_ids_slice {
            let cpu = apic_id_to_cpu_num(apic_id);
            let mask = mp::cpu_num_to_mask(cpu as cpu_num_t);
            if (failed_aps & mask) == 0 {
                continue;
            }

            // Shut the failed AP down
            apic_send_ipi(0, apic_id, ApicInterruptDeliveryMode::Init);

            // It shouldn't have been possible for it to have been in the scheduler...
            assert!(!scheduler::peek_is_active(cpu as cpu_num_t));

            // Make sure the CPU is not marked online
            // SAFETY: `cpu` is a valid CPU number (`> 0` and mapped from `apic_id`) that failed to
            // boot, is verified inactive in the scheduler above, and never enabled interrupts.
            unsafe { mp::set_cpu_offline(cpu as cpu_num_t) };

            failed_aps &= !mask;
        }
        debug_assert!(failed_aps == 0);

        // Leave `STAGING_SLOTS`, `bootstrap_aperture`, and `BOOTSTRAP_LOCK` held on timeout so a
        // delayed AP that races past the asynchronous INIT IPI above cannot observe freed stacks
        // or threads or a reused bootstrap region.
        return Err(Status::TIMED_OUT);
    }

    // Now that everything is booted, cleanup temporary structures, but keep the threads and stacks.
    // SAFETY: All APs have booted and transitioned off the bootstrap aperture; if any AP failed to
    // boot (`failed_aps != 0`), we returned early above without calling `x86_bootstrap16_release`
    // so a timed-out AP cannot have the bootstrap region reused underneath it.
    unsafe { x86_bootstrap16_release(bootstrap_aperture) };
    Ok(())
}
