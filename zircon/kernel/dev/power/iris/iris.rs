// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
//
// Ported from zircon/kernel/dev/power/iris/power.cc
//
// Iris SoC CPU Power and Performance Driver.
//
// Implements platform power lifecycle operations (reboot, shutdown, CPU on/off)
// and hardware Operating Performance Point (OPP) frequency scaling across Iris CPU domains.

#[cfg(ktest)]
mod tests;

use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::kernel::types::PAddr;
use crate::pdev_power::{
    ActivePowerLevelConfig, ControlInterface, IdlePowerModel, IdlePowerStateConfig, IdleStateFlags,
    PdevPowerOps, PowerCpuState, PowerDomainConfig, PowerRebootFlags, pdev_register_power,
    power_management_boot_boost_enabled, power_management_register_domains,
    power_management_rppm_enabled, power_management_set_rate_limits,
};
use crate::platform_rs::timer::{DurationMono, InstantMono, current_mono_time};
use crate::psci::{
    MAX_CPU_SUSPEND_STATES, PsciCpuSuspendState, PsciSuspendMode, psci_cpu_off, psci_cpu_on,
    psci_get_cpu_state, psci_get_cpu_suspend_states, psci_get_suspend_mode, psci_system_off,
    psci_system_reset_cold, psci_system_reset2_raw,
};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use debug::dprintf;
use kalloc::Box;
use kalloc::prelude::*;
use lazy_init::{LazyInit, NoCheck};
use regio::{MmioBank, Offset, RwSafe};
#[cfg(ktest)]
use unittest as _;
use zbi::ArmPsciCpuSuspendStateFlags;
use zx_status::Status;

// Vendor-specific (bit 31) SYSTEM_RESET2 reset type to request a warm reset on Iris.
const VENDOR_SPECIFIC_WARM_RESET_TYPE: u32 = 0x8000_0000;

const POWER_DOMAIN_COUNT: usize = 4;

/// CPUs in each power domain: Little (CPUs 0-1), Medium 1 (CPUs 2-4), Medium 2 (CPUs 5-6), and
/// Big (CPU 7).
const DOMAIN_CPU_MASKS: [u64; POWER_DOMAIN_COUNT] = [0x03, 0x1c, 0x60, 0x80];
zr::static_assert!(
    (DOMAIN_CPU_MASKS[0] | DOMAIN_CPU_MASKS[1] | DOMAIN_CPU_MASKS[2] | DOMAIN_CPU_MASKS[3]) == 0xff
);
zr::static_assert!(
    DOMAIN_CPU_MASKS[0].count_ones()
        + DOMAIN_CPU_MASKS[1].count_ones()
        + DOMAIN_CPU_MASKS[2].count_ones()
        + DOMAIN_CPU_MASKS[3].count_ones()
        == 8
);

/// Maximum number of PSCI `CPU_SUSPEND` idle states registered for each power domain. Bounds per-
/// domain heap allocation and linear governor scans across CPU, cluster, and system topologies.
const MAX_PSCI_IDLE_STATES: usize = 8;
/// Total per-domain idle states (WFI + PSCI states) must fit in `EnergyModel`'s `u8` state indices.
const MAX_DOMAIN_IDLE_STATES: usize = 1 + MAX_PSCI_IDLE_STATES;
zr::static_assert!(MAX_DOMAIN_IDLE_STATES <= u8::MAX as usize + 1);

const DSU_REG_OFFSET: Offset<u32, RwSafe> = Offset::new(0x00);
const DOMAIN0_REG_OFFSET: Offset<u32, RwSafe> = Offset::new(0x10);
const DOMAIN1_REG_OFFSET: Offset<u32, RwSafe> = Offset::new(0x18);
const DOMAIN2_REG_OFFSET: Offset<u32, RwSafe> = Offset::new(0x20);
const DOMAIN3_REG_OFFSET: Offset<u32, RwSafe> = Offset::new(0x28);
const OPP_REG_PHYS_BASE: PAddr = PAddr(0x200c_0780);
const OPP_BANK_SIZE: usize = 0x30;

/// DSU/TCI hardware OPP levels occupy 3..=23 (b/575647156). Lower OPP index = higher
/// frequency. When all clusters are at or below their idle floors (or have no active request above
/// the lowest coupled threshold), DSU/TCI drops to `DSU_IDLE_OPP` (`op21`, 400 MHz, matching the
/// platform soft minimum floor) instead of staying at its boot `op5`.
const DSU_IDLE_OPP: u32 = 21;
/// Firmware boot OPP for DSU/TCI (`op5`, 1996 MHz), held while boot boost is active.
const DSU_BOOT_OPP: u32 = 5;

/// Tracks whether boot boost is still holding CPU domains at their `boot_opp`s. Set in
/// `iris_power_init_early` when `power_management_boot_boost_enabled()` and cleared on the first
/// `iris_opp_set` for any domain that moves away from its `boot_opp`.
static BOOT_BOOST_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Virtual base pointer for the mapped `[OPP_REG_PHYS_BASE, OPP_REG_PHYS_BASE + OPP_BANK_SIZE)`
/// MMIO bank.
///
/// # Safety invariant
///
/// Any non-null pointer stored here must point to a valid, 4-byte-aligned `[ptr, ptr +
/// OPP_BANK_SIZE)` region of readable/writable 32-bit MMIO (or volatile mock storage in ktests)
/// that remains valid for all concurrent `get_opp_bank()` accesses.
static OPP_REG_BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());

const NO_REQUESTED_OPP: u64 = u64::MAX;

// The last OPP the kernel requested for each domain, or `NO_REQUESTED_OPP` if none has been
// requested yet. This is a record of the kernel's intent, not a cache of the hardware state: the
// PERF_STATE registers can be changed behind the kernel's back (e.g. CAP firmware re-initializes
// them when leaving S3), so every OPP set or get goes to the hardware and this value is only used
// to re-apply the kernel's intent after such events. See b/576640818.
static REQUESTED_OPPS: [AtomicU64; POWER_DOMAIN_COUNT] = [
    AtomicU64::new(NO_REQUESTED_OPP),
    AtomicU64::new(NO_REQUESTED_OPP),
    AtomicU64::new(NO_REQUESTED_OPP),
    AtomicU64::new(NO_REQUESTED_OPP),
];

/// Minimum hold duration before DSU/TCI scales down (8 ms = 125 Hz down-rate limit, matching
/// the 120 Hz frame interval / 125 Hz DSU update cadence to avoid mid-frame `op21` dips and
/// excessive CAP DVFS writes; see b/584849983). Upward transitions apply immediately so wakeups
/// and frame ramp-ups are not delayed.
const DSU_DOWN_HOLD_DURATION: DurationMono = DurationMono::from_millis(8);
const NO_DSU_OPP: u32 = u32::MAX;

static DSU_LAST_WRITTEN_OPP: AtomicU32 = AtomicU32::new(NO_DSU_OPP);
static DSU_HOLD_UNTIL_NS: AtomicI64 = AtomicI64::new(InstantMono::INFINITE_PAST.0);
static DSU_ARMED_DEADLINE_NS: AtomicI64 = AtomicI64::new(InstantMono::INFINITE_PAST.0);
static DSU_DOWN_TIMER_INIT_STARTED: AtomicBool = AtomicBool::new(false);
static DSU_DOWN_TIMER_INIT: AtomicBool = AtomicBool::new(false);
static DSU_DOWN_TIMER: LazyInit<Timer, NoCheck> = LazyInit::uninit();

fn dsu_down_timer() -> Option<Pin<&'static Timer>> {
    if !DSU_DOWN_TIMER_INIT.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: `DSU_DOWN_TIMER_INIT == true` was just observed with `Acquire` ordering, which is
    // only published after `init_pin` completes; `DSU_DOWN_TIMER` is pinned in static memory.
    Some(unsafe { Pin::new_unchecked(DSU_DOWN_TIMER.get_unchecked()) })
}

crate::ksync_kernel::declare_singleton_spinlock!(Domain0Lock);
crate::ksync_kernel::declare_singleton_spinlock!(Domain1Lock);
crate::ksync_kernel::declare_singleton_spinlock!(Domain2Lock);
crate::ksync_kernel::declare_singleton_spinlock!(Domain3Lock);
crate::ksync_kernel::declare_singleton_spinlock!(DsuLock);
crate::ksync_kernel::declare_singleton_spinlock!(DsuTimerLock);

/// Acquires the spinlock corresponding to `domain_index` and executes `f`.
fn with_domain_lock<R>(
    domain_index: usize,
    f: impl FnOnce() -> Result<R, Status>,
) -> Result<R, Status> {
    match domain_index {
        0 => {
            ksync::lock!(Domain0Lock::lock());
            f()
        }
        1 => {
            ksync::lock!(Domain1Lock::lock());
            f()
        }
        2 => {
            ksync::lock!(Domain2Lock::lock());
            f()
        }
        3 => {
            ksync::lock!(Domain3Lock::lock());
            f()
        }
        _ => Err(Status::INVALID_ARGS),
    }
}

/// Coupled CPU-to-DSU/TCI OPP entry. Ordered from lowest CPU OPP (highest frequency) to highest
/// CPU OPP (lowest frequency); the first entry with `cpu_opp <= max_cpu_opp` selects `dsu_opp`.
#[derive(Copy, Clone, Debug)]
struct DsuCoupledOpp {
    max_cpu_opp: u64,
    dsu_opp: u32,
}

/// Coupled latency frequency table for Little (Domain 0, floor_opp = 15), derived from the
/// platform devicetree latency DSU tables and hardware OPP mapping (b/575647156, b/584849983):
///   opp <= 5 -> op13, 6 -> op15, 7 -> op16, <= 9 -> op17, <= 11 -> op18, <= 14 -> op19
///
/// Note: in the platform table, Little's `floor_opp` (15) would map to `op19`, but
/// `coupled_dsu_opp_for_domain` intentionally treats `opp >= floor_opp` as idle (`op21`) because
/// RPPM never requests below `floor_opp` and there is no cluster-idle signal yet (b/578185671).
const DSU_TABLE_LITTLE: &[DsuCoupledOpp] = &[
    DsuCoupledOpp { max_cpu_opp: 5, dsu_opp: 13 },
    DsuCoupledOpp { max_cpu_opp: 6, dsu_opp: 15 },
    DsuCoupledOpp { max_cpu_opp: 7, dsu_opp: 16 },
    DsuCoupledOpp { max_cpu_opp: 9, dsu_opp: 17 },
    DsuCoupledOpp { max_cpu_opp: 11, dsu_opp: 18 },
    DsuCoupledOpp { max_cpu_opp: 14, dsu_opp: 19 },
];

/// Coupled latency frequency table for Medium 1 & 2 (Domains 1 & 2, floor_opp = 20):
///   opp <= 1 -> op8, <= 3 -> op9, 4 -> op10, <= 7 -> op12, <= 10 -> op13, 11 -> op16,
///   <= 15 -> op17, <= 18 -> op19, 19 -> op20
const DSU_TABLE_MID: &[DsuCoupledOpp] = &[
    DsuCoupledOpp { max_cpu_opp: 1, dsu_opp: 8 },
    DsuCoupledOpp { max_cpu_opp: 3, dsu_opp: 9 },
    DsuCoupledOpp { max_cpu_opp: 4, dsu_opp: 10 },
    DsuCoupledOpp { max_cpu_opp: 7, dsu_opp: 12 },
    DsuCoupledOpp { max_cpu_opp: 10, dsu_opp: 13 },
    DsuCoupledOpp { max_cpu_opp: 11, dsu_opp: 16 },
    DsuCoupledOpp { max_cpu_opp: 15, dsu_opp: 17 },
    DsuCoupledOpp { max_cpu_opp: 18, dsu_opp: 19 },
    DsuCoupledOpp { max_cpu_opp: 19, dsu_opp: 20 },
];

/// Coupled latency frequency table for Big (Domain 3, floor_opp = 21):
///   opp <= 3 -> op5, <= 5 -> op8, <= 8 -> op10, <= 11 -> op12, <= 13 -> op14, 14 -> op15,
///   <= 16 -> op16, 17 -> op17, 18 -> op18, <= 20 -> op19
const DSU_TABLE_BIG: &[DsuCoupledOpp] = &[
    DsuCoupledOpp { max_cpu_opp: 3, dsu_opp: 5 },
    DsuCoupledOpp { max_cpu_opp: 5, dsu_opp: 8 },
    DsuCoupledOpp { max_cpu_opp: 8, dsu_opp: 10 },
    DsuCoupledOpp { max_cpu_opp: 11, dsu_opp: 12 },
    DsuCoupledOpp { max_cpu_opp: 13, dsu_opp: 14 },
    DsuCoupledOpp { max_cpu_opp: 14, dsu_opp: 15 },
    DsuCoupledOpp { max_cpu_opp: 16, dsu_opp: 16 },
    DsuCoupledOpp { max_cpu_opp: 17, dsu_opp: 17 },
    DsuCoupledOpp { max_cpu_opp: 18, dsu_opp: 18 },
    DsuCoupledOpp { max_cpu_opp: 20, dsu_opp: 19 },
];

#[derive(Copy, Clone, Debug)]
struct DomainInfo {
    opp_count: u32,
    mmio_offset: u32,
    boot_opp: u64,
    floor_opp: u64,
    reg_offset: Offset<u32, RwSafe>,
    dsu_table: &'static [DsuCoupledOpp],
}

const DOMAIN_INFOS: [DomainInfo; 4] = [
    // Domain 0 (Little)
    DomainInfo {
        opp_count: 22,
        mmio_offset: 2,
        boot_opp: 8,
        floor_opp: 15,
        reg_offset: DOMAIN0_REG_OFFSET,
        dsu_table: DSU_TABLE_LITTLE,
    },
    // Domain 1 (Medium 1):
    DomainInfo {
        opp_count: 24,
        mmio_offset: 0,
        boot_opp: 11,
        floor_opp: 20,
        reg_offset: DOMAIN1_REG_OFFSET,
        dsu_table: DSU_TABLE_MID,
    },
    // Domain 2 (Medium 2):
    DomainInfo {
        opp_count: 24,
        mmio_offset: 0,
        boot_opp: 11,
        floor_opp: 20,
        reg_offset: DOMAIN2_REG_OFFSET,
        dsu_table: DSU_TABLE_MID,
    },
    // Domain 3 (Big):
    DomainInfo {
        opp_count: 23,
        mmio_offset: 1,
        boot_opp: 10,
        floor_opp: 21,
        reg_offset: DOMAIN3_REG_OFFSET,
        dsu_table: DSU_TABLE_BIG,
    },
];

const _: () = {
    assert!(DOMAIN_INFOS.len() == POWER_DOMAIN_COUNT);

    // Verify the OPP bank is 4-byte aligned and stays within a single 4 KiB peripheral page.
    assert!(OPP_REG_PHYS_BASE.0.is_multiple_of(4));
    assert!((OPP_REG_PHYS_BASE.0 & 0xfff) + OPP_BANK_SIZE <= 0x1000);

    // Verify all register offsets are 4-byte aligned, in bounds, and pairwise disjoint.
    let offsets = [
        DSU_REG_OFFSET.value,
        DOMAIN_INFOS[0].reg_offset.value,
        DOMAIN_INFOS[1].reg_offset.value,
        DOMAIN_INFOS[2].reg_offset.value,
        DOMAIN_INFOS[3].reg_offset.value,
    ];
    let mut i = 0;
    while i < offsets.len() {
        assert!(offsets[i].is_multiple_of(4));
        assert!(offsets[i] + core::mem::size_of::<u32>() <= OPP_BANK_SIZE);
        let mut j = i + 1;
        while j < offsets.len() {
            assert!(offsets[i] != offsets[j]);
            j += 1;
        }
        i += 1;
    }
};

/// Returns the coupled DSU/TCI OPP required by `domain_index` at `opp`, or `None` if the domain
/// is uninitialized (`NO_REQUESTED_OPP`) or out of range.
///
/// Drops to `Some(DSU_IDLE_OPP)` when `opp >= floor_opp` (at or slower than the floor frequency).
fn coupled_dsu_opp_for_domain(domain_index: usize, opp: u64) -> Option<u32> {
    let info = DOMAIN_INFOS.get(domain_index)?;
    if opp == NO_REQUESTED_OPP {
        return None;
    }
    if opp >= info.floor_opp {
        return Some(DSU_IDLE_OPP);
    }
    for entry in info.dsu_table {
        if opp <= entry.max_cpu_opp {
            return Some(entry.dsu_opp);
        }
    }
    Some(DSU_IDLE_OPP)
}

fn reset_dsu_hold_state() {
    ksync::lock!(DsuLock::lock());
    DSU_LAST_WRITTEN_OPP.store(NO_DSU_OPP, Ordering::Release);
    DSU_HOLD_UNTIL_NS.store(InstantMono::INFINITE_PAST.0, Ordering::Release);
}

#[cfg(ktest)]
fn disable_and_cancel_dsu_down_timer_for_test() -> bool {
    ksync::lock!(DsuTimerLock::lock());
    let timer = dsu_down_timer();
    let prev = DSU_DOWN_TIMER_INIT.swap(false, Ordering::SeqCst);
    if let Some(timer) = timer {
        timer.cancel();
    }
    DSU_ARMED_DEADLINE_NS.store(InstantMono::INFINITE_PAST.0, Ordering::Release);
    prev
}

fn handle_dsu_down_timer_with(
    now_fn: impl FnOnce() -> InstantMono,
    rearm_fn: impl FnOnce(InstantMono),
) {
    DSU_ARMED_DEADLINE_NS.store(InstantMono::INFINITE_PAST.0, Ordering::Release);
    if let Ok(Some(deadline)) = update_dsu_opp_with(now_fn) {
        DSU_ARMED_DEADLINE_NS.store(deadline.0, Ordering::Release);
        rearm_fn(deadline);
    }
}

#[cfg(ktest)]
fn handle_dsu_down_timer_at(now: InstantMono, rearm_fn: impl FnOnce(InstantMono)) {
    handle_dsu_down_timer_with(|| now, rearm_fn);
}

/// Timer callback for deferred DSU/TCI down-scaling.
///
/// # Safety
///
/// Must only be invoked by the kernel timer subsystem as `DSU_DOWN_TIMER`'s callback (with
/// interrupts disabled and neither `DsuLock` nor `TimerLock` held on the current CPU).
unsafe extern "C" fn dsu_down_timer_cb(
    _timer: *mut Timer,
    _now: i64,
    _arg: *mut core::ffi::c_void,
) {
    if !DSU_DOWN_TIMER_INIT.load(Ordering::Acquire) {
        return;
    }
    handle_dsu_down_timer_with(current_mono_time, |deadline| {
        let Some(timer) = dsu_down_timer() else {
            return;
        };
        // SAFETY: Called from inside `dsu_down_timer_cb` on the active timer's CPU
        // (`Timer::set_oneshot` / `Timer::set_deadline` handles concurrent `cancel()`),
        // `dsu_down_timer()` verified `DSU_DOWN_TIMER_INIT`, and `DsuTimerLock` serializes
        // external callers.
        unsafe {
            timer.set_oneshot(deadline.0, dsu_down_timer_cb, core::ptr::null_mut());
        }
    });
}

fn arm_dsu_down_timer_with(deadline: InstantMono, arm_fn: impl FnOnce(InstantMono)) {
    if DSU_ARMED_DEADLINE_NS.load(Ordering::Acquire) == deadline.0 {
        return;
    }
    ksync::lock!(DsuTimerLock::lock());
    if DSU_ARMED_DEADLINE_NS.load(Ordering::Acquire) == deadline.0 {
        return;
    }
    arm_fn(deadline);
    DSU_ARMED_DEADLINE_NS.store(deadline.0, Ordering::Release);
}

fn arm_dsu_down_timer(deadline: InstantMono) {
    let Some(timer) = dsu_down_timer() else {
        return;
    };
    arm_dsu_down_timer_with(deadline, |dl| {
        timer.cancel();
        // SAFETY: `dsu_down_timer()` verified `DSU_DOWN_TIMER_INIT`, `DsuTimerLock` serializes
        // external callers, and calling `cancel()` first ensures the timer is neither in a timer
        // list nor active on another CPU before `set_oneshot()` re-arms it.
        unsafe {
            timer.set_oneshot(dl.0, dsu_down_timer_cb, core::ptr::null_mut());
        }
    });
}

/// Computes the aggregate DSU/TCI OPP across all domains from `REQUESTED_OPPS` and writes it to
/// `DSU_REG_OFFSET` (`0x200c_0780`), enforcing an asymmetric 8 ms down-scale hold.
///
/// Upward transitions (`target < last_written`) and boot boost apply immediately; downward
/// transitions (`target > last_written`) are deferred until `now >= hold_until`, returning the
/// deadline at which a deferred update should run.
fn update_dsu_opp_with(
    now_fn: impl FnOnce() -> InstantMono,
) -> Result<Option<InstantMono>, Status> {
    ksync::lock!(DsuLock::lock());
    let now = now_fn();
    let Some(bank) = get_opp_bank() else {
        return Err(Status::BAD_STATE);
    };

    let boot_boost = BOOT_BOOST_ACTIVE.load(Ordering::Acquire);
    let target_dsu_opp = if boot_boost {
        DSU_BOOT_OPP
    } else {
        let mut min_opp: Option<u32> = None;
        for (domain_index, requested) in REQUESTED_OPPS.iter().enumerate() {
            // `Acquire` suffices without `SeqCst`: each `REQUESTED_OPPS[i]` is stored with
            // `Release` under `Domain{0..3}Lock`, and every caller invokes `update_dsu_opp()` after
            // `set_domain_opp()`, so `DsuLock`'s release-acquire chain orders all prior stores
            // before the final `DsuLock` holder's loads.
            let opp = requested.load(Ordering::Acquire);
            if let Some(dsu_opp) = coupled_dsu_opp_for_domain(domain_index, opp) {
                // Lower OPP index = higher frequency, so take the minimum across all domains.
                min_opp = Some(min_opp.map_or(dsu_opp, |cur| cur.min(dsu_opp)));
            }
        }
        // Leave DSU hardware and hold state untouched if no domain has a requested OPP yet.
        let Some(min_opp) = min_opp else {
            return Ok(None);
        };
        min_opp
    };

    let last_opp = DSU_LAST_WRITTEN_OPP.load(Ordering::Acquire);
    let hold_until = InstantMono(DSU_HOLD_UNTIL_NS.load(Ordering::Acquire));
    if !boot_boost && last_opp != NO_DSU_OPP {
        if target_dsu_opp == last_opp {
            return Ok(None);
        }
        if target_dsu_opp > last_opp && now < hold_until {
            return Ok(Some(hold_until));
        }
    }

    // SAFETY: `DSU_REG_OFFSET` names a register of the OPP block, accesses to which never
    // trap and to which any written value is sound.
    let reg = unsafe { bank.at(DSU_REG_OFFSET) };
    // Unchanged non-boot-boost targets returned early above so they do not extend
    // `DSU_HOLD_UNTIL_NS`; `system_resume()` clears `DSU_LAST_WRITTEN_OPP` to force a rewrite.
    reg.write(target_dsu_opp);
    DSU_LAST_WRITTEN_OPP.store(target_dsu_opp, Ordering::Release);
    let next_hold = now + DSU_DOWN_HOLD_DURATION;
    DSU_HOLD_UNTIL_NS.store(next_hold.0, Ordering::Release);
    Ok(None)
}

#[cfg(ktest)]
fn update_dsu_opp_at(now: InstantMono) -> Result<Option<InstantMono>, Status> {
    update_dsu_opp_with(|| now)
}

/// Computes the aggregate DSU/TCI OPP across all domains from `REQUESTED_OPPS` and writes it to
/// `DSU_REG_OFFSET` (`0x200c_0780`), arming a deferred timer if a downward step is held.
fn update_dsu_opp() -> Result<(), Status> {
    if let Some(deadline) = update_dsu_opp_with(current_mono_time)? {
        arm_dsu_down_timer(deadline);
    }
    Ok(())
}

/// Reboots the system via PSCI cold reset or vendor-specific warm reset for panic.
extern "C" fn iris_reboot(flags: PowerRebootFlags) -> Result<(), Status> {
    match flags {
        PowerRebootFlags::Normal | PowerRebootFlags::Bootloader | PowerRebootFlags::Recovery => {
            dprintf!(INFO, "Iris reboot: performing cold reset\n");
            psci_system_reset_cold()
        }
        PowerRebootFlags::Panic => {
            dprintf!(INFO, "Iris panic reboot: performing warm reset\n");
            // On Iris VENDOR_SPECIFIC_WARM_RESET_TYPE ignores the cookie parameter.
            psci_system_reset2_raw(VENDOR_SPECIFIC_WARM_RESET_TYPE, 0)
        }
    }
}

/// Shuts down the system via PSCI system off call.
extern "C" fn iris_shutdown() -> Result<(), Status> {
    psci_system_off()
}

/// Powers off the calling CPU core via PSCI cpu off call.
extern "C" fn iris_cpu_off() -> Result<(), Status> {
    psci_cpu_off()
}

/// Powers on the CPU core with the specified hardware ID via PSCI.
extern "C" fn iris_cpu_on(hw_cpu_id: u64, entry: u64, context: u64) -> Result<(), Status> {
    // SAFETY: `PdevPowerOps::cpu_on` callers (via `power_cpu_on`) supply the kernel secondary
    // entry physical address and bootstrap context (or operator-authorized console arguments).
    unsafe { psci_cpu_on(hw_cpu_id, entry, context) }
}

/// Retrieves the current power state of the CPU core with the specified hardware ID.
extern "C" fn iris_get_cpu_state(
    hw_cpu_id: u64,
    out_state: *mut PowerCpuState,
) -> Result<(), Status> {
    if out_state.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let state = psci_get_cpu_state(hw_cpu_id)?;
    // SAFETY: `out_state` was checked non-null above, and `PdevPowerOps::get_cpu_state` callers
    // supply a pointer valid for writes of `PowerCpuState`.
    unsafe { out_state.write(state) };
    Ok(())
}

/// Helper function to construct a `regio::MmioBank` for the OPP register block.
fn get_opp_bank() -> Option<MmioBank<u32>> {
    let base = OPP_REG_BASE.load(Ordering::Acquire);
    if base.is_null() {
        return None;
    }
    // SAFETY: `OPP_REG_BASE`'s safety invariant guarantees `[base, base + OPP_BANK_SIZE)` lies
    // within a single valid 4 KiB peripheral page mapping (checked by the compile-time
    // `(OPP_REG_PHYS_BASE.0 & 0xfff) + OPP_BANK_SIZE <= 0x1000` assertion above) that remains
    // mapped for the kernel's lifetime (or for the duration of `MockOppBankGuard` in ktests).
    Some(unsafe { MmioBank::new(base.expose_provenance(), OPP_BANK_SIZE) })
}

/// Programs the PERF_STATE register for a single CPU power domain without updating DSU/TCI.
fn set_domain_opp(domain_id: u32, opp: u64) -> Result<(), Status> {
    let Ok(domain_index) = usize::try_from(domain_id) else {
        return Err(Status::INVALID_ARGS);
    };
    let Some(info) = DOMAIN_INFOS.get(domain_index) else {
        return Err(Status::INVALID_ARGS);
    };
    if opp >= info.opp_count as u64 {
        return Err(Status::INVALID_ARGS);
    }

    // Clamp the requested OPP to the hardware floor OPP as driver-level defense in depth.
    let opp = opp.min(info.floor_opp);

    // Always write the hardware, even if the requested OPP matches the last request. The
    // PERF_STATE register is not exclusively owned by the kernel (see `REQUESTED_OPPS`), so
    // skipping writes based on remembered state can silently leave the domain at the wrong OPP.
    // Redundant writes are cheap: the GIA only interrupts the CAP firmware when PERF_STATE
    // differs from the current DVFS state.
    with_domain_lock(domain_index, || {
        let Some(bank) = get_opp_bank() else {
            return Err(Status::BAD_STATE);
        };

        let mmio_opp = (opp as u32) + info.mmio_offset;
        // SAFETY: `info.reg_offset` names a register of the OPP block, accesses to which never
        // trap and to which any written value is sound.
        let reg = unsafe { bank.at(info.reg_offset) };
        reg.write(mmio_opp);
        REQUESTED_OPPS[domain_index].store(opp, Ordering::Release);
        Ok(())
    })
}

/// Sets the active Operating Performance Point (OPP) for `domain_id` and optionally co-scales
/// the shared DSU/TCI OPP.
fn iris_opp_set_inner(domain_id: u32, opp: u64, co_scale_dsu: bool) -> Result<(), Status> {
    set_domain_opp(domain_id, opp)?;
    if BOOT_BOOST_ACTIVE.load(Ordering::Acquire)
        && let Some(info) = usize::try_from(domain_id).ok().and_then(|i| DOMAIN_INFOS.get(i))
        && opp != info.boot_opp
    {
        BOOT_BOOST_ACTIVE.store(false, Ordering::Release);
    }
    if co_scale_dsu { update_dsu_opp() } else { Ok(()) }
}

/// Sets the active Operating Performance Point (OPP) for the specified power domain and, when RPPM
/// is enabled, co-scales the shared DSU/TCI OPP.
extern "C" fn iris_opp_set(domain_id: u32, opp: u64) -> Result<(), Status> {
    // Only co-scale DSU/TCI when RPPM is enabled; otherwise userspace owns the cluster registers
    // and console `power opp set` calls should not drop DSU based on stale `REQUESTED_OPPS`.
    iris_opp_set_inner(domain_id, opp, power_management_rppm_enabled())
}

/// Retrieves the active Operating Performance Point (OPP) for the specified power domain.
extern "C" fn iris_opp_get(domain_id: u32, out_opp: *mut u64) -> Result<(), Status> {
    if out_opp.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let Ok(domain_index) = usize::try_from(domain_id) else {
        return Err(Status::INVALID_ARGS);
    };
    let Some(info) = DOMAIN_INFOS.get(domain_index) else {
        return Err(Status::INVALID_ARGS);
    };

    // Always read the hardware rather than remembered state; see `iris_opp_set`.
    with_domain_lock(domain_index, || {
        let Some(bank) = get_opp_bank() else {
            return Err(Status::BAD_STATE);
        };

        // SAFETY: `info.reg_offset` names a register of the OPP block, accesses to which never
        // trap and to which any written value is sound.
        let reg = unsafe { bank.at(info.reg_offset) };
        let raw_val = reg.read();
        let opp = raw_val.saturating_sub(info.mmio_offset) as u64;
        // SAFETY: `out_opp` was checked non-null above.
        unsafe {
            *out_opp = opp;
        }
        Ok(())
    })
}

/// Retrieves the number of supported OPP control domains.
extern "C" fn iris_opp_get_domain_count(out_count: *mut usize) -> Result<(), Status> {
    if out_count.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `out_count` was checked non-null above.
    unsafe {
        *out_count = POWER_DOMAIN_COUNT;
    }
    Ok(())
}

/// Re-applies the kernel's last requested OPP to every domain (and the coupled DSU/TCI OPP)
/// after returning from system suspend.
///
/// Leaving S3 cold-boots SSWRP_CPU, and the CAP M0 firmware's `cpu_dvfs_init()` rewrites the
/// PERF_STATE registers with its own initial OPPs. The kernel scheduler's power level bookkeeping
/// still reflects the OPPs it requested before suspend and will not issue a new request until
/// demand crosses a level boundary, so without this the domains would run at the firmware OPPs
/// for an unbounded time. Rewriting the requested OPPs brings the hardware back in line with the
/// scheduler's bookkeeping.
///
/// Domains that have never had an OPP requested are left alone; DSU/TCI is updated once if at
/// least one domain has a requested OPP.
extern "C" fn iris_system_resume() -> Result<(), Status> {
    system_resume(power_management_rppm_enabled())
}

fn system_resume(rppm_enabled: bool) -> Result<(), Status> {
    let mut result = Ok(());
    let mut any_restored = false;
    for (domain_index, requested) in REQUESTED_OPPS.iter().enumerate() {
        let opp = requested.load(Ordering::Acquire);
        if opp == NO_REQUESTED_OPP {
            continue;
        }
        any_restored = true;
        if let Err(status) = set_domain_opp(domain_index as u32, opp) {
            dprintf!(
                CRITICAL,
                "POWER: Failed to restore iris domain {} OPP {} on resume: {}\n",
                domain_index,
                opp,
                status.into_raw()
            );
            // Keep going so the remaining domains are still restored; report the first error.
            if result.is_ok() {
                result = Err(status);
            }
        }
    }
    // Only co-scale DSU/TCI when the kernel scheduler owns the PERF_STATE registers. Without
    // RPPM, the userspace cpufreq driver writes them directly and DSU would otherwise stay pinned
    // at `op12` instead of firmware `op5`.
    if any_restored && rppm_enabled {
        reset_dsu_hold_state();
        if let Err(status) = update_dsu_opp() {
            dprintf!(
                CRITICAL,
                "POWER: Failed to restore iris DSU/TCI OPP on resume: {}\n",
                status.into_raw()
            );
            if result.is_ok() {
                result = Err(status);
            }
        }
    }
    result
}

static IRIS_POWER_OPS: PdevPowerOps = PdevPowerOps {
    reboot: Some(iris_reboot),
    shutdown: Some(iris_shutdown),
    cpu_off: Some(iris_cpu_off),
    cpu_on: Some(iris_cpu_on),
    get_cpu_state: Some(iris_get_cpu_state),
    opp_set: Some(iris_opp_set),
    opp_get: Some(iris_opp_get),
    opp_get_domain_count: Some(iris_opp_get_domain_count),
    system_resume: Some(iris_system_resume),
    system_suspend: None,
};

/// Early initialization hook for Iris power management and OPP register bank.
pub fn iris_power_init_early() {
    dprintf!(INFO, "POWER: registering iris power hooks\n");
    // Retrieves the mapped virtual address for the OPP peripheral block.
    let vaddr = crate::arch_rs::arm64::periph_paddr_to_vaddr(OPP_REG_PHYS_BASE)
        .map_or(core::ptr::null_mut(), |v| core::ptr::with_exposed_provenance_mut::<u32>(v.0));
    OPP_REG_BASE.store(vaddr, Ordering::Release);

    if !DSU_DOWN_TIMER_INIT_STARTED.swap(true, Ordering::Relaxed) {
        // SAFETY: Guarded by `DSU_DOWN_TIMER_INIT_STARTED` so `DSU_DOWN_TIMER` is initialized at
        // most once in static storage.
        let Ok(()) =
            unsafe { Pin::static_ref(&DSU_DOWN_TIMER).init_pin(Timer::init(ZX_CLOCK_MONOTONIC)) };
        DSU_DOWN_TIMER_INIT.store(true, Ordering::Release);
    }

    for (domain_id, info) in DOMAIN_INFOS.iter().enumerate() {
        let _ = set_domain_opp(domain_id as u32, info.boot_opp);
    }
    // Only co-scale DSU/TCI when RPPM is enabled; otherwise the userspace cpufreq driver owns the
    // CPU cluster registers and kernel-side DSU scaling would pin DSU at `op12` instead of `op5`.
    if power_management_rppm_enabled() {
        if power_management_boot_boost_enabled() {
            BOOT_BOOST_ACTIVE.store(true, Ordering::Release);
        }
        let _ = update_dsu_opp();
    }

    pdev_register_power(&IRIS_POWER_OPS);
}

fn zbi_domains_complete(domains: &[zbi::CpuEnergyModelDomain]) -> bool {
    domains.len() >= POWER_DOMAIN_COUNT
        && domains[..POWER_DOMAIN_COUNT].iter().all(|d| d.opp_count > 0)
}

/// Formatted ASCII diagnostic name (`"PSCI_CPU_0x..."` or `"PSCI_DOMAIN_0x..."`, at most 22 bytes)
/// borrowed by [`IdlePowerStateConfig::diagnostic_name`] until [`EnergyModel`] copies it inline.
#[derive(Clone, Copy)]
struct IdleNameBuf([u8; 24]);

impl IdleNameBuf {
    const EMPTY: Self = Self([0; 24]);

    fn set_psci_name(&mut self, targets_domain: bool, power_state: u32) -> &str {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let prefix: &[u8] = if targets_domain { b"PSCI_DOMAIN_0x" } else { b"PSCI_CPU_0x" };
        self.0[..prefix.len()].copy_from_slice(prefix);
        let mut cursor = prefix.len();
        let nibbles = (32 - power_state.leading_zeros()).div_ceil(4).max(1) as usize;
        for shift_idx in (0..nibbles).rev() {
            let nibble = ((power_state >> (shift_idx * 4)) & 0xf) as usize;
            self.0[cursor] = HEX[nibble];
            cursor += 1;
        }
        core::str::from_utf8(&self.0[..cursor]).unwrap_or("PSCI")
    }
}

/// Active OPP levels and idle states for one power domain.
struct DomainEnergyModel<'a> {
    active_levels: Box<[ActivePowerLevelConfig<'static>]>,
    idle_states: Box<[IdlePowerStateConfig<'a>]>,
}

/// Builds the active OPP levels and idle states for the power domain at `domain_index`, whose
/// CPUs are `cpu_mask`, from its ZBI OPPs and the PSCI idle states that every CPU in `cpu_mask`
/// may enter (excluding `TARGETS_POWER_DOMAIN` states when `allow_domain_states` is false).
fn build_domain_energy_model<'a>(
    domain_index: usize,
    domain: &zbi::CpuEnergyModelDomain,
    cpu_mask: u64,
    psci_states: &[PsciCpuSuspendState],
    allow_domain_states: bool,
    name_bufs: &'a mut [IdleNameBuf; MAX_PSCI_IDLE_STATES],
) -> Option<DomainEnergyModel<'a>> {
    let floor_opp = DOMAIN_INFOS.get(domain_index).map(|info| info.floor_opp).unwrap_or(u64::MAX);

    let num_opps = (domain.opp_count as usize)
        .min(domain.opps.len())
        .min(zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize);

    // Sort a 32-byte index array in ascending order of `(frequency_khz, capacity)` via insertion
    // sort so power levels are non-decreasing in processing rate regardless of ZBI input order,
    // without allocating a 640-byte `[CpuEnergyModelOpp; 32]` copy or `quicksort` scratch frame on
    // the kernel stack.
    let mut sorted_indices = [0u8; zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize];
    for i in 0..num_opps {
        let mut j = i;
        let key = {
            let opp = &domain.opps[i];
            (opp.frequency_khz, opp.capacity)
        };
        while j > 0 {
            let prev_opp = &domain.opps[sorted_indices[j - 1] as usize];
            if (prev_opp.frequency_khz, prev_opp.capacity) <= key {
                break;
            }
            sorted_indices[j] = sorted_indices[j - 1];
            j -= 1;
        }
        sorted_indices[j] = i as u8;
    }
    let sorted_indices_slice = &sorted_indices[..num_opps];

    // First pass: count how many active OPP levels satisfy the floor OPP threshold.
    // Iris hardware OPP index 0 corresponds to the fastest OPP, and index num_opps - 1
    // corresponds to the slowest OPP. Since sorted_indices_slice is ascending (idx 0 = slowest),
    // the hardware control argument is mapped as (num_opps - 1 - idx).
    let mut valid_opp_count = 0usize;
    for idx in 0..sorted_indices_slice.len() {
        let control_arg = (num_opps - 1 - idx) as u64;
        if control_arg <= floor_opp {
            valid_opp_count += 1;
        }
    }

    // Allocate filtered active OPP levels directly on the kernel heap rather than maintaining a
    // transient stack array.
    let mut uninit_active =
        Box::<[ActivePowerLevelConfig<'static>]>::try_new_uninit_slice(valid_opp_count).ok()?;

    if let Some(&last_opp_idx) = sorted_indices_slice.last() {
        let max_freq = u64::from(domain.opps[last_opp_idx as usize].frequency_khz);
        let mut write_idx = 0usize;
        for (idx, &opp_idx) in sorted_indices_slice.iter().enumerate() {
            let control_arg = (num_opps - 1 - idx) as u64;

            // Filter out power levels below the hardware floor OPP (i.e. control_arg > floor_opp).
            // Operating below this floor causes UFS storage controller and interconnect stalls.
            if control_arg > floor_opp {
                continue;
            }

            let opp = &domain.opps[opp_idx as usize];
            let rate = if opp.capacity > 0 {
                opp.capacity as u64
            } else if max_freq > 0 {
                u64::from(opp.frequency_khz)
                    .saturating_mul(domain.max_rate)
                    .div_ceil(max_freq)
                    .max(1)
            } else {
                1
            };
            let power_nw = if opp.power_uw > 0 {
                u64::from(opp.power_uw) * 1_000
            } else {
                rate.saturating_mul(200_000).saturating_add(10_000_000)
            };
            let static_power_nw = u64::from(opp.static_power_uw) * 1_000;

            uninit_active[write_idx].write(ActivePowerLevelConfig {
                options: 0,
                processing_rate: rate,
                frequency_khz: opp.frequency_khz,
                active_power_nw: power_nw,
                static_power_nw,
                control_interface: ControlInterface::CpuDriver,
                control_argument: control_arg,
                diagnostic_name: "OPP",
            });
            write_idx += 1;
        }
        debug_assert_eq!(write_idx, valid_opp_count);
    }

    // Select the PSCI idle states with explicit CPU topology masks that every CPU in the domain
    // may enter, skipping unmapped boot-shim fallback masks (`cpu_mask_is_fallback`) and omitting
    // domain-targeted states when PSCI OS-initiated suspend mode is disabled
    // (`!allow_domain_states`). If multiple entries on the domain share a `power_state`, merge
    // their flags, domain `cpu_mask`s, and worst-case latencies and residency, then keep up to
    // `MAX_PSCI_IDLE_STATES` states (power-down states first, shallowest first within each class)
    // ordered for `EnergyModel`.
    let mut psci_idle_states = [PsciCpuSuspendState::EMPTY; MAX_CPU_SUSPEND_STATES];
    let mut num_psci_idle_states = 0usize;
    for state in psci_states {
        if state.cpu_mask_is_fallback || cpu_mask == 0 || (state.cpu_mask & cpu_mask) != cpu_mask {
            continue;
        }
        if let Some(retained) = psci_idle_states[..num_psci_idle_states]
            .iter_mut()
            .find(|retained| retained.power_state == state.power_state)
        {
            // Only union `cpu_mask` across domain-targeted entries (where `cpu_mask` means "CPUs
            // that must all be idle"); a per-CPU entry's `cpu_mask` only indicates which CPUs may
            // enter the state and must not widen a domain state's required-idle scope.
            let retained_targets_domain =
                retained.flags.contains(ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN);
            let state_targets_domain =
                state.flags.contains(ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN);
            match (retained_targets_domain, state_targets_domain) {
                (true, true) | (false, false) => retained.cpu_mask |= state.cpu_mask,
                (false, true) => retained.cpu_mask = state.cpu_mask,
                (true, false) => {}
            }
            retained.flags |= state.flags;
            retained.is_powerdown |= state.is_powerdown;
            retained.entry_latency_us = retained.entry_latency_us.max(state.entry_latency_us);
            retained.exit_latency_us = retained.exit_latency_us.max(state.exit_latency_us);
            retained.min_residency_us = retained.min_residency_us.max(state.min_residency_us);
        } else if num_psci_idle_states < psci_idle_states.len() {
            psci_idle_states[num_psci_idle_states] = *state;
            num_psci_idle_states += 1;
        }
    }
    // After merging duplicate `power_state`s, omit domain-targeted entries when OS-initiated
    // suspend mode is disabled and drop uncharacterized zero-residency entries (which otherwise
    // claim 0 ns break-even or sort `!is_powerdown` `ArmPsci` ahead of `ARM_WFI` in `EnergyModel`).
    let mut kept = 0usize;
    for i in 0..num_psci_idle_states {
        let state = psci_idle_states[i];
        let targets_domain =
            state.flags.contains(ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN);
        if !allow_domain_states && targets_domain {
            continue;
        }
        if state.min_residency_us == 0 {
            dprintf!(
                CRITICAL,
                "POWER: WARNING: skipping PSCI idle state 0x{:x} with zero min_residency_us for \
                 iris domain {}\n",
                state.power_state,
                domain_index
            );
            continue;
        }
        psci_idle_states[kept] = state;
        kept += 1;
    }
    num_psci_idle_states = kept;
    // Prioritize power-down states (`!state.is_powerdown` false < true) when applying
    // `MAX_PSCI_IDLE_STATES` so uncharacterized standby/retention states never evict deeper
    // power-collapse states, then re-sort the surviving `<= 8` entries into `EnergyModel`'s
    // `ClockGated`-first order. For `<= 16` elements `sort_unstable_by_key` runs an in-place
    // insertion sort with no scratch allocation.
    psci_idle_states[..num_psci_idle_states].sort_unstable_by_key(|state| {
        (
            !state.is_powerdown,
            state.min_residency_us,
            state.exit_latency_us,
            state.entry_latency_us,
            state.power_state,
        )
    });
    if num_psci_idle_states > MAX_PSCI_IDLE_STATES {
        dprintf!(
            CRITICAL,
            "POWER: WARNING: ignoring PSCI idle states beyond {} for iris domain {}\n",
            MAX_PSCI_IDLE_STATES,
            domain_index
        );
        num_psci_idle_states = MAX_PSCI_IDLE_STATES;
    }
    psci_idle_states[..num_psci_idle_states].sort_unstable_by_key(|state| {
        (
            state.is_powerdown,
            state.min_residency_us,
            state.exit_latency_us,
            state.entry_latency_us,
            state.power_state,
        )
    });
    let psci_idle_states = &psci_idle_states[..num_psci_idle_states];

    // Idle states consist of index 0 = clock-gated WFI followed by PSCI CPU_SUSPEND states ordered
    // from shallowest to deepest. Per-CPU PSCI states set `scope_cpu_mask` to `0` (scoped solely to
    // the calling CPU), whereas domain-targeted cluster and system states (retained only when PSCI
    // OS-initiated suspend mode is enabled) carry their full coordinated `state.cpu_mask` across
    // all covered DVFS domains.
    let idle_state_count = 1 + psci_idle_states.len();
    let mut uninit_idle =
        Box::<[IdlePowerStateConfig<'a>]>::try_new_uninit_slice(idle_state_count).ok()?;
    uninit_idle[0].write(IdlePowerStateConfig::ARM_WFI);
    let name_bufs = &mut name_bufs[..psci_idle_states.len()];
    for ((rank, state), name_buf) in psci_idle_states.iter().enumerate().zip(name_bufs.iter_mut()) {
        let targets_domain =
            state.flags.contains(ArmPsciCpuSuspendStateFlags::TARGETS_POWER_DOMAIN);
        let mut flags = IdleStateFlags::empty();
        if state.flags.contains(ArmPsciCpuSuspendStateFlags::LOCAL_TIMER_STOPS) {
            flags |= IdleStateFlags::LOCAL_TIMER_STOPS;
        }
        // TODO(https://fxbug.dev/588409143): Plumb characterized per-state retention and residual
        // power from ZBI into `EnergyModel` and order idle states by `min_residency_ns` directly.
        // Until then, standby/retention states (`!is_powerdown`) charge the active OPP's
        // `static_power_nw` (same as `ARM_WFI`) and power-down states (`is_powerdown`) use 0 nW.
        let power_model = if state.is_powerdown {
            IdlePowerModel::PowerGated { residual_power_nw: 0 }
        } else {
            IdlePowerModel::ClockGated
        };
        let diagnostic_name = name_buf.set_psci_name(targets_domain, state.power_state);
        uninit_idle[1 + rank].write(IdlePowerStateConfig {
            power_model,
            entry_latency_ns: DurationMono::from_micros(i64::from(state.entry_latency_us))
                .into_nanos(),
            exit_latency_ns: DurationMono::from_micros(i64::from(state.exit_latency_us))
                .into_nanos(),
            min_residency_ns: DurationMono::from_micros(i64::from(state.min_residency_us))
                .into_nanos(),
            scope_cpu_mask: if targets_domain { state.cpu_mask } else { 0 },
            flags,
            control_interface: ControlInterface::ArmPsci,
            control_argument: u64::from(state.power_state),
            diagnostic_name,
        });
    }

    // SAFETY: Every element of `uninit_active` (`valid_opp_count` entries) and `uninit_idle`
    // (`uninit_idle[0]` plus `0..psci_idle_states.len()`, which equals `idle_state_count`) was
    // explicitly initialized above.
    let (active_levels, idle_states) =
        unsafe { (uninit_active.assume_init(), uninit_idle.assume_init()) };
    Some(DomainEnergyModel { active_levels, idle_states })
}

const USER_RATE_SCALE: u64 = 1000;

/// Computes the normalized integer-floor boot-boost rate limit `(processing_rate * 1000) /
/// max_system_rate` so `find_active_power_level_for_rate` selects `boot_opp` rather than
/// `boot_opp - 1`.
fn compute_boot_boost_rate(processing_rate: u64, max_system_rate: u64) -> Option<u64> {
    processing_rate.checked_mul(USER_RATE_SCALE)?.checked_div(max_system_rate)
}

/// Initializes Iris power domains and energy models for the kernel scheduler.
///
/// Both the `kernel.power.rppm` boot option and a valid, populated `domains` slice
/// in the ZBI must be present to enable OPP control on Iris.
pub fn iris_power_init(domains: &[zbi::CpuEnergyModelDomain]) {
    if !power_management_rppm_enabled() {
        dprintf!(INFO, "POWER: Iris energy model registration disabled by boot option\n");
        return;
    }

    if domains.is_empty() {
        dprintf!(INFO, "POWER: Iris energy model not supplied in ZBI, skipping registration\n");
        return;
    }

    // EnergyModel rejects domains without active levels, and one invalid domain fails
    // registration for every domain, so validate all of them up front.
    if !zbi_domains_complete(domains) {
        dprintf!(
            INFO,
            "POWER: Iris energy model in ZBI is empty or incomplete, skipping registration\n"
        );
        return;
    }

    dprintf!(INFO, "POWER: initializing iris power domains from ZBI energy model payload\n");

    let mut psci_states = [PsciCpuSuspendState::EMPTY; MAX_CPU_SUSPEND_STATES];
    let psci_state_count = psci_get_cpu_suspend_states(&mut psci_states);
    if psci_state_count > psci_states.len() {
        dprintf!(
            CRITICAL,
            "POWER: WARNING: PSCI retained {} idle states, truncating to {}\n",
            psci_state_count,
            psci_states.len()
        );
    }
    let psci_states = &psci_states[..psci_state_count.min(psci_states.len())];
    if psci_states.iter().any(|state| state.cpu_mask_is_fallback) {
        dprintf!(
            CRITICAL,
            "POWER: WARNING: skipping PSCI idle states with unmapped fallback cpu_mask on iris\n"
        );
    }
    let allow_domain_states = psci_get_suspend_mode() == PsciSuspendMode::OsInitiated;

    // Heap-allocate each domain's `ActivePowerLevelConfig`, `IdlePowerStateConfig`, and diagnostic
    // name buffers via `kalloc::Box` so all four domains' expanded descriptor tables are not held
    // simultaneously on the boot stack across `power_management_register_domains`.
    let Ok(mut all_idle_names) =
        Box::try_new([[IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES]; POWER_DOMAIN_COUNT])
    else {
        dprintf!(CRITICAL, "POWER: Failed to allocate memory for iris idle state names\n");
        return;
    };
    let mut models: [Option<DomainEnergyModel<'_>>; POWER_DOMAIN_COUNT] =
        [const { None }; POWER_DOMAIN_COUNT];
    let mut domain_configs = [PowerDomainConfig {
        domain_id: 0,
        cpu_mask: 0,
        active_levels: &[],
        idle_states: &[],
        active_transitions: &[],
    }; POWER_DOMAIN_COUNT];
    for ((domain_index, (model_slot, config)), name_bufs) in
        models.iter_mut().zip(domain_configs.iter_mut()).enumerate().zip(all_idle_names.iter_mut())
    {
        let Some(allocated_model) = build_domain_energy_model(
            domain_index,
            &domains[domain_index],
            DOMAIN_CPU_MASKS[domain_index],
            psci_states,
            allow_domain_states,
            name_bufs,
        ) else {
            dprintf!(
                CRITICAL,
                "POWER: Failed to allocate memory for iris domain {} power levels\n",
                domain_index
            );
            return;
        };
        let model = model_slot.insert(allocated_model);
        *config = PowerDomainConfig {
            domain_id: domain_index as u32,
            cpu_mask: DOMAIN_CPU_MASKS[domain_index],
            active_levels: &model.active_levels,
            idle_states: &model.idle_states,
            active_transitions: &[],
        };
    }

    // When boot boosting is enabled, clamp per-CPU processing rate limits to each domain's
    // `boot_opp` before registering domains so already-running secondary CPUs cannot transition
    // away from `boot_opp` (and prematurely clear `BOOT_BOOST_ACTIVE`) before limits take effect.
    // Use integer floor `(processing_rate * 1000) / max_system_rate` from the ZBI-derived levels
    // so `find_active_power_level_for_rate` selects `boot_opp` rather than `boot_opp - 1`.
    let boot_boost = power_management_boot_boost_enabled();
    if boot_boost {
        let max_system_rate = domain_configs
            .iter()
            .flat_map(|c| c.active_levels.iter())
            .map(|l| l.processing_rate)
            .max()
            .unwrap_or(0);
        for (domain_index, config) in domain_configs.iter().enumerate() {
            if let Some(boot_level) = config
                .active_levels
                .iter()
                .find(|l| l.control_argument == DOMAIN_INFOS[domain_index].boot_opp)
                && let Some(rate) =
                    compute_boot_boost_rate(boot_level.processing_rate, max_system_rate)
                && let Err(status) = power_management_set_rate_limits(config.cpu_mask, rate, rate)
            {
                dprintf!(
                    CRITICAL,
                    "POWER: Failed to set iris domain {} boot performance limits: {}\n",
                    config.domain_id,
                    status.into_raw()
                );
            }
        }
    }

    if let Err(status) = power_management_register_domains(&domain_configs) {
        if boot_boost {
            for config in &domain_configs {
                let _ = power_management_set_rate_limits(config.cpu_mask, 0, USER_RATE_SCALE);
            }
        }
        dprintf!(CRITICAL, "POWER: Failed to register iris power domains: {}\n", status.into_raw());
        return;
    }

    dprintf!(INFO, "POWER: Registered iris power domains\n");
}
