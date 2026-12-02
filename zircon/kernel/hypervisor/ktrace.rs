// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Hypervisor ktrace helpers.

use crate::ktrace::{duration_begin, duration_end, intern_string};

/// Metadata categories for VCPU blocking operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuMeta {
    /// Waiting for an interrupt.
    Interrupt = 0,
    /// Waiting for a port packet.
    Port = 1,
}

/// VCPU exit reasons.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuExit {
    /// GIC underflow maintenance interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    UnderflowMaintenanceInterrupt,
    /// Physical interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    PhysicalInterrupt,
    /// WFI instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    WfiInstruction,
    /// WFE instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    WfeInstruction,
    /// SMC instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    SmcInstruction,
    /// System register access trap (arm64).
    #[cfg(target_arch = "aarch64")]
    SystemInstruction,
    /// Stage-2 instruction abort (arm64).
    #[cfg(target_arch = "aarch64")]
    InstructionAbort,
    /// Stage-2 data abort (arm64).
    #[cfg(target_arch = "aarch64")]
    DataAbort,
    /// SError interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    SerrorInterrupt,

    /// Exception or non-maskable interrupt (x86_64).
    #[cfg(target_arch = "x86_64")]
    ExceptionOrNmi,
    /// External interrupt (x86_64).
    #[cfg(target_arch = "x86_64")]
    ExternalInterrupt,
    /// Interrupt-window exiting (x86_64).
    #[cfg(target_arch = "x86_64")]
    InterruptWindow,
    /// CPUID instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Cpuid,
    /// HLT instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Hlt,
    /// Control register access trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    ControlRegisterAccess,
    /// I/O instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    IoInstruction,
    /// RDMSR instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Rdmsr,
    /// WRMSR instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Wrmsr,
    /// VM-entry failure (x86_64).
    #[cfg(target_arch = "x86_64")]
    VmEntryFailure,
    /// EPT violation (x86_64).
    #[cfg(target_arch = "x86_64")]
    EptViolation,
    /// XSETBV instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Xsetbv,
    /// PAUSE instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Pause,
    /// VMCALL instruction trap (x86_64).
    #[cfg(target_arch = "x86_64")]
    Vmcall,
    /// Nested page table violation (x86_64 SVM).
    #[cfg(target_arch = "x86_64")]
    NptViolation,
    /// VMMCALL instruction trap (x86_64 SVM).
    #[cfg(target_arch = "x86_64")]
    Vmmcall,
    /// Guest shutdown / triple fault (x86_64 SVM).
    #[cfg(target_arch = "x86_64")]
    Shutdown,

    /// Unsupported guest operation or exit reason.
    NotSupported,
    /// Internal hypervisor failure handling VCPU exit.
    Failure,
}

/// VCPU block/unblock operation type.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuBlockOp {
    /// VCPU begins blocking.
    Block,
    /// VCPU finishes blocking.
    Unblock,
}

/// Records a VCPU block or unblock ktrace duration event.
pub fn ktrace_vcpu(block_op: VcpuBlockOp, meta: VcpuMeta) {
    let name = match meta {
        VcpuMeta::Interrupt => intern_string!("wait:interrupt"),
        VcpuMeta::Port => intern_string!("wait:port"),
    };
    match block_op {
        VcpuBlockOp::Block => {
            duration_begin!("kernel:arch", name, "meta #" => meta as u32);
        }
        VcpuBlockOp::Unblock => {
            duration_end!("kernel:arch", name);
        }
    }
}

/// Records a VCPU entry ktrace duration begin event.
#[inline]
pub fn ktrace_vcpu_enter() {
    duration_begin!("kernel:arch", "vcpu");
}

/// Records a VCPU exit ktrace duration end event.
pub fn ktrace_vcpu_exit(exit: VcpuExit, exit_address: u64) {
    let exit_type = match exit {
        #[cfg(target_arch = "aarch64")]
        VcpuExit::UnderflowMaintenanceInterrupt => {
            intern_string!("exit:underflow_maintenance_interrupt")
        }
        #[cfg(target_arch = "aarch64")]
        VcpuExit::PhysicalInterrupt => intern_string!("exit:physical_interrupt"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::WfiInstruction => intern_string!("exit:wfi_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::WfeInstruction => intern_string!("exit:wfe_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SmcInstruction => intern_string!("exit:smc_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SystemInstruction => intern_string!("exit:system_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::InstructionAbort => intern_string!("exit:instruction_abort"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::DataAbort => intern_string!("exit:data_abort"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SerrorInterrupt => intern_string!("exit:serror_interrupt"),

        #[cfg(target_arch = "x86_64")]
        VcpuExit::ExceptionOrNmi => intern_string!("exit:exception_or_nmi"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::ExternalInterrupt => intern_string!("exit:external_interrupt"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::InterruptWindow => intern_string!("exit:interrupt_window"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Cpuid => intern_string!("exit:cpuid"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Hlt => intern_string!("exit:hlt"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::ControlRegisterAccess => intern_string!("exit:control_register_access"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::IoInstruction => intern_string!("exit:io_instruction"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Rdmsr => intern_string!("exit:rdmsr"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Wrmsr => intern_string!("exit:wrmsr"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::VmEntryFailure => intern_string!("exit:vm_entry_failure"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::EptViolation => intern_string!("exit:ept_violation"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Xsetbv => intern_string!("exit:xsetbv"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Pause => intern_string!("exit:pause"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Vmcall => intern_string!("exit:vmcall"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::NptViolation => intern_string!("exit:npt_violation"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Vmmcall => intern_string!("exit:vmmcall"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Shutdown => intern_string!("exit:shutdown"),

        VcpuExit::NotSupported => intern_string!("exit:not_supported"),
        VcpuExit::Failure => intern_string!("exit:failure"),
    };
    duration_end!(
        "kernel:arch",
        "vcpu",
        "exit_address" => exit_address,
        "exit_type" => exit_type,
    );
}
