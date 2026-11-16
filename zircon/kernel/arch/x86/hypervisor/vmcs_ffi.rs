// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// `rustc` lints against `#[inline]` on `#[no_mangle]` functions as it does not emit cross-crate
// Rust metadata for them, but it still emits LLVM `inlinehint`, which cross-language ThinLTO
// requires to inline `asm!`-bearing functions into C++.
#![expect(unused_attributes)]

use core::mem::MaybeUninit;
use zx_status::Status;
use zx_types::zx_paddr_t;

use super::vmcs::{
    AutoVmcs, VmcsField16, VmcsField32, VmcsField64, VmcsFieldXX, cr0_is_invalid, vmclear, vmptrld,
    vmwrite,
};
use crate::hypervisor::state_invalidator::Invalidate;
use crate::kernel::types::PAddr;

// TODO(https://fxbug.dev/576430432): Remove these entry points once vcpu.cc and vmexit.cc are
// ported to Rust.
//
// The safe entry points below that take `&AutoVmcs` or `&mut AutoVmcs` rely on the C++ facade in
// `vcpu_priv.h` only passing a live `AutoVmcs` that was initialized by `rust_auto_vmcs_init`, and
// only using it on the thread that created it. The pointer is the facade's `this`, which spans
// its `storage_`, and no other reference to it is live for the duration of each call.

/// FFI entry point for `AutoVmcs::AutoVmcs`.
///
/// # Safety
///
/// See [`AutoVmcs::new`]. In addition, the initialized `vmcs` must be destroyed with
/// `rust_auto_vmcs_destroy` on the calling thread.
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_init(
    vmcs: &mut MaybeUninit<AutoVmcs>,
    vmcs_address: zx_paddr_t,
    clear: bool,
) {
    // SAFETY: The caller upholds the contract of `AutoVmcs::new`.
    let auto_vmcs = unsafe { AutoVmcs::new(PAddr(vmcs_address), clear) };
    vmcs.write(auto_vmcs);
}

/// FFI entry point for `AutoVmcs::~AutoVmcs`.
///
/// # Safety
///
/// `vmcs` must have been initialized by `rust_auto_vmcs_init` on the calling thread and not yet
/// destroyed, must not be used again, and no spinlocks or active `ChainLockTransaction` may be
/// held.
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_destroy(vmcs: &mut MaybeUninit<AutoVmcs>) {
    // SAFETY: The caller guarantees that `vmcs` was initialized by `rust_auto_vmcs_init` on this
    // thread and has not yet been dropped, and is not used again.
    unsafe { vmcs.assume_init_drop() };
}

/// FFI entry point for `AutoVmcs::Invalidate`.
#[inline]
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_invalidate(vmcs: &mut AutoVmcs) {
    vmcs.invalidate()
}

/// FFI entry point for `AutoVmcs::InterruptWindowExiting`.
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_interrupt_window_exiting(vmcs: &mut AutoVmcs, enable: bool) {
    vmcs.interrupt_window_exiting(enable)
}

/// FFI entry point for `AutoVmcs::IssueInterrupt`.
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_issue_interrupt(vmcs: &mut AutoVmcs, vector: u32) {
    vmcs.issue_interrupt(vector)
}

/// FFI entry point for `AutoVmcs::Read(VmcsField16)`.
#[inline]
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_read16(vmcs: &AutoVmcs, field: VmcsField16) -> u16 {
    vmcs.read(field)
}

/// FFI entry point for `AutoVmcs::Read(VmcsField32)`.
#[inline]
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_read32(vmcs: &AutoVmcs, field: VmcsField32) -> u32 {
    vmcs.read(field)
}

/// FFI entry point for `AutoVmcs::Read(VmcsField64)`.
#[inline]
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_read64(vmcs: &AutoVmcs, field: VmcsField64) -> u64 {
    vmcs.read(field)
}

/// FFI entry point for `AutoVmcs::Read(VmcsFieldXX)`.
#[inline]
#[unsafe(no_mangle)]
extern "C" fn rust_auto_vmcs_read_xx(vmcs: &AutoVmcs, field: VmcsFieldXX) -> u64 {
    vmcs.read(field)
}

/// FFI entry point for `AutoVmcs::Write(VmcsField16, uint16_t)`.
///
/// # Safety
///
/// See [`AutoVmcs::write`].
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_write16(vmcs: &mut AutoVmcs, field: VmcsField16, val: u16) {
    // SAFETY: The caller upholds the contract of `AutoVmcs::write`.
    unsafe { vmcs.write(field, val) }
}

/// FFI entry point for `AutoVmcs::Write(VmcsField32, uint32_t)`.
///
/// # Safety
///
/// See [`AutoVmcs::write`].
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_write32(vmcs: &mut AutoVmcs, field: VmcsField32, val: u32) {
    // SAFETY: The caller upholds the contract of `AutoVmcs::write`.
    unsafe { vmcs.write(field, val) }
}

/// FFI entry point for `AutoVmcs::Write(VmcsField64, uint64_t)`.
///
/// # Safety
///
/// See [`AutoVmcs::write`].
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_write64(vmcs: &mut AutoVmcs, field: VmcsField64, val: u64) {
    // SAFETY: The caller upholds the contract of `AutoVmcs::write`.
    unsafe { vmcs.write(field, val) }
}

/// FFI entry point for `AutoVmcs::Write(VmcsFieldXX, uint64_t)`.
///
/// # Safety
///
/// See [`AutoVmcs::write`].
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_write_xx(vmcs: &mut AutoVmcs, field: VmcsFieldXX, val: u64) {
    // SAFETY: The caller upholds the contract of `AutoVmcs::write`.
    unsafe { vmcs.write(field, val) }
}

/// FFI entry point for `AutoVmcs::SetControl`.
///
/// # Safety
///
/// See [`AutoVmcs::set_control`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_auto_vmcs_set_control(
    vmcs: &mut AutoVmcs,
    controls: VmcsField32,
    true_msr: u64,
    old_msr: u64,
    set: u32,
    clear: u32,
) -> Result<(), Status> {
    // SAFETY: The caller upholds the contract of `AutoVmcs::set_control`.
    unsafe { vmcs.set_control(controls, true_msr, old_msr, set, clear) }
}

/// FFI entry point for `cr0_is_invalid`.
#[unsafe(no_mangle)]
extern "C" fn rust_cr0_is_invalid(vmcs: &AutoVmcs, cr0_value: u64) -> bool {
    cr0_is_invalid(vmcs, cr0_value)
}

/// FFI entry point for `vmptrld`.
///
/// # Safety
///
/// See [`vmptrld`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmptrld(pa: zx_paddr_t) {
    // SAFETY: The caller upholds the contract of `vmptrld`.
    unsafe { vmptrld(pa) }
}

/// FFI entry point for `vmclear`.
///
/// # Safety
///
/// See [`vmclear`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmclear(pa: zx_paddr_t) {
    // SAFETY: The caller upholds the contract of `vmclear`.
    unsafe { vmclear(pa) }
}

/// FFI entry point for `vmwrite`.
///
/// # Safety
///
/// See [`vmwrite`].
#[inline]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmwrite(field: u64, val: u64) {
    // SAFETY: The caller upholds the contract of `vmwrite`.
    unsafe { vmwrite(field, val) }
}
