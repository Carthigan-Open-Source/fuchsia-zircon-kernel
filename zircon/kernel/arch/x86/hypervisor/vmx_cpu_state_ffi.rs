// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::MaybeUninit;
use zx_status::Status;

use super::vmx_cpu_state::{
    VmxInfo, VmxPage, alloc_vmx_state, broadcast_invept, cr_is_invalid, free_vmx_state,
    vmx_ept_supports_large_pages,
};

// TODO(https://fxbug.dev/576430432): Remove `rust_vmx_info_init`, `rust_vmx_page_alloc`,
// `rust_alloc_vmx_state`, `rust_free_vmx_state` and `rust_cr_is_invalid` once vcpu.cc and
// vmx_test.cc are ported to Rust.

/// FFI entry point for `VmxInfo::VmxInfo`.
///
/// # Safety
///
/// The current CPU must support VMX (`X86_FEATURE_VMX`).
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vmx_info_init(info: &mut MaybeUninit<VmxInfo>) {
    // SAFETY: The caller guarantees that the CPU supports VMX.
    info.write(unsafe { VmxInfo::new() });
}

/// FFI entry point for `VmxPage::Alloc`.
#[unsafe(no_mangle)]
extern "C" fn rust_vmx_page_alloc(
    page: &mut VmxPage,
    vmx_info: &VmxInfo,
    fill: u8,
) -> Result<(), Status> {
    page.alloc(vmx_info, fill)
}

/// FFI entry point for `alloc_vmx_state`.
///
/// # Safety
///
/// `LK_INIT_LEVEL_KERNEL` initialization must have completed, and no CPU may be unplugged while
/// `rust_alloc_vmx_state` runs or, if it returns `Ok(())`, until the matching call to
/// `rust_free_vmx_state` completes.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_alloc_vmx_state() -> Result<(), Status> {
    // SAFETY: The caller guarantees the preconditions of `alloc_vmx_state`.
    unsafe { alloc_vmx_state() }
}

/// FFI entry point for `free_vmx_state`.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_KERNEL` initialization has completed, at most once for each
/// prior successful call to `alloc_vmx_state`, only after any VMCSs used under that guest have been
/// `VMCLEAR`ed and will not be used again without re-initializing, and while no CPUs have been
/// unplugged since VMX was enabled or are being unplugged concurrently.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_free_vmx_state() {
    // SAFETY: The caller guarantees the preconditions of `free_vmx_state`.
    unsafe { free_vmx_state() }
}

/// FFI entry point for `cr_is_invalid`.
///
/// # Safety
///
/// The current CPU must support VMX (`X86_FEATURE_VMX`), and `fixed0_msr` and `fixed1_msr` must be
/// the IA32_VMX_CR0_FIXED0/1 or IA32_VMX_CR4_FIXED0/1 MSRs.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_cr_is_invalid(cr_value: u64, fixed0_msr: u32, fixed1_msr: u32) -> bool {
    // SAFETY: The caller guarantees the preconditions of `cr_is_invalid`.
    unsafe { cr_is_invalid(cr_value, fixed0_msr, fixed1_msr) }
}

/// FFI entry point for `broadcast_invept`.
#[unsafe(no_mangle)]
extern "C" fn rust_broadcast_invept(eptp: u64) {
    broadcast_invept(eptp)
}

/// FFI entry point for `vmx_ept_supports_large_pages`.
#[unsafe(no_mangle)]
extern "C" fn rust_vmx_ept_supports_large_pages() -> bool {
    vmx_ept_supports_large_pages()
}
