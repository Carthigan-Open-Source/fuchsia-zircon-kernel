// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

pub mod amu;
pub mod arch;
mod asid_allocator;
pub mod cache;
#[cfg(console_enabled)]
mod coresight;
pub mod crashlog;
pub mod dap;
pub mod debugger;
pub mod exceptions;
mod feature;
mod fpu;
#[path = "../hypervisor/mod.rs"]
pub mod hypervisor;
mod interrupt;
mod mmu;
pub mod mp;
#[cfg(ktest)]
mod outline_atomics;
mod periphmap;
mod registers;
pub mod restricted;
mod secondary;
pub mod smccc;
mod spinlock;
#[cfg(console_enabled)]
mod sysreg;
mod thread;
mod uarch;
mod user_copy;
pub mod vm;

use arch_arm64_aspace_bindings as aspace_bindings;

/// The maximum cache line seen on any known ARM hardware.
pub const MAX_CACHE_LINE: usize = 64;
#[repr(align(64))]
pub struct CpuAlignMarker;

#[cfg(ktest)]
pub use arch::Arm64PmuSetup;
pub use arch::{arm64_allow_pct_in_el0, arm64_get_boot_el, arm64_pmu_init};
pub use cache::{clean_dcache_range, invalidate_dcache_range};
pub use debugger::{arch_get_instruction_pointer, arch_set_return_instruction_pointer};
pub use exceptions::{
    ArchExceptionContext, SYSCALL_REGS_SOURCE, arch_dispatch_user_policy_exception,
    arch_install_exception_context, arch_remove_exception_context, set_syscall_return, syscall_arg,
    syscall_num_and_pc,
};
pub use feature::{
    MPIDR_EL1_RAW, arch_cpu_features, arch_cpu_sve_features, arch_dcache_line_size,
    arch_icache_line_size, arch_vm_features, arm64_print_midr_cpu_name,
};
pub use interrupt::{
    arch_disable_ints, arch_enable_ints, arch_interrupt_restore, arch_interrupt_save,
    arch_ints_disabled,
};
pub use libarch::arm64::{device_memory_barrier, isb, thread_memory_barrier, wfi, r#yield};
pub(crate) use mmu::arch_address_tagging_features;
pub use mmu::{
    ArmArchVmAspace, ArmVmICacheConsistencyManager, arch_zero_page, arm64_mmu_early_init,
    arm64_mmu_translate, handoff_page_tables_from_physboot,
};
/// Translates a CPU number back to the MPIDR of that CPU.
pub use mp::arch_cpu_num_to_mpidr as cpu_num_to_mpidr;
pub use mp::{
    arch_blocking_disallowed, arch_get_curr_percpu, arch_get_restricted_flag, arch_max_num_cpus,
    arch_mp_cpu_unplug, arch_mp_prep_cpu_unplug, arch_mp_send_ipi,
    arch_quirks_needs_arm_erratum_858921_mitigation, arch_register_mpid,
    arch_set_blocking_disallowed, arch_set_num_cpus, arch_set_restricted_flag, arm64_mpid,
};
pub use periphmap::{periph_paddr_range_to_vaddr, periph_paddr_to_vaddr, periph_vaddr_to_paddr};
pub(crate) use registers::{arm64_hw_breakpoint_count, arm64_hw_watchpoint_count};
pub use secondary::{
    arm64_create_secondary_stack, arm64_free_secondary_stack, arm64_secondary_resume_start_paddr,
    arm64_secondary_start_paddr,
};
pub use user_copy::{
    arch_copy_from_user, arch_copy_from_user_capture_faults, arch_copy_to_user,
    arch_copy_to_user_capture_faults,
};

// [arm/v8]: C5.2.19 CPSR / D13.2.112 SPSR_EL1
pub const ARM_NCZV_FLAGS: u32 = 0xf000_0000;
// [arm/v8]: FEAT_BTI (Branch Target Identification) branch type flags.
pub const ARM64_BTYPE_FLAGS: u32 = 0x0000_0c00;
/// The flags a normal mode aarch64 thread may set: NCZV and BTYPE.
const ARM64_USER_VISIBLE_FLAGS: u32 = ARM_NCZV_FLAGS | ARM64_BTYPE_FLAGS;
// [arm/v8]: C5.2.19 CPSR M[4] / nRW bit indicating AArch32 execution state.
pub const ARM32_BIT_MODE: u32 = 1 << 4; // 0x10
// [arm/v8]: C5.2.19 CPSR T bit indicating AArch32 Thumb execution state.
pub const ARM32_BIT_THUMB_MODE: u32 = 1 << 5; // 0x20
// [arm/v8]: C5.2.19 CPSR GE[19:16] and Q[27] bits.
pub const ARM32_GE_Q_BITS: u32 = 0x080f_0000;
// [arm/v8]: C5.2.19 CPSR IT[15:10, 26:25] If-Then execution state bits.
pub const ARM32_IT_BITS: u32 = 0x0600_fc00;

pub const ARM64_USER_RESTRICTED_VISIBLE_FLAGS: u32 = ARM_NCZV_FLAGS | ARM64_BTYPE_FLAGS; // 0xf000_0c00
pub const ARM32_USER_RESTRICTED_VISIBLE_FLAGS: u32 =
    ARM_NCZV_FLAGS | ARM32_BIT_MODE | ARM32_BIT_THUMB_MODE | ARM32_GE_Q_BITS | ARM32_IT_BITS; // 0xfe0f_fc30
/// These bits are user restricted bits for any thread, 32 or 64 bit.
const ARM_USER_RESTRICTED_VISIBLE_FLAGS: u32 =
    ARM64_USER_RESTRICTED_VISIBLE_FLAGS | ARM32_USER_RESTRICTED_VISIBLE_FLAGS;
pub const ARM32_BIT_MODE_REGISTER_COUNT: usize = 15;

#[inline]
fn arm64_feature_test(feature: u32) -> bool {
    (feature::arch_cpu_features() & feature) != 0
}

/// Returns whether FEAT_PAN (Privileged Access Never) is supported by the CPU.
///
/// Returns `false` if called before the boot CPU's `arm64_feature_init` completes in
/// `arch_early_init`.
///
/// # Safety-usable invariant
///
/// If this function returns `true`, `arm64_feature_init` has completed and `FEAT_PAN` is supported
/// on every online CPU (`arm64_cpu_early_init` enables `PSTATE.PAN` on each CPU before it comes
/// online).
#[inline]
pub fn arm64_mmu_features_pan() -> bool {
    // SAFETY: `ARM64_MMU_FEATURES` is statically initialized with `pan: false` and is only ever
    // written once by value on the boot CPU in `arm64_feature_init` with interrupts disabled and
    // before any secondary CPU starts, so no write can race with or alias this read.
    unsafe { feature::ARM64_MMU_FEATURES.pan }
}

/// Reads the architectural `PAN` (`S3_0_C4_C2_3`) system register.
///
/// # Safety
///
/// The caller must ensure `FEAT_PAN` is implemented on the calling CPU
/// (`arm64_mmu_features_pan()`) and the CPU is executing at EL1 or higher
/// (`CurrentEL.EL >= 1`), as reading `S3_0_C4_C2_3` (`PAN`) is UNDEFINED otherwise.
#[inline]
pub unsafe fn arm64_read_pan() -> u64 {
    let pan: u64;
    // SAFETY: The caller guarantees `FEAT_PAN` is implemented and the CPU is at EL1 or higher, so
    // reading `S3_0_C4_C2_3` (`PAN`) is defined and has no memory or flag side effects.
    unsafe {
        core::arch::asm!(
            "mrs {}, s3_0_c4_c2_3",
            out(reg) pan,
            options(nomem, nostack, preserves_flags),
        );
    }
    pan
}

/// Returns whether FEAT_VHE (Virtualization Host Extensions) is supported by the CPU.
///
/// Returns `false` if called before the boot CPU's `arm64_feature_init` completes in
/// `arch_early_init`.
///
/// # Safety-usable invariant
///
/// If this function returns `true`, `arm64_feature_init` has completed and `FEAT_VHE` is supported
/// by the CPU.
#[inline]
pub fn arm64_mmu_features_vhe() -> bool {
    // SAFETY: `ARM64_MMU_FEATURES` is statically initialized with `vhe: false` and is only ever
    // written once by value on the boot CPU in `arm64_feature_init` with interrupts disabled and
    // before any secondary CPU starts, so no write can race with or alias this read.
    unsafe { feature::ARM64_MMU_FEATURES.vhe }
}

/// Returns whether FEAT_PMUv3 (Performance Monitors Extension v3) is supported by the CPU.
///
/// Returns `false` if called before the boot CPU's `arm64_feature_init` completes in
/// `arch_early_init`.
///
/// # Safety-usable invariant
///
/// If this function returns `true`, the boot CPU has detected `FEAT_PMUv3` in
/// `arm64_feature_init` and `FEAT_PMUv3` is supported on every online CPU (`arm64_cpu_early_init`
/// enables the cycle counter on each CPU before it comes online).
#[inline]
fn arm64_feat_pmuv3_enabled() -> bool {
    // SAFETY: `FEAT_PMUV3_ENABLED` is statically initialized to `false` and is only ever written
    // once on the boot CPU in `arm64_feature_init` with interrupts disabled and before any
    // secondary CPU starts, so no write can race with or alias this read.
    unsafe { feature::FEAT_PMUV3_ENABLED }
}

/// Architectural interrupt frame for aarch64 user space entry/exit.
///
/// The layout is validated against `ARM64_IFRAME_*` in `<arch/regs.h>` (used by `exceptions.S` and
/// `uspace_entry.S`). The registers are grouped into adjacent pairs for `ldp`/`stp` and so that
/// synchronous EL1-to-EL1 exception handlers can point `x29` at the `(r[29], elr)` pair as a
/// synthetic frame-pointer record for backtracing:
///
/// 1. `r[0..30]` are paired (`r[2n]` followed by `r[2n + 1]`).
/// 2. `elr` immediately follows `r[29]`.
/// 3. `spsr` immediately follows `elr`.
/// 4. `usp` immediately follows `lr`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Iframe {
    pub r: [u64; 30], // x0-x29
    /// `ELR_EL1` (must immediately follow `r[29]`).
    pub elr: u64,
    /// `SPSR_EL1` (must immediately follow `elr`).
    pub spsr: u64,
    /// `x30` (arm64 link register).
    pub lr: u64,
    /// `SP_EL0` if from a lower EL, otherwise the `SP` before the iframe was pushed.
    pub usp: u64,
}

pub type SyscallRegs = Iframe;

zr::static_assert!(core::mem::size_of::<Iframe>().is_multiple_of(16));
zr::static_assert!(
    core::mem::size_of::<Iframe>() == arm64_asm_bindings::ARM64_IFRAME_SIZE as usize
);
zr::static_assert!(
    core::mem::align_of::<Iframe>() == arm64_asm_bindings::ARM64_IFRAME_ALIGN as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r) == arm64_asm_bindings::ARM64_IFRAME_OFFSET_R as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r) + 30 * core::mem::size_of::<u64>()
        == core::mem::offset_of!(Iframe, elr)
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, elr) == arm64_asm_bindings::ARM64_IFRAME_OFFSET_ELR as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, elr) + core::mem::size_of::<u64>()
        == core::mem::offset_of!(Iframe, spsr)
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, lr) == arm64_asm_bindings::ARM64_IFRAME_OFFSET_LR as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, usp) == arm64_asm_bindings::ARM64_IFRAME_OFFSET_USP as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, lr) + core::mem::size_of::<u64>()
        == core::mem::offset_of!(Iframe, usp)
);

#[allow(unused_imports)]
pub use arch_types_bindings::{GeneralRegsSource, UserEntryState};

/// Virtual address where the kernel address space begins.
/// Below this is the user address space.
pub const KERNEL_ASPACE_BASE: usize = 0xffff000000000000;
zr::static_assert!(KERNEL_ASPACE_BASE == aspace_bindings::KERNEL_ASPACE_BASE as usize);

/// Virtual address where the kernel address space begins.
/// Below this is the user address space.
pub const KERNEL_ASPACE_SIZE: usize = 0x0001000000000000;
zr::static_assert!(KERNEL_ASPACE_SIZE == aspace_bindings::KERNEL_ASPACE_SIZE as usize);

/// Virtual address where the user-accessible address space begins.
/// Below this is wholly inaccessible.
pub const USER_ASPACE_BASE: usize = 0x0000000000200000;
zr::static_assert!(USER_ASPACE_BASE == aspace_bindings::USER_ASPACE_BASE as usize);

/// Virtual address where the user-accessible address space begins.
/// Below this is wholly inaccessible.
pub const USER_ASPACE_SIZE: usize = 0xffffff000000 - USER_ASPACE_BASE;
zr::static_assert!(USER_ASPACE_SIZE == aspace_bindings::USER_ASPACE_SIZE as usize);

/// Size of the restricted mode address space in unified address spaces.
/// We set the top of the restricted aspace to exactly halfway through the top
/// level page table.
pub const USER_RESTRICTED_ASPACE_SIZE: usize = (1usize << 47) - USER_ASPACE_BASE;
zr::static_assert!(
    USER_RESTRICTED_ASPACE_SIZE == aspace_bindings::USER_RESTRICTED_ASPACE_SIZE as usize
);

/// See ARM DDI 0487B.b, Table D4-25 for the maximum IPA range that can be used.
/// This size is based on a 4KB granule and a starting level of 1. We chose this
/// size due to the 40-bit physical address range on Cortex-A53.
pub const MMU_GUEST_SIZE_SHIFT: usize = aspace_bindings::MMU_GUEST_SIZE_SHIFT as usize;

/// Default `VTCR_EL2` flags for Stage-2 guest translation (`MMU_VTCR_EL2_FLAGS` in `mmu.h`).
pub const MMU_VTCR_EL2_FLAGS: u64 = aspace_bindings::kMmuVtcrEl2Flags;

// Submodule names the rest of the kernel resolves directly under `arch::arm64`: the arch API
// contract checked by `assert_arch_signatures!` in //zircon/kernel/arch/src/api.rs, and
// `arch_curr_cpu_num`, as riscv64 has it.
pub use arch::{
    arch_early_init, arch_enter_idle_state, arch_enter_uspace, arch_init, arch_late_init_percpu,
    arch_prepare_uspace, arch_prevm_init,
};
pub use mp::{arch_curr_cpu_num, arch_flush_state_and_halt, arch_mp_cpu_hotplug};
pub use restricted::{
    ArchSavedNormalState, dump, enter_full, enter_restricted,
    redirect_restricted_exception_to_normal, save_restricted_exception_state,
    save_restricted_iframe_state, save_restricted_syscall_state, save_state_pre_restricted_entry,
    validate_state_pre_restricted_entry,
};
pub use spinlock::{
    arch_spin_lock_non_instrumented, arch_spin_lock_trace_instrumented, arch_spin_trylock,
    arch_spin_unlock,
};
pub use thread::{
    ArchThread, arch_context_switch, arch_dump_thread, arch_get_current_compiler_thread_pointer,
    arch_get_current_thread, arch_reset_suspended_general_regs, arch_restore_user_state,
    arch_save_user_state, arch_set_suspended_general_regs, arch_thread_construct_first,
    arch_thread_get_blocked_fp, arch_thread_initialize,
};

#[cfg(ktest)]
/// Architecture unit tests for arm64.
#[unittest::suite(name = "arm64")]
mod arm64_tests {
    use super::vm::{is_kernel_address, is_user_accessible, is_valid_user_pc};
    use super::{Arm64PmuSetup, arm64_feat_pmuv3_enabled, arm64_get_boot_el, arm64_pmu_init, isb};
    use crate::arch_rs::InterruptDisableGuard;
    use crate::kernel::auto_preempt_disabler::AutoPreemptDisabler;
    use core::mem::DropGuard;
    use libarch::arm64::{
        PMCCFILTR_EL0, PMCNTENCLR_EL0, PMCNTENSET_EL0, PMCR_EL0, PMUSERENR_EL0,
        PerformanceMonitorsControlRegister, PerformanceMonitorsCountEnableRegister,
        PerformanceMonitorsCycleCountFilterRegister, PerformanceMonitorsUserEnableRegister,
    };
    use unittest::{assert_false, assert_true, expect_false, expect_true};

    /// Tests `periph_paddr_to_vaddr`.
    #[test]
    fn test_periph_paddr_to_vaddr() {
        assert_true!(
            super::periph_paddr_to_vaddr(crate::kernel::types::PAddr::from(u64::MAX)).is_none()
        );
    }

    /// Tests `is_user_accessible`.
    #[test]
    fn test_is_user_accessible() {
        assert_true!(is_user_accessible(0x0000_7fff_ffff_ffff));
        assert_false!(is_user_accessible(0x0080_0000_0000_0000));
        assert_false!(is_user_accessible(0xffff_ffff_8000_0000));
    }

    /// Tests `is_kernel_address`.
    #[test]
    fn test_is_kernel_address() {
        assert_true!(is_kernel_address(KERNEL_ASPACE_BASE));
        assert_true!(is_kernel_address(KERNEL_ASPACE_BASE + 0x1000));
        assert_true!(is_kernel_address(usize::MAX));
        assert_false!(is_kernel_address(0));
        assert_false!(is_kernel_address(0x1000));
        assert_false!(is_kernel_address(0x0000_7fff_ffff_ffff));
        assert_false!(is_kernel_address(KERNEL_ASPACE_BASE - 1));
    }

    /// Tests `is_valid_user_pc`.
    #[test]
    fn test_is_valid_user_pc() {
        // Null pointer is valid (used for threads intended to fault).
        assert_true!(is_valid_user_pc(0));
        // Valid userspace addresses.
        assert_true!(is_valid_user_pc(0x1000));
        assert_true!(is_valid_user_pc(0x0000_7fff_ffff_0000));
        // Inaccessible user address (bit 55 set).
        assert_false!(is_valid_user_pc(0x0080_0000_0000_0000));
        // Kernel address.
        assert_false!(is_valid_user_pc(KERNEL_ASPACE_BASE));
        assert_false!(is_valid_user_pc(0xffff_ffff_8000_0000));
    }

    /// Tests that `arm64_pmu_init` restores PMUv3 cycle counter state after reset.
    #[test]
    fn test_arm64_pmu_init_restores_cycle_counter() {
        if !arm64_feat_pmuv3_enabled() {
            return true;
        }

        let _apd = AutoPreemptDisabler::new();
        let _irqd = InterruptDisableGuard::new();
        // Always restore PMUv3 state on this CPU before re-enabling interrupts.
        let _restore = DropGuard::new((), |()| arm64_pmu_init());

        // Simulate the architectural state after a PSCI power-down reset.
        PMUSERENR_EL0.write(PerformanceMonitorsUserEnableRegister::new());
        PMCNTENCLR_EL0.write(*PerformanceMonitorsCountEnableRegister::new().set_c(true));
        let mut clobbered_pmccfiltr = PerformanceMonitorsCycleCountFilterRegister::new();
        clobbered_pmccfiltr.set_p(true).set_u(true).set_nsk(true).set_nsu(true).set_m(true);
        if arm64_get_boot_el() < 2 {
            clobbered_pmccfiltr.set_nsh(true);
        }
        PMCCFILTR_EL0.write(clobbered_pmccfiltr);
        PMCR_EL0.write(PerformanceMonitorsControlRegister::new());
        isb();

        // `PMCR_EL0.LC` is RES1 when EL0 does not support AArch32, so only check the RW bits here.
        expect_false!(PMCR_EL0.read().e());
        expect_false!(PMCNTENSET_EL0.read().c());
        expect_false!(PMUSERENR_EL0.read().cr());
        let cleared_pmccfiltr = PMCCFILTR_EL0.read();
        expect_true!(cleared_pmccfiltr.p());
        expect_true!(cleared_pmccfiltr.u());
        if arm64_get_boot_el() >= 2 {
            expect_false!(cleared_pmccfiltr.nsh());
        }
        expect_true!(Arm64PmuSetup::current() != Arm64PmuSetup::expected());

        arm64_pmu_init();

        let pmcr = PMCR_EL0.read();
        let pmccfiltr = PMCCFILTR_EL0.read();
        expect_true!(pmcr.e());
        expect_true!(pmcr.lc());
        expect_false!(pmccfiltr.p());
        expect_false!(pmccfiltr.u());
        expect_false!(pmccfiltr.nsk());
        expect_false!(pmccfiltr.nsu());
        expect_false!(pmccfiltr.m());
        if arm64_get_boot_el() >= 2 {
            expect_true!(pmccfiltr.nsh());
        } else {
            expect_false!(pmccfiltr.nsh());
        }
        expect_true!(PMCNTENSET_EL0.read().c());
        expect_true!(PMUSERENR_EL0.read().cr());
        expect_true!(Arm64PmuSetup::current() == Arm64PmuSetup::expected());
    }
}
