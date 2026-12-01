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
//! consumer arms the channel).

mod registers;

use core::ffi::c_void;
use core::pin::Pin;
use core::ptr::{self, with_exposed_provenance, with_exposed_provenance_mut};

use debug::dprintf;
use lazy_init::{AtomicCheck, LazyInit};
use libarch::arm64::device_memory_barrier;
use regio::traits::{ReadReg, RwSafeReg};
use regio::{Mmio, MmioBank, MmioPtr, Ro, RwSafe};
use zx_types::ZX_RSRC_KIND_MMIO;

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
};
use crate::root_resource_filter::root_resource_filter_add_deny_region;

/// Minimum GIC Shared Peripheral Interrupt (SPI) vector number (`INTID 32`).
const MIN_SPI_VECTOR: u32 = 32;

/// Maximum GIC Shared Peripheral Interrupt (SPI) vector number (`INTID 1019`; `1020..=1023` are
/// architectural special/spurious INTIDs).
const MAX_SPI_VECTOR: u32 = 1019;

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

/// Disables counting, masks `INTERRUPT_ENABLE`, and writes `COMPARATOR_RESET` (W1C) to clear
/// `COMPARATOR_TRIP` on `control`, then reads back `TIMER_CONTROL` so the posted `Device-nGnRE`
/// write reaches the SST endpoint before ordering against GIC EOI.
#[inline]
fn disarm_and_ack_hw(control: &impl RwSafeReg<channel_regs::TimerControl>) {
    control.write(channel_regs::TimerControl::DISARM_AND_CLEAR);
    let _ = control.read();
    device_memory_barrier();
}

/// Spinlock-synchronized SST oneshot wakeup timer instance parameterized over `TIMER_CONTROL` access.
#[ksync::guarded]
struct SstTimerCore<
    Reg: RwSafeReg<channel_regs::TimerControl> = Mmio<channel_regs::TimerControl, u32, RwSafe>,
> {
    #[guarded_by(irq_lock)]
    timer_control: Reg,

    #[mutex]
    irq_lock: ksync::KMutex<crate::ksync_kernel::TrackedSpinlock>,
}

impl<Reg: RwSafeReg<channel_regs::TimerControl>> SstTimerCore<Reg> {
    fn pin_init(timer_control: Reg) -> impl pin_init::PinInit<Self> {
        pin_init::pin_init!(Self {
            timer_control: ksync::KCell::new(timer_control),
            irq_lock <- crate::ksync_kernel::KSpinlock::init(),
        })
    }

    /// Hard-IRQ handler entry point invoked with interrupts disabled.
    ///
    /// Writes `COMPARATOR_RESET` (W1C) to clear `COMPARATOR_TRIP` and disables the channel so a
    /// spurious or latched level-high SPI line deasserts before GIC EOI.
    fn handle_irq(&self) {
        debug_assert!(ints_disabled());
        ksync::lock!(let guard = self.lock_irq_lock_policy::<NoIrqSavePolicy>());
        disarm_and_ack_hw(guard.timer_control());
    }
}

static SST_TIMER: LazyInit<SstTimerCore, AtomicCheck> = LazyInit::uninit();

extern "C" fn sst_irq_handler_thunk(_cookie: *mut c_void) {
    SST_TIMER.get().handle_irq();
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
    let global_bank = MmioBank::new(
        unsafe { MmioPtr::<u32, Ro>::new(with_exposed_provenance(virt_base)) },
        global_regs::GLOBAL_REG_SPAN,
    );
    // SAFETY: `global_bank` wraps a valid, mapped `GLOBAL_REG_SPAN`-byte region covering both
    // `ID_PART_NUM` (`+0x000`) and `ID_CONFIG` (`+0x008`).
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
    // contiguously mapped peripheral block validated above, and writing 32-bit values to the channel
    // CSRs cannot violate memory safety.
    let channel_bank = MmioBank::new(
        unsafe {
            MmioPtr::<u32, RwSafe>::new(with_exposed_provenance_mut(
                virt_base + validated.channel_offset,
            ))
        },
        channel_regs::CHANNEL_REG_SPAN,
    );
    // SAFETY: `channel_regs::TIMER_CONTROL` (`+0x004`) is 4-byte aligned and within the mapped
    // `CHANNEL_REG_SPAN` region above.
    let timer_control = unsafe { channel_bank.at(channel_regs::TIMER_CONTROL) };
    disarm_and_ack_hw(&timer_control);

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
    // accessed before `register_permanent_int_handler` publishes the IRQ thunk below.
    let Ok(()) =
        unsafe { Pin::static_ref(&SST_TIMER).init_pin(SstTimerCore::pin_init(timer_control)) };

    // SAFETY: `SST_TIMER` is pin-initialized in `'static` storage with `AtomicCheck` (`Release`
    // visible to `SST_TIMER.get()` in `sst_irq_handler_thunk`), the channel hardware was disarmed
    // above, and the active interrupt controller is registered with `vector` valid and masked. Keep
    // `vector` masked at the GIC until a wakeup consumer arms the channel.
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

    use pin_init::stack_pin_init;
    use regio::traits::{ReadReg, SafeWriteReg};
    use regio::{MmioBank, MmioPtr, Ro, RwSafe};
    use unittest::{expect_eq, expect_true, unwrap_some};

    use super::{
        ConfigError, MAX_CHANNELS, SstTimerCore, channel_regs, disarm_and_ack_hw, global_regs,
        validate_global_id_regs, validate_static_config,
    };
    use crate::arch_rs::InterruptDisableGuard;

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
            // SAFETY: `buf` spans `MOCK_REG_BYTES >= GLOBAL_REG_SPAN` bytes with all words
            // initialized above before reading.
            let global_bank = MmioBank::new(
                unsafe { MmioPtr::<u32, Ro>::new(buf.0.as_ptr()) },
                global_regs::GLOBAL_REG_SPAN,
            );
            // SAFETY: `ID_PART_NUM` and `ID_CONFIG` lie within `MOCK_REG_BYTES`.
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

        let irq_reg = RecordingControlReg::new();
        irq_reg.value.set(armed_tripped);
        stack_pin_init!(let timer = SstTimerCore::pin_init(&irq_reg));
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
        let channel_bank = MmioBank::new(
            unsafe { MmioPtr::<u32, RwSafe>::new(buf.0.as_mut_ptr().add(4)) },
            channel_regs::CHANNEL_REG_SPAN,
        );
        // SAFETY: `TIMER_CONTROL` (`+0x004`) is 4-byte aligned and within `CHANNEL_REG_SPAN`.
        let timer_control = unsafe { channel_bank.at(channel_regs::TIMER_CONTROL) };
        disarm_and_ack_hw(&timer_control);
        expect_eq!(buf.0[CTRL_WORD], 0x0au32);
        expect_true!(buf.0.iter().enumerate().all(|(i, &w)| i == CTRL_WORD || w == SENTINEL));
    }
}
