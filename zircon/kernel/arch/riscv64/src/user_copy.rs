// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Fault-tolerant memory copying between user and kernel spaces for RISC-V 64.

use core::ffi::c_void;
use core::mem::{align_of, offset_of, size_of};

use zx_status::Status;
use zx_types::zx_status_t;

use super::thread::thread_arch;
use super::vm::is_user_accessible_range;
use crate::arch_rs::ops::num_spinlocks_held;
use crate::arch_rs::{CopyContext, FaultInfo, UserCopyCaptureFaultsError, blocking_disallowed};
use crate::kernel::thread::current_get;

/// Bit in `data_fault_resume` that makes the page fault handler return every fault to the copy
/// instead of resolving it.
pub(super) const RISCV_CAPTURE_USER_COPY_FAULTS_BIT: u64 = 1;

/// The return value of `_riscv64_user_copy` in `riscv64_user_copy.S`.
#[repr(C)]
struct Riscv64UserCopyRet {
    status: zx_status_t,
    pf_flags: u32,
    pf_va: usize,
}

// `_riscv64_user_copy` returns the status in the low half of a0, the fault flags in the upper
// half of a0 and the fault address in a1.
zr::static_assert!(size_of::<Riscv64UserCopyRet>() == 16);
zr::static_assert!(align_of::<Riscv64UserCopyRet>() == 8);
zr::static_assert!(offset_of!(Riscv64UserCopyRet, status) == 0);
zr::static_assert!(offset_of!(Riscv64UserCopyRet, pf_flags) == 4);
zr::static_assert!(offset_of!(Riscv64UserCopyRet, pf_va) == 8);

unsafe extern "C" {
    /// The fault-handling memcpy in `riscv64_user_copy.S`.
    ///
    /// It stores its fault recovery PC, ORed with `capture_faults_mask`, in `*fault_return` for
    /// the duration of the copy. With `RISCV_CAPTURE_USER_COPY_FAULTS_BIT` the returned struct
    /// has `pf_flags` and `pf_va` filled out on fault; otherwise they are ignored.
    fn _riscv64_user_copy(
        dst: *mut c_void,
        src: *const c_void,
        len: usize,
        fault_return: *mut u64,
        capture_faults_mask: u64,
    ) -> Riscv64UserCopyRet;
}

/// Runs `_riscv64_user_copy` on the current thread, capturing faults if `capture_faults`.
///
/// # Safety
///
/// - `ConstructFirstThread` has completed, so `current_get()` is a live `Thread` whose
///   `data_fault_resume` the copy can write.
/// - The kernel side of the copy is valid for `len` bytes (initialized ones when it is `src`),
///   with no live Rust references into it and no concurrent non-atomic Rust accesses to it.
/// - The user side lies in the user half of the address space.
/// - Unless `capture_faults`, the caller upholds the non-`ACCESS` preconditions of
///   [`crate::vm::page_fault_handler`] for a user address (running user thread or kernel thread
///   with an attached initialized, non-unified `Type::User` `VmAspace`, interrupts enabled,
///   blocking permitted, no spinlocks, active `ChainLockTransaction`, lockdep-tracked locks, or
///   untracked locks conflicting with fault resolution or queued deferred-deletion object
///   destructors held, and no aliasing Rust references to any already-installed
///   `DeferredDeleteScope` on the calling thread): a fault on the user side runs
///   [`crate::vm::page_fault_handler`].
#[inline(always)]
unsafe fn riscv64_user_copy(
    dst: *mut c_void,
    src: *const c_void,
    len: usize,
    capture_faults: bool,
) -> Riscv64UserCopyRet {
    // The fault handler strips only this bit from `data_fault_resume`, so no other bit may reach
    // the copy's mask.
    let capture_faults_mask = if capture_faults { RISCV_CAPTURE_USER_COPY_FAULTS_BIT } else { 0 };
    // SAFETY: The caller guarantees `ConstructFirstThread` has completed, so `current_get()` is a
    // live `Thread`, and taking the field's address reads nothing.
    let data_fault_resume =
        unsafe { &raw mut (*thread_arch(current_get().cast())).data_fault_resume };
    // SAFETY: The caller guarantees the kernel buffer and the user range, and `data_fault_resume`
    // is the current thread's. A fault on the user side either resumes at the copy's fault label
    // with the fault captured, or runs `crate::vm::page_fault_handler`, whose non-`ACCESS`
    // preconditions for a user address are discharged by this function's `# Safety` contract when
    // not capturing.
    unsafe { _riscv64_user_copy(dst, src, len, data_fault_resume, capture_faults_mask) }
}

/// Turns a capturing copy's result into the capture-faults API's.
///
/// `_riscv64_user_copy` returns `ZX_ERR_INVALID_ARGS` only from its fault label, where the fault
/// handler has filled in the fault address and flags.
#[inline(always)]
fn capture_faults_result(ret: Riscv64UserCopyRet) -> Result<(), UserCopyCaptureFaultsError> {
    if ret.status == Status::INVALID_ARGS.into_raw() {
        core::hint::cold_path();
        return Err(UserCopyCaptureFaultsError {
            status: Status::INVALID_ARGS,
            fault_info: Some(FaultInfo { pf_va: ret.pf_va, pf_flags: ret.pf_flags }),
        });
    }
    Status::ok(ret.status).map_err(UserCopyCaptureFaultsError::from)
}

/// Copies `len` bytes from user memory at `src` into kernel memory at `dst`.
///
/// Returns `Status::INVALID_ARGS` if `src` is not a user range or the copy faults. Changes to the
/// return value are observable by user-space.
///
/// # Safety
///
/// `ConstructFirstThread` has completed, `dst` is valid for writes of `len` bytes with no live
/// Rust references into it and no concurrent non-atomic Rust accesses to it, and the caller
/// upholds the non-`ACCESS` preconditions of [`crate::vm::page_fault_handler`] for a user address
/// (running user thread or kernel thread with an attached initialized, non-unified `Type::User`
/// `VmAspace`, interrupts enabled, blocking permitted, no spinlocks, active
/// `ChainLockTransaction`, lockdep-tracked locks, or untracked locks conflicting with fault
/// resolution or queued deferred-deletion object destructors held, and no aliasing Rust references
/// to any already-installed `DeferredDeleteScope`): a page fault on `src` may block and run
/// [`crate::vm::page_fault_handler`].
pub unsafe fn arch_copy_from_user(
    dst: *mut c_void,
    src: *const c_void,
    len: usize,
) -> Result<(), Status> {
    debug_assert!(!blocking_disallowed());
    debug_assert!(num_spinlocks_held() == 0);
    // The copy might trigger a page fault that needs to block on a user pager request, in which
    // case it is not permitted to be holding locks. To ensure this doesn't accidentally work if a
    // copy does not happen to trigger a pager, we insist that all copies do not hold locks. This
    // method is an empty inline function if lockdep is not enabled.
    lockdep::assert_no_locks_held();

    // The assembly code just does memcpy with fault handling. This is the security check that an
    // address from the user is actually a valid userspace address so users can't access kernel
    // memory.
    if !is_user_accessible_range(src.addr(), len) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: The caller guarantees the thread, `dst`, and the non-`ACCESS`
    // `crate::vm::page_fault_handler` preconditions for a user address, and `{src, len}` lies in
    // the user half.
    Status::ok(unsafe { riscv64_user_copy(dst, src, len, false) }.status)
}

/// Copies `len` bytes from kernel memory at `src` into user memory at `dst`.
///
/// Returns `Status::INVALID_ARGS` if `dst` is not a user range or the copy faults. Changes to the
/// return value are observable by user-space.
///
/// # Safety
///
/// `ConstructFirstThread` has completed, `src` is valid for reads of `len` initialized bytes with
/// no live `&mut` references into it and no concurrent non-atomic Rust writes to it, and the
/// caller upholds the non-`ACCESS` preconditions of [`crate::vm::page_fault_handler`] for a user
/// address (running user thread or kernel thread with an attached initialized, non-unified
/// `Type::User` `VmAspace`, interrupts enabled, blocking permitted, no spinlocks, active
/// `ChainLockTransaction`, lockdep-tracked locks, or untracked locks conflicting with fault
/// resolution or queued deferred-deletion object destructors held, and no aliasing Rust references
/// to any already-installed `DeferredDeleteScope`): a page fault on `dst` may block and run
/// [`crate::vm::page_fault_handler`].
pub unsafe fn arch_copy_to_user(
    dst: *mut c_void,
    src: *const c_void,
    len: usize,
) -> Result<(), Status> {
    debug_assert!(!blocking_disallowed());
    debug_assert!(num_spinlocks_held() == 0);
    // See comment above.
    lockdep::assert_no_locks_held();

    if !is_user_accessible_range(dst.addr(), len) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }

    // SAFETY: The caller guarantees the thread, `src`, and the non-`ACCESS`
    // `crate::vm::page_fault_handler` preconditions for a user address, and `{dst, len}` lies in
    // the user half.
    Status::ok(unsafe { riscv64_user_copy(dst, src, len, false) }.status)
}

/// Copies `len` bytes from user memory at `src` into kernel memory at `dst`, returning any fault
/// instead of resolving it.
///
/// RISC-V has no separate access faults, so every fault is captured whatever `context` says. The
/// error carries fault information only if the copy faulted.
///
/// # Safety
///
/// `ConstructFirstThread` has completed, `dst` is valid for writes of `len` bytes with no live Rust
/// references into it and no concurrent non-atomic Rust accesses to it, and the caller holds no
/// spinlock unless `context` is `CopyContext::BlockingNotAllowed`.
pub unsafe fn arch_copy_from_user_capture_faults(
    dst: *mut c_void,
    src: *const c_void,
    len: usize,
    context: CopyContext,
) -> Result<(), UserCopyCaptureFaultsError> {
    // Ensure that the calling thread is either holding no spinlocks, or has correctly specified a
    // non-blocking copy context.
    debug_assert!(num_spinlocks_held() == 0 || context == CopyContext::BlockingNotAllowed);

    if !is_user_accessible_range(src.addr(), len) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS.into());
    }

    // SAFETY: The caller guarantees the thread and `dst`, `{src, len}` lies in the user half, and
    // `capture_faults` is `true`, so every fault is captured and `page_fault_handler` never runs.
    capture_faults_result(unsafe { riscv64_user_copy(dst, src, len, true) })
}

/// Copies `len` bytes from kernel memory at `src` into user memory at `dst`, returning any fault
/// instead of resolving it.
///
/// RISC-V has no separate access faults, so every fault is captured whatever `context` says. The
/// error carries fault information only if the copy faulted.
///
/// # Safety
///
/// `ConstructFirstThread` has completed, `src` is valid for reads of `len` initialized bytes with
/// no live `&mut` references into it and no concurrent non-atomic Rust writes to it, and the caller
/// holds no spinlock unless `context` is `CopyContext::BlockingNotAllowed`.
pub unsafe fn arch_copy_to_user_capture_faults(
    dst: *mut c_void,
    src: *const c_void,
    len: usize,
    context: CopyContext,
) -> Result<(), UserCopyCaptureFaultsError> {
    // Ensure that the calling thread is either holding no spinlocks, or has correctly specified a
    // non-blocking copy context.
    debug_assert!(num_spinlocks_held() == 0 || context == CopyContext::BlockingNotAllowed);

    if !is_user_accessible_range(dst.addr(), len) {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS.into());
    }

    // SAFETY: The caller guarantees the thread and `src`, `{dst, len}` lies in the user half, and
    // `capture_faults` is `true`, so every fault is captured and `page_fault_handler` never runs.
    capture_faults_result(unsafe { riscv64_user_copy(dst, src, len, true) })
}

#[cfg(ktest)]
/// Unit tests for user memory range accessibility checks.
#[unittest::suite(name = "riscv64_user_copy")]
mod tests {
    use super::super::vm::{is_user_accessible, is_user_accessible_range};
    use unittest::{assert_false, assert_true};

    /// Test address range validation for user memory accesses.
    #[test]
    fn test_user_accessible_range() {
        assert_true!(is_user_accessible(0x1000));
        assert_true!(is_user_accessible(0x0000003f_ffffffff));
        assert_false!(is_user_accessible(0xffffffc0_00000000));

        assert_true!(is_user_accessible_range(0x1000, 0x1000));
        assert_false!(is_user_accessible_range(0x0000003f_ffffffff, 2));
        assert_false!(is_user_accessible_range(usize::MAX - 10, 20));
    }
}
