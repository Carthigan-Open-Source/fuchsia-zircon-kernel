// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![allow(unexpected_cfgs)]

use core::ffi::{VaList, c_char, c_void};

// TODO(https://fxbug.dev/587672176): Remove after Rust rolls past
// https://github.com/rust-lang/rust/pull/161922.
#[cfg(any(
    __rust_toolchain = "x5ZLZGkwNeBRmM9pth9Ofwu-bWGXhFRRW_69YXxeIrcC",
    __rust_toolchain = "XcMnB0WSf0p57cXE526v7oVWHO-4REcwkBGuVVqnPC8C",
    __rust_toolchain = "ZR5ZxjAs2XDo_JxcgsTO_2QBEDkx9nc690WlJs7yOyUC",
    __rust_toolchain = "Mz5fy5bhiwaLmFTjreZE5GuMv9yjeQzPQwzCRhRvPF4C",
    __rust_toolchain = "Q70zuyx3hJOmdc3rmdoOKGbXdALzYS1OB3zHskjevO0C",
))]
unsafe extern "C" {
    /// Returns the return address of the specified call frame (`level == 0` for the current
    /// function).
    ///
    /// # Safety
    ///
    /// `level` must be `0`.
    #[link_name = "llvm.returnaddress"]
    pub(crate) fn return_address(level: i32) -> *mut c_void;

    /// Returns the frame pointer of the specified call frame (`level == 0` for the current
    /// function).
    ///
    /// # Safety
    ///
    /// `level` must be `0`.
    #[link_name = "llvm.frameaddress"]
    pub fn frame_address(level: i32) -> *mut c_void;
}

#[cfg(not(any(
    __rust_toolchain = "x5ZLZGkwNeBRmM9pth9Ofwu-bWGXhFRRW_69YXxeIrcC",
    __rust_toolchain = "XcMnB0WSf0p57cXE526v7oVWHO-4REcwkBGuVVqnPC8C",
    __rust_toolchain = "ZR5ZxjAs2XDo_JxcgsTO_2QBEDkx9nc690WlJs7yOyUC",
    __rust_toolchain = "Mz5fy5bhiwaLmFTjreZE5GuMv9yjeQzPQwzCRhRvPF4C",
    __rust_toolchain = "Q70zuyx3hJOmdc3rmdoOKGbXdALzYS1OB3zHskjevO0C",
)))]
unsafe extern "llvm-intrinsic" {
    /// Returns the return address of the specified call frame (`level == 0` for the current
    /// function).
    ///
    /// # Safety
    ///
    /// `level` must be `0`.
    #[link_name = "llvm.returnaddress"]
    pub(crate) fn return_address(level: i32) -> *mut c_void;

    /// Returns the frame pointer of the specified call frame (`level == 0` for the current
    /// function).
    ///
    /// # Safety
    ///
    /// `level` must be `0`.
    #[link_name = "llvm.frameaddress"]
    pub fn frame_address(level: i32) -> *mut c_void;
}

/// Inline functions in libc++ headers call this via `std::__libcpp_verbose_abort`.
///
/// # Safety
///
/// `fmt` must be non-null and point to a valid NUL-terminated C format string whose format
/// specifiers match the arguments in `ap`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vpanic(
    pc: *mut c_void,
    frame: *mut c_void,
    fmt: *const c_char,
    ap: VaList<'_>,
) -> ! {
    // SAFETY: Upheld by the caller per this function's `# Safety` contract.
    unsafe { super::debug::vpanic(pc, frame, fmt, ap) }
}
