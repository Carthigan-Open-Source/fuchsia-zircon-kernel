// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Hypervisor ktrace helpers.

use crate::ktrace_rs::{duration_begin, duration_end, resolve_string};

/// Metadata categories for VCPU blocking operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuMeta {
    /// Waiting for an interrupt.
    Interrupt = 0,
    /// Waiting for a port packet.
    Port = 1,
}

/// VCPU exit reasons.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuExit {
    /// GIC underflow maintenance interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    UnderflowMaintenanceInterrupt = 0,
    /// Physical interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    PhysicalInterrupt = 1,
    /// WFI instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    WfiInstruction = 2,
    /// WFE instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    WfeInstruction = 3,
    /// SMC instruction trap (arm64).
    #[cfg(target_arch = "aarch64")]
    SmcInstruction = 4,
    /// System register access trap (arm64).
    #[cfg(target_arch = "aarch64")]
    SystemInstruction = 5,
    /// Stage-2 instruction abort (arm64).
    #[cfg(target_arch = "aarch64")]
    InstructionAbort = 6,
    /// Stage-2 data abort (arm64).
    #[cfg(target_arch = "aarch64")]
    DataAbort = 7,
    /// SError interrupt (arm64).
    #[cfg(target_arch = "aarch64")]
    SerrorInterrupt = 8,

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

    /// Unsupported guest operation or exit reason.
    NotSupported,
    /// Internal hypervisor failure handling VCPU exit.
    Failure,
}

#[cfg(target_arch = "aarch64")]
zr::static_assert!(VcpuExit::Failure as u8 == 10);

#[cfg(target_arch = "aarch64")]
impl VcpuExit {
    /// Converts a raw `u8` C++ `VcpuExit` discriminant from `<hypervisor/ktrace.h>`.
    #[inline]
    pub(super) const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            x if x == Self::UnderflowMaintenanceInterrupt as u8 => {
                Some(Self::UnderflowMaintenanceInterrupt)
            }
            x if x == Self::PhysicalInterrupt as u8 => Some(Self::PhysicalInterrupt),
            x if x == Self::WfiInstruction as u8 => Some(Self::WfiInstruction),
            x if x == Self::WfeInstruction as u8 => Some(Self::WfeInstruction),
            x if x == Self::SmcInstruction as u8 => Some(Self::SmcInstruction),
            x if x == Self::SystemInstruction as u8 => Some(Self::SystemInstruction),
            x if x == Self::InstructionAbort as u8 => Some(Self::InstructionAbort),
            x if x == Self::DataAbort as u8 => Some(Self::DataAbort),
            x if x == Self::SerrorInterrupt as u8 => Some(Self::SerrorInterrupt),
            x if x == Self::NotSupported as u8 => Some(Self::NotSupported),
            x if x == Self::Failure as u8 => Some(Self::Failure),
            _ => None,
        }
    }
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
        VcpuMeta::Interrupt => resolve_string!("wait:interrupt"),
        VcpuMeta::Port => resolve_string!("wait:port"),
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
            resolve_string!("exit:underflow_maintenance_interrupt")
        }
        #[cfg(target_arch = "aarch64")]
        VcpuExit::PhysicalInterrupt => resolve_string!("exit:physical_interrupt"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::WfiInstruction => resolve_string!("exit:wfi_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::WfeInstruction => resolve_string!("exit:wfe_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SmcInstruction => resolve_string!("exit:smc_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SystemInstruction => resolve_string!("exit:system_instruction"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::InstructionAbort => resolve_string!("exit:instruction_abort"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::DataAbort => resolve_string!("exit:data_abort"),
        #[cfg(target_arch = "aarch64")]
        VcpuExit::SerrorInterrupt => resolve_string!("exit:serror_interrupt"),

        #[cfg(target_arch = "x86_64")]
        VcpuExit::ExceptionOrNmi => resolve_string!("exit:exception_or_nmi"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::ExternalInterrupt => resolve_string!("exit:external_interrupt"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::InterruptWindow => resolve_string!("exit:interrupt_window"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Cpuid => resolve_string!("exit:cpuid"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Hlt => resolve_string!("exit:hlt"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::ControlRegisterAccess => resolve_string!("exit:control_register_access"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::IoInstruction => resolve_string!("exit:io_instruction"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Rdmsr => resolve_string!("exit:rdmsr"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Wrmsr => resolve_string!("exit:wrmsr"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::VmEntryFailure => resolve_string!("exit:vm_entry_failure"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::EptViolation => resolve_string!("exit:ept_violation"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Xsetbv => resolve_string!("exit:xsetbv"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Pause => resolve_string!("exit:pause"),
        #[cfg(target_arch = "x86_64")]
        VcpuExit::Vmcall => resolve_string!("exit:vmcall"),

        VcpuExit::NotSupported => resolve_string!("exit:not_supported"),
        VcpuExit::Failure => resolve_string!("exit:failure"),
    };
    duration_end!(
        "kernel:arch",
        "vcpu",
        "exit_address" => exit_address,
        "exit_type" => exit_type,
    );
}
