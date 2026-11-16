// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Cross-architecture user exception context types and helpers (`<arch/exception.h>`).

use zx_types::zx_exception_report_t;

/// Architectural exception context (`arch_exception_context_t`).
pub type ArchExceptionContext = crate::arch_rs::exceptions::ArchExceptionContext;

/// Dumps architecture-specific state to the console. `context` typically comes from a call to
/// `dispatch_user_exception`. Implemented by arch code. The context is always describing an
/// exception on the current thread.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU is executing at kernel privilege level (`CPL == 0` with `RFLAGS.DF == 0` on
///   x86-64, `EL1` on ARM64, `S-mode` on RISC-V) with its per-CPU state initialized (`%gs.base`
///   and either null or a valid constructed `current_thread` whose `KernelStack` metadata is not
///   concurrently modified on x86-64; `ConstructFirstThread` completed on ARM64 and RISC-V).
/// - If `context.frame` is non-null, it points to a valid, aligned, initialized, live `Iframe`
///   with no conflicting mutable references (and on x86-64, if it is a kernel-mode frame within the
///   current thread's kernel stack, `[frame, min(frame + 256, stack_top))` is mapped with no
///   conflicting active `&mut` borrows).
/// - Blocking is permitted and no spinlocks or lockdep-tracked locks are held when user stack
///   dumping (`arch_copy_from_user`) runs (unconditionally required on ARM64).
#[inline]
pub unsafe fn arch_dump_exception_context(context: &ArchExceptionContext) {
    // SAFETY: Discharged by this function's `# Safety` contract.
    unsafe {
        crate::arch_rs::exceptions::arch_dump_exception_context(context);
    }
}

/// Sets `report` using architecture-specific information from `context`. Implemented by arch code.
///
/// # Safety
///
/// The caller must ensure that if `context.frame` is non-null, it points to a valid, aligned,
/// initialized, live `Iframe` with no conflicting mutable references for the duration of the call.
#[inline]
pub unsafe fn arch_fill_in_exception_context(
    context: &ArchExceptionContext,
    report: &mut zx_exception_report_t,
) {
    // SAFETY: Discharged by this function's `# Safety` contract.
    unsafe {
        crate::arch_rs::exceptions::arch_fill_in_exception_context(context, report);
    }
}
