// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Platform support for the generic arm64 platform: early init and the persistent RAM carve-up,
//! CPU and system suspend through PSCI, CPU topology and secondary CPU bring-up, the resource
//! ranges, and the panic and halt paths.

use crate::arch_rs::arm64::{
    MPIDR_EL1_RAW, amu, arch_curr_cpu_num, arch_max_num_cpus, arch_mp_cpu_unplug,
    arch_mp_prep_cpu_unplug, arch_mp_send_ipi, arch_register_mpid, arch_set_num_cpus,
    arm64_create_secondary_stack, arm64_free_secondary_stack, arm64_mmu_early_init,
    arm64_secondary_resume_start_paddr, arm64_secondary_start_paddr, clean_dcache_range,
    cpu_num_to_mpidr, wfi,
};
use crate::arch_rs::{disable_ints, ints_disabled};
use crate::arm_generic_timer::{
    platform_restore_cntkctl_curr_cpu, platform_restore_timer_curr_cpu,
    platform_resume_timer_curr_cpu, platform_save_cntkctl_curr_cpu, platform_stop_timer,
    platform_suspend_timer_curr_cpu,
};
use crate::backtrace::Backtrace;
#[cfg(console_enabled)]
use crate::console::panic_shell_start;
use crate::control_region::ControlRegion;
use crate::crashlog::MIN_CRASHLOG_SIZE;
use crate::jtrace::{
    IS_PERSISTENT as JTRACE_IS_PERSISTENT,
    TARGET_PERSISTENT_BUFFER_SIZE as JTRACE_TARGET_PERSISTENT_BUFFER_SIZE, TraceBufferType,
    jtrace_dump, jtrace_set_location,
};
use crate::kernel::align::{CpuAligned, cpu_align_exclusive};
use crate::kernel::cpu_distance_map::CpuDistanceMap;
use crate::kernel::mp::{
    MpIpi, MpIpiTarget, SMP_MAX_CPUS, get_online_mask, set_curr_cpu_offline, set_curr_cpu_online,
};
use crate::kernel::percpu::PerCpu;
use crate::kernel::relaxed_atomic::RelaxedAtomicBool;
use crate::kernel::scheduler::ScopedCpuIdleState;
use crate::kernel::thread::{self, ThreadPtr};
use crate::kernel::types::{BOOT_CPU_ID, cpu_mask_t, cpu_num_t, cpu_num_to_mask};
use crate::lockup_detector::{lockup_percpu_init, lockup_percpu_shutdown};
use crate::object::ResourceDispatcher;
use crate::pdev_interrupt::{
    interrupt_get_base_vector, interrupt_get_max_vector, resume_interrupts_curr_cpu,
    shutdown_interrupts_curr_cpu, suspend_interrupts_curr_cpu,
};
use crate::pdev_power::{
    PowerCpuState, PowerRebootFlags, power_cpu_off, power_cpu_on, power_get_cpu_state,
    power_reboot, power_shutdown, power_system_resume, power_system_suspend,
};
use crate::persistent_debuglog_rs::{
    PERSISTENT_RAM_ALLOCATION_GRANULARITY, TARGET_PERSISTENT_DEBUGLOG_SIZE,
};
use crate::platform_rs::crashlog::PlatformCrashlog;
use crate::platform_rs::debug::platform_serial_drain_tx;
use crate::platform_rs::mapped_crashlog::MappedCrashlog;
use crate::platform_rs::power::{
    CpuIdleError, CpuIdleOutcome, PlatformAllowDomainPowerDown, PlatformDeferrableTimers,
    PlatformHaltAction, ZirconCrashReason,
};
use crate::platform_rs::timer::{
    DurationMono, InstantBoot, current_boot_time, current_mono_time, timer_current_boot_ticks,
};
use crate::power_management::{
    ControlInterface, IdlePowerState, MAX_IDLE_SELECTION_CANDIDATES, coordination_scope_mask,
};
use crate::psci::{
    CpuPoweredDown, PsciCpuResumeContext, PsciCpuSuspendMaxScope, PsciSuspendMode,
    psci_cpu_off_resumable, psci_cpu_suspend, psci_get_suspend_mode, psci_is_cpu_suspend_supported,
    psci_is_powerdown_power_state, psci_is_set_suspend_mode_supported,
    psci_is_system_suspend_supported, psci_might_powerdown, psci_select_cpu_suspend_power_state,
    psci_set_suspend_mode, psci_system_suspend,
};
#[cfg(ktest)]
use crate::psci::{PSCI_DENIED_IN_W0, psci_fake_cpu_off_for_test};
use crate::sst_timer::{sst_timer_arm_deadline, sst_timer_disarm, sst_timer_set_handler};
use crate::thread_sampler::{sampler_percpu_init, sampler_percpu_shutdown};
use crate::vm::pmm;
use crate::{debuglog_rs as debuglog, persistent_debuglog_rs as persistent_debuglog, topology};
use boot_options::BootOptions;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, Ordering};
use debug::{dprintf, ltracef};
use kprint::kprint;
use lazy_init::{LazyInit, NoCheck};
use phys_handoff::Handoff;
use zr::static_assert;
use zx_status::Status;
use zx_types::{
    ARM_SMC_SERVICE_CALL_NUM_MAX, ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_MMIO, ZX_RSRC_KIND_SMC,
    ZX_RSRC_KIND_SYSTEM, ZX_RSRC_SYSTEM_COUNT,
};

const LOCAL_TRACE: u32 = 0;

unsafe extern "C" {
    /// The start of the kernel load image, from kernel.ld. Only its address is used.
    static __executable_start: [u8; 0];
    /// The end of the kernel load image, from kernel.ld. Only its address is used.
    static _end: [u8; 0];
}

static PANIC_STARTED: AtomicBool = AtomicBool::new(false);
static HALTED: AtomicBool = AtomicBool::new(false);

/// Whether this platform implementation supports CPU suspend. Written on the boot CPU before the
/// secondary CPUs start, and never afterwards.
static CPU_SUSPEND_SUPPORTED: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// Whether this platform implementation supports system suspend. Written on the boot CPU before
/// the secondary CPUs start, and never afterwards.
static SYSTEM_SUSPEND_SUPPORTED: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// Used for `platform_suspend_cpu` coordination.
static CONTROL_REGION: LazyInit<ControlRegion, NoCheck> = LazyInit::uninit();

cpu_align_exclusive! {
    /// Bitmask of CPUs currently entering or residing in a runtime PSCI idle state via
    /// [`platform_enter_psci_idle`], paired with each CPU's governor-selected `scope_cpu_mask` in
    /// [`PSCI_IDLE_VOTED_SCOPES`] so peers that selected only a per-CPU state (because their timer
    /// horizon is shorter than the domain break-even residency) block OS-initiated domain
    /// power-down.
    ///
    /// `Acquire`/`Release`/`AcqRel` suffice: each CPU stores its scope (`Release`) before setting
    /// its bit (`fetch_or(..., AcqRel)`) and clears its scope (`Release`) before
    /// `fetch_and(..., AcqRel)`; peers seeing a set bit synchronize via the `PSCI_IDLE_CPU_MASK`
    /// release sequence, and any entry/exit race is resolved by PSCI `DENIED`/`INVALID_ARGS`
    /// cascade.
    static PSCI_IDLE_CPU_MASK: AtomicU64 = AtomicU64::new(0);
}
static PSCI_IDLE_VOTED_SCOPES: [CpuAligned<AtomicU64>; SMP_MAX_CPUS] =
    [const { CpuAligned::new(AtomicU64::new(0)) }; SMP_MAX_CPUS];

/// Set `Release` by [`platform_init_idle_wakeup_timer`] once an always-on idle wakeup timer is
/// active so [`platform_prepare_psci_idle`] promotes `StateType`-compatible OSI candidates only
/// when `LOCAL_TIMER_STOPS` domain states are actually selectable.
static IDLE_WAKEUP_TIMER_ACTIVE: AtomicBool = AtomicBool::new(false);

const OSI_TIMER_STOP_RETENTION_BIT: u8 = 1 << 0;
const OSI_TIMER_STOP_POWERDOWN_BIT: u8 = 1 << 1;

/// Per-CPU bitmask of PSCI `StateType`s (`OSI_TIMER_STOP_RETENTION_BIT` and/or
/// `OSI_TIMER_STOP_POWERDOWN_BIT`) used by enabled multi-CPU `LOCAL_TIMER_STOPS` domain states in
/// that CPU's registered energy model.
///
/// Updated under the CPU's scheduler `queue_lock_` in [`platform_on_idle_states_updated`] and read
/// in [`platform_prepare_psci_idle`] so any shallower OSI candidate `S` that EL3 could legally
/// promote into an enclosing `LOCAL_TIMER_STOPS` domain state `D` (`!is_powerdown(D) ||
/// is_powerdown(S)`) is promoted to `local_timer_stops = true` at pack time. This closes the
/// check-to-SMC ABA lost-wakeup window even when `D` is absent from the horizon-filtered
/// `candidates` slice and allows [`PSCI_IDLE_VOTED_SCOPES`] to remain a single `AtomicU64` per CPU
/// (assuming all CPUs sharing a hardware domain state agree on its `LOCAL_TIMER_STOPS` property).
static PSCI_OSI_DOMAIN_TIMER_STOP_TYPES: [CpuAligned<AtomicU8>; SMP_MAX_CPUS] =
    [const { CpuAligned::new(AtomicU8::new(0)) }; SMP_MAX_CPUS];

/// Maximum number of distinct PSCI `power_state` IDs permanently disabled after firmware returns
/// `Status::INVALID_ARGS` on a per-CPU state or under platform-coordinated mode.
const MAX_DISABLED_PSCI_STATES: usize = 16;

/// Lock-free append-only set (up to [`MAX_DISABLED_PSCI_STATES`] entries) of PSCI `power_state`
/// IDs permanently skipped after firmware rejects them with `Status::INVALID_ARGS` in a context
/// where sibling low-power state incompatibility cannot occur (`!osi_enabled || scope_cpu_mask ==
/// 0`).
///
/// Each slot holds `0` when unoccupied or `(OCCUPIED_BIT | u64::from(power_state))` once
/// populated so `power_state == 0` is distinguishable from an empty slot.
struct DisabledPsciStates {
    slots: [AtomicU64; MAX_DISABLED_PSCI_STATES],
}

impl DisabledPsciStates {
    const OCCUPIED_BIT: u64 = 1u64 << 32;

    const fn new() -> Self {
        Self { slots: [const { AtomicU64::new(0) }; MAX_DISABLED_PSCI_STATES] }
    }

    #[inline]
    const fn encode(power_state: u32) -> u64 {
        Self::OCCUPIED_BIT | (power_state as u64)
    }

    /// Returns `true` if `power_state` has been permanently disabled.
    #[inline]
    fn contains(&self, power_state: u32) -> bool {
        let encoded = Self::encode(power_state);
        // `Relaxed` suffices: slots guard no external non-atomic payload and transition
        // `0 -> encoded` at most once; a concurrent insert race only delays observing the newly
        // disabled state until a subsequent check.
        self.slots
            .iter()
            .map(|slot| slot.load(Ordering::Relaxed))
            .take_while(|&v| v != 0)
            .any(|v| v == encoded)
    }

    /// Records `power_state` as permanently disabled. Returns `true` when this call newly inserted
    /// `power_state` (and `false` if already present or the fixed table is full).
    #[cold]
    fn insert(&self, power_state: u32) -> bool {
        let encoded = Self::encode(power_state);
        for slot in &self.slots {
            // Strong CAS is required: `Err(_)` advances to the next slot, so a spurious failure
            // on an empty slot would leave a hole that stops `contains` early and allows
            // duplicate entries. `AcqRel`/`Acquire` synchronizes with earlier slot writes so the
            // populated prefix happens-before `insert` returns.
            match slot.compare_exchange(0, encoded, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(existing) if existing == encoded => return false,
                Err(_) => {}
            }
        }
        false
    }
}

static DISABLED_PSCI_STATES: DisabledPsciStates = DisabledPsciStates::new();

#[inline]
fn is_psci_state_disabled(power_state: u32) -> bool {
    DISABLED_PSCI_STATES.contains(power_state)
}

/// Returns `true` when an idle state identified by `(interface, control_argument)` is supported
/// by the ARM64 PSCI runtime idle backend and has not been disabled by `DISABLED_PSCI_STATES`.
#[inline]
pub fn platform_is_idle_state_supported(
    interface: ControlInterface,
    control_argument: u64,
) -> bool {
    match interface {
        ControlInterface::ArmPsci => u32::try_from(control_argument).is_ok_and(|power_state| {
            platform_supports_cpu_idle() && !is_psci_state_disabled(power_state)
        }),
        _ => false,
    }
}

/// Whether this platform implementation supports powering a CPU off and resuming it in place (see
/// [`platform_suspend_off_cpu`]). Written on the boot CPU before the secondary CPUs start, and
/// never afterwards.
static SUSPEND_OFF_CPU_SUPPORTED: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// While a CPU is powered off by [`platform_suspend_off_cpu`], the register state it saved on its
/// stack, which [`platform_resume_off_cpu`] hands to PSCI CPU_ON. Null otherwise.
///
/// Safety invariant: a non-null entry observed while the firmware reports that CPU as off points
/// to a live, aligned `PsciCpuResumeContext` on that CPU's stack, and stays that way until the CPU
/// has resumed and cleared the entry.
static CPU_OFF_CONTEXT: [AtomicPtr<PsciCpuResumeContext>; SMP_MAX_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; SMP_MAX_CPUS];

/// Returns the `OSI_TIMER_STOP_*` bitmask of PSCI `StateType`s used by enabled multi-CPU
/// `LOCAL_TIMER_STOPS` domain states covering `cpu_num` in `idle_states`.
fn compute_osi_domain_timer_stop_types<F, D>(
    cpu_num: cpu_num_t,
    idle_states: &[IdlePowerState],
    mut is_powerdown: F,
    mut is_disabled: D,
) -> u8
where
    F: FnMut(u32) -> bool,
    D: FnMut(u32) -> bool,
{
    if cpu_num >= u64::BITS {
        return 0;
    }
    let cpu_bit = 1u64 << cpu_num;
    let mut bits = 0u8;
    for state in idle_states {
        if !state.local_timer_stops() || state.control() != ControlInterface::ArmPsci {
            continue;
        }
        let scope = coordination_scope_mask(state.scope_cpu_mask());
        if scope == 0 || (scope & cpu_bit) == 0 {
            continue;
        }
        let Ok(power_state) = u32::try_from(state.control_argument()) else {
            continue;
        };
        if is_disabled(power_state) {
            continue;
        }
        if is_powerdown(power_state) {
            bits |= OSI_TIMER_STOP_POWERDOWN_BIT;
        } else {
            bits |= OSI_TIMER_STOP_RETENTION_BIT;
        }
    }
    bits
}

/// Returns `true` when an OSI peer entering an enabled enclosing `LOCAL_TIMER_STOPS` domain state
/// with `StateType` bits `osi_timer_stop_types` could legally promote a core resting in a state
/// with `target_is_powerdown` (`!is_powerdown(D) || is_powerdown(S)`).
#[inline]
const fn osi_state_type_may_stop_timer(
    osi_timer_stop_types: u8,
    target_is_powerdown: bool,
) -> bool {
    (osi_timer_stop_types & OSI_TIMER_STOP_RETENTION_BIT) != 0
        || (target_is_powerdown && (osi_timer_stop_types & OSI_TIMER_STOP_POWERDOWN_BIT) != 0)
}

/// Refreshes [`PSCI_OSI_DOMAIN_TIMER_STOP_TYPES`] for `cpu_num` whenever its registered energy
/// model idle states change.
///
/// Called under `cpu_num`'s scheduler `queue_lock_` with interrupts disabled.
pub fn platform_on_idle_states_updated(cpu_num: cpu_num_t, idle_states: &[IdlePowerState]) {
    let cpu_idx = cpu_num as usize;
    if cpu_idx >= SMP_MAX_CPUS {
        return;
    }
    let bits = if platform_supports_cpu_idle() {
        compute_osi_domain_timer_stop_types(
            cpu_num,
            idle_states,
            psci_is_powerdown_power_state,
            is_psci_state_disabled,
        )
    } else {
        0
    };
    PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().store(bits, Ordering::Release);
}

/// The platform's crashlog implementation, backed by the persistent RAM range
/// that `allocate_persistent_ram` carves out for it.
static MAPPED_CRASHLOG: LazyInit<MappedCrashlog, NoCheck> = LazyInit::uninit();

/// Whether EFI services are expected on this platform.
pub fn platform_is_efi_expected() -> bool {
    false
}

/// Returns [`CONTROL_REGION`].
///
/// # Safety
///
/// [`platform_early_init`] must have run.
unsafe fn control_region() -> &'static ControlRegion {
    // SAFETY: `platform_early_init` initializes `CONTROL_REGION`, and the caller guarantees that it
    // has run.
    unsafe { CONTROL_REGION.get_unchecked() }
}

fn halt_other_cpus() {
    if !HALTED.swap(true, Ordering::SeqCst) {
        // stop the other cpus
        kprint!("stopping other cpus\n");
        arch_mp_send_ipi(MpIpiTarget::AllButLocal, 0, MpIpi::Halt);

        // spin for a while
        // TODO: find a better way to spin at this low level
        for _ in 0..100_000_000 {
            libarch::r#yield();
        }
    }
}

/// Difference on SMT systems is that the AFF0 (cpu_id) level is implicit and not stored in the
/// info.
fn to_smt_mpid(info: &zbi::TopologyArm64Info, cpu_id: u8) -> u64 {
    (u64::from(info.cluster_3_id) << 32)
        | (u64::from(info.cluster_2_id) << 16)
        | (u64::from(info.cluster_1_id) << 8)
        | u64::from(cpu_id)
}

fn to_mpid(info: &zbi::TopologyArm64Info) -> u64 {
    (u64::from(info.cluster_3_id) << 32)
        | (u64::from(info.cluster_2_id) << 16)
        | (u64::from(info.cluster_1_id) << 8)
        | u64::from(info.cpu_id)
}

/// The arm64 information of the processor `node`.
///
/// Panics, as `topology_cpu_init` does, if `node` is not an arm64 processor.
fn arm64_info(node: &topology::Node) -> &zbi::TopologyArm64Info {
    match node.entity() {
        zbi::TopologyEntity::Processor(zbi::TopologyProcessor {
            architecture_info: zbi::TopologyArchitectureInfo::Arm64(info),
            ..
        }) => info,
        _ => panic!("Invalid processor node."),
    }
}

// TODO(https://fxbug.dev/42180675): Refactor platform_panic_start.
/// Informs the system that a panic message is about to be printed and that `platform_halt` will
/// be called shortly. Stops the other CPUs first if `halt_others` is set.
pub fn platform_panic_start(halt_others: bool) {
    disable_ints();
    debuglog::dlog_panic_start();

    if halt_others {
        halt_other_cpus();
    }

    if !PANIC_STARTED.swap(true, Ordering::SeqCst) {
        debuglog::dlog_bluescreen_init();
        // Attempt to dump the current debug trace buffer, if we have one.
        jtrace_dump(TraceBufferType::Current);
    }
}

/// Stops the calling CPU.
///
/// # Safety
///
/// [`platform_early_init`] must have run.
pub unsafe fn platform_halt_cpu() -> ! {
    // TODO(https://fxbug.dev/450973098): Considering modeling offline CPUs as already in the
    // control region.
    // SAFETY: The caller guarantees that `platform_early_init` has run.
    unsafe { control_region() }.unregister();

    let result = power_cpu_off();
    // should have never returned
    panic!("power_cpu_off returned {}", Status::result_into_raw(result) as u32);
}

/// Returns true iff this platform supports [`platform_suspend_cpu`].
pub fn platform_supports_suspend_cpu() -> bool {
    CPU_SUSPEND_SUPPORTED.load()
}

/// Returns true iff this platform supports runtime CPU idle via [`platform_prepare_psci_idle`] and
/// [`platform_enter_psci_idle`].
pub fn platform_supports_cpu_idle() -> bool {
    CPU_SUSPEND_SUPPORTED.load()
}

/// Returns true iff this platform supports [`platform_suspend_system`].
pub fn platform_supports_suspend_system() -> bool {
    SYSTEM_SUSPEND_SUPPORTED.load()
}

/// Registers `handler` with this platform's always-on idle wakeup timer (if present) and enables
/// its interrupt.
// TODO(https://fxbug.dev/596000235): Unify SST and `Armv7MmioTimer` behind a shared
// lock-order-safe always-on wakeup timer abstraction for `IdleWakeupBroadcast` and
// `SuspendWakeupTimer`.
pub fn platform_init_idle_wakeup_timer(handler: fn()) -> Result<(), Status> {
    sst_timer_set_handler(handler)?;
    IDLE_WAKEUP_TIMER_ACTIVE.store(true, Ordering::Release);
    Ok(())
}

/// Programs this platform's always-on idle wakeup timer to fire at `deadline` relative to `now`
/// (`ZX_CLOCK_BOOT`), returning the effective armed boot instant (`<= deadline`) or `None` if no
/// always-on wakeup timer is available.
///
/// Must be called with interrupts disabled.
pub fn platform_arm_idle_wakeup_timer(
    now: InstantBoot,
    deadline: InstantBoot,
) -> Option<InstantBoot> {
    sst_timer_arm_deadline(now.0, deadline.0).map(InstantBoot)
}

/// Disarms this platform's always-on idle wakeup timer and clears any latched interrupt state.
///
/// Must be called with interrupts disabled.
pub fn platform_disarm_idle_wakeup_timer() {
    sst_timer_disarm();
}

// TODO(https://fxbug.dev/417558115): Expand to include a deadline parameter
// that's used to wake the CPU based on the boot time clock.
/// Suspends the calling CPU. If `allow_domain` is [`PlatformAllowDomainPowerDown::Yes`], the power
/// domain encapsulating the calling CPU may also be suspended and powered down.
///
/// When [`platform_supports_suspend_cpu`] is `true`, set up an interrupt that will wake the CPU and
/// resume execution before calling.
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, and
/// that the calling thread is a kernel-only thread (no `ThreadDispatcher` / user half, because
/// this routine saves only the minimum required register state). On `arm64`, a power-down resume
/// resets `TTBR0_EL1` to the root lower page table rather than restoring any attached user
/// `VmAspace`, and context switches skip reloading `TTBR0_EL1` when switching to the same
/// `VmAspace` or between a unified `VmAspace` and its paired restricted `VmAspace`
/// (`old_ttbr == ttbr`), so neither the caller nor any thread on the calling CPU using that
/// `VmAspace` (or its paired unified/restricted `VmAspace`) may perform any
/// `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is reloaded by switching to a
/// `VmAspace` with a different root page table (or none).
#[inline(never)]
pub unsafe fn platform_suspend_cpu(
    allow_domain: PlatformAllowDomainPowerDown,
) -> Result<(), Status> {
    ltracef!(
        "platform_suspend_cpu cpu-{} current_boot_time={} allow_domain={}\n",
        arch_curr_cpu_num(),
        current_boot_time().0,
        u32::from(allow_domain == PlatformAllowDomainPowerDown::Yes)
    );

    // TODO(https://fxbug.dev/458140022): Once we have figured out the cause of "negative time" we
    // can remove this assert.
    let boot_ticks_before = timer_current_boot_ticks().0;
    debug_assert!(boot_ticks_before >= 0, "boot_ticks_before={}", boot_ticks_before);

    debug_assert!(!thread::preempt_is_enabled());
    debug_assert!(ints_disabled());
    // Make sure this thread is a kernel-only thread.
    // Otherwise, we might need to save and restore some vector/floating-point
    // state if we are going to power down.
    debug_assert!({
        // SAFETY: Threading is up whenever a CPU suspends.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the running thread, which stays valid while it runs this.
        unsafe { current.user_thread_raw() }.is_null()
    });

    if !CPU_SUSPEND_SUPPORTED.load() {
        return Err(Status::NOT_SUPPORTED);
    }

    // SAFETY: Only `platform_init` sets `CPU_SUSPEND_SUPPORTED`, checked above, and its contract
    // requires `platform_early_init` to have run.
    let control_region = unsafe { control_region() };

    let cpu_might_power_down = psci_might_powerdown();

    // Power-domain idle states use OS-initiated coordination (`CONTROL_REGION` only passes
    // `last_to_enter = true` on the last CPU), so only request them when OSI mode was enabled; see
    // `platform_init`.
    let max_scope = if psci_get_suspend_mode() == PsciSuspendMode::OsInitiated
        && allow_domain == PlatformAllowDomainPowerDown::Yes
    {
        PsciCpuSuspendMaxScope::CpuAndMore
    } else {
        PsciCpuSuspendMaxScope::CpuOnly
    };

    if cpu_might_power_down {
        // SAFETY: Interrupts and preemption are disabled on this CPU, which runs threads so its
        // `PerCpu` is installed, and `lockup_init` ran on the boot CPU before `platform_init` set
        // `CPU_SUSPEND_SUPPORTED` (checked above).
        unsafe { lockup_percpu_shutdown() };
        // SAFETY: CPU suspend is enabled only by `platform_init`, which runs after
        // `driver_handoff_post_vm` (where the interrupt controller registers its ops) and
        // `arm_generic_timer_init` (which initializes `TIMER_IRQ`).
        if unsafe { platform_suspend_timer_curr_cpu() }.is_err() {
            // Keep the pre-existing suspend behavior: never leave the local comparator armed.
            platform_stop_timer();
        }
        // SAFETY: Same as above (`driver_handoff_post_vm` registered interrupt controller ops).
        let _ = unsafe { suspend_interrupts_curr_cpu() };
    }

    let result;

    {
        let last_to_enter = !control_region.try_enter();
        if last_to_enter {
            control_region.close_enter();
        }

        let power_state = psci_select_cpu_suspend_power_state(max_scope, last_to_enter);

        ltracef!(
            "platform_suspend_cpu for cpu-{}, current_boot_time={}, suspending...\n",
            arch_curr_cpu_num(),
            current_boot_time().0
        );
        // The following call may not return for an arbitrarily long time.
        // SAFETY: The caller meets the interrupt, preemption, and kernel-only thread (including
        // `TTBR0_EL1` / user `VmAspace`) requirements, which are `psci_cpu_suspend`'s too.
        result = unsafe { psci_cpu_suspend(power_state) };
        ltracef!(
            "psci_cpu_suspend for cpu-{}, status {}\n",
            arch_curr_cpu_num(),
            Status::result_into_raw(result.map(|_| ()))
        );

        debug_assert!(ints_disabled());

        let first_to_leave = !control_region.try_leave();
        if first_to_leave {
            // TODO(https://fxbug.dev/458140022): Once we have figured out the cause of "negative
            // time" we can remove this assert.
            let boot_ticks_after = timer_current_boot_ticks().0;
            debug_assert!(boot_ticks_after >= 0, "boot_ticks_after={}", boot_ticks_after);
            debug_assert!(
                boot_ticks_before <= boot_ticks_after,
                "boot_ticks_before={} boot_ticks_after={}",
                boot_ticks_before,
                boot_ticks_after
            );

            control_region.open_leave();
        }
    }

    if cpu_might_power_down {
        // SAFETY: As for `suspend_interrupts_curr_cpu` above.
        let status = unsafe { resume_interrupts_curr_cpu() };
        debug_assert!(
            status.is_ok(),
            "resume_interrupts_curr_cpu: {}",
            Status::result_into_raw(status)
        );
        // SAFETY: As for `platform_suspend_timer_curr_cpu` above.
        let status = unsafe { platform_resume_timer_curr_cpu() };
        debug_assert!(
            status.is_ok(),
            "platform_resume_timer_curr_cpu: {}",
            Status::result_into_raw(status)
        );
        // SAFETY: Interrupts and preemption are disabled on this CPU, which runs threads so its
        // `PerCpu` is installed, `lockup_percpu_shutdown` above stopped heartbeats on this CPU, and
        // `lockup_init`, the platform timer, and the global PRNG were initialized before
        // `platform_init` set `CPU_SUSPEND_SUPPORTED` (checked above).
        unsafe { lockup_percpu_init() };
        amu::log_pending_resume_curr_cpu();
    } else {
        // If the requested power state isn't a "power down" power state, then make
        // sure we did not in fact power down.
        debug_assert!(result.is_err() || result == Ok(CpuPoweredDown::No));
    }

    ltracef!(
        "platform_suspend_cpu for cpu-{} current_boot_time={}, done\n",
        arch_curr_cpu_num(),
        current_boot_time().0
    );

    result.map(|_| ())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PsciEntryPlan {
    /// Index within the `candidates` slice passed to [`resolve_psci_entry_plan`] to request.
    candidate_pos: usize,
    /// `true` when `candidates[candidate_pos]` is a multi-CPU domain state and all online peers
    /// in its scope were already in a compatible domain-eligible idle state.
    domain_last_cpu: bool,
}

/// Filters `idle_mask` down to CPUs in `required_scope` whose own governor-selected primary domain
/// scope covers `required_scope` (`(peer_voted_scope & required_scope) == required_scope`).
///
/// A peer CPU whose own horizon only cleared a per-CPU state (`peer_voted_scope == 0`) or a
/// narrower sub-domain must not allow the last arriving CPU to pull the wider domain into a state
/// that will wake before break-even residency.
fn filter_domain_eligible_idle_mask<F>(
    idle_mask: u64,
    required_scope: u64,
    mut peer_voted_scope: F,
) -> u64
where
    F: FnMut(usize) -> u64,
{
    if required_scope == 0 {
        return 0;
    }
    let mut candidates = idle_mask & required_scope;
    let mut eligible = 0u64;
    while candidates != 0 {
        let peer = candidates.trailing_zeros() as usize;
        let peer_bit = 1u64 << peer;
        candidates &= !peer_bit;
        if (peer_voted_scope(peer) & required_scope) == required_scope {
            eligible |= peer_bit;
        }
    }
    eligible
}

#[inline]
fn load_peer_voted_scope(peer: usize) -> u64 {
    if peer < SMP_MAX_CPUS { PSCI_IDLE_VOTED_SCOPES[peer].get().load(Ordering::Acquire) } else { 0 }
}

/// Snapshot of cluster and PSCI coordination inputs used to select or retry a PSCI idle target.
#[derive(Clone, Copy, Debug)]
struct PsciEntryEnv {
    cpu_bit: u64,
    online_mask: u64,
    idle_mask: u64,
    osi_enabled: bool,
    set_suspend_mode_supported: bool,
}

/// Callbacks queried by [`resolve_psci_entry_plan`] and [`plan_denied_retry`].
struct PsciEntryQueries<F, D, P> {
    peer_voted_scope: F,
    is_disabled: D,
    domain_peer_remaining: P,
}

/// Peer readiness state for a multi-CPU domain candidate relative to the calling CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DomainPeerReadiness {
    /// At least one online peer is active/ineligible, or the domain excludes the calling online CPU.
    NotReady,
    /// The calling CPU is the only online CPU in the domain (no online peers to query).
    AllOffline,
    /// At least one other online peer exists and every online peer is idle with a compatible vote.
    AllIdle,
}

/// Maximum number of ordered runtime PSCI idle candidates packed into [`PreparedPsciIdle`].
const MAX_PSCI_IDLE_CANDIDATES: usize = MAX_IDLE_SELECTION_CANDIDATES;
static_assert!(MAX_PSCI_IDLE_CANDIDATES <= u8::MAX as usize);

/// Compact PSCI `CPU_SUSPEND` target unpacked from an [`IdlePowerState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PsciIdleTarget {
    /// Raw 32-bit PSCI `power_state` argument passed to `CPU_SUSPEND`.
    power_state: u32,
    /// Bitmask of CPUs coordinated by a shared domain state (`0` for per-CPU states).
    scope_cpu_mask: u64,
    /// Sorted 0-based index of this state in `EnergyModel::idle_states`.
    state_index: u8,
    /// Original 0-based index in the caller's `candidates: &[IdlePowerState]` slice, preserved in
    /// [`CpuIdleOutcome::candidate_pos`] even if unsupported entries were skipped while packing.
    candidate_pos: u8,
    /// Minimum remaining sleep duration required across all domain peers before the last core
    /// entering a multi-CPU domain state may request it (`IdlePowerState::min_effective_sleep_ns`).
    min_effective_sleep: DurationMono,
    /// `true` when entering this state stops the calling CPU's local architectural timer.
    local_timer_stops: bool,
}

/// Ordered deepest-to-shallowest chain of PSCI runtime idle targets packed inside
/// [`PreparedPsciIdle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PsciIdleCandidates {
    targets: [PsciIdleTarget; MAX_PSCI_IDLE_CANDIDATES],
    len: u8,
}

impl PsciIdleCandidates {
    #[inline]
    const fn new() -> Self {
        Self {
            targets: [PsciIdleTarget {
                power_state: 0,
                scope_cpu_mask: 0,
                state_index: 0,
                candidate_pos: 0,
                min_effective_sleep: DurationMono::ZERO,
                local_timer_stops: false,
            }; MAX_PSCI_IDLE_CANDIDATES],
            len: 0,
        }
    }

    /// Appends a target (normalizing single-CPU `scope_cpu_mask` values to `0` via
    /// [`coordination_scope_mask`]), returning `false` if the chain is already full.
    #[inline]
    fn push(&mut self, mut target: PsciIdleTarget) -> bool {
        let idx = usize::from(self.len);
        if idx >= MAX_PSCI_IDLE_CANDIDATES {
            core::hint::cold_path();
            return false;
        }
        target.scope_cpu_mask = coordination_scope_mask(target.scope_cpu_mask);
        self.targets[idx] = target;
        self.len += 1;
        true
    }

    /// Packs `ControlInterface::ArmPsci` candidates with `u32` `power_state` arguments from
    /// `states`, preserving each entry's original slice position in `candidate_pos`.
    ///
    /// Returns `Err(Status::INVALID_ARGS)` if `states.len() > MAX_PSCI_IDLE_CANDIDATES`.
    fn from_idle_states(states: &[IdlePowerState]) -> Result<Self, Status> {
        if states.len() > MAX_PSCI_IDLE_CANDIDATES {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        let mut out = Self::new();
        for (pos, state) in states.iter().enumerate() {
            if state.control() != ControlInterface::ArmPsci {
                continue;
            }
            let Ok(power_state) = u32::try_from(state.control_argument()) else {
                continue;
            };
            let Some(min_effective_sleep_ns) = state.min_effective_sleep_ns() else {
                continue;
            };
            let pushed = out.push(PsciIdleTarget {
                power_state,
                scope_cpu_mask: state.scope_cpu_mask(),
                state_index: state.state_index(),
                candidate_pos: pos as u8,
                min_effective_sleep: DurationMono::from_nanos(min_effective_sleep_ns),
                local_timer_stops: state.local_timer_stops(),
            });
            debug_assert!(pushed);
        }
        Ok(out)
    }

    #[inline]
    fn as_slice(&self) -> &[PsciIdleTarget] {
        &self.targets[..usize::from(self.len)]
    }

    /// Promotes `local_timer_stops` to `true` on any candidate whose PSCI `StateType` is
    /// compatible with an enabled enclosing OSI `LOCAL_TIMER_STOPS` domain state
    /// (`osi_timer_stop_types`), ensuring both wakeup broadcast registration and local-timer
    /// suspend/restore run on every entry into that candidate.
    fn apply_osi_domain_timer_stop_coverage<F>(
        &mut self,
        osi_timer_stop_types: u8,
        mut is_powerdown: F,
    ) where
        F: FnMut(u32) -> bool,
    {
        if osi_timer_stop_types == 0 {
            return;
        }
        for target in &mut self.targets[..usize::from(self.len)] {
            if !target.local_timer_stops
                && osi_state_type_may_stop_timer(
                    osi_timer_stop_types,
                    is_powerdown(target.power_state),
                )
            {
                target.local_timer_stops = true;
            }
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Returns `true` when `Status::INVALID_ARGS` (`PSCI_INVALID_PARAMETERS`) from `psci_cpu_suspend`
/// unambiguously identifies a rejected `power_state` encoding rather than a transient OS-initiated
/// sibling-state incompatibility race (per ARM PSCI DEN0022F.b §5.4.5, an OSI domain request may
/// return `INVALID_PARAMETERS` if a sibling core rests in an incompatible local low-power state).
#[inline]
const fn should_disable_on_invalid_args(osi_enabled: bool, target: PsciIdleTarget) -> bool {
    !osi_enabled || target.scope_cpu_mask == 0
}

/// Resolves which candidate in `candidates` (ordered deepest to shallowest with strictly narrowing
/// coordination scopes) to request given `env` and `queries` (peer voted scopes, permanently
/// disabled PSCI states, and per-scope earliest peer remaining sleep).
///
/// Walks `candidates` deepest to shallowest, skipping any state permanently disabled by
/// `queries.is_disabled` (preserving original `candidate_pos` indices for wakeup accounting):
///
/// - A per-CPU candidate (`scope_cpu_mask == 0`) is always eligible (`domain_last_cpu: false`).
/// - Any multi-CPU domain candidate whose `scope_cpu_mask` does not include the calling online CPU
///   (`(scope_cpu_mask & env.online_mask & env.cpu_bit) == 0`) is skipped.
/// - In OS-initiated mode (`env.osi_enabled`), a multi-CPU domain candidate is eligible only when
///   every other online CPU in its `scope_cpu_mask` is idle with a voted scope covering that
///   domain AND (when at least one online peer exists) `(queries.domain_peer_remaining)(scope)` is
///   at least `target.min_effective_sleep`; otherwise the walk continues to the next narrower
///   domain or per-CPU candidate while [`effective_voted_scope`] still preserves this CPU's
///   compatible wider domain vote.
/// - In platform-coordinated mode (`!env.osi_enabled`), a multi-CPU domain candidate is eligible
///   only when firmware uses pure platform coordination (`!env.set_suspend_mode_supported`). Early
///   cores (`!all_peers_idle`) forward their domain vote to firmware; the final core
///   (`all_peers_idle`) additionally verifies `(queries.domain_peer_remaining)` meets
///   `target.min_effective_sleep` (when at least one online peer exists) before triggering a
///   domain entry.
fn resolve_psci_entry_plan<F, D, P>(
    candidates: &[PsciIdleTarget],
    env: PsciEntryEnv,
    queries: &mut PsciEntryQueries<F, D, P>,
) -> Option<PsciEntryPlan>
where
    F: FnMut(usize) -> u64,
    D: FnMut(u32) -> bool,
    P: FnMut(u64) -> DurationMono,
{
    let peer_readiness_for = |scope: u64, peer_voted_scope: &mut F| -> DomainPeerReadiness {
        let online_scope = scope & env.online_mask;
        if (online_scope & env.cpu_bit) == 0 {
            return DomainPeerReadiness::NotReady;
        }
        let other_online = online_scope & !env.cpu_bit;
        if other_online == 0 {
            return DomainPeerReadiness::AllOffline;
        }
        if (other_online & !env.idle_mask) == 0
            && filter_domain_eligible_idle_mask(other_online, scope, peer_voted_scope)
                == other_online
        {
            DomainPeerReadiness::AllIdle
        } else {
            DomainPeerReadiness::NotReady
        }
    };

    for (pos, &target) in candidates.iter().enumerate() {
        if (queries.is_disabled)(target.power_state) {
            continue;
        }
        if target.scope_cpu_mask == 0 {
            return Some(PsciEntryPlan { candidate_pos: pos, domain_last_cpu: false });
        }
        if !env.osi_enabled && env.set_suspend_mode_supported {
            continue;
        }
        if (target.scope_cpu_mask & env.online_mask & env.cpu_bit) == 0 {
            continue;
        }

        let readiness = peer_readiness_for(target.scope_cpu_mask, &mut queries.peer_voted_scope);
        let all_peers_idle = readiness != DomainPeerReadiness::NotReady;
        let domain_allowed = if env.osi_enabled {
            match readiness {
                DomainPeerReadiness::NotReady => false,
                DomainPeerReadiness::AllOffline => true,
                DomainPeerReadiness::AllIdle => {
                    (queries.domain_peer_remaining)(target.scope_cpu_mask)
                        >= target.min_effective_sleep
                }
            }
        } else {
            // Pure platform coordination (`!env.osi_enabled && !env.set_suspend_mode_supported`):
            // a composite request also votes for every narrower domain level, so gate `target`
            // (reusing `readiness` above) and each non-disabled narrower domain level in
            // `candidates[pos + 1..]` for which this CPU is the last eligible idle core with at
            // least one online peer.
            let mut pc_allowed = match readiness {
                DomainPeerReadiness::NotReady | DomainPeerReadiness::AllOffline => true,
                DomainPeerReadiness::AllIdle => {
                    (queries.domain_peer_remaining)(target.scope_cpu_mask)
                        >= target.min_effective_sleep
                }
            };
            if pc_allowed {
                for &level in &candidates[pos + 1..] {
                    if level.scope_cpu_mask == 0 || (queries.is_disabled)(level.power_state) {
                        continue;
                    }
                    if peer_readiness_for(level.scope_cpu_mask, &mut queries.peer_voted_scope)
                        == DomainPeerReadiness::AllIdle
                        && (queries.domain_peer_remaining)(level.scope_cpu_mask)
                            < level.min_effective_sleep
                    {
                        pc_allowed = false;
                        break;
                    }
                }
            }
            pc_allowed
        };

        if domain_allowed {
            return Some(PsciEntryPlan { candidate_pos: pos, domain_last_cpu: all_peers_idle });
        }
    }
    None
}

/// Returns `(voted_scope, voted_state_index)` that an idle CPU should publish in
/// [`PSCI_IDLE_VOTED_SCOPES`] and [`ScopedCpuIdleState`] when entering `candidates[entered_pos]`.
///
/// - Under OS-initiated coordination (`osi_enabled`), entering `candidates[entered_pos]` satisfies
///   every non-disabled deeper candidate `c` in `candidates[..=entered_pos]` whose power-down
///   requirement is met by `entered` (`!is_powerdown(c) || is_powerdown(entered)`), because PSCI
///   rejects parent-domain power-down if any child core rests in a non-powerdown standby/retention
///   state. The widest compatible candidate determines both `voted_scope` and `voted_state_index`.
/// - Under platform-coordinated mode (`!osi_enabled`), firmware only receives a domain vote for
///   `candidates[entered_pos]` itself.
fn effective_voted_scope<F, D>(
    candidates: &[PsciIdleTarget],
    entered_pos: usize,
    osi_enabled: bool,
    mut is_powerdown: F,
    mut is_disabled: D,
) -> (u64, u8)
where
    F: FnMut(u32) -> bool,
    D: FnMut(u32) -> bool,
{
    let entered = candidates[entered_pos];
    if !osi_enabled {
        return (entered.scope_cpu_mask, entered.state_index);
    }

    let entered_powerdown = is_powerdown(entered.power_state);
    for &candidate in &candidates[..entered_pos] {
        if is_disabled(candidate.power_state) {
            continue;
        }
        if !is_powerdown(candidate.power_state) || entered_powerdown {
            return (candidate.scope_cpu_mask, candidate.state_index);
        }
    }
    (entered.scope_cpu_mask, entered.state_index)
}

/// Cursor tracking the currently attempted candidate index and the shallowest valid-vote floor
/// across firmware-denial retries.
#[derive(Clone, Copy, Debug)]
struct PsciRetryCursor {
    current_pos: usize,
    valid_start: usize,
}

/// Next PSCI retry target and updated compatible domain vote (computed under a monotonically
/// advancing `valid_start` floor) after firmware denies an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeniedRetryPlan {
    plan: PsciEntryPlan,
    valid_start: usize,
    voted_scope: u64,
    voted_state_index: u8,
}

/// Resolves the next PSCI retry candidate and updated `(voted_scope, voted_state_index)` after
/// `psci_cpu_suspend` returns `result` for `candidates[cursor.current_pos]`.
///
/// Tracks `valid_start` monotonically so a deeper candidate rejected with `Status::INVALID_ARGS`
/// is never re-advertised if a shallower candidate later returns `Status::ACCESS_DENIED`.
fn plan_denied_retry<F, D, P, G>(
    candidates: &[PsciIdleTarget],
    cursor: PsciRetryCursor,
    result: Result<CpuPoweredDown, Status>,
    env: PsciEntryEnv,
    queries: &mut PsciEntryQueries<F, D, P>,
    is_powerdown: G,
) -> Option<DeniedRetryPlan>
where
    F: FnMut(usize) -> u64,
    D: FnMut(u32) -> bool,
    P: FnMut(u64) -> DurationMono,
    G: FnMut(u32) -> bool,
{
    let is_denied = matches!(result, Err(Status::ACCESS_DENIED) | Err(Status::INVALID_ARGS));
    let next_start = cursor.current_pos + 1;
    if !is_denied || next_start >= candidates.len() {
        return None;
    }

    let tail = &candidates[next_start..];
    let tail_plan = resolve_psci_entry_plan(tail, env, queries)?;

    let retry_pos = next_start + tail_plan.candidate_pos;
    let next_valid_start =
        if result == Err(Status::INVALID_ARGS) { next_start } else { cursor.valid_start };
    let (voted_scope, voted_state_index) = effective_voted_scope(
        &candidates[next_valid_start..],
        retry_pos - next_valid_start,
        env.osi_enabled,
        is_powerdown,
        &mut queries.is_disabled,
    );
    Some(DeniedRetryPlan {
        plan: PsciEntryPlan {
            candidate_pos: retry_pos,
            domain_last_cpu: tail_plan.domain_last_cpu,
        },
        valid_start: next_valid_start,
        voted_scope,
        voted_state_index,
    })
}

/// Token holding a pre-checked runtime PSCI idle transition bound to the calling CPU (`!Send +
/// !Sync`) until executed by [`platform_enter_psci_idle`].
///
/// # Safety Invariant
///
/// Instances are constructed only by [`platform_prepare_psci_idle`], which guarantees:
/// - `CPU_SUSPEND_SUPPORTED.load()` is `true` (so PSCI `CPU_SUSPEND`, `PerCpu`, the timer, and
///   interrupt controller ops are initialized).
/// - `cpu_idx < SMP_MAX_CPUS` and `cpu_idx < u64::BITS as usize`.
/// - `cpu_bit == 1u64 << cpu_idx`.
/// - `!candidates.is_empty()`.
#[derive(Debug)]
pub struct PreparedPsciIdle {
    cpu_idx: usize,
    cpu_bit: u64,
    candidates: PsciIdleCandidates,
    local_timer_stops: bool,
    _not_send_sync: PhantomData<*mut ()>,
}

impl PreparedPsciIdle {
    /// Returns `true` when any PSCI state that [`platform_enter_psci_idle`] may request for `self`
    /// (or that EL3 may promote this CPU into under OSI mode with an active wakeup timer) stops
    /// the calling CPU's local architectural timer.
    ///
    /// Computed at [`platform_prepare_psci_idle`] via [`Self::finalize_candidates`] across every
    /// candidate eligible under the active PSCI suspend mode (all candidates under OSI or pure
    /// platform coordination, or only per-CPU candidates when `SET_SUSPEND_MODE` is supported
    /// without OSI).
    #[inline]
    pub const fn local_timer_stops(&self) -> bool {
        self.local_timer_stops
    }

    #[inline]
    fn local_timer_stops_for_mode<D>(
        candidates: &[PsciIdleTarget],
        osi_enabled: bool,
        set_suspend_mode_supported: bool,
        mut is_disabled: D,
    ) -> bool
    where
        D: FnMut(u32) -> bool,
    {
        let domains_clamped = !osi_enabled && set_suspend_mode_supported;
        candidates.iter().any(|candidate| {
            candidate.local_timer_stops
                && (!domains_clamped || candidate.scope_cpu_mask == 0)
                && !is_disabled(candidate.power_state)
        })
    }

    /// Applies OSI domain timer-stop coverage promotion when an always-on wakeup timer is active
    /// and returns whether any candidate eligible under the active PSCI suspend mode stops the
    /// local architectural timer.
    #[inline]
    fn finalize_candidates<F, D>(
        candidates: &mut PsciIdleCandidates,
        osi_enabled: bool,
        set_suspend_mode_supported: bool,
        wakeup_timer_active: bool,
        osi_timer_stop_types: u8,
        is_powerdown: F,
        is_disabled: D,
    ) -> bool
    where
        F: FnMut(u32) -> bool,
        D: FnMut(u32) -> bool,
    {
        if osi_enabled && wakeup_timer_active {
            candidates.apply_osi_domain_timer_stop_coverage(osi_timer_stop_types, is_powerdown);
        }
        Self::local_timer_stops_for_mode(
            candidates.as_slice(),
            osi_enabled,
            set_suspend_mode_supported,
            is_disabled,
        )
    }
}

/// Pre-checks PSCI suspend-mode and peer-idle eligibility for `candidates` without publishing the
/// calling CPU in [`PSCI_IDLE_CPU_MASK`] yet.
///
/// Deferring the [`PSCI_IDLE_CPU_MASK`] update until [`platform_enter_psci_idle`] finishes local
/// timer, `CNTKCTL_EL1` save, and GIC CPU-interface teardown narrows the window in which sibling
/// cores observe this CPU as idle and request a domain `CPU_SUSPEND` before this CPU reaches EL3;
/// any remaining race is resolved by firmware returning `DENIED` and cascading down the remaining
/// candidates.
///
/// Return contract:
/// - `Ok(Some(prepared))` when at least one PSCI candidate may be eligible; `prepared` upholds
///   [`PreparedPsciIdle`]'s safety invariants (`CPU_SUSPEND_SUPPORTED == true`, valid `cpu_idx` and
///   `cpu_bit`, and `!candidates.is_empty()`).
/// - `Ok(None)` when `candidates` is empty, contains no valid `ControlInterface::ArmPsci` (`u32`)
///   candidate, or all candidates are currently ineligible or permanently disabled.
/// - `Err(Status::INVALID_ARGS)` when `candidates.len() > MAX_IDLE_SELECTION_CANDIDATES`.
/// - `Err(Status::NOT_SUPPORTED)` when PSCI `CPU_SUSPEND` is unsupported or the calling CPU index
///   is out of range.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_THREADING` with interrupts and preemption disabled, pinned
/// to the calling CPU, on a kernel-only thread.
#[inline(never)]
pub unsafe fn platform_prepare_psci_idle(
    candidates: &[IdlePowerState],
) -> Result<Option<PreparedPsciIdle>, Status> {
    debug_assert!(!thread::preempt_is_enabled());
    debug_assert!(ints_disabled());
    debug_assert!({
        // SAFETY: Threading is up whenever a CPU enters runtime idle.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the running thread on this CPU.
        unsafe { current.user_thread_raw() }.is_null()
    });

    let cpu_num = arch_curr_cpu_num();
    let cpu_idx = cpu_num as usize;
    if !CPU_SUSPEND_SUPPORTED.load() || cpu_num >= u64::BITS || cpu_idx >= SMP_MAX_CPUS {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }
    let mut candidates = PsciIdleCandidates::from_idle_states(candidates)?;
    if candidates.is_empty() {
        return Ok(None);
    }

    let cpu_bit = 1u64 << cpu_num;
    let osi_enabled = psci_get_suspend_mode() == PsciSuspendMode::OsInitiated;
    let set_suspend_mode_supported = psci_is_set_suspend_mode_supported();
    let wakeup_timer_active = IDLE_WAKEUP_TIMER_ACTIVE.load(Ordering::Acquire);
    let osi_timer_stop_types = if osi_enabled && wakeup_timer_active {
        PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire)
    } else {
        0
    };
    let local_timer_stops = PreparedPsciIdle::finalize_candidates(
        &mut candidates,
        osi_enabled,
        set_suspend_mode_supported,
        wakeup_timer_active,
        osi_timer_stop_types,
        psci_is_powerdown_power_state,
        is_psci_state_disabled,
    );
    let slice = candidates.as_slice();
    if slice.iter().all(|c| c.scope_cpu_mask != 0 || is_psci_state_disabled(c.power_state))
        && resolve_psci_entry_plan(
            slice,
            PsciEntryEnv {
                cpu_bit,
                online_mask: u64::from(get_online_mask()),
                idle_mask: PSCI_IDLE_CPU_MASK.get().load(Ordering::Acquire),
                osi_enabled,
                set_suspend_mode_supported,
            },
            &mut PsciEntryQueries {
                peer_voted_scope: load_peer_voted_scope,
                is_disabled: is_psci_state_disabled,
                domain_peer_remaining: |_| DurationMono::INFINITE,
            },
        )
        .is_none()
    {
        return Ok(None);
    }

    Ok(Some(PreparedPsciIdle {
        cpu_idx,
        cpu_bit,
        candidates,
        local_timer_stops,
        _not_send_sync: PhantomData,
    }))
}

/// Hardware operations invoked by [`PsciIdleHwState`], monomorphized to [`PlatformPsciIdleHwOps`]
/// in production and injectable with a recording fake in kernel unit tests.
trait PsciIdleHwOps {
    fn is_powerdown(&self, power_state: u32) -> bool;

    /// # Safety
    ///
    /// Interrupts and preemption must be disabled on the calling CPU, and interrupt controller ops
    /// plus `TIMER_IRQ` must be initialized (`CPU_SUSPEND_SUPPORTED == true`).
    unsafe fn suspend_timer(&mut self) -> Result<(), Status>;

    /// # Safety
    ///
    /// Same preconditions as [`Self::suspend_timer`], paired in LIFO order with a preceding
    /// successful [`Self::suspend_timer`] call while interrupts are not suspended.
    unsafe fn restore_timer(&mut self) -> Result<(), Status>;

    fn save_cntkctl(&mut self);
    fn restore_cntkctl(&mut self);

    /// # Safety
    ///
    /// Interrupts must be disabled on the calling CPU and `PerCpu` must be initialized.
    unsafe fn rearm_local_timer(&mut self);

    /// Re-arms (or stops) the local timer comparator from the waking-only cached deadline
    /// (`next_waking_timer_deadline`), suppressing earlier deferrable timers on direct
    /// non-timer-stopping entry and across mid-idle cascades out of a `local_timer_stops`
    /// candidate.
    ///
    /// # Safety
    ///
    /// Interrupts must be disabled on the calling CPU and `PerCpu` must be initialized. Until
    /// [`Self::rearm_local_timer`] restores `next_timer_deadline`, the caller must not arm or
    /// cancel timers, call `preempt_reset`, or invoke any `update_platform_timer_*` helper on the
    /// calling CPU.
    unsafe fn rearm_local_timer_waking(&mut self);

    /// # Safety
    ///
    /// Interrupts and preemption must be disabled on the calling CPU, and interrupt controller ops
    /// must be registered (`CPU_SUSPEND_SUPPORTED == true`).
    unsafe fn suspend_ints(&mut self) -> Result<(), Status>;

    /// # Safety
    ///
    /// Same preconditions as [`Self::suspend_ints`], paired with a preceding successful
    /// [`Self::suspend_ints`] call.
    unsafe fn resume_ints(&mut self) -> Result<(), Status>;
}

struct PlatformPsciIdleHwOps;

impl PsciIdleHwOps for PlatformPsciIdleHwOps {
    #[inline]
    fn is_powerdown(&self, power_state: u32) -> bool {
        psci_is_powerdown_power_state(power_state)
    }

    #[inline]
    unsafe fn suspend_timer(&mut self) -> Result<(), Status> {
        // SAFETY: Forwarded from `PsciIdleHwState`.
        unsafe { platform_suspend_timer_curr_cpu() }
    }

    #[inline]
    unsafe fn restore_timer(&mut self) -> Result<(), Status> {
        // SAFETY: Forwarded from `PsciIdleHwState`.
        unsafe { platform_restore_timer_curr_cpu() }
    }

    #[inline]
    fn save_cntkctl(&mut self) {
        platform_save_cntkctl_curr_cpu();
    }

    #[inline]
    fn restore_cntkctl(&mut self) {
        platform_restore_cntkctl_curr_cpu();
    }

    #[inline]
    unsafe fn rearm_local_timer(&mut self) {
        // Re-arm (or stop) the local comparator from this CPU's cached `next_timer_deadline`
        // without acquiring the global `TimerLock`; an expired deadline fires as soon as
        // interrupts are re-enabled.
        // SAFETY: Running on the owning CPU with interrupts disabled.
        unsafe { PerCpu::get_current().timer_queue.rearm_platform_timer_from_cache() };
    }

    #[inline]
    unsafe fn rearm_local_timer_waking(&mut self) {
        // Re-arm (or stop) the local comparator from this CPU's cached
        // `next_waking_timer_deadline` so direct non-timer-stopping entry and mid-idle cascades
        // out of `local_timer_stops` keep deferrable timers suppressed until idle exit.
        // SAFETY: Forwarded from `PsciIdleHwState` (running on the owning CPU with interrupts
        // disabled and no timer mutation before `rearm_local_timer` restores
        // `next_timer_deadline`).
        unsafe { PerCpu::get_current().timer_queue.rearm_platform_timer_waking_from_cache() };
    }

    #[inline]
    unsafe fn suspend_ints(&mut self) -> Result<(), Status> {
        // SAFETY: Forwarded from `PsciIdleHwState`.
        unsafe { suspend_interrupts_curr_cpu() }
    }

    #[inline]
    unsafe fn resume_ints(&mut self) -> Result<(), Status> {
        // SAFETY: Forwarded from `PsciIdleHwState`.
        unsafe { resume_interrupts_curr_cpu() }
    }
}

/// Tracks hardware state modified on the calling CPU for an in-flight runtime PSCI idle transition
/// and rolls back any active timer or GIC teardown on drop unless consumed by [`Self::restore`].
///
/// Bound to the calling CPU (`!Send + !Sync`) so suspended local timer or GIC state cannot be sent
/// to or dropped on another CPU.
///
/// # Safety Invariant
///
/// Constructed only inside [`platform_enter_psci_idle`] with interrupts and preemption disabled
/// and `CPU_SUSPEND_SUPPORTED == true` (upheld by [`PreparedPsciIdle`]). While
/// `self.ints_suspended || self.timer_suspended || self.comparator_waking_only`, interrupts and
/// preemption must remain disabled on the same CPU until [`Self::restore`] or [`Drop::drop`]
/// restores the hardware state. While `self.comparator_waking_only` is `true`, no code on the
/// calling CPU may arm or cancel timers, call `preempt_reset`, or invoke any
/// `update_platform_timer_*` helper (upheld by [`platform_enter_psci_idle`]'s
/// `domain_peer_remaining` contract), so `next_timer_deadline` remains valid for restoration.
struct PsciIdleHwState<O: PsciIdleHwOps = PlatformPsciIdleHwOps> {
    suppress_deferrable: bool,
    timer_suspended: bool,
    cntkctl_saved: bool,
    ints_suspended: bool,
    comparator_waking_only: bool,
    ops: O,
    _not_send_sync: PhantomData<*mut ()>,
}

impl PsciIdleHwState<PlatformPsciIdleHwOps> {
    #[inline]
    const fn new(deferrable_timers: PlatformDeferrableTimers) -> Self {
        Self::with_ops(PlatformPsciIdleHwOps, deferrable_timers)
    }
}

impl<O: PsciIdleHwOps> PsciIdleHwState<O> {
    #[inline]
    const fn with_ops(ops: O, deferrable_timers: PlatformDeferrableTimers) -> Self {
        Self {
            suppress_deferrable: matches!(deferrable_timers, PlatformDeferrableTimers::Suppress),
            timer_suspended: false,
            cntkctl_saved: false,
            ints_suspended: false,
            comparator_waking_only: false,
            ops,
            _not_send_sync: PhantomData,
        }
    }

    #[inline]
    const fn ints_suspended(&self) -> bool {
        self.ints_suspended
    }

    /// Synchronizes the calling CPU's local architectural timer, `CNTKCTL_EL1` save state, and GIC
    /// CPU interface to match `target`'s `local_timer_stops` and power-down state prior to
    /// `psci_cpu_suspend`.
    ///
    /// # Safety
    ///
    /// Interrupts and preemption must be disabled on the calling CPU, and `CPU_SUSPEND_SUPPORTED`
    /// must be `true` (ensuring `PerCpu`, the timer, and interrupt controller ops are
    /// initialized). If this leaves `ints_suspended || timer_suspended || comparator_waking_only`,
    /// interrupts and preemption must remain disabled on the same CPU until [`Self::restore`] or
    /// [`Drop::drop`] runs. While `comparator_waking_only` is `true`, the caller must not arm or
    /// cancel timers, call `preempt_reset`, or invoke any `update_platform_timer_*` helper on this
    /// CPU.
    #[inline(never)]
    unsafe fn sync(&mut self, target: PsciIdleTarget) -> Result<(), Status> {
        let target_powerdown = self.ops.is_powerdown(target.power_state);
        if self.ints_suspended
            && (!target_powerdown || self.timer_suspended != target.local_timer_stops)
        {
            core::hint::cold_path();
            // Wake the GIC redistributor and restore `SAVED_SGI_PPI_ENABLES` in strict LIFO order
            // before mutating `TIMER_IRQ`'s enable bit in `GICR_ISENABLER0` / `GICR_ICENABLER0`.
            // SAFETY: Matches `suspend_ints` below.
            let status = unsafe { self.ops.resume_ints() };
            debug_assert!(
                status.is_ok(),
                "resume_interrupts_curr_cpu: {}",
                Status::result_into_raw(status)
            );
            self.ints_suspended = false;
        }

        if target.local_timer_stops {
            if !self.timer_suspended {
                // SAFETY: Interrupt controller ops and `TIMER_IRQ` are initialized before
                // `CPU_SUSPEND_SUPPORTED` is set.
                unsafe { self.ops.suspend_timer()? };
                self.timer_suspended = true;
                self.cntkctl_saved = true;
                self.comparator_waking_only = false;
            }
        } else if self.timer_suspended {
            core::hint::cold_path();
            // SAFETY: Matches `suspend_timer` above.
            let status = unsafe { self.ops.restore_timer() };
            debug_assert!(
                status.is_ok(),
                "platform_restore_timer_curr_cpu: {}",
                Status::result_into_raw(status)
            );
            if self.suppress_deferrable {
                // Re-enable and reprogram the local hardware comparator from the cached waking
                // tick deadline after leaving a suspended timer state mid-idle so deferrable
                // timers remain suppressed during the shallower candidate; `restore_in_place`
                // restores the full comparator on exit.
                // SAFETY: Running on the owning CPU with interrupts disabled; no timer mutation
                // occurs before `restore_in_place` calls `rearm_local_timer`.
                unsafe { self.ops.rearm_local_timer_waking() };
                self.comparator_waking_only = true;
            } else {
                // SAFETY: Running on the owning CPU with interrupts disabled.
                unsafe { self.ops.rearm_local_timer() };
            }
            self.timer_suspended = false;
        } else if self.suppress_deferrable && !self.comparator_waking_only {
            // Entering a non-timer-stopping deep idle candidate directly with an earlier
            // deferrable timer armed (guaranteed by `PlatformDeferrableTimers::Suppress`):
            // reprogram (or stop) the local comparator from `next_waking_timer_deadline` until
            // `restore_in_place` restores `next_timer_deadline` (or a later promotion suspends
            // the local timer). `local_timer_stops` candidates skip this write because
            // `suspend_timer` disables the comparator directly.
            // SAFETY: Running on the owning CPU with interrupts disabled; no timer mutation
            // occurs before `restore_in_place` calls `rearm_local_timer`.
            unsafe { self.ops.rearm_local_timer_waking() };
            self.comparator_waking_only = true;
        }

        if target_powerdown {
            if !self.cntkctl_saved {
                self.ops.save_cntkctl();
                self.cntkctl_saved = true;
            }
            if !self.ints_suspended {
                // SAFETY: Interrupt controller ops are registered before `CPU_SUSPEND_SUPPORTED`
                // is set.
                unsafe { self.ops.suspend_ints()? };
                self.ints_suspended = true;
            }
        }

        Ok(())
    }

    /// Restores the GIC CPU interface and local architectural timer / `CNTKCTL_EL1`, consuming
    /// this guard so [`Drop`] does not run a redundant rollback.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::sync`].
    #[inline]
    unsafe fn restore(mut self, powered_down: CpuPoweredDown) {
        // SAFETY: Forwarded from caller.
        unsafe { self.restore_in_place(powered_down) };
        core::mem::forget(self);
    }

    /// Shared restore body invoked by [`Self::restore`] and [`Drop`].
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::sync`].
    #[inline(never)]
    unsafe fn restore_in_place(&mut self, powered_down: CpuPoweredDown) {
        if self.ints_suspended {
            self.ints_suspended = false;
            // SAFETY: Matches `suspend_ints` in `sync`.
            let status = unsafe { self.ops.resume_ints() };
            debug_assert!(
                status.is_ok(),
                "resume_interrupts_curr_cpu: {}",
                Status::result_into_raw(status)
            );
        }

        if self.timer_suspended {
            self.timer_suspended = false;
            self.comparator_waking_only = false;
            // SAFETY: Matches `suspend_timer` in `sync`.
            let status = unsafe { self.ops.restore_timer() };
            debug_assert!(
                status.is_ok(),
                "platform_restore_timer_curr_cpu: {}",
                Status::result_into_raw(status)
            );
            // Re-arm (or stop) the local hardware timer from this CPU's cached
            // `next_timer_deadline` without acquiring `TimerLock` or injecting an artificial
            // `platform_set_oneshot_timer(0)` interrupt when no timer has expired.
            // SAFETY: Running on the owning CPU with interrupts disabled.
            unsafe { self.ops.rearm_local_timer() };
        } else if powered_down == CpuPoweredDown::Yes {
            self.comparator_waking_only = false;
            self.ops.restore_cntkctl();
            // Core warm reset leaves core-local timer registers in an architecturally UNKNOWN
            // state; reprogram (or stop) the hardware comparator from this CPU's cached
            // `next_timer_deadline` without acquiring `TimerLock`.
            // SAFETY: Running on the owning CPU with interrupts disabled.
            unsafe { self.ops.rearm_local_timer() };
        } else if self.comparator_waking_only {
            self.comparator_waking_only = false;
            // Deferrable timer suppression (either on direct non-timer-stopping entry or after a
            // mid-idle cascade out of a `local_timer_stops` candidate) programmed the comparator
            // from `next_waking_timer_deadline`; restore the full `next_timer_deadline` on exit.
            // SAFETY: Running on the owning CPU with interrupts disabled.
            unsafe { self.ops.rearm_local_timer() };
        }
    }
}

impl<O: PsciIdleHwOps> Drop for PsciIdleHwState<O> {
    #[inline]
    fn drop(&mut self) {
        if self.ints_suspended || self.timer_suspended || self.comparator_waking_only {
            core::hint::cold_path();
            // SAFETY: Upheld by `PsciIdleHwState`'s safety invariant; an early drop happens before
            // `psci_cpu_suspend` succeeds, so the CPU did not power down.
            unsafe { self.restore_in_place(CpuPoweredDown::No) };
        }
    }
}

/// RAII guard registering and clearing the calling CPU's entry in [`PSCI_IDLE_VOTED_SCOPES`] and
/// [`PSCI_IDLE_CPU_MASK`] for the duration of a multi-CPU domain PSCI idle attempt.
struct PsciIdleMaskGuard {
    cpu_idx: usize,
    cpu_bit: u64,
}

impl PsciIdleMaskGuard {
    #[inline]
    fn enter(cpu_idx: usize, cpu_bit: u64, initial_scope: u64) -> (Self, u64) {
        PSCI_IDLE_VOTED_SCOPES[cpu_idx].get().store(initial_scope, Ordering::Release);
        let idle_mask = PSCI_IDLE_CPU_MASK.get().fetch_or(cpu_bit, Ordering::AcqRel) | cpu_bit;
        (Self { cpu_idx, cpu_bit }, idle_mask)
    }

    #[inline]
    fn update_scope(&self, scope: u64) {
        PSCI_IDLE_VOTED_SCOPES[self.cpu_idx].get().store(scope, Ordering::Release);
    }
}

impl Drop for PsciIdleMaskGuard {
    #[inline]
    fn drop(&mut self) {
        PSCI_IDLE_VOTED_SCOPES[self.cpu_idx].get().store(0, Ordering::Release);
        PSCI_IDLE_CPU_MASK.get().fetch_and(!self.cpu_bit, Ordering::AcqRel);
    }
}

/// Enters the runtime PSCI `CPU_SUSPEND` idle state prepared by [`platform_prepare_psci_idle`],
/// updating `idle_state` when platform coordination or firmware denial narrows the active state.
///
/// Suspends the local architectural timer when `target.local_timer_stops` is `true`, saves
/// `CNTKCTL_EL1` and suspends the GIC CPU interface when the target PSCI `power_state` specifies a
/// power-down state, and only then publishes the calling CPU in [`PSCI_IDLE_CPU_MASK`] (when any
/// candidate targets a multi-CPU domain) to resolve last-man domain entry against live peer
/// remaining deadlines (`domain_peer_remaining`) immediately before `psci_cpu_suspend`. When no
/// other online peer exists in a domain scope, the peer-deadline check short-circuits to allowed
/// without calling `domain_peer_remaining`.
///
/// Unlike CPU unplug and whole-system suspend, this path does not cancel `lockup_detector_timer`
/// under `TimerLock`; instead, callers hold an active `IdleLockupGuard` from
/// [`crate::lockup_detector::lockup_percpu_idle_enter`] across this call so peer fatal
/// diagnostics never issue DAP reads against a powered-down core.
///
/// Return contract:
/// - `Ok(CpuIdleOutcome)` when `psci_cpu_suspend` succeeded on `candidate_pos`.
/// - `Err(CpuIdleError::Canceled)` when no candidate remains eligible after re-checking peers,
///   peer deadlines, and disabled states.
/// - `Err(CpuIdleError::Denied)` when firmware denied every attempted candidate
///   (`Status::ACCESS_DENIED` or `Status::INVALID_ARGS`).
/// - `Err(CpuIdleError::Platform(status))` on hardware-sync failure (such as
///   `Status::NOT_SUPPORTED` from `suspend_interrupts_curr_cpu`) or other unexpected PSCI error.
///
/// If this function updated `idle_state` before failing, it resets `idle_state` to `0` prior to
/// returning `Err`; callers should initialize `idle_state` to `0` so early `Err` returns never
/// advertise a rejected deep state.
/// When a state is newly disabled after `Status::INVALID_ARGS`, a one-time `dprintf!(CRITICAL,
/// ...)` runs after hardware restoration; in normal runtime (`!dlog_bypass()`), signaling the
/// debuglog notifier can pend a local preemption before returning, so callers handling `Err` must
/// re-check `preempts_pending()` (or return to the idle loop) before falling back to `WFI`.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_THREADING` on the CPU that created `prepared` with
/// interrupts and preemption kept disabled, `TimerLock`, `DLog` / `DputcSpinLock`, and scheduler /
/// `WaitQueue` chain locks not held, `idle_state` entered for the calling CPU, per-CPU lockup
/// detection paused via [`crate::lockup_detector::lockup_percpu_idle_enter`] for the entire call,
/// the calling thread being a kernel-only thread (no attached user `VmAspace`; see
/// [`platform_suspend_cpu`] for the `arm64` `TTBR0_EL1` requirement), a wakeup interrupt source
/// configured, a `domain_peer_remaining` callback that preserves interrupts/preemption disabled,
/// does not acquire forbidden locks, and (when `deferrable_timers` is
/// [`PlatformDeferrableTimers::Suppress`]) does not arm or cancel timers, call `preempt_reset`, or
/// invoke `update_platform_timer_*` on the calling CPU, and, when `prepared.local_timer_stops()`
/// is `true`, the calling CPU's waking local timer deadline (`next_waking_timer_deadline`, if
/// finite) registered with the always-on idle wakeup timer for the entire call (this function
/// suspends the local timer and may enter a `LOCAL_TIMER_STOPS` domain state).
#[inline(never)]
pub unsafe fn platform_enter_psci_idle(
    prepared: PreparedPsciIdle,
    idle_state: &ScopedCpuIdleState,
    deferrable_timers: PlatformDeferrableTimers,
    mut domain_peer_remaining: impl FnMut(u64) -> DurationMono,
) -> Result<CpuIdleOutcome, CpuIdleError> {
    debug_assert!(!thread::preempt_is_enabled());
    debug_assert!(ints_disabled());
    debug_assert_eq!(arch_curr_cpu_num() as usize, prepared.cpu_idx);

    let candidates = prepared.candidates.as_slice();
    debug_assert!(!candidates.is_empty());

    let osi_enabled = psci_get_suspend_mode() == PsciSuspendMode::OsInitiated;
    let set_suspend_mode_supported = psci_is_set_suspend_mode_supported();
    let domains_clamped = !osi_enabled && set_suspend_mode_supported;
    let has_domain_candidate = !domains_clamped
        && candidates
            .iter()
            .any(|c| c.scope_cpu_mask != 0 && !is_psci_state_disabled(c.power_state));
    let pre_idle_mask =
        if has_domain_candidate { PSCI_IDLE_CPU_MASK.get().load(Ordering::Acquire) } else { 0 };
    let mut queries = PsciEntryQueries {
        peer_voted_scope: load_peer_voted_scope,
        is_disabled: is_psci_state_disabled,
        domain_peer_remaining: &mut domain_peer_remaining,
    };
    let Some(spec_plan) = resolve_psci_entry_plan(
        candidates,
        PsciEntryEnv {
            cpu_bit: prepared.cpu_bit,
            online_mask: u64::from(get_online_mask()),
            idle_mask: pre_idle_mask,
            osi_enabled,
            set_suspend_mode_supported,
        },
        &mut queries,
    ) else {
        core::hint::cold_path();
        return Err(CpuIdleError::Canceled);
    };

    // Declared before `mask_guard` so any early return unregisters `PSCI_IDLE_CPU_MASK` before
    // restoring the GIC CPU interface and local timer.
    let mut hw_state = PsciIdleHwState::new(deferrable_timers);
    // SAFETY: Interrupts and preemption are disabled, `PreparedPsciIdle`'s safety invariant
    // guarantees `CPU_SUSPEND_SUPPORTED == true`, and `platform_enter_psci_idle`'s
    // `domain_peer_remaining` contract forbids local timer mutations until `hw_state` restores.
    if let Err(err) = unsafe { hw_state.sync(candidates[spec_plan.candidate_pos]) } {
        core::hint::cold_path();
        return Err(CpuIdleError::Platform(err));
    }

    let mut mask_guard = None;
    let (plan, initial_scope, initial_state_index) = if has_domain_candidate {
        // Publish this CPU's effective voted domain scope before setting `cpu_bit` in
        // `PSCI_IDLE_CPU_MASK` so peers acquiring `PSCI_IDLE_CPU_MASK` do not observe a stale
        // domain vote when `spec_plan` already demoted this CPU to a non-powerdown or
        // platform-coordinated fallback.
        let (spec_scope, _) = effective_voted_scope(
            candidates,
            spec_plan.candidate_pos,
            osi_enabled,
            psci_is_powerdown_power_state,
            is_psci_state_disabled,
        );
        let (guard, idle_mask) =
            PsciIdleMaskGuard::enter(prepared.cpu_idx, prepared.cpu_bit, spec_scope);
        let guard = mask_guard.insert(guard);
        let Some(resolved_plan) = resolve_psci_entry_plan(
            candidates,
            PsciEntryEnv {
                cpu_bit: prepared.cpu_bit,
                online_mask: u64::from(get_online_mask()),
                idle_mask,
                osi_enabled,
                set_suspend_mode_supported,
            },
            &mut queries,
        ) else {
            core::hint::cold_path();
            return Err(CpuIdleError::Canceled);
        };

        let (resolved_scope, resolved_state_index) = effective_voted_scope(
            candidates,
            resolved_plan.candidate_pos,
            osi_enabled,
            psci_is_powerdown_power_state,
            is_psci_state_disabled,
        );
        // On mixed power-down / non-power-down chains, a peer whose `fetch_or` races before this
        // store observes the stale `spec_scope`. If `resolved_scope` widens past it, the peer
        // conservatively demotes (forfeiting one outer-domain entry). If `resolved_scope` narrows
        // (deeper non-powerdown `resolved_plan`), the peer may request the wider domain and relies
        // on PSCI `DENIED`/`INVALID_ARGS` plus `plan_denied_retry` to cascade (OSI domain targets
        // are never disabled by `should_disable_on_invalid_args`).
        if resolved_scope != spec_scope {
            guard.update_scope(resolved_scope);
        }

        // SAFETY: Same preconditions as `hw_state.sync` above (`PreparedPsciIdle` guarantees
        // `CPU_SUSPEND_SUPPORTED == true`, and no local timer mutations occur until restore).
        if let Err(err) = unsafe { hw_state.sync(candidates[resolved_plan.candidate_pos]) } {
            core::hint::cold_path();
            return Err(CpuIdleError::Platform(err));
        }
        (resolved_plan, resolved_scope, resolved_state_index)
    } else {
        (spec_plan, 0, candidates[spec_plan.candidate_pos].state_index)
    };

    // Publish the deepest compatible state index so scheduler placement does not falsely treat a
    // cluster of demoted cores as having entered a domain state they cannot vote for (and without
    // requiring callers to pre-initialize `idle_state` to `candidates[0].state_index`).
    idle_state.update(initial_state_index);

    let boot_ticks_before = if cfg!(debug_assertions) {
        let ticks = timer_current_boot_ticks().0;
        debug_assert!(ticks >= 0, "boot_ticks_before={}", ticks);
        ticks
    } else {
        0
    };

    let mut current_plan = plan;
    let mut current_scope = initial_scope;
    let mut current_state_index = initial_state_index;
    let mut valid_start = 0usize;
    let mut denied_by_firmware = false;
    let mut newly_disabled_states = [0u32; MAX_IDLE_SELECTION_CANDIDATES];
    let mut newly_disabled_count = 0usize;
    let mut hw_sync_err = None;
    let mut result;

    loop {
        let target = candidates[current_plan.candidate_pos];
        // SAFETY: Caller upholds the interrupt, preemption, CPU-pinning, and kernel-only thread
        // (no attached user `VmAspace`) preconditions of `psci_cpu_suspend`, and
        // `PreparedPsciIdle` guarantees `CPU_SUSPEND_SUPPORTED == true`.
        result = unsafe { psci_cpu_suspend(target.power_state) };
        if result == Err(Status::INVALID_ARGS) {
            core::hint::cold_path();
            if should_disable_on_invalid_args(osi_enabled, target)
                && DISABLED_PSCI_STATES.insert(target.power_state)
                && newly_disabled_count < newly_disabled_states.len()
            {
                newly_disabled_states[newly_disabled_count] = target.power_state;
                newly_disabled_count += 1;
            }
        }

        let retry_idle_mask =
            if has_domain_candidate { PSCI_IDLE_CPU_MASK.get().load(Ordering::Acquire) } else { 0 };
        let Some(retry) = plan_denied_retry(
            candidates,
            PsciRetryCursor { current_pos: current_plan.candidate_pos, valid_start },
            result,
            PsciEntryEnv {
                cpu_bit: prepared.cpu_bit,
                online_mask: u64::from(get_online_mask()),
                idle_mask: retry_idle_mask,
                osi_enabled,
                set_suspend_mode_supported,
            },
            &mut queries,
            psci_is_powerdown_power_state,
        ) else {
            break;
        };

        denied_by_firmware = true;
        valid_start = retry.valid_start;
        if let Some(guard) = mask_guard.as_ref()
            && retry.voted_scope != current_scope
        {
            guard.update_scope(retry.voted_scope);
            current_scope = retry.voted_scope;
        }
        // Keep `ScopedCpuIdleState` aligned with the effective voted scope so scheduler placement
        // matches what peers can enter (demoted automatically while any peer remains active).
        if retry.voted_state_index != current_state_index {
            idle_state.update(retry.voted_state_index);
            current_state_index = retry.voted_state_index;
        }

        // SAFETY: Interrupts remain disabled across the denied SMC, `PreparedPsciIdle` guarantees
        // `CPU_SUSPEND_SUPPORTED == true`, and no local timer mutations occur until restore.
        if let Err(err) = unsafe { hw_state.sync(candidates[retry.plan.candidate_pos]) } {
            core::hint::cold_path();
            // A hardware sync failure takes precedence over the preceding firmware denial, so
            // callers classify this attempt as `CpuIdleError::Platform` rather than `Denied`.
            hw_sync_err = Some(err);
            result = Err(err);
            break;
        }

        current_plan = retry.plan;
    }

    debug_assert!(ints_disabled());
    drop(mask_guard);
    if result.is_err() {
        core::hint::cold_path();
        idle_state.update(0);
    }

    if cfg!(debug_assertions) {
        let boot_ticks_after = timer_current_boot_ticks().0;
        debug_assert!(
            boot_ticks_before <= boot_ticks_after,
            "boot_ticks_before={} boot_ticks_after={}",
            boot_ticks_before,
            boot_ticks_after
        );
    }

    if !hw_state.ints_suspended() {
        debug_assert!(result.is_err() || result == Ok(CpuPoweredDown::No));
    }

    let powered_down = match result {
        Ok(powered_down) => powered_down,
        Err(_) => CpuPoweredDown::No,
    };
    // SAFETY: Restores GIC and local timer/`CNTKCTL_EL1`; `PreparedPsciIdle` guarantees
    // `CPU_SUSPEND_SUPPORTED == true`.
    unsafe { hw_state.restore(powered_down) };
    if powered_down == CpuPoweredDown::Yes {
        amu::log_pending_resume_curr_cpu();
    }

    if newly_disabled_count != 0 {
        core::hint::cold_path();
        for &power_state in &newly_disabled_states[..newly_disabled_count] {
            dprintf!(
                CRITICAL,
                "PSCI: disabling idle power_state {:#x} after INVALID_ARGS\n",
                power_state
            );
        }
    }

    if let Some(err) = hw_sync_err {
        return Err(CpuIdleError::Platform(err));
    }
    match result {
        Ok(_) => Ok(CpuIdleOutcome {
            candidate_pos: candidates[current_plan.candidate_pos].candidate_pos,
            domain_last_cpu: current_plan.domain_last_cpu,
            denied_by_platform: denied_by_firmware,
        }),
        Err(Status::ACCESS_DENIED | Status::INVALID_ARGS) => Err(CpuIdleError::Denied),
        Err(err) => Err(CpuIdleError::Platform(err)),
    }
}

/// Suspends the entire system from the boot CPU after all secondary CPUs have been powered off.
///
/// When [`platform_supports_suspend_system`] is `true`, set up an interrupt that will wake the boot
/// CPU and resume execution before calling.
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, the
/// caller is running on the boot CPU, and the calling thread is a kernel-only thread (no
/// `ThreadDispatcher` / user half, because this routine saves only the minimum required register
/// state). On `arm64`, a power-down resume resets `TTBR0_EL1` to the root lower page table rather
/// than restoring any attached user `VmAspace`, and context switches skip reloading `TTBR0_EL1`
/// when switching to the same `VmAspace` or between a unified `VmAspace` and its paired
/// restricted `VmAspace` (`old_ttbr == ttbr`), so neither the caller nor any thread on the calling
/// CPU using that `VmAspace` (or its paired unified/restricted `VmAspace`) may perform any
/// `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is reloaded by switching to a
/// `VmAspace` with a different root page table (or none).
#[cold]
#[inline(never)]
pub unsafe fn platform_suspend_system() -> Result<(), Status> {
    ltracef!(
        "platform_suspend_system cpu-{} current_boot_time={}\n",
        arch_curr_cpu_num(),
        current_boot_time().0
    );

    debug_assert!(!thread::preempt_is_enabled());
    debug_assert!(ints_disabled());
    debug_assert!(arch_curr_cpu_num() == BOOT_CPU_ID);
    // Make sure this thread is a kernel-only thread.
    // Otherwise, we might need to save and restore some vector/floating-point
    // state if we are going to power down.
    debug_assert!({
        // SAFETY: Threading is up whenever the system suspends.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the running thread, which stays valid while it runs this.
        unsafe { current.user_thread_raw() }.is_null()
    });

    if !SYSTEM_SUSPEND_SUPPORTED.load() {
        return Err(Status::NOT_SUPPORTED);
    }

    // A secondary CPU may have been brought online concurrently with the caller's suspend
    // operation, so treat this as an error rather than asserting.
    let online = get_online_mask();
    if online != cpu_num_to_mask(BOOT_CPU_ID) {
        dprintf!(
            INFO,
            "platform_suspend_system: secondary CPUs are online (online mask {:#x})\n",
            online
        );
        return Err(Status::BAD_STATE);
    }

    // It is critical that every other CPU has finished powering off (i.e. completed CPU_OFF) before
    // calling SYSTEM_SUSPEND.  Verify that the PSCI implementation agrees before proceeding.
    for cpu_id in 0..arch_max_num_cpus() {
        if cpu_id == BOOT_CPU_ID {
            continue;
        }
        let state = platform_get_cpu_state(cpu_id);
        if state.is_err() || state != Ok(PowerCpuState::Off) {
            dprintf!(
                INFO,
                "platform_suspend_system: cpu-{} is not off (status {}, state {})\n",
                cpu_id,
                Status::result_into_raw(state.map(|_| ())),
                state.map_or(-1, |state| state as i32)
            );
            return Err(Status::BAD_STATE);
        }
    }

    // SAFETY: Interrupts and preemption are disabled on the boot CPU, and `lockup_init` and the
    // boot CPU's `PerCpu` were initialized before `platform_init` set `SYSTEM_SUSPEND_SUPPORTED`.
    unsafe { lockup_percpu_shutdown() };
    // SAFETY: System suspend is enabled only by `platform_init`, which runs after
    // `driver_handoff_post_vm` (where the interrupt controller registers its ops) and
    // `arm_generic_timer_init` (which initializes `TIMER_IRQ`).
    if unsafe { platform_suspend_timer_curr_cpu() }.is_err() {
        // Keep the pre-existing suspend behavior: never leave the local comparator armed.
        platform_stop_timer();
    }
    // SAFETY: Same as above (`driver_handoff_post_vm` registered interrupt controller ops).
    let _ = unsafe { suspend_interrupts_curr_cpu() };

    if let Err(status) = power_system_suspend() {
        dprintf!(
            CRITICAL,
            "platform_suspend_system: power_system_suspend failed: {}\n",
            status.into_raw()
        );
    }

    ltracef!(
        "platform_suspend_system for cpu-{}, current_boot_time={}, suspending...\n",
        arch_curr_cpu_num(),
        current_boot_time().0
    );
    // The following call may not return for an arbitrarily long time.
    // SAFETY: The caller meets the interrupt, preemption, boot CPU, and kernel-only thread
    // (including `TTBR0_EL1` / user `VmAspace`) requirements, and the loop above confirmed that
    // every other CPU is off.
    let suspend_status = unsafe { psci_system_suspend() };
    ltracef!(
        "psci_system_suspend for cpu-{}, status {}\n",
        arch_curr_cpu_num(),
        Status::result_into_raw(suspend_status)
    );

    debug_assert!(ints_disabled());

    // Firmware may have altered platform power state (e.g. CPU OPP registers) while the system was
    // suspended. Restore the kernel's intended state before anything else runs on the resumed
    // system. Do this regardless of suspend_status: if the suspend was aborted, re-applying the
    // current state is harmless.
    //
    // TODO(https://fxbug.dev/576640818): Determine whether cluster power-down via
    // platform_suspend_cpu() can also reset this state, in which case the restore must also happen
    // when the first CPU in a domain resumes.
    if let Err(status) = power_system_resume() {
        dprintf!(
            CRITICAL,
            "platform_suspend_system: power_system_resume failed: {}\n",
            status.into_raw()
        );
    }

    // SAFETY: As for `suspend_interrupts_curr_cpu` above.
    let status = unsafe { resume_interrupts_curr_cpu() };
    debug_assert!(
        status.is_ok(),
        "resume_interrupts_curr_cpu: {}",
        Status::result_into_raw(status)
    );
    // SAFETY: As for `platform_suspend_timer_curr_cpu` above.
    let status = unsafe { platform_resume_timer_curr_cpu() };
    debug_assert!(
        status.is_ok(),
        "platform_resume_timer_curr_cpu: {}",
        Status::result_into_raw(status)
    );
    // SAFETY: Interrupts and preemption are disabled on the boot CPU, the boot CPU's `PerCpu` is
    // installed, `lockup_percpu_shutdown` above stopped heartbeats on this CPU, and `lockup_init`,
    // the platform timer, and the global PRNG were initialized before `platform_init` set
    // `SYSTEM_SUSPEND_SUPPORTED` (checked above).
    unsafe { lockup_percpu_init() };
    amu::log_pending_resume_curr_cpu();

    ltracef!(
        "platform_suspend_system for cpu-{} current_boot_time={}, done\n",
        arch_curr_cpu_num(),
        current_boot_time().0
    );

    suspend_status
}

/// Returns true iff this platform supports [`platform_suspend_off_cpu`] and
/// [`platform_resume_off_cpu`].
pub fn platform_supports_suspend_off_cpu() -> bool {
    SUSPEND_OFF_CPU_SUPPORTED.load()
}

/// If not null, the `fn() -> bool` that [`refuse_cpu_off_for_test`] calls to decide whether to
/// refuse.
///
/// Safety invariant: only ever holds null or a pointer cast from a `fn() -> bool`.
#[cfg(ktest)]
static BEFORE_REFUSING_CPU_OFF_FOR_TEST: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Stands in for the firmware's CPU_OFF while tests make it refuse: runs the function the test
/// gave, and returns PSCI_DENIED if that returns true. If it returns false, returns `None`, so
/// that the firmware powers the CPU off after all.
#[cfg(ktest)]
fn refuse_cpu_off_for_test() -> Option<u64> {
    let before_refusing = BEFORE_REFUSING_CPU_OFF_FOR_TEST.load(Ordering::SeqCst);
    if !before_refusing.is_null() {
        // SAFETY: By `BEFORE_REFUSING_CPU_OFF_FOR_TEST`'s safety invariant, a non-null value was
        // cast from a `fn() -> bool`.
        let before_refusing =
            unsafe { core::mem::transmute::<*mut (), fn() -> bool>(before_refusing) };
        if !before_refusing() {
            return None;
        }
    }
    Some(PSCI_DENIED_IN_W0)
}

/// Makes the firmware appear to refuse the CPU_OFF of later [`platform_suspend_off_cpu`] calls,
/// which then fail with `Status::ACCESS_DENIED`, or stops doing so if `before_refusing` is `None`.
///
/// The refusal is faked at the PSCI call itself (see [`psci_fake_cpu_off_for_test`]), so
/// everything else runs as it would for a real one. `before_refusing` runs at that point, on the
/// CPU that would power off, with interrupts disabled, and returns whether to refuse: if it
/// returns false, the firmware powers that CPU off after all.
#[cfg(ktest)]
pub fn platform_suspend_off_cpu_refuse_for_testing(before_refusing: Option<fn() -> bool>) {
    if let Some(before_refusing) = before_refusing {
        BEFORE_REFUSING_CPU_OFF_FOR_TEST.store(before_refusing as *mut (), Ordering::SeqCst);
        psci_fake_cpu_off_for_test(Some(refuse_cpu_off_for_test));
    } else {
        psci_fake_cpu_off_for_test(None);
        BEFORE_REFUSING_CPU_OFF_FOR_TEST.store(core::ptr::null_mut(), Ordering::SeqCst);
    }
}

/// Powers the calling secondary CPU off with its state kept. See
/// [`crate::platform_rs::power::platform_suspend_off_cpu`].
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled for the duration of the call, that
/// it is pinned to the calling CPU, which must not be the boot CPU, and that the calling thread is
/// a kernel-only thread (no `ThreadDispatcher` / user half, because this routine saves only the
/// minimum required register state) that is not in the middle of running an `mp::sync_exec` task.
/// The caller must also ensure that nothing unplugs the calling CPU (`mp::unplug_cpu*`) or starts
/// it (`platform_start_cpu`) from when this is called until it returns.
///
/// On `arm64`, the resume resets `TTBR0_EL1` to the root lower page table rather than restoring
/// any attached user `VmAspace`, and context switches skip reloading `TTBR0_EL1` when switching to
/// the same `VmAspace` or between a unified `VmAspace` and its paired restricted `VmAspace`
/// (`old_ttbr == ttbr`), so neither the caller nor any thread on the calling CPU using that
/// `VmAspace` (or its paired unified/restricted `VmAspace`) may perform any
/// `TTBR0_EL1`-translated (lower-half) access until `TTBR0_EL1` is reloaded by switching to a
/// `VmAspace` with a different root page table (or none).
#[inline(never)]
pub unsafe fn platform_suspend_off_cpu() -> Result<(), Status> {
    let cpu_num = arch_curr_cpu_num();
    ltracef!(
        "platform_suspend_off_cpu cpu-{} current_boot_time={}\n",
        cpu_num,
        current_boot_time().0
    );

    debug_assert!(!thread::preempt_is_enabled());
    debug_assert!(ints_disabled());
    debug_assert!(cpu_num != BOOT_CPU_ID);
    // Make sure this thread is a kernel-only thread.
    // Otherwise, we might need to save and restore some vector/floating-point
    // state since we are going to power down.
    debug_assert!({
        // SAFETY: Threading is up whenever a CPU powers off.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the running thread, which stays valid while it runs this.
        unsafe { current.user_thread_raw() }.is_null()
    });

    if !platform_supports_suspend_off_cpu() {
        return Err(Status::NOT_SUPPORTED);
    }

    // SAFETY: Only `platform_init` sets `SUSPEND_OFF_CPU_SUPPORTED`, checked above, and its
    // contract requires `platform_early_init` to have run.
    let control_region = unsafe { control_region() };

    // Once this CPU is not online, `mp::sync_exec` stops queuing work for it and stops waiting for
    // it. An IPI can still race with this (the sender saw the CPU online just before), which is
    // why the interrupt controller is shut down below.
    //
    // Unlike an unplugged CPU, this one comes back with the per-CPU state it had, so anything
    // broadcast with `mp::sync_exec` while it is off is silently missed here.
    // SAFETY: The caller has interrupts disabled and is not running an `mp::sync_exec` task.
    unsafe { set_curr_cpu_offline() };

    // The thread sampler cancels its per-CPU timers with `mp::sync_exec`, which skips this CPU
    // from here on, and then waits until none is armed. Leave the sampling session now, so that
    // stopping it does not have to wait for this CPU to come back. This CPU is offline, so a
    // session that starts concurrently cannot make it join again.
    // SAFETY: The caller has interrupts disabled.
    unsafe { sampler_percpu_shutdown() };

    // SAFETY: Interrupts and preemption are disabled on this CPU, which runs threads so its
    // `PerCpu` is installed, and `lockup_init` ran on the boot CPU before `platform_init` set
    // `SUSPEND_OFF_CPU_SUPPORTED` (checked above).
    unsafe { lockup_percpu_shutdown() };
    // SAFETY: Powering a CPU off in place is enabled only by `platform_init` (which sets
    // `SUSPEND_OFF_CPU_SUPPORTED`, checked above), after `driver_handoff_post_vm` (where the
    // interrupt controller registers its ops) and `arm_generic_timer_init` (which initializes
    // `TIMER_IRQ`). Interrupts are disabled (`debug_assert!(ints_disabled())` above).
    if unsafe { platform_suspend_timer_curr_cpu() }.is_err() {
        // Keep the pre-existing suspend behavior: never leave the local comparator armed.
        platform_stop_timer();
    }
    // Unlike `platform_suspend_cpu`, shut the interrupt controller down for this CPU instead of
    // suspending it. Suspending leaves IPIs able to wake the CPU. A CPU that has called CPU_OFF
    // must not be woken by any interrupt, so everything is masked, and a late IPI stays pending.
    // SAFETY: Powering a CPU off in place is enabled only by `platform_init`, which runs after
    // `driver_handoff_post_vm`, where the interrupt controller driver registers its ops. This CPU
    // is about to power off, and the caller has interrupts disabled.
    unsafe { shutdown_interrupts_curr_cpu() };

    // For `platform_suspend_cpu`'s coordination, a CPU that is powered off in place counts as
    // inside the control region, like a suspended one, from here until it has resumed (or failed
    // to power off). It can be the last CPU to enter. Nothing needs doing then: unlike
    // CPU_SUSPEND, CPU_OFF takes no power state to select.
    if !control_region.try_enter() {
        control_region.close_enter();
    }

    // The register state is saved on this stack. Publish where, so that the CPU that resumes this
    // one can pass it to PSCI CPU_ON.
    //
    // `platform_resume_off_cpu` reads the pointer only after the firmware reports this CPU as off.
    // It is the firmware (CPU_OFF, then AFFINITY_INFO reporting OFF) that orders this store, and
    // the state `psci_cpu_off_resumable` saves, before that read. The release and acquire
    // orderings cost nothing here and document the intent.
    let mut context = PsciCpuResumeContext::default();
    let context_ptr = &raw mut context;
    let slot = &CPU_OFF_CONTEXT[cpu_num as usize];
    debug_assert!(slot.load(Ordering::Relaxed).is_null());
    slot.store(context_ptr, Ordering::Release);

    ltracef!("platform_suspend_off_cpu for cpu-{}, powering off...\n", cpu_num);
    // If this succeeds, it does not return until another CPU resumes this one, which may be an
    // arbitrarily long time.
    // SAFETY:
    // - The caller meets the interrupt, preemption, pinning, and kernel-only thread (including
    //   `TTBR0_EL1` / user `VmAspace`) requirements, which are `psci_cpu_off_resumable`'s too.
    // - `psci_init` has run: `platform_init` sets `SUSPEND_OFF_CPU_SUPPORTED` (checked above) only
    //   if PSCI reported CPU suspend states.
    // - `context_ptr` points to `context`, a local of this frame that nothing else reads or writes
    //   while this CPU runs, so it is non-null, aligned, and valid for reads and writes until the
    //   call returns.
    // - The only CPU_ON for this CPU while it is off is the one `platform_resume_off_cpu` issues,
    //   with `arm64_secondary_resume_start_paddr()` and the pointer published in `slot`: the
    //   caller keeps this CPU from being started, and hotplug refuses a CPU that is still active
    //   in the scheduler.
    // - The interrupt controller was shut down above, so no interrupt wakes this CPU, and the
    //   timer, interrupt controller and lockup detector state lost on power-off is set up again
    //   below.
    let result = unsafe { psci_cpu_off_resumable(context_ptr) };
    ltracef!(
        "psci_cpu_off_resumable for cpu-{}, status {}\n",
        cpu_num,
        Status::result_into_raw(result)
    );

    // `platform_resume_off_cpu` reads the pointer whenever the firmware reports this CPU as off.
    // That is the case again if this CPU is unplugged later, and the read must then see null.
    slot.store(core::ptr::null_mut(), Ordering::Release);

    debug_assert!(ints_disabled());
    debug_assert!(arch_curr_cpu_num() == cpu_num);

    // Leave the control region. This works whatever the other CPUs did in the meantime, including
    // when this CPU never powered off. If every other CPU is inside, this one opens the gate.
    if !control_region.try_leave() {
        control_region.open_leave();
    }

    // Whether this CPU was resumed or never powered off, bring it back to where it was: online,
    // with its interrupt controller and timer state set up again. An error must not leave the CPU
    // offline, because it is still active in the scheduler and has threads to run.
    // SAFETY: As for `shutdown_interrupts_curr_cpu` above.
    let status = unsafe { resume_interrupts_curr_cpu() };
    debug_assert!(
        status.is_ok(),
        "resume_interrupts_curr_cpu: {}",
        Status::result_into_raw(status)
    );
    // Resuming the interrupt controller marks this CPU online. Be explicit about it anyway.
    set_curr_cpu_online();
    // SAFETY: As for `platform_suspend_timer_curr_cpu` above (`SUSPEND_OFF_CPU_SUPPORTED` is set
    // after `driver_handoff_post_vm` and `arm_generic_timer_init`, and interrupts are disabled per
    // `debug_assert!(ints_disabled())` above).
    let status = unsafe { platform_resume_timer_curr_cpu() };
    debug_assert!(
        status.is_ok(),
        "platform_resume_timer_curr_cpu: {}",
        Status::result_into_raw(status)
    );
    // SAFETY: Interrupts and preemption are disabled on this CPU, which runs threads so its
    // `PerCpu` is installed, `lockup_percpu_shutdown` above stopped heartbeats on this CPU, and
    // `lockup_init`, the platform timer, and the global PRNG were initialized before
    // `platform_init` set `SUSPEND_OFF_CPU_SUPPORTED` (checked above).
    unsafe { lockup_percpu_init() };
    // Join the sampling session again, if there is one. This arms a timer, so it comes after the
    // timer was resumed.
    // SAFETY: The caller has interrupts disabled.
    unsafe { sampler_percpu_init() };

    ltracef!(
        "platform_suspend_off_cpu for cpu-{} current_boot_time={}, done\n",
        cpu_num,
        current_boot_time().0
    );

    result
}

/// Powers on `cpu_id`, which powered itself off with [`platform_suspend_off_cpu`], so that it
/// resumes from where it left off. See [`crate::platform_rs::power::platform_resume_off_cpu`].
///
/// # Safety
///
/// No other CPU may be resuming `cpu_id` at the same time, and the caller must ensure that nothing
/// unplugs `cpu_id` (`mp::unplug_cpu*`) or starts it (`platform_start_cpu`) during the call.
pub unsafe fn platform_resume_off_cpu(cpu_id: cpu_num_t) -> Result<(), Status> {
    if !platform_supports_suspend_off_cpu() {
        return Err(Status::NOT_SUPPORTED);
    }

    // The boot CPU is never powered off in place. Reject CPUs that do not exist too: their MPIDR
    // would read as zero, which names a CPU that does.
    if cpu_id == BOOT_CPU_ID || cpu_id >= arch_max_num_cpus() || cpu_id as usize >= SMP_MAX_CPUS {
        return Err(Status::INVALID_ARGS);
    }

    // The saved context is only stable once `cpu_id` has finished powering off, so do not look at
    // it before the firmware says so. This also keeps a caller that is too early from issuing a
    // CPU_ON that the firmware would reject.
    if platform_get_cpu_state(cpu_id)? != PowerCpuState::Off {
        return Err(Status::BAD_STATE);
    }

    // Never pass a null context to CPU_ON. `cpu_id` would then cold boot in
    // `arm64_secondary_resume_start` on top of its live state instead of resuming. This is the
    // case for a CPU that is off because it was unplugged.
    let context = CPU_OFF_CONTEXT[cpu_id as usize].load(Ordering::Acquire);
    if context.is_null() {
        return Err(Status::BAD_STATE);
    }

    // `cpu_id` counts as inside the control region while it is off, and leaves it by itself once
    // it runs again (see `platform_suspend_off_cpu`), so there is nothing to register here.
    let resume_entry_paddr = arm64_secondary_resume_start_paddr();
    let mpid = cpu_num_to_mpidr(cpu_id);
    // The firmware hands `context` back to `cpu_id` as an integer, and
    // `arm64_secondary_resume_start` turns it into a pointer again, so expose its provenance.
    let result =
        power_cpu_on(mpid, u64::from(resume_entry_paddr), context.expose_provenance() as u64);
    ltracef!(
        "Resuming cpu {}, mpid {:#x} returned: {}\n",
        cpu_id,
        mpid,
        Status::result_into_raw(result)
    );
    result
}

/// Start the given cpu, whose MPIDR is `mpid`, in a way the platform finds appropriate. `context`
/// contains an opaque value passed through to the new cpu for the bootstrap code that the cpu
/// starts on. Most likely the context is a pointer to a data structure or the stack for the cpu to
/// set up.
///
/// # Safety
///
/// [`platform_early_init`] must have run, `mpid` must be the MPIDR of `cpu_id`, `context` must be a
/// stack that `arm64_create_secondary_stack` created for `cpu_id`, and CPU `cpu_id` must not be
/// running.
pub unsafe fn platform_start_cpu(cpu_id: cpu_num_t, mpid: u64, context: u64) -> Result<(), Status> {
    // TODO(https://fxbug.dev/450973098): Considering modeling offline CPUs as already in the
    // control region.
    // SAFETY: The caller guarantees that `platform_early_init` has run.
    unsafe { control_region() }.register();

    let kernel_secondary_entry_paddr = arm64_secondary_start_paddr();
    let ret = power_cpu_on(mpid, u64::from(kernel_secondary_entry_paddr), context);
    dprintf!(
        INFO,
        "Trying to start cpu {}, mpid {:#x} returned: {}\n",
        cpu_id,
        mpid,
        Status::result_into_raw(ret)
    );
    if ret.is_err() {
        return Err(Status::INTERNAL);
    }
    Ok(())
}

/// Get the state of a CPU.
pub fn platform_get_cpu_state(cpu_id: cpu_num_t) -> Result<PowerCpuState, Status> {
    debug_assert!((cpu_id as usize) < SMP_MAX_CPUS);
    power_get_cpu_state(cpu_num_to_mpidr(cpu_id))
}

/// Registers every processor in the system topology and starts the secondary ones.
///
/// # Safety
///
/// Must be called once, on the boot CPU from a thread whose `Thread` is initialized, after
/// [`platform_early_init`] and `init_topology` have run and before any secondary CPU has started.
unsafe fn topology_cpu_init() {
    // We need booted secondary CPUs - *before* they enable their caches - to
    // have a view of the relevant memory that's coherent with the boot CPU. It
    // should suffice to ensure that (1) the code the secondary CPUs would touch
    // before enabling data caches and (2) the variables it loads are cleaned to
    // the point of coherency. While we could be surgical about that, it suffices
    // to simply clean the whole kernel load image, which surely includes (1) and
    // (2).
    let start = (&raw const __executable_start).addr();
    let len = (&raw const _end).addr() - start;
    // SAFETY: `[__executable_start, _end)` is the kernel load image, which stays mapped.
    unsafe { clean_dcache_range(start, len) };

    let mut registered_cpus: cpu_mask_t = 0;
    for node in topology::get_system_topology().processors() {
        let zbi::TopologyEntity::Processor(processor) = node.entity() else {
            panic!("Invalid processor node.");
        };
        let zbi::TopologyArchitectureInfo::Arm64(info) = &processor.architecture_info else {
            panic!("Invalid processor node.");
        };

        for i in 0..processor.logical_id_count {
            let mpid =
                if processor.logical_id_count > 1 { to_smt_mpid(info, i) } else { to_mpid(info) };
            let logical_id = cpu_num_t::from(processor.logical_ids[usize::from(i)]);
            // The topology comes from the ZBI, and the safety of everything below rests on each
            // id being in range and appearing once.
            assert!((logical_id as usize) < SMP_MAX_CPUS, "logical id {} too large", logical_id);
            let logical_id_mask = cpu_num_to_mask(logical_id);
            assert!(registered_cpus & logical_id_mask == 0, "logical id {} repeated", logical_id);
            registered_cpus |= logical_id_mask;

            // SAFETY: The asserts above put `logical_id` in range and make this its first
            // appearance. The caller runs this on the boot CPU before any secondary CPU has
            // started, and a secondary CPU starts only below, so CPU `logical_id` is either the
            // calling CPU or has not started yet.
            unsafe { arch_register_mpid(logical_id, mpid) };

            // Skip processor 0, we are only starting secondary processors.
            if logical_id == 0 {
                continue;
            }

            // SAFETY: The asserts and the check above put `logical_id` in `1..SMP_MAX_CPUS` and
            // make this its first appearance, so it has not started and has no stack yet. Only
            // this CPU creates stacks here, and the caller's `Thread` is initialized.
            let stack = unsafe { arm64_create_secondary_stack(logical_id) }
                .expect("arm64_create_secondary_stack failed");

            // start the cpu
            // SAFETY: The caller guarantees that `platform_early_init` has run. `mpid` is the MPIDR
            // registered for `logical_id` above, and `stack` is the stack
            // `arm64_create_secondary_stack` just created for it. It has not started: the asserts
            // above make this its first appearance.
            let status = unsafe { platform_start_cpu(logical_id, mpid, stack as u64) };

            if status.is_err() {
                // TODO(maniscalco): Is continuing really the right thing to do here?

                // start failed, free the stack
                // SAFETY: `logical_id` is in range and appears only once, by the asserts above,
                // and the CPU did not start, so nothing runs on the stack being freed.
                let status = unsafe { arm64_free_secondary_stack(logical_id) };
                debug_assert!(status.is_ok());
                continue;
            }
        }
    }
}

/// The topology of just the boot processor, used when the handed-off topology is unusable.
static FALLBACK_TOPOLOGY: zbi::TopologyNode = zbi::TopologyNode {
    entity: zbi::TopologyEntity::Processor(zbi::TopologyProcessor {
        architecture_info: zbi::TopologyArchitectureInfo::Arm64(zbi::TopologyArm64Info {
            cluster_1_id: 0,
            cluster_2_id: 0,
            cluster_3_id: 0,
            cpu_id: 0,
            gic_id: 0,
        }),
        flags: zbi::TopologyProcessorFlags::empty(),
        logical_ids: [0, 0, 0, 0],
        logical_id_count: 1,
    }),
    parent_index: zbi::TOPOLOGY_NO_PARENT,
};

fn init_topology() {
    // SAFETY: This `LK_INIT_LEVEL_VM` hook runs once on the boot CPU after
    // `post_handoff_bootstrap` and before `end_handoff`.
    let (handoff, handoff_count) = unsafe { Handoff::get().cpu_topology_raw() };

    // SAFETY:
    // - This `LK_INIT_LEVEL_VM` hook runs once on the boot CPU before any secondary CPU starts and
    //   before anything accesses the system topology.
    // - If `handoff` is non-null and `handoff_count > 0`, physboot allocated the temporary handoff
    //   `cpu_topology` span as a single contiguous region of mapped RAM without wrapping around the
    //   address space, with all bytes (including any padding) initialized, and it stays valid and
    //   unmodified until handoff ends after this hook. The callee validates node encodings.
    let mut result =
        unsafe { topology::Graph::initialize_system_topology_from_raw(handoff, handoff_count) };
    if let Err(status) = result {
        kprint!("Failed to initialize system topology! error: {}\n", status.into_raw());

        // Try to fallback to a topology of just this processor.
        // SAFETY: Runs in the same single-threaded early-boot hook before any secondary CPU starts
        // and before any reads of the system topology; the previous call failed, leaving the
        // system topology uninitialized.
        result = unsafe {
            topology::Graph::initialize_system_topology(core::slice::from_ref(&FALLBACK_TOPOLOGY))
        };
        assert!(result.is_ok());
    }

    // SAFETY: This hook runs on the boot CPU before any secondary CPU starts.
    unsafe { arch_set_num_cpus(topology::get_system_topology().processor_count() as u32) };

    if debug::dprintf::dprintf_enabled(debug::dprintf::INFO) {
        for node in topology::get_system_topology().processors() {
            let info = arm64_info(node);
            dprintf!(
                INFO,
                "System topology: CPU {}:{}:{}:{}\n",
                info.cluster_3_id,
                info.cluster_2_id,
                info.cluster_1_id,
                info.cpu_id
            );
        }
    }
}

init::lk_init_hook!(init_topology, |_| init_topology(), init::LK_INIT_LEVEL_VM);

/// Divides `range` up between the crashlog, persistent debug logging and persistent debug tracing.
///
/// # Safety
///
/// Must be called at most once, during single-CPU early platform initialization after
/// `arm64_feature_init` has completed, before `LK_INIT_LEVEL_HEAP`, and before anything reads
/// `MAPPED_CRASHLOG` or calls `jtrace_dump(TraceBufferType::Recovered)`. `range` must lie within
/// page-mapped kernel persistent RAM whose outward data-cache-line-aligned range does not wrap
/// around `usize` and remains mapped for the life of the kernel.
unsafe fn allocate_persistent_ram(range: &'static mut [u8]) {
    // Figure out how to divide up our persistent RAM.  Right now there are
    // three potential users:
    //
    // 1) The crashlog.
    // 2) Persistent debug logging.
    // 3) Persistent debug tracing.
    //
    // Persistent debug logging and tracing have target amounts of RAM they would
    // _like_ to have, and crash-logging has a minimum amount it is guaranteed to
    // get.  Additionally, all allocated are made in a chunks of the minimum
    // persistent RAM allocation granularity.
    //
    // Make sure that the crashlog gets as much of its minimum allocation as is
    // possible.  Then attempt to satisfy the target for persistent debug logging,
    // followed by persistent debug tracing.  Finally, give anything leftovers to
    // the crashlog.
    let (crashlog_size, pdlog_size, jtrace_size) = {
        // start by figuring out how many chunks of RAM we have available to
        // us total.
        let mut persistent_chunks_available = range.len() / PERSISTENT_RAM_ALLOCATION_GRANULARITY;

        // If we have not already configured a non-trivial crashlog implementation
        // for the platform, make sure that crashlog gets its minimum allocation, or
        // all of the RAM if it cannot meet even its minimum allocation.
        let mut crashlog_chunks = if !PlatformCrashlog::has_non_trivial_impl() {
            core::cmp::min(
                persistent_chunks_available,
                MIN_CRASHLOG_SIZE / PERSISTENT_RAM_ALLOCATION_GRANULARITY,
            )
        } else {
            0
        };
        persistent_chunks_available -= crashlog_chunks;

        // Next in line is persistent debug logging. When set, the boot option
        // overrides the compile-time target size. Cap the override at half of the
        // remaining space so an oversized command-line value cannot starve
        // persistent tracing and the crashlog.
        let pdlog_target_override = BootOptions::get().persistent_dlog_target_size as usize;
        let pdlog_target_chunks = if pdlog_target_override != 0 {
            core::cmp::min(
                persistent_chunks_available / 2,
                pdlog_target_override / PERSISTENT_RAM_ALLOCATION_GRANULARITY,
            )
        } else {
            TARGET_PERSISTENT_DEBUGLOG_SIZE / PERSISTENT_RAM_ALLOCATION_GRANULARITY
        };
        let pdlog_chunks = core::cmp::min(persistent_chunks_available, pdlog_target_chunks);
        persistent_chunks_available -= pdlog_chunks;

        // Next up is persistent debug tracing.
        let jtrace_chunks = core::cmp::min(
            persistent_chunks_available,
            JTRACE_TARGET_PERSISTENT_BUFFER_SIZE / PERSISTENT_RAM_ALLOCATION_GRANULARITY,
        );
        persistent_chunks_available -= jtrace_chunks;

        // Finally, anything left over can go to the crashlog.
        crashlog_chunks += persistent_chunks_available;

        (
            crashlog_chunks * PERSISTENT_RAM_ALLOCATION_GRANULARITY,
            pdlog_chunks * PERSISTENT_RAM_ALLOCATION_GRANULARITY,
            jtrace_chunks * PERSISTENT_RAM_ALLOCATION_GRANULARITY,
        )
    };

    // Configure up the crashlog RAM
    let (crashlog, leftover) = range.split_at_mut(crashlog_size);
    if crashlog_size > 0 {
        dprintf!(INFO, "Crashlog configured with {} bytes\n", crashlog_size);
        // SAFETY: The caller runs this at most once, during single-CPU early platform
        // initialization after `arm64_feature_init` has completed architectural CPU/cache feature
        // initialization, before anything reads `MAPPED_CRASHLOG`. `crashlog` is a subslice of
        // the page-mapped kernel persistent RAM `range`, so its outward data-cache-line-aligned
        // range does not wrap around `usize` and stays mapped for the life of the kernel.
        // `MAPPED_CRASHLOG` lives in `'static` storage and is never mutably borrowed or dropped
        // after `init_pin`.
        let _ =
            unsafe { Pin::static_ref(&MAPPED_CRASHLOG).init_pin(MappedCrashlog::new(crashlog)) };
        // SAFETY: `MAPPED_CRASHLOG` was initialized just above.
        let _ = PlatformCrashlog::bind(unsafe { MAPPED_CRASHLOG.get_unchecked() });
    }

    // Configure the persistent debuglog RAM (if we have any)
    let (pdlog, leftover) = leftover.split_at_mut(pdlog_size);
    if pdlog_size > 0 {
        dprintf!(
            INFO,
            "Persistent debug logging enabled and configured with {} bytes\n",
            pdlog_size
        );
        // SAFETY: The caller runs this at most once, during single-CPU early platform
        // initialization after `arm64_feature_init` has completed architectural CPU/cache feature
        // initialization and before `LK_INIT_LEVEL_HEAP`. `pdlog` is a subslice of the
        // page-mapped kernel persistent RAM `range`, so its outward data-cache-line-aligned range
        // does not wrap around `usize` and stays mapped for the life of the kernel.
        unsafe { persistent_debuglog::persistent_dlog_set_location(pdlog) };
    }

    // Do _not_ attempt to set the location of the debug trace buffer if this is
    // not a persistent debug trace buffer.  The location of a non-persistent
    // trace buffer would have been already set during (very) early init.
    if JTRACE_IS_PERSISTENT {
        let (jtrace, _) = leftover.split_at_mut(jtrace_size);
        let jtrace_len = jtrace.len();
        // SAFETY: The caller runs this at most once during single-CPU early platform
        // initialization after `arm64_feature_init`, so architectural CPU/cache feature
        // initialization has completed and nothing calls `jtrace_set_location` or
        // `jtrace_dump(TraceBufferType::Recovered)` concurrently. `jtrace` is a subslice of the
        // page-mapped kernel persistent RAM range, so its outward data-cache-line-aligned range
        // does not wrap around `usize` and stays mapped for the life of the kernel, and nothing
        // here touches it again.
        unsafe { jtrace_set_location(jtrace.as_mut_ptr().cast::<c_void>(), jtrace_len) };
    }
}

/// Super early platform initialization, before almost everything.
///
/// # Safety
///
/// The caller must ensure this is called once, on the boot CPU during single-threaded early boot,
/// after `post_handoff_bootstrap` has initialized `gPhysHandoff` from `physboot`,
/// `arm64_feature_init`, and `LK_INIT_LEVEL_PLATFORM_EARLY - 1` hooks (`pmm_node_init`) have run,
/// while `end_handoff` has not begun and hand-off memory remains mapped and unmodified, and before
/// the PMM or kernel console is used or any CPU reaches the start, halt or suspend paths in this
/// file.
pub unsafe fn platform_early_init() {
    // SAFETY: The caller runs this once, on the boot CPU, before anything uses `CONTROL_REGION`.
    let Ok(()) = unsafe { Pin::static_ref(&CONTROL_REGION).init_pin(ControlRegion::init()) };

    // SAFETY: The caller guarantees `post_handoff_bootstrap` has initialized `gPhysHandoff`,
    // `end_handoff` has not begun, and `handoff` is not held past this call.
    let handoff = unsafe { Handoff::get() };
    // SAFETY: The caller runs this once during single-threaded early boot, and this is the only
    // place that takes a reference to the permanent writable NVRAM range.
    let range = unsafe { handoff.nvram() };
    if !range.is_empty() {
        // SAFETY: The caller runs this once during single-threaded early boot after
        // `arm64_feature_init`, and `range` is the page-mapped kernel persistent RAM handoff.
        unsafe { allocate_persistent_ram(range) };
    }

    // Initialize the PmmChecker now that the cmdline has been parsed.
    // SAFETY: The caller runs this during single-threaded early boot before the kernel console is
    // used.
    unsafe { pmm::pmm_checker_init_from_cmdline() };

    // SAFETY: The caller guarantees `handoff` was initialized by `physboot` and its backing
    // temporary hand-off memory remains mapped and unmodified during this call.
    let ranges = unsafe { handoff.memory() };
    // SAFETY: The caller runs this once during single-threaded early boot after `pmm_node_init`
    // and before the PMM is used, and `Handoff::memory`'s postcondition guarantees `ranges` is
    // the normalized physical memory map from `physboot`.
    assert!(unsafe { pmm::init(ranges) }.is_ok());

    // give the mmu code a chance to do some bookkeeping
    // SAFETY: The caller runs this once, on the boot CPU during single-threaded early boot, after
    // `arm64_feature_init` and before any secondary CPU starts.
    unsafe { arm64_mmu_early_init() };
}

/// Performs any set up required before virtual memory is enabled, or the heap is set up.
pub fn platform_prevm_init() {}

/// Later init, after the kernel has come up.
///
/// # Safety
///
/// Must be called once, on the boot CPU from a thread whose `Thread` is initialized (`bootstrap2`
/// in `top/main.rs`), after [`platform_early_init`] and `init_topology` have run and before any
/// secondary CPU has started.
pub unsafe fn platform_init() {
    if psci_is_cpu_suspend_supported() {
        // If this PSCI implementation supports OSI mode, use it.
        if psci_is_set_suspend_mode_supported() {
            // Secondary CPUs used by the bootloader may still be finishing CPU_OFF in EL3 when the
            // boot CPU reaches platform_init, causing PSCI_SET_SUSPEND_MODE to return PSCI_DENIED
            // (`Status::ACCESS_DENIED`). Retry briefly before falling back to platform-coordinated
            // mode.
            const SET_SUSPEND_MODE_RETRY_TIMEOUT: DurationMono = DurationMono::from_millis(100);
            const SET_SUSPEND_MODE_RETRY_INTERVAL: DurationMono = DurationMono::from_micros(200);
            let start = current_mono_time();
            let deadline = start + SET_SUSPEND_MODE_RETRY_TIMEOUT;
            let mut status = psci_set_suspend_mode(PsciSuspendMode::OsInitiated);
            let mut now = current_mono_time();
            while status == Err(Status::ACCESS_DENIED) && now < deadline {
                let _ = thread::sleep((now + SET_SUSPEND_MODE_RETRY_INTERVAL).min(deadline));
                status = psci_set_suspend_mode(PsciSuspendMode::OsInitiated);
                now = current_mono_time();
            }
            if status.is_ok() {
                dprintf!(
                    INFO,
                    "PSCI: using OS initiated suspend mode (after {} us)\n",
                    (now - start).into_micros()
                );
            } else if status == Err(Status::NOT_SUPPORTED) {
                dprintf!(INFO, "PSCI: OS initiated suspend mode not supported\n");
            } else if status == Err(Status::ACCESS_DENIED) {
                // Leave PSCI in platform-coordinated mode so `platform_suspend_cpu` clamps requests
                // to CPU-level idle states, since firmware in platform-coordinated mode may reject
                // OS-initiated power-domain state IDs. Log unconditionally so any power regression
                // can be traced back here.
                kprint!(
                    "PSCI: OS initiated suspend mode denied after {} us, using platform \
                     coordinated mode (power domain idle states unavailable)\n",
                    (now - start).into_micros()
                );
            } else {
                panic!(
                    "psci_set_suspend_mode failed with unexpected value {}",
                    Status::result_into_raw(status)
                );
            }
        }

        CPU_SUSPEND_SUPPORTED.store(true);

        // Normally, `power_cpu_on` is responsible for registering CPUs with the `ControlRegion`.
        // Register this one manually since it's the boot CPU and was not started via
        // `power_cpu_on`.
        debug_assert!(arch_curr_cpu_num() == BOOT_CPU_ID);
        // SAFETY: The caller runs this after `platform_early_init`.
        unsafe { control_region() }.register();
    }
    let cpu_suspend_supported = CPU_SUSPEND_SUPPORTED.load();
    dprintf!(
        INFO,
        "platform_suspend_cpu support {}\n",
        if cpu_suspend_supported { "enabled" } else { "disabled" }
    );

    // Like platform_suspend_cpu, platform_suspend_system relies on the interrupt controller being
    // able to suspend and resume the current CPU's interrupt state (see
    // suspend_interrupts_curr_cpu), which is not supported on all platforms (e.g. GICv2).
    // Platforms which enable CPU suspend are assumed to support it, so only enable system suspend
    // when CPU suspend is also enabled.
    let system_suspend_supported = cpu_suspend_supported && psci_is_system_suspend_supported();
    SYSTEM_SUSPEND_SUPPORTED.store(system_suspend_supported);
    dprintf!(
        INFO,
        "platform_suspend_system support {}\n",
        if system_suspend_supported { "enabled" } else { "disabled" }
    );

    // Like `platform_suspend_cpu`, powering a CPU off and resuming it in place relies on PSCI and
    // on the interrupt controller being able to reinitialize the CPU's interrupt state, which
    // platforms that enable CPU suspend are assumed to support. It also needs the platform to
    // report CPU power state: `platform_resume_off_cpu` must see a CPU off before it resumes it.
    // A power driver that cannot report it may not power CPUs off with PSCI CPU_OFF either. The
    // boot CPU is running this, so a driver that reports state at all must report it as on.
    let suspend_off_cpu_supported =
        cpu_suspend_supported && platform_get_cpu_state(BOOT_CPU_ID) == Ok(PowerCpuState::On);
    SUSPEND_OFF_CPU_SUPPORTED.store(suspend_off_cpu_supported);
    dprintf!(
        INFO,
        "platform_suspend_off_cpu support {}\n",
        if suspend_off_cpu_supported { "enabled" } else { "disabled" }
    );

    // SAFETY: The caller runs this once, on the boot CPU from a thread whose `Thread` is
    // initialized, after `platform_early_init` and `init_topology` have run and before any
    // secondary CPU has started.
    unsafe { topology_cpu_init() };
}

/// Prepares for CPU unplug. The platform may want to shift around external interrupts at this
/// time.
pub fn platform_mp_prep_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    arch_mp_prep_cpu_unplug(cpu_id)
}

/// Shuts down the specified CPU. Called after it is no longer being scheduled on.
pub fn platform_mp_cpu_unplug(cpu_id: cpu_num_t) -> Result<(), Status> {
    arch_mp_cpu_unplug(cpu_id)
}

/// Disables local interrupts, halts any remaining online peer CPUs, drains the serial TX FIFO,
/// quiesces any live SMMUv3 instances, and invokes `power_reboot`.
fn reboot_with_quiesce(flags: PowerRebootFlags) {
    disable_ints();
    if (get_online_mask() & !cpu_num_to_mask(arch_curr_cpu_num())) != 0 {
        halt_other_cpus();
    }
    platform_serial_drain_tx();
    crate::arm_smmu::quiesce_for_reboot();
    power_reboot(flags);
}

/// The platform specific actions to be taken in a halt situation: reboots or shuts down as
/// `suggested_action` asks, drops into the panic shell after a panic unless it reboots, and
/// otherwise spins forever.
pub fn platform_specific_halt(
    suggested_action: PlatformHaltAction,
    reason: ZirconCrashReason,
    halt_on_panic: bool,
) -> ! {
    if suggested_action == PlatformHaltAction::Reboot {
        reboot_with_quiesce(if reason == ZirconCrashReason::NoCrash {
            PowerRebootFlags::Normal
        } else {
            PowerRebootFlags::Panic
        });
        kprint!("reboot failed\n");
    } else if suggested_action == PlatformHaltAction::RebootBootloader {
        reboot_with_quiesce(PowerRebootFlags::Bootloader);
        kprint!("reboot-bootloader failed\n");
    } else if suggested_action == PlatformHaltAction::RebootRecovery {
        reboot_with_quiesce(PowerRebootFlags::Recovery);
        kprint!("reboot-recovery failed\n");
    } else if suggested_action == PlatformHaltAction::Shutdown {
        platform_serial_drain_tx();
        power_shutdown();
    }

    if reason == ZirconCrashReason::Panic {
        let mut bt = Backtrace::new();
        thread::current_get_backtrace(&mut bt);
        bt.print();
        if !halt_on_panic {
            reboot_with_quiesce(PowerRebootFlags::Panic);
            kprint!("reboot failed\n");
        }
        dprintf!(ALWAYS, "CRASH: starting debug shell... (reason = {})\n", reason as u32);
        disable_ints();
        halt_other_cpus();
        #[cfg(console_enabled)]
        {
            // SAFETY: Terminal panic path with interrupts disabled and secondary CPUs halted
            // above, so lockless panic-shell UART output has exclusive access (best-effort via
            // maskable halt IPI, matching `platform_panic_start`).
            unsafe { panic_shell_start() };
        }
    }

    dprintf!(ALWAYS, "HALT: spinning forever... (reason = {})\n", reason as u32);

    // catch all fallthrough cases
    disable_ints();

    loop {
        wfi();
    }
}

/// Initialize Resource system after the heap is initialized.
fn arm_resource_dispatcher_init_hook(_level: init::LkInitLevel) {
    // 64 bit address space for MMIO on ARM64
    if let Err(status) = ResourceDispatcher::initialize_allocator(ZX_RSRC_KIND_MMIO, 0, usize::MAX)
    {
        kprint!("Resources: Failed to initialize MMIO allocator: {}\n", status.into_raw());
    }
    // Set up IRQs based on values from the GIC
    let (base_vector, max_vector) = (*interrupt_get_base_vector(), *interrupt_get_max_vector());
    if let Err(status) = ResourceDispatcher::initialize_allocator(
        ZX_RSRC_KIND_IRQ,
        u64::from(base_vector),
        max_vector as usize,
    ) {
        kprint!("Resources: Failed to initialize IRQ allocator: {}\n", status.into_raw());
    }
    // Set up SMC valid service call range
    if let Err(status) = ResourceDispatcher::initialize_allocator(
        ZX_RSRC_KIND_SMC,
        0,
        (ARM_SMC_SERVICE_CALL_NUM_MAX as usize) + 1,
    ) {
        kprint!("Resources: Failed to initialize SMC allocator: {}\n", status.into_raw());
    }
    // Set up range of valid system resources.
    if let Err(status) = ResourceDispatcher::initialize_allocator(
        ZX_RSRC_KIND_SYSTEM,
        0,
        ZX_RSRC_SYSTEM_COUNT as usize,
    ) {
        kprint!("Resources: Failed to initialize system allocator: {}\n", status.into_raw());
    }
}

init::lk_init_hook!(arm_resource_init, arm_resource_dispatcher_init_hook, init::LK_INIT_LEVEL_INTC);

/// Sets up the CPU distance map from the system topology.
///
/// # Safety
///
/// Must be called once, on the boot CPU, after `init_topology` has run, before any secondary CPU
/// has started and before anything else uses the CPU distance map.
// The `1 *` terms in the distance callback keep each depth's weight visible.
#[allow(clippy::identity_op)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn topology_init() {
    // Check MPIDR_EL1.MT to determine how to interpret AFF0 (i.e. cpu_id). For
    // now, assume that MT is set consistently across all PEs in the system. When
    // MT is set, use the next affinity level for the first cache depth element.
    // This approach should be adjusted if we find examples of systems that do not
    // set MT uniformly, and may require delaying cache-aware load balancing until
    // all PEs are initialized.
    let cpu_id_is_thread_id = (MPIDR_EL1_RAW.read() & (1 << 24)) != 0;
    kprint!("topology_init: MPIDR_EL1.MT={}\n", u8::from(cpu_id_is_thread_id));

    // TODO(eieio): Determine automatically or provide a way to specify in the ZBI.
    /// The current value matches the depth of the first significant cache above.
    const DISTANCE_THRESHOLD: u32 = 2;

    // This platform initializes the topology earlier than this standard hook.
    // Setup the CPU distance map with the already initialized topology.
    let processor_count = topology::get_system_topology().processor_count();
    let distance = move |from_id: cpu_num_t, to_id: cpu_num_t| -> u32 {
        let topology = topology::get_system_topology();

        let Ok(from_node) = topology.processor_by_logical_id(from_id) else {
            kprint!("Failed to get processor node for CPU {}\n", from_id);
            return u32::MAX;
        };

        let Ok(to_node) = topology.processor_by_logical_id(to_id) else {
            kprint!("Failed to get processor node for CPU {}\n", to_id);
            return u32::MAX;
        };

        let from_info = arm64_info(from_node);
        let to_info = arm64_info(to_node);

        // Distance according to the MPIDR affinity levels: the maximum cache depth not shared
        // when multithreaded or single threaded, respectively.
        let affinity_distance = if cpu_id_is_thread_id {
            (1 * u32::from(from_info.cluster_1_id != to_info.cluster_1_id))
                .max(2 * u32::from(from_info.cluster_2_id != to_info.cluster_2_id))
                .max(3 * u32::from(from_info.cluster_3_id != to_info.cluster_3_id))
        } else {
            (1 * u32::from(from_info.cpu_id != to_info.cpu_id))
                .max(2 * u32::from(from_info.cluster_1_id != to_info.cluster_1_id))
                .max(3 * u32::from(from_info.cluster_2_id != to_info.cluster_2_id))
                .max(4 * u32::from(from_info.cluster_3_id != to_info.cluster_3_id))
        };

        // The affinity levels do not necessarily reflect the clusters the firmware describes. On
        // DynamIQ parts every core of a DSU reports the same AFF2 with MT set and a distinct AFF1,
        // which puts an entire heterogeneous SoC at affinity distance 1 and therefore into a
        // single logical cluster, even though the devicetree cpu-map (and the ZBI topology built
        // from it) groups the cores by cluster. Processors whose nearest cluster nodes in the
        // topology differ are at least the first significant distance apart, so that the
        // described clusters are never merged by auto-clustering.
        /// The nearest cluster ancestor of `node`, if it has one.
        fn cluster_of(node: &topology::Node) -> Option<&topology::Node> {
            let mut next = node.parent();
            while let Some(ancestor) = next {
                if let zbi::TopologyEntity::Cluster(_) = ancestor.entity() {
                    return Some(ancestor);
                }
                next = ancestor.parent();
            }
            None
        }
        let from_cluster = cluster_of(from_node);
        let to_cluster = cluster_of(to_node);
        let cluster_distance = match (from_cluster, to_cluster) {
            (Some(from_cluster), Some(to_cluster)) if !core::ptr::eq(from_cluster, to_cluster) => {
                DISTANCE_THRESHOLD
            }
            _ => 0,
        };

        affinity_distance.max(cluster_distance)
    };
    if let Some(mut map) = CpuDistanceMap::create(processor_count, distance) {
        map.set_distance_threshold(DISTANCE_THRESHOLD);
        map.dump();
        // SAFETY: The caller runs this once, on the boot CPU, before any secondary CPU has started
        // and before anything else uses the map.
        unsafe { CpuDistanceMap::initialize(map) };
    } else {
        dprintf!(CRITICAL, "Failed to create distance map!\n");
    }
}

/// Unit tests for generic ARM64 PSCI idle entry resolution.
#[cfg(ktest)]
#[unittest::suite(name = "generic_arm_psci_idle_rust")]
mod tests {
    use super::{
        ControlInterface, CpuIdleError, CpuPoweredDown, DeniedRetryPlan, DisabledPsciStates,
        DurationMono, IdlePowerState, MAX_DISABLED_PSCI_STATES, OSI_TIMER_STOP_POWERDOWN_BIT,
        OSI_TIMER_STOP_RETENTION_BIT, Ordering, PSCI_IDLE_CPU_MASK,
        PSCI_OSI_DOMAIN_TIMER_STOP_TYPES, PreparedPsciIdle, PsciEntryEnv, PsciEntryPlan,
        PsciEntryQueries, PsciIdleCandidates, PsciIdleHwOps, PsciIdleHwState, PsciIdleTarget,
        PsciRetryCursor, SMP_MAX_CPUS, Status, arch_curr_cpu_num,
        compute_osi_domain_timer_stop_types, cpu_num_t, effective_voted_scope,
        filter_domain_eligible_idle_mask, plan_denied_retry, platform_is_idle_state_supported,
        platform_on_idle_states_updated, resolve_psci_entry_plan, should_disable_on_invalid_args,
    };
    use crate::arch_rs::InterruptDisableGuard;
    use crate::kernel::align::is_in_cpu_align_exclusive;
    use crate::power_management::{IdlePowerModel, IdlePowerStateConfig, IdleStateFlags};
    use unittest::{expect_eq, expect_false, expect_true, unwrap_ok};

    const C2_CPU: PsciIdleTarget = PsciIdleTarget {
        power_state: 0x4000_0003,
        scope_cpu_mask: 0,
        state_index: 1,
        candidate_pos: 0,
        min_effective_sleep: DurationMono::from_micros(500),
        local_timer_stops: true,
    };
    const C2_STANDBY: PsciIdleTarget = PsciIdleTarget {
        power_state: 0x0000_0001,
        scope_cpu_mask: 0,
        state_index: 1,
        candidate_pos: 0,
        min_effective_sleep: DurationMono::from_micros(100),
        local_timer_stops: false,
    };
    const C3_CLUSTER: PsciIdleTarget = PsciIdleTarget {
        power_state: 0x4001_0033,
        scope_cpu_mask: 0xe0, // CPUs 5..=7
        state_index: 2,
        candidate_pos: 0,
        min_effective_sleep: DurationMono::from_millis(4),
        local_timer_stops: true,
    };
    const C3_CLUSTER_RETENTION: PsciIdleTarget = PsciIdleTarget {
        power_state: 0x0001_0013,
        scope_cpu_mask: 0xe0, // CPUs 5..=7
        state_index: 2,
        candidate_pos: 0,
        min_effective_sleep: DurationMono::from_millis(4),
        local_timer_stops: false,
    };
    const C4_SYSTEM: PsciIdleTarget = PsciIdleTarget {
        power_state: 0x4002_0043,
        scope_cpu_mask: 0xff, // CPUs 0..=7
        state_index: 3,
        candidate_pos: 0,
        min_effective_sleep: DurationMono::from_millis(10),
        local_timer_stops: true,
    };

    /// Verifies `PsciIdleCandidates` ordering, capacity, and `IdlePowerState` unpacking.
    #[test]
    fn psci_idle_candidates_ordering_and_capacity() {
        let mut candidates = PsciIdleCandidates::new();
        expect_true!(candidates.is_empty());
        expect_eq!(candidates.as_slice().len(), 0);

        let full = [C4_SYSTEM, C3_CLUSTER, C3_CLUSTER_RETENTION, C2_CPU];
        for (i, &target) in full.iter().enumerate() {
            expect_true!(candidates.push(target));
            expect_false!(candidates.is_empty());
            expect_eq!(candidates.as_slice().len(), i + 1);
        }
        expect_true!(candidates.as_slice() == full);

        // Additional pushes beyond `MAX_IDLE_SELECTION_CANDIDATES` are rejected without mutating
        // the stored chain.
        expect_false!(candidates.push(C2_STANDBY));
        expect_true!(candidates.as_slice() == full);

        // Single-bit `scope_cpu_mask` values (e.g. a 1-CPU prime cluster) normalize to `0` while
        // multi-CPU masks are preserved.
        let mut normalized = PsciIdleCandidates::new();
        let single_cpu_domain = PsciIdleTarget { scope_cpu_mask: 1 << 7, ..C2_CPU };
        expect_true!(normalized.push(C3_CLUSTER));
        expect_true!(normalized.push(single_cpu_domain));
        expect_eq!(normalized.as_slice()[0].scope_cpu_mask, C3_CLUSTER.scope_cpu_mask);
        expect_eq!(normalized.as_slice()[1].scope_cpu_mask, 0);

        // `from_idle_states` filters to `ControlInterface::ArmPsci` + `u32` arguments, normalizes
        // single-CPU scopes, propagates `local_timer_stops`, and preserves each surviving state's
        // original slice index in `candidate_pos`.
        let mk = |idx, iface, arg, scope, min_res, flags| {
            IdlePowerState::new(
                idx,
                &IdlePowerStateConfig {
                    power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                    flags,
                    min_residency_ns: min_res,
                    entry_latency_ns: 100,
                    exit_latency_ns: 200,
                    scope_cpu_mask: scope,
                    control_interface: iface,
                    control_argument: arg,
                    diagnostic_name: "test",
                },
            )
        };
        let empty = PsciIdleCandidates::from_idle_states(&[]).unwrap();
        expect_true!(empty.is_empty());

        let mixed = [
            mk(4, ControlInterface::RiscvSbi, 0x1, 0xff, 5_000, IdleStateFlags::LOCAL_TIMER_STOPS),
            mk(
                3,
                ControlInterface::ArmPsci,
                0x4001_0033,
                0xe0,
                4_000,
                IdleStateFlags::LOCAL_TIMER_STOPS,
            ),
            mk(
                2,
                ControlInterface::ArmPsci,
                u64::from(u32::MAX) + 1,
                0,
                2_000,
                IdleStateFlags::empty(),
            ),
            mk(1, ControlInterface::ArmPsci, 0x4000_0003, 1 << 5, 1_000, IdleStateFlags::empty()),
        ];
        let unpacked = PsciIdleCandidates::from_idle_states(&mixed).unwrap();
        expect_eq!(unpacked.as_slice().len(), 2);
        expect_eq!(unpacked.as_slice()[0].power_state, 0x4001_0033);
        expect_eq!(unpacked.as_slice()[0].state_index, 3);
        expect_eq!(unpacked.as_slice()[0].candidate_pos, 1);
        expect_eq!(unpacked.as_slice()[0].scope_cpu_mask, 0xe0);
        expect_eq!(unpacked.as_slice()[0].min_effective_sleep.into_nanos(), 4_000);
        expect_true!(unpacked.as_slice()[0].local_timer_stops);
        expect_eq!(unpacked.as_slice()[1].power_state, 0x4000_0003);
        expect_eq!(unpacked.as_slice()[1].state_index, 1);
        expect_eq!(unpacked.as_slice()[1].candidate_pos, 3);
        expect_eq!(unpacked.as_slice()[1].scope_cpu_mask, 0);
        expect_eq!(unpacked.as_slice()[1].min_effective_sleep.into_nanos(), 1_000);
        expect_false!(unpacked.as_slice()[1].local_timer_stops);

        // Slices whose entries are all filtered out (non-`ArmPsci`, out-of-`u32`, or overflowing
        // `min_effective_sleep_ns`) unpack cleanly to an empty chain.
        let overflow_state = IdlePowerState::new(
            1,
            &IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                flags: IdleStateFlags::empty(),
                min_residency_ns: 1_000,
                entry_latency_ns: i64::MAX,
                exit_latency_ns: 1,
                scope_cpu_mask: 0,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0003,
                diagnostic_name: "overflow",
            },
        );
        let filtered_all =
            PsciIdleCandidates::from_idle_states(&[mixed[0], mixed[2], overflow_state]).unwrap();
        expect_true!(filtered_all.is_empty());

        // Slices exceeding `MAX_IDLE_SELECTION_CANDIDATES` are rejected with `INVALID_ARGS`.
        let too_many = [mixed[1], mixed[1], mixed[1], mixed[1], mixed[3]];
        expect_true!(PsciIdleCandidates::from_idle_states(&too_many) == Err(Status::INVALID_ARGS));
    }

    /// Verifies `CpuIdleError::is_denied` distinguishes platform denials from other errors.
    #[test]
    fn cpu_idle_error_is_denied_classification() {
        expect_true!(CpuIdleError::Denied.is_denied());
        expect_false!(CpuIdleError::Canceled.is_denied());
        expect_false!(CpuIdleError::Platform(Status::NOT_SUPPORTED).is_denied());
        expect_false!(CpuIdleError::Platform(Status::ACCESS_DENIED).is_denied());
    }

    /// Verifies `resolve_psci_entry_plan` across 2-tier, 3-tier OSI, PC, and hotplug states.
    #[test]
    fn resolve_psci_entry_plan_table_driven() {
        struct Case {
            name: &'static str,
            cpu_bit: u64,
            candidates: &'static [PsciIdleTarget],
            online_mask: u64,
            idle_mask: u64,
            peer_scope: u64,
            osi_enabled: bool,
            set_suspend_mode_supported: bool,
            expected: Option<PsciEntryPlan>,
        }

        let cases = [
            Case {
                name: "per-CPU primary always requests pos 0 without domain_last_cpu",
                cpu_bit: 1 << 5,
                candidates: &[C2_CPU],
                online_mask: 0xff,
                idle_mask: 0,
                peer_scope: 0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: false }),
            },
            Case {
                name: "OSI non-last core demotes to per-CPU fallback",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 1 << 7, // CPU 6 still active
                peer_scope: 0xe0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: false }),
            },
            Case {
                name: "OSI non-last core with no fallback declines PSCI entry",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER],
                online_mask: 0xff,
                idle_mask: 1 << 7,
                peer_scope: 0xe0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: None,
            },
            Case {
                name: "OSI last online core requests cluster C3",
                cpu_bit: 1 << 6,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xe0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true }),
            },
            Case {
                name: "3-tier OSI cascades C4 -> cluster C3 when other cluster is active",
                cpu_bit: 1 << 6,
                candidates: &[C4_SYSTEM, C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: (1 << 5) | (1 << 7), // CPUs 0..=4 active
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true }),
            },
            Case {
                name: "3-tier OSI enters system C4 when all online peers voted for C4",
                cpu_bit: 1 << 6,
                candidates: &[C4_SYSTEM, C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0xff & !(1 << 6),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true }),
            },
            Case {
                name: "3-tier OSI cascades to per-CPU C2 when cluster sibling is active",
                cpu_bit: 1 << 6,
                candidates: &[C4_SYSTEM, C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0x1f | (1 << 7), // CPU 5 active
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false }),
            },
            Case {
                name: "OSI ignores offline peer cores when checking last-man domain readiness",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0x3f, // CPUs 6 and 7 hot-unplugged
                idle_mask: 0,
                peer_scope: 0xe0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true }),
            },
            Case {
                name: "pure PC (!set_suspend_mode_supported) forwards non-last domain vote",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0,
                peer_scope: 0xe0,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: false }),
            },
            Case {
                name: "pure PC firmware marks domain_last_cpu true on final core",
                cpu_bit: 1 << 6,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xe0,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                expected: Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true }),
            },
            Case {
                name: "failed OSI switch (set_suspend_mode && !osi) skips all domains to C2",
                cpu_bit: 1 << 6,
                candidates: &[C4_SYSTEM, C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0xff & !(1 << 6),
                peer_scope: 0xff,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false }),
            },
            Case {
                name: "failed OSI switch with no per-CPU fallback declines PSCI entry",
                cpu_bit: 1 << 6,
                candidates: &[C4_SYSTEM, C3_CLUSTER],
                online_mask: 0xff,
                idle_mask: 0xff & !(1 << 6),
                peer_scope: 0xff,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                expected: None,
            },
            Case {
                name: "empty online_scope (no domain bits online) is never domain_last_cpu",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0x1f,
                idle_mask: 0xff,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: false }),
            },
            Case {
                name: "pure PC skips domain candidate with empty online_scope",
                cpu_bit: 1 << 5,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0x1f,
                idle_mask: 0xff,
                peer_scope: 0xff,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: false }),
            },
            Case {
                name: "OSI skips foreign domain mask excluding calling CPU",
                cpu_bit: 1 << 0,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0xe0,
                peer_scope: 0xe0,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: false }),
            },
            Case {
                name: "pure PC skips foreign domain mask excluding calling CPU",
                cpu_bit: 1 << 0,
                candidates: &[C3_CLUSTER, C2_CPU],
                online_mask: 0xff,
                idle_mask: 0,
                peer_scope: 0xe0,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                expected: Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: false }),
            },
        ];

        for case in cases {
            let actual = resolve_psci_entry_plan(
                case.candidates,
                PsciEntryEnv {
                    cpu_bit: case.cpu_bit,
                    online_mask: case.online_mask,
                    idle_mask: case.idle_mask,
                    osi_enabled: case.osi_enabled,
                    set_suspend_mode_supported: case.set_suspend_mode_supported,
                },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| case.peer_scope,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
            );
            expect_true!(actual == case.expected, case.name);
        }
    }

    /// Verifies peer scope filtering and multi-tier `effective_voted_scope` powerdown rules.
    #[test]
    fn domain_eligible_idle_mask_and_effective_voted_scope() {
        // Cluster `0xe0` = CPUs 5, 6, 7.
        // Suppose CPU 5 is idle in per-CPU C2 (`voted_scope = 0`) because its timer fires in 3 ms,
        // while CPU 7 voted for cluster C3 (`voted_scope = 0xe0`).
        let mut scopes = [0u64; 8];
        scopes[0] = 0xff; // out-of-cluster CPU with system-wide vote
        scopes[5] = 0; // per-CPU C2 vote
        scopes[7] = 0xe0; // cluster C3 vote

        let idle_mask = (1 << 0) | (1 << 5) | (1 << 7);
        let eligible =
            filter_domain_eligible_idle_mask(idle_mask, C3_CLUSTER.scope_cpu_mask, |i| scopes[i]);
        expect_eq!(eligible, 1 << 7);

        // When CPU 6 arrives with `[C4_SYSTEM, C3_CLUSTER, C2_CPU]`, CPU 5's missing domain vote
        // demotes CPU 6 all the way to `C2_CPU` (`pos = 2`).
        let chain = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        let plan_with_c2_peer = resolve_psci_entry_plan(
            &chain,
            PsciEntryEnv {
                cpu_bit: 1 << 6,
                online_mask: 0xff,
                idle_mask,
                osi_enabled: true,
                set_suspend_mode_supported: true,
            },
            &mut PsciEntryQueries {
                peer_voted_scope: |i| scopes[i],
                is_disabled: |_| false,
                domain_peer_remaining: |_| DurationMono::INFINITE,
            },
        );
        expect_true!(
            plan_with_c2_peer == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );

        // When CPU 5 instead holds a cluster C3 vote (`0xe0`), CPU 6 cascades from C4 to cluster
        // C3 (`pos = 1`): although every other CPU is idle and CPUs 0..=4 voted for C4, CPU 5's
        // narrower cluster vote still blocks C4 while allowing C3.
        scopes[5] = 0xe0;
        scopes[..5].fill(0xff);
        let all_others_idle = 0xff & !(1 << 6);
        let plan_blocked_c4 = resolve_psci_entry_plan(
            &chain,
            PsciEntryEnv {
                cpu_bit: 1 << 6,
                online_mask: 0xff,
                idle_mask: all_others_idle,
                osi_enabled: true,
                set_suspend_mode_supported: true,
            },
            &mut PsciEntryQueries {
                peer_voted_scope: |i| scopes[i],
                is_disabled: |_| false,
                domain_peer_remaining: |_| DurationMono::INFINITE,
            },
        );
        expect_true!(
            plan_blocked_c4 == Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true })
        );

        // Superset vote (`0xff`) satisfies `0xe0`, whereas narrower (`0x60`) blocks `0xe0`, and
        // `required_scope == 0` returns `0`.
        scopes[5] = 0x60;
        expect_eq!(filter_domain_eligible_idle_mask(idle_mask, 0xe0, |i| scopes[i]), 1 << 7);
        scopes[5] = 0xff;
        expect_eq!(
            filter_domain_eligible_idle_mask(idle_mask, 0xe0, |i| scopes[i]),
            (1 << 5) | (1 << 7)
        );
        expect_eq!(filter_domain_eligible_idle_mask(idle_mask, 0, |i| scopes[i]), 0);

        // Verify `effective_voted_scope` across multi-tier powerdown and non-powerdown chains.
        let is_pd = |ps: u32| (ps & (1 << 30)) != 0;
        // OSI powerdown C2 in `[C4(pd), C3(pd), C2(pd)]` keeps C4's vote and state index.
        expect_true!(effective_voted_scope(&chain, 2, true, is_pd, |_| false) == (0xff, 3));
        expect_true!(effective_voted_scope(&chain, 1, true, is_pd, |_| false) == (0xff, 3));
        // OSI non-powerdown C2 in `[C4(pd), C3(retention), C2(standby)]` blocks C4(pd) while
        // preserving C3(retention)'s vote and state index.
        let mixed = [C4_SYSTEM, C3_CLUSTER_RETENTION, C2_STANDBY];
        expect_true!(effective_voted_scope(&mixed, 2, true, is_pd, |_| false) == (0xe0, 2));
        // OSI non-powerdown C2 under `[C3(pd), C2(standby)]` carries no domain vote.
        let pd_cluster_standby_cpu = [C3_CLUSTER, C2_STANDBY];
        expect_true!(
            effective_voted_scope(&pd_cluster_standby_cpu, 1, true, is_pd, |_| false) == (0, 1)
        );
        // PC mode reports only the entered candidate's own scope and state index.
        expect_true!(effective_voted_scope(&chain, 0, false, is_pd, |_| false) == (0xff, 3));
        expect_true!(effective_voted_scope(&chain, 1, false, is_pd, |_| false) == (0xe0, 2));
        expect_true!(effective_voted_scope(&chain, 2, false, is_pd, |_| false) == (0, 1));
    }

    /// Verifies firmware-denial cascade planning and monotonic vote narrowing on `INVALID_ARGS`.
    #[test]
    fn plan_denied_retry_cascade_table_driven() {
        struct Case {
            name: &'static str,
            candidates: &'static [PsciIdleTarget],
            current_pos: usize,
            valid_start: usize,
            result: Result<CpuPoweredDown, Status>,
            idle_mask: u64,
            peer_scope: u64,
            osi_enabled: bool,
            set_suspend_mode_supported: bool,
            expected: Option<DeniedRetryPlan>,
        }

        const CHAIN: [PsciIdleTarget; 3] = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        const MIXED: [PsciIdleTarget; 3] = [C4_SYSTEM, C3_CLUSTER_RETENTION, C2_STANDBY];
        const DOMAIN_ONLY: [PsciIdleTarget; 2] = [C4_SYSTEM, C3_CLUSTER];
        let is_pd = |ps: u32| (ps & (1 << 30)) != 0;

        let cases = [
            Case {
                name: "ACCESS_DENIED on C4 with idle cluster peers retries C3 keeping C4 vote",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true },
                    valid_start: 0,
                    voted_scope: 0xff,
                    voted_state_index: 3,
                }),
            },
            Case {
                name: "ACCESS_DENIED on C4 with busy cluster sibling cascades to C2",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 0,
                    voted_scope: 0xff,
                    voted_state_index: 3,
                }),
            },
            Case {
                name: "INVALID_ARGS on C4 advances valid_start and narrows vote to C3",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::INVALID_ARGS),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true },
                    valid_start: 1,
                    voted_scope: 0xe0,
                    voted_state_index: 2,
                }),
            },
            Case {
                name: "INVALID_ARGS on C4 with busy sibling retries C2 keeping C3 valid_start",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::INVALID_ARGS),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 1,
                    voted_scope: 0xe0,
                    voted_state_index: 2,
                }),
            },
            Case {
                name: "later ACCESS_DENIED on C3 never re-widens past INVALID_ARGS valid_start",
                candidates: &CHAIN,
                current_pos: 1,
                valid_start: 1,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 1,
                    voted_scope: 0xe0,
                    voted_state_index: 2,
                }),
            },
            Case {
                name: "INVALID_ARGS on mixed chain narrows retention vote to C2_STANDBY",
                candidates: &MIXED,
                current_pos: 1,
                valid_start: 0,
                result: Err(Status::INVALID_ARGS),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 2,
                    voted_scope: 0,
                    voted_state_index: 1,
                }),
            },
            Case {
                name: "ACCESS_DENIED on mixed C3_RETENTION keeps C3_RETENTION vote",
                candidates: &MIXED,
                current_pos: 1,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 0,
                    voted_scope: 0xe0,
                    voted_state_index: 2,
                }),
            },
            Case {
                name: "pure PC ACCESS_DENIED on C4 retries C3 voting only C3 scope",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true },
                    valid_start: 0,
                    voted_scope: 0xe0,
                    voted_state_index: 2,
                }),
            },
            Case {
                name: "failed OSI switch ACCESS_DENIED on C4 skips C3 domain to C2",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                expected: Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 0,
                    voted_scope: 0,
                    voted_state_index: 1,
                }),
            },
            Case {
                name: "denial on last candidate stops retrying",
                candidates: &CHAIN,
                current_pos: 2,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: None,
            },
            Case {
                name: "tail with no eligible domain plan stops retrying",
                candidates: &DOMAIN_ONLY,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::ACCESS_DENIED),
                idle_mask: 1 << 7,
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: None,
            },
            Case {
                name: "non-denial error (INTERNAL) stops retrying",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Err(Status::INTERNAL),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: None,
            },
            Case {
                name: "successful suspend stops retrying",
                candidates: &CHAIN,
                current_pos: 0,
                valid_start: 0,
                result: Ok(CpuPoweredDown::Yes),
                idle_mask: (1 << 5) | (1 << 7),
                peer_scope: 0xff,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                expected: None,
            },
        ];

        for case in cases {
            let actual = plan_denied_retry(
                case.candidates,
                PsciRetryCursor { current_pos: case.current_pos, valid_start: case.valid_start },
                case.result,
                PsciEntryEnv {
                    cpu_bit: 1 << 6,
                    online_mask: 0xff,
                    idle_mask: case.idle_mask,
                    osi_enabled: case.osi_enabled,
                    set_suspend_mode_supported: case.set_suspend_mode_supported,
                },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| case.peer_scope,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
                is_pd,
            );
            expect_true!(actual == case.expected, case.name);
        }
    }

    /// Verifies last-core peer-deadline gating cascades without stripping compatible OSI votes.
    #[test]
    fn domain_peer_remaining_gates_last_core_only() {
        let chain = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        let is_pd = |ps: u32| (ps & (1 << 30)) != 0;
        let all_others_idle = 0xff & !(1 << 6);
        let last_core_osi = PsciEntryEnv {
            cpu_bit: 1 << 6,
            online_mask: 0xff,
            idle_mask: all_others_idle,
            osi_enabled: true,
            set_suspend_mode_supported: true,
        };

        // Distant-cluster peer wakes in 1 ms (`0xff -> 1 ms`) while local cluster peers have 20 ms
        // (`0xe0 -> 20 ms`): last core cascades C4 -> C3 (`pos = 1`, `domain_last_cpu = true`)
        // while `effective_voted_scope` still preserves C4 (`0xff`, index 3).
        let c3_plan = resolve_psci_entry_plan(
            &chain,
            last_core_osi,
            &mut PsciEntryQueries {
                peer_voted_scope: |_| 0xff,
                is_disabled: |_| false,
                domain_peer_remaining: |scope| {
                    if scope == 0xff {
                        DurationMono::from_millis(1)
                    } else {
                        DurationMono::from_millis(20)
                    }
                },
            },
        );
        expect_true!(c3_plan == Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true }));
        expect_true!(effective_voted_scope(&chain, 1, true, is_pd, |_| false) == (0xff, 3));

        // Local cluster peer wakes in 1 ms (or overdue `-500` ns): last core cascades to C2
        // (`pos = 2`, `domain_last_cpu = false`), while still publishing its C4 vote (`0xff`, 3)
        // so once the peer wakes and re-enters a long sleep the cluster/system can enter C3/C4.
        for short_peer in
            [DurationMono::from_millis(1), DurationMono::ZERO, DurationMono::from_nanos(-500)]
        {
            let c2_plan = resolve_psci_entry_plan(
                &chain,
                last_core_osi,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| short_peer,
                },
            );
            expect_true!(
                c2_plan == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
            );
        }
        expect_true!(effective_voted_scope(&chain, 2, true, is_pd, |_| false) == (0xff, 3));

        // Exact `min_effective_sleep` boundaries: 3_999_999 ns rejects C3, 4_000_000 ns allows C3,
        // 9_999_999 ns rejects C4, 10_000_000 ns allows C4.
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                last_core_osi,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::from_nanos(3_999_999),
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                last_core_osi,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |scope| {
                        if scope == 0xe0 {
                            DurationMono::from_millis(4)
                        } else {
                            DurationMono::from_nanos(9_999_999)
                        }
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true })
        );
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                last_core_osi,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::from_millis(10),
                },
            ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true })
        );

        // Non-last core in OSI (`CPU 5` still active) does not consult `domain_peer_remaining`.
        let mut called = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                PsciEntryEnv { idle_mask: 0x1f | (1 << 7), ..last_core_osi },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| {
                        called = true;
                        DurationMono::ZERO
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_false!(called);

        // Pure PC mode: early core keeps its C4 firmware vote without consulting peer deadlines,
        // while the final core downgrades to C3 or C2 depending on peer deadlines.
        let pc_early = PsciEntryEnv {
            cpu_bit: 1 << 6,
            online_mask: 0xff,
            idle_mask: 1 << 7,
            osi_enabled: false,
            set_suspend_mode_supported: false,
        };
        let mut pc_early_called = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                pc_early,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| {
                        pc_early_called = true;
                        DurationMono::ZERO
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: false })
        );
        expect_false!(pc_early_called);

        let pc_last = PsciEntryEnv { idle_mask: all_others_idle, ..pc_early };
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                pc_last,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::from_millis(1),
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );

        // Pure PC last core with short system peer (`0xff -> 1 ms`) and long cluster peers
        // (`0xe0 -> 20 ms`): rejects C4 directly from `target`'s `pc_allowed` check (without
        // querying `0xe0` during C4 evaluation or double-loading C4's 7 peers) and selects C3
        // (`pos = 1`, `domain_last_cpu = true`, loading C3's 2 peers once = 9 total loads).
        let mut pc_scope_loads = 0usize;
        let mut pc_deadline_queries = 0usize;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                pc_last,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| {
                        pc_scope_loads += 1;
                        0xff
                    },
                    is_disabled: |_| false,
                    domain_peer_remaining: |scope| {
                        pc_deadline_queries += 1;
                        if scope == 0xff {
                            DurationMono::from_millis(1)
                        } else {
                            DurationMono::from_millis(20)
                        }
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true })
        );
        expect_eq!(pc_scope_loads, 9);
        expect_eq!(pc_deadline_queries, 2);

        // Pure PC composite request `[C4, C3, C2]` when CPU 6 is last core of cluster `0xe0`
        // (while CPUs 0..=4 remain active): firmware would enter cluster C3 immediately, so a
        // 1 ms cluster peer deadline must cascade past both C4 and C3 to C2 (`pos = 2`), while a
        // 20 ms cluster peer deadline preserves the C4 composite vote (`pos = 0`).
        let pc_cluster_last = PsciEntryEnv { idle_mask: (1 << 5) | (1 << 7), ..pc_early };
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                pc_cluster_last,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |scope| {
                        if scope == 0xe0 {
                            DurationMono::from_millis(1)
                        } else {
                            DurationMono::INFINITE
                        }
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                pc_cluster_last,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| false,
                    domain_peer_remaining: |scope| {
                        if scope == 0xe0 {
                            DurationMono::from_millis(20)
                        } else {
                            DurationMono::INFINITE
                        }
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: false })
        );
    }

    /// Verifies `DisabledPsciStates` storage and filtering across planning, votes, and retries.
    #[test]
    fn disabled_psci_states_tracking_and_filtering() {
        // Under OSI, domain `INVALID_ARGS` can reflect a transient incompatible-peer race, so
        // only per-CPU targets or platform-coordinated calls are permanently disabled.
        expect_false!(should_disable_on_invalid_args(true, C4_SYSTEM));
        expect_false!(should_disable_on_invalid_args(true, C3_CLUSTER));
        expect_true!(should_disable_on_invalid_args(true, C2_CPU));
        expect_true!(should_disable_on_invalid_args(false, C4_SYSTEM));
        expect_true!(should_disable_on_invalid_args(false, C3_CLUSTER));
        expect_true!(should_disable_on_invalid_args(false, C2_CPU));

        let disabled = DisabledPsciStates::new();
        expect_false!(disabled.contains(0));
        expect_false!(disabled.contains(C4_SYSTEM.power_state));

        // `power_state == 0` is stored distinctly from empty slots and deduplicated on re-insert.
        expect_true!(disabled.insert(0));
        expect_true!(disabled.contains(0));
        expect_false!(disabled.insert(0));

        // Cover the `u32::MAX` upper boundary (bit 31 set, distinct from `OCCUPIED_BIT`),
        // non-tail deduplication while free slots remain, and partial-table lookup misses
        // (`take_while` early stop).
        expect_true!(disabled.insert(u32::MAX));
        expect_true!(disabled.contains(u32::MAX));
        expect_false!(disabled.insert(u32::MAX));
        expect_false!(disabled.insert(0));
        expect_false!(disabled.contains(0x4000_ffff));

        // Fill the remaining slots up to `MAX_DISABLED_PSCI_STATES` and verify overflow returns
        // `false` cleanly without corrupting any existing entry.
        for i in 2..MAX_DISABLED_PSCI_STATES {
            let id = 0x4000_0000 | (i as u32);
            expect_true!(disabled.insert(id));
            expect_true!(disabled.contains(id));
            expect_false!(disabled.insert(id));
        }
        expect_false!(disabled.insert(0x4000_ffff));
        expect_false!(disabled.contains(0x4000_ffff));
        expect_true!(disabled.contains(0));
        expect_true!(disabled.contains(u32::MAX));
        for i in 2..MAX_DISABLED_PSCI_STATES {
            expect_true!(disabled.contains(0x4000_0000 | (i as u32)));
        }

        let is_pd = |ps: u32| (ps & (1 << 30)) != 0;

        // Filtering skips disabled states while preserving original `candidate_pos` indices and
        // never advertising votes for disabled deeper candidates.
        let chain = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        let all_others_idle = 0xff & !(1 << 6);
        let env = PsciEntryEnv {
            cpu_bit: 1 << 6,
            online_mask: 0xff,
            idle_mask: all_others_idle,
            osi_enabled: true,
            set_suspend_mode_supported: true,
        };

        let skip_c4 = |ps: u32| ps == C4_SYSTEM.power_state;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                env,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: skip_c4,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
            ) == Some(PsciEntryPlan { candidate_pos: 1, domain_last_cpu: true })
        );
        expect_true!(effective_voted_scope(&chain, 2, true, is_pd, skip_c4) == (0xe0, 2));

        let skip_c4_and_c3 = |ps: u32| ps == C4_SYSTEM.power_state || ps == C3_CLUSTER.power_state;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                env,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: skip_c4_and_c3,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_true!(effective_voted_scope(&chain, 2, true, is_pd, skip_c4_and_c3) == (0, 1));

        // All candidates disabled returns `None`.
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                env,
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0xff,
                    is_disabled: |_| true,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
            )
            .is_none()
        );

        // Retry after C4 `ACCESS_DENIED` with C3 already disabled skips directly to C2 (`pos = 2`).
        let retry = plan_denied_retry(
            &chain,
            PsciRetryCursor { current_pos: 0, valid_start: 0 },
            Err(Status::ACCESS_DENIED),
            PsciEntryEnv {
                cpu_bit: 1 << 6,
                online_mask: 0xff,
                idle_mask: (1 << 5) | (1 << 7),
                osi_enabled: true,
                set_suspend_mode_supported: true,
            },
            &mut PsciEntryQueries {
                peer_voted_scope: |_| 0xff,
                is_disabled: |ps| ps == C3_CLUSTER.power_state,
                domain_peer_remaining: |_| DurationMono::INFINITE,
            },
            is_pd,
        );
        expect_true!(
            retry
                == Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 0,
                    voted_scope: 0xff,
                    voted_state_index: 3,
                })
        );

        // Retry after C4 `INVALID_ARGS` with C3 already disabled advances `valid_start` past C4
        // and skips disabled C3 in `effective_voted_scope`, advertising only C2 `(0, 1)`.
        let retry_invalid_args = plan_denied_retry(
            &chain,
            PsciRetryCursor { current_pos: 0, valid_start: 0 },
            Err(Status::INVALID_ARGS),
            PsciEntryEnv {
                cpu_bit: 1 << 6,
                online_mask: 0xff,
                idle_mask: (1 << 5) | (1 << 7),
                osi_enabled: true,
                set_suspend_mode_supported: true,
            },
            &mut PsciEntryQueries {
                peer_voted_scope: |_| 0xff,
                is_disabled: skip_c4_and_c3,
                domain_peer_remaining: |_| DurationMono::INFINITE,
            },
            is_pd,
        );
        expect_true!(
            retry_invalid_args
                == Some(DeniedRetryPlan {
                    plan: PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false },
                    valid_start: 1,
                    voted_scope: 0,
                    voted_state_index: 1,
                })
        );
    }

    /// Verifies `resolve_psci_entry_plan` skips redundant peer-scope and peer-deadline queries.
    #[test]
    fn resolve_psci_entry_plan_skips_redundant_peer_scope_loads() {
        let chain = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        let last_core_osi = PsciEntryEnv {
            cpu_bit: 1 << 6,
            online_mask: 0xff,
            idle_mask: 0xff & !(1 << 6),
            osi_enabled: true,
            set_suspend_mode_supported: true,
        };

        // Non-last core in OSI (`CPU 5` still active) performs zero peer-scope loads and zero
        // peer-deadline queries.
        let mut non_last_scope_loads = 0usize;
        let mut non_last_deadline_called = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                PsciEntryEnv { idle_mask: 0x1f | (1 << 7), ..last_core_osi },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| {
                        non_last_scope_loads += 1;
                        0xff
                    },
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| {
                        non_last_deadline_called = true;
                        DurationMono::ZERO
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_eq!(non_last_scope_loads, 0);
        expect_false!(non_last_deadline_called);

        // With `!osi_enabled && set_suspend_mode_supported`, domain candidates skip both
        // peer-scope loads and peer-deadline queries entirely.
        let mut clamped_scope_loads = 0usize;
        let mut clamped_deadline_called = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                PsciEntryEnv { osi_enabled: false, ..last_core_osi },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| {
                        clamped_scope_loads += 1;
                        0xff
                    },
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| {
                        clamped_deadline_called = true;
                        DurationMono::INFINITE
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 2, domain_last_cpu: false })
        );
        expect_eq!(clamped_scope_loads, 0);
        expect_false!(clamped_deadline_called);

        // Even when `env.idle_mask` includes `env.cpu_bit`, `resolve_psci_entry_plan` never loads
        // the calling CPU's own `PSCI_IDLE_VOTED_SCOPES` slot.
        let mut self_slot_loaded = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                PsciEntryEnv { idle_mask: 0xff, ..last_core_osi },
                &mut PsciEntryQueries {
                    peer_voted_scope: |peer| {
                        if peer == 6 {
                            self_slot_loaded = true;
                        }
                        0xff
                    },
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| DurationMono::INFINITE,
                },
            ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true })
        );
        expect_false!(self_slot_loaded);

        // When all domain peers are offline (`other_online == 0`), `resolve_psci_entry_plan`
        // allows domain entry without invoking `domain_peer_remaining` in both OSI and pure PC.
        for (osi_enabled, set_suspend_mode_supported) in [(true, true), (false, false)] {
            let mut offline_peers_deadline_called = false;
            expect_true!(
                resolve_psci_entry_plan(
                    &[C3_CLUSTER, C2_CPU],
                    PsciEntryEnv {
                        cpu_bit: 1 << 5,
                        online_mask: 0x3f, // CPUs 6 and 7 offline
                        idle_mask: 0,
                        osi_enabled,
                        set_suspend_mode_supported,
                    },
                    &mut PsciEntryQueries {
                        peer_voted_scope: |_| 0,
                        is_disabled: |_| false,
                        domain_peer_remaining: |_| {
                            offline_peers_deadline_called = true;
                            DurationMono::ZERO
                        },
                    },
                ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: true })
            );
            expect_false!(offline_peers_deadline_called);
        }

        // Pure PC composite request `[C4, C3, C2]` when cluster peers (6, 7) are offline while
        // other-cluster peers (0..=4) are active: narrower cluster C3 has `other_online == 0`, so
        // it short-circuits without consulting `domain_peer_remaining`.
        let mut pc_offline_narrower_called = false;
        expect_true!(
            resolve_psci_entry_plan(
                &chain,
                PsciEntryEnv {
                    cpu_bit: 1 << 5,
                    online_mask: 0x3f, // CPUs 6 and 7 offline; CPUs 0..=4 online & active
                    idle_mask: 0,
                    osi_enabled: false,
                    set_suspend_mode_supported: false,
                },
                &mut PsciEntryQueries {
                    peer_voted_scope: |_| 0,
                    is_disabled: |_| false,
                    domain_peer_remaining: |_| {
                        pc_offline_narrower_called = true;
                        DurationMono::ZERO
                    },
                },
            ) == Some(PsciEntryPlan { candidate_pos: 0, domain_last_cpu: false })
        );
        expect_false!(pc_offline_narrower_called);
    }

    /// Verifies `PSCI_IDLE_CPU_MASK` cache-line isolation in `.data.cpu_align_exclusive`.
    #[test]
    fn psci_idle_cpu_mask_is_cpu_align_exclusive() {
        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(PSCI_IDLE_CPU_MASK.get())));
    }

    /// Verifies `PreparedPsciIdle::local_timer_stops_for_mode` across OSI, PC, and disabled states.
    #[test]
    fn prepared_psci_idle_local_timer_stops_respects_mode_clamp() {
        struct Case<'a> {
            name: &'static str,
            candidates: &'a [PsciIdleTarget],
            osi_enabled: bool,
            set_suspend_mode_supported: bool,
            disabled_power_state: Option<u32>,
            expected: bool,
        }

        let mixed_3tier = [C4_SYSTEM, C3_CLUSTER_RETENTION, C2_STANDBY];
        let clamped_with_c2 = [C4_SYSTEM, C3_CLUSTER, C2_CPU];
        let domain_only = [C4_SYSTEM, C3_CLUSTER];
        let c2_cpu_only = [C2_CPU];
        let c2_standby_only = [C2_STANDBY];
        let retention_and_standby = [C3_CLUSTER_RETENTION, C2_STANDBY];

        let cases = [
            Case {
                name: "OSI counts timer-stopping domain candidate",
                candidates: &mixed_3tier,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: true,
            },
            Case {
                name: "pure PC counts timer-stopping domain candidate",
                candidates: &mixed_3tier,
                osi_enabled: false,
                set_suspend_mode_supported: false,
                disabled_power_state: None,
                expected: true,
            },
            Case {
                name: "disabled timer-stopping domain candidate does not require wakeup support",
                candidates: &mixed_3tier,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                disabled_power_state: Some(C4_SYSTEM.power_state),
                expected: false,
            },
            Case {
                name: "SET_SUSPEND_MODE without OSI clamps domain candidates",
                candidates: &mixed_3tier,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: false,
            },
            Case {
                name: "SET_SUSPEND_MODE without OSI still counts per-CPU timer-stopping state",
                candidates: &clamped_with_c2,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: true,
            },
            Case {
                name: "OSI with disabled C4 still counts remaining timer-stopping candidates",
                candidates: &clamped_with_c2,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                disabled_power_state: Some(C4_SYSTEM.power_state),
                expected: true,
            },
            Case {
                name: "SET_SUSPEND_MODE without OSI ignores domains when per-CPU state is disabled",
                candidates: &clamped_with_c2,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                disabled_power_state: Some(C2_CPU.power_state),
                expected: false,
            },
            Case {
                name: "SET_SUSPEND_MODE without OSI clamps domain-only chain",
                candidates: &domain_only,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: false,
            },
            Case {
                name: "per-CPU timer-stopping candidate is never clamped",
                candidates: &c2_cpu_only,
                osi_enabled: false,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: true,
            },
            Case {
                name: "non-timer-stopping per-CPU standby returns false",
                candidates: &c2_standby_only,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: false,
            },
            Case {
                name: "non-timer-stopping retention domain plus standby returns false",
                candidates: &retention_and_standby,
                osi_enabled: true,
                set_suspend_mode_supported: true,
                disabled_power_state: None,
                expected: false,
            },
        ];

        for case in cases {
            let actual = PreparedPsciIdle::local_timer_stops_for_mode(
                case.candidates,
                case.osi_enabled,
                case.set_suspend_mode_supported,
                |ps| Some(ps) == case.disabled_power_state,
            );
            expect_eq!(actual, case.expected, case.name);
        }
    }

    /// Verifies OSI domain `StateType` coverage closes the mixed-flag check-to-SMC ABA window.
    #[test]
    fn osi_domain_timer_stop_coverage_closes_mixed_flag_aba() {
        let is_pd = |ps: u32| (ps & (1 << 30)) != 0;
        let mk = |idx, iface, arg: u64, scope, flags| {
            IdlePowerState::new(
                idx,
                &IdlePowerStateConfig {
                    power_model: IdlePowerModel::PowerGated { residual_power_nw: 100 },
                    flags,
                    min_residency_ns: 1_000,
                    entry_latency_ns: 100,
                    exit_latency_ns: 100,
                    scope_cpu_mask: scope,
                    control_interface: iface,
                    control_argument: arg,
                    diagnostic_name: "test-osi",
                },
            )
        };

        let c2_standby_state = mk(
            1,
            ControlInterface::ArmPsci,
            u64::from(C2_STANDBY.power_state),
            0,
            IdleStateFlags::empty(),
        );
        let c2_cpu_no_ts = mk(
            2,
            ControlInterface::ArmPsci,
            u64::from(C2_CPU.power_state),
            0,
            IdleStateFlags::empty(),
        );
        let c2_cpu_ts = mk(
            2,
            ControlInterface::ArmPsci,
            u64::from(C2_CPU.power_state),
            0,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        let c3_ret_ts = mk(
            3,
            ControlInterface::ArmPsci,
            u64::from(C3_CLUSTER_RETENTION.power_state),
            C3_CLUSTER_RETENTION.scope_cpu_mask,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        let c3_pd_ts = mk(
            4,
            ControlInterface::ArmPsci,
            u64::from(C3_CLUSTER.power_state),
            C3_CLUSTER.scope_cpu_mask,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );

        // Empty, non-domain, single-CPU-scoped, non-timer-stopping domain, out-of-scope,
        // out-of-range CPU, non-ArmPsci, oversized arg, and disabled domain states yield `0`.
        let non_psci_domain = mk(
            5,
            ControlInterface::ArmWfi,
            u64::from(C3_CLUSTER.power_state),
            C3_CLUSTER.scope_cpu_mask,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        let wide_arg_domain = mk(
            6,
            ControlInterface::ArmPsci,
            u64::from(u32::MAX) + 1,
            C3_CLUSTER.scope_cpu_mask,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        let c3_pd_no_ts = mk(
            7,
            ControlInterface::ArmPsci,
            u64::from(C3_CLUSTER.power_state),
            C3_CLUSTER.scope_cpu_mask,
            IdleStateFlags::empty(),
        );
        let c3_ret_no_ts = mk(
            8,
            ControlInterface::ArmPsci,
            u64::from(C3_CLUSTER_RETENTION.power_state),
            C3_CLUSTER_RETENTION.scope_cpu_mask,
            IdleStateFlags::empty(),
        );
        let single_cpu_scope_ts = mk(
            9,
            ControlInterface::ArmPsci,
            u64::from(C2_CPU.power_state),
            1 << 6,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        expect_eq!(compute_osi_domain_timer_stop_types(6, &[], is_pd, |_| false), 0);
        expect_eq!(compute_osi_domain_timer_stop_types(64, &[c3_pd_ts], is_pd, |_| false), 0);
        expect_eq!(
            compute_osi_domain_timer_stop_types(
                6,
                &[
                    c2_standby_state,
                    c2_cpu_ts,
                    c3_pd_no_ts,
                    c3_ret_no_ts,
                    single_cpu_scope_ts,
                    non_psci_domain,
                    wide_arg_domain,
                ],
                is_pd,
                |_| false
            ),
            0
        );
        expect_eq!(
            compute_osi_domain_timer_stop_types(0, &[c2_cpu_no_ts, c3_pd_ts], is_pd, |_| false),
            0
        );
        expect_eq!(
            compute_osi_domain_timer_stop_types(6, &[c2_cpu_no_ts, c3_pd_ts], is_pd, |ps| {
                ps == C3_CLUSTER.power_state
            }),
            0
        );

        // Power-down `LOCAL_TIMER_STOPS` domain sets only `OSI_TIMER_STOP_POWERDOWN_BIT`,
        // retention `LOCAL_TIMER_STOPS` domain sets only `OSI_TIMER_STOP_RETENTION_BIT`, and both
        // together set both bits.
        expect_eq!(
            compute_osi_domain_timer_stop_types(6, &[c2_standby_state, c3_pd_ts], is_pd, |_| {
                false
            }),
            OSI_TIMER_STOP_POWERDOWN_BIT
        );
        expect_eq!(
            compute_osi_domain_timer_stop_types(6, &[c2_standby_state, c3_ret_ts], is_pd, |_| {
                false
            }),
            OSI_TIMER_STOP_RETENTION_BIT
        );
        expect_eq!(
            compute_osi_domain_timer_stop_types(6, &[c3_ret_ts, c3_pd_ts], is_pd, |_| false),
            OSI_TIMER_STOP_RETENTION_BIT | OSI_TIMER_STOP_POWERDOWN_BIT
        );

        // Already-`true` `local_timer_stops` targets are never demoted back to `false` under any
        // `osi_timer_stop_types` mask (monotonicity).
        let c2_standby_ts = mk(
            1,
            ControlInterface::ArmPsci,
            u64::from(C2_STANDBY.power_state),
            0,
            IdleStateFlags::LOCAL_TIMER_STOPS,
        );
        let mut preserve_ts =
            unwrap_ok!(PsciIdleCandidates::from_idle_states(&[c2_cpu_ts, c2_standby_ts]));
        preserve_ts.apply_osi_domain_timer_stop_coverage(OSI_TIMER_STOP_POWERDOWN_BIT, is_pd);
        expect_true!(preserve_ts.as_slice()[0].local_timer_stops);
        expect_true!(preserve_ts.as_slice()[1].local_timer_stops);
        preserve_ts.apply_osi_domain_timer_stop_coverage(0, is_pd);
        expect_true!(preserve_ts.as_slice()[0].local_timer_stops);
        expect_true!(preserve_ts.as_slice()[1].local_timer_stops);

        // Verify `PreparedPsciIdle::finalize_candidates` composes `osi_enabled`,
        // `wakeup_timer_active`, OSI promotion, and `local_timer_stops_for_mode` in order.
        struct FinalizeCase {
            name: &'static str,
            osi_enabled: bool,
            set_suspend_mode_supported: bool,
            wakeup_timer_active: bool,
            osi_timer_stop_types: u8,
            disabled_power_state: Option<u32>,
            expected_c0_ts: bool,
            expected_c1_ts: bool,
            expected_prepared_ts: bool,
        }

        let finalize_cases = [
            FinalizeCase {
                name: "OSI + active wakeup timer promotes powerdown C2 and sets prepared flag",
                osi_enabled: true,
                set_suspend_mode_supported: true,
                wakeup_timer_active: true,
                osi_timer_stop_types: OSI_TIMER_STOP_POWERDOWN_BIT,
                disabled_power_state: None,
                expected_c0_ts: true,
                expected_c1_ts: false,
                expected_prepared_ts: true,
            },
            FinalizeCase {
                name: "OSI + active wakeup timer with retention domain promotes both states",
                osi_enabled: true,
                set_suspend_mode_supported: true,
                wakeup_timer_active: true,
                osi_timer_stop_types: OSI_TIMER_STOP_RETENTION_BIT,
                disabled_power_state: None,
                expected_c0_ts: true,
                expected_c1_ts: true,
                expected_prepared_ts: true,
            },
            FinalizeCase {
                name: "OSI + inactive wakeup timer skips promotion and keeps prepared flag false",
                osi_enabled: true,
                set_suspend_mode_supported: true,
                wakeup_timer_active: false,
                osi_timer_stop_types: OSI_TIMER_STOP_POWERDOWN_BIT,
                disabled_power_state: None,
                expected_c0_ts: false,
                expected_c1_ts: false,
                expected_prepared_ts: false,
            },
            FinalizeCase {
                name: "non-OSI skips promotion even with active wakeup timer",
                osi_enabled: false,
                set_suspend_mode_supported: false,
                wakeup_timer_active: true,
                osi_timer_stop_types: OSI_TIMER_STOP_POWERDOWN_BIT | OSI_TIMER_STOP_RETENTION_BIT,
                disabled_power_state: None,
                expected_c0_ts: false,
                expected_c1_ts: false,
                expected_prepared_ts: false,
            },
            FinalizeCase {
                name: "osi_timer_stop_types == 0 promotes neither candidate",
                osi_enabled: true,
                set_suspend_mode_supported: true,
                wakeup_timer_active: true,
                osi_timer_stop_types: 0,
                disabled_power_state: None,
                expected_c0_ts: false,
                expected_c1_ts: false,
                expected_prepared_ts: false,
            },
            FinalizeCase {
                name: "disabled promoted candidate does not set prepared flag",
                osi_enabled: true,
                set_suspend_mode_supported: true,
                wakeup_timer_active: true,
                osi_timer_stop_types: OSI_TIMER_STOP_POWERDOWN_BIT,
                disabled_power_state: Some(C2_CPU.power_state),
                expected_c0_ts: true,
                expected_c1_ts: false,
                expected_prepared_ts: false,
            },
        ];

        for case in finalize_cases {
            let mut candidates =
                unwrap_ok!(PsciIdleCandidates::from_idle_states(&[c2_cpu_no_ts, c2_standby_state]));
            let prepared_ts = PreparedPsciIdle::finalize_candidates(
                &mut candidates,
                case.osi_enabled,
                case.set_suspend_mode_supported,
                case.wakeup_timer_active,
                case.osi_timer_stop_types,
                is_pd,
                |ps| Some(ps) == case.disabled_power_state,
            );
            expect_eq!(candidates.as_slice()[0].local_timer_stops, case.expected_c0_ts, case.name);
            expect_eq!(candidates.as_slice()[1].local_timer_stops, case.expected_c1_ts, case.name);
            expect_eq!(prepared_ts, case.expected_prepared_ts, case.name);
        }
    }

    /// Verifies `platform_on_idle_states_updated` populates and clears OSI timer-stop masks.
    #[test]
    fn platform_on_idle_states_updated_tracks_and_clears_osi_timer_stop_types() {
        let _irqd = InterruptDisableGuard::new();
        let cpu = arch_curr_cpu_num();
        let cpu_idx = cpu as usize;
        let orig = PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire);
        let _restore = zr::defer(|| {
            PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().store(orig, Ordering::Release);
        });

        // Out-of-range CPU numbers are ignored without touching valid slots.
        PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx]
            .get()
            .store(OSI_TIMER_STOP_POWERDOWN_BIT, Ordering::Release);
        platform_on_idle_states_updated(SMP_MAX_CPUS as cpu_num_t, &[]);
        expect_eq!(
            PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire),
            OSI_TIMER_STOP_POWERDOWN_BIT
        );

        let peer_cpu = (cpu + 1) % (SMP_MAX_CPUS as u32);
        let domain_mask = (1u64 << cpu) | (1u64 << peer_cpu);
        // Set both bit 16 (original PSCI format) and bit 30 (extended format) with synthetic
        // non-colliding IDs so `pd_ps` classifies as power-down under either firmware format while
        // `ret_ps` clears both. Derive expected bits via `platform_is_idle_state_supported` so
        // boards without PSCI CPU suspend stay accurate.
        let pd_ps: u64 = (1u64 << 16) | (1u64 << 30) | 0x0000_00ff;
        let ret_ps: u64 = 0x0000_00fe;
        let mk_domain = |index: u8, ps: u64| {
            IdlePowerState::new(
                index,
                &IdlePowerStateConfig {
                    power_model: IdlePowerModel::PowerGated { residual_power_nw: 1_000 },
                    flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                    min_residency_ns: 1_000,
                    entry_latency_ns: 100,
                    exit_latency_ns: 100,
                    scope_cpu_mask: domain_mask,
                    control_interface: ControlInterface::ArmPsci,
                    control_argument: ps,
                    diagnostic_name: "test-osi-updated",
                },
            )
        };
        let pd_domain = mk_domain(1, pd_ps);
        let ret_domain = mk_domain(2, ret_ps);
        let expected_pd = if platform_is_idle_state_supported(ControlInterface::ArmPsci, pd_ps) {
            OSI_TIMER_STOP_POWERDOWN_BIT
        } else {
            0
        };
        let expected_ret = if platform_is_idle_state_supported(ControlInterface::ArmPsci, ret_ps) {
            OSI_TIMER_STOP_RETENTION_BIT
        } else {
            0
        };

        platform_on_idle_states_updated(cpu, &[pd_domain]);
        expect_eq!(
            PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire),
            expected_pd
        );

        platform_on_idle_states_updated(cpu, &[ret_domain]);
        expect_eq!(
            PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire),
            expected_ret
        );

        platform_on_idle_states_updated(cpu, &[pd_domain, ret_domain]);
        expect_eq!(
            PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire),
            expected_pd | expected_ret
        );

        platform_on_idle_states_updated(cpu, &[]);
        expect_eq!(PSCI_OSI_DOMAIN_TIMER_STOP_TYPES[cpu_idx].get().load(Ordering::Acquire), 0);
    }

    /// Verifies `PsciIdleHwState` LIFO timer/GIC sequencing across transitions, errors, and drop.
    #[test]
    fn psci_idle_hw_state_lifo_transitions_and_rollback() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum HwOp {
            SuspendTimer,
            RestoreTimer,
            SaveCntkctl,
            RestoreCntkctl,
            RearmLocalTimer,
            RearmLocalTimerWaking,
            SuspendInts,
            ResumeInts,
        }

        struct FakeHwLog {
            ops: [HwOp; 16],
            len: usize,
            fail_suspend_timer: bool,
            fail_suspend_ints: bool,
        }

        impl FakeHwLog {
            fn new() -> Self {
                Self {
                    ops: [HwOp::SaveCntkctl; 16],
                    len: 0,
                    fail_suspend_timer: false,
                    fail_suspend_ints: false,
                }
            }

            fn push(&mut self, op: HwOp) {
                self.ops[self.len] = op;
                self.len += 1;
            }

            fn take_matches(&mut self, expected: &[HwOp]) -> bool {
                let len = self.len;
                self.len = 0;
                &self.ops[..len] == expected
            }
        }

        impl PsciIdleHwOps for &mut FakeHwLog {
            fn is_powerdown(&self, power_state: u32) -> bool {
                (power_state & 1) != 0
            }

            unsafe fn suspend_timer(&mut self) -> Result<(), Status> {
                self.push(HwOp::SuspendTimer);
                if self.fail_suspend_timer { Err(Status::NOT_SUPPORTED) } else { Ok(()) }
            }

            unsafe fn restore_timer(&mut self) -> Result<(), Status> {
                self.push(HwOp::RestoreTimer);
                Ok(())
            }

            fn save_cntkctl(&mut self) {
                self.push(HwOp::SaveCntkctl);
            }

            fn restore_cntkctl(&mut self) {
                self.push(HwOp::RestoreCntkctl);
            }

            unsafe fn rearm_local_timer(&mut self) {
                self.push(HwOp::RearmLocalTimer);
            }

            unsafe fn rearm_local_timer_waking(&mut self) {
                self.push(HwOp::RearmLocalTimerWaking);
            }

            unsafe fn suspend_ints(&mut self) -> Result<(), Status> {
                self.push(HwOp::SuspendInts);
                if self.fail_suspend_ints { Err(Status::NOT_SUPPORTED) } else { Ok(()) }
            }

            unsafe fn resume_ints(&mut self) -> Result<(), Status> {
                self.push(HwOp::ResumeInts);
                Ok(())
            }
        }

        let mk_target = |powerdown: bool, local_timer_stops: bool| PsciIdleTarget {
            power_state: u32::from(powerdown),
            scope_cpu_mask: 0,
            state_index: 1,
            candidate_pos: 0,
            min_effective_sleep: DurationMono::from_micros(100),
            local_timer_stops,
        };
        let pd_ts = mk_target(true, true);
        let pd_no_ts = mk_target(true, false);
        let ret_ts = mk_target(false, true);
        let ret_no_ts = mk_target(false, false);

        // 1. Retention non-timer-stopping is a no-op across sync and restore when `Keep`, and
        //    suppresses/restores once when `Suppress`.
        let mut log = FakeHwLog::new();
        {
            let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
            // SAFETY: Fake ops have no hardware side effects.
            expect_true!(unsafe { hw.sync(ret_no_ts) } == Ok(()));
            expect_false!(hw.ints_suspended());
            // SAFETY: Fake ops have no hardware side effects.
            unsafe { hw.restore(CpuPoweredDown::No) };
        }
        expect_true!(log.take_matches(&[]), "ret_no_ts Keep sync+restore");
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(ret_no_ts) } == Ok(()));
                // Second sync is idempotent (no duplicate suppression write).
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(ret_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[HwOp::RearmLocalTimerWaking, HwOp::RearmLocalTimer]),
                "ret_no_ts Suppress sync+restore"
            );
        }

        // 2. Power-down + timer-stopping: `suspend_timer` saves `CNTKCTL_EL1` (no separate
        //    `SaveCntkctl`), skips `RearmLocalTimerWaking` on entry even under `Suppress`,
        //    second `sync` is idempotent, and both `Yes` and `No` restores run strict LIFO
        //    `ResumeInts -> RestoreTimer -> RearmLocalTimer` once.
        for defer in [PlatformDeferrableTimers::Keep, PlatformDeferrableTimers::Suppress] {
            for powered_down in [CpuPoweredDown::Yes, CpuPoweredDown::No] {
                let mut log = FakeHwLog::new();
                {
                    let mut hw = PsciIdleHwState::with_ops(&mut log, defer);
                    // SAFETY: Fake ops have no hardware side effects.
                    expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                    expect_true!(hw.ints_suspended());
                    // SAFETY: Fake ops have no hardware side effects.
                    expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                    // SAFETY: Fake ops have no hardware side effects.
                    unsafe { hw.restore(powered_down) };
                }
                expect_true!(
                    log.take_matches(&[
                        HwOp::SuspendTimer,
                        HwOp::SuspendInts,
                        HwOp::ResumeInts,
                        HwOp::RestoreTimer,
                        HwOp::RearmLocalTimer,
                    ]),
                    "pd_ts sync+idempotent+restore"
                );
            }
        }

        // 3. Power-down without timer-stopping: under `Keep`, restores `CNTKCTL_EL1` and rearms
        //    the comparator only when `CpuPoweredDown::Yes`; under `Suppress`, suppresses on entry
        //    and rearms once on both `Yes` and `No`.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                expect_true!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::Yes) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreCntkctl,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts Keep powered down"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[HwOp::SaveCntkctl, HwOp::SuspendInts, HwOp::ResumeInts]),
                "pd_no_ts Keep warm return"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::Yes) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreCntkctl,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts Suppress powered down"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts Suppress warm return"
            );
        }

        // 4. Retention + timer-stopping suspends and restores the local timer without touching
        //    GIC suspend state.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(ret_ts) } == Ok(()));
                expect_false!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[HwOp::SuspendTimer, HwOp::RestoreTimer, HwOp::RearmLocalTimer]),
                "ret_ts sync+restore"
            );
        }

        // 5. Denied-retry cascade `(pd_ts) -> (pd_no_ts)` toggles timer in strict LIFO order
        //    outside GIC suspend and skips redundant `SaveCntkctl`. Under `Keep`, it rearms the
        //    full comparator once; under `Suppress`, it rearms waking-only mid-idle and restores
        //    the full comparator once on exit (`No` and `Yes`).
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                expect_true!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                ]),
                "pd_ts -> pd_no_ts Keep LIFO cascade"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                expect_true!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::No) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_ts -> pd_no_ts Suppress LIFO cascade"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::Yes) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreCntkctl,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_ts -> pd_no_ts Suppress LIFO cascade powered down"
            );
        }

        // 6. Promotion transition `(pd_no_ts) -> (pd_ts)` resumes GIC before suspending the local
        //    timer and re-suspends GIC afterward. Under `Suppress`, successful promotion clears
        //    comparator-suppression state without a premature `RearmLocalTimer`, while failed
        //    `suspend_timer` rolls back the earlier comparator suppression on `Drop`.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                expect_true!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::Yes) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts -> pd_ts LIFO promotion"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                expect_true!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                unsafe { hw.restore(CpuPoweredDown::Yes) };
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts -> pd_ts Suppress LIFO promotion"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
                hw.ops.fail_suspend_timer = true;
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Err(Status::NOT_SUPPORTED));
                expect_false!(hw.ints_suspended());
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::SuspendTimer,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_no_ts -> pd_ts Suppress failed suspend_timer rollback"
            );
        }

        // 7. Cascade `(pd_ts) -> (ret_ts) -> (ret_no_ts)` under `Suppress` keeps the timer
        //    suspended across the first step, restores it with waking-only comparator on the
        //    second step, and restores the full comparator once on `Drop`.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(ret_ts) } == Ok(()));
                expect_false!(hw.ints_suspended());
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(ret_no_ts) } == Ok(()));
                expect_false!(hw.ints_suspended());
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimerWaking,
                    HwOp::RearmLocalTimer,
                ]),
                "pd_ts -> ret_ts -> ret_no_ts Suppress cascade"
            );
        }

        // 8. Error on `suspend_timer` leaves `timer_suspended == false` so `Drop` performs no
        //    rollback.
        {
            let mut log = FakeHwLog::new();
            log.fail_suspend_timer = true;
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Err(Status::NOT_SUPPORTED));
                expect_false!(hw.ints_suspended());
            }
            expect_true!(log.take_matches(&[HwOp::SuspendTimer]), "suspend_timer failure rollback");
        }

        // 9. Error on `suspend_ints` after `suspend_timer` succeeded rolls back only the timer on
        //    `Drop`, and mid-cascade `suspend_ints` failure after `pd_ts -> pd_no_ts` under
        //    `Suppress` rolls back `comparator_waking_only` on `Drop`.
        {
            let mut log = FakeHwLog::new();
            log.fail_suspend_ints = true;
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Err(Status::NOT_SUPPORTED));
                expect_false!(hw.ints_suspended());
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimer,
                ]),
                "suspend_ints failure rollback"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
                hw.ops.fail_suspend_ints = true;
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Err(Status::NOT_SUPPORTED));
                expect_false!(hw.ints_suspended());
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SuspendInts,
                    HwOp::RearmLocalTimer,
                ]),
                "mid-cascade pd_ts -> pd_no_ts suspend_ints failure rollback"
            );
        }

        // 10. Early `Drop` after full `sync(pd_ts)` (e.g., `Canceled` before PSCI SMC) restores
        //     GIC before timer in strict LIFO order.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_ts) } == Ok(()));
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::SuspendTimer,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RestoreTimer,
                    HwOp::RearmLocalTimer,
                ]),
                "early drop LIFO rollback"
            );
        }

        // 11. Early `Drop` after `sync(pd_no_ts)` (`ints_suspended: true, timer_suspended: false`)
        //     resumes GIC without touching timer restore under `Keep`, and also restores the
        //     comparator once under `Suppress`.
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw = PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Keep);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
            }
            expect_true!(
                log.take_matches(&[HwOp::SaveCntkctl, HwOp::SuspendInts, HwOp::ResumeInts]),
                "early drop ints_suspended-only Keep rollback"
            );
        }
        {
            let mut log = FakeHwLog::new();
            {
                let mut hw =
                    PsciIdleHwState::with_ops(&mut log, PlatformDeferrableTimers::Suppress);
                // SAFETY: Fake ops have no hardware side effects.
                expect_true!(unsafe { hw.sync(pd_no_ts) } == Ok(()));
            }
            expect_true!(
                log.take_matches(&[
                    HwOp::RearmLocalTimerWaking,
                    HwOp::SaveCntkctl,
                    HwOp::SuspendInts,
                    HwOp::ResumeInts,
                    HwOp::RearmLocalTimer,
                ]),
                "early drop ints_suspended-only Suppress rollback"
            );
        }
    }
}
