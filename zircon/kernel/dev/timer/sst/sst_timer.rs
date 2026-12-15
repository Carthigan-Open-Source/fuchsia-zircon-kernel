// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Always-on Subsystem Timer (`SST`) oneshot wakeup timer driver.
//!
//! Validates `ZBI_KERNEL_DRIVER_SST_TIMER`, locks down the SST MMIO frames against userspace
//! mappings, verifies the hardware identification registers, disarms the target timer channel, and
//! configures its level-high GIC SPI pinned to `BOOT_CPU_ID` (leaving the SPI masked until a wakeup
//! consumer registers a handler via [`sst_timer_set_handler`]).

mod registers;

use core::ffi::c_void;
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use debug::dprintf;
use lazy_init::{AtomicCheck, LazyInit};
use libarch::arm64::device_memory_barrier;
use regio::traits::{ReadReg, RwSafeReg};
use regio::{Mmio, MmioBank, RwSafe};
use zx_status::Status;
use zx_types::{ZX_RSRC_KIND_MMIO, zx_instant_boot_t};

use self::registers::{
    EXPECTED_PART_NUM, MAX_CHANNELS, MMIO_FRAME_SIZE, channel_frame_offset, channel_regs,
    global_regs, required_block_size,
};
use crate::arch_rs::arm64::periph_paddr_range_to_vaddr;
use crate::arch_rs::ints_disabled;
use crate::kernel::types::{BOOT_CPU_ID, PAddr, cpu_num_to_mask};
use crate::ksync_kernel::NoIrqSavePolicy;
use crate::pdev_interrupt::{
    INTERRUPT_VALID_KERNEL, InterruptHandler, InterruptPolarity, InterruptTriggerMode,
    InterruptVector, configure_interrupt, interrupt_get_max_vector, is_interrupt_registered,
    is_valid_interrupt, mask_interrupt, register_permanent_int_handler, set_interrupt_affinity,
    unmask_interrupt,
};
use crate::root_resource_filter::root_resource_filter_add_deny_region;

/// Minimum GIC Shared Peripheral Interrupt (SPI) vector number (`INTID 32`).
const MIN_SPI_VECTOR: u32 = 32;

/// Maximum GIC Shared Peripheral Interrupt (SPI) vector number (`INTID 1019`; `1020..=1023` are
/// architectural special/spurious INTIDs).
const MAX_SPI_VECTOR: u32 = 1019;

/// Minimum hardware comparator delta in SST ticks (hardware requires `COMPARATOR >= 1` after
/// zeroing `TIMER_VALUE` so the match edge fires reliably).
const MIN_DELTA_TICKS: u32 = 1;

/// Maximum hardware comparator delta in SST ticks (`u32::MAX - 1`), staying strictly below the
/// 32-bit up-counter wrap boundary (`~111.8 s` at 38.4 MHz).
const MAX_DELTA_TICKS: u32 = 0xffff_fffe;

const NSEC_PER_SEC: u64 = 1_000_000_000;

/// Validation failure reasons for [`zbi::DcfgSstTimerDriver`] and SST global identification registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigError {
    InvalidMmioAddress,
    ChannelZeroReadOnly,
    ChannelOutOfRange { channel: u32, available: u32 },
    ZeroFrequency,
    InvalidSpiVector(u32),
    InvalidIrqFlags(u32),
    UnexpectedPartNumber(u32),
}

/// Statically validated SST timer channel parameters derived from [`zbi::DcfgSstTimerDriver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ValidatedConfig {
    base_paddr: usize,
    channel: u32,
    channel_offset: usize,
    block_size: usize,
    irq: u32,
}

/// Validates the static fields of `config` prior to mapping MMIO registers.
fn validate_static_config(
    config: &zbi::DcfgSstTimerDriver,
) -> Result<ValidatedConfig, ConfigError> {
    if config.channel == 0 {
        return Err(ConfigError::ChannelZeroReadOnly);
    }
    let (Some(channel_offset), Some(block_size)) =
        (channel_frame_offset(config.channel), required_block_size(config.channel))
    else {
        return Err(ConfigError::ChannelOutOfRange {
            channel: config.channel,
            available: MAX_CHANNELS,
        });
    };

    let Ok(mmio_phys) = usize::try_from(config.mmio_phys) else {
        return Err(ConfigError::InvalidMmioAddress);
    };
    if mmio_phys == 0
        || !mmio_phys.is_multiple_of(MMIO_FRAME_SIZE)
        || mmio_phys.checked_add(block_size).is_none()
    {
        return Err(ConfigError::InvalidMmioAddress);
    }

    if config.frequency_hz == 0 {
        return Err(ConfigError::ZeroFrequency);
    }

    if !(MIN_SPI_VECTOR..=MAX_SPI_VECTOR).contains(&config.irq) {
        return Err(ConfigError::InvalidSpiVector(config.irq));
    }

    const EXPECTED_FLAGS: zbi::KernelDriverIrqFlags =
        zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED.union(zbi::KernelDriverIrqFlags::POLARITY_HIGH);
    if config.irq_flags != EXPECTED_FLAGS {
        return Err(ConfigError::InvalidIrqFlags(config.irq_flags.bits()));
    }

    Ok(ValidatedConfig {
        base_paddr: mmio_phys,
        channel: config.channel,
        channel_offset,
        block_size,
        irq: config.irq,
    })
}

/// Verifies `ID_PART_NUM` and `ID_CONFIG.NUM_TIMERS` in the mapped global CSR frame.
fn validate_global_id_regs(
    part_num_reg: &impl ReadReg<u32>,
    id_config_reg: &impl ReadReg<global_regs::IdConfig>,
    validated: &ValidatedConfig,
) -> Result<(), ConfigError> {
    let part_num = part_num_reg.read();
    if part_num != EXPECTED_PART_NUM {
        return Err(ConfigError::UnexpectedPartNumber(part_num));
    }

    let num_timers = id_config_reg.read().num_timers() as u32;
    if validated.channel >= num_timers {
        return Err(ConfigError::ChannelOutOfRange {
            channel: validated.channel,
            available: num_timers,
        });
    }

    Ok(())
}

/// Converts `[now, deadline]` to `(delta_ticks, effective_armed_deadline)` for an SST channel
/// running at `frequency_hz`.
///
/// Rounds tick counts up (`div_ceil`) so hardware does not wake 1 tick early and force an extra
/// re-arm cycle. When `deadline - now` exceeds [`MAX_DELTA_TICKS`], clamps the hardware comparator
/// to [`MAX_DELTA_TICKS`] and returns the conservative floored boot instant corresponding to
/// `MAX_DELTA_TICKS` so callers know when the intermediate IRQ will fire to re-arm.
fn compute_sst_arm_ticks(
    now: zx_instant_boot_t,
    deadline: zx_instant_boot_t,
    frequency_hz: u32,
) -> (u32, zx_instant_boot_t) {
    debug_assert!(frequency_hz > 0);
    let freq = u64::from(frequency_hz);
    let delta_ns = if deadline > now { deadline.abs_diff(now) } else { 0 };
    // `MAX_DELTA_TICKS * NSEC_PER_SEC` (`~4.29e18`) fits in `i64`/`u64`, so clamping
    // `delta_ns > max_delta_ns` avoids 128-bit division builtins (unavailable in the kernel) and
    // guarantees `delta_ns * freq` fits in `u64` below.
    let max_delta_ns = (u64::from(MAX_DELTA_TICKS) * NSEC_PER_SEC) / freq;
    if delta_ns > max_delta_ns {
        let armed_deadline = now.saturating_add(max_delta_ns as i64).min(deadline);
        return (MAX_DELTA_TICKS, armed_deadline);
    }
    let raw_ticks = (delta_ns * freq).div_ceil(NSEC_PER_SEC);
    if raw_ticks <= u64::from(MIN_DELTA_TICKS) {
        return (MIN_DELTA_TICKS, deadline.max(now));
    }
    (raw_ticks as u32, deadline)
}

/// Disables counting, masks `INTERRUPT_ENABLE`, and writes `COMPARATOR_RESET` (W1C) to clear
/// `COMPARATOR_TRIP` on `control`, then reads back `TIMER_CONTROL` so the posted `Device-nGnRE`
/// write reaches the SST endpoint before ordering against GIC EOI.
#[inline]
fn disarm_and_ack_hw(control: impl RwSafeReg<channel_regs::TimerControl>) {
    control.write(channel_regs::TimerControl::DISARM_AND_CLEAR);
    let _ = control.read();
    device_memory_barrier();
}

/// Programs an SST channel to fire a oneshot interrupt after `delta_ticks` (clamped to
/// `[MIN_DELTA_TICKS, MAX_DELTA_TICKS]`): disarms and clears any latched trip, writes
/// `TIMER_COMPARATOR`, resets `TIMER_VALUE` to `0`, enables oneshot counting with IRQ generation
/// (`TimerControl::RUNNING`), and reads back `TIMER_CONTROL` to flush posted MMIO writes.
#[inline]
fn arm_hw(
    timer_value: impl RwSafeReg<u32>,
    timer_control: impl RwSafeReg<channel_regs::TimerControl>,
    timer_comparator: impl RwSafeReg<u32>,
    delta_ticks: u32,
) {
    let clamped = delta_ticks.clamp(MIN_DELTA_TICKS, MAX_DELTA_TICKS);
    timer_control.write(channel_regs::TimerControl::DISARM_AND_CLEAR);
    timer_comparator.write(clamped);
    timer_value.write(0);
    timer_control.write(channel_regs::TimerControl::RUNNING);
    let _ = timer_control.read();
    device_memory_barrier();
}

/// Mutable SST channel registers and wakeup callback guarded by [`SstTimerCore::irq_lock`].
struct SstTimerState<
    ValReg: RwSafeReg<u32>,
    CtrlReg: RwSafeReg<channel_regs::TimerControl>,
    CmpReg: RwSafeReg<u32>,
> {
    timer_value: ValReg,
    timer_control: CtrlReg,
    timer_comparator: CmpReg,
    handler: Option<fn()>,
}

/// Spinlock-synchronized SST oneshot wakeup timer instance parameterized over channel CSR access.
#[ksync::guarded]
struct SstTimerCore<
    ValReg: RwSafeReg<u32> = Mmio<u32, u32, RwSafe>,
    CtrlReg: RwSafeReg<channel_regs::TimerControl> = Mmio<channel_regs::TimerControl, u32, RwSafe>,
    CmpReg: RwSafeReg<u32> = Mmio<u32, u32, RwSafe>,
> {
    frequency_hz: u32,
    irq: InterruptVector,

    #[guarded_by(irq_lock)]
    state: SstTimerState<ValReg, CtrlReg, CmpReg>,

    #[mutex]
    irq_lock: ksync::KMutex<crate::ksync_kernel::TrackedSpinlock>,
}

impl<ValReg: RwSafeReg<u32>, CtrlReg: RwSafeReg<channel_regs::TimerControl>, CmpReg: RwSafeReg<u32>>
    SstTimerCore<ValReg, CtrlReg, CmpReg>
{
    fn pin_init(
        frequency_hz: u32,
        irq: InterruptVector,
        timer_value: ValReg,
        timer_control: CtrlReg,
        timer_comparator: CmpReg,
    ) -> impl pin_init::PinInit<Self> {
        pin_init::pin_init!(Self {
            frequency_hz,
            irq,
            state: ksync::KCell::new(SstTimerState {
                timer_value,
                timer_control,
                timer_comparator,
                handler: None,
            }),
            irq_lock <- crate::ksync_kernel::KSpinlock::init(),
        })
    }

    /// Installs `handler` as the sole IRQ callback, disarms the channel, and unmasks `self.irq`
    /// via `unmask` (rolling back `handler` if unmasking fails).
    fn set_handler_with_unmask(
        &self,
        handler: fn(),
        unmask: impl FnOnce(InterruptVector) -> Result<(), Status>,
    ) -> Result<(), Status> {
        {
            ksync::lock!(let mut guard = self.lock_irq_lock());
            let state = guard.state_mut();
            if state.handler.is_some() {
                return Err(Status::ALREADY_EXISTS);
            }
            disarm_and_ack_hw(&state.timer_control);
            state.handler = Some(handler);
        }

        // Unmask after releasing `irq_lock` so interrupt-controller locks never nest under
        // `irq_lock`.
        if let Err(err) = unmask(self.irq) {
            ksync::lock!(let mut guard = self.lock_irq_lock());
            guard.state_mut().handler = None;
            return Err(err);
        }
        Ok(())
    }

    /// Arms the SST channel for `deadline` relative to `now`, returning the effective armed
    /// `ZX_CLOCK_BOOT` instant (`<= deadline`, clamped to hardware range).
    fn arm_deadline(
        &self,
        now: zx_instant_boot_t,
        deadline: zx_instant_boot_t,
    ) -> zx_instant_boot_t {
        debug_assert!(ints_disabled());
        let (delta_ticks, armed_deadline) = compute_sst_arm_ticks(now, deadline, self.frequency_hz);
        ksync::lock!(let guard = self.lock_irq_lock_policy::<NoIrqSavePolicy>());
        let state = guard.state();
        arm_hw(&state.timer_value, &state.timer_control, &state.timer_comparator, delta_ticks);
        armed_deadline
    }

    /// Disarms the SST channel and clears any latched comparator interrupt state.
    fn disarm(&self) {
        debug_assert!(ints_disabled());
        ksync::lock!(let guard = self.lock_irq_lock_policy::<NoIrqSavePolicy>());
        disarm_and_ack_hw(&guard.state().timer_control);
    }

    /// Hard-IRQ handler entry point invoked with interrupts disabled.
    ///
    /// Writes `COMPARATOR_RESET` (W1C) to clear `COMPARATOR_TRIP` and disables the channel under
    /// `irq_lock` so the level-high SPI deasserts before GIC EOI, then invokes any registered
    /// callback after dropping `irq_lock` so the callback can re-arm SST without deadlocking.
    fn handle_irq(&self) {
        debug_assert!(ints_disabled());
        let handler = {
            ksync::lock!(let guard = self.lock_irq_lock_policy::<NoIrqSavePolicy>());
            let state = guard.state();
            disarm_and_ack_hw(&state.timer_control);
            state.handler
        };
        if let Some(handler) = handler {
            handler();
        }
    }
}

static SST_TIMER: LazyInit<SstTimerCore, AtomicCheck> = LazyInit::uninit();

/// Published `Release` at the end of [`sst_timer_init`] once `SST_TIMER` and its GIC SPI handler
/// are fully initialized, so runtime callers can check readiness without panicking `LazyInit`.
static SST_TIMER_READY: AtomicBool = AtomicBool::new(false);

extern "C" fn sst_irq_handler_thunk(_cookie: *mut c_void) {
    SST_TIMER.get().handle_irq();
}

/// Registers `handler` to run on the boot CPU in hard-IRQ context whenever the SST wakeup timer
/// fires, and unmasks the SST GIC SPI.
///
/// Returns `Err(Status::NOT_SUPPORTED)` when no SST timer was initialized by ZBI handoff, or
/// `Err(Status::ALREADY_EXISTS)` if a handler is already registered.
pub fn sst_timer_set_handler(handler: fn()) -> Result<(), Status> {
    if !SST_TIMER_READY.load(Ordering::Acquire) {
        return Err(Status::NOT_SUPPORTED);
    }
    SST_TIMER.get().set_handler_with_unmask(handler, |vector| {
        // SAFETY: `SST_TIMER_READY` is published only after `sst_timer_init` verified that the
        // active interrupt controller is registered, `vector` is valid, and its handler is bound.
        unsafe { unmask_interrupt(vector) }
    })
}

/// Programs the SST oneshot wakeup timer to fire at `deadline` relative to `now` (`ZX_CLOCK_BOOT`),
/// returning the effective armed boot instant (`<= deadline`, clamped to the 32-bit counter range)
/// or `None` if no SST timer is available.
///
/// Must be called with interrupts disabled.
pub fn sst_timer_arm_deadline(
    now: zx_instant_boot_t,
    deadline: zx_instant_boot_t,
) -> Option<zx_instant_boot_t> {
    if !SST_TIMER_READY.load(Ordering::Acquire) {
        return None;
    }
    Some(SST_TIMER.get().arm_deadline(now, deadline))
}

/// Disarms the SST oneshot wakeup timer and clears any latched comparator interrupt state.
///
/// Must be called with interrupts disabled. No-op if no SST timer is available.
pub fn sst_timer_disarm() {
    if !SST_TIMER_READY.load(Ordering::Acquire) {
        return;
    }
    SST_TIMER.get().disarm();
}

/// Initializes the global SST wakeup timer from `config` during `platform_driver_handoff_late`.
///
/// # Safety
///
/// - Must be called at most once during boot.
/// - Must run after `platform_driver_handoff_early`, `platform_driver_handoff_post_vm`, and
///   resource-filter initialization (after global `.ctors` and heap init, when blocking is
///   permitted, and before userspace starts).
/// - `config` must come from trusted ZBI driver handoff so any peripheral-mapped `mmio_phys`
///   address corresponds to accessible SST MMIO registers that stay mapped for `'static`.
pub unsafe fn sst_timer_init(config: &zbi::DcfgSstTimerDriver) {
    let validated = match validate_static_config(config) {
        Ok(validated) => validated,
        Err(err) => {
            dprintf!(CRITICAL, "SST: rejecting invalid ZBI config: {:?}\n", err);
            return;
        }
    };

    let Some(virt_base) =
        periph_paddr_range_to_vaddr(PAddr(validated.base_paddr), validated.block_size)
            .map(|v| v.0)
            .filter(|&v| v != 0)
    else {
        dprintf!(
            CRITICAL,
            "SST: MMIO block @ {:#x} ({:#x} bytes) is not contiguously mapped\n",
            config.mmio_phys,
            validated.block_size
        );
        return;
    };

    // SAFETY: `periph_paddr_range_to_vaddr` verified that `[virt_base, virt_base +
    // validated.block_size)` is contiguously mapped in a single permanent peripheral mapping
    // without overflow, `GLOBAL_REG_SPAN <= MMIO_FRAME_SIZE <= validated.block_size`, and the
    // caller guarantees `config` describes accessible SST MMIO registers.
    let global_bank = unsafe { MmioBank::<u32>::new(virt_base, global_regs::GLOBAL_REG_SPAN) };
    // SAFETY: By the above, `ID_PART_NUM` and `ID_CONFIG` are accessible SST registers, reads of
    // which never trap.
    let part_num_reg = unsafe { global_bank.at(global_regs::ID_PART_NUM) };
    // SAFETY: See `part_num_reg` above.
    let id_config_reg = unsafe { global_bank.at(global_regs::ID_CONFIG) };
    if let Err(err) = validate_global_id_regs(&part_num_reg, &id_config_reg, &validated) {
        dprintf!(CRITICAL, "SST: hardware identification check failed: {:?}\n", err);
        return;
    }

    // Deny userspace root-resource MMIO mappings only after proving the range is a contiguous
    // peripheral mapping for a verified SST block (`ID_PART_NUM` + `NUM_TIMERS`).
    root_resource_filter_add_deny_region(
        validated.base_paddr,
        validated.block_size,
        ZX_RSRC_KIND_MMIO,
    );

    let vector = InterruptVector(validated.irq);
    // `DEFAULT_DRIVER::max_vector()` is 0, so `validated.irq < max_vector.0` proves a platform
    // interrupt controller called `register_interrupt_controller` (initializing `PDEV_INTERRUPTS`).
    let max_vector = interrupt_get_max_vector();
    if validated.irq >= max_vector.0 {
        dprintf!(
            CRITICAL,
            "SST: IRQ {} exceeds active interrupt controller limit ({})\n",
            validated.irq,
            max_vector.0
        );
        return;
    }
    // SAFETY: Caller guarantees post-VM interrupt controller handoff completed (so `ACTIVE_DRIVER`
    // is settled), and `validated.irq < max_vector.0` above proves a controller is registered.
    if !unsafe { is_valid_interrupt(vector, INTERRUPT_VALID_KERNEL) } {
        dprintf!(
            CRITICAL,
            "SST: IRQ {} is invalid for active interrupt controller\n",
            validated.irq
        );
        return;
    }
    if is_interrupt_registered(validated.irq) {
        dprintf!(CRITICAL, "SST: IRQ {} is already registered\n", validated.irq);
        return;
    }

    // Mask the SPI at the GIC before disarming channel hardware or reconfiguring trigger mode.
    // SAFETY: Active interrupt controller is registered and `is_valid_interrupt` verified `vector`.
    if let Err(status) = unsafe { mask_interrupt(vector) } {
        dprintf!(CRITICAL, "SST: failed to mask IRQ {}: {}\n", validated.irq, status.into_raw());
        return;
    }

    // SAFETY: `[virt_base + validated.channel_offset, ... + CHANNEL_REG_SPAN)` lies within the
    // contiguously mapped peripheral block validated above.
    let channel_bank = unsafe {
        MmioBank::<u32>::new(virt_base + validated.channel_offset, channel_regs::CHANNEL_REG_SPAN)
    };
    // SAFETY: `TIMER_VALUE`, `TIMER_CONTROL`, and `TIMER_COMPARATOR` are channel CSRs of the SST
    // block validated above (`channel >= 1`, so `TIMER_VALUE` is writable), accesses to which
    // never trap and to which writing any 32-bit value cannot violate memory safety.
    let timer_value = unsafe { channel_bank.at(channel_regs::TIMER_VALUE) };
    // SAFETY: See `timer_value` above.
    let timer_control = unsafe { channel_bank.at(channel_regs::TIMER_CONTROL) };
    // SAFETY: See `timer_value` above.
    let timer_comparator = unsafe { channel_bank.at(channel_regs::TIMER_COMPARATOR) };
    disarm_and_ack_hw(timer_control);

    // SAFETY: Active interrupt controller is registered, `vector` is valid and unbound, and the
    // SPI is masked above.
    unsafe {
        if let Err(status) =
            configure_interrupt(vector, InterruptTriggerMode::Level, InterruptPolarity::High)
        {
            dprintf!(
                CRITICAL,
                "SST: failed to configure IRQ {}: {}\n",
                validated.irq,
                status.into_raw()
            );
            return;
        }
        if let Err(status) = set_interrupt_affinity(vector, cpu_num_to_mask(BOOT_CPU_ID)) {
            dprintf!(
                CRITICAL,
                "SST: failed to pin IRQ {} to boot CPU: {}\n",
                validated.irq,
                status.into_raw()
            );
            return;
        }
    }

    // SAFETY: Caller guarantees `sst_timer_init` runs at most once, and `SST_TIMER` is not
    // accessed before `register_permanent_int_handler` and `SST_TIMER_READY` publish it below.
    let Ok(()) = unsafe {
        Pin::static_ref(&SST_TIMER).init_pin(SstTimerCore::pin_init(
            config.frequency_hz,
            vector,
            timer_value,
            timer_control,
            timer_comparator,
        ))
    };

    // SAFETY: `SST_TIMER` is pin-initialized in `'static` storage with `AtomicCheck` (`Release`
    // visible to `SST_TIMER.get()` in `sst_irq_handler_thunk`), the channel hardware was disarmed
    // above, and the active interrupt controller is registered with `vector` valid and masked. Keep
    // `vector` masked at the GIC until a wakeup consumer calls `sst_timer_set_handler`.
    unsafe {
        if let Err(status) = register_permanent_int_handler(
            vector,
            InterruptHandler { cookie: ptr::null_mut(), r#fn: Some(sst_irq_handler_thunk) },
        ) {
            dprintf!(
                CRITICAL,
                "SST: failed to register IRQ {} handler: {}\n",
                validated.irq,
                status.into_raw()
            );
            return;
        }
    }

    SST_TIMER_READY.store(true, Ordering::Release);

    dprintf!(
        INFO,
        "SST: initialized wakeup timer channel {} @ {:#x} (IRQ {}, {} Hz)\n",
        validated.channel,
        config.mmio_phys + (validated.channel_offset as u64),
        validated.irq,
        config.frequency_hz
    );
}

#[cfg(ktest)]
/// Unit tests for the SST oneshot wakeup timer driver.
#[unittest::suite(name = "sst_timer")]
mod tests {
    use core::cell::Cell;
    use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

    use pin_init::stack_pin_init;
    use regio::MmioBank;
    use regio::traits::{ReadReg, SafeWriteReg};
    use unittest::{expect_eq, expect_true, unwrap_some};
    use zx_status::Status;
    use zx_types::ZX_TIME_INFINITE;

    use super::{
        ConfigError, MAX_CHANNELS, MAX_DELTA_TICKS, MIN_DELTA_TICKS, SstTimerCore, arm_hw,
        channel_regs, compute_sst_arm_ticks, disarm_and_ack_hw, global_regs,
        validate_global_id_regs, validate_static_config,
    };
    use crate::arch_rs::InterruptDisableGuard;
    use crate::pdev_interrupt::InterruptVector;

    const FREQ_38_4_MHZ: u32 = 38_400_000;
    const SPI_135: u32 = 135;

    fn valid_zbi_config() -> zbi::DcfgSstTimerDriver {
        zbi::DcfgSstTimerDriver {
            mmio_phys: 0x200c_1000,
            irq: SPI_135,
            irq_flags: zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED
                | zbi::KernelDriverIrqFlags::POLARITY_HIGH,
            frequency_hz: FREQ_38_4_MHZ,
            channel: 1,
        }
    }

    const MOCK_REG_BYTES: usize = 64;

    #[repr(align(16))]
    struct MockRegBuffer([u32; MOCK_REG_BYTES / size_of::<u32>()]);

    impl MockRegBuffer {
        const fn new() -> Self {
            Self([0u32; MOCK_REG_BYTES / size_of::<u32>()])
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RegAccess {
        Read,
        Write(u32),
    }

    /// Mock `TIMER_CONTROL` register implementing `regio::traits` to verify write-then-readback order.
    struct RecordingControlReg {
        events: [Cell<Option<RegAccess>>; 4],
        event_count: Cell<usize>,
        value: Cell<channel_regs::TimerControl>,
    }

    impl RecordingControlReg {
        const fn new() -> Self {
            Self {
                events: [const { Cell::new(None) }; 4],
                event_count: Cell::new(0),
                value: Cell::new(channel_regs::TimerControl::new()),
            }
        }

        fn record(&self, event: RegAccess) {
            let idx = self.event_count.get();
            if idx < self.events.len() {
                self.events[idx].set(Some(event));
            }
            self.event_count.set(idx + 1);
        }

        fn recorded_events(&self) -> ([Option<RegAccess>; 4], usize) {
            let mut snapshot = [None; 4];
            let total = self.event_count.get();
            let captured = total.min(snapshot.len());
            for (dst, src) in snapshot[..captured].iter_mut().zip(self.events[..captured].iter()) {
                *dst = src.get();
            }
            (snapshot, total)
        }
    }

    impl ReadReg<channel_regs::TimerControl> for RecordingControlReg {
        fn read(&self) -> channel_regs::TimerControl {
            self.record(RegAccess::Read);
            self.value.get()
        }
    }

    impl SafeWriteReg<channel_regs::TimerControl> for RecordingControlReg {
        fn write(&self, value: channel_regs::TimerControl) {
            self.record(RegAccess::Write(value.into()));
            // Emulate sticky `COMPARATOR_TRIP` (cleared only by W1C `COMPARATOR_RESET`) without
            // latching the write-only reset bit.
            let prev_trip = self.value.get().comparator_trip();
            let mut stored = value;
            stored
                .set_comparator_trip(prev_trip && !value.comparator_reset())
                .set_comparator_reset(false);
            self.value.set(stored);
        }
    }

    /// Table-drives `validate_static_config` across valid boundaries and all rejection branches.
    #[test]
    fn static_config_validation() {
        let valid = unwrap_some!(validate_static_config(&valid_zbi_config()).ok());
        expect_eq!(valid.base_paddr, 0x200c_1000);
        expect_eq!(valid.channel, 1);
        expect_eq!(valid.channel_offset, 0x2000);
        expect_eq!(valid.block_size, 0x3000);
        expect_eq!(valid.irq, SPI_135);

        let min_spi_max_chan = unwrap_some!(
            validate_static_config(&zbi::DcfgSstTimerDriver {
                channel: 30,
                irq: 32,
                ..valid_zbi_config()
            })
            .ok()
        );
        expect_eq!(min_spi_max_chan.channel, 30);
        expect_eq!(min_spi_max_chan.channel_offset, 0x1f000);
        expect_eq!(min_spi_max_chan.block_size, 0x20000);
        expect_eq!(min_spi_max_chan.irq, 32);

        let max_spi_max_phys = unwrap_some!(
            validate_static_config(&zbi::DcfgSstTimerDriver {
                mmio_phys: !0x3fff,
                irq: 1019,
                ..valid_zbi_config()
            })
            .ok()
        );
        expect_eq!(max_spi_max_phys.base_paddr, !0x3fffusize);
        expect_eq!(max_spi_max_phys.irq, 1019);

        let bad_cases: [(&'static str, zbi::DcfgSstTimerDriver, ConfigError); 12] = [
            (
                "zero mmio_phys",
                zbi::DcfgSstTimerDriver { mmio_phys: 0, ..valid_zbi_config() },
                ConfigError::InvalidMmioAddress,
            ),
            (
                "unaligned mmio_phys",
                zbi::DcfgSstTimerDriver { mmio_phys: 0x200c_1004, ..valid_zbi_config() },
                ConfigError::InvalidMmioAddress,
            ),
            (
                "overflowing mmio_phys block",
                zbi::DcfgSstTimerDriver { mmio_phys: !0x2fff, ..valid_zbi_config() },
                ConfigError::InvalidMmioAddress,
            ),
            (
                "read-only channel 0",
                zbi::DcfgSstTimerDriver { channel: 0, ..valid_zbi_config() },
                ConfigError::ChannelZeroReadOnly,
            ),
            (
                "channel exceeds 5-bit max",
                zbi::DcfgSstTimerDriver { channel: 31, ..valid_zbi_config() },
                ConfigError::ChannelOutOfRange { channel: 31, available: MAX_CHANNELS },
            ),
            (
                "zero frequency_hz",
                zbi::DcfgSstTimerDriver { frequency_hz: 0, ..valid_zbi_config() },
                ConfigError::ZeroFrequency,
            ),
            (
                "irq below SPI range",
                zbi::DcfgSstTimerDriver { irq: 31, ..valid_zbi_config() },
                ConfigError::InvalidSpiVector(31),
            ),
            (
                "irq above SPI range",
                zbi::DcfgSstTimerDriver { irq: 1020, ..valid_zbi_config() },
                ConfigError::InvalidSpiVector(1020),
            ),
            (
                "empty irq_flags",
                zbi::DcfgSstTimerDriver {
                    irq_flags: zbi::KernelDriverIrqFlags::empty(),
                    ..valid_zbi_config()
                },
                ConfigError::InvalidIrqFlags(0),
            ),
            (
                "edge-triggered irq_flags",
                zbi::DcfgSstTimerDriver {
                    irq_flags: zbi::KernelDriverIrqFlags::EDGE_TRIGGERED
                        | zbi::KernelDriverIrqFlags::POLARITY_HIGH,
                    ..valid_zbi_config()
                },
                ConfigError::InvalidIrqFlags(
                    (zbi::KernelDriverIrqFlags::EDGE_TRIGGERED
                        | zbi::KernelDriverIrqFlags::POLARITY_HIGH)
                        .bits(),
                ),
            ),
            (
                "active-low irq_flags",
                zbi::DcfgSstTimerDriver {
                    irq_flags: zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED
                        | zbi::KernelDriverIrqFlags::POLARITY_LOW,
                    ..valid_zbi_config()
                },
                ConfigError::InvalidIrqFlags(
                    (zbi::KernelDriverIrqFlags::LEVEL_TRIGGERED
                        | zbi::KernelDriverIrqFlags::POLARITY_LOW)
                        .bits(),
                ),
            ),
            (
                "unknown upper bits in irq_flags",
                zbi::DcfgSstTimerDriver {
                    irq_flags: zbi::KernelDriverIrqFlags::from_bits_retain(0xffff_000a),
                    ..valid_zbi_config()
                },
                ConfigError::InvalidIrqFlags(0xffff_000a),
            ),
        ];

        for (name, cfg, expected_err) in bad_cases {
            expect_true!(validate_static_config(&cfg) == Err(expected_err), name);
        }
    }

    /// Verifies `ID_PART_NUM` and 5-bit `ID_CONFIG.NUM_TIMERS` validation against mock MMIO.
    #[test]
    fn hardware_id_register_validation() {
        let valid_ch1 = unwrap_some!(validate_static_config(&valid_zbi_config()).ok());
        let valid_ch30 = unwrap_some!(
            validate_static_config(&zbi::DcfgSstTimerDriver { channel: 30, ..valid_zbi_config() })
                .ok()
        );

        const SST_PART_NUM: u32 = 0x0053_5354;
        let eval_id_regs = |validated, part_num: u32, id_config: u32| {
            let mut buf = MockRegBuffer::new();
            buf.0.fill(0xa5a5_a5a5);
            buf.0[0] = part_num; // +0x000 ID_PART_NUM
            buf.0[2] = id_config; // +0x008 ID_CONFIG
            // SAFETY: `buf` spans `MOCK_REG_BYTES >= GLOBAL_REG_SPAN` bytes and outlives the bank.
            let global_bank = unsafe {
                MmioBank::<u32>::new(
                    buf.0.as_ptr().expose_provenance(),
                    global_regs::GLOBAL_REG_SPAN,
                )
            };
            // SAFETY: `buf` spans `MOCK_REG_BYTES >= GLOBAL_REG_SPAN` bytes with all words
            // initialized above before reading, and `ID_PART_NUM` and `ID_CONFIG` lie within
            // `MOCK_REG_BYTES`.
            let part_num_reg = unsafe { global_bank.at(global_regs::ID_PART_NUM) };
            // SAFETY: See `part_num_reg` above.
            let id_config_reg = unsafe { global_bank.at(global_regs::ID_CONFIG) };
            validate_global_id_regs(&part_num_reg, &id_config_reg, validated)
        };

        expect_true!(
            eval_id_regs(&valid_ch1, 0xdead_beef, 2)
                == Err(ConfigError::UnexpectedPartNumber(0xdead_beef))
        );
        expect_true!(
            eval_id_regs(&valid_ch1, SST_PART_NUM, 1)
                == Err(ConfigError::ChannelOutOfRange { channel: 1, available: 1 })
        );
        expect_true!(eval_id_regs(&valid_ch1, SST_PART_NUM, 2).is_ok());

        // Verify `ID_CONFIG.NUM_TIMERS` masks upper bits `[31:5]` and preserves full 5-bit width.
        expect_true!(
            eval_id_regs(&valid_ch1, SST_PART_NUM, 0x20)
                == Err(ConfigError::ChannelOutOfRange { channel: 1, available: 0 })
        );
        expect_true!(eval_id_regs(&valid_ch1, SST_PART_NUM, 0xffff_ffe2).is_ok());
        expect_true!(eval_id_regs(&valid_ch30, SST_PART_NUM, 0xffff_ffff).is_ok());
        expect_true!(
            eval_id_regs(&valid_ch30, SST_PART_NUM, 0xffff_fffe)
                == Err(ConfigError::ChannelOutOfRange { channel: 30, available: 30 })
        );
    }

    struct DummyU32Reg(Cell<u32>);

    impl DummyU32Reg {
        const fn new() -> Self {
            Self(Cell::new(0))
        }
    }

    impl ReadReg<u32> for DummyU32Reg {
        fn read(&self) -> u32 {
            self.0.get()
        }
    }

    impl SafeWriteReg<u32> for DummyU32Reg {
        fn write(&self, value: u32) {
            self.0.set(value);
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ChannelAccess {
        WriteValue(u32),
        WriteControl(u32),
        ReadControl,
        WriteComparator(u32),
    }

    /// Shared mock recording exact cross-register access ordering for `TIMER_VALUE`,
    /// `TIMER_CONTROL`, and `TIMER_COMPARATOR`.
    struct RecordingChannel {
        events: [Cell<Option<ChannelAccess>>; 8],
        event_count: Cell<usize>,
        value: Cell<u32>,
        control: Cell<channel_regs::TimerControl>,
        comparator: Cell<u32>,
    }

    impl RecordingChannel {
        const fn new() -> Self {
            Self {
                events: [const { Cell::new(None) }; 8],
                event_count: Cell::new(0),
                value: Cell::new(0),
                control: Cell::new(channel_regs::TimerControl::new()),
                comparator: Cell::new(0),
            }
        }

        fn record(&self, access: ChannelAccess) {
            let idx = self.event_count.get();
            if idx < self.events.len() {
                self.events[idx].set(Some(access));
            }
            self.event_count.set(idx + 1);
        }

        fn recorded_events(&self) -> ([Option<ChannelAccess>; 8], usize) {
            let mut snapshot = [None; 8];
            let total = self.event_count.get();
            let captured = total.min(snapshot.len());
            for (dst, src) in snapshot[..captured].iter_mut().zip(self.events[..captured].iter()) {
                *dst = src.get();
            }
            (snapshot, total)
        }
    }

    struct ChannelValueReg<'a>(&'a RecordingChannel);
    struct ChannelControlReg<'a>(&'a RecordingChannel);
    struct ChannelComparatorReg<'a>(&'a RecordingChannel);

    impl ReadReg<u32> for ChannelValueReg<'_> {
        fn read(&self) -> u32 {
            self.0.value.get()
        }
    }

    impl SafeWriteReg<u32> for ChannelValueReg<'_> {
        fn write(&self, value: u32) {
            self.0.record(ChannelAccess::WriteValue(value));
            self.0.value.set(value);
        }
    }

    impl ReadReg<channel_regs::TimerControl> for ChannelControlReg<'_> {
        fn read(&self) -> channel_regs::TimerControl {
            self.0.record(ChannelAccess::ReadControl);
            self.0.control.get()
        }
    }

    impl SafeWriteReg<channel_regs::TimerControl> for ChannelControlReg<'_> {
        fn write(&self, value: channel_regs::TimerControl) {
            self.0.record(ChannelAccess::WriteControl(value.into()));
            let prev_trip = self.0.control.get().comparator_trip();
            let mut stored = value;
            stored
                .set_comparator_trip(prev_trip && !value.comparator_reset())
                .set_comparator_reset(false);
            self.0.control.set(stored);
        }
    }

    impl ReadReg<u32> for ChannelComparatorReg<'_> {
        fn read(&self) -> u32 {
            self.0.comparator.get()
        }
    }

    impl SafeWriteReg<u32> for ChannelComparatorReg<'_> {
        fn write(&self, value: u32) {
            self.0.record(ChannelAccess::WriteComparator(value));
            self.0.comparator.set(value);
        }
    }

    /// Verifies `disarm_and_ack_hw` and `handle_irq` write `0x0A` then read back `TIMER_CONTROL`.
    #[test]
    fn disarm_and_spurious_irq_ack_sequence() {
        const EXPECTED_DISARM_AND_CLEAR: u32 = 0x0a;
        expect_eq!(
            u32::from(channel_regs::TimerControl::DISARM_AND_CLEAR),
            EXPECTED_DISARM_AND_CLEAR
        );

        let expected_events =
            [Some(RegAccess::Write(EXPECTED_DISARM_AND_CLEAR)), Some(RegAccess::Read), None, None];
        let armed_tripped = *channel_regs::TimerControl::new()
            .set_timer_enable(true)
            .set_mode_oneshot(true)
            .set_comparator_trip(true)
            .set_interrupt_enable(true);

        let reg = RecordingControlReg::new();
        reg.value.set(armed_tripped);
        disarm_and_ack_hw(&reg);
        let (events, count) = reg.recorded_events();
        expect_eq!(count, 2);
        expect_true!(events == expected_events);
        expect_true!(!reg.value.get().timer_enable());
        expect_true!(!reg.value.get().interrupt_enable());
        expect_true!(!reg.value.get().comparator_trip());

        let irq_val = DummyU32Reg::new();
        let irq_reg = RecordingControlReg::new();
        let irq_cmp = DummyU32Reg::new();
        irq_reg.value.set(armed_tripped);
        stack_pin_init!(let timer = SstTimerCore::pin_init(
            FREQ_38_4_MHZ,
            InterruptVector(SPI_135),
            &irq_val,
            &irq_reg,
            &irq_cmp,
        ));
        {
            let _irq_guard = InterruptDisableGuard::new();
            timer.handle_irq();
        }
        let (irq_events, irq_count) = irq_reg.recorded_events();
        expect_eq!(irq_count, 2);
        expect_true!(irq_events == expected_events);
        expect_true!(!irq_reg.value.get().timer_enable());
        expect_true!(!irq_reg.value.get().interrupt_enable());
        expect_true!(!irq_reg.value.get().comparator_trip());
    }

    /// Verifies `compute_sst_arm_ticks` rounds up, clamps to hardware limits, and avoids overflow.
    #[test]
    fn tick_conversion_and_clamping() {
        // `deadline <= now` clamps to `MIN_DELTA_TICKS` and returns `now`.
        expect_true!(
            compute_sst_arm_ticks(1_000, 1_000, FREQ_38_4_MHZ) == (MIN_DELTA_TICKS, 1_000)
        );
        expect_true!(compute_sst_arm_ticks(1_000, 500, FREQ_38_4_MHZ) == (MIN_DELTA_TICKS, 1_000));

        // Exact `MIN_DELTA_TICKS` rounding boundary at 38.4 MHz (1 tick = 26.0416... ns):
        // 1 ns and 26 ns round up to 1 tick; 27 ns rounds up to 2 ticks.
        expect_true!(
            compute_sst_arm_ticks(1_000, 1_001, FREQ_38_4_MHZ) == (MIN_DELTA_TICKS, 1_001)
        );
        expect_true!(
            compute_sst_arm_ticks(1_000, 1_026, FREQ_38_4_MHZ) == (MIN_DELTA_TICKS, 1_026)
        );
        expect_true!(compute_sst_arm_ticks(1_000, 1_027, FREQ_38_4_MHZ) == (2, 1_027));

        // Exact 1 ms at 38.4 MHz = 38_400 ticks.
        expect_true!(
            compute_sst_arm_ticks(10_000_000, 11_000_000, FREQ_38_4_MHZ) == (38_400, 11_000_000)
        );

        // Fractional 100 ns at 38.4 MHz = 3.84 ticks -> rounds up to 4 ticks.
        expect_true!(compute_sst_arm_ticks(0, 100, FREQ_38_4_MHZ) == (4, 100));

        // Exact `MAX_DELTA_TICKS` boundary at 1 GHz (1 tick/ns): `MAX_DELTA_TICKS` ns is
        // unclamped while `MAX_DELTA_TICKS + 1` ns clamps to `MAX_DELTA_TICKS`.
        const FREQ_1_GHZ: u32 = 1_000_000_000;
        expect_true!(
            compute_sst_arm_ticks(1_000, 4_294_968_294, FREQ_1_GHZ)
                == (MAX_DELTA_TICKS, 4_294_968_294)
        );
        expect_true!(
            compute_sst_arm_ticks(1_000, 4_294_968_295, FREQ_1_GHZ)
                == (MAX_DELTA_TICKS, 4_294_968_294)
        );

        // 200 s at 38.4 MHz exceeds 32-bit `MAX_DELTA_TICKS` (0xffff_fffe / 38.4 MHz =
        // 111_848_106_614 ns floored) and clamps cleanly.
        let now = 5_000_000_000i64;
        expect_true!(
            compute_sst_arm_ticks(now, now + 111_848_106_614, FREQ_38_4_MHZ)
                == (MAX_DELTA_TICKS, 116_848_106_614)
        );
        expect_true!(
            compute_sst_arm_ticks(now, now + 111_848_106_615, FREQ_38_4_MHZ)
                == (MAX_DELTA_TICKS, 116_848_106_614)
        );
        let far_deadline = now + 200_000_000_000;
        let (ticks, armed) = compute_sst_arm_ticks(now, far_deadline, FREQ_38_4_MHZ);
        expect_eq!(ticks, MAX_DELTA_TICKS);
        expect_eq!(armed, 116_848_106_614);
        expect_true!(armed < far_deadline);

        // Extreme `ZX_TIME_INFINITE`, large `now`, and 1 Hz frequency never overflow `i64`/`u64`.
        let (inf_ticks, inf_armed) = compute_sst_arm_ticks(1_000, ZX_TIME_INFINITE, FREQ_38_4_MHZ);
        expect_eq!(inf_ticks, MAX_DELTA_TICKS);
        expect_eq!(inf_armed, 111_848_107_614);

        let near_max_now = ZX_TIME_INFINITE - 200_000_000_000;
        let (near_max_ticks, near_max_armed) =
            compute_sst_arm_ticks(near_max_now, ZX_TIME_INFINITE, FREQ_38_4_MHZ);
        expect_eq!(near_max_ticks, MAX_DELTA_TICKS);
        expect_eq!(near_max_armed, near_max_now + 111_848_106_614);

        let (slow_ticks, slow_armed) = compute_sst_arm_ticks(1_000, ZX_TIME_INFINITE, 1);
        expect_eq!(slow_ticks, MAX_DELTA_TICKS);
        expect_eq!(slow_armed, 4_294_967_294_000_001_000);
    }

    /// Verifies `arm_hw` register write sequence, tick clamping, and MMIO offsets.
    #[test]
    fn arm_hw_sequence_and_mmio_offsets() {
        const EXPECTED_DISARM: u32 = 0x0a;
        const EXPECTED_RUNNING: u32 = 0x13;
        expect_eq!(u32::from(channel_regs::TimerControl::RUNNING), EXPECTED_RUNNING);

        let channel = RecordingChannel::new();
        channel.value.set(0xdead_beef);
        channel.comparator.set(0x1234_5678);
        arm_hw(
            ChannelValueReg(&channel),
            ChannelControlReg(&channel),
            ChannelComparatorReg(&channel),
            38_400,
        );
        let (events, count) = channel.recorded_events();
        expect_eq!(count, 5);
        expect_true!(
            events
                == [
                    Some(ChannelAccess::WriteControl(EXPECTED_DISARM)),
                    Some(ChannelAccess::WriteComparator(38_400)),
                    Some(ChannelAccess::WriteValue(0)),
                    Some(ChannelAccess::WriteControl(EXPECTED_RUNNING)),
                    Some(ChannelAccess::ReadControl),
                    None,
                    None,
                    None,
                ]
        );
        expect_eq!(channel.value.get(), 0);
        expect_eq!(channel.comparator.get(), 38_400);
        expect_eq!(u32::from(channel.control.get()), EXPECTED_RUNNING);

        // Verify `arm_hw` clamps `0 -> MIN_DELTA_TICKS` and `u32::MAX -> MAX_DELTA_TICKS` on
        // actual `MmioBank` channel offsets (`+0x000`, `+0x004`, `+0x008`).
        const SENTINEL: u32 = 0xa5a5_a5a5;
        for (delta_ticks, expected_cmp) in [(0, MIN_DELTA_TICKS), (u32::MAX, MAX_DELTA_TICKS)] {
            let mut buf = MockRegBuffer([SENTINEL; MOCK_REG_BYTES / size_of::<u32>()]);
            // Channel frame starts at word 4: VALUE=4 (+0x0), CONTROL=5 (+0x4), COMPARATOR=6 (+0x8).
            // SAFETY: `buf` is 16-byte-aligned and word 4..7 spans `CHANNEL_REG_SPAN` bytes.
            let bank = unsafe {
                MmioBank::<u32>::new(
                    buf.0.as_mut_ptr().wrapping_add(4).expose_provenance(),
                    channel_regs::CHANNEL_REG_SPAN,
                )
            };
            // SAFETY: `buf` is ordinary stack memory accessed only through these registers until
            // `arm_hw` returns.
            let val_reg = unsafe { bank.at(channel_regs::TIMER_VALUE) };
            // SAFETY: See `val_reg` above.
            let ctrl_reg = unsafe { bank.at(channel_regs::TIMER_CONTROL) };
            // SAFETY: See `val_reg` above.
            let cmp_reg = unsafe { bank.at(channel_regs::TIMER_COMPARATOR) };

            arm_hw(val_reg, ctrl_reg, cmp_reg, delta_ticks);
            expect_eq!(buf.0[4], 0);
            expect_eq!(buf.0[5], EXPECTED_RUNNING);
            expect_eq!(buf.0[6], expected_cmp);
            expect_true!(
                buf.0.iter().enumerate().all(|(i, &w)| (4..=6).contains(&i) || w == SENTINEL)
            );
        }
    }

    /// Verifies `SstTimerCore` handler install, rollback, arm/disarm, and IRQ callback dispatch.
    #[test]
    fn core_handler_registration_arm_disarm_and_irq_dispatch() {
        struct ReenterCtx {
            timer_ptr: *const (),
            rearm_fn: unsafe fn(*const ()),
            channel_ptr: *const RecordingChannel,
        }
        struct ClearReenter(&'static AtomicPtr<ReenterCtx>);
        impl Drop for ClearReenter {
            fn drop(&mut self) {
                self.0.store(core::ptr::null_mut(), Ordering::Relaxed);
            }
        }

        static TEST_IRQ_HITS: AtomicU32 = AtomicU32::new(0);
        static TEST_CALLBACK_SAW_DISARMED: AtomicBool = AtomicBool::new(false);
        static TEST_REENTER: AtomicPtr<ReenterCtx> = AtomicPtr::new(core::ptr::null_mut());
        fn test_callback() {
            TEST_IRQ_HITS.fetch_add(1, Ordering::Relaxed);
            let ctx = TEST_REENTER.load(Ordering::Relaxed);
            if !ctx.is_null() {
                // SAFETY: `ctx` points to a live stack-allocated `ReenterCtx` on this CPU while
                // `handle_irq` runs with interrupts disabled.
                unsafe {
                    let ctrl = (*(*ctx).channel_ptr).control.get();
                    TEST_CALLBACK_SAW_DISARMED
                        .store(!ctrl.timer_enable() && !ctrl.comparator_trip(), Ordering::Relaxed);
                    ((*ctx).rearm_fn)((*ctx).timer_ptr);
                }
            }
        }
        TEST_IRQ_HITS.store(0, Ordering::Relaxed);
        TEST_CALLBACK_SAW_DISARMED.store(false, Ordering::Relaxed);

        let channel = RecordingChannel::new();
        stack_pin_init!(let timer = SstTimerCore::pin_init(
            FREQ_38_4_MHZ,
            InterruptVector(SPI_135),
            ChannelValueReg(&channel),
            ChannelControlReg(&channel),
            ChannelComparatorReg(&channel),
        ));

        let mut armed_tripped = channel_regs::TimerControl::RUNNING;
        armed_tripped.set_comparator_trip(true);

        // Seed armed+tripped state before unmask failure to verify disarm-before-unmask and
        // handler rollback.
        channel.control.set(armed_tripped);
        let mut disarmed_before_fail_unmask = false;
        expect_true!(
            timer.set_handler_with_unmask(test_callback, |_| {
                let ctrl = channel.control.get();
                disarmed_before_fail_unmask = !ctrl.timer_enable() && !ctrl.comparator_trip();
                Err(Status::INTERNAL)
            }) == Err(Status::INTERNAL)
        );
        expect_true!(disarmed_before_fail_unmask);
        {
            let _irq_guard = InterruptDisableGuard::new();
            timer.handle_irq();
        }
        expect_eq!(TEST_IRQ_HITS.load(Ordering::Relaxed), 0);

        // Re-seed armed+tripped state and verify successful registration disarms before unmasking.
        channel.control.set(armed_tripped);
        let mut disarmed_before_ok_unmask = false;
        let mut unmasked_vec = None;
        expect_true!(
            timer
                .set_handler_with_unmask(test_callback, |v| {
                    let ctrl = channel.control.get();
                    disarmed_before_ok_unmask = !ctrl.timer_enable() && !ctrl.comparator_trip();
                    unmasked_vec = Some(v);
                    Ok(())
                })
                .is_ok()
        );
        expect_true!(disarmed_before_ok_unmask);
        expect_true!(unmasked_vec == Some(InterruptVector(SPI_135)));

        // Duplicate registration is rejected without invoking `unmask`.
        let mut duplicate_unmask_called = false;
        expect_true!(
            timer.set_handler_with_unmask(test_callback, |_| {
                duplicate_unmask_called = true;
                Ok(())
            }) == Err(Status::ALREADY_EXISTS)
        );
        expect_true!(!duplicate_unmask_called);

        /// Re-arms the erased [`SstTimerCore`] from inside `test_callback`.
        ///
        /// # Safety
        ///
        /// `ptr` must point to a live, initialized `SstTimerCore` using the test MMIO register
        /// types on the current stack with interrupts disabled.
        unsafe fn rearm_erased(ptr: *const ()) {
            type Core<'a> =
                SstTimerCore<ChannelValueReg<'a>, ChannelControlReg<'a>, ChannelComparatorReg<'a>>;
            // SAFETY: Caller guarantees `ptr` points to a live `Core<'_>` for this call.
            let timer = unsafe { &*ptr.cast::<Core<'_>>() };
            let _ = timer.arm_deadline(1_000_000, 3_000_000);
        }

        // Verify `handle_irq` disarms/acks a tripped channel and drops `irq_lock` before invoking
        // the callback (allowing re-entrant `arm_deadline`), and `disarm` transitions an
        // armed+tripped channel to idle.
        {
            let _irq_guard = InterruptDisableGuard::new();
            let armed = timer.arm_deadline(1_000_000, 2_000_000);
            expect_eq!(armed, 2_000_000);
            expect_eq!(channel.comparator.get(), 38_400);
            expect_eq!(u32::from(channel.control.get()), 0x13);

            let mut ctx = ReenterCtx {
                timer_ptr: core::ptr::from_ref(timer.as_ref().get_ref()).cast::<()>(),
                rearm_fn: rearm_erased,
                channel_ptr: core::ptr::from_ref(&channel),
            };
            TEST_REENTER.store(&raw mut ctx, Ordering::Relaxed);
            let _clear = ClearReenter(&TEST_REENTER);

            channel.control.set(armed_tripped);
            timer.handle_irq();
            expect_eq!(TEST_IRQ_HITS.load(Ordering::Relaxed), 1);
            expect_true!(TEST_CALLBACK_SAW_DISARMED.load(Ordering::Relaxed));
            // Callback verified channel was disarmed and re-armed it to +2 ms (76_800 ticks).
            expect_true!(channel.control.get().timer_enable());
            expect_eq!(channel.comparator.get(), 76_800);

            channel.control.set(armed_tripped);
            timer.disarm();
            expect_true!(!channel.control.get().timer_enable());
            expect_true!(!channel.control.get().interrupt_enable());
            expect_true!(!channel.control.get().comparator_trip());
        }
    }

    /// Verifies `disarm_and_ack_hw` writes only the channel `TIMER_CONTROL` word.
    #[test]
    fn disarm_writes_only_timer_control_word() {
        const SENTINEL: u32 = 0xa5a5_a5a5;
        // Channel frame starts at word 4; `TIMER_CONTROL` is at `+0x004` (word 5).
        const CTRL_WORD: usize = 5;
        let mut buf = MockRegBuffer([SENTINEL; MOCK_REG_BYTES / size_of::<u32>()]);
        // Seed `TIMER_CONTROL` with armed/tripped bits (`0x17`) to verify full overwrite.
        buf.0[CTRL_WORD] = 0x17;
        // SAFETY: `buf` is 16-byte-aligned and the sub-slice at word 4 spans `CHANNEL_REG_SPAN`
        // bytes for this test's stack frame.
        let channel_bank = unsafe {
            MmioBank::<u32>::new(
                buf.0.as_mut_ptr().wrapping_add(4).expose_provenance(),
                channel_regs::CHANNEL_REG_SPAN,
            )
        };
        // SAFETY: `buf` is ordinary stack memory, which never traps and accepts any written value,
        // and is accessed only through `timer_control` until `disarm_and_ack_hw` returns.
        let timer_control = unsafe { channel_bank.at(channel_regs::TIMER_CONTROL) };
        disarm_and_ack_hw(timer_control);
        expect_eq!(buf.0[CTRL_WORD], 0x0au32);
        expect_true!(buf.0.iter().enumerate().all(|(i, &w)| i == CTRL_WORD || w == SENTINEL));
    }
}
