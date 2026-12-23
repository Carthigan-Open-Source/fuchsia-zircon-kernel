// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

mod amd;
pub mod apic;
pub mod arch;
mod arch_ffi;
mod arch_ops;
pub mod bootstrap16;
mod bootstrap16_ffi;
pub mod cache;
pub mod cpuid;
pub mod crashlog;
pub mod debugger;
mod descriptor;
mod descriptor_ffi;
pub mod exceptions;
mod exceptions_ffi;
#[cfg(ktest)]
mod fake_msr_access;
pub mod feature;
pub mod handoff;
mod handoff_ffi;
mod hwp;
#[path = "../hypervisor/mod.rs"]
pub mod hypervisor;
mod idle_states;
mod idt;
mod intel;
pub mod interrupts;
pub mod ioapic;
mod ioport;
pub mod lapic;
pub mod mmu;
mod mmu_mem_types;
pub mod mp;
mod mp_ffi;
#[cfg(any(console_enabled, ktest))]
mod msr;
#[cfg(console_enabled)]
mod msr_bench;
mod mwait_monitor;
mod page_tables;
pub mod platform_access;
#[cfg(ktest)]
mod platform_tests;
pub mod pv;
pub mod registers;
pub mod restricted;
pub mod smp;
mod smp_ffi;
mod spinlock;
pub(crate) mod start;
pub mod system_topology;
pub mod thread;
mod thread_ffi;
mod timer_freq;
mod user_copy;
pub mod vm;
pub mod x86;

pub use arch::{
    arch_enter_idle_state, arch_flush_state_and_halt, early_init as arch_early_init,
    enter_uspace as arch_enter_uspace, init as arch_init,
    late_init_percpu as arch_late_init_percpu, prepare_uspace as arch_prepare_uspace,
    prevm_init as arch_prevm_init,
};
pub use arch_ops::{
    arch_cpu_features, arch_cpu_sve_features, arch_disable_ints, arch_enable_ints,
    arch_interrupt_restore, arch_interrupt_save, arch_ints_disabled, arch_vm_features,
};
pub use cache::{arch_dcache_line_size, arch_icache_line_size};
pub use debugger::{
    get_instruction_pointer as arch_get_instruction_pointer,
    set_return_instruction_pointer as arch_set_return_instruction_pointer,
};
pub use exceptions::{SYSCALL_REGS_SOURCE, set_syscall_return, syscall_arg, syscall_num_and_pc};
pub use ioport::IoBitmap;
pub use mmu::handoff_page_tables_from_physboot;
pub use mp::{
    arch_blocking_disallowed, arch_curr_cpu_num, arch_get_curr_percpu, arch_get_restricted_flag,
    arch_max_num_cpus, arch_set_blocking_disallowed, arch_set_restricted_flag,
};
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
    ArchThread, arch_get_current_compiler_thread_pointer, arch_get_current_thread,
    context_switch as arch_context_switch, dump_thread as arch_dump_thread,
    reset_suspended_general_regs as arch_reset_suspended_general_regs,
    restore_user_state as arch_restore_user_state, save_user_state as arch_save_user_state,
    set_suspended_general_regs as arch_set_suspended_general_regs,
    thread_construct_first as arch_thread_construct_first,
    thread_get_blocked_fp as arch_thread_get_blocked_fp,
    thread_initialize as arch_thread_initialize,
};
pub use user_copy::{
    arch_copy_from_user, arch_copy_from_user_capture_faults, arch_copy_to_user,
    arch_copy_to_user_capture_faults,
};

#[cfg(ktest)]
use zx_status::Status;

use arch_x86_aspace_bindings as aspace_bindings;

pub const MAX_CACHE_LINE: usize = 64;
#[repr(align(64))]
pub struct CpuAlignMarker;

/// Kernel 64-bit code segment selector (GDT index 2: `2 << 3 = 0x10`).
pub const CODE_64_SELECTOR: u16 = 0x10;
zr::static_assert!(CODE_64_SELECTOR as u32 == x86_asm_bindings::CODE_64_SELECTOR);

/// 32-bit compatibility user code selector (GDT index 4 with Requested Privilege Level 3:
/// `(4 << 3) | 3 = 0x23`), used as the `IA32_STAR[63:48]` base.
pub const USER_CODE_SELECTOR: u16 = 0x20 | 3;

/// User 64-bit code segment selector (GDT index 6 with Requested Privilege Level 3:
/// `(6 << 3) | 3 = 0x33`).
///
/// See [intel/vol3]: 3.4.2 Segment Selectors, and
/// [amd/vol2]: 4.5.1 Segment Selectors.
const USER_CODE_64_SELECTOR: u64 = 0x30 | 3;

/// User data segment selector (GDT index 5 with Requested Privilege Level 3:
/// `(5 << 3) | 3 = 0x2b`).
///
/// See [intel/vol3]: 3.4.2 Segment Selectors, and
/// [amd/vol2]: 4.5.1 Segment Selectors.
const USER_DATA_SELECTOR: u64 = 0x28 | 3;

/// Registers saved on entering the kernel via interrupt or fault (`X86_IFRAME_*` in
/// `<arch/regs.h>`). Looked up by DWARF path in `//zircon/kernel/scripts/vmzircon-gdb.py`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Iframe {
    // Pushed by common handler.
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    /// Pushed by stub.
    pub vector: u64,
    /// Pushed by interrupt or stub.
    pub err_code: u64,
    // Pushed by interrupt.
    pub ip: u64,
    pub cs: u64,
    pub flags: u64,
    pub user_sp: u64,
    pub user_ss: u64,
}

/// User general-purpose integer registers saved during syscalls.
///
/// Layout must stay in sync with `syscall.S`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct SyscallRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
    /// Last field so `syscall.S` can simply `pop %rsp` when returning from a syscall.
    pub rsp: u64,
}

zr::static_assert!(core::mem::size_of::<Iframe>() == x86_asm_bindings::X86_IFRAME_SIZE as usize);
zr::static_assert!(core::mem::align_of::<Iframe>() == x86_asm_bindings::X86_IFRAME_ALIGN as usize);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rdi) == x86_asm_bindings::X86_IFRAME_OFFSET_RDI as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rsi) == x86_asm_bindings::X86_IFRAME_OFFSET_RSI as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rbp) == x86_asm_bindings::X86_IFRAME_OFFSET_RBP as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rbx) == x86_asm_bindings::X86_IFRAME_OFFSET_RBX as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rdx) == x86_asm_bindings::X86_IFRAME_OFFSET_RDX as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rcx) == x86_asm_bindings::X86_IFRAME_OFFSET_RCX as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, rax) == x86_asm_bindings::X86_IFRAME_OFFSET_RAX as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r8) == x86_asm_bindings::X86_IFRAME_OFFSET_R8 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r9) == x86_asm_bindings::X86_IFRAME_OFFSET_R9 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r10) == x86_asm_bindings::X86_IFRAME_OFFSET_R10 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r11) == x86_asm_bindings::X86_IFRAME_OFFSET_R11 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r12) == x86_asm_bindings::X86_IFRAME_OFFSET_R12 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r13) == x86_asm_bindings::X86_IFRAME_OFFSET_R13 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r14) == x86_asm_bindings::X86_IFRAME_OFFSET_R14 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, r15) == x86_asm_bindings::X86_IFRAME_OFFSET_R15 as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, vector) == x86_asm_bindings::X86_IFRAME_OFFSET_VECTOR as usize
);
zr::static_assert!(core::mem::offset_of!(Iframe, err_code) == 128);
zr::static_assert!(
    core::mem::offset_of!(Iframe, ip) == x86_asm_bindings::X86_IFRAME_OFFSET_IP as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, cs) == x86_asm_bindings::X86_IFRAME_OFFSET_CS as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, flags) == x86_asm_bindings::X86_IFRAME_OFFSET_FLAGS as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, user_sp) == x86_asm_bindings::X86_IFRAME_OFFSET_USER_SP as usize
);
zr::static_assert!(
    core::mem::offset_of!(Iframe, user_ss) == x86_asm_bindings::X86_IFRAME_OFFSET_USER_SS as usize
);

zr::static_assert!(core::mem::size_of::<SyscallRegs>() == 144);
zr::static_assert!(core::mem::align_of::<SyscallRegs>() == 8);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rax) == 0);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rbx) == 8);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rcx) == 16);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rdx) == 24);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rsi) == 32);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rdi) == 40);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rbp) == 48);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r8) == 56);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r9) == 64);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r10) == 72);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r11) == 80);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r12) == 88);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r13) == 96);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r14) == 104);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, r15) == 112);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rip) == 120);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rflags) == 128);
zr::static_assert!(core::mem::offset_of!(SyscallRegs, rsp) == 136);

use super::{GeneralRegsSource, UserEntryState};

/// Virtual address where the kernel address space begins.
/// Below this is the user address space.
pub const KERNEL_ASPACE_BASE: usize = 0xffffff8000000000; // -512GB
zr::static_assert!(KERNEL_ASPACE_BASE == aspace_bindings::KERNEL_ASPACE_BASE as usize);

/// Virtual address where the kernel address space begins.
/// Below this is the user address space.
pub const KERNEL_ASPACE_SIZE: usize = 0x0000008000000000;
zr::static_assert!(KERNEL_ASPACE_SIZE == aspace_bindings::KERNEL_ASPACE_SIZE as usize);

/// Virtual address where the user-accessible address space begins.
/// Below this is wholly inaccessible.
pub const USER_ASPACE_BASE: usize = 0x0000000000200000; // 2MB
zr::static_assert!(USER_ASPACE_BASE == aspace_bindings::USER_ASPACE_BASE as usize);

/// We set the top of user address space to be (1 << 47) - 4k.
/// See //docs/concepts/kernel/sysret_problem.md for why we subtract 4k here.
pub const USER_ASPACE_SIZE: usize = (1usize << 47) - 4096 - USER_ASPACE_BASE;
zr::static_assert!(USER_ASPACE_SIZE == aspace_bindings::USER_ASPACE_SIZE as usize);

/// Size of the restricted mode address space in unified address spaces.
/// We set the top of the restricted aspace to exactly halfway through the PML4.
pub const USER_RESTRICTED_ASPACE_SIZE: usize = (1usize << 46) - USER_ASPACE_BASE;
zr::static_assert!(
    USER_RESTRICTED_ASPACE_SIZE == aspace_bindings::USER_RESTRICTED_ASPACE_SIZE as usize
);

pub const MMU_GUEST_SIZE_SHIFT: usize = aspace_bindings::MMU_GUEST_SIZE_SHIFT as usize;

#[cfg(ktest)]
/// Architecture unit tests for x86.
#[unittest::suite(name = "x86")]
mod x86_tests {
    use super::vm::{is_kernel_address, is_user_accessible, is_valid_user_pc};
    use unittest::{assert_err, assert_false, assert_ok, assert_true};
    use zx_types::zx_restricted_state_t;

    /// Tests `is_user_accessible`.
    #[test]
    fn test_is_user_accessible() {
        assert_true!(is_user_accessible(0x00000000_00100000));
        assert_true!(is_user_accessible(0x00007fff_ffffffff));
        assert_false!(is_user_accessible(0x00008000_00000000));
        assert_false!(is_user_accessible(0xffff8000_00000000));
    }

    /// Tests `validate_state_pre_restricted_entry`.
    #[test]
    fn test_validate_state_pre_restricted_entry() {
        let state = zx_restricted_state_t { ip: 0x1000, ..Default::default() };
        assert_ok!(validate_state_pre_restricted_entry(&state));

        let state_bad = zx_restricted_state_t { ip: 0xffff_8000_0000_0000, ..Default::default() };
        assert_err!(validate_state_pre_restricted_entry(&state_bad), Status::BAD_STATE);
    }

    /// Tests `dump`.
    #[test]
    fn test_dump() {
        let state = zx_restricted_state_t::default();
        dump(&state);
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
        // Non-canonical address.
        assert_false!(is_valid_user_pc(0x0000_8000_0000_0000));
        // Kernel address.
        assert_false!(is_valid_user_pc(KERNEL_ASPACE_BASE));
        assert_false!(is_valid_user_pc(0xffff_8000_0000_0000));
    }
}
