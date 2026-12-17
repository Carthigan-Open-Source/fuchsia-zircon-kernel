// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Arm Activity Monitors Unit (FEAT_AMUv1 / FEAT_AMUv1p1) support and the
//! read-only `k amu` diagnostic command.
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
//! The command reads nothing unless the kernel was booted with
//! `kernel.arm64.enable-amu=true`. With the option set, it only checks
//! `ID_AA64PFR0_EL1.AMU` before it reads AMU registers. If a higher exception
//! level has not enabled access (EL3 firmware leaves `CPTR_EL3.TAM` set, or
//! EL2 leaves `CPTR_EL2.TAM` set under a kernel at EL1), the first read traps
//! and can hang the CPU. The `-v` lines go through the debuglog, which reaches
//! the serial console asynchronously, so the last line may be lost in such a
//! hang unless the kernel was booted with `kernel.bypass-debuglog`.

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

    use super::implied_clock_mhz;
    use crate::arch_rs::arm64::arch::arm64_get_boot_el;
    use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
    use crate::kernel::mp::{MpIpiTarget, get_online_mask, is_cpu_online, sync_exec};
    use crate::kernel::percpu::PerCpu;
    use crate::kernel::types::{cpu_num_t, cpu_num_to_mask};
    use crate::platform_rs::timer::ticks_per_second;
    use crate::top::debug::spin_usecs;

    /// How long each CPU spins between the two counter samples.
    const SPIN_MS: u32 = 1;
    const MAX_GROUP0_COUNTERS: usize = 4;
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
    const AMCR_EL0: Register = Register { name: "AMCR_EL0", read: read_sysreg::<spec::AMCR_EL0> };
    const AMCFGR_EL0: Register =
        Register { name: "AMCFGR_EL0", read: || libarch::arm64::AMCFGR_EL0.read().bits() };
    const AMCGCR_EL0: Register =
        Register { name: "AMCGCR_EL0", read: || libarch::arm64::AMCGCR_EL0.read().bits() };
    const AMCG1IDR_EL0: Register =
        Register { name: "AMCG1IDR_EL0", read: || libarch::arm64::AMCG1IDR_EL0.read().bits() };
    const AMUSERENR_EL0: Register =
        Register { name: "AMUSERENR_EL0", read: read_sysreg::<spec::AMUSERENR_EL0> };
    const AMCNTENSET0_EL0: Register =
        Register { name: "AMCNTENSET0_EL0", read: read_sysreg::<spec::AMCNTENSET0_EL0> };
    const AMCNTENSET1_EL0: Register =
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

        store(|s| &s.amcr, read(&AMCR_EL0)?);
        store(|s| &s.amcfgr, read(&AMCFGR_EL0)?);
        let amcgcr_raw = read(&AMCGCR_EL0)?;
        store(|s| &s.amcgcr, amcgcr_raw);
        store(|s| &s.amuserenr, read(&AMUSERENR_EL0)?);
        store(|s| &s.enabled0, read(&AMCNTENSET0_EL0)?);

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
                ActivityMonitorsCounterGroup1IdRegister::from(read(&AMCG1IDR_EL0)?).amevcntr1()
            };
            store(|s| &s.g1_mask, counters.g1_mask.into());
            store(|s| &s.enabled1, read(&AMCNTENSET1_EL0)?);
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
        let Ok(counters) = read_config(Some(slot), |reg| Some((reg.read)())) else {
            return;
        };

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

    /// Prints what [`collect`] read on `cpu`.
    fn print(cpu: cpu_num_t, sample: &SampleSlot) {
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);

        match ProcessorFeatureRegister0::from(load(&sample.id_aa64pfr0)).try_amu() {
            Ok(IdAa64Pfr0Amu::None) => {
                kprintln!("amu: cpu {}: no AMU (ID_AA64PFR0_EL1.AMU = 0)", cpu);
                return;
            }
            Ok(IdAa64Pfr0Amu::Amuv1) => {
                kprintln!("amu: cpu {}: AMUv1 (ID_AA64PFR0_EL1.AMU = 1)", cpu);
            }
            Ok(IdAa64Pfr0Amu::Amuv1p1) => {
                kprintln!("amu: cpu {}: AMUv1p1 (ID_AA64PFR0_EL1.AMU = 2)", cpu);
            }
            Err(raw) => {
                kprintln!("amu: cpu {}: AMU (ID_AA64PFR0_EL1.AMU = {:#x})", cpu, raw.0);
            }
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
        kprintln!("Reads nothing unless the kernel was booted with kernel.arm64.enable-amu=true.");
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

        // The kernel does not access the AMU registers unless the boot option allows it,
        // because firmware can trap them.
        if !BootOptions::get().arm64_enable_amu {
            kprintln!("amu: disabled, boot with kernel.arm64.enable-amu=true to use this command");
            return Status::BAD_STATE.into_raw();
        }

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

        kprintln!("amu: running at EL{}", arm64_get_boot_el());

        for cpu in 0..PerCpu::processor_count() as cpu_num_t {
            if (targets & cpu_num_to_mask(cpu)) == 0 {
                continue;
            }
            if !is_cpu_online(cpu) {
                kprintln!("amu: cpu {}: went offline, skipping", cpu);
                continue;
            }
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
/// Unit tests for the arm64 AMU frequency helper.
#[unittest::suite(name = "arm64_amu")]
mod tests {
    use unittest::assert_true;

    use super::{MAX_DELTA_CYCLES, implied_clock_mhz};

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
}
