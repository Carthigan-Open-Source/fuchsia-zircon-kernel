// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
//
// Ported from zircon/kernel/dev/power/moonflower/moonflower-power.cc
//
// Moonflower SoC CPU Power and Performance Driver.
//
// Implements platform power lifecycle operations (reboot, shutdown, CPU on/off)
// and hardware Operating Performance Point (OPP) frequency scaling for the Moonflower SoC.

use crate::arch_rs::arm64::smccc::arm_smccc_smc;
use crate::kernel::types::PAddr;
use crate::pdev_power::{
    ActivePowerLevelConfig, ControlInterface, IdlePowerStateConfig, PdevPowerOps, PowerCpuState,
    PowerDomainConfig, PowerRebootFlags, pdev_register_power, power_management_boot_boost_enabled,
    power_management_register_domains, power_management_rppm_enabled,
    power_management_set_rate_limits,
};
use crate::psci::{
    psci_cpu_off, psci_cpu_on, psci_get_cpu_state, psci_system_off, psci_system_reset2_raw,
};
use core::sync::atomic::{AtomicPtr, Ordering};
use debug::dprintf;
use regio::{MmioBank, Offset, RwSafe};
#[cfg(ktest)]
use unittest as _;
use zx_status::Status;

/// Download/debug mode that is entered after a warm reset.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MoonflowerDownloadMode {
    NoDump = 0x00,
    #[allow(dead_code)]
    Edl = 0x01,
    #[allow(dead_code)]
    FullDump = 0x10,
    #[allow(dead_code)]
    MiniDump = 0x20,
}

const MOONFLOWER_DOWNLOAD_MODE_ADDR: u64 = 0x003d_3000;
const VENDOR_SPECIFIC_WARM_RESET_TYPE: u32 = 0x8000_0000;

const TZ_CONFIG_HW_FOR_RAM_DUMP_FUNC_ID: u32 = 0xc200_0109;
const TZ_CONFIG_HW_FOR_RAM_DUMP_PARAM_ID: u64 = 0x2;
const TZ_IO_ACCESS_WRITE_FUNC_ID: u32 = 0xc200_0502;
const TZ_IO_ACCESS_WRITE_PARAM_ID: u64 = 0x2;

const POWER_DOMAIN_COUNT: usize = 1;
const DOMAIN_ID: u32 = 0;
const MAX_OPP_INDEX: u64 = 3;

// Register offset within the MMIO bank
const OPP_INDEX_OFFSET: Offset<u32, RwSafe> = Offset::new(0x920);
const OPP_REG_PHYS_BASE: PAddr = PAddr(0x0f52_1000);
const OPP_BANK_SIZE: usize = 0x1000;

static OPP_REG_BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());

/// Configures hardware for reboot/shutdown via Qualcomm TZ SMC call.
fn configure_hw_for_shutdown() {
    const DISABLE_WATCHDOG_DEBUG: u64 = 1;
    const BOOT_PARTITION_SELECT: u64 = 0;
    // SAFETY: `MOONFLOWER_POWER_OPS` is registered only via `moonflower_power_init_early`, whose
    // safety contract requires Moonflower hardware where EL3 implements the fixed Qualcomm TZ SiP
    // call `TZ_CONFIG_HW_FOR_RAM_DUMP_FUNC_ID` without violating Rust memory safety.
    let r = unsafe {
        arm_smccc_smc(
            TZ_CONFIG_HW_FOR_RAM_DUMP_FUNC_ID,
            TZ_CONFIG_HW_FOR_RAM_DUMP_PARAM_ID,
            DISABLE_WATCHDOG_DEBUG,
            BOOT_PARTITION_SELECT,
            0,
            0,
            0,
            0,
        )
    }
    .x0 as i64;
    if r != 0 {
        dprintf!(INFO, "POWER: Failed to configure moonflower for shutdown/reboot: {}\n", r);
    }
}

/// Sets the RAM dump download mode via Qualcomm TZ SMC call.
fn set_download_mode(mode: MoonflowerDownloadMode) {
    let val = mode as u32;
    // SAFETY: `MOONFLOWER_POWER_OPS` is registered only via `moonflower_power_init_early`, whose
    // safety contract requires Moonflower hardware where EL3 implements the fixed Qualcomm TZ SiP
    // call `TZ_IO_ACCESS_WRITE_FUNC_ID` writing to `MOONFLOWER_DOWNLOAD_MODE_ADDR` without
    // violating Rust memory safety.
    let r = unsafe {
        arm_smccc_smc(
            TZ_IO_ACCESS_WRITE_FUNC_ID,
            TZ_IO_ACCESS_WRITE_PARAM_ID,
            MOONFLOWER_DOWNLOAD_MODE_ADDR,
            u64::from(val),
            0,
            0,
            0,
            0,
        )
    }
    .x0 as i64;
    if r != 0 {
        dprintf!(INFO, "POWER: Failed to set moonflower download mode to {:#x}: {}\n", val, r);
    }
}

/// Reboots the Moonflower platform via PSCI warm reset call.
extern "C" fn moonflower_reboot(flags: PowerRebootFlags) -> Result<(), Status> {
    dprintf!(INFO, "Moonflower reboot: flags {:#x}\n", flags as u32);
    set_download_mode(MoonflowerDownloadMode::NoDump);
    configure_hw_for_shutdown();
    psci_system_reset2_raw(VENDOR_SPECIFIC_WARM_RESET_TYPE, 0)
}

/// Shuts down the Moonflower platform via PSCI system off call.
extern "C" fn moonflower_shutdown() -> Result<(), Status> {
    configure_hw_for_shutdown();
    psci_system_off()
}

/// Powers off the calling CPU core via PSCI CPU off call.
extern "C" fn moonflower_cpu_off() -> Result<(), Status> {
    psci_cpu_off()
}

/// Powers on the CPU core with the specified hardware ID via PSCI CPU on call.
extern "C" fn moonflower_cpu_on(hw_cpu_id: u64, entry: u64, context: u64) -> Result<(), Status> {
    // SAFETY: `PdevPowerOps::cpu_on` callers (via `power_cpu_on`) supply the kernel secondary
    // entry physical address and bootstrap context (or operator-authorized console arguments).
    unsafe { psci_cpu_on(hw_cpu_id, entry, context) }
}

/// Retrieves the current power state of the specified CPU core via PSCI.
extern "C" fn moonflower_get_cpu_state(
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

/// Helper function to construct a `regio::MmioBank` for the OPP index register.
fn get_opp_bank() -> Option<MmioBank<u32>> {
    let base = OPP_REG_BASE.load(Ordering::Acquire);
    if base.is_null() {
        return None;
    }
    // SAFETY: `OPP_REG_BASE` is mapped into kernel address space during early boot
    // and remains mapped for the kernel's lifetime.
    Some(unsafe { MmioBank::new(base.expose_provenance(), OPP_BANK_SIZE) })
}

/// Sets the active Operating Performance Point (OPP) for the specified domain.
extern "C" fn moonflower_opp_set(domain_id: u32, opp: u64) -> Result<(), Status> {
    let Some(bank) = get_opp_bank() else {
        return Err(Status::BAD_STATE);
    };
    if domain_id != DOMAIN_ID || opp > MAX_OPP_INDEX {
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: `OPP_INDEX_OFFSET` names the OPP index register, accesses to which never trap and
    // to which any written value is sound.
    let reg = unsafe { bank.at(OPP_INDEX_OFFSET) };
    reg.write((MAX_OPP_INDEX - opp) as u32);
    Ok(())
}

/// Retrieves the active Operating Performance Point (OPP) for the specified domain.
extern "C" fn moonflower_opp_get(domain_id: u32, out_opp: *mut u64) -> Result<(), Status> {
    if out_opp.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let Some(bank) = get_opp_bank() else {
        return Err(Status::BAD_STATE);
    };
    if domain_id != DOMAIN_ID {
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: `OPP_INDEX_OFFSET` names the OPP index register, accesses to which never trap and
    // to which any written value is sound.
    let reg = unsafe { bank.at(OPP_INDEX_OFFSET) };
    let raw_val = reg.read();
    // SAFETY: `out_opp` was checked non-null.
    unsafe {
        *out_opp = MAX_OPP_INDEX.saturating_sub(raw_val as u64);
    }
    Ok(())
}

/// Retrieves the number of supported OPP control domains.
extern "C" fn moonflower_opp_get_domain_count(out_count: *mut usize) -> Result<(), Status> {
    if out_count.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `out_count` was checked non-null.
    unsafe {
        *out_count = POWER_DOMAIN_COUNT;
    }
    Ok(())
}

static MOONFLOWER_POWER_OPS: PdevPowerOps = PdevPowerOps {
    reboot: Some(moonflower_reboot),
    shutdown: Some(moonflower_shutdown),
    cpu_off: Some(moonflower_cpu_off),
    cpu_on: Some(moonflower_cpu_on),
    get_cpu_state: Some(moonflower_get_cpu_state),
    opp_set: Some(moonflower_opp_set),
    opp_get: Some(moonflower_opp_get),
    opp_get_domain_count: Some(moonflower_opp_get_domain_count),
    system_resume: None,
    system_suspend: None,
};

/// Early initialization hook for Moonflower power management and OPP register bank.
///
/// # Safety
///
/// Must only be called on Moonflower hardware, where EL3 implements the Qualcomm TZ SiP calls
/// used by this driver and `OPP_REG_PHYS_BASE` maps the Moonflower OPP register block.
pub unsafe fn moonflower_power_init_early() {
    dprintf!(INFO, "POWER: registering moonflower power hooks\n");
    // Retrieves the mapped virtual address for the OPP peripheral block.
    let vaddr = crate::arch_rs::arm64::periph_paddr_to_vaddr(OPP_REG_PHYS_BASE)
        .map_or(core::ptr::null_mut(), |v| core::ptr::with_exposed_provenance_mut::<u32>(v.0));
    OPP_REG_BASE.store(vaddr, Ordering::Release);

    let mut current_opp = 0u64;
    let opp_res = moonflower_opp_get(DOMAIN_ID, &mut current_opp);
    if opp_res.is_ok() {
        dprintf!(INFO, "POWER: current opp {}\n", current_opp);
    } else {
        dprintf!(INFO, "POWER: current opp -1\n");
    }

    pdev_register_power(&MOONFLOWER_POWER_OPS);
}

/// Initializes Moonflower power domain and energy model for the kernel scheduler.
pub fn moonflower_power_init() {
    if !power_management_rppm_enabled() {
        dprintf!(INFO, "POWER: Moonflower energy model registration disabled by boot option\n");
        return;
    }

    dprintf!(INFO, "POWER: initializing moonflower power domain\n");

    let idle_states = [IdlePowerStateConfig::ARM_WFI];

    let active_levels = [
        ActivePowerLevelConfig {
            options: 0,
            processing_rate: 360,
            frequency_khz: 614_400,
            active_power_nw: 20_000_000,
            static_power_nw: 0,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 3,
            diagnostic_name: "LowSVS",
        },
        ActivePowerLevelConfig {
            options: 0,
            processing_rate: 506,
            frequency_khz: 864_000,
            active_power_nw: 31_000_000,
            static_power_nw: 0,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 2,
            diagnostic_name: "SVS",
        },
        ActivePowerLevelConfig {
            options: 0,
            processing_rate: 798,
            frequency_khz: 1_363_200,
            active_power_nw: 66_000_000,
            static_power_nw: 0,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 1,
            diagnostic_name: "Nominal",
        },
        ActivePowerLevelConfig {
            options: 0,
            processing_rate: 1000,
            frequency_khz: 1_708_800,
            active_power_nw: 102_000_000,
            static_power_nw: 0,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 0,
            diagnostic_name: "Turbo",
        },
    ];

    let domain_config = [PowerDomainConfig {
        domain_id: 0,
        cpu_mask: 0xf,
        active_levels: &active_levels,
        idle_states: &idle_states,
        active_transitions: &[],
    }];

    if let Err(status) = power_management_register_domains(&domain_config) {
        dprintf!(
            CRITICAL,
            "POWER: Failed to register moonflower power domain: {}\n",
            status.into_raw()
        );
        return;
    }

    dprintf!(INFO, "POWER: Registered moonflower power domain\n");

    // When boot boosting is enabled, set default boot performance limits matching boot OPP (Turbo,
    // 1000 rate) to ensure responsive boot performance and prevent the system from dropping to
    // lower OPPs until boot completes and userspace enables the full range of OPPs.
    if power_management_boot_boost_enabled()
        && let Err(status) = power_management_set_rate_limits(domain_config[0].cpu_mask, 1000, 1000)
    {
        dprintf!(
            CRITICAL,
            "POWER: Failed to set moonflower boot performance limits: {}\n",
            status.into_raw()
        );
    }
}

/// In-kernel unit tests for the Moonflower power driver.
#[cfg(ktest)]
#[unittest::suite(name = "moonflower_power")]
mod tests {
    use super::{DOMAIN_ID, OPP_REG_BASE, Ordering};
    use unittest::{assert_eq, assert_err, assert_ok};
    use zx_status::Status;

    /// Tests that passing a null output pointer to get_cpu_state returns INVALID_ARGS.
    #[test]
    fn test_moonflower_get_cpu_state_null_arg() {
        assert_err!(
            super::moonflower_get_cpu_state(0, core::ptr::null_mut()),
            Status::INVALID_ARGS
        );
    }

    /// Tests opp_get_domain_count.
    #[test]
    fn test_moonflower_opp_get_domain_count() {
        assert_err!(
            super::moonflower_opp_get_domain_count(core::ptr::null_mut()),
            Status::INVALID_ARGS
        );

        let mut count = 0usize;
        assert_ok!(super::moonflower_opp_get_domain_count(&mut count));
        assert_eq!(count, 1);
    }

    /// Tests opp_get and opp_set with mock backing register bank.
    #[test]
    fn test_moonflower_opp_get_set() {
        let mut mock_reg_bank = [0u32; 1024];
        let old_base = OPP_REG_BASE.swap(mock_reg_bank.as_mut_ptr(), Ordering::SeqCst);

        // Test OPP 0 -> register value should be MAX_OPP_INDEX (3) - 0 = 3
        assert_ok!(super::moonflower_opp_set(DOMAIN_ID, 0));
        // Index for offset 0x920 is 0x920 / 4 = 584
        assert_eq!(mock_reg_bank[0x920 / 4], 3);

        let mut opp = 0u64;
        assert_ok!(super::moonflower_opp_get(DOMAIN_ID, &mut opp));
        assert_eq!(opp, 0);

        // Test OPP 2 -> register value should be 3 - 2 = 1
        assert_ok!(super::moonflower_opp_set(DOMAIN_ID, 2));
        assert_eq!(mock_reg_bank[0x920 / 4], 1);

        assert_ok!(super::moonflower_opp_get(DOMAIN_ID, &mut opp));
        assert_eq!(opp, 2);

        // Test Out of bounds domain
        assert_err!(super::moonflower_opp_set(1, 0), Status::INVALID_ARGS);
        assert_err!(super::moonflower_opp_get(1, &mut opp), Status::INVALID_ARGS);

        // Test Out of bounds OPP index
        assert_err!(super::moonflower_opp_set(DOMAIN_ID, 4), Status::INVALID_ARGS);

        // Restore original base pointer
        OPP_REG_BASE.store(old_base, Ordering::SeqCst);
    }
}
