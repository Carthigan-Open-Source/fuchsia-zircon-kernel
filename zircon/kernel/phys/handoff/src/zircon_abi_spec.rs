// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/zircon-abi-spec.h>`.

use zr::static_assert;

use crate::ptr::KernelImagePtr;
use crate::{BootConstants, Handoff, bindings};

/// Rust counterpart of `ZirconAbiSpec::Stack` in `<phys/handoff/zircon-abi-spec.h>`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZirconAbiSpecStack {
    /// The size of the stack. Must be page-aligned.
    pub size_bytes: u32,

    /// The size of the unmapped 'guard' region to ensure lies below the mapped stack. Must be
    /// page-aligned.
    pub lower_guard_size_bytes: u32,

    /// The size of the unmapped 'guard' region to ensure lies above the mapped stack. Must be
    /// page-aligned.
    pub upper_guard_size_bytes: u32,
}

check_cpp_layout!(struct ZirconAbiSpecStack as bindings::ZirconAbiSpec_Stack {
    size_bytes,
    lower_guard_size_bytes,
    upper_guard_size_bytes,
});

/// Rust counterpart of `ZirconAbiSpec` in `<phys/handoff/zircon-abi-spec.h>`.
///
/// The kernel ABI specifications needed at the phys stage to properly prepare hand-off. The
/// contents are initialized in the definition of `kZirconAbiSpec`; physboot reads that directly
/// after loading and relocating the kernel image.
#[repr(C)]
pub struct ZirconAbiSpec {
    /// This never changes and is just checked by assertions; see [`ZirconAbiSpec::MAGIC`].
    pub magic: u64,

    /// These instruct physboot what kinds of stack to set up for the kernel.
    pub machine_stack: ZirconAbiSpecStack,
    pub shadow_call_stack: ZirconAbiSpecStack,
    pub unsafe_stack: ZirconAbiSpecStack,

    /// This instructs physboot where to enter the kernel. The kernel's first PC expects the ABI of
    /// the normal C function signature here, but the call is made at the top of the stack with a
    /// zero return address, and the function must not return.
    pub entry: unsafe extern "C" fn(*mut Handoff),

    /// This instructs physboot where to initialize the [`BootConstants`] before the kernel starts.
    /// Then the kernel just accesses `kBootConstants` directly.
    pub boot_constants: KernelImagePtr<BootConstants>,

    /// The chosen, page-aligned, dimensions of the kernel's address space, which may be more
    /// constrained than maximizing, hardware-prescribed values within a given system paging
    /// configuration.
    pub kernel_aspace_base: u64,
    pub kernel_aspace_size: u64,

    /// This tells physboot where the `gDebugBootSpinReady` variable sits. This variable is never
    /// actually touched by kernel code to implement the `kernel.debug.boot-spin` boot option, but
    /// physboot prints out its runtime address to aid in setting it manually when debugging.
    pub debug_boot_spin_ready: KernelImagePtr<bool>,

    /// This tells physboot the (relocated) address of the `.text` section, which is what GDB's
    /// `add-symbol-file` needs to be fed.
    pub text_start: KernelImagePtr<u8>,

    /// If set, this overrides the `kernel.bypass-debuglog` boot option to always on even if
    /// omitted or specified in the negative on the kernel command line.
    pub always_bypass_debuglog: bool,

    /// This is just used in physboot's version info text rendering.
    pub kernel_debug_level: u8,
}

check_cpp_layout!(struct ZirconAbiSpec as bindings::ZirconAbiSpec {
    magic,
    machine_stack,
    shadow_call_stack,
    unsafe_stack,
    entry,
    boot_constants,
    kernel_aspace_base,
    kernel_aspace_size,
    debug_boot_spin_ready,
    text_start,
    always_bypass_debuglog,
    kernel_debug_level,
});

impl ZirconAbiSpec {
    /// The expected value of `magic`.
    pub const MAGIC: u64 = 0xfeed_f00d_bad4_face;
}

static_assert!(ZirconAbiSpec::MAGIC == bindings::ZirconAbiSpec_kMagic);
