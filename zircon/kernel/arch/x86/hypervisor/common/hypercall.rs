// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic KVM hypercall handling (`VMCALL` / `VMMCALL`).

use debug::dprintf;
use zx_status::Status;
use zx_types::zx_vaddr_t;

use super::pv::pv_clock_populate_offset;
use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::state_invalidator::Invalidate;

/// The status a hypercall returns to the guest in RAX.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct VmCallStatus(pub(in super::super) i64);

impl VmCallStatus {
    const OK: Self = Self(0);
    const NOT_PERMITTED: Self = Self(-1);
    const FAULT: Self = Self(-14);
    const NOT_SUPPORTED: Self = Self(-95);
    const UNKNOWN_HYPERCALL: Self = Self(-1000);
}

/// The type of a KVM hypercall.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct VmCallType(u64);

impl VmCallType {
    pub(in super::super) const CLOCK_PAIRING: Self = Self(9);
}

/// Stores hypercall type and arguments read from guest registers.
pub(in super::super) struct VmCallInfo {
    pub(in super::super) r#type: VmCallType,
    pub(in super::super) arg: [u64; 4],
}

impl VmCallInfo {
    /// Builds a `VmCallInfo` from the guest's `RAX`, `RBX`, `RCX`, `RDX`, and `RSI` registers.
    ///
    /// ABI is documented in Linux kernel documentation (`Documentation/virt/kvm/hypercalls.rst`).
    pub(in super::super) fn new(rax: u64, rbx: u64, rcx: u64, rdx: u64, rsi: u64) -> Self {
        Self { r#type: VmCallType(rax), arg: [rbx, rcx, rdx, rsi] }
    }
}

#[cold]
#[inline(never)]
fn log_unsupported_clock_pairing_type(clock_type: u64) {
    dprintf!(
        INFO,
        "hypervisor: CLOCK_PAIRING hypercall doesn't support clock type {}\n",
        clock_type
    );
}

#[cold]
#[inline(never)]
fn log_clock_offset_error(status: Status) {
    dprintf!(INFO, "hypervisor: Failed to populate lock offset with error {}\n", status.into_raw());
}

#[cold]
#[inline(never)]
fn log_unknown_hypercall(type_: u64, arg0: u64, arg1: u64, arg2: u64, arg3: u64) {
    dprintf!(
        INFO,
        "hypervisor: Unknown hypercall {} (arg0={:#x}, arg1={:#x}, arg2={:#x}, arg3={:#x})\n",
        type_,
        arg0,
        arg1,
        arg2,
        arg3
    );
}

/// Handles a guest hypercall (`VMCALL` on VMX, `VMMCALL` on SVM) and returns the status to store
/// in guest `RAX`.
///
/// The caller must advance guest RIP before calling this function. When `is_cpl0` is true, this
/// invalidates `state` before performing potentially blocking guest memory operations.
#[inline]
pub(in super::super) fn handle_hypercall<S: Invalidate>(
    is_cpl0: bool,
    info: &VmCallInfo,
    gpa: &GuestPhysicalAspace,
    state: &mut S,
) -> VmCallStatus {
    if !is_cpl0 {
        core::hint::cold_path();
        return VmCallStatus::NOT_PERMITTED;
    }
    state.invalidate();

    // We never fail in case of hypercalls, we just return/propagate errors to the caller.
    match info.r#type {
        VmCallType::CLOCK_PAIRING => {
            if info.arg[1] != 0 {
                log_unsupported_clock_pairing_type(info.arg[1]);
                return VmCallStatus::NOT_SUPPORTED;
            }
            if let Err(status) = pv_clock_populate_offset(gpa, info.arg[0] as zx_vaddr_t) {
                log_clock_offset_error(status);
                return VmCallStatus::FAULT;
            }
            VmCallStatus::OK
        }
        _ => {
            log_unknown_hypercall(
                info.r#type.0,
                info.arg[0],
                info.arg[1],
                info.arg[2],
                info.arg[3],
            );
            VmCallStatus::UNKNOWN_HYPERCALL
        }
    }
}
