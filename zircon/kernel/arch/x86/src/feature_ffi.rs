// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use zx_types::zx_status_t;

use super::feature;

/// Flushes the L1D cache on `ZX_ERR_INVALID_ARGS` or `ZX_ERR_BAD_HANDLE` syscall returns when
/// speculative execution mitigations are enabled (`x86_cpu_maybe_l1d_flush`, called from
/// `syscall.S`).
///
/// # Safety
///
/// The caller must ensure that this function is called at CPL 0.
// SAFETY: Unique symbol name and C ABI signature matches `syscall.S`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_cpu_maybe_l1d_flush(syscall_return: zx_status_t) {
    // SAFETY: The caller guarantees execution at CPL 0.
    unsafe { feature::cpu_maybe_l1d_flush(syscall_return) };
}
