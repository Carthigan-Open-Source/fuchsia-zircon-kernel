// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Arm Activity Monitors Unit (FEAT_AMUv1 / FEAT_AMUv1p1) support and the
//! read-only `k amu` diagnostic command.
//!
//! Each CPU records what it detects about its AMU when it is initialized, at
//! boot and each time it is turned on. The record is per CPU because the cores
//! of one system can differ. `ID_AA64PFR0_EL1.AMU` is always read and recorded.
//! The kernel does nothing else unless it was booted with
//! `kernel.arm64.enable-amu`. With the option, a CPU that has an AMU also
//! records its counter configuration, clears `AMUSERENR_EL0`, and checks that
//! the four architected group 0 counters are 64 bits wide and enabled. A CPU
//! that fails the check is logged and left out, and the other CPUs are still
//! used. A PSCI suspend that powers the core down comes back without the CPU
//! initialization, so `AMUSERENR_EL0` is cleared and the counter enables are
//! checked again there.
//!
//! On a CPU that is used, the kernel accumulates per-CPU offsets across CPU
//! power-down so [`read_curr_cpu`] stays monotonic across offline and suspend
//! cycles.
//!
//! Whether a power-down resets the counters is up to firmware and hardware, and
//! nothing describes it to the kernel. The kernel expects what Trusted
//! Firmware-A does: the counters are saved and restored across a PSCI suspend
//! that powers the core down, and they restart from zero after `CPU_OFF`. So
//! it adds a counter's last value to its offset when the CPU is turned off,
//! and adds nothing after a suspend. It checks that expectation each time the
//! core is back. A counter that reads lower after a suspend was reset, and its
//! last value is added then. A counter that does not read lower after
//! `CPU_OFF` may have been kept, which the kernel cannot tell from a counter
//! that restarted and already passed its last value, so it only logs that.
//!
//! `k amu` reads the AMU configuration registers, the four architected group 0
//! counters, and any implemented group 1 (auxiliary) event-type and counter
//! registers on each online CPU (or one specified CPU), sampling counter deltas
//! across a short spin. It probes one CPU at a time. All the reads and the spin
//! happen in an IPI callback on that CPU, with interrupts disabled for about
//! 1 ms, so no interrupt or context switch falls between the two samples. The
//! callback only fills a struct, which the console thread prints afterwards.
//!
//! With `-v`, the command first reads each of those registers once on the CPU,
//! with one IPI per register. The console thread prints the register name
//! before it sends the IPI and the value after it, then takes the sample as
//! above. If a read traps to EL3 or EL2 (`CPTR_EL3.TAM`, `CPTR_EL2.TAM`) and
//! the CPU hangs in the IPI callback, the console thread waits for it forever
//! and the last `reading` line in the kernel log names the CPU and register.
//! Neither mode moves the console thread, and nothing prints in a callback.
//!
//! The command reads no register unless the kernel was booted with
//! `kernel.arm64.enable-amu=true`. Without the option it only prints what each
//! CPU recorded about `ID_AA64PFR0_EL1.AMU`. With the option set, it only checks
//! `ID_AA64PFR0_EL1.AMU` before it reads AMU registers. If a higher exception
//! level has not enabled access (EL3 firmware leaves `CPTR_EL3.TAM` set, or
//! EL2 leaves `CPTR_EL2.TAM` set under a kernel at EL1), the first read traps
//! and can hang the CPU. The `-v` lines go through the debuglog, which reaches
//! the serial console asynchronously, so the last line may be lost in such a
//! hang unless the kernel was booted with `kernel.bypass-debuglog`.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bitrs::layout;
use boot_options::BootOptions;
use debug::dprintf;
use libarch::arm64::{
    AMCFGR_EL0, AMCGCR_EL0, ActivityMonitorsConfigurationRegister,
    ActivityMonitorsCounterGroupConfigurationRegister, ID_AA64PFR0_EL1, IdAa64Pfr0Amu,
    ProcessorFeatureRegister0, isb,
};
use regio::arm64::{SysReg, spec};

use super::mp::arch_curr_cpu_num;
use crate::kernel::mp::SMP_MAX_CPUS;
use crate::kernel::thread::AutoPreemptDisabler;

const MAX_GROUP0_COUNTERS: usize = 4;
/// The counter width, in bits, that the kernel requires.
const REQUIRED_COUNTER_BITS: u8 = 64;
const GROUP0_ALL_MASK: u64 = (1 << MAX_GROUP0_COUNTERS) - 1;

const AMUSERENR_EL0: SysReg<spec::AMUSERENR_EL0, u64> = SysReg::new();
const AMCNTENSET0_EL0: SysReg<spec::AMCNTENSET0_EL0, u64> = SysReg::new();
const AMCNTENSET1_EL0: SysReg<spec::AMCNTENSET1_EL0, u64> = SysReg::new();
const AMEVCNTR00_EL0: SysReg<spec::AMEVCNTR00_EL0, u64> = SysReg::new();
const AMEVCNTR01_EL0: SysReg<spec::AMEVCNTR01_EL0, u64> = SysReg::new();
const AMEVCNTR02_EL0: SysReg<spec::AMEVCNTR02_EL0, u64> = SysReg::new();
const AMEVCNTR03_EL0: SysReg<spec::AMEVCNTR03_EL0, u64> = SysReg::new();

/// The four architected group 0 Activity Monitors Unit counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Processor cycles (`AMEVCNTR00_EL0`, `CPU_CYCLES`).
    pub cpu_cycles: u64,
    /// Constant-frequency reference cycles (`AMEVCNTR01_EL0`, `CNT_CYCLES`).
    pub cnt_cycles: u64,
    /// Instructions retired (`AMEVCNTR02_EL0`, `INST_RETIRED`).
    pub inst_retired: u64,
    /// Memory-stall backend cycles (`AMEVCNTR03_EL0`, `STALL_BACKEND_MEM`).
    pub stall_backend_mem: u64,
}

impl Counters {
    /// Returns the component-wise wrapping sum of two counter snapshots.
    #[inline]
    pub const fn wrapping_add(self, rhs: Self) -> Self {
        Self {
            cpu_cycles: self.cpu_cycles.wrapping_add(rhs.cpu_cycles),
            cnt_cycles: self.cnt_cycles.wrapping_add(rhs.cnt_cycles),
            inst_retired: self.inst_retired.wrapping_add(rhs.inst_retired),
            stall_backend_mem: self.stall_backend_mem.wrapping_add(rhs.stall_backend_mem),
        }
    }

    #[inline]
    const fn to_array(self) -> [u64; MAX_GROUP0_COUNTERS] {
        [self.cpu_cycles, self.cnt_cycles, self.inst_retired, self.stall_backend_mem]
    }

    /// Returns the component-wise wrapping difference `self - rhs`.
    #[inline]
    pub const fn wrapping_sub(self, rhs: Self) -> Self {
        Self {
            cpu_cycles: self.cpu_cycles.wrapping_sub(rhs.cpu_cycles),
            cnt_cycles: self.cnt_cycles.wrapping_sub(rhs.cnt_cycles),
            inst_retired: self.inst_retired.wrapping_sub(rhs.inst_retired),
            stall_backend_mem: self.stall_backend_mem.wrapping_sub(rhs.stall_backend_mem),
        }
    }
}

layout!({
    /// What a CPU detected about its AMU in [`init_percpu`]. It is one word so
    /// that it can be kept in an atomic. A zero word means that the CPU has not
    /// been initialized.
    struct Features(u64);
    {
        /// The low bits of `AMCNTENSET1_EL0`: the enabled group 1 counters.
        let enabled1 @ 63..48;
        /// The low bits of `AMCNTENSET0_EL0`: the enabled group 0 counters.
        let enabled0 @ 47..32;
        /// `AMCGCR_EL0.CG1NC`: the number of group 1 (auxiliary) counters.
        let group1_counters @ 31..24;
        /// `AMCGCR_EL0.CG0NC`: the number of group 0 (architected) counters.
        let group0_counters @ 23..16;
        /// The counter size in bits, from `AMCFGR_EL0`.
        let counter_bits @ 15..8;
        let __ @ 7..6;
        /// Set if the configuration fields above were read. That needs an AMU
        /// and `kernel.arm64.enable-amu`.
        let has_config @ 5;
        /// Set once the CPU has stored its `amu` field.
        let detected @ 4;
        /// `ID_AA64PFR0_EL1.AMU`. Use `try_amu` to read it, because a new CPU
        /// can report a value that `IdAa64Pfr0Amu` does not name.
        let amu @ 3..0: IdAa64Pfr0Amu;
    }
});

impl Features {
    /// Starts the record of a CPU from its `ID_AA64PFR0_EL1`.
    fn from_id_register(pfr0: ProcessorFeatureRegister0) -> Self {
        // This copies the raw field, whatever its value is.
        let amu = (pfr0.bits() & ProcessorFeatureRegister0::AMU_MASK)
            >> ProcessorFeatureRegister0::AMU_SHIFT;
        let mut features = Self::from(amu << Self::AMU_SHIFT);
        features.set_detected(true);
        features
    }

    /// The raw value of `ID_AA64PFR0_EL1.AMU`.
    fn amu_id(&self) -> u64 {
        (self.bits() & Self::AMU_MASK) >> Self::AMU_SHIFT
    }

    /// Whether the CPU reported an AMU. A value that this code does not know
    /// counts as one: ID fields only grow, so it is a later version.
    fn has_amu(&self) -> bool {
        !matches!(self.try_amu(), Ok(IdAa64Pfr0Amu::None))
    }

    /// Records what the AMU configuration registers of the CPU said.
    /// `enabled0` and `enabled1` are `AMCNTENSET0_EL0` and `AMCNTENSET1_EL0`.
    fn set_config(
        &mut self,
        amcfgr: ActivityMonitorsConfigurationRegister,
        amcgcr: ActivityMonitorsCounterGroupConfigurationRegister,
        enabled0: u64,
        enabled1: u64,
    ) {
        self.set_has_config(true);
        // The size is at most 64. The enable registers have one bit per
        // counter, and a group has at most 16 counters.
        self.set_counter_bits(amcfgr.counter_bits() as u8);
        self.set_group0_counters(amcgcr.cg0nc());
        self.set_group1_counters(amcgcr.cg1nc());
        self.set_enabled0(enabled0 as u16);
        self.set_enabled1(enabled1 as u16);
    }

    /// Whether the kernel can use the four architected group 0 counters of the
    /// CPU: it must have an AMU, and the counters must all exist, be
    /// [`REQUIRED_COUNTER_BITS`] bits wide, and be enabled.
    fn is_usable(&self) -> bool {
        self.has_amu()
            && self.has_config()
            && self.counter_bits() == REQUIRED_COUNTER_BITS
            && usize::from(self.group0_counters()) >= MAX_GROUP0_COUNTERS
            && (u64::from(self.enabled0()) & GROUP0_ALL_MASK) == GROUP0_ALL_MASK
    }
}

/// Whether a CPU has logged that its AMU is present but unused because the
/// boot option is off. Only the first CPU with an AMU that is initialized logs
/// it, about itself.
static LOGGED_AMU_PRESENT_BUT_DISABLED: AtomicBool = AtomicBool::new(false);

/// Per-CPU AMU state: what was detected, whether the counters are used, and
/// the offsets accumulated across CPU power-down.
///
/// Aligned to `MAX_CACHE_LINE` to avoid false sharing between CPUs, with
/// `#[repr(C)]` keeping the hot-path fields (`offsets` and `enabled`, read by
/// [`read_curr_cpu`]) in the first cache line. Each slot is only mutated on
/// its owning CPU with migration prevented (or interrupts disabled), so
/// `Relaxed` atomic accesses compile to plain loads and stores while keeping
/// diagnostic reads free of data races.
#[repr(C, align(64))]
struct PerCpuAmu {
    /// Offsets accumulated across CPU power-down and suspend resets.
    offsets: [AtomicU64; MAX_GROUP0_COUNTERS],
    /// Whether the kernel uses the group 0 counters of this CPU.
    enabled: AtomicBool,
    /// Whether this CPU has logged that it is about to access AMU registers.
    /// Logged once, for the same reason as `logged_unusable`.
    logged_access: AtomicBool,
    /// Whether this CPU has logged that its counters are unusable. A CPU is
    /// initialized again each time it is turned on, which can be often, so
    /// this is logged once.
    logged_unusable: AtomicBool,
    /// Set by `note_cpu_off`, until `check_after_cpu_on` has looked at `last_off`.
    off_pending: AtomicBool,
    /// Each unexpected case is logged once per CPU.
    logged_reset_by_suspend: AtomicBool,
    logged_kept_by_cpu_off: AtomicBool,
    /// Set by [`resume_curr_cpu`] when counters were found disabled after a
    /// suspend, and cleared when [`log_pending_resume_curr_cpu`] logs it.
    pending_log_disabled_after_resume: AtomicBool,
    /// Set by [`resume_curr_cpu`] on the first suspend that reset a counter,
    /// and cleared when [`log_pending_resume_curr_cpu`] logs it.
    pending_log_reset_by_suspend: AtomicBool,
    /// The [`Features`] word of this CPU.
    features: AtomicU64,
    /// The counters as they were read just before the last `CPU_OFF`.
    last_off: [AtomicU64; MAX_GROUP0_COUNTERS],
}

zr::static_assert!(core::mem::align_of::<PerCpuAmu>() == super::MAX_CACHE_LINE);
zr::static_assert!(core::mem::size_of::<PerCpuAmu>() == 2 * super::MAX_CACHE_LINE);
zr::static_assert!(
    core::mem::offset_of!(PerCpuAmu, offsets)
        + core::mem::size_of::<[AtomicU64; MAX_GROUP0_COUNTERS]>()
        <= super::MAX_CACHE_LINE
);
zr::static_assert!(
    core::mem::offset_of!(PerCpuAmu, enabled) + core::mem::size_of::<AtomicBool>()
        <= super::MAX_CACHE_LINE
);

impl PerCpuAmu {
    const fn new() -> Self {
        Self {
            offsets: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
            enabled: AtomicBool::new(false),
            logged_access: AtomicBool::new(false),
            logged_unusable: AtomicBool::new(false),
            off_pending: AtomicBool::new(false),
            logged_reset_by_suspend: AtomicBool::new(false),
            logged_kept_by_cpu_off: AtomicBool::new(false),
            pending_log_disabled_after_resume: AtomicBool::new(false),
            pending_log_reset_by_suspend: AtomicBool::new(false),
            features: AtomicU64::new(0),
            last_off: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
        }
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn features(&self) -> Features {
        Features::from(self.features.load(Ordering::Relaxed))
    }

    fn set_features(&self, features: Features) {
        self.features.store(features.bits(), Ordering::Relaxed);
    }

    #[inline]
    fn offsets(&self) -> Counters {
        Counters {
            cpu_cycles: self.offsets[0].load(Ordering::Relaxed),
            cnt_cycles: self.offsets[1].load(Ordering::Relaxed),
            inst_retired: self.offsets[2].load(Ordering::Relaxed),
            stall_backend_mem: self.offsets[3].load(Ordering::Relaxed),
        }
    }

    #[inline]
    fn accumulate(&self, raw: Counters) {
        let next = self.offsets().wrapping_add(raw);
        self.offsets[0].store(next.cpu_cycles, Ordering::Relaxed);
        self.offsets[1].store(next.cnt_cycles, Ordering::Relaxed);
        self.offsets[2].store(next.inst_retired, Ordering::Relaxed);
        self.offsets[3].store(next.stall_backend_mem, Ordering::Relaxed);
    }

    #[inline]
    fn read_with_offset(&self, raw: Counters) -> Counters {
        self.offsets().wrapping_add(raw)
    }

    /// Accounts for a `CPU_OFF` that is about to happen, where the counters are
    /// expected to restart from zero: adds their last values, `raw`, to the
    /// offsets, and keeps them for [`Self::check_after_cpu_on`].
    fn note_cpu_off(&self, raw: Counters) {
        self.accumulate(raw);
        for (last, value) in self.last_off.iter().zip(raw.to_array()) {
            last.store(value, Ordering::Relaxed);
        }
        self.off_pending.store(true, Ordering::Relaxed);
    }

    /// Checks the counters, read as `now`, after the CPU came back from the
    /// `CPU_OFF` that [`Self::note_cpu_off`] accounted for. Returns `None` if
    /// there was none, and otherwise whether some counter did not read lower
    /// than before. Such a counter was either kept across the power-off, in
    /// which case its last value is now counted twice, or it restarted and
    /// has already passed a small last value. The two look the same from here,
    /// so nothing is changed.
    fn check_after_cpu_on(&self, now: Counters) -> Option<bool> {
        if !self.off_pending.swap(false, Ordering::Relaxed) {
            return None;
        }
        let mut not_lower = false;
        for (last, value) in self.last_off.iter().zip(now.to_array()) {
            let last = last.load(Ordering::Relaxed);
            not_lower |= last != 0 && value >= last;
        }
        Some(not_lower)
    }

    /// Accounts for a suspend that powered the core down, where the counters
    /// are expected to be kept: adds nothing for a counter that reads, in
    /// `now`, at least what it read before the suspend, in `saved`. A counter
    /// that reads lower was reset, so its saved value is added to its offset,
    /// and the first reset on this CPU arms the deferred resume log. Returns
    /// whether any counter was reset.
    fn fold_after_suspend(&self, saved: Counters, now: Counters) -> bool {
        let mut reset = false;
        for (i, (saved, now)) in saved.to_array().into_iter().zip(now.to_array()).enumerate() {
            if now < saved {
                let offset = self.offsets[i].load(Ordering::Relaxed);
                self.offsets[i].store(offset.wrapping_add(saved), Ordering::Relaxed);
                reset = true;
            }
        }
        if reset && !self.logged_reset_by_suspend.swap(true, Ordering::Relaxed) {
            self.pending_log_reset_by_suspend.store(true, Ordering::Relaxed);
        }
        reset
    }

    /// Stops using the counters of this CPU after a suspend left them no
    /// longer all enabled. `enabled0` is `AMCNTENSET0_EL0` as read after the
    /// suspend. The record takes it, so that it reports the current state and
    /// no longer says that the counters are usable, and arms the deferred
    /// resume log. The values from before the suspend, `saved`, are added to
    /// the offsets first, so that the totals do not go backwards if a later
    /// `CPU_ON` enables the counters again.
    fn disable_after_suspend(&self, enabled0: u64, saved: Counters) {
        self.accumulate(saved);
        let mut features = self.features();
        features.set_enabled0(enabled0 as u16);
        self.set_features(features);
        self.enabled.store(false, Ordering::Relaxed);
        self.pending_log_disabled_after_resume.store(true, Ordering::Relaxed);
    }

    fn take_pending_disabled_after_resume(&self) -> bool {
        if self.pending_log_disabled_after_resume.load(Ordering::Relaxed) {
            self.pending_log_disabled_after_resume.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn take_pending_reset_by_suspend(&self) -> bool {
        if self.pending_log_reset_by_suspend.load(Ordering::Relaxed) {
            self.pending_log_reset_by_suspend.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

static PERCPU_AMU: [PerCpuAmu; SMP_MAX_CPUS] = [const { PerCpuAmu::new() }; SMP_MAX_CPUS];

#[inline]
fn read_raw_group0() -> Counters {
    Counters {
        cpu_cycles: AMEVCNTR00_EL0.read(),
        cnt_cycles: AMEVCNTR01_EL0.read(),
        inst_retired: AMEVCNTR02_EL0.read(),
        stall_backend_mem: AMEVCNTR03_EL0.read(),
    }
}

/// Detects the AMU of the calling CPU during boot and hotplug (`CPU_ON`), and
/// with `kernel.arm64.enable-amu` sets it up for use by the kernel.
///
/// The kernel does not enable counters. `AMCNTENSET0_EL0` and
/// `AMCNTENSET1_EL0` can only be written at the highest implemented exception
/// level, so a kernel that runs below EL3 firmware cannot enable the counters
/// and takes them as firmware left them. A CPU whose group 0 counters are not
/// all enabled is left out.
///
/// Disables preemption while reading and storing this CPU's state, so it can
/// run both on secondary CPUs (interrupts disabled) and on the boot CPU during
/// `arch_late_init_percpu`.
pub(super) fn init_percpu() {
    let _preempt = AutoPreemptDisabler::new();
    let cpu = arch_curr_cpu_num();
    let slot = &PERCPU_AMU[cpu as usize];
    let option = BootOptions::get().arm64_enable_amu;

    // Firmware cannot trap the ID register, so this is done without the option
    // as well. Every other AMU register is only accessed with the option.
    let mut features = Features::from_id_register(ID_AA64PFR0_EL1.read());
    if !option
        && features.has_amu()
        && !LOGGED_AMU_PRESENT_BUT_DISABLED.swap(true, Ordering::Relaxed)
    {
        dprintf!(
            INFO,
            "ARM cpu {}: AMU present (ID_AA64PFR0_EL1.AMU = {:#x}), unused with \
             kernel.arm64.enable-amu set to false; other CPUs not logged\n",
            cpu,
            features.amu_id(),
        );
    }
    if !option || !features.has_amu() {
        // Without the option `AMUSERENR_EL0` is not cleared either. Firmware
        // can trap writes to AMU registers as well as reads, so the kernel
        // touches none of them and EL0 access stays as firmware configured it.
        slot.set_features(features);
        return;
    }

    // Logged before the first AMU register access, so that a CPU that hangs
    // in a firmware trap here can be told from the log.
    if !slot.logged_access.swap(true, Ordering::Relaxed) {
        dprintf!(INFO, "ARM cpu {}: AMU: accessing registers (kernel.arm64.enable-amu)\n", cpu);
    }

    // Disallow EL0 reads uniformly across CPUs; firmware may leave AMUSERENR_EL0
    // set inconsistently across cores on cold boot and CPU_ON.
    AMUSERENR_EL0.write(0);
    isb();

    let cfg = AMCFGR_EL0.read();
    let amcgcr = AMCGCR_EL0.read();
    let enabled0 = AMCNTENSET0_EL0.read();
    // Accessing `AMCNTENSET1_EL0` is UNDEFINED if no group 1 counters are
    // implemented, which is when `AMCFGR_EL0.NCG` is zero: one counter group.
    let enabled1 = if cfg.counter_groups() > 1 { AMCNTENSET1_EL0.read() } else { 0 };
    features.set_config(cfg, amcgcr, enabled0, enabled1);
    slot.set_features(features);

    if !features.is_usable() {
        slot.enabled.store(false, Ordering::Relaxed);
        // The counters are not looked at this time, so drop the `CPU_OFF` snapshot. A later
        // `CPU_ON` must not compare against it.
        slot.off_pending.store(false, Ordering::Relaxed);
        if !slot.logged_unusable.swap(true, Ordering::Relaxed) {
            dprintf!(
                CRITICAL,
                "ARM cpu {}: AMU unusable (bits={}, cg0nc={}, enabled0={:#x})\n",
                cpu,
                cfg.counter_bits(),
                amcgcr.cg0nc(),
                enabled0,
            );
        }
        return;
    }

    let was_enabled = slot.enabled.swap(true, Ordering::Relaxed);
    if !was_enabled {
        dprintf!(
            INFO,
            "ARM cpu {}: AMU enabled (ID_AA64PFR0_EL1.AMU = {:#x})\n",
            cpu,
            features.amu_id(),
        );
    }

    isb();
    if slot.check_after_cpu_on(read_raw_group0()) == Some(true)
        && !slot.logged_kept_by_cpu_off.swap(true, Ordering::Relaxed)
    {
        dprintf!(
            INFO,
            "ARM cpu {}: an AMU counter did not restart after CPU_OFF; its total may count \
             the time before the power-off twice\n",
            cpu,
        );
    }
}

/// Saves the calling CPU's group 0 counter values into its per-CPU offset before
/// the CPU powers off via `PSCI_CPU_OFF`.
///
/// Must be called on the unplugging CPU with interrupts disabled, before
/// signaling unplug completion.
pub(super) fn save_for_power_down() {
    debug_assert!(crate::arch_rs::ints_disabled());
    let slot = &PERCPU_AMU[arch_curr_cpu_num() as usize];
    if !slot.is_enabled() {
        return;
    }
    isb();
    slot.note_cpu_off(read_raw_group0());
}

/// What [`resume_curr_cpu`] needs to know about the calling CPU from before
/// the suspend. [`suspend_curr_cpu`] returns it.
///
/// It is kept as a value passed across the suspend, so that state read from
/// the CPU before the call, which a power-down can destroy, can be added
/// without changing callers.
#[derive(Debug)]
#[must_use]
pub struct SuspendState {
    /// The raw group 0 counters. `None` if the kernel was not using the
    /// counters of this CPU.
    counters: Option<Counters>,
}

/// Snapshots the calling CPU's raw group 0 counters before a PSCI suspend call
/// that may power down the core.
///
/// Pair with [`resume_curr_cpu`] if the PSCI call actually powered the CPU
/// down.
///
/// # Safety
///
/// Interrupts must be disabled, and must stay disabled until the PSCI call.
pub unsafe fn suspend_curr_cpu() -> SuspendState {
    debug_assert!(crate::arch_rs::ints_disabled());
    let slot = &PERCPU_AMU[arch_curr_cpu_num() as usize];
    if !slot.is_enabled() {
        return SuspendState { counters: None };
    }
    isb();
    SuspendState { counters: Some(read_raw_group0()) }
}

/// Restores AMU control state after returning from a PSCI power-down suspend,
/// and adds to the calling CPU's offsets the pre-suspend value of any counter
/// that the suspend reset (see the module documentation). Stops using the
/// counters of the calling CPU if they are no longer all enabled.
///
/// A CPU that powered down comes back through `psci_do_resume`, which bypasses
/// `arch_late_init_percpu`, so this redoes the part of [`init_percpu`] that the
/// power-down undid.
///
/// This runs before the interrupt controller, timer, and platform power state
/// have been restored, so it never logs directly; call
/// [`log_pending_resume_curr_cpu`] on the same CPU once those have resumed.
///
/// # Safety
///
/// Interrupts must be disabled. The calling CPU must have just returned from
/// a PSCI suspend that actually powered it down. `state` must be what
/// [`suspend_curr_cpu`] returned on this CPU before that suspend.
pub unsafe fn resume_curr_cpu(state: SuspendState) {
    debug_assert!(crate::arch_rs::ints_disabled());
    let cpu = arch_curr_cpu_num();
    let slot = &PERCPU_AMU[cpu as usize];
    if !BootOptions::get().arm64_enable_amu || !slot.features().has_amu() {
        return;
    }

    AMUSERENR_EL0.write(0);
    isb();

    // A CPU whose counters were unused before the suspend is not checked
    // again, which means its counters stay unused until its next `CPU_ON`. A
    // re-enable check is feasible, but costly for the logic that persists
    // counts, so we do not implement one. Note that the boot CPU never gets a
    // `CPU_ON` except at boot. In theory, it could get stuck with its counters
    // disabled, but we do not expect firmware to change the state of the
    // counters across suspends.
    let Some(saved_counters) = state.counters else {
        return;
    };

    let enabled0 = AMCNTENSET0_EL0.read();
    if (enabled0 & GROUP0_ALL_MASK) != GROUP0_ALL_MASK {
        slot.disable_after_suspend(enabled0, saved_counters);
        return;
    }

    isb();
    slot.fold_after_suspend(saved_counters, read_raw_group0());
}

/// Emits any log messages recorded by [`resume_curr_cpu`] on the calling CPU.
///
/// Call on the resumed CPU once the interrupt controller, timer, and platform
/// resume hooks have finished, with interrupts or preemption disabled so the
/// calling thread cannot migrate across CPUs.
pub fn log_pending_resume_curr_cpu() {
    debug_assert!(crate::arch_rs::ints_disabled() || !crate::kernel::thread::preempt_is_enabled());
    let cpu = arch_curr_cpu_num();
    let slot = &PERCPU_AMU[cpu as usize];
    if slot.take_pending_disabled_after_resume() {
        dprintf!(
            CRITICAL,
            "ARM cpu {}: AMU counters disabled after resume (enabled0={:#x})\n",
            cpu,
            slot.features().enabled0(),
        );
    }
    if slot.take_pending_reset_by_suspend() {
        dprintf!(INFO, "ARM cpu {}: a suspend reset an AMU counter; kept its total\n", cpu);
    }
}

/// Returns whether kernel AMU counter tracking is enabled on the calling CPU.
///
/// Call with interrupts or preemption disabled so the calling thread cannot
/// migrate across CPUs.
#[inline]
pub fn is_enabled_on_curr_cpu() -> bool {
    debug_assert!(crate::arch_rs::ints_disabled() || !crate::kernel::thread::preempt_is_enabled());
    PERCPU_AMU[arch_curr_cpu_num() as usize].is_enabled()
}

/// Reads the calling CPU's monotonic group 0 AMU counters (hardware values plus
/// offsets accumulated across CPU power-down and suspend).
///
/// Returns `None` if AMU is not enabled on the calling CPU. Call with interrupts
/// or preemption disabled so the calling thread cannot migrate between reading
/// the per-CPU offset and the counter registers.
#[inline]
pub fn read_curr_cpu() -> Option<Counters> {
    debug_assert!(crate::arch_rs::ints_disabled() || !crate::kernel::thread::preempt_is_enabled());
    let slot = &PERCPU_AMU[arch_curr_cpu_num() as usize];
    if !slot.is_enabled() {
        return None;
    }
    Some(slot.read_with_offset(read_raw_group0()))
}

/// Fractional bits of the `delta_cycles / delta_cnt` ratio in [`implied_clock_mhz`].
#[cfg(any(console_enabled, ktest))]
const CYCLE_RATIO_FRAC_BITS: usize = 20;

/// The largest `delta_cycles` that [`implied_clock_mhz`] accepts: the largest
/// value that can be scaled up by `CYCLE_RATIO_FRAC_BITS` and still fit in 64 bits.
#[cfg(any(console_enabled, ktest))]
const MAX_DELTA_CYCLES: u64 = u64::MAX >> CYCLE_RATIO_FRAC_BITS;

/// Computes the implied core clock, rounded to the nearest MHz, from the deltas
/// of the processor cycle counter (`delta_cycles`) and of the constant-frequency
/// reference counter (`delta_cnt`), which ticks at `cntfrq_hz`:
/// `delta_cycles / delta_cnt * cntfrq_hz / 1_000_000`.
///
/// Scaling and order: the ratio `delta_cycles / delta_cnt` is computed first, as
/// an `ffl::FastFixed` with 20 fractional bits. It is then multiplied by
/// `cntfrq_hz` and rounded to whole Hz. Both intermediates stay in 64 bits:
///
///   * `delta_cycles << 20` fits when `delta_cycles` is below 2^44. That is about
///     1.7e13 cycles, or over an hour at 4 GHz. A 1 ms sample at 4 GHz is about
///     2^22 cycles.
///   * `ratio * cntfrq_hz` fits when the resulting frequency is below 2^44 Hz.
///
/// Precision: truncating the ratio to 20 fractional bits makes the result low by
/// less than `cntfrq_hz / 2^20 + 1` Hz (about 37 Hz for a 38.4 MHz reference),
/// far below the 1 MHz output unit.
///
/// Outside that range: returns `None` when either intermediate would not fit in
/// 64 bits, where `FastFixed` would otherwise saturate silently and give a wrong
/// value. Also returns `None` when `delta_cnt` or `cntfrq_hz` is zero. It never
/// panics or wraps.
///
/// Why 64 bits: the kernel does not link the compiler runtime's 128-bit division
/// helpers, which `ffl::Fixed` needs because it divides in `i128`. This is
/// diagnostic and telemetry code that is off by default, which does not justify
/// adding that dependency. `ffl::FastFixed` keeps its intermediates in 64 bits.
#[cfg(any(console_enabled, ktest))]
fn implied_clock_mhz(delta_cycles: u64, delta_cnt: u64, cntfrq_hz: u64) -> Option<u64> {
    use ffl::FastFixed;

    type Int = FastFixed<u64, 0>;
    type CycleRatio = FastFixed<u64, CYCLE_RATIO_FRAC_BITS>;

    if delta_cnt == 0 || cntfrq_hz == 0 || delta_cycles > MAX_DELTA_CYCLES {
        return None;
    }
    let ratio = CycleRatio::from(Int::from_raw(delta_cycles) / Int::from_raw(delta_cnt));

    // `FastFixed` multiplication saturates. Reject a product that does not fit
    // instead of reporting the saturated value.
    ratio.raw_value().checked_mul(cntfrq_hz)?;
    let hz = Int::from(ratio * Int::from_raw(cntfrq_hz)).raw_value();

    // `hz` is at most 2^44 here, so the rounding addend cannot overflow.
    Some((hz + 500_000) / 1_000_000)
}

#[cfg(console_enabled)]
mod console {
    use core::ffi::c_int;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use boot_options::BootOptions;
    use kprint::kprintln;
    use libarch::arm64::{
        ActivityMonitorsConfigurationRegister, ActivityMonitorsCounterGroup1IdRegister,
        ActivityMonitorsCounterGroupConfigurationRegister, ID_AA64PFR0_EL1, IdAa64Pfr0Amu,
        ProcessorFeatureRegister0, isb,
    };
    use regio::Readable;
    use regio::arm64::{SysReg, SystemRegisterSpec, spec};
    use zx_status::Status;
    use zx_types::ZX_OK;

    use super::{
        Features, MAX_GROUP0_COUNTERS, PERCPU_AMU, arch_curr_cpu_num, implied_clock_mhz,
        is_enabled_on_curr_cpu, read_curr_cpu,
    };
    use crate::arch_rs::arm64::arch::arm64_get_boot_el;
    use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
    use crate::kernel::mp::{MpIpiTarget, get_online_mask, is_cpu_online, sync_exec};
    use crate::kernel::percpu::PerCpu;
    use crate::kernel::types::{cpu_num_t, cpu_num_to_mask};
    use crate::platform_rs::timer::ticks_per_second;
    use crate::top::debug::spin_usecs;

    /// How long each CPU spins between the two counter samples.
    const SPIN_MS: u32 = 1;
    const MAX_GROUP1_COUNTERS: usize = 16;

    fn read_sysreg<Spec>() -> u64
    where
        Spec: SystemRegisterSpec,
        Spec::Access: Readable,
    {
        SysReg::<Spec, u64>::new().read()
    }

    struct Register {
        name: &'static str,
        read: fn() -> u64,
    }

    // These are decoded with the typed layouts from `libarch`. They are still
    // read as raw values through `Register`, so that `-v` can log the name
    // before the read and the raw value after it.
    const ID_AA64PFR0_EL1_REG: Register =
        Register { name: "ID_AA64PFR0_EL1", read: || ID_AA64PFR0_EL1.read().bits() };
    const AMCR_EL0_REG: Register =
        Register { name: "AMCR_EL0", read: read_sysreg::<spec::AMCR_EL0> };
    const AMCFGR_EL0_REG: Register =
        Register { name: "AMCFGR_EL0", read: || libarch::arm64::AMCFGR_EL0.read().bits() };
    const AMCGCR_EL0_REG: Register =
        Register { name: "AMCGCR_EL0", read: || libarch::arm64::AMCGCR_EL0.read().bits() };
    const AMCG1IDR_EL0_REG: Register =
        Register { name: "AMCG1IDR_EL0", read: || libarch::arm64::AMCG1IDR_EL0.read().bits() };
    const AMUSERENR_EL0_REG: Register =
        Register { name: "AMUSERENR_EL0", read: read_sysreg::<spec::AMUSERENR_EL0> };
    const AMCNTENSET0_EL0_REG: Register =
        Register { name: "AMCNTENSET0_EL0", read: read_sysreg::<spec::AMCNTENSET0_EL0> };
    const AMCNTENSET1_EL0_REG: Register =
        Register { name: "AMCNTENSET1_EL0", read: read_sysreg::<spec::AMCNTENSET1_EL0> };

    /// The four architected group 0 counters, `AMEVCNTR0<n>_EL0`.
    const GROUP0_COUNTERS: [Register; MAX_GROUP0_COUNTERS] = [
        Register { name: "AMEVCNTR00_EL0 (CPU_CYCLES)", read: read_sysreg::<spec::AMEVCNTR00_EL0> },
        Register { name: "AMEVCNTR01_EL0 (CNT_CYCLES)", read: read_sysreg::<spec::AMEVCNTR01_EL0> },
        Register {
            name: "AMEVCNTR02_EL0 (INST_RETIRED)",
            read: read_sysreg::<spec::AMEVCNTR02_EL0>,
        },
        Register {
            name: "AMEVCNTR03_EL0 (STALL_BACKEND_MEM)",
            read: read_sysreg::<spec::AMEVCNTR03_EL0>,
        },
    ];

    /// Group 1 (auxiliary) counters, `AMEVCNTR1<n>_EL0`.
    const GROUP1_COUNTERS: [Register; MAX_GROUP1_COUNTERS] = [
        Register { name: "AMEVCNTR10_EL0", read: read_sysreg::<spec::AMEVCNTR10_EL0> },
        Register { name: "AMEVCNTR11_EL0", read: read_sysreg::<spec::AMEVCNTR11_EL0> },
        Register { name: "AMEVCNTR12_EL0", read: read_sysreg::<spec::AMEVCNTR12_EL0> },
        Register { name: "AMEVCNTR13_EL0", read: read_sysreg::<spec::AMEVCNTR13_EL0> },
        Register { name: "AMEVCNTR14_EL0", read: read_sysreg::<spec::AMEVCNTR14_EL0> },
        Register { name: "AMEVCNTR15_EL0", read: read_sysreg::<spec::AMEVCNTR15_EL0> },
        Register { name: "AMEVCNTR16_EL0", read: read_sysreg::<spec::AMEVCNTR16_EL0> },
        Register { name: "AMEVCNTR17_EL0", read: read_sysreg::<spec::AMEVCNTR17_EL0> },
        Register { name: "AMEVCNTR18_EL0", read: read_sysreg::<spec::AMEVCNTR18_EL0> },
        Register { name: "AMEVCNTR19_EL0", read: read_sysreg::<spec::AMEVCNTR19_EL0> },
        Register { name: "AMEVCNTR110_EL0", read: read_sysreg::<spec::AMEVCNTR110_EL0> },
        Register { name: "AMEVCNTR111_EL0", read: read_sysreg::<spec::AMEVCNTR111_EL0> },
        Register { name: "AMEVCNTR112_EL0", read: read_sysreg::<spec::AMEVCNTR112_EL0> },
        Register { name: "AMEVCNTR113_EL0", read: read_sysreg::<spec::AMEVCNTR113_EL0> },
        Register { name: "AMEVCNTR114_EL0", read: read_sysreg::<spec::AMEVCNTR114_EL0> },
        Register { name: "AMEVCNTR115_EL0", read: read_sysreg::<spec::AMEVCNTR115_EL0> },
    ];

    /// Group 1 (auxiliary) event types, `AMEVTYPER1<n>_EL0`.
    const GROUP1_EVENT_TYPES: [Register; MAX_GROUP1_COUNTERS] = [
        Register { name: "AMEVTYPER10_EL0", read: read_sysreg::<spec::AMEVTYPER10_EL0> },
        Register { name: "AMEVTYPER11_EL0", read: read_sysreg::<spec::AMEVTYPER11_EL0> },
        Register { name: "AMEVTYPER12_EL0", read: read_sysreg::<spec::AMEVTYPER12_EL0> },
        Register { name: "AMEVTYPER13_EL0", read: read_sysreg::<spec::AMEVTYPER13_EL0> },
        Register { name: "AMEVTYPER14_EL0", read: read_sysreg::<spec::AMEVTYPER14_EL0> },
        Register { name: "AMEVTYPER15_EL0", read: read_sysreg::<spec::AMEVTYPER15_EL0> },
        Register { name: "AMEVTYPER16_EL0", read: read_sysreg::<spec::AMEVTYPER16_EL0> },
        Register { name: "AMEVTYPER17_EL0", read: read_sysreg::<spec::AMEVTYPER17_EL0> },
        Register { name: "AMEVTYPER18_EL0", read: read_sysreg::<spec::AMEVTYPER18_EL0> },
        Register { name: "AMEVTYPER19_EL0", read: read_sysreg::<spec::AMEVTYPER19_EL0> },
        Register { name: "AMEVTYPER110_EL0", read: read_sysreg::<spec::AMEVTYPER110_EL0> },
        Register { name: "AMEVTYPER111_EL0", read: read_sysreg::<spec::AMEVTYPER111_EL0> },
        Register { name: "AMEVTYPER112_EL0", read: read_sysreg::<spec::AMEVTYPER112_EL0> },
        Register { name: "AMEVTYPER113_EL0", read: read_sysreg::<spec::AMEVTYPER113_EL0> },
        Register { name: "AMEVTYPER114_EL0", read: read_sysreg::<spec::AMEVTYPER114_EL0> },
        Register { name: "AMEVTYPER115_EL0", read: read_sysreg::<spec::AMEVTYPER115_EL0> },
    ];

    /// What [`collect`] reads on one CPU, carried from the IPI callback back to
    /// the console thread that sent the IPI.
    ///
    /// The callback writes directly into these atomic fields on the console
    /// thread's stack, keeping the sample off the interrupted thread's stack.
    /// `Relaxed` is enough on every field: `sync_exec` synchronizes with the
    /// target CPU before returning to the console thread.
    struct SampleSlot {
        /// Set once the callback has filled this slot. It stays clear if the
        /// callback never ran, which happens if the CPU went offline first.
        stored: AtomicBool,
        /// `ID_AA64PFR0_EL1`. If it reports no AMU, nothing else was read.
        id_aa64pfr0: AtomicU64,
        amcr: AtomicU64,
        amcfgr: AtomicU64,
        amcgcr: AtomicU64,
        amuserenr: AtomicU64,
        /// `AMCNTENSET0_EL0`.
        enabled0: AtomicU64,
        /// Whether the kernel uses the counters of this CPU. Only then are
        /// `kernel_offsets` and `kernel_totals` filled in.
        kernel_enabled: AtomicBool,
        /// The offsets that the kernel accumulated across power-down.
        kernel_offsets: [AtomicU64; MAX_GROUP0_COUNTERS],
        /// What [`read_curr_cpu`] returned: the counters plus the offsets.
        kernel_totals: [AtomicU64; MAX_GROUP0_COUNTERS],
        /// Bit n is set if group 1 counter n is implemented.
        g1_mask: AtomicU64,
        /// `AMCNTENSET1_EL0`, read only if there are group 1 counters.
        enabled1: AtomicU64,
        /// `AMEVTYPER1<n>_EL0` of the counters in `g1_mask`.
        event_types: [AtomicU64; MAX_GROUP1_COUNTERS],
        /// The counters before and after the spin.
        before0: [AtomicU64; MAX_GROUP0_COUNTERS],
        after0: [AtomicU64; MAX_GROUP0_COUNTERS],
        before1: [AtomicU64; MAX_GROUP1_COUNTERS],
        after1: [AtomicU64; MAX_GROUP1_COUNTERS],
    }

    impl SampleSlot {
        const fn new() -> Self {
            Self {
                stored: AtomicBool::new(false),
                id_aa64pfr0: AtomicU64::new(0),
                amcr: AtomicU64::new(0),
                amcfgr: AtomicU64::new(0),
                amcgcr: AtomicU64::new(0),
                amuserenr: AtomicU64::new(0),
                enabled0: AtomicU64::new(0),
                kernel_enabled: AtomicBool::new(false),
                kernel_offsets: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
                kernel_totals: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
                g1_mask: AtomicU64::new(0),
                enabled1: AtomicU64::new(0),
                event_types: [const { AtomicU64::new(0) }; MAX_GROUP1_COUNTERS],
                before0: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
                after0: [const { AtomicU64::new(0) }; MAX_GROUP0_COUNTERS],
                before1: [const { AtomicU64::new(0) }; MAX_GROUP1_COUNTERS],
                after1: [const { AtomicU64::new(0) }; MAX_GROUP1_COUNTERS],
            }
        }
    }

    /// Which counters a CPU has, from its configuration registers.
    struct CounterSet {
        /// The number of group 0 counters, at most `MAX_GROUP0_COUNTERS`.
        g0_count: usize,
        /// Bit n is set if group 1 counter n is implemented.
        g1_mask: u16,
    }

    impl CounterSet {
        fn has_g1(&self, i: usize) -> bool {
            (self.g1_mask & (1u16 << i)) != 0
        }
    }

    /// Why [`read_config`] stopped early.
    enum Stop {
        /// The ID register reports no AMU, so nothing else was read.
        NoAmu,
        /// `read` returned `None`.
        ReadFailed,
    }

    /// Reads the ID register and the AMU configuration registers into `slot`
    /// (if given), in a fixed order, and returns which counters exist. Every
    /// register is read through `read`, and what was read so far decides what
    /// is read next. So this is the one place that knows which registers may be
    /// accessed.
    fn read_config(
        slot: Option<&SampleSlot>,
        mut read: impl FnMut(&Register) -> Option<u64>,
    ) -> Result<CounterSet, Stop> {
        let mut read = |reg: &Register| read(reg).ok_or(Stop::ReadFailed);
        let store = |field: fn(&SampleSlot) -> &AtomicU64, value: u64| {
            if let Some(slot) = slot {
                field(slot).store(value, Ordering::Relaxed);
            }
        };

        let id_aa64pfr0 = read(&ID_AA64PFR0_EL1_REG)?;
        store(|s| &s.id_aa64pfr0, id_aa64pfr0);
        let is_v1 = match ProcessorFeatureRegister0::from(id_aa64pfr0).try_amu() {
            Ok(IdAa64Pfr0Amu::None) => return Err(Stop::NoAmu),
            Ok(IdAa64Pfr0Amu::Amuv1) => true,
            Ok(IdAa64Pfr0Amu::Amuv1p1) | Err(_) => false,
        };

        store(|s| &s.amcr, read(&AMCR_EL0_REG)?);
        store(|s| &s.amcfgr, read(&AMCFGR_EL0_REG)?);
        let amcgcr_raw = read(&AMCGCR_EL0_REG)?;
        store(|s| &s.amcgcr, amcgcr_raw);
        store(|s| &s.amuserenr, read(&AMUSERENR_EL0_REG)?);
        store(|s| &s.enabled0, read(&AMCNTENSET0_EL0_REG)?);

        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(amcgcr_raw);
        let cg1nc = usize::from(amcgcr.cg1nc());
        let mut counters = CounterSet {
            g0_count: usize::from(amcgcr.cg0nc()).min(MAX_GROUP0_COUNTERS),
            g1_mask: 0,
        };

        // Group 1 discovery: AMUv1p1 can leave gaps, recorded in the implemented
        // counter bitmap of AMCG1IDR_EL0.
        // On AMUv1.0 that register does not exist (reading it is UNDEFINED) and
        // implemented counters are simply 0..CG1NC.
        if cg1nc > 0 {
            counters.g1_mask = if is_v1 {
                let n = cg1nc.min(MAX_GROUP1_COUNTERS);
                if n == MAX_GROUP1_COUNTERS { u16::MAX } else { (1u16 << n) - 1 }
            } else {
                ActivityMonitorsCounterGroup1IdRegister::from(read(&AMCG1IDR_EL0_REG)?).amevcntr1()
            };
            store(|s| &s.g1_mask, counters.g1_mask.into());
            store(|s| &s.enabled1, read(&AMCNTENSET1_EL0_REG)?);
            for (i, typer) in GROUP1_EVENT_TYPES.iter().enumerate() {
                if counters.has_g1(i) {
                    let event_type = read(typer)?;
                    if let Some(slot) = slot {
                        slot.event_types[i].store(event_type, Ordering::Relaxed);
                    }
                }
            }
        }

        Ok(counters)
    }

    /// Reads the AMU registers of the calling CPU into `slot` and samples its
    /// counters twice, `SPIN_MS` apart. The caller must keep the thread on this
    /// CPU. This prints nothing, so it can run in an IPI callback.
    fn collect(slot: &SampleSlot) {
        // The flag is read here, on the CPU that owns it, so that it belongs with
        // the registers in the same sample.
        slot.kernel_enabled.store(is_enabled_on_curr_cpu(), Ordering::Relaxed);
        let Ok(counters) = read_config(Some(slot), |reg| Some((reg.read)())) else {
            return;
        };

        // This runs in an IPI callback with interrupts disabled, so the offsets and the
        // totals belong together: this CPU cannot be suspended or turned off between the two.
        if let Some(totals) = read_curr_cpu() {
            let offsets = PERCPU_AMU[arch_curr_cpu_num() as usize].offsets().to_array();
            for (dst, val) in slot.kernel_offsets.iter().zip(offsets) {
                dst.store(val, Ordering::Relaxed);
            }
            for (dst, val) in slot.kernel_totals.iter().zip(totals.to_array()) {
                dst.store(val, Ordering::Relaxed);
            }
        }

        isb();
        for i in 0..counters.g0_count {
            slot.before0[i].store((GROUP0_COUNTERS[i].read)(), Ordering::Relaxed);
        }
        for i in 0..MAX_GROUP1_COUNTERS {
            if counters.has_g1(i) {
                slot.before1[i].store((GROUP1_COUNTERS[i].read)(), Ordering::Relaxed);
            }
        }
        // Keep this CPU busy between the two samples, so that the deltas show the
        // counters of a running core. This spin is only for the `k amu` command, no
        // other code path reaches it. Other kernel code reads the counters without
        // waiting. The spin runs in the IPI callback with interrupts disabled, so
        // this CPU handles no interrupts for `SPIN_MS`.
        spin_usecs(SPIN_MS * 1000);
        isb();
        for i in 0..counters.g0_count {
            slot.after0[i].store((GROUP0_COUNTERS[i].read)(), Ordering::Relaxed);
        }
        for i in 0..MAX_GROUP1_COUNTERS {
            if counters.has_g1(i) {
                slot.after1[i].store((GROUP1_COUNTERS[i].read)(), Ordering::Relaxed);
            }
        }
    }

    /// Runs [`collect`] on `cpu` in an IPI callback, so that the sample is taken
    /// at interrupt time. Returns `false` if the callback did not run, which
    /// means that the CPU went offline first.
    fn collect_in_ipi(cpu: cpu_num_t, slot: &SampleSlot) -> bool {
        // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
        unsafe {
            sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(cpu), || {
                collect(slot);
                slot.stored.store(true, Ordering::Relaxed);
            });
        }
        slot.stored.load(Ordering::Relaxed)
    }

    /// Reads `reg` on `cpu` in an IPI callback that does nothing else. Returns
    /// `None` if the callback did not run, which means that the CPU went
    /// offline first.
    fn read_reg_on_cpu(cpu: cpu_num_t, reg: &Register) -> Option<u64> {
        // `Relaxed` is enough for the same reason as in `SampleSlot`.
        let ran = AtomicBool::new(false);
        let value = AtomicU64::new(0);
        // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
        unsafe {
            sync_exec(MpIpiTarget::Mask, cpu_num_to_mask(cpu), || {
                value.store((reg.read)(), Ordering::Relaxed);
                ran.store(true, Ordering::Relaxed);
            });
        }
        ran.into_inner().then(|| value.into_inner())
    }

    /// The `-v` pass: reads once, on `cpu`, every register that [`collect`]
    /// reads there, with one IPI per register. The name of a register is
    /// printed before its IPI is sent, so that if the read hangs the CPU, the
    /// last line names the register. Returns false if the CPU went offline.
    fn read_each_register(cpu: cpu_num_t) -> bool {
        let read = |reg: &Register| {
            kprintln!("amu: cpu {}: reading {:s}", cpu, reg.name);
            let value = read_reg_on_cpu(cpu, reg)?;
            kprintln!("amu: cpu {}: {:s} = {:#x}", cpu, reg.name, value);
            Some(value)
        };

        let counters = match read_config(None, read) {
            Ok(counters) => counters,
            Err(Stop::NoAmu) => return true,
            Err(Stop::ReadFailed) => return false,
        };
        for reg in &GROUP0_COUNTERS[..counters.g0_count] {
            if read(reg).is_none() {
                return false;
            }
        }
        for (i, reg) in GROUP1_COUNTERS.iter().enumerate() {
            if counters.has_g1(i) && read(reg).is_none() {
                return false;
            }
        }
        true
    }

    /// The name of the `ID_AA64PFR0_EL1.AMU` value in `features`. This is the
    /// one place that names the AMU versions.
    fn amu_version_name(features: &Features) -> &'static str {
        match features.try_amu() {
            Ok(IdAa64Pfr0Amu::None) => "no AMU",
            Ok(IdAa64Pfr0Amu::Amuv1) => "AMUv1",
            Ok(IdAa64Pfr0Amu::Amuv1p1) => "AMUv1p1",
            Err(_) => "unknown AMU version",
        }
    }

    /// Prints what is recorded in memory about `cpu`'s AMU. This only reads
    /// memory, so it is also used when the AMU must not be touched.
    fn print_detected(cpu: cpu_num_t) {
        let features = PERCPU_AMU[cpu as usize].features();
        if !features.detected() {
            kprintln!("amu: cpu {}: init has not run on this CPU", cpu);
            return;
        }
        kprintln!(
            "amu: cpu {}: recorded ID_AA64PFR0_EL1.AMU = {:#x} ({:s})",
            cpu,
            features.amu_id(),
            amu_version_name(&features),
        );
        if features.has_config() {
            kprintln!(
                "amu: cpu {}: recorded {}-bit counters, group 0: {} (enabled={:#x}), \
                 group 1: {} (enabled={:#x})",
                cpu,
                features.counter_bits(),
                features.group0_counters(),
                features.enabled0(),
                features.group1_counters(),
                features.enabled1(),
            );
        }
    }

    /// Prints what [`collect`] read on `cpu`.
    fn print(cpu: cpu_num_t, sample: &SampleSlot) {
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);

        let id =
            Features::from_id_register(ProcessorFeatureRegister0::from(load(&sample.id_aa64pfr0)));
        kprintln!(
            "amu: cpu {}: {:s} (ID_AA64PFR0_EL1.AMU = {:#x})",
            cpu,
            amu_version_name(&id),
            id.amu_id(),
        );
        if !id.has_amu() {
            return;
        }

        let amcfgr = ActivityMonitorsConfigurationRegister::from(load(&sample.amcfgr));
        let amcgcr = ActivityMonitorsCounterGroupConfigurationRegister::from(load(&sample.amcgcr));
        let cg0nc = usize::from(amcgcr.cg0nc());
        let cg1nc = usize::from(amcgcr.cg1nc());
        let g0_count = cg0nc.min(MAX_GROUP0_COUNTERS);
        let g1_mask = load(&sample.g1_mask);
        let has_g1 = |i: usize| (g1_mask & (1 << i)) != 0;

        kprintln!(
            "amu: cpu {}: AMCR={:#x} AMUSERENR={:#x} AMCFGR={:#x} (N={}, {}b, groups={}, HDBG={})",
            cpu,
            load(&sample.amcr),
            load(&sample.amuserenr),
            amcfgr.bits(),
            amcfgr.counters(),
            amcfgr.counter_bits(),
            amcfgr.counter_groups(),
            u8::from(amcfgr.hdbg()),
        );
        kprintln!(
            "amu: cpu {}: group 0: {} counters (enabled={:#x}), group 1: {} counters",
            cpu,
            cg0nc,
            load(&sample.enabled0),
            cg1nc,
        );
        if sample.kernel_enabled.load(Ordering::Relaxed) {
            let [cycles, cnt, inst, stall_mem] =
                core::array::from_fn(|i| load(&sample.kernel_offsets[i]));
            kprintln!(
                "amu: cpu {}: kernel offsets: cycles={:#x} cnt={:#x} inst={:#x} stall_mem={:#x}",
                cpu,
                cycles,
                cnt,
                inst,
                stall_mem,
            );
            let [cycles, cnt, inst, stall_mem] =
                core::array::from_fn(|i| load(&sample.kernel_totals[i]));
            kprintln!(
                "amu: cpu {}: kernel totals:  cycles={:#x} cnt={:#x} inst={:#x} stall_mem={:#x}",
                cpu,
                cycles,
                cnt,
                inst,
                stall_mem,
            );
        }

        if cg1nc > 0 {
            kprintln!(
                "amu: cpu {}: group 1: mask={:#x} enabled={:#x}",
                cpu,
                g1_mask,
                load(&sample.enabled1),
            );
            for (i, typer) in GROUP1_EVENT_TYPES.iter().enumerate() {
                if has_g1(i) {
                    kprintln!(
                        "amu: cpu {}:   {:s} = {:#x}",
                        cpu,
                        typer.name,
                        load(&sample.event_types[i]),
                    );
                }
            }
        }

        for i in 0..g0_count {
            let after = load(&sample.after0[i]);
            let delta = after.wrapping_sub(load(&sample.before0[i]));
            kprintln!(
                "amu: cpu {}:   {:s}: +{} in {} ms (now={:#x})",
                cpu,
                GROUP0_COUNTERS[i].name,
                delta,
                SPIN_MS,
                after,
            );
        }
        for i in 0..MAX_GROUP1_COUNTERS {
            if has_g1(i) {
                let after = load(&sample.after1[i]);
                let delta = after.wrapping_sub(load(&sample.before1[i]));
                kprintln!(
                    "amu: cpu {}:   {:s}: +{} in {} ms (now={:#x})",
                    cpu,
                    GROUP1_COUNTERS[i].name,
                    delta,
                    SPIN_MS,
                    after,
                );
            }
        }

        if g0_count >= 2 {
            let d_cycles = load(&sample.after0[0]).wrapping_sub(load(&sample.before0[0]));
            let d_cnt = load(&sample.after0[1]).wrapping_sub(load(&sample.before0[1]));
            // The reference counter ticks at the rate of the system counter. Use
            // the timer's frequency, which a board can override when firmware
            // reports a wrong `CNTFRQ_EL0`.
            let timer_hz = u64::try_from(ticks_per_second()).unwrap_or(0);
            if let Some(mhz) = implied_clock_mhz(d_cycles, d_cnt, timer_hz) {
                kprintln!("amu: cpu {}: implied core clock ~{} MHz during spin", cpu, mhz);
            }
        }

        let advancing = g0_count == MAX_GROUP0_COUNTERS
            && load(&sample.after0[0]).wrapping_sub(load(&sample.before0[0])) > 0
            && load(&sample.after0[1]).wrapping_sub(load(&sample.before0[1])) > 0
            && load(&sample.after0[2]).wrapping_sub(load(&sample.before0[2])) > 0;
        kprintln!(
            "amu: cpu {}: {:s}",
            cpu,
            if advancing {
                "OK (group 0 counters readable and advancing)"
            } else {
                "group 0 counters readable but not all advancing"
            },
        );
    }

    fn usage(cmd: &str) {
        kprintln!("usage: k {:s} [-v] [cpu]", cmd);
        kprintln!("Inspects the Arm Activity Monitors Unit (read-only) on every online CPU,");
        kprintln!("or only on [cpu], one CPU at a time. Each CPU is sampled in an IPI, with");
        kprintln!(
            "its interrupts disabled for about {} ms. With -v, each register is first",
            SPIN_MS
        );
        kprintln!("read in an IPI of its own, and its name is logged before that IPI is sent.");
        kprintln!("Reads no register unless the kernel was booted with");
        kprintln!("kernel.arm64.enable-amu=true. Without it, only prints the AMU version that");
        kprintln!("each CPU reported when it was initialized.");
        kprintln!("If EL3 or EL2 traps AMU register access (CPTR_EL3.TAM, CPTR_EL2.TAM), the");
        kprintln!("first read can hang the CPU. Boot with kernel.bypass-debuglog to see the");
        kprintln!("last -v line.");
    }

    /// # Safety
    ///
    /// `argv` must point to `argc` initialized `CmdArgs` whose `arg_str` fields point to
    /// NUL-terminated strings, and `argc` is at least 1.
    unsafe extern "C" fn cmd_amu(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
        if argc < 1 {
            return Status::INVALID_ARGS.into_raw();
        }
        // SAFETY: The caller guarantees `argv` points to `argc` initialized `CmdArgs`, and
        // `argc` is at least 1 here.
        let args = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
        let cmd = args[0].as_str();

        let mut verbose = false;
        let mut target_cpu: Option<cpu_num_t> = None;

        for arg in &args[1..] {
            let s = arg.as_str();
            match s {
                "help" | "-h" | "--help" => {
                    usage(cmd);
                    return ZX_OK;
                }
                "-v" | "--verbose" => verbose = true,
                _ => {
                    if target_cpu.is_some() {
                        kprintln!("amu: unexpected argument '{:s}'", s);
                        usage(cmd);
                        return Status::INVALID_ARGS.into_raw();
                    }
                    match s.parse::<cpu_num_t>() {
                        Ok(cpu) => target_cpu = Some(cpu),
                        Err(_) => {
                            kprintln!("amu: invalid cpu '{:s}'", s);
                            usage(cmd);
                            return Status::INVALID_ARGS.into_raw();
                        }
                    }
                }
            }
        }

        // The CPU argument is checked the same way whether or not the option is set.
        let online = get_online_mask();
        let targets = match target_cpu {
            Some(cpu) => {
                if (cpu as usize) >= PerCpu::processor_count()
                    || (online & cpu_num_to_mask(cpu)) == 0
                {
                    kprintln!("amu: cpu {} is not online", cpu);
                    return Status::INVALID_ARGS.into_raw();
                }
                cpu_num_to_mask(cpu)
            }
            None => online,
        };

        // The kernel does not access the AMU registers unless the boot option allows it,
        // because firmware can trap them. What each CPU found in its ID register is in memory.
        if !BootOptions::get().arm64_enable_amu {
            for cpu in 0..PerCpu::processor_count() as cpu_num_t {
                if (targets & cpu_num_to_mask(cpu)) != 0 {
                    print_detected(cpu);
                }
            }
            kprintln!("amu: disabled, boot with kernel.arm64.enable-amu=true to use this command");
            return Status::BAD_STATE.into_raw();
        }

        kprintln!("amu: running at EL{}", arm64_get_boot_el());

        for cpu in 0..PerCpu::processor_count() as cpu_num_t {
            if (targets & cpu_num_to_mask(cpu)) == 0 {
                continue;
            }
            if !is_cpu_online(cpu) {
                kprintln!("amu: cpu {}: went offline, skipping", cpu);
                continue;
            }
            print_detected(cpu);
            // Printed before the first register read, so that a hang in firmware can be
            // attributed to a CPU.
            kprintln!("amu: cpu {}: probing", cpu);
            if verbose && !read_each_register(cpu) {
                kprintln!("amu: cpu {}: went offline, skipping", cpu);
                continue;
            }
            let sample = SampleSlot::new();
            if !collect_in_ipi(cpu, &sample) {
                kprintln!("amu: cpu {}: went offline, skipping", cpu);
                continue;
            }
            kprintln!(
                "amu: cpu {}: kernel state: {:s}",
                cpu,
                if sample.kernel_enabled.load(Ordering::Relaxed) { "enabled" } else { "disabled" },
            );
            print(cpu, &sample);
        }

        ZX_OK
    }

    static_command!(
        CMD_AMU,
        c"amu".as_ptr(),
        c"inspect the Arm Activity Monitors Unit".as_ptr(),
        cmd_amu,
        CMD_AVAIL_NORMAL
    );
}

#[cfg(ktest)]
/// Unit tests for arm64 AMU detection, offset persistence, and live reads.
#[unittest::suite(name = "arm64_amu")]
mod tests {
    use core::sync::atomic::Ordering;

    use unittest::{
        assert_eq, assert_false, assert_true, expect_eq, expect_false, expect_gt, expect_true,
    };

    use boot_options::BootOptions;
    use libarch::arm64::{
        ActivityMonitorsConfigurationRegister, ActivityMonitorsCounterGroupConfigurationRegister,
        ID_AA64PFR0_EL1, IdAa64Pfr0Amu, ProcessorFeatureRegister0, isb,
    };

    use super::{
        AMUSERENR_EL0, Counters, Features, MAX_DELTA_CYCLES, PERCPU_AMU, PerCpuAmu,
        implied_clock_mhz, is_enabled_on_curr_cpu, read_curr_cpu,
    };
    use crate::arch_rs::InterruptDisableGuard;
    use crate::arch_rs::arm64::mp::arch_curr_cpu_num;

    /// Tests `implied_clock_mhz` for zero inputs, typical values, rounding, and range limits.
    #[test]
    fn test_implied_clock_mhz() {
        assert_true!(implied_clock_mhz(1000, 0, 38_400_000).is_none());
        assert_true!(implied_clock_mhz(1000, 100, 0).is_none());
        assert_true!(implied_clock_mhz(0, 384_000, 38_400_000) == Some(0));

        // 24M cycles over 10 ms at 38.4 MHz constant counter => 2400 MHz.
        assert_true!(implied_clock_mhz(24_000_000, 384_000, 38_400_000) == Some(2400));

        // A 1000 second window, where `delta_cycles * cntfrq_hz` would overflow
        // u64: 2.4 GHz at 38.4 MHz still yields 2400 MHz.
        assert_true!(
            implied_clock_mhz(2_400_000_000_000, 38_400_000_000, 38_400_000) == Some(2400)
        );

        // 3 GHz over 10 ms with a 1 GHz reference.
        assert_true!(implied_clock_mhz(30_000_000, 10_000_000, 1_000_000_000) == Some(3000));

        // A ratio that is not exact in binary (2000 / 24) is truncated, which
        // loses a few Hz. Rounding to the nearest MHz still gives 2000 MHz.
        assert_true!(implied_clock_mhz(20_000_000, 240_000, 24_000_000) == Some(2000));
        // 2400.6 MHz rounds up.
        assert_true!(implied_clock_mhz(24_006_000, 384_000, 38_400_000) == Some(2401));

        // The largest accepted cycle delta: (2^44 - 1) / 2^38 * 38.4 MHz is just
        // under 2457.6 MHz.
        assert_true!(MAX_DELTA_CYCLES == (1 << 44) - 1);
        assert_true!(implied_clock_mhz(MAX_DELTA_CYCLES, 1 << 38, 38_400_000) == Some(2458));
        // One more cycle does not fit once scaled, so there is no result.
        assert_true!(implied_clock_mhz(MAX_DELTA_CYCLES + 1, 1 << 38, 38_400_000).is_none());

        // The largest frequency whose product still fits: 2^13 * 2^30 Hz = 2^43 Hz.
        assert_true!(implied_clock_mhz(1 << 43, 1 << 30, 1 << 30) == Some(8_796_093));
        // Twice that ratio makes `ratio * cntfrq_hz` reach 2^64: no result.
        assert_true!(implied_clock_mhz(1 << 43, 1 << 29, 1 << 30).is_none());

        // Extreme inputs return None and do not panic or divide by zero.
        assert_true!(implied_clock_mhz(MAX_DELTA_CYCLES, 1, 38_400_000).is_none());
        assert_true!(implied_clock_mhz(u64::MAX, 1, 38_400_000).is_none());
        assert_true!(implied_clock_mhz(u64::MAX, u64::MAX, u64::MAX).is_none());
        assert_true!(implied_clock_mhz(1, u64::MAX, u64::MAX) == Some(0));
    }

    /// Builds a feature record from an `ID_AA64PFR0_EL1.AMU` field value.
    fn features_with_amu(amu: u64) -> Features {
        // The other ID register fields are set, to check that they are ignored.
        let other = !ProcessorFeatureRegister0::AMU_MASK;
        Features::from_id_register(ProcessorFeatureRegister0::from(
            (amu << ProcessorFeatureRegister0::AMU_SHIFT) | other,
        ))
    }

    /// Tests the feature record that is built from the ID register alone.
    #[test]
    fn test_features_from_id_register() {
        // A CPU that was never initialized has a zero record.
        let never = Features::from(0);
        assert_false!(never.detected());
        assert_false!(never.has_amu());
        assert_false!(never.is_usable());

        let none = features_with_amu(0);
        assert_true!(none.detected());
        assert_false!(none.has_amu());
        assert_true!(matches!(none.try_amu(), Ok(IdAa64Pfr0Amu::None)));
        assert_eq!(none.amu_id(), 0);

        let v1 = features_with_amu(1);
        assert_true!(v1.detected());
        assert_true!(v1.has_amu());
        assert_true!(matches!(v1.try_amu(), Ok(IdAa64Pfr0Amu::Amuv1)));
        assert_eq!(v1.amu_id(), 1);

        let v1p1 = features_with_amu(2);
        assert_true!(v1p1.has_amu());
        assert_true!(matches!(v1p1.try_amu(), Ok(IdAa64Pfr0Amu::Amuv1p1)));

        // A value from a newer CPU is kept as it is, and counts as an AMU.
        let newer = features_with_amu(0xf);
        assert_true!(newer.detected());
        assert_true!(newer.has_amu());
        assert_true!(newer.try_amu().is_err());
        assert_eq!(newer.amu_id(), 0xf);

        // Without the configuration registers nothing else is known, and the
        // counters are not usable.
        for features in [none, v1, v1p1, newer] {
            assert_false!(features.has_config());
            assert_false!(features.is_usable());
            assert_true!(features.detected());
            assert_eq!(features.counter_bits(), 0);
            assert_eq!(features.group0_counters(), 0);
            assert_eq!(features.group1_counters(), 0);
            assert_eq!(features.enabled0(), 0);
            assert_eq!(features.enabled1(), 0);
        }
    }

    /// Tests the configuration in a feature record and which configurations the kernel accepts.
    #[test]
    fn test_features_config() {
        let config_with_amu = |amu: u64, amcfgr: u64, amcgcr: u64, enabled0: u64, enabled1: u64| {
            let mut features = features_with_amu(amu);
            features.set_config(
                ActivityMonitorsConfigurationRegister::from(amcfgr),
                ActivityMonitorsCounterGroupConfigurationRegister::from(amcgcr),
                enabled0,
                enabled1,
            );
            features
        };
        let config = |amcfgr: u64, amcgcr: u64, enabled0: u64, enabled1: u64| {
            config_with_amu(1, amcfgr, amcgcr, enabled0, enabled1)
        };

        // Seven 64-bit counters: four in group 0 and three in group 1.
        let typical = config(0x1100_3f06, 0x0304, 0xf, 0x7);
        assert_true!(typical.has_config());
        assert_eq!(typical.counter_bits(), 64);
        assert_eq!(typical.group0_counters(), 4);
        assert_eq!(typical.group1_counters(), 3);
        assert_eq!(typical.enabled0(), 0xf);
        assert_eq!(typical.enabled1(), 0x7);
        assert_true!(typical.is_usable());
        // The ID register part is kept.
        assert_true!(typical.detected());
        assert_eq!(typical.amu_id(), 1);
        // The record survives being stored as a word.
        assert_true!(Features::from(typical.bits()) == typical);

        // Group 1 does not matter to the kernel.
        assert_true!(config(0x0000_3f03, 0x0004, 0xf, 0).is_usable());
        assert_true!(config(0x1000_3f13, 0x1004, 0xf, 0xffff).is_usable());
        assert_eq!(config(0x1000_3f13, 0x1004, 0xf, 0xffff).enabled1(), 0xffff);
        // More group 0 counters than the architected four are fine.
        assert_true!(config(0x0000_3f04, 0x0005, 0x1f, 0).is_usable());

        // Counters that are not 64 bits wide.
        assert_false!(config(0x0000_1f03, 0x0004, 0xf, 0).is_usable());
        assert_eq!(config(0x0000_1f03, 0x0004, 0xf, 0).counter_bits(), 32);
        // Fewer than four group 0 counters.
        assert_false!(config(0x0000_3f02, 0x0003, 0x7, 0).is_usable());
        assert_false!(config(0x0000_3f02, 0x0300, 0xf, 0x7).is_usable());
        // A group 0 counter that is not enabled.
        assert_false!(config(0x0000_3f03, 0x0004, 0x7, 0).is_usable());
        assert_false!(config(0x0000_3f03, 0x0004, 0xe, 0).is_usable());
        assert_false!(config(0x0000_3f03, 0x0004, 0, 0).is_usable());

        // The same configuration is usable with any AMU version, and not
        // without an AMU.
        assert_true!(config_with_amu(2, 0x1100_3f06, 0x0304, 0xf, 0x7).is_usable());
        assert_true!(config_with_amu(0xf, 0x1100_3f06, 0x0304, 0xf, 0x7).is_usable());
        assert_false!(config_with_amu(0, 0x1100_3f06, 0x0304, 0xf, 0x7).is_usable());
    }

    /// Tests that a suspend that disabled counters updates the record and stops their use.
    #[test]
    fn test_disable_after_suspend() {
        let mut features = features_with_amu(1);
        features.set_config(
            ActivityMonitorsConfigurationRegister::from(0x1100_3f06),
            ActivityMonitorsCounterGroupConfigurationRegister::from(0x0304),
            0xf,
            0x7,
        );
        assert_true!(features.is_usable());

        let slot = PerCpuAmu::new();
        slot.set_features(features);
        slot.enabled.store(true, Ordering::Relaxed);
        assert_false!(slot.take_pending_disabled_after_resume());

        slot.disable_after_suspend(0x3, Counters::default());
        assert_false!(slot.is_enabled());
        assert_true!(slot.take_pending_disabled_after_resume());
        assert_false!(slot.take_pending_disabled_after_resume());
        let after = slot.features();
        assert_eq!(after.enabled0(), 0x3);
        assert_false!(after.is_usable());
        // Nothing else in the record changes.
        features.set_enabled0(0x3);
        assert_true!(after == features);
    }

    /// Tests per-CPU offset accumulation across multiple power-down cycles and u64 wrap.
    #[test]
    fn test_percpu_offset_accumulation() {
        let slot = PerCpuAmu::new();
        assert_false!(slot.is_enabled());
        assert_true!(slot.offsets() == Counters::default());

        let before_first_off = Counters {
            cpu_cycles: 1_000,
            cnt_cycles: 100,
            inst_retired: 800,
            stall_backend_mem: 50,
        };
        assert_true!(slot.read_with_offset(before_first_off) == before_first_off);

        // First power-down saves hardware counts into offsets.
        slot.accumulate(before_first_off);
        let after_first_on =
            Counters { cpu_cycles: 250, cnt_cycles: 25, inst_retired: 200, stall_backend_mem: 10 };
        let total_after_first = slot.read_with_offset(after_first_on);
        assert_eq!(total_after_first.cpu_cycles, 1_250);
        assert_eq!(total_after_first.cnt_cycles, 125);
        assert_eq!(total_after_first.inst_retired, 1_000);
        assert_eq!(total_after_first.stall_backend_mem, 60);

        // Second power-down folds the post-resume hardware counts on top.
        slot.accumulate(after_first_on);
        let after_second_on =
            Counters { cpu_cycles: 500, cnt_cycles: 50, inst_retired: 400, stall_backend_mem: 20 };
        let total_after_second = slot.read_with_offset(after_second_on);
        assert_eq!(total_after_second.cpu_cycles, 1_750);
        assert_eq!(total_after_second.cnt_cycles, 175);
        assert_eq!(total_after_second.inst_retired, 1_400);
        assert_eq!(total_after_second.stall_backend_mem, 80);

        // Wrapping across u64::MAX preserves exact deltas via `wrapping_sub`.
        let wrap_slot = PerCpuAmu::new();
        let near_max = Counters {
            cpu_cycles: u64::MAX - 10,
            cnt_cycles: u64::MAX - 5,
            inst_retired: u64::MAX - 1,
            stall_backend_mem: u64::MAX,
        };
        wrap_slot.accumulate(near_max);
        let post_wrap =
            Counters { cpu_cycles: 25, cnt_cycles: 10, inst_retired: 2, stall_backend_mem: 1 };
        let wrapped = wrap_slot.read_with_offset(post_wrap);
        let delta = wrapped.wrapping_sub(near_max);
        assert_eq!(delta.cpu_cycles, 25);
        assert_eq!(delta.cnt_cycles, 10);
        assert_eq!(delta.inst_retired, 2);
        assert_eq!(delta.stall_backend_mem, 1);
    }

    /// Tests the offsets for each way a power-down can treat the counters.
    #[test]
    fn test_power_down_cases() {
        let before = Counters {
            cpu_cycles: 1_000,
            cnt_cycles: 100,
            inst_retired: 800,
            stall_backend_mem: 50,
        };
        let more =
            Counters { cpu_cycles: 30, cnt_cycles: 3, inst_retired: 20, stall_backend_mem: 1 };
        let kept = before.wrapping_add(more);

        // A suspend that keeps the counters, as expected: nothing is added.
        let slot = PerCpuAmu::new();
        assert_false!(slot.fold_after_suspend(before, kept));
        assert_false!(slot.take_pending_reset_by_suspend());
        assert_true!(slot.offsets() == Counters::default());
        assert_true!(slot.read_with_offset(kept) == kept);
        // The same when the counters did not move at all.
        assert_false!(slot.fold_after_suspend(before, before));
        assert_false!(slot.take_pending_reset_by_suspend());
        assert_true!(slot.offsets() == Counters::default());

        // A suspend that resets the counters: their saved values are added,
        // and the deferred reset log is armed once per CPU.
        let slot = PerCpuAmu::new();
        assert_true!(slot.fold_after_suspend(before, more));
        assert_true!(slot.take_pending_reset_by_suspend());
        assert_false!(slot.take_pending_reset_by_suspend());
        assert_true!(slot.offsets() == before);
        assert_true!(slot.read_with_offset(more) == kept);
        // A second reset still folds offsets, without re-arming the log.
        assert_true!(slot.fold_after_suspend(before, more));
        assert_false!(slot.take_pending_reset_by_suspend());

        // A suspend that resets only some counters: only those are added.
        let slot = PerCpuAmu::new();
        let mixed = Counters { inst_retired: 20, stall_backend_mem: 1, ..kept };
        assert_true!(slot.fold_after_suspend(before, mixed));
        let offsets = slot.offsets();
        assert_eq!(offsets.cpu_cycles, 0);
        assert_eq!(offsets.cnt_cycles, 0);
        assert_eq!(offsets.inst_retired, 800);
        assert_eq!(offsets.stall_backend_mem, 50);
        assert_true!(slot.read_with_offset(mixed) == kept);

        // CPU_OFF that restarts the counters, as expected: the last values are
        // added at power-off, and the check afterwards finds nothing.
        let slot = PerCpuAmu::new();
        assert_true!(slot.check_after_cpu_on(more).is_none());
        slot.note_cpu_off(before);
        assert_true!(slot.offsets() == before);
        assert_true!(slot.check_after_cpu_on(more) == Some(false));
        assert_true!(slot.read_with_offset(more) == kept);
        // The check is for one power-off only.
        assert_true!(slot.check_after_cpu_on(more).is_none());

        // CPU_OFF that keeps the counters: the check reports it. The offsets
        // are not changed, so the last values are counted twice.
        let slot = PerCpuAmu::new();
        slot.note_cpu_off(before);
        assert_true!(slot.check_after_cpu_on(kept) == Some(true));
        assert_true!(slot.offsets() == before);
        assert_true!(slot.read_with_offset(kept) == before.wrapping_add(kept));

        // A counter that was still zero at power-off says nothing either way.
        let slot = PerCpuAmu::new();
        slot.note_cpu_off(Counters { stall_backend_mem: 0, ..before });
        assert_true!(slot.check_after_cpu_on(more) == Some(false));

        // A suspend that leaves the counters unusable stops tracking, and the totals do not go
        // backwards when the counters are enabled again and have restarted.
        let slot = PerCpuAmu::new();
        slot.enabled.store(true, Ordering::Relaxed);
        slot.disable_after_suspend(0x3, before);
        assert_false!(slot.is_enabled());
        assert_true!(slot.read_with_offset(Counters::default()) == before);
    }

    /// Tests this CPU's init record and, if the kernel uses its AMU, its live counters.
    #[test]
    fn test_live_amu_state() {
        let _irqd = InterruptDisableGuard::new();
        let features = PERCPU_AMU[arch_curr_cpu_num() as usize].features();
        expect_true!(features.detected());
        // The ID register can be read whether or not the AMU may be used.
        let id = Features::from_id_register(ID_AA64PFR0_EL1.read());
        expect_eq!(features.amu_id(), id.amu_id());
        // The kernel uses the counters of exactly the CPUs whose record says
        // that they are usable.
        expect_eq!(is_enabled_on_curr_cpu(), features.is_usable());
        if !BootOptions::get().arm64_enable_amu {
            // Nothing but the ID register was read.
            expect_false!(features.has_config());
            expect_false!(is_enabled_on_curr_cpu());
        }
        if BootOptions::get().arm64_enable_amu && features.has_amu() {
            expect_eq!(AMUSERENR_EL0.read(), 0);
        }
        if !is_enabled_on_curr_cpu() {
            expect_true!(read_curr_cpu().is_none());
        } else {
            expect_true!(features.is_usable());
            let first = read_curr_cpu();
            expect_true!(first.is_some());
            let mut acc = 0u64;
            for i in 0..64u64 {
                acc = acc.wrapping_add(core::hint::black_box(i));
            }
            core::hint::black_box(acc);
            // `read_curr_cpu()` omits `isb()` for hot-path performance, so
            // synchronize before the second read to prevent speculative
            // reordering ahead of the loop.
            isb();
            let second = read_curr_cpu();
            expect_true!(second.is_some());
            if let (Some(first), Some(second)) = (first, second) {
                let delta = second.wrapping_sub(first);
                expect_gt!(delta.cpu_cycles, 0);
                expect_gt!(delta.inst_retired, 0);
            }
        }
    }
}
