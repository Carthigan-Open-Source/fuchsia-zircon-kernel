// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Designed model-test sequences which are specific to SMMUv2.
//!
//! The sequences in `common::test_model::sequences` are written against the version-neutral
//! `SmmuUnderTest` trait and will run unchanged against an SMMUv3 backend. The ones here need
//! SMMUv2 concepts (identification register variations, bootloader-configured stream match
//! register groups and context banks, the SMMUv2 fault registers and their interrupts) and so are
//! written against [`SmmuV2UnderTest`].

use debug::dprintf;
use zx_status::Status;

use super::smmu::SmmuV2;
use super::test_model::{
    DEFAULT_RUST_MODEL_MMIO_PHYS, RustSmmuV2Harness, SimHardwareConfig, SmmuV2UnderTest,
};
use crate::arm_smmu::common::constants::{
    ArmSmmuMode, IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE,
    PAGE_SIZE_USIZE,
};
use crate::arm_smmu::common::test_model::sequences::{seq_check, seq_check_eq, seq_try};
use crate::arm_smmu::common::test_model::{DmaFaultType, DmaTranslationResult, SmmuUnderTest};
use crate::arm_smmu::common::{SmmuEnv, zx_iommu_desc_arm_smmu_t};

/// `S2CR.TYPE` architectural encoding for `Translation` (`0`).
const S2CR_TYPE_TRANSLATION: u32 = 0;
/// `S2CR.TYPE` architectural encoding for `Bypass` (`1`).
const S2CR_TYPE_BYPASS: u32 = 1;
/// `CBAR.TYPE` architectural encoding for `S1TranslateS2Bypass` (`1`).
const CBAR_TYPE_S1T_S2BYPASS: u32 = 1;

// ============================================================================
// 1. Designed ("White-Box") Sequence: Init, IDR Validation, & Global Config
// ============================================================================

/// Exercises SMMU mode string parsing, IDR0/IDR7 architectural capability validation, global
/// initialization, duplicate `Create`/`Fetch` rejection, and unidentified-stream faulting.
pub fn run_designed_init_and_global_config(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedInitAndGlobalConfig\n", sut.backend_name());
    sut.reset_default("enforced");

    // 1a. Verify mode string validation & parsing through the backend under test.
    // SAFETY: All C-string literals passed below are NUL-terminated static C strings.
    unsafe {
        seq_check!(sut.validate_mode_cstr(c"enforced".as_ptr()));
        seq_check!(sut.validate_mode_cstr(c"passthru,0x9000000=enforced".as_ptr()));
        seq_check!(!sut.validate_mode_cstr(c"invalid_mode".as_ptr()));
        seq_check_eq!(
            sut.get_mode_cstr(c"passthru,0x9000000=enforced".as_ptr(), Some(0x900_0000)),
            Some(ArmSmmuMode::Enforced)
        );
    }

    // 1b. `SMMU_IDR7` holds the implementation's revision, not the architecture's version, and
    // decides nothing: an SMMUv2 is used whatever it reads there. (An MMU-500 at r0p0 reads 0,
    // and the driver once refused anything but 2.)
    for revision in [0, 1, 3] {
        let cfg = SimHardwareConfig { major_version: revision, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(sut.verify_invariants());
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
    }

    // 1c. Reject SMMU without stream matching support (IDR0.SMS == 0).
    {
        let no_sms = SimHardwareConfig { sms: false, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", no_sms);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
    }

    // 1d.1. Reject SMMU without dedicated interrupt per context bank (IDR0.NUMIRPT != 1).
    {
        let bad_irpt = SimHardwareConfig { numirpt: 2, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", bad_irpt);
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
    }

    // 1d.2. Reject SMMU which only has the AArch32 translation formats (IDR2.PTFSv8_4kB == 0),
    // in the modes which set up context banks, without having written anything to it. In
    // disabled mode nothing is set up, and it does not matter.
    {
        let aarch32_only = SimHardwareConfig { aarch64_4kb: false, ..SimHardwareConfig::default() };
        for mode in ["enforced", "passthru"] {
            sut.reset_with_config(mode, aarch32_only);
            let cr0 = sut.read_gr0_cr0();
            seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_with_config("disabled", aarch32_only);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        sut.destroy_smmu();
    }

    // 1d.3. Reject SMMU reporting architectural-reserved SMRG or context bank counts (> 128).
    {
        for bad_counts in [
            SimHardwareConfig { num_smrg: 129, ..SimHardwareConfig::default() },
            SimHardwareConfig { num_cb: 129, ..SimHardwareConfig::default() },
        ] {
            sut.reset_with_config("enforced", bad_counts);
            seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
            seq_check!(!sut.has_hazard());
        }
    }

    // 1d.4. Peripheral map covers GR0 page 0, but stops short of `2 * reg_size`: refused with
    // `NO_RESOURCES` in active modes (nothing written); in `disabled` mode `init` performs no
    // MMIO reads at boot (so no boot warning) and the short frame is noticed lazily by `dumpregs`.
    {
        let short_frame = SimHardwareConfig {
            mapped_mmio_size_override: Some(0x4000),
            ..SimHardwareConfig::default()
        };
        for mode in ["enforced", "passthru"] {
            sut.reset_with_config(mode, short_frame);
            let cr0 = sut.read_gr0_cr0();
            seq_check_eq!(sut.create_smmu(), Err(Status::NO_RESOURCES));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_with_config("disabled", short_frame);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().register_access_count(), 0);
        sut.console_dump_regs();
        seq_check!(sut.hw().register_access_count() > 0);
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
    }

    // 1d.5. In `disabled` mode, `SmmuV2::init` performs zero MMIO reads or writes at boot, and
    // `smmuv2 dumpregs` discovers the register page layout lazily while powered (both before and
    // after a power cycle, for both 4 KiB and 64 KiB register pages).
    for is_64k in [false, true] {
        use crate::arm_smmu::v2::console::ConsoleArg;
        let cfg = SimHardwareConfig { pgshift_is_64k: is_64k, ..SimHardwareConfig::default() };
        sut.reset_with_config("disabled", cfg);
        sut.preconfigure_bootloader_smrg(
            1,
            0x0050,
            0x0000,
            S2CR_TYPE_TRANSLATION,
            2,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            true,
        );
        let before = sut.hw().register_access_count();
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().register_access_count(), before);
        let show_args = [
            ConsoleArg { str_val: "smmuv2", u: 0 },
            ConsoleArg { str_val: "show", u: 0 },
            ConsoleArg { str_val: "all", u: 0 },
        ];
        seq_check_eq!(SmmuV2::console_cmd(&show_args, 0), 0);
        seq_check_eq!(sut.hw().register_access_count(), before);

        sut.console_dump_regs();
        seq_check!(sut.hw().register_access_count() > before);
        seq_check!(!sut.has_hazard());

        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.console_dump_regs();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check_eq!(SmmuV2::console_cmd(&show_args, 0), 0);
        let before_after_reinit = sut.hw().register_access_count();
        sut.console_dump_regs();
        seq_check!(sut.hw().register_access_count() > before_after_reinit);
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
    }

    // 1d.6. Stage-2-only context banks (`IDR0.S2TS != 0 && IDR1.NUMS2CB != 0`) are refused in
    // active modes without writing to hardware and accepted in `disabled` mode; `NUMS2CB != 0`
    // without `IDR0.S2TS` is ignored by the architecture and succeeds.
    {
        let has_s2_cbs = SimHardwareConfig { nums2cb: 2, ..SimHardwareConfig::default() };
        for mode in ["enforced", "passthru"] {
            sut.reset_with_config(mode, has_s2_cbs);
            let cr0 = sut.read_gr0_cr0();
            seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_with_config("disabled", has_s2_cbs);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();

        let nums2cb_without_s2ts =
            SimHardwareConfig { nums2cb: 2, s2p: false, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", nums2cb_without_s2ts);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(sut.verify_invariants());
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
    }

    // 1d'''''. Hardware implementing fewer SMR ID/MASK bits than `IDR0.NUMSIDB` still accepts
    // BTIs whose ID and mask fit in the implemented bits, including across a power-off/power-on
    // replay (`SmmuV2Bti::power_replay`'s `check_smr_honored`).
    {
        let narrow_smr = SimHardwareConfig {
            smr_implemented_mask: Some(0x00ff),
            smr_implemented_id: Some(0x0fff),
            ..SimHardwareConfig::default()
        };
        sut.reset_with_config("enforced", narrow_smr);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti((0x0003 << 16) | 0x0440) else {
            return false;
        };
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());

        // `IDR2.OAS` too narrow to address all system PMM RAM (or reserved `OAS > 5`): refused in
        // `enforced` and `passthru` modes without writing to hardware, accepted in `disabled`
        // mode, and accepted when PMM RAM fits within `1 << oas_bits` (`64 GiB` for `oas == 1`).
        for powered_at_boot in [true, false] {
            let oas36 =
                SimHardwareConfig { oas: 1, powered_at_boot, ..SimHardwareConfig::default() };
            for mode in ["enforced", "passthru"] {
                sut.reset_with_config(mode, oas36);
                let cr0 = if powered_at_boot { Some(sut.read_gr0_cr0()) } else { None };
                SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 37));
                let res = sut.create_smmu();
                SmmuEnv::host_set_max_ram_paddr_exclusive(None);
                seq_check_eq!(res, Err(Status::NOT_SUPPORTED));
                if let Some(cr0) = cr0 {
                    seq_check_eq!(sut.read_gr0_cr0(), cr0);
                } else {
                    seq_check_eq!(sut.hw().off_access_count(), 0);
                }
                seq_check!(!sut.has_hazard());
                seq_check_eq!(sut.pmm_allocated_page_count(), 0);
            }
            sut.reset_with_config("disabled", oas36);
            SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 37));
            let res_disabled = sut.create_smmu();
            SmmuEnv::host_set_max_ram_paddr_exclusive(None);
            seq_check_eq!(res_disabled, Ok(()));
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());

            sut.reset_with_config("enforced", oas36);
            SmmuEnv::host_set_max_ram_paddr_exclusive(Some(1u64 << 36));
            let res_fit = sut.create_smmu();
            SmmuEnv::host_set_max_ram_paddr_exclusive(None);
            seq_check_eq!(res_fit, Ok(()));
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
        }

        for powered_at_boot in [true, false] {
            let reserved_oas =
                SimHardwareConfig { oas: 6, powered_at_boot, ..SimHardwareConfig::default() };
            for mode in ["enforced", "passthru"] {
                sut.reset_with_config(mode, reserved_oas);
                let cr0 = if powered_at_boot { Some(sut.read_gr0_cr0()) } else { None };
                seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
                if let Some(cr0) = cr0 {
                    seq_check_eq!(sut.read_gr0_cr0(), cr0);
                } else {
                    seq_check_eq!(sut.hw().off_access_count(), 0);
                }
                seq_check!(!sut.has_hazard());
                seq_check_eq!(sut.pmm_allocated_page_count(), 0);
            }
            sut.reset_with_config("disabled", reserved_oas);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
        }

        // Also cover a higher 4-bit reserved `IDR2.OAS` encoding (`8`) and the 48-bit limit
        // (`oas: 5`) when PMM RAM extends past `1 << 48`.
        let reserved_oas8 = SimHardwareConfig { oas: 8, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", reserved_oas8);
        let cr0 = sut.read_gr0_cr0();
        seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);

        let oas48 = SimHardwareConfig { oas: 5, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", oas48);
        let cr0 = sut.read_gr0_cr0();
        SmmuEnv::host_set_max_ram_paddr_exclusive(Some((1u64 << 48) + PAGE_SIZE));
        let res48 = sut.create_smmu();
        SmmuEnv::host_set_max_ram_paddr_exclusive(None);
        seq_check_eq!(res48, Err(Status::NOT_SUPPORTED));
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 1e. Successful Init in Enforced mode: verify global TLBGSYNC, CR0, Fetch, and duplicate
    // Create rejection.
    {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(sut.verify_invariants());
        // Boot-time lockdown must skip per-bank `TLBIASID` + `TLBSYNC` waits and issue only the
        // single global `TLBIALLNSNH` + `TLBGSYNC`.
        seq_check_eq!(sut.tlb_sync_count(), 1);
        let global_irq = sut.global_irq_num();
        seq_check!(!sut.is_irq_masked(global_irq));

        // Creating a second SMMU at the same physical base address must fail with ALREADY_BOUND.
        seq_check_eq!(sut.try_create_duplicate_smmu(), Err(Status::ALREADY_BOUND));

        // First FetchSmmu succeeds; second FetchSmmu returns ALREADY_BOUND.
        seq_check_eq!(sut.fetch_smmu(), Ok(true));
        seq_check_eq!(sut.fetch_smmu(), Err(Status::ALREADY_BOUND));
        sut.release_fetched_smmu();

        // Unidentified streams must fault when CR0.CLIENTPD == 0 && CR0.USFCFG == 1.
        seq_check_eq!(
            sut.translate_dma(0x0123, 0x20_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    true
}

// ============================================================================
// 6. Designed ("White-Box") Sequence: Bootloader SMRG & Context Bank Adoption
// ============================================================================

/// Exercises adoption of bootloader-configured SMRGs (both `Bypass` and shared `ContextBank`
/// `SCTLR.M == 0` bypass) and lockdown of non-handoff bootloader SMRGs.
pub fn run_designed_bootloader_adoption<S: SmmuV2UnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedBootloaderAdoption\n", sut.backend_name());

    for &mode_str in &["passthru", "enforced"] {
        sut.reset_default(mode_str);

        // SMRG 0: Bypass mode for SID 0x0042 (in handoff list -> adopted).
        sut.preconfigure_bootloader_smrg(
            0,
            0x0042,
            0x0000,
            S2CR_TYPE_BYPASS,
            0,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            false,
        );
        // SMRG 1 & SMRG 2: Translation mode sharing Context Bank 2 (SCTLR.M=0 bypass) for SIDs
        // 0x0050 and 0x0051 (in handoff list -> both adopted into one BTI).
        sut.preconfigure_bootloader_smrg(
            1,
            0x0050,
            0x0000,
            S2CR_TYPE_TRANSLATION,
            2,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            true,
        );
        sut.preconfigure_bootloader_smrg(
            2,
            0x0051,
            0x0000,
            S2CR_TYPE_TRANSLATION,
            2,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            true,
        );
        // SMRG 3: Active in bootloader for SID 0x0099, but NOT in handoff list -> locked down!
        sut.preconfigure_bootloader_smrg(
            3,
            0x0099,
            0x0000,
            S2CR_TYPE_BYPASS,
            0,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            false,
        );

        // The list names 0x0042 twice: a stream match register group which a second entry also
        // matches must be adopted once.
        seq_check_eq!(sut.create_smmu_with_handoff(&[0x0042, 0x0050, 0x0051, 0x0042]), Ok(()));
        seq_check!(sut.verify_invariants());

        // Adopted SIDs 0x0042, 0x0050, 0x0051 remain active in bypass; non-handoff SID 0x0099 was
        // locked down and faults as an unidentified stream.
        seq_check_eq!(
            sut.translate_dma(0x0042, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0x1234_0000)
        );
        seq_check_eq!(
            sut.translate_dma(0x0050, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0x1234_0000)
        );
        seq_check_eq!(
            sut.translate_dma(0x0051, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0x1234_0000)
        );
        seq_check_eq!(
            sut.translate_dma(0x0099, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );

        // Creating a BTI for an adopted StreamID must return ZX_ERR_ALREADY_EXISTS, while creating
        // a BTI for the locked-down StreamID 0x0099 succeeds!
        seq_check_eq!(sut.create_bti(0x0042), Err(Status::ALREADY_EXISTS));
        seq_check_eq!(sut.create_bti(0x0050), Err(Status::ALREADY_EXISTS));
        seq_check_eq!(sut.create_bti(0x0051), Err(Status::ALREADY_EXISTS));

        let bti_99 = seq_try!(sut.create_bti(0x0099));
        sut.drop_bti(bti_99);

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // When `sCR0.CLIENTPD == 1` on entry (`reset_default` leaves `CLIENTPD = 1`), `SMMU_SMRn.VALID`
    // is architecturally UNKNOWN out of reset and must not be adopted even if a raw `SMR` happens
    // to match a listed handoff StreamID.
    for &mode_str in &["passthru", "enforced"] {
        sut.reset_default(mode_str);
        sut.poke_gr0_smr(0, (1u32 << 31) | 0x0042);

        seq_check_eq!(sut.create_smmu_with_handoff(&[0x0042]), Ok(()));
        seq_check!(sut.verify_invariants());
        seq_check_eq!(
            sut.translate_dma(0x0042, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );

        let bti_42 = seq_try!(sut.create_bti(0x0042));
        sut.drop_bti(bti_42);

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // When `sCR0.CLIENTPD == 0` on entry and a handoff entry (`0x0077`) matches no valid stream
    // match register group, `init` logs a warning and succeeds without adopting that stream.
    for &mode_str in &["passthru", "enforced"] {
        sut.reset_default(mode_str);
        sut.preconfigure_bootloader_smrg(
            0,
            0x0042,
            0x0000,
            S2CR_TYPE_BYPASS,
            0,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            false,
        );

        seq_check_eq!(sut.create_smmu_with_handoff(&[0x0042, 0x0077]), Ok(()));
        seq_check!(sut.verify_invariants());
        seq_check_eq!(
            sut.translate_dma(0x0042, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::ok(0x1234_0000)
        );
        seq_check_eq!(
            sut.translate_dma(0x0077, 0x1234_0000, IOMMU_FLAG_PERM_READ),
            DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
        );
        seq_check_eq!(sut.create_bti(0x0042), Err(Status::ALREADY_EXISTS));
        let bti_77 = seq_try!(sut.create_bti(0x0077));
        sut.drop_bti(bti_77);

        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    true
}

// ============================================================================
// 7. Designed ("White-Box") Sequence: Global & Context Bank Fault IRQ Handling
// ============================================================================

/// Exercises Global Fault IRQ (`GFSR` W1C clear + IRQ mask) and Context Bank Fault IRQ (`CB_FSR`
/// W1C clear + `SCTLR.CFIE` disable + IRQ mask + `BtiMode::Fault` transition + recovery on
/// `ReleaseQuarantine`).
pub fn run_designed_fault_irq_handling<S: SmmuV2UnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedFaultIrqHandling\n", sut.backend_name());
    sut.reset_default("enforced");

    seq_check_eq!(sut.create_smmu(), Ok(()));

    const STREAM_ID: u16 = 0x0066;
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));

    // 7a. Trigger a Global Fault IRQ (USF = bit 1, MULTI = bit 31).
    seq_check!(sut.inject_global_fault_irq(
        (1u32 << 31) | (1u32 << 1),
        0xdead_beef_0000,
        0x3,
        0x0bad
    ));
    // Handler must clear GFSR via W1C and mask the global IRQ.
    seq_check!(sut.is_global_fault_status_cleared());
    let global_irq = sut.global_irq_num();
    seq_check!(sut.is_irq_masked(global_irq));
    seq_check!(sut.verify_invariants());

    // 7b. Trigger a Context Bank Fault IRQ (TF = bit 1, PF = bit 3) on STREAM_ID's CB.
    let Some(cb_ndx) = sut.context_for_stream(u32::from(STREAM_ID)) else {
        return false;
    };
    let cb_irq = sut.base_context_irq_num() + cb_ndx;
    seq_check!(!sut.is_irq_masked(cb_irq));

    seq_check!(sut.inject_context_fault_irq(
        cb_ndx,
        (1u32 << 1) | (1u32 << 3),
        0xfeed_face_0000,
        0x10,
        STREAM_ID
    ));
    // Handler must clear FSR via W1C, clear SCTLR.CFIE (bit 6), mask the CB IRQ, and place the BTI
    // into `BtiMode::Fault`!
    seq_check!(sut.is_context_fault_status_cleared(cb_ndx));
    seq_check!(!sut.is_context_fault_irq_enabled(cb_ndx));
    seq_check!(sut.is_irq_masked(cb_irq));
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());

    seq_check_eq!(
        sut.bti_map_contiguous(bti, 0xd000_0000, 1, 0, PAGE_SIZE, IOMMU_FLAG_PERM_READ, false),
        Err(Status::BAD_STATE)
    );

    // Calling ReleaseQuarantine recovers the BTI from fault mode and re-enables SCTLR.CFIE and
    // unmasks the CB interrupt!
    sut.bti_release_quarantine(bti);
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.is_context_fault_irq_enabled(cb_ndx));
    seq_check!(!sut.is_irq_masked(cb_irq));
    seq_check!(sut.verify_invariants());

    let pmt = seq_try!(sut.bti_map_contiguous(
        bti,
        0xd000_0000,
        1,
        0,
        PAGE_SIZE,
        IOMMU_FLAG_PERM_READ,
        false
    ));
    let q = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));

    // 7c. A device access, rather than an injected syndrome. An access the mapping permits
    // raises nothing.
    seq_check!(
        sut.device_access(u32::from(STREAM_ID), q.device_vaddr + 0x80, IOMMU_FLAG_PERM_READ)
            .is_ok()
    );
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());

    // A write to the read-only mapping is a permission fault. The hardware records it and raises
    // the context interrupt; the handler must clear the status, disable and mask the interrupt,
    // and put the BTI into its fault state, exactly as for the injected fault above.
    seq_check_eq!(
        sut.device_access(u32::from(STREAM_ID), q.device_vaddr + 0x80, IOMMU_FLAG_PERM_WRITE),
        DmaTranslationResult::fault(DmaFaultType::PermissionFault)
    );
    seq_check!(sut.is_context_fault_status_cleared(cb_ndx));
    seq_check!(!sut.is_context_fault_irq_enabled(cb_ndx));
    seq_check!(sut.is_irq_masked(cb_irq));
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());

    sut.bti_release_quarantine(bti);
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());

    // An access to an address with no mapping is a translation fault, reported the same way.
    seq_check_eq!(
        sut.device_access(u32::from(STREAM_ID), q.device_vaddr + 0x10_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::fault(DmaFaultType::TranslationFault)
    );
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());
    sut.bti_release_quarantine(bti);
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());

    sut.pmt_unpin_and_drop(pmt);

    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 8. Designed ("White-Box") Sequence: Fault Reporting After a Quarantine Is Released
// ============================================================================

/// Checks that a BTI released from its fault state reports the next fault, and only the next.
///
/// Two things can go wrong when the fault interrupt is enabled again. Faults recorded while the
/// BTI was in its fault state are still recorded, so the interrupt would fire at once. And a BTI
/// which entered its fault state without a fault interrupt (because a PMT was leaked) has had
/// its context bank's interrupt enable cleared behind the back of the interrupt bookkeeping.
pub fn run_designed_fault_irq_after_quarantine<S: SmmuV2UnderTest>(sut: &mut S) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedFaultIrqAfterQuarantine\n", sut.backend_name());
    const STREAM_ID: u16 = 0x0067;
    const TRANSLATION_FAULT: u32 = 1 << 1;

    for &mode_str in &["enforced", "passthru"] {
        sut.reset_default(mode_str);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
        let Some(cb_ndx) = sut.context_for_stream(u32::from(STREAM_ID)) else {
            return false;
        };
        let cb_irq = sut.base_context_irq_num() + cb_ndx;

        // A fault, then another while the BTI is already in its fault state. The second is
        // recorded by the hardware but cannot be delivered: the handler disabled the interrupt.
        seq_check!(sut.inject_context_fault_irq(cb_ndx, TRANSLATION_FAULT, 0x1000, 0, STREAM_ID));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(!sut.inject_context_fault_irq(cb_ndx, TRANSLATION_FAULT, 0x2000, 0, STREAM_ID));
        seq_check!(!sut.is_context_fault_status_cleared(cb_ndx));

        // Releasing the quarantine discards it. The BTI stays out of its fault state.
        sut.bti_release_quarantine(bti);
        seq_check!(sut.is_context_fault_status_cleared(cb_ndx));
        seq_check!(sut.is_context_fault_irq_enabled(cb_ndx));
        seq_check!(!sut.is_irq_masked(cb_irq));
        seq_check!(sut.verify_invariants());
        seq_check!(!sut.bti_in_fault_state(bti));

        // A PMT is leaked: the BTI enters its fault state with no fault interrupt involved.
        let pmt = seq_try!(sut.bti_map_contiguous(
            bti,
            0xd100_0000,
            1,
            0,
            PAGE_SIZE,
            IOMMU_FLAG_PERM_READ,
            true
        ));
        sut.pmt_leak_and_drop(pmt);
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.verify_invariants());

        // Once released, the fault interrupt must be enabled in the hardware, not only in the
        // driver's bookkeeping, and the next fault must be delivered.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_irq_enabled(cb_ndx));
        seq_check!(!sut.is_irq_masked(cb_irq));
        seq_check!(sut.inject_context_fault_irq(cb_ndx, TRANSLATION_FAULT, 0x3000, 0, STREAM_ID));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb_ndx));
        seq_check!(sut.verify_invariants());

        sut.bti_release_quarantine(bti);

        // An idempotent `release_quarantine` on a healthy BTI must not discard a fault that
        // hardware has latched before its interrupt has been serviced.
        sut.latch_context_fault(cb_ndx, TRANSLATION_FAULT, 0x4000, 0, STREAM_ID);
        seq_check!(!sut.is_context_fault_status_cleared(cb_ndx));
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.is_context_fault_status_cleared(cb_ndx));
        seq_check!(sut.verify_invariants());
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb_ndx));
        seq_check!(!sut.is_context_fault_irq_enabled(cb_ndx));
        seq_check!(sut.is_irq_masked(cb_irq));

        sut.bti_release_quarantine(bti);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

// ============================================================================
// 9. Designed ("White-Box") Sequence: Calls Which Reach a BTI After Its End of Life
// ============================================================================

/// Checks that `SmmuV2Bti`'s public query and quarantine-release methods are harmless once a BTI
/// has reached the end of its life or been orphaned.
///
/// `zx_object_get_info` does not hold off a concurrent close of the last handle, so its queries
/// can reach the driver's BTI after `on_dispatcher_zero_handles` has shut it down, and
/// `SmmuV2Bti::release_quarantine` likewise defends against direct calls after end of life or
/// orphaning. This drives the driver object directly, which is why it takes the harness rather
/// than the trait: a handle which has been dropped cannot be named through the trait.
pub fn run_designed_bti_calls_after_end_of_life(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedBtiCallsAfterEndOfLife\n", sut.backend_name());
    for &mode_str in &["enforced", "passthru"] {
        sut.reset_default(mode_str);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(0x0068));
        // The reference a thread already inside a syscall would hold.
        let Some(racing) = sut.bti_ref(bti).cloned() else {
            return false;
        };
        sut.drop_bti(bti);

        racing.release_quarantine();
        seq_check!(!racing.in_fault_state());
        seq_check_eq!(racing.aspace_size(), 0);
        seq_check_eq!(racing.minimum_contiguity(), PAGE_SIZE);
        seq_check_eq!(racing.pmo_count(), 0);
        seq_check_eq!(racing.quarantine_count(), 0);
        drop(racing);
        seq_check!(sut.verify_invariants());

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // The same race one step earlier: the last handle has gone, but the BTI lives on because a
    // PMT was leaked in passthru mode. The release lost the race, and must leave the BTI as the
    // close left it, denying the device everything. Were it to clear the quarantine, nothing
    // would be left to end the BTI's life, and the device would be back in bypass with no owner.
    const STREAM_ID: u16 = 0x0068;
    sut.reset_default("passthru");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
    let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x6800_0000, 1, 0, PAGE_SIZE, perms, true));
    sut.pmt_leak_and_drop(pmt);
    let Some(racing) = sut.bti_ref(bti).cloned() else {
        return false;
    };
    sut.drop_bti(bti);
    racing.release_quarantine();
    seq_check!(racing.in_fault_state());
    seq_check_eq!(racing.quarantine_count(), 1);
    drop(racing);
    seq_check!(
        sut.translate_dma(u32::from(STREAM_ID), 0x6800_0000, IOMMU_FLAG_PERM_READ).fault
            != DmaFaultType::None
    );
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    let _ = crate::arm_smmu::common::host_env::take_quarantine_warnings();
    true
}

// ============================================================================
// 10. Designed ("White-Box") Sequence: Stream IDs Invalidated From the Debug Console
// ============================================================================

/// Checks that releasing a BTI's quarantine gives it back the streams the debug console's
/// `isids` command took away.
pub fn run_designed_console_invalidated_sids(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedConsoleInvalidatedSids\n", sut.backend_name());
    const STREAM_ID: u16 = 0x0069;
    sut.reset_default("passthru");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(STREAM_ID as u64));
    seq_check_eq!(
        sut.translate_dma(u32::from(STREAM_ID), 0x1234_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::ok(0x1234_0000)
    );

    // What `k smmuv2 isids bti <n>` does: the stream match registers stop matching, so the
    // stream's transactions are no longer this BTI's and fault as unidentified.
    let Some(bti_ref) = sut.bti_ref(bti).cloned() else {
        return false;
    };
    seq_check_eq!(bti_ref.invalidate_sids(), Ok(()));
    seq_check_eq!(
        sut.translate_dma(u32::from(STREAM_ID), 0x1234_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::fault(DmaFaultType::UnmappedStream)
    );

    sut.bti_release_quarantine(bti);
    seq_check_eq!(
        sut.translate_dma(u32::from(STREAM_ID), 0x1234_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::ok(0x1234_0000)
    );
    drop(bti_ref);
    seq_check!(sut.verify_invariants());

    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 11. Designed ("White-Box") Sequence: Debug Console Arguments Which Are Not Numbers
// ============================================================================

/// Checks that a debug console command given something other than a number where it needs one
/// is refused, rather than acting on BTI or SMMU number zero.
pub fn run_designed_console_number_arguments(sut: &mut RustSmmuV2Harness) -> bool {
    use crate::arm_smmu::v2::SmmuV2;
    use crate::arm_smmu::v2::console::ConsoleArg;

    dprintf!(INFO, "[Backend: {}] DesignedConsoleNumberArguments\n", sut.backend_name());
    sut.reset_default("passthru");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(0x006a));
    let run = |tokens: &[(&'static str, u64)]| -> i32 {
        let mut args = [ConsoleArg { str_val: "smmuv2", u: 0 }; 8];
        for (arg, &(str_val, u)) in args[1..].iter_mut().zip(tokens) {
            *arg = ConsoleArg { str_val, u };
        }
        SmmuV2::console_cmd(&args[..tokens.len() + 1], 0)
    };

    // `lock bti foo`: the console parses `foo` as zero, which is this BTI.
    seq_check!(run(&[("lock", 0), ("bti", 0), ("foo", 0)]) != 0);
    seq_check!(!sut.bti_in_fault_state(bti));
    // `isids bti --id 0`: an option where the BTI's number belongs.
    seq_check!(run(&[("isids", 0), ("bti", 0), ("--id", 0), ("0", 0)]) != 0);
    seq_check_eq!(
        sut.translate_dma(0x006a, 0x1234_0000, IOMMU_FLAG_PERM_READ),
        DmaTranslationResult::ok(0x1234_0000)
    );
    // `set 0x100000000` does not fit, and must not be taken as SMMU 0.
    seq_check!(run(&[("set", 0), ("0x100000000", 0x1_0000_0000)]) != 0);
    seq_check!(run(&[("set", 0), ("zero", 0)]) != 0);

    // Options are taken wherever they are written, as `smmuv3` takes them: before the command,
    // between it and its target, and after.
    for tokens in [
        &[("--id", 0), ("0", 0), ("show", 0), ("all", 0)][..],
        &[("show", 0), ("--id", 0), ("0", 0), ("all", 0)],
        &[("show", 0), ("all", 0), ("--id", 0), ("0", 0)],
        &[("show", 0), ("-v", 0), ("all", 0)],
        &[("-v", 0), ("show", 0), ("-pmts", 0), ("bti", 0), ("0", 0)],
        &[("-v", 0), ("--id", 0), ("0", 0), ("show", 0), ("sid", 0), ("0x6a", 0x6a)],
        &[("--id", 0), ("0", 0), ("dumpregs", 0)],
    ] {
        seq_check_eq!(run(tokens), 0);
    }
    // An SMMU which does not exist is still refused, wherever `--id` is; so is `--id` with
    // nothing after it, or given twice.
    seq_check!(run(&[("--id", 0), ("7", 7), ("show", 0), ("all", 0)]) != 0);
    seq_check!(run(&[("show", 0), ("all", 0), ("--id", 0)]) != 0);
    seq_check!(run(&[("--id", 0), ("0", 0), ("show", 0), ("--id", 0), ("0", 0), ("all", 0)]) != 0);
    // And a state-changing command acts on what was named, not on what an option displaced.
    seq_check_eq!(run(&[("--id", 0), ("0", 0), ("isids", 0), ("-v", 0), ("bti", 0), ("0", 0)]), 0);
    sut.spec_mut().set_bti_streams_aborted_by_stream_id(0x006a);
    seq_check!(!sut.translate_dma(0x006a, 0x1234_0000, IOMMU_FLAG_PERM_READ).is_ok());
    sut.bti_release_quarantine(bti);
    seq_check!(sut.verify_invariants());

    // The same commands with numbers work.
    seq_check_eq!(run(&[("set", 0), ("0", 0)]), 0);
    seq_check_eq!(run(&[("lock", 0), ("bti", 0), ("0", 0)]), 0);
    seq_check!(sut.bti_in_fault_state(bti));
    sut.bti_release_quarantine(bti);
    seq_check!(sut.verify_invariants());

    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// 12. Designed ("White-Box") Sequence: Fetching an SMMU Whose Mode Is Overridden
// ============================================================================

/// Checks that whether user mode gets an SMMU or a stub IOMMU follows the SMMU's own mode, when
/// `kernel.arm64.smmu-mode` gives one SMMU a mode different from the default.
pub fn run_designed_fetch_follows_instance_mode(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedFetchFollowsInstanceMode\n", sut.backend_name());

    // Disabled by default, but this SMMU is enforced: it is in use, and must be what is fetched.
    // A stub here would leave its devices with BTIs which program no stream match registers,
    // behind an SMMU which is faulting every unmatched stream.
    sut.reset_default("disabled,0xa000000=enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    // Descriptor length is validated unconditionally, even when SMMUs are disabled by default.
    seq_check!(matches!(SmmuV2::fetch(&[0u8; 7]), Err(Status::INVALID_ARGS)));
    // `SmmuV2::fetch` masks the low 3 bits (`& !7u64`) for legacy `base_address | 1` descriptors,
    // while non-masked offsets (`| 8`) miss the instance and fall back to `Ok(None)` (`StubIommu`)
    // when disabled by default.
    {
        let legacy_lsb = zx_iommu_desc_arm_smmu_t { register_base: sut.hw().mmio_phys_base() | 1 };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const legacy_lsb).cast::<u8>(),
                core::mem::size_of::<zx_iommu_desc_arm_smmu_t>(),
            )
        };
        let Some(bound) = seq_try!(SmmuV2::fetch(bytes)) else {
            return false;
        };
        bound.unbind_user_mode();
        drop(bound);

        let mismatched = zx_iommu_desc_arm_smmu_t { register_base: sut.hw().mmio_phys_base() | 8 };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const mismatched).cast::<u8>(),
                core::mem::size_of::<zx_iommu_desc_arm_smmu_t>(),
            )
        };
        seq_check!(matches!(SmmuV2::fetch(bytes), Ok(None)));
    }
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    // It is now bound, for as long as the reference is held.
    seq_check_eq!(sut.fetch_smmu(), Err(Status::ALREADY_BOUND));
    sut.release_fetched_smmu();
    sut.destroy_smmu();

    // Closing the handle ends the binding, and the SMMU can be bound again: by a component
    // which restarted, say. A BTI made meanwhile is not undone. It goes on working, and
    // whoever binds next cannot have another for its stream ID.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    {
        let legacy_lsb = zx_iommu_desc_arm_smmu_t { register_base: sut.hw().mmio_phys_base() | 1 };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const legacy_lsb).cast::<u8>(),
                core::mem::size_of::<zx_iommu_desc_arm_smmu_t>(),
            )
        };
        let Some(bound) = seq_try!(SmmuV2::fetch(bytes)) else {
            return false;
        };
        bound.unbind_user_mode();
        drop(bound);

        let mismatched = zx_iommu_desc_arm_smmu_t { register_base: sut.hw().mmio_phys_base() | 8 };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const mismatched).cast::<u8>(),
                core::mem::size_of::<zx_iommu_desc_arm_smmu_t>(),
            )
        };
        seq_check!(matches!(SmmuV2::fetch(bytes), Err(Status::NOT_FOUND)));
        // Malformed descriptor length must be rejected with INVALID_ARGS when not disabled by
        // default.
        seq_check!(matches!(SmmuV2::fetch(&[0u8; 7]), Err(Status::INVALID_ARGS)));
    }
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    let kept = seq_try!(sut.create_bti(0x21));
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    let pmt = seq_try!(sut.bti_map_contiguous(kept, 0x9000_0000, 2, 0, 2 * PAGE_SIZE, rw, true));
    sut.release_fetched_smmu();
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    seq_check_eq!(sut.fetch_smmu(), Err(Status::ALREADY_BOUND));
    seq_check_eq!(sut.create_bti(0x21).err(), Some(Status::ALREADY_EXISTS));
    let other = seq_try!(sut.create_bti(0x22));
    let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));
    seq_check!(sut.translate_dma(0x21, addr.device_vaddr, rw).is_ok());
    seq_check!(sut.verify_invariants());
    sut.release_fetched_smmu();
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(kept);
    sut.drop_bti(other);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());

    // A `zx_iommu_create` which fails after the fetch leaves the SMMU as it found it.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    sut.abandon_fetched_smmu();
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    sut.release_fetched_smmu();
    sut.destroy_smmu();

    // Enforced by default, but this SMMU is disabled: user mode gets a stub.
    sut.reset_default("enforced,0xa000000=disabled");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(false));
    sut.destroy_smmu();

    // Disabled by default with no override: a stub, as before.
    sut.reset_default("disabled");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(false));
    sut.destroy_smmu();

    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Designed sequence: a context fault interrupt which is not a fault. The bank's line fires
/// with nothing recorded in the bank's fault status: a spurious interrupt, or one whose fault
/// was dealt with between its being taken and its being looked at. The BTI is not put into
/// fault mode over it, its mappings go on translating, and the next real fault is reported.
pub fn run_designed_context_interrupt_without_fault(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedContextInterruptWithoutFault\n", sut.backend_name());
    const SID: u16 = 0x41;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, rw, true));
        let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));
        let iova = addr.device_vaddr;
        seq_check!(sut.translate_dma(u32::from(SID), iova, rw).is_ok());

        // More than once: the line is listened to again each time.
        for _ in 0..3 {
            seq_check!(sut.hw().fire_context_interrupt_without_fault(cb));
            seq_check!(!sut.bti_in_fault_state(bti));
            seq_check!(!sut.hw().context_line_masked(cb));
            seq_check!(sut.translate_dma(u32::from(SID), iova, rw).is_ok());
            seq_check!(sut.verify_invariants());
        }

        // A fault is still a fault.
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.hw().context_line_masked(cb));
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(sut.verify_invariants());

        sut.pmt_unpin_and_drop(pmt);
        sut.bti_release_quarantine(bti);
        // Re-arming on `FSR == 0` is capped (`MAX_NO_FAULT_REARMS = 4`): four consecutive empty
        // deliveries re-arm the line, and the fifth leaves the vector masked so a stuck line
        // cannot storm the fault worker.
        for _ in 0..4 {
            seq_check!(sut.hw().fire_context_interrupt_without_fault(cb));
            seq_check!(!sut.hw().context_line_masked(cb));
        }
        seq_check!(sut.hw().fire_context_interrupt_without_fault(cb));
        seq_check!(sut.hw().context_line_masked(cb));
        seq_check!(!sut.bti_in_fault_state(bti));
        sut.drop_bti(bti);
        // The bank is nobody's now, and its line is masked: nothing to deliver.
        seq_check!(!sut.hw().fire_context_interrupt_without_fault(cb));
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Designed sequence: an adopted BTI whose context bank receives a spurious (`FSR == 0` aside from
/// `FORMAT`) context fault interrupt re-arms its interrupt line without modifying the bootloader's
/// `SCTLR`, AND pre-latched fault status on non-adopted banks is cleared during `disable_regs`.
pub fn run_designed_adopted_context_interrupt_without_fault(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(
        INFO,
        "[Backend: {}] DesignedAdoptedContextInterruptWithoutFault\n",
        sut.backend_name()
    );
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        // Pre-latch a stale fault on unused context bank 1 before `create_smmu` lockdown to verify
        // `ContextBank::disable_regs` clears `FSR`, `FAR`, `FSYNR0`, and `CBFRSYNRA`.
        sut.latch_context_fault(1, 0x2, 0xdead_beef_0000, 0x7, 0x0099);

        // Bootloader SMRG 0 routes SID 0x0050 through Context Bank 2 (`SCTLR.M == 0` S1 bypass,
        // `VA64 == true`), with a pre-latched stale fault on bank 2 before adoption (`CFIE == 0`)
        // to verify `clear_fault_regs_for_adopt` clears it before enabling `SCTLR.CFIE` and
        // unmasking the bank's interrupt line.
        sut.preconfigure_bootloader_smrg(
            0,
            0x0050,
            0x0000,
            S2CR_TYPE_TRANSLATION,
            2,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            true,
        );
        sut.latch_context_fault(2, 0x2, 0xcafe_babe_0000, 0x3, 0x0050);
        seq_check_eq!(sut.create_smmu_with_handoff(&[0x0050]), Ok(()));
        seq_check!(sut.is_context_fault_status_cleared(1));
        seq_check!(sut.is_context_fault_status_cleared(2));
        seq_check!(sut.is_context_fault_irq_enabled(2));
        seq_check!(!sut.hw().context_line_masked(2));

        // Spurious interrupts on the adopted bank must re-unmask the line and keep `SCTLR.CFIE == 1`
        // so subsequent real faults on the adopted stream remain observable.
        for _ in 0..3 {
            seq_check!(sut.hw().fire_context_interrupt_without_fault(2));
            seq_check!(!sut.hw().context_line_masked(2));
            seq_check!(sut.is_context_fault_irq_enabled(2));
            seq_check_eq!(
                sut.translate_dma(0x0050, 0x1234_0000, IOMMU_FLAG_PERM_READ),
                DmaTranslationResult::ok(0x1234_0000)
            );
            seq_check!(sut.verify_invariants());
        }

        // A real fault on the adopted bank is still caught and masks the line (`SCTLR.CFIE = 0`).
        seq_check!(sut.inject_context_fault_irq(2, 0x2, 0xbad0_0000, 0x1, 0x0050));
        seq_check!(sut.hw().context_line_masked(2));
        seq_check!(!sut.is_context_fault_irq_enabled(2));
        seq_check!(sut.is_context_fault_status_cleared(2));

        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Designed sequence: a context interrupt arriving on an unowned context bank (setting
/// `vec.pending = true` while `vec.bti` is `None`) before a new BTI claims that bank has its stale
/// `pending` bit cleared by `associate_bti_irq`, and `shutdown_context_bank_irq` synchronizes via
/// `in_flight_event` when an interrupt is still in flight for a shutting-down BTI.
pub fn run_designed_unowned_pending_irq_cleared_on_reuse(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedUnownedPendingIrqClearedOnReuse\n", sut.backend_name());
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));

    // Claim and immediately release a BTI to learn which context bank index the allocator hands out
    // first (`cb`).
    let bti_probe = seq_try!(sut.create_bti(0x21));
    let Some(cb) = sut.context_for_stream(0x21) else {
        return false;
    };
    sut.drop_bti(bti_probe);
    seq_check!(sut.hw().context_line_masked(cb));

    // Deliver a late/spurious hard IRQ on unowned `cb` without running `fault_worker` yet, leaving
    // `vec.pending = true` and `fault_worker` queued.
    seq_check!(sut.hw().force_context_irq_handler_only(cb));

    // Before `fault_worker` runs, allocate a new BTI on `cb` (`associate_bti_irq` must clear the
    // stale `pending` bit and unmask the line).
    let bti = seq_try!(sut.create_bti(0x22));
    seq_check_eq!(sut.context_for_stream(0x22), Some(cb));
    let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 1, 0, PAGE_SIZE, rw, true));
    let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));

    // Drain the queued `fault_worker`: the new BTI must NOT have its bank inspected or modified for
    // the pre-association IRQ.
    sut.hw().run_deferred_work();
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(!sut.hw().context_line_masked(cb));
    seq_check!(sut.translate_dma(0x22, addr.device_vaddr, rw).is_ok());
    seq_check!(sut.verify_invariants());

    // Now latch a real fault and fire ONLY the hard IRQ handler so `vec.in_flight == true` and
    // `fault_worker` is queued, then unpin and drop `bti` so `shutdown_context_bank_irq` blocks on
    // `in_flight_event` until `fault_worker` finishes and signals it.
    sut.pmt_unpin_and_drop(pmt);
    sut.latch_context_fault(cb, 0x2, 0xbad0_0000, 0x1, 0x22);
    seq_check!(sut.hw().force_context_irq_handler_only(cb));
    sut.drop_bti(bti);
    seq_check!(sut.is_context_fault_status_cleared(cb));
    seq_check!(sut.hw().context_line_masked(cb));
    seq_check!(sut.verify_invariants());

    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Designed sequence: `fault_worker` caps work at `MAX_FAULTS_PER_DPC_TURN` (`8`) per DPC turn and
/// advances `fault_scan_cursor` circularly so high-index banks (`8..12`) are serviced on the very
/// next turn even when low-index banks (`0..8`) immediately fault again.
pub fn run_designed_fault_worker_bounded_fairness(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedFaultWorkerBoundedFairness\n", sut.backend_name());
    let cfg = SimHardwareConfig { num_cb: 12, ..SimHardwareConfig::default() };
    sut.reset_with_config("enforced", cfg);
    seq_check_eq!(sut.create_smmu(), Ok(()));

    let mut btis = Vec::new();
    let mut cbs = Vec::new();
    for i in 0..12u16 {
        let sid = 0x30 + i;
        let bti = seq_try!(sut.create_bti(sid as u64));
        let Some(cb) = sut.context_for_stream(u32::from(sid)) else {
            return false;
        };
        btis.push((sid, bti));
        cbs.push(cb);
    }
    // Sort `(cb, sid, bti)` by hardware context bank index `0..12`.
    let mut ordered: Vec<(u32, u16, _)> =
        cbs.into_iter().zip(btis).map(|(cb, (sid, bti))| (cb, sid, bti)).collect();
    ordered.sort_by_key(|&(cb, _, _)| cb);
    for (expected_cb, &(cb, _, _)) in ordered.iter().enumerate() {
        seq_check_eq!(cb, expected_cb as u32);
    }

    // Latch faults and trigger ONLY the hard IRQ handlers on all 12 banks simultaneously.
    for &(cb, sid, _) in &ordered {
        sut.latch_context_fault(cb, 0x2, 0xbad0_0000 + u64::from(cb) * PAGE_SIZE, 0x1, sid);
        seq_check!(sut.hw().force_context_irq_handler_only(cb));
    }

    // First DPC turn: delivers exactly 8 faults (`0..8`) and reschedules `fault_worker` with
    // `fault_scan_cursor == 8`.
    seq_check!(sut.hw().run_one_deferred_work());
    for &(cb, _, bti) in &ordered[..8] {
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb));
    }
    for &(cb, _, bti) in &ordered[8..] {
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.is_context_fault_status_cleared(cb));
    }

    // Simulate a continuous storm on low-index banks `0..8` before the second DPC turn runs.
    for &(cb, sid, bti) in &ordered[..8] {
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        sut.latch_context_fault(cb, 0x2, 0xbad1_0000 + u64::from(cb) * PAGE_SIZE, 0x1, sid);
        seq_check!(sut.hw().force_context_irq_handler_only(cb));
    }

    // Second DPC turn: starts at `fault_scan_cursor == 8`, so high-index banks `8..12` are
    // serviced first (along with `0..4`), leaving `4..8` for the third turn.
    seq_check!(sut.hw().run_one_deferred_work());
    for &(_, _, bti) in &ordered[8..] {
        seq_check!(sut.bti_in_fault_state(bti));
    }
    for &(_, _, bti) in &ordered[..4] {
        seq_check!(sut.bti_in_fault_state(bti));
    }
    for &(_, _, bti) in &ordered[4..8] {
        seq_check!(!sut.bti_in_fault_state(bti));
    }

    // Drain the third DPC turn: all 12 banks are now serviced and no further work is queued.
    seq_check!(sut.hw().run_one_deferred_work());
    seq_check!(!sut.hw().run_one_deferred_work());
    for &(cb, _, bti) in &ordered {
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb));
    }
    seq_check!(sut.verify_invariants());

    for &(_, _, bti) in &ordered {
        sut.bti_release_quarantine(bti);
        sut.drop_bti(bti);
    }
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

// ============================================================================
// Power
// ============================================================================

/// `SMMU_sCR0` as the driver programs it, apart from fields it inherits: `CLIENTPD` clear;
/// `GFRE`, `GFIE`, `GCFGFRE`, `GCFGFIE`, `USFCFG`, `VMIDPNE`, `PTM`, `SMCFCFG` set.
const CR0_DRIVER_BITS: u32 =
    (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 21);

/// Checks `prepare_power_off` and `reinit_after_power_on`: that the hardware faults everything
/// from the one until the other has closed the reset state's bypass, that nothing touches a
/// register between them, that whatever was done to a BTI meanwhile is what the hardware does
/// afterwards, and that everything the driver did not choose (what the bootloader left) comes
/// back as it was.
pub fn run_designed_power_off_and_reinit(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedPowerOffAndReinit\n", sut.backend_name());
    const SID_A: u16 = 0x05;
    const SID_B: u16 = 0x1c;
    const SID_C: u16 = 0x29;
    const SID_HANDOFF: u16 = 0x42;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    // The last two with hardware of which the boot data gives the OS only part: 24 of 32 stream
    // match register groups and 6 of 8 context banks. The rest is firmware's.
    for (mode, power_removed, all_ours) in [
        ("enforced", true, true),
        ("enforced", false, true),
        ("passthru", true, true),
        ("passthru", false, true),
        ("enforced", true, false),
        ("passthru", false, false),
    ] {
        let enforced = mode == "enforced";
        let cfg = if all_ours {
            SimHardwareConfig::default()
        } else {
            SimHardwareConfig {
                os_num_smrg: Some(24),
                os_num_cb: Some(6),
                ..SimHardwareConfig::default()
            }
        };
        // The handoff stream's group, and the unused bank whose registers are followed, must be
        // among those the OS is given.
        let (handoff_smrg, spare_cb) = if all_ours { (31, 7) } else { (23, 5) };
        sut.reset_with_config(mode, cfg);
        // A handoff stream which bypasses, in the last stream match register group.
        sut.preconfigure_bootloader_smrg(
            handoff_smrg,
            SID_HANDOFF,
            0,
            S2CR_TYPE_BYPASS,
            0,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            false,
        );
        // What a bootloader or firmware left in the one register of a bank which the driver
        // never writes, the IMPLEMENTATION DEFINED auxiliary control register: of a bank the
        // driver will use and of one it will not.
        let inherited: [(u32, u64, u32); 2] =
            [(0, 0x04, 0x0000_0003), (spare_cb, 0x04, 0x0000_0001)];
        // And in registers it inherits nothing of: `CONTEXTIDR` and a memory attribute
        // register. Each is written whole, with what the driver chose (zero for these two).
        let replaced: [(u32, u64, u32); 2] =
            [(0, 0x34, 0x0000_0042), (spare_cb, 0x3c, 0x0011_2233)];
        for (cb, offset, val) in inherited.into_iter().chain(replaced) {
            sut.hw().poke_cb(cb, offset, val);
        }
        // And in `TCR2` of every bank the driver was given, what it must not keep: hardware
        // updates of the access flag and dirty state on (`HA`, `HD`), a sign extension
        // position (`SEP`) of bit 35, and `TBI0` and `HAD0` set.
        for cb in 0..sut.hw().os_cbs() {
            sut.hw()
                .preset_cb_tcr2(cb, (1 << 10) | (1 << 11) | (0b001 << 15) | (1 << 5) | (1 << 8));
        }
        seq_check_eq!(sut.create_smmu_with_handoff(&[SID_HANDOFF as u32]), Ok(()));
        for cb in 0..sut.hw().os_cbs() {
            let tcr2 = sut.hw().peek_cb(cb, 0x10);
            seq_check_eq!(tcr2 & ((1 << 10) | (1 << 11)), 0);
            seq_check_eq!((tcr2 >> 15) & 0x7, 0b111);
            // The whole register is the driver's: `SEP`, `AS`, and the output size.
            seq_check_eq!(tcr2 & !0x7, (0b111 << 15) | (1 << 4));
        }
        for (cb, offset, _) in replaced {
            seq_check_eq!(sut.hw().peek_cb(cb, offset), 0);
        }
        for (cb, offset, val) in inherited {
            seq_check_eq!(sut.hw().peek_cb(cb, offset), val);
        }
        let (Ok(bti_a), Ok(bti_b)) = (sut.create_bti(SID_A as u64), sut.create_bti(SID_B as u64))
        else {
            return false;
        };
        let pmt_a =
            seq_try!(sut.bti_map_contiguous(bti_a, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true));
        let pmt_b =
            seq_try!(sut.bti_map_contiguous(bti_b, 0xb000_0000, 300, 0, 300 * PAGE_SIZE, rw, true));
        let pmt_b2 =
            seq_try!(sut.bti_map_contiguous(bti_b, 0xc000_0000, 8, 0, 8 * PAGE_SIZE, rw, true));
        let addr_a = seq_try!(sut.pmt_query_address(pmt_a, 0, PAGE_SIZE_USIZE));
        let iova_a = addr_a.device_vaddr;
        seq_check!(sut.verify_invariants());
        seq_check!(sut.translate_dma(u32::from(SID_A), iova_a, rw).is_ok());
        seq_check_eq!(
            sut.translate_dma(u32::from(SID_HANDOFF), 0x5000, rw),
            DmaTranslationResult::ok(0x5000)
        );
        let cr0 = sut.read_gr0_cr0();
        seq_check_eq!(cr0 & 0x1, 0);
        seq_check_eq!(cr0 & CR0_DRIVER_BITS, CR0_DRIVER_BITS);
        let aspace_size = sut.bti_aspace_size(bti_a);

        // Re-initializing hardware which was never prepared is refused, and changes nothing.
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::BAD_STATE));
        seq_check!(sut.verify_invariants());

        // Up to here the driver has read no register it does not also write: boot, and
        // everything a BTI does, make the reads they made before there was a shadow. The
        // registers it only inherits are read when they are about to be lost, and not before.
        seq_check_eq!(sut.hw().inherit_only_reads(), 0);
        let (Some(cb_a), Some(cb_b)) =
            (sut.context_for_stream(u32::from(SID_A)), sut.context_for_stream(u32::from(SID_B)))
        else {
            return false;
        };
        let (irq_a, irq_b) = (sut.base_context_irq_num() + cb_a, sut.base_context_irq_num() + cb_b);
        seq_check!(!sut.is_irq_masked(irq_a));
        seq_check!(!sut.is_irq_masked(irq_b));

        // Prepared: nothing gets through any more, handoff streams included, and no
        // interrupt line is listened to.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        seq_check!(sut.is_irq_masked(irq_a));
        seq_check!(sut.is_irq_masked(irq_b));
        seq_check!(sut.hw().inherit_only_reads() > 0);
        seq_check!(sut.verify_invariants());
        for sid in [SID_A, SID_B, SID_C, SID_HANDOFF] {
            seq_check!(!sut.translate_dma(u32::from(sid), iova_a, rw).is_ok());
        }
        let global_irq = sut.global_irq_num();
        seq_check!(sut.is_irq_masked(global_irq));
        if power_removed {
            sut.hw_power_off();
        }

        // A second request to prepare does nothing; the power may be gone already.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));

        // Everything a BTI's holder can do still works, and none of it touches a register:
        // unpin, pin, create and close a BTI, leak a pin and release the quarantine.
        sut.pmt_unpin_and_drop(pmt_b);
        let pmt_a2 =
            seq_try!(sut.bti_map_contiguous(bti_a, 0xd000_0000, 40, 0, 40 * PAGE_SIZE, rw, true));
        let bti_c = seq_try!(sut.create_bti(SID_C as u64));
        let pmt_c =
            seq_try!(sut.bti_map_contiguous(bti_c, 0xe000_0000, 2, 0, 2 * PAGE_SIZE, rw, true));
        // A BTI reports its address space the same whether or not the hardware has power.
        seq_check_eq!(sut.bti_aspace_size(bti_c), aspace_size);
        sut.pmt_leak_and_drop(pmt_b2);
        seq_check!(sut.bti_in_fault_state(bti_b));
        sut.bti_release_quarantine(bti_b);
        seq_check!(!sut.bti_in_fault_state(bti_b));
        // (Which wants B's fault line unmasked again. It is not, yet.)
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt_c);
        sut.drop_bti(bti_c);
        // Nor does an interrupt on one of its lines.
        sut.hw().fire_spurious_interrupts();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        seq_check!(sut.verify_invariants());
        if !power_removed {
            // Still faulting everything, whatever the BTIs did meanwhile.
            for sid in [SID_A, SID_B, SID_HANDOFF] {
                seq_check!(!sut.translate_dma(u32::from(sid), iova_a, rw).is_ok());
            }
        }

        if power_removed {
            sut.hw_power_on();
            // Between power-on and re-initialization an SMMUv2 lets everything through. Nothing
            // in the kernel can help that: whoever sequences power must keep its devices from
            // DMA until `reinit_after_power_on` has returned.
            seq_check_eq!(
                sut.hw().translate_dma(SID_A, iova_a, rw),
                DmaTranslationResult::ok(iova_a)
            );
            seq_check!(!sut.has_hazard());
        }

        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(!sut.has_hazard());
        // Every register which holds state is what it was (the harness compares each with the
        // driver's shadow), `sCR0` included, with what the driver did not choose of it.
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        seq_check!(sut.is_global_fault_status_cleared());
        seq_check!(!sut.is_irq_masked(global_irq));
        // Each context fault line is as it is wanted now, which is not as it was: A's as
        // before, B's after a quarantine released while the hardware was not in use, and the
        // line of the bank C had and gave back masked. No other line is unmasked.
        seq_check!(!sut.is_irq_masked(irq_a));
        seq_check!(!sut.is_irq_masked(irq_b));
        for cb in 0..sut.hw().hardware_config().num_cb {
            let irq = sut.base_context_irq_num() + cb;
            seq_check!(irq == irq_a || irq == irq_b || sut.is_irq_masked(irq));
        }
        // What the driver inherited and never wrote is back too.
        for (cb, offset, val) in inherited {
            seq_check_eq!(sut.hw().peek_cb(cb, offset), val);
        }
        // What is not ours was not touched, by boot or by the power cycle: neither the
        // registers, nor the interrupt lines of banks we were not given.
        seq_check!(sut.hw().firmware_registers_untouched());
        seq_check_eq!(sut.hw().foreign_line_with_handler(), None);

        // The hardware does what the BTIs now hold: A's old and new pins translate, B's are
        // gone, C is gone, and the handoff stream bypasses again.
        seq_check!(sut.translate_dma(u32::from(SID_A), iova_a, rw).is_ok());
        let addr_a2 = seq_try!(sut.pmt_query_address(pmt_a2, 0, PAGE_SIZE_USIZE));
        seq_check_eq!(
            sut.device_access(u32::from(SID_A), addr_a2.device_vaddr + 0x123, rw),
            sut.spec_translate_dma(u32::from(SID_A), addr_a2.device_vaddr + 0x123, rw)
        );
        seq_check!(sut.translate_dma(u32::from(SID_A), addr_a2.device_vaddr, rw).is_ok());
        seq_check!(!sut.translate_dma(u32::from(SID_C), 0x20_0000, rw).is_ok());
        seq_check_eq!(
            sut.translate_dma(u32::from(SID_HANDOFF), 0x5000, rw),
            DmaTranslationResult::ok(0x5000)
        );
        seq_check_eq!(sut.reinit_after_power_on(), Err(Status::BAD_STATE));

        // Context faults are delivered again, and their BTI enters fault mode.
        if enforced {
            seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
            seq_check!(sut.bti_in_fault_state(bti_a));
            sut.bti_release_quarantine(bti_a);
            seq_check!(sut.verify_invariants());
        }

        // And again, straight away, with nothing done in between.
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        seq_check!(sut.verify_invariants());
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        if enforced {
            seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
            seq_check!(sut.bti_in_fault_state(bti_a));
            sut.bti_release_quarantine(bti_a);
            seq_check!(sut.verify_invariants());
        }

        // A context fault which the hardware has recorded, and whose interrupt has not been
        // taken when the SMMU is prepared for power-off, is not lost with the power: its BTI
        // is in fault mode, as it would have been, and can be released as usual.
        if enforced {
            sut.hw().latch_context_fault(cb_a as usize, 0x2, 0xbad0_0000, 0x1, SID_A);
            seq_check_eq!(sut.prepare_power_off(), Ok(()));
            seq_check!(sut.bti_in_fault_state(bti_a));
            seq_check!(sut.verify_invariants());
            if power_removed {
                sut.hw_power_off();
                sut.hw_power_on();
            }
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            seq_check!(sut.verify_invariants());
            seq_check!(sut.bti_in_fault_state(bti_a));
            seq_check!(sut.is_context_fault_status_cleared(cb_a));
            sut.bti_release_quarantine(bti_a);
            seq_check!(!sut.bti_in_fault_state(bti_a));
            seq_check!(sut.verify_invariants());
            seq_check!(!sut.is_irq_masked(irq_a));
            seq_check!(sut.translate_dma(u32::from(SID_A), iova_a, rw).is_ok());
        }

        // Global faults are delivered again. The handler masks its line for good, as it always
        // has, and a power cycle does not undo that.
        seq_check!(sut.inject_global_fault_irq(0x2, 0xdead_0000, 0x1, 0x77));
        seq_check!(sut.is_global_fault_status_cleared());
        seq_check!(sut.is_irq_masked(global_irq));
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.is_irq_masked(global_irq));
        seq_check!(sut.verify_invariants());

        sut.pmt_unpin_and_drop(pmt_a2);
        sut.pmt_unpin_and_drop(pmt_a);
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti_a);
        sut.drop_bti(bti_b);
        seq_check!(sut.verify_invariants());
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // A BTI which is in fault mode when the power goes is in fault mode when it comes back,
    // and the fault status its bank comes up with is not taken for a new fault.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(SID_A as u64));
    let Some(cb) = sut.context_for_stream(u32::from(SID_A)) else {
        return false;
    };
    seq_check!(sut.inject_stream_fault(u32::from(SID_A)));
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw_power_off();
    sut.hw_power_on();
    seq_check!(!sut.is_context_fault_status_cleared(cb));
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.bti_in_fault_state(bti));
    seq_check!(sut.is_context_fault_status_cleared(cb));
    seq_check!(sut.verify_invariants());
    seq_check!(sut.bti_in_fault_state(bti));
    sut.bti_release_quarantine(bti);
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());

    // Torn down while prepared, and while without power: nothing is written to hardware which
    // is not there, and nothing is left allocated.
    for power_removed in [false, true] {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID_A as u64));
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        if power_removed {
            sut.hw_power_off();
        }
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // A disabled-mode instance is never programmed, whatever it is told about its power.
    sut.reset_default("disabled");
    seq_check!(SmmuV2::find_by_phys_base(DEFAULT_RUST_MODEL_MMIO_PHYS).is_none());
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check!(SmmuV2::find_by_phys_base(DEFAULT_RUST_MODEL_MMIO_PHYS).is_some());
    seq_check!(SmmuV2::find_by_phys_base(DEFAULT_RUST_MODEL_MMIO_PHYS + 0x1000).is_none());
    let cr0 = sut.read_gr0_cr0();
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    seq_check_eq!(sut.read_gr0_cr0(), cr0);
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(sut.read_gr0_cr0(), cr0);
    sut.destroy_smmu();
    seq_check!(SmmuV2::find_by_phys_base(DEFAULT_RUST_MODEL_MMIO_PHYS).is_none());
    seq_check!(sut.verify_invariants());
    true
}

// What an SMMU which is off at boot is put through before and after it is first powered.
fn run_off_at_boot_scenario(
    sut: &mut RustSmmuV2Harness,
    mode: &str,
    cfg: SimHardwareConfig,
) -> bool {
    const SID_A: u16 = 0x05;
    const SID_B: u16 = 0x1c;
    let enforced = mode == "enforced";
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    sut.reset_with_config(mode, SimHardwareConfig { powered_at_boot: false, ..cfg });
    // With a handoff stream ID, which is ignored: nothing ran through an SMMU without power.
    seq_check_eq!(sut.create_smmu_with_handoff(&[0x0042]), Ok(()));
    seq_check_eq!(sut.fetch_smmu(), Ok(true));
    sut.release_fetched_smmu();
    let global_irq = sut.global_irq_num();
    seq_check!(sut.is_irq_masked(global_irq));

    // BTIs, pins, a leaked pin and its quarantine, all before the hardware has been seen.
    let (Ok(bti_a), Ok(bti_b)) = (sut.create_bti(SID_A as u64), sut.create_bti(SID_B as u64))
    else {
        return false;
    };
    seq_check_eq!(sut.create_bti(SID_A as u64), Err(Status::ALREADY_EXISTS));
    let pmt_a = seq_try!(sut.bti_map_contiguous(bti_a, 0xa000_0000, 4, 0, 4 * PAGE_SIZE, rw, true));
    let pmt_b =
        seq_try!(sut.bti_map_contiguous(bti_b, 0xb000_0000, 300, 0, 300 * PAGE_SIZE, rw, true));
    let pmt_b2 =
        seq_try!(sut.bti_map_contiguous(bti_b, 0xc000_0000, 8, 0, 8 * PAGE_SIZE, rw, true));
    sut.pmt_unpin_and_drop(pmt_b);
    sut.pmt_leak_and_drop(pmt_b2);
    seq_check!(sut.bti_in_fault_state(bti_b));
    let provisional_aspace_size = sut.bti_aspace_size(bti_a);
    seq_check_eq!(provisional_aspace_size, if enforced { 1u64 << 32 } else { u64::MAX });
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw().fire_spurious_interrupts();
    seq_check_eq!(sut.hw().off_access_count(), 0);
    seq_check!(!sut.has_hazard());

    // Powered for the first time. Until it is re-initialized, it lets everything through.
    sut.hw_power_on();
    seq_check_eq!(sut.hw().translate_dma(SID_A, 0x9000, rw), DmaTranslationResult::ok(0x9000));
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(!sut.has_hazard());
    // What was built before is in the hardware: every register the driver has a value for
    // holds it, and every mapping is as the reference specification has it.
    seq_check!(sut.verify_invariants());
    let cr0 = sut.read_gr0_cr0();
    seq_check_eq!(cr0 & 0x1, 0);
    seq_check_eq!(cr0 & CR0_DRIVER_BITS, CR0_DRIVER_BITS);
    seq_check!(sut.is_global_fault_status_cleared());
    seq_check!(!sut.is_irq_masked(global_irq));
    // The handoff stream ID was not adopted.
    seq_check!(!sut.translate_dma(0x0042, 0x5000, rw).is_ok());
    let addr_a = seq_try!(sut.pmt_query_address(pmt_a, 0, PAGE_SIZE_USIZE));
    let iova = addr_a.device_vaddr + 0x1234;
    seq_check_eq!(
        sut.device_access(u32::from(SID_A), iova, rw),
        sut.spec_translate_dma(u32::from(SID_A), iova, rw)
    );
    seq_check!(sut.translate_dma(u32::from(SID_A), iova, rw).is_ok());
    seq_check_eq!(sut.context_for_stream(u32::from(SID_A)).is_some(), true);
    let expected_aspace_size = if enforced {
        1u64 << crate::arm_smmu::v2::registers::ubs_bits(cfg.ubs).unwrap().min(48)
    } else {
        u64::MAX
    };
    seq_check_eq!(sut.bti_aspace_size(bti_a), expected_aspace_size);

    // From here on it is an SMMU like any other.
    sut.bti_release_quarantine(bti_b);
    seq_check!(sut.verify_invariants());
    let pmt_b3 =
        seq_try!(sut.bti_map_contiguous(bti_b, 0xd000_0000, 37, 0, 37 * PAGE_SIZE, rw, true));
    seq_check!(sut.verify_invariants());
    if enforced {
        seq_check!(sut.inject_stream_fault(u32::from(SID_B)));
        seq_check!(sut.bti_in_fault_state(bti_b));
        sut.bti_release_quarantine(bti_b);
        seq_check!(sut.verify_invariants());
    }
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.pmt_unpin_and_drop(pmt_b3);
    sut.hw_power_off();
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt_a);
    sut.drop_bti(bti_a);
    sut.drop_bti(bti_b);
    seq_check!(sut.verify_invariants());
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Checks an SMMU which has no power at boot: that it is created, and BTIs are created and
/// used on it, without its registers being touched, from what the boot data says it is; that
/// what was built then is in the hardware once it is powered; and what the boot data's promises
/// limit.
pub fn run_designed_off_at_boot(sut: &mut RustSmmuV2Harness) -> bool {
    use zbi::ArmSmmuV2Flags;
    dprintf!(INFO, "[Backend: {}] DesignedOffAtBoot\n", sut.backend_name());
    let base = SimHardwareConfig::default();
    for (what, cfg) in [
        ("default", base),
        ("64KB register pages", SimHardwareConfig { pgshift_is_64k: true, ..base }),
        ("fewer stream ID bits", SimHardwareConfig { num_sid_bits: 10, ..base }),
        ("promised less than it has", SimHardwareConfig { promise_less: true, ..base }),
        ("32-bit UBS", SimHardwareConfig { ubs: 0, ..base }),
        ("36-bit UBS", SimHardwareConfig { ubs: 1, ..base }),
    ] {
        dprintf!(INFO, "[Backend: {}] off at boot: {}\n", sut.backend_name(), what);
        let ok = run_off_at_boot_scenario(sut, "enforced", cfg)
            && run_off_at_boot_scenario(sut, "passthru", cfg);
        if !ok {
            dprintf!(INFO, "MODEL SEQUENCE FAILURE: off at boot, \"{}\"\n", what);
            return false;
        }
    }

    // What the boot data promised stays the limit, before the instance is powered and after:
    // the default hardware has 15 stream ID bits, 32 stream match register groups and 8
    // context banks, and was promised as 14, 28 and 6.
    let off = SimHardwareConfig { powered_at_boot: false, ..base };
    sut.reset_with_config("enforced", SimHardwareConfig { promise_less: true, ..off });
    seq_check_eq!(sut.create_smmu(), Ok(()));
    for powered in [false, true] {
        if powered {
            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        }
        seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.num_smrgs()), Some(28));
        seq_check_eq!(sut.smmu_ref().map(|smmu| smmu.num_cbs()), Some(6));
        seq_check_eq!(sut.create_bti(0x4000).err(), Some(Status::INVALID_ARGS));
        let mut btis = [None; 6];
        for (i, slot) in btis.iter_mut().enumerate() {
            let bti = seq_try!(sut.create_bti(0x100 + i as u64));
            *slot = Some(bti);
        }
        // Six context banks, six translating BTIs.
        seq_check_eq!(sut.create_bti(0x200).err(), Some(Status::NO_RESOURCES));
        seq_check!(sut.verify_invariants());
        for bti in btis.into_iter().flatten() {
            sut.drop_bti(bti);
        }
        seq_check!(sut.verify_invariants());
    }
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);

    // Off at boot, with the numbers of stream match registers and context banks not given:
    // there is nothing to create BTIs from, and the instance is refused.
    sut.reset_with_config("enforced", off);
    seq_check_eq!(
        sut.create_smmu_with_boot_data(|config| config.num_smr_override = 0),
        Err(Status::INVALID_ARGS)
    );
    seq_check_eq!(
        sut.create_smmu_with_boot_data(|config| config.num_context_banks_override = 0),
        Err(Status::INVALID_ARGS)
    );
    seq_check_eq!(sut.hw().off_access_count(), 0);
    seq_check!(!sut.has_hazard());

    // Default zeroed params (powered at boot): the instance is taken to be powered, as usual.
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    seq_check_eq!(sut.read_gr0_cr0() & 0x1, 0);
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.reinit_after_power_on(), Err(Status::BAD_STATE));
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());

    // `DO_NOT_USE`, an undefined flag bit, or non-zero `reserved` bytes: the instance is refused,
    // off at boot or not.
    for bad_flag in [ArmSmmuV2Flags::DO_NOT_USE, ArmSmmuV2Flags::from_bits_retain(1 << 15)] {
        for cfg in [base, off] {
            sut.reset_with_config("enforced", cfg);
            seq_check_eq!(
                sut.create_smmu_with_boot_data(|config| {
                    config.params.flags |= bad_flag;
                }),
                Err(Status::INVALID_ARGS)
            );
        }
    }
    for cfg in [base, off] {
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(
            sut.create_smmu_with_boot_data(|config| config.params.reserved = 1),
            Err(Status::INVALID_ARGS)
        );
        seq_check_eq!(
            sut.create_smmu_with_boot_data(|config| config.reserved[19] = 1),
            Err(Status::INVALID_ARGS)
        );
    }
    seq_check_eq!(sut.hw().off_access_count(), 0);
    seq_check!(!sut.has_hazard());

    // The console's register dump reads nothing of an instance which is not in use.
    sut.reset_with_config("enforced", off);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    sut.console_dump_regs();
    seq_check_eq!(sut.hw().off_access_count(), 0);
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    seq_check_eq!(sut.prepare_power_off(), Ok(()));
    sut.hw_power_off();
    sut.console_dump_regs();
    seq_check_eq!(sut.hw().off_access_count(), 0);
    sut.hw_power_on();
    seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());

    // Disabled mode: its registers are not touched at boot, nor programmed when it has power.
    // Nothing is built from what the boot data says of it, so the boot data need not say how
    // many stream match registers and context banks it has, and may be wrong about the rest:
    // here, about the size of its register pages.
    for wrong in [false, true] {
        let cfg = SimHardwareConfig { pgshift_is_64k: wrong, ..off };
        sut.reset_with_config("disabled", cfg);
        seq_check_eq!(
            sut.create_smmu_with_boot_data(|config| {
                config.num_smr_override = 0;
                config.num_context_banks_override = 0;
                config.params.flags.remove(ArmSmmuV2Flags::PAGESIZE);
            }),
            Ok(())
        );
        seq_check_eq!(sut.fetch_smmu(), Ok(false));
        sut.console_dump_regs();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        sut.hw_power_on();
        let cr0 = sut.read_gr0_cr0();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        let reads = sut.hw().register_access_count();
        sut.console_dump_regs();
        // In `disabled` mode, `dumpregs` discovers the register layout lazily from live `IDR1`
        // rather than relying on boot data, so both `wrong = false` and `wrong = true` dump cleanly.
        seq_check!(sut.hw().register_access_count() > reads);
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.console_dump_regs();
        seq_check_eq!(sut.hw().off_access_count(), 0);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks that an SMMU whose interrupt configuration is unsupported or incomplete is refused
/// cleanly without leaving state behind, and that valid edge configurations are accepted:
///
/// - An interrupt controller which takes active-high and rising-edge only (a GIC) refuses an SMMU
///   interrupt described as active-low or falling-edge. The same boot data with a controller
///   which takes it is fine.
/// - Boot data with no context-bank interrupts (`irq_cnt == global_irq_cnt`) is refused in active
///   modes before any register write, and accepted in `disabled` mode.
/// - Boot data with zero global interrupts (`#global-interrupts = <0>`) and context interrupts
///   present warns and succeeds, leaves `SMMU_sCR0.GFIE`/`GCFGFIE` cleared, and allows BTI use.
/// - Boot data naming the same interrupt line more than once fails with `ALREADY_BOUND`, writes
///   nothing to hardware, and rolls back all handlers registered before the duplicate line.
pub fn run_designed_refused_interrupt_configuration(sut: &mut RustSmmuV2Harness) -> bool {
    use zbi::{ArmSmmuIrqFlags, DcfgArmSmmuV2Driver};

    use crate::arm_smmu::common::SmmuEnv;
    use crate::arm_smmu::v2::registers::gr0::Cr0;
    dprintf!(INFO, "[Backend: {}] DesignedRefusedInterruptConfiguration\n", sut.backend_name());
    for flags in [ArmSmmuIrqFlags::ACTIVE_LOW, ArmSmmuIrqFlags::FALLING_EDGE] {
        // The first global interrupt, then the last context interrupt: the failure comes
        // after other lines have been set up, which must be undone.
        for which in [0usize, 1] {
            sut.reset_default("enforced");
            let cr0 = sut.read_gr0_cr0();
            let alter = |config: &mut DcfgArmSmmuV2Driver| {
                let at = if which == 0 { 0 } else { config.irq_cnt as usize - 1 };
                config.irqs[at].flags = flags;
            };
            SmmuEnv::host_interrupt_mock_reject_low_polarity(true);
            let refused = sut.create_smmu_with_boot_data(alter);
            SmmuEnv::host_interrupt_mock_reject_low_polarity(false);
            seq_check_eq!(refused, Err(Status::NOT_SUPPORTED));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
            let global_irq = sut.global_irq_num();
            seq_check!(sut.is_irq_masked(global_irq));
            seq_check!(!SmmuEnv::host_interrupt_mock_trigger(global_irq));
            seq_check_eq!(sut.create_smmu_with_boot_data(alter), Ok(()));
            seq_check!(sut.verify_invariants());
            sut.destroy_smmu();
        }
    }

    // Boot data with no context interrupt (`irq_cnt == global_irq_cnt`, including `0 == 0`) is
    // refused in active modes before any register write, and accepted in `disabled` mode.
    for zero_all in [false, true] {
        for mode in ["enforced", "passthru"] {
            sut.reset_default(mode);
            let cr0 = sut.read_gr0_cr0();
            let refused = sut.create_smmu_with_boot_data(|c| {
                if zero_all {
                    c.global_irq_cnt = 0;
                }
                c.irq_cnt = c.global_irq_cnt;
            });
            seq_check_eq!(refused, Err(Status::INVALID_ARGS));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_default("disabled");
        seq_check_eq!(
            sut.create_smmu_with_boot_data(|c| {
                if zero_all {
                    c.global_irq_cnt = 0;
                }
                c.irq_cnt = c.global_irq_cnt;
            }),
            Ok(())
        );
        sut.destroy_smmu();
    }

    // `#global-interrupts = <0>` with context interrupts present warns and succeeds, and BTIs can
    // still be created and used.
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(
            sut.create_smmu_with_boot_data(|c| {
                let g = c.global_irq_cnt as usize;
                c.irqs.copy_within(g..c.irq_cnt as usize, 0);
                c.irq_cnt -= c.global_irq_cnt;
                c.global_irq_cnt = 0;
            }),
            Ok(())
        );
        let cr0 = Cr0::from_value(sut.read_gr0_cr0());
        seq_check_eq!(cr0.gfie(), 0);
        seq_check_eq!(cr0.gcfgfie(), 0);
        let bti = seq_try!(sut.create_bti(0x0042));
        sut.drop_bti(bti);
        seq_check!(sut.verify_invariants());
        seq_check!(!sut.has_hazard());
        sut.destroy_smmu();
    }

    // Boot data naming the same interrupt line more than once (last context interrupt sharing the
    // first global interrupt's vector) fails with `ALREADY_BOUND`, writes nothing to hardware, and
    // unregisters every handler registered before the failure so a subsequent `create` succeeds.
    {
        sut.reset_default("enforced");
        let cr0 = sut.read_gr0_cr0();
        let mut ctx_irq_cnt = 0u32;
        let refused = sut.create_smmu_with_boot_data(|c| {
            ctx_irq_cnt = c.irq_cnt - c.global_irq_cnt;
            let last = c.irq_cnt as usize - 1;
            c.irqs[last].num = c.irqs[0].num;
        });
        seq_check_eq!(refused, Err(Status::ALREADY_BOUND));
        seq_check_eq!(sut.read_gr0_cr0(), cr0);
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        let global_irq = sut.global_irq_num();
        seq_check!(!SmmuEnv::host_interrupt_mock_has_handler(global_irq));
        for i in 0..ctx_irq_cnt {
            seq_check!(!SmmuEnv::host_interrupt_mock_has_handler(sut.base_context_irq_num() + i));
        }
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check!(sut.verify_invariants());
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    true
}

/// Checks that a context bank is handed to its next BTI with no fault recorded in it, whatever
/// its last BTI's device did.
///
/// A device which faults again after its first fault was taken (its BTI is then in fault mode,
/// with the bank's own interrupt enable off) leaves the fault recorded in the bank. So does one
/// which is still at it when its BTI is closed. The bank goes back to the pool, and the next BTI
/// is given it and enables its interrupt: that BTI must not start life in fault mode over a
/// fault which was never its own.
pub fn run_designed_bank_reuse_after_fault(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedBankReuseAfterFault\n", sut.backend_name());
    const SID_OLD: u16 = 0x31;
    const SID_NEW: u16 = 0x32;
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    for mode in ["enforced", "passthru"] {
        for faulted_before_close in [true, false] {
            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            let old = seq_try!(sut.create_bti(SID_OLD as u64));
            let Some(cb) = sut.context_for_stream(u32::from(SID_OLD)) else {
                return false;
            };
            if faulted_before_close {
                // The first fault is taken, and puts the BTI in fault mode.
                seq_check!(sut.inject_stream_fault(u32::from(SID_OLD)));
                seq_check!(sut.bti_in_fault_state(old));
                seq_check!(sut.is_context_fault_status_cleared(cb));
            }
            // A fault which nobody takes: the bank's interrupt is off, or its line masked.
            // (Where the BTI had not faulted before, its interrupt is enabled; the BTI is
            // closed before the interrupt is serviced.)
            sut.hw().latch_context_fault(cb as usize, 0x2, 0xbad0_0000, 0x1, SID_OLD);
            seq_check!(!sut.is_context_fault_status_cleared(cb));
            sut.drop_bti(old);
            // The bank is back in the pool, with nothing recorded in it.
            seq_check!(sut.is_context_fault_status_cleared(cb));
            seq_check!(sut.verify_invariants());

            // The next BTI is given the same bank, and is as new.
            let new = seq_try!(sut.create_bti(SID_NEW as u64));
            seq_check_eq!(sut.context_for_stream(u32::from(SID_NEW)), Some(cb));
            seq_check!(sut.verify_invariants());
            seq_check!(!sut.bti_in_fault_state(new));
            let pmt =
                seq_try!(sut.bti_map_contiguous(new, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, rw, true));
            seq_check!(sut.verify_invariants());
            // And its own faults are still reported.
            seq_check!(sut.inject_stream_fault(u32::from(SID_NEW)));
            seq_check!(sut.bti_in_fault_state(new));
            sut.bti_release_quarantine(new);
            seq_check!(sut.verify_invariants());
            sut.pmt_unpin_and_drop(pmt);
            sut.drop_bti(new);
            sut.destroy_smmu();
            seq_check!(sut.verify_invariants());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }
    true
}

/// Checks with which memory type a device's transactions leave the SMMU.
///
/// The rule is that a device's own attributes go downstream as it presented them. A passthru
/// BTI keeps it: Device-type and Normal-type transactions each come out as they went in. A
/// translating BTI cannot, by the architecture: the type is the translation table's, which the
/// driver makes normal write-back, whatever the device presented. In neither case does the
/// SMMU make a Normal transaction into a Device one, which is what a `CBAR.MemAttr` left at
/// zero does.
pub fn run_designed_downstream_memory_type(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedDownstreamMemoryType\n", sut.backend_name());
    const SID: u16 = 0x44;
    const SID_HANDOFF: u16 = 0x20;
    // `MemAttr` encodings: Device-nGnRnE, Device-nGnRE, Device-GRE, Normal non-cacheable,
    // Normal write-through, Normal write-back.
    const TYPES: [u8; 6] = [0b0000, 0b0001, 0b0011, 0b0101, 0b1010, 0b1111];
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    for mode in ["passthru", "enforced"] {
        let enforced = mode == "enforced";
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu_with_handoff(&[SID_HANDOFF as u32]), Ok(()));
        // No BTI yet: the stream is not routed anywhere, and nothing leaves at all.
        seq_check_eq!(sut.hw().downstream_memattr(SID, 0b1111), None);
        let bti = seq_try!(sut.create_bti(SID as u64));
        let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, rw, true));
        seq_check!(sut.verify_invariants());
        for incoming in TYPES {
            let expected = if enforced { 0b1111 } else { incoming };
            seq_check_eq!(sut.hw().downstream_memattr(SID, incoming), Some(expected));
        }
        // The same after the BTI has been through fault mode and back.
        sut.pmt_leak_and_drop(pmt);
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);
        seq_check!(sut.verify_invariants());
        for incoming in TYPES {
            let expected = if enforced { 0b1111 } else { incoming };
            seq_check_eq!(sut.hw().downstream_memattr(SID, incoming), Some(expected));
        }
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Checks the debug console's `lock` command on a passthru SMMU: it puts a BTI in fault mode by
/// hand, and the next fault on its streams must still be reported, whether or not the BTI had
/// taken a fault before (in which case the interrupt handler had masked its line).
pub fn run_designed_console_lock(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedConsoleLock\n", sut.backend_name());
    const SID: u16 = 0x23;
    for faulted_before in [false, true] {
        sut.reset_default("passthru");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        let irq = sut.base_context_irq_num() + cb;
        seq_check!(!sut.is_irq_masked(irq));
        if faulted_before {
            seq_check!(sut.inject_stream_fault(u32::from(SID)));
            seq_check!(sut.bti_in_fault_state(bti));
            seq_check!(sut.is_irq_masked(irq));
        }
        let Some(driver_bti) = sut.bti_ref(bti).cloned() else {
            return false;
        };
        let Some(driver_smmu) = sut.smmu_ref().cloned() else {
            return false;
        };
        sut.hw().activate();
        driver_bti.cmd_lock(&driver_smmu, 0);
        sut.hw().deactivate();
        sut.spec_mut().set_bti_fault_by_stream_id(u32::from(SID), true);
        seq_check!(sut.bti_in_fault_state(bti));
        // Reported: the line is listened to and the bank's own enable is set.
        seq_check!(!sut.is_irq_masked(irq));
        seq_check!(sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.verify_invariants());
        // A spurious (`FSR == 0`) interrupt before the promised fault must re-unmask the line
        // because `SCTLR.CFIE == 1`.
        seq_check!(sut.hw().fire_context_interrupt_without_fault(cb));
        seq_check!(!sut.is_irq_masked(irq));
        seq_check!(sut.is_context_fault_irq_enabled(cb));
        // Once the promised fault fires, `take_context_fault` clears `SCTLR.CFIE = 0` and keeps
        // the line masked even if a late `FSR == 0` interrupt is processed afterwards.
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.is_irq_masked(irq));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        seq_check!(!sut.hw().fire_context_interrupt_without_fault(cb));
        seq_check!(sut.hw().force_context_irq_handler_only(cb));
        sut.hw().run_deferred_work();
        seq_check!(sut.is_irq_masked(irq));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.is_irq_masked(irq));
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

// Not a test of the hardware model: what is worked out from the boot data for an instance
// which is off at boot, and the comparison of it with the hardware. What follows from a
// difference is a panic, which no test runs.
pub fn run_promised_id_register_checks(_sut: &mut RustSmmuV2Harness) -> bool {
    use zbi::{
        ArmSmmuIrqFlags, ArmSmmuV2Flags, DcfgArmSmmuIrq, DcfgArmSmmuV2Driver, DcfgArmSmmuV2Params,
        KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS, KERNEL_DRIVER_SMMU_MAX_IRQS,
    };

    use crate::arm_smmu::v2::registers::gr0::{Idr0, Idr1, Idr2};
    use crate::arm_smmu::v2::smmu::{check_promised_id_registers, promised_id_registers};
    let empty_params = DcfgArmSmmuV2Params {
        flags: ArmSmmuV2Flags::empty(),
        numpagendxb: 0,
        numsidb: 0,
        oas: 0,
        reserved: 0,
    };
    // Off at boot, stage 1, 64KB pages, NUMPAGENDXB 3, 15 stream ID bits.
    let config = DcfgArmSmmuV2Driver {
        mmio_phys: 0,
        num_context_banks_override: 16,
        num_smr_override: 48,
        irq_cnt: 0,
        global_irq_cnt: 0,
        irqs: [DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() };
            KERNEL_DRIVER_SMMU_MAX_IRQS as usize],
        handoff_smr_cnt: 0,
        handoff_smrs: [0; KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS as usize],
        params: DcfgArmSmmuV2Params {
            flags: ArmSmmuV2Flags::OFF_AT_BOOT | ArmSmmuV2Flags::S1_TS | ArmSmmuV2Flags::PAGESIZE,
            numpagendxb: 3,
            numsidb: 15,
            oas: 5,
            reserved: 0,
        },
        reserved: [0; 20],
    };
    // (The fourth, `SMMU_IDR7`, is not promised: it is the implementation's revision.)
    let Some([idr0, idr1, idr2, idr7]) = seq_try!(promised_id_registers(&config, true)) else {
        return false;
    };
    let (i0, i1) = (Idr0::from_value(idr0), Idr1::from_value(idr1));
    seq_check_eq!(
        (i0.s1ts(), i0.sms(), i0.numirpt(), i0.numsidb(), i0.numsmrg()),
        (1, 1, 1, 15, 48)
    );
    seq_check_eq!((i1.pagesize(), i1.numpagendxb(), i1.numcb()), (1, 3, 16));
    seq_check_eq!(idr7, 0);
    // `MMU_500` is accepted both with `OFF_AT_BOOT` and without it.
    {
        let mmu500_off = DcfgArmSmmuV2Driver {
            params: DcfgArmSmmuV2Params {
                flags: config.params.flags | ArmSmmuV2Flags::MMU_500,
                ..config.params
            },
            ..config
        };
        seq_check_eq!(promised_id_registers(&mmu500_off, true), Ok(Some([idr0, idr1, idr2, idr7])));
        let mmu500_on = DcfgArmSmmuV2Driver {
            params: DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::MMU_500, ..empty_params },
            ..config
        };
        seq_check_eq!(promised_id_registers(&mmu500_on, true), Ok(None));
    }
    // `DO_NOT_USE` or an undefined flag bit.
    for bad_flag in [ArmSmmuV2Flags::DO_NOT_USE, ArmSmmuV2Flags::from_bits_retain(1 << 15)] {
        for params in [
            DcfgArmSmmuV2Params { flags: config.params.flags | bad_flag, ..config.params },
            DcfgArmSmmuV2Params { flags: bad_flag, ..empty_params },
        ] {
            let config = DcfgArmSmmuV2Driver { params, ..config };
            seq_check_eq!(promised_id_registers(&config, true), Err(Status::INVALID_ARGS));
        }
    }
    // Non-zero reserved fields, inactive off-at-boot fields when powered, and out-of-range fields.
    for bad_params in [
        DcfgArmSmmuV2Params { reserved: 1, ..empty_params },
        DcfgArmSmmuV2Params { reserved: 1, ..config.params },
        DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::S1_TS, ..empty_params },
        DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::PAGESIZE, ..empty_params },
        DcfgArmSmmuV2Params { numpagendxb: 1, ..empty_params },
        DcfgArmSmmuV2Params { numsidb: 1, ..empty_params },
        DcfgArmSmmuV2Params { oas: 1, ..empty_params },
        DcfgArmSmmuV2Params { numpagendxb: 8, ..config.params },
        DcfgArmSmmuV2Params { numsidb: 16, ..config.params },
        DcfgArmSmmuV2Params { oas: 8, ..config.params },
    ] {
        let config = DcfgArmSmmuV2Driver { params: bad_params, ..config };
        seq_check_eq!(promised_id_registers(&config, true), Err(Status::INVALID_ARGS));
    }
    {
        let mut bad_tail = DcfgArmSmmuV2Driver { params: empty_params, ..config };
        bad_tail.reserved[0] = 1;
        seq_check_eq!(promised_id_registers(&bad_tail, true), Err(Status::INVALID_ARGS));
    }
    // Without the counts: refused, unless they are not needed.
    {
        let config = DcfgArmSmmuV2Driver { num_smr_override: 0, ..config };
        seq_check_eq!(promised_id_registers(&config, true), Err(Status::INVALID_ARGS));
        seq_check!(matches!(promised_id_registers(&config, false), Ok(Some(_))));
    }
    // Not off at boot: empty params.
    {
        let config = DcfgArmSmmuV2Driver { params: empty_params, ..config };
        seq_check_eq!(promised_id_registers(&config, true), Ok(None));
    }
    // Counts missing, above architectural max, or exceeding promised `reg_page_cnt` (16).
    for (smrs, cbs) in [(0, 16), (48, 0), (129, 16), (48, 129), (48, 17)] {
        let config = DcfgArmSmmuV2Driver {
            num_smr_override: smrs,
            num_context_banks_override: cbs,
            ..config
        };
        seq_check_eq!(promised_id_registers(&config, true), Err(Status::INVALID_ARGS));
    }

    // Hardware as promised, and with more of everything it may have more of.
    let promised = [idr0, idr1, idr2];
    seq_check_eq!((idr2 >> 4) & 0xf, 5);
    let exact = [idr0, idr1, idr2 | 0x1000, idr7];
    seq_check_eq!(check_promised_id_registers(promised, exact), Ok(()));
    // The AArch64 4KB translation format is required of any instance, so it is promised
    // without being asked for, and hardware which lacks it is not as promised.
    seq_check_eq!((idr2 >> 12) & 0x1, 1);
    seq_check!(check_promised_id_registers(promised, [idr0, idr1, idr2 & !0x1000, idr7]).is_err());
    let mut more0 = i0;
    more0.set_numsmrg(64);
    let mut more1 = i1;
    more1.set_numcb(32);
    seq_check_eq!(
        check_promised_id_registers(promised, [more0.reg_value(), more1.reg_value(), idr2, idr7]),
        Ok(())
    );
    // Each way of being less, or laid out differently.
    let with0 = |f: &dyn Fn(&mut Idr0)| {
        let mut r = i0;
        f(&mut r);
        check_promised_id_registers(promised, [r.reg_value(), idr1, idr2, idr7]).is_err()
    };
    let with1 = |f: &dyn Fn(&mut Idr1)| {
        let mut r = i1;
        f(&mut r);
        check_promised_id_registers(promised, [idr0, r.reg_value(), idr2, idr7]).is_err()
    };
    seq_check!(with0(&|r| {
        r.set_numsmrg(47);
    }));
    seq_check!(with0(&|r| {
        r.set_numsidb(14);
    }));
    seq_check!(with0(&|r| {
        r.set_s1ts(0);
    }));
    seq_check!(with0(&|r| {
        r.set_sms(0);
    }));
    seq_check!(with0(&|r| {
        r.set_numirpt(0);
    }));
    seq_check!(with1(&|r| {
        r.set_numcb(15);
    }));
    seq_check!(with1(&|r| {
        r.set_pagesize(0);
    }));
    seq_check!(with1(&|r| {
        r.set_numpagendxb(2);
    }));
    seq_check!(with1(&|r| {
        r.set_numpagendxb(4);
    }));
    // Stage-2-only context banks (`IDR0.S2TS != 0 && IDR1.NUMS2CB != 0`) fail the promised-ID
    // check, whereas `NUMS2CB != 0` with `S2TS == 0` is architecturally ignored and succeeds.
    {
        let mut s2_i0 = i0;
        s2_i0.set_s2ts(1);
        let mut s2_i1 = i1;
        s2_i1.set_nums2cb(2);
        seq_check_eq!(
            check_promised_id_registers(
                promised,
                [s2_i0.reg_value(), s2_i1.reg_value(), idr2, idr7]
            ),
            Err("it has stage-2-only context banks")
        );
        seq_check_eq!(
            check_promised_id_registers(promised, [idr0, s2_i1.reg_value(), idr2, idr7]),
            Ok(())
        );
    }
    // Whatever revision the implementation says it is, in `SMMU_IDR7`, makes no difference.
    for revision in [0x00, 0x10, 0x21, 0xff] {
        seq_check_eq!(check_promised_id_registers(promised, [idr0, idr1, idr2, revision]), Ok(()));
    }
    // A smaller output address size than promised (keeping `PTFSv8_4kB` set so we reach the OAS
    // check rather than failing the 4KB format check), or a reserved `OAS > 5` encoding.
    let mut smaller_oas = Idr2::from_value(idr2);
    smaller_oas.set_oas(4);
    seq_check_eq!(
        check_promised_id_registers(promised, [idr0, idr1, smaller_oas.reg_value(), idr7]),
        Err("its output address size is smaller than promised")
    );
    let mut reserved_oas = Idr2::from_value(idr2);
    reserved_oas.set_oas(6);
    seq_check_eq!(
        check_promised_id_registers(promised, [idr0, idr1, reserved_oas.reg_value(), idr7]),
        Err("its output address size encoding is reserved")
    );
    // Reserved `IDR2.UBS` encodings (`6..=14`) are rejected; valid encodings (`1` = 36 bits,
    // `0xf` = 64 bits) are accepted.
    let mut bad_ubs = Idr2::from_value(idr2);
    bad_ubs.set_ubs(6);
    seq_check_eq!(
        check_promised_id_registers(promised, [idr0, idr1, bad_ubs.reg_value(), idr7]),
        Err("its upstream bus size encoding is reserved")
    );
    for ok_ubs in [1u32, 0xf] {
        let mut valid_ubs = Idr2::from_value(idr2);
        valid_ubs.set_ubs(ok_ubs);
        seq_check_eq!(
            check_promised_id_registers(promised, [idr0, idr1, valid_ubs.reg_value(), idr7]),
            Ok(())
        );
    }
    // Registers which read as nothing at all: not yet powered, or not yet out of reset.
    seq_check!(check_promised_id_registers(promised, [0, 0, 0, 0]).is_err());
    seq_check!(check_promised_id_registers(promised, [u32::MAX; 4]).is_err());
    true
}

/// Runs sequences which know nothing of power with the SMMU prepared for power-off, and every
/// other time without power, around every operation or every third, and re-initialized straight
/// after: whatever is done to a BTI while the hardware is not in use must be what the hardware
/// does once it is, and every register must be back as the driver's shadow has it.
pub fn run_designed_power_cycling_under_load(sut: &mut RustSmmuV2Harness) -> bool {
    use crate::arm_smmu::common::test_model::sequences;
    dprintf!(INFO, "[Backend: {}] DesignedPowerCyclingUnderLoad\n", sut.backend_name());
    let mut ok = true;
    for (period, powered_at_boot) in [(1u32, true), (3, true), (1, false), (3, false)] {
        dprintf!(
            INFO,
            "[Backend: {}] power cycling every {} operation(s){}\n",
            sut.backend_name(),
            period,
            if powered_at_boot { "" } else { ", off at boot" }
        );
        sut.set_default_config(SimHardwareConfig {
            powered_at_boot,
            ..SimHardwareConfig::default()
        });
        sut.set_power_cycling(period);
        ok = sequences::run_designed_bti_lifecycle_and_quarantine(sut)
            && sequences::run_designed_boundary_straddling_and_reclamation(sut)
            && sequences::run_designed_split_pmt_lifecycle(sut)
            && sequences::run_designed_orphan_and_quarantine_end_of_life(sut)
            && sequences::run_randomized_mini_stress(
                sut,
                ArmSmmuMode::Enforced,
                0x7032_7700 + period as u64,
                150,
            )
            && sequences::run_randomized_mini_stress(
                sut,
                ArmSmmuMode::Passthru,
                0x7032_7780 + period as u64,
                150,
            );
        if !ok {
            dprintf!(INFO, "MODEL SEQUENCE FAILURE: power cycling every {} operation(s)\n", period);
            break;
        }
    }
    // Where it was off at boot, more than one operation happened before it was first powered.
    ok = ok && {
        dprintf!(
            INFO,
            "Most operations before a first power-on: {}\n",
            sut.most_operations_before_first_power_on()
        );
        sut.most_operations_before_first_power_on() >= 3
    };
    sut.set_power_cycling(0);
    sut.set_default_config(SimHardwareConfig::default());
    ok
}

/// Designed sequence: the privilege a stream's transactions are given. A stage 1 descriptor
/// cannot deny a read to a privileged access, so an execute-only pin is only execute-only
/// because the driver forces every transaction of the stream to unprivileged
/// (`S2CR.PRIVCFG`). A device which could present its reads as privileged would otherwise read
/// what it was only allowed to execute.
pub fn run_designed_privilege_forced(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedPrivilegeForced\n", sut.backend_name());
    const SID: u16 = 0x2a;
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(SID as u64));
    let pmt = seq_try!(sut.bti_map_contiguous(
        bti,
        0x6000_0000,
        2,
        0,
        2 * PAGE_SIZE,
        IOMMU_FLAG_PERM_EXECUTE,
        false,
    ));
    let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE));
    let iova = addr.device_vaddr + 0x80;
    seq_check!(sut.translate_dma(u32::from(SID), iova, IOMMU_FLAG_PERM_EXECUTE).is_ok());
    for perm in [IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE] {
        seq_check_eq!(
            sut.translate_dma(u32::from(SID), iova, perm).fault,
            DmaFaultType::PermissionFault
        );
    }
    seq_check!(sut.verify_invariants());
    sut.pmt_unpin_and_drop(pmt);
    sut.drop_bti(bti);
    sut.destroy_smmu();
    seq_check!(sut.verify_invariants());
    seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    true
}

/// Designed sequence: sizing stage-1 device address spaces and `TCR.T0SZ` from `IDR2.UBS` across
/// 3-level (`ubs = 0, 1`) and 4-level (`ubs = 2, 5, 0xf`) walks, reserved `UBS` rejection, and
/// off-at-boot provisional 32-bit (`4 GiB`) cap / non-panic exhaustion / expansion on first
/// power-on.
pub fn run_designed_ubs_address_space(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedUbsAddressSpace\n", sut.backend_name());
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;
    const SID: u16 = 0x33;

    // 1. Reserved `IDR2.UBS` (`6..=14`) is refused in active modes without writing to hardware,
    // and accepted in `disabled` mode.
    for ubs in [6u32, 14] {
        let cfg = SimHardwareConfig { ubs, ..SimHardwareConfig::default() };
        for mode in ["enforced", "passthru"] {
            sut.reset_with_config(mode, cfg);
            let cr0 = sut.read_gr0_cr0();
            seq_check_eq!(sut.create_smmu(), Err(Status::NOT_SUPPORTED));
            seq_check_eq!(sut.read_gr0_cr0(), cr0);
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
        sut.reset_with_config("disabled", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        sut.destroy_smmu();
    }

    // 2. Powered-at-boot instances across `UBS` = 0 (32-bit, 3-level), 1 (36-bit, 3-level),
    // 2 (40-bit, 4-level), 5 (48-bit, 4-level), and 0xf (64-bit bus capped at 48-bit, 4-level).
    for (ubs, expected_bits) in [(0u32, 32u32), (1, 36), (2, 40), (5, 48), (0xf, 48)] {
        let expected_t0sz = 64 - expected_bits;
        let expected_size = 1u64 << expected_bits;
        let expected_tables_for_1_page = if expected_bits <= 39 { 3usize } else { 4usize };

        sut.reset_with_config(
            "enforced",
            SimHardwareConfig { ubs, ..SimHardwareConfig::default() },
        );
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let pages_after_init = sut.pmm_allocated_page_count();
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let Some(cb_ndx) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        seq_check_eq!(sut.read_cb_tcr(cb_ndx) & 0x3f, expected_t0sz);
        seq_check_eq!(sut.bti_aspace_size(bti), expected_size);

        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        // Verify 3-level walk allocates 3 table pages (`L1`, `L2`, `L3`) rather than 4.
        seq_check_eq!(
            sut.pmm_allocated_page_count(),
            pages_after_init + expected_tables_for_1_page
        );
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(
            sut.translate_dma(u32::from(SID), addr.device_vaddr + 0x40, rw),
            DmaTranslationResult::ok(0x8000_0040)
        );
        // Any DMA address at or above `expected_size` faults without hazard, and
        // `SmmuV2Bti::create_aspace(expected_bits)` bounds IOVAs strictly below `expected_size`.
        seq_check_eq!(
            sut.translate_dma(u32::from(SID), expected_size, rw).fault,
            DmaFaultType::TranslationFault
        );
        {
            use crate::arm_smmu::common::{DeviceAspace, NoOpTlbInvalidator};
            struct ProbeAspaceGuard(kalloc::Box<DeviceAspace>);
            impl Drop for ProbeAspaceGuard {
                fn drop(&mut self) {
                    self.0.free_translation_tables(&mut NoOpTlbInvalidator);
                }
            }
            let Ok(probe_aspace) =
                crate::arm_smmu::v2::smmu_bti::SmmuV2Bti::create_aspace(expected_bits)
            else {
                return false;
            };
            let mut probe_aspace = ProbeAspaceGuard(probe_aspace);
            seq_check_eq!(probe_aspace.0.last_valid_address(), expected_size - 1);
            let one_page_vmo = crate::arm_smmu::common::SmmuPinnedVmo::new_contiguous_with_offset(
                0x9000_0000,
                1,
                0,
                PAGE_SIZE,
            );
            seq_check_eq!(
                probe_aspace
                    .0
                    .map(&one_page_vmo, rw, &mut NoOpTlbInvalidator, Some(expected_size))
                    .err(),
                Some(Status::INVALID_ARGS)
            );
        }
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 3. Off-at-boot provisional 32-bit (`4 GiB`) cap: pins exceeding 4 GiB fail cleanly with
    // `NOT_FOUND` (no panic on first power-on), BTIs dropped while still unprobed clean up
    // without leaking, and first `reinit_after_power_on` finalizes `TCR.T0SZ`, `aspace_size`, and
    // root table level (`L0 -> L1` for 32/36-bit, `L0` kept for 48-bit).
    for (ubs, expected_bits) in [(0u32, 32u32), (1, 36), (5, 48)] {
        let expected_t0sz = 64 - expected_bits;
        let expected_size = 1u64 << expected_bits;
        let expected_tables_for_1_page = if expected_bits <= 39 { 3usize } else { 4usize };
        let cfg = SimHardwareConfig { powered_at_boot: false, ubs, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let pages_after_init = sut.pmm_allocated_page_count();

        // A BTI created and dropped before first power-on releases its provisional cap cleanly.
        let Ok(ephemeral) = sut.create_bti((SID + 1) as u64) else {
            return false;
        };
        seq_check_eq!(sut.bti_aspace_size(ephemeral), 1u64 << 32);
        sut.drop_bti(ephemeral);
        seq_check_eq!(sut.pmm_allocated_page_count(), pages_after_init);

        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        seq_check_eq!(sut.bti_aspace_size(bti), 1u64 << 32);
        // Pinning >= 4 GiB while unprobed fails cleanly with `NOT_FOUND` instead of allocating
        // above 4 GiB and panicking on first power-on.
        seq_check_eq!(
            sut.bti_map_contiguous(bti, 0x8000_0000, 1 << 20, 0, 1u64 << 32, rw, true),
            Err(Status::NOT_FOUND)
        );
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        // Provisional space uses a 4-level (`L0`) root before first probe.
        seq_check_eq!(sut.pmm_allocated_page_count(), pages_after_init + 4);
        seq_check_eq!(sut.hw().off_access_count(), 0);

        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        let Some(cb_ndx) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        seq_check_eq!(sut.read_cb_tcr(cb_ndx) & 0x3f, expected_t0sz);
        seq_check_eq!(sut.bti_aspace_size(bti), expected_size);
        // On `expected_bits <= 39`, `old_root` was returned to `bti`'s `PageCache` (which retains
        // up to `DEFAULT_MAX_PAGE_CACHE_ENTRIES = 4` pages), so total PMM pages stay at `+4`.
        seq_check_eq!(sut.pmm_allocated_page_count(), pages_after_init + 4);
        // A new BTI created after first power-on uses `actual_bits` directly (3 table pages for
        // `<= 39`-bit, 4 for `48`-bit).
        let pages_before_bti2 = sut.pmm_allocated_page_count();
        let Ok(bti2) = sut.create_bti((SID + 2) as u64) else {
            return false;
        };
        let Ok(pmt2) = sut.bti_map_contiguous(bti2, 0x8100_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        seq_check_eq!(sut.bti_aspace_size(bti2), expected_size);
        seq_check_eq!(
            sut.pmm_allocated_page_count(),
            pages_before_bti2 + expected_tables_for_1_page
        );
        sut.pmt_unpin_and_drop(pmt2);
        sut.drop_bti(bti2);
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(
            sut.translate_dma(u32::from(SID), addr.device_vaddr + 0x20, rw),
            DmaTranslationResult::ok(0x8000_0020)
        );
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Exercises Arm CoreLink MMU-500 `SMMU_sACR.CACHE_LOCK` (bit 26) and `SMMU_CBn_ACTLR.CPRE`
/// (bit 1) read-modify-write handling across powered-at-boot, `r1p1`, off-at-boot, read-only
/// `CACHE_LOCK`, and non-MMU-500 configurations.
pub fn run_designed_mmu500_cpre_errata(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] DesignedMmu500CpreErrata\n", sut.backend_name());
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

    // 1. `mmu500: true, major_version: 2` powered at boot with an adopted handoff bank (`CB2`),
    // firmware-owned banks (`CB6..CB7`), and a translating BTI.
    {
        const SID_ADOPTED: u16 = 0x0050;
        const SID_BTI: u16 = 0x0101;
        let cfg = SimHardwareConfig {
            mmu500: true,
            major_version: 2,
            os_num_cb: Some(6),
            ..SimHardwareConfig::default()
        };
        sut.reset_with_config("enforced", cfg);
        sut.preconfigure_bootloader_smrg(
            1,
            SID_ADOPTED,
            0x0000,
            S2CR_TYPE_TRANSLATION,
            2,
            CBAR_TYPE_S1T_S2BYPASS,
            false,
            true,
            true,
        );
        seq_check_eq!(sut.create_smmu_with_handoff(&[u32::from(SID_ADOPTED)]), Ok(()));

        let Ok(bti) = sut.create_bti(u64::from(SID_BTI)) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };

        for cycle in 0..2 {
            if cycle == 1 {
                seq_check_eq!(sut.prepare_power_off(), Ok(()));
                sut.hw_power_off();
                sut.hw_power_on();
                seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            }
            // `sACR`: `CACHE_LOCK` (bit 26) cleared, firmware bypass-TLB bits (`0x700`) preserved.
            seq_check_eq!(sut.hw().peek_gr0_acr(), 0x0000_0700);
            // Non-adopted OS banks (`0, 1, 3, 4, 5`): `CPRE` cleared, `CMTLB` preserved (`0x1`).
            for cb in [0u32, 1, 3, 4, 5] {
                seq_check_eq!(sut.hw().peek_cb(cb, 0x004), 0x0000_0001);
            }
            // Adopted handoff bank (`CB2`): untouched (`0x3`).
            seq_check_eq!(sut.hw().peek_cb(2, 0x004), 0x0000_0003);
            // Firmware-owned banks (`CB6..CB7`): untouched (`FIRMWARE_ACTLR`).
            seq_check!(sut.hw().firmware_registers_untouched());
            seq_check_eq!(
                sut.translate_dma(u32::from(SID_BTI), addr.device_vaddr + 0x20, rw),
                DmaTranslationResult::ok(0x8000_0020)
            );
            seq_check_eq!(
                sut.translate_dma(u32::from(SID_ADOPTED), 0x4000_0000, rw),
                DmaTranslationResult::ok(0x4000_0000)
            );
            seq_check!(sut.verify_invariants());
        }

        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    // 2. `mmu500: true, major_version: 1` (`r1p1`): `sACR` is not written (`CACHE_LOCK` was added
    // in `r2p0`), while `ACTLR.CPRE` is cleared on OS banks.
    {
        let cfg =
            SimHardwareConfig { mmu500: true, major_version: 1, ..SimHardwareConfig::default() };
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().acr_write_count(), 0);
        for cb in 0..8u32 {
            seq_check_eq!(sut.hw().peek_cb(cb, 0x004), 0x0000_0001);
        }
        let Ok(bti) = sut.create_bti(0x102) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8001_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(
            sut.translate_dma(0x102, addr.device_vaddr, rw),
            DmaTranslationResult::ok(0x8001_0000)
        );
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    // 3. `mmu500: true, powered_at_boot: false` with a BTI created and mapped before first
    // power-on: zero hardware accesses while off, then seeded from post-reset hardware on first
    // `reinit_after_power_on` and preserved across a second power cycle.
    {
        let cfg = SimHardwareConfig {
            mmu500: true,
            powered_at_boot: false,
            ..SimHardwareConfig::default()
        };
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(0x103) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8002_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(sut.hw().off_access_count(), 0);

        for cycle in 0..2 {
            if cycle == 1 {
                seq_check_eq!(sut.prepare_power_off(), Ok(()));
                sut.hw_power_off();
            }
            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            seq_check_eq!(sut.hw().peek_gr0_acr(), 0xdead_001c & !(1 << 26));
            for cb in 0..8u32 {
                seq_check_eq!(sut.hw().peek_cb(cb, 0x004), (0x5a5a_0003 | (cb << 2)) & !(1 << 1));
            }
            seq_check_eq!(
                sut.translate_dma(0x103, addr.device_vaddr, rw),
                DmaTranslationResult::ok(0x8002_0000)
            );
            seq_check!(sut.verify_invariants());
        }

        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    // 4. `mmu500: true, acr_cache_lock_ro: true`: Secure firmware kept `SMMU_SACR.CACHE_LOCK` set;
    // `init` logs the difference without failing, records no hazard, and translates DMA.
    {
        let cfg = SimHardwareConfig {
            mmu500: true,
            acr_cache_lock_ro: true,
            ..SimHardwareConfig::default()
        };
        sut.reset_with_config("enforced", cfg);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        seq_check_eq!(sut.hw().peek_gr0_acr() & (1 << 26), 1 << 26);
        seq_check_eq!(sut.hw().peek_cb(0, 0x004), 0x0000_0003);
        let Ok(bti) = sut.create_bti(0x104) else {
            return false;
        };
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8003_0000, 1, 0, PAGE_SIZE, rw, true) else {
            return false;
        };
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE_USIZE) else {
            return false;
        };
        seq_check_eq!(
            sut.translate_dma(0x104, addr.device_vaddr, rw),
            DmaTranslationResult::ok(0x8003_0000)
        );
        seq_check!(!sut.has_hazard());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
    }

    // 5. `mmu500: false`: neither `sACR` nor `ACTLR` is read or written before `prepare_power_off`.
    {
        sut.reset_with_config("enforced", SimHardwareConfig::default());
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(0x105) else {
            return false;
        };
        seq_check_eq!(sut.hw().acr_write_count(), 0);
        seq_check_eq!(sut.hw().inherit_only_reads(), 0);
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }

    true
}
