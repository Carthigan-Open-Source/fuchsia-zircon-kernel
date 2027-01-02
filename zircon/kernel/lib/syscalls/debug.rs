// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::c_char;
use core::mem::MaybeUninit;

use boot_options::BootOptions;
use debug::ltracef;
use syscalls_macro::syscall;
use zx_status::Status;
use zx_types::{
    ZX_DEBUG_SUSPEND_POLICY_BLOCK, ZX_DEBUG_SUSPEND_POLICY_DISCARD, ZX_RSRC_SYSTEM_DEBUG_BASE,
    ZX_RSRC_SYSTEM_TRACING_BASE, zx_debug_suspend_policy_t,
};

use crate::kernel::deferred_deleter::drain_current;
use crate::ktrace::KTrace;
use crate::object::{HandleValue, validate_system_resource};
use crate::platform_rs::debug::{
    SuspendedWritePolicy, platform_dgetc, platform_serial_enabled, platform_serial_resume,
    platform_serial_set_suspended_write_policy, platform_serial_suspend,
};
use crate::user_copy::{UserInOutPtr, UserInPtr, UserOutPtr};

const LOCAL_TRACE: u32 = 0;

/// Maximum number of bytes that can be written in a single `zx_debug_write`
/// or `zx_debug_send_command` syscall.
pub const MAX_DEBUG_WRITE_SIZE: usize = 256;

/// Number of characters `zx_debug_read` gathers from the debug serial port on
/// the kernel stack before copying them out to the user buffer.
const DEBUG_READ_BUFFER_SIZE: usize = 256;

#[syscall]
pub fn sys_debug_read(
    handle: HandleValue,
    ptr: UserOutPtr<u8>,
    max_len: usize,
    len: UserOutPtr<usize>,
) -> Result<(), Status> {
    ltracef!("ptr {:p}\n", ptr.as_ptr());

    if BootOptions::get().enable_serial_syscalls != boot_options::SerialDebugSyscalls::Enabled {
        return Err(Status::NOT_SUPPORTED);
    }

    validate_system_resource(handle, ZX_RSRC_SYSTEM_DEBUG_BASE)?;

    // `platform_dgetc` rejects reads on systems without a debug serial port; check up front so
    // that a missing port is reported ahead of any problem with the user buffer.
    if max_len != 0 && !platform_serial_enabled() {
        core::hint::cold_path();
        return Err(Status::NOT_SUPPORTED);
    }

    debug_read(ptr, max_len, len, platform_dgetc)
}

/// Reads up to `max_len` characters via `dgetc` (which follows the contract of
/// [`platform_dgetc`]) into the user buffer `ptr`, storing the number of
/// characters read in `len`.
///
/// Characters are gathered into a bounded stack buffer and copied out in
/// chunks of up to [`DEBUG_READ_BUFFER_SIZE`] bytes so that the user-copy
/// range checks, fault handling setup and PAN/SMAP toggling are paid once per
/// chunk rather than once per character.
#[inline]
fn debug_read(
    ptr: UserOutPtr<u8>,
    max_len: usize,
    len: UserOutPtr<usize>,
    mut dgetc: impl FnMut(&mut c_char, bool) -> i32,
) -> Result<(), Status> {
    if max_len == 0 {
        len.copy_to_user(&0)?;
        return Ok(());
    }

    // Reject null output pointers before blocking on or consuming input from the serial port.
    // Non-user address ranges and unmapped pages are still rejected by the user copies below.
    if ptr.is_null() || len.is_null() {
        core::hint::cold_path();
        return Err(Status::INVALID_ARGS);
    }

    let mut buf = [MaybeUninit::<u8>::uninit(); DEBUG_READ_BUFFER_SIZE];
    let mut idx = 0;
    while idx < max_len {
        let chunk = &mut buf[..core::cmp::min(max_len - idx, DEBUG_READ_BUFFER_SIZE)];
        let mut filled = 0;
        while filled < chunk.len() {
            let mut c: c_char = 0;
            // Wait only on the first character.
            // The API for this function can return any number of characters up to the supplied
            // buffer length, however there is no notification mechanism for when there are bytes
            // to read. Hence, we need to read at least one character or applications will be
            // forced to spin poll. We avoid reading all the characters so that interactive
            // applications can stay responsive without losing efficiency by being forced to read
            // one character at a time.
            let wait = idx == 0 && filled == 0;
            let err = dgetc(&mut c, wait);
            if err < 0 {
                core::hint::cold_path();
                Status::ok(err)?;
            } else if err == 0 {
                break;
            }

            let mut byte = c as u8;
            if byte == b'\r' {
                byte = b'\n';
            }
            chunk[filled].write(byte);
            filled += 1;
        }

        if filled > 0 {
            let init = &chunk[..filled];
            // SAFETY: Every element of `chunk[..filled]` was initialized by the `write` above.
            let bytes = unsafe { init.assume_init_ref() };
            ptr.element_offset(idx).copy_slice_to_user(bytes)?;
            idx += filled;
        }

        // The serial port ran dry before this chunk was full; do not poll it again.
        if filled < chunk.len() {
            break;
        }
    }
    len.copy_to_user(&idx)?;
    Ok(())
}

#[syscall]
pub fn sys_debug_write(ptr: UserInPtr<u8>, mut len: usize) -> Result<(), Status> {
    ltracef!("ptr {:p}, len {}\n", ptr.as_ptr(), len);

    let enable_serial = BootOptions::get().enable_serial_syscalls;
    if enable_serial != boot_options::SerialDebugSyscalls::Enabled
        && enable_serial != boot_options::SerialDebugSyscalls::OutputOnly
    {
        return Err(Status::NOT_SUPPORTED);
    }

    if len > MAX_DEBUG_WRITE_SIZE {
        len = MAX_DEBUG_WRITE_SIZE;
    }

    let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); MAX_DEBUG_WRITE_SIZE];
    let slice = ptr.copy_slice_from_user(&mut buf[..len]).map_err(|_| Status::INVALID_ARGS)?;

    // Drain any `VmObject` queued during a non-waiting page fault in `copy_slice_from_user` above
    // so its destructor is not held back if `dlog_serial_write_interruptible` blocks indefinitely
    // while serial output is suspended.
    lockdep::assert_no_locks_held();
    // SAFETY: Syscalls execute in blockable user thread context (`!blocking_disallowed()`) with
    // interrupts enabled and no aliasing Rust references to `do_syscall`'s installed
    // `DeferredDeleteScope`. `lockdep::assert_no_locks_held()` above checks no lockdep-tracked
    // locks are held (when lockdep is enabled), and `sys_debug_write` holds no spinlocks,
    // `ChainLockTransaction`, or untracked locks.
    unsafe { drain_current() };

    // This path to serial out arbitrates with the debug log
    // drainer and/or kernel ll debug path to minimize interleaving
    // of serial output between various sources.
    //
    // If the serial port has been suspended (see `zx_debug_suspend`), this will
    // block until it has been resumed, unless the suspend policy is
    // `ZX_DEBUG_SUSPEND_POLICY_DISCARD` (see `zx_debug_set_suspend_policy`),
    // in which case the output is discarded.
    // This thread may be killed or suspended while it is blocked (without
    // having written anything); if suspended and later resumed, the vDSO will
    // restart the syscall.
    crate::debuglog_rs::dlog_serial_write_interruptible(slice)?;

    // Dump what we can into the persistent dlog, if we have one.  We do this
    // after `dlog_serial_write_interruptible` succeeds so that a write that is
    // interrupted by thread suspend and later retried by the vDSO (or killed
    // while blocked) does not produce duplicate or premature persistent dlog
    // output.
    crate::persistent_debuglog_rs::persistent_dlog_write(slice);

    Ok(())
}

#[syscall]
pub fn sys_debug_suspend(resource: HandleValue) -> Result<(), Status> {
    validate_system_resource(resource, ZX_RSRC_SYSTEM_DEBUG_BASE)?;

    platform_serial_suspend()
}

#[syscall]
pub fn sys_debug_resume(resource: HandleValue) -> Result<(), Status> {
    validate_system_resource(resource, ZX_RSRC_SYSTEM_DEBUG_BASE)?;

    platform_serial_resume()
}

#[syscall]
pub fn sys_debug_set_suspend_policy(
    resource: HandleValue,
    policy: zx_debug_suspend_policy_t,
) -> Result<(), Status> {
    validate_system_resource(resource, ZX_RSRC_SYSTEM_DEBUG_BASE)?;

    let policy = match policy {
        ZX_DEBUG_SUSPEND_POLICY_BLOCK => SuspendedWritePolicy::Block,
        ZX_DEBUG_SUSPEND_POLICY_DISCARD => SuspendedWritePolicy::Discard,
        _ => return Err(Status::INVALID_ARGS),
    };

    platform_serial_set_suspended_write_policy(policy)
}

#[syscall]
pub fn sys_debug_send_command(
    resource: HandleValue,
    ptr: UserInPtr<u8>,
    len: usize,
) -> Result<(), Status> {
    ltracef!("ptr {:p}, len {}\n", ptr.as_ptr(), len);

    if !BootOptions::get().enable_debugging_syscalls {
        return Err(Status::NOT_SUPPORTED);
    }

    validate_system_resource(resource, ZX_RSRC_SYSTEM_DEBUG_BASE)?;

    if len > MAX_DEBUG_WRITE_SIZE {
        return Err(Status::INVALID_ARGS);
    }

    let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); MAX_DEBUG_WRITE_SIZE];
    let slice = ptr.copy_slice_from_user(&mut buf[..len]).map_err(|_| Status::INVALID_ARGS)?;

    let cmd_str = core::str::from_utf8(slice).map_err(|_| Status::INVALID_ARGS)?;
    cfg_select! {
        console_enabled => {
            // Drain any `VmObject` queued during a non-waiting page fault in
            // `copy_slice_from_user` above before running a potentially blocking console command.
            lockdep::assert_no_locks_held();
            // SAFETY: Syscalls execute in blockable user thread context
            // (`!blocking_disallowed()`) with interrupts enabled and no aliasing Rust references
            // to `do_syscall`'s installed `DeferredDeleteScope`.
            // `lockdep::assert_no_locks_held()` above checks no lockdep-tracked locks are held
            // (when lockdep is enabled), and `sys_debug_send_command` holds no spinlocks,
            // `ChainLockTransaction`, or untracked locks.
            unsafe { drain_current() };
            // SAFETY: Syscall handlers execute after `LK_INIT_LEVEL_HEAP` (`console_init`) on an
            // initialized user `Thread` in blockable thread context (`!blocking_disallowed()`)
            // with interrupts enabled and no spinlocks, `ChainLockTransaction`, or other locks
            // held.
            let status = unsafe { crate::console::console_run_script(cmd_str) };
            Status::ok(status)
        }
        _ => {
            // We still want the validation up until we are ready to run the script,
            // even in the case where the console is disabled.
            let _ = cmd_str;
            Ok(())
        }
    }
}

#[syscall]
pub fn sys_ktrace_read(
    handle: HandleValue,
    data: UserOutPtr<u8>,
    _offset: u32,
    len: usize,
    out_actual: UserOutPtr<usize>,
) -> Result<(), Status> {
    validate_system_resource(handle, ZX_RSRC_SYSTEM_TRACING_BASE)?;

    // SAFETY: Syscall handlers execute in blockable kernel thread context (`!ints_disabled()`,
    // `!blocking_disallowed()`) on a valid, initialized `THREAD_RUNNING` user `Thread` (whose
    // `ProcessDispatcher` user `VmAspace` is resolved by `current_fault`), with zero locks or
    // `ChainLockTransaction`s held on entry and no aliasing Rust references to the syscall's
    // installed root `DeferredDeleteScope`.
    let actual = unsafe { KTrace::read_user(data, len) }?;
    out_actual.copy_to_user(&actual)?;
    Ok(())
}

#[syscall]
pub fn sys_ktrace_control(
    handle: HandleValue,
    action: u32,
    options: u32,
    _ptr: UserInOutPtr<u8>,
) -> Result<(), Status> {
    validate_system_resource(handle, ZX_RSRC_SYSTEM_TRACING_BASE)?;

    KTrace::control(action, options)
}

/// Tests for `zx_debug_read` buffering.
#[cfg(ktest)]
#[unittest::suite(name = "debug_syscalls_rust")]
mod tests {
    use core::ffi::c_char;
    use core::mem::MaybeUninit;
    use core::ptr::with_exposed_provenance_mut;

    use unittest::{expect_eq, expect_err, expect_ok, expect_true, unwrap_ok, unwrap_some};
    use zx_status::Status;

    use super::{DEBUG_READ_BUFFER_SIZE, debug_read};
    use crate::user_copy::UserOutPtr;
    use crate::user_memory::UserMemory;

    /// Size of the user mapping shared by the tests.
    const USER_SIZE: usize = 4096;
    /// Byte offset of the `actual` output word inside the user mapping; the user buffer
    /// occupies the bytes below it.
    const LEN_OFFSET: usize = 2048;

    /// Number of bytes compared per user copy when checking the user buffer.
    const CHECK_CHUNK: usize = 64;

    /// A scripted stand-in for `platform_dgetc` that hands out `len` characters, the `i`th of
    /// which is `byte_at(i)`, then reports that no character is available, recording how it
    /// was called. The characters are generated on demand so that long input streams do not
    /// need a backing array on the test's stack.
    struct FakeSerial {
        len: usize,
        byte_at: fn(usize) -> u8,
        next: usize,
        calls: usize,
        /// Whether the first call asked to block for a character.
        first_waited: bool,
        /// Whether any call after the first asked to block for a character.
        later_waited: bool,
    }

    impl FakeSerial {
        fn new(len: usize, byte_at: fn(usize) -> u8) -> Self {
            Self { len, byte_at, next: 0, calls: 0, first_waited: false, later_waited: false }
        }

        /// A port holding characters that the test expects to be left unread.
        fn unread() -> Self {
            Self::new(16, |_| b'u')
        }

        /// Returns a `dgetc`-compatible closure borrowing `self`.
        fn dgetc(&mut self) -> impl FnMut(&mut c_char, bool) -> i32 {
            move |c: &mut c_char, wait: bool| {
                if self.calls == 0 {
                    self.first_waited = wait;
                } else if wait {
                    self.later_waited = true;
                }
                self.calls += 1;
                if self.next < self.len {
                    *c = (self.byte_at)(self.next) as c_char;
                    self.next += 1;
                    1
                } else {
                    0
                }
            }
        }
    }

    /// The `i`th character of the `test_multi_chunk` input: a repeating run of decimal digits.
    fn digits(i: usize) -> u8 {
        b'0' + (i % 10) as u8
    }

    /// Returns the user pointer for the `actual` output word.
    fn len_ptr(user: &UserMemory) -> UserOutPtr<usize> {
        user.user_out::<usize>().byte_offset(LEN_OFFSET as isize)
    }

    /// Reads back the `actual` output word.
    fn actual(user: &UserMemory) -> Result<usize, Status> {
        user.user_in::<usize>().byte_offset(LEN_OFFSET as isize).read()
    }

    /// Returns whether the first `len` bytes of the user buffer are `byte_at(0..len)`, or the
    /// error from reading the buffer back. Compares [`CHECK_CHUNK`] bytes at a time so that
    /// no copy of the buffer is needed. Kept out of line so that the scratch buffer does not
    /// land in each test's frame.
    #[inline(never)]
    fn output_matches(
        user: &UserMemory,
        len: usize,
        byte_at: fn(usize) -> u8,
    ) -> Result<bool, Status> {
        let mut buf = [MaybeUninit::<u8>::uninit(); CHECK_CHUNK];
        let mut offset = 0;
        while offset < len {
            let n = core::cmp::min(len - offset, CHECK_CHUNK);
            let got = user
                .user_in::<u8>()
                .byte_offset(offset as isize)
                .copy_slice_from_user(&mut buf[..n])?;
            if got.iter().enumerate().any(|(i, &b)| b != byte_at(offset + i)) {
                return Ok(false);
            }
            offset += n;
        }
        Ok(true)
    }

    /// Runs `debug_read` against `serial` with a `max_len`-byte user buffer and returns the
    /// syscall result.
    fn run(user: &UserMemory, serial: &mut FakeSerial, max_len: usize) -> Result<(), Status> {
        debug_read(user.user_out::<u8>(), max_len, len_ptr(user), serial.dgetc())
    }

    /// A short read blocks only for the first character, maps `\r` to `\n` and stops polling.
    #[test]
    fn test_partial_chunk() {
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut serial = FakeSerial::new(4, |i| b"ab\rc"[i]);

        expect_ok!(run(&user, &mut serial, 16));

        expect_eq!(unwrap_ok!(actual(&user)), 4);
        expect_true!(unwrap_ok!(output_matches(&user, 4, |i| b"ab\nc"[i])));
        // Four characters plus the poll that reported the port empty.
        expect_eq!(serial.calls, 5);
        expect_true!(serial.first_waited);
        expect_true!(!serial.later_waited);
    }

    /// Filling the user buffer exactly stops without an extra poll.
    #[test]
    fn test_exact_buffer() {
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut serial = FakeSerial::new(2 * DEBUG_READ_BUFFER_SIZE, |_| b'x');

        expect_ok!(run(&user, &mut serial, DEBUG_READ_BUFFER_SIZE));

        expect_eq!(unwrap_ok!(actual(&user)), DEBUG_READ_BUFFER_SIZE);
        expect_true!(unwrap_ok!(output_matches(&user, DEBUG_READ_BUFFER_SIZE, |_| b'x')));
        expect_eq!(serial.calls, DEBUG_READ_BUFFER_SIZE);
        expect_true!(serial.first_waited);
        expect_true!(!serial.later_waited);
    }

    /// Reads larger than the kernel buffer are delivered across several chunks.
    #[test]
    fn test_multi_chunk() {
        const N: usize = 2 * DEBUG_READ_BUFFER_SIZE + 88;
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut serial = FakeSerial::new(N, digits);

        expect_ok!(run(&user, &mut serial, LEN_OFFSET));

        expect_eq!(unwrap_ok!(actual(&user)), N);
        expect_true!(unwrap_ok!(output_matches(&user, N, digits)));
        expect_eq!(serial.calls, N + 1);
        expect_true!(serial.first_waited);
        expect_true!(!serial.later_waited);
    }

    /// A zero-length read reports zero characters without touching the port or the buffer.
    #[test]
    fn test_zero_length() {
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut serial = FakeSerial::unread();
        let null_ptr = UserOutPtr::<u8>::new(core::ptr::null_mut());

        expect_ok!(debug_read(null_ptr, 0, len_ptr(&user), serial.dgetc()));

        expect_eq!(unwrap_ok!(actual(&user)), 0);
        expect_eq!(serial.calls, 0);
    }

    /// Null pointers fail before consuming input; non-user pointers fail on user copy.
    #[test]
    fn test_invalid_pointers() {
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut serial = FakeSerial::unread();
        let ptr = user.user_out::<u8>();
        let len = len_ptr(&user);
        let null_ptr = UserOutPtr::<u8>::new(core::ptr::null_mut());
        let null_len = UserOutPtr::<usize>::new(core::ptr::null_mut());

        expect_err!(debug_read(null_ptr, 1, len, serial.dgetc()), Status::INVALID_ARGS);
        expect_err!(debug_read(ptr, 1, null_len, serial.dgetc()), Status::INVALID_ARGS);
        expect_eq!(serial.calls, 0);

        const KERNEL_ADDR: usize = usize::MAX - 0xffff;
        let kernel_ptr = UserOutPtr::<u8>::new(with_exposed_provenance_mut(KERNEL_ADDR));
        let kernel_len = UserOutPtr::<usize>::new(with_exposed_provenance_mut(KERNEL_ADDR));
        let mut serial_for_buf = FakeSerial::new(1, |_| b'a');
        let mut serial_for_len = FakeSerial::new(1, |_| b'a');
        expect_err!(debug_read(kernel_ptr, 1, len, serial_for_buf.dgetc()), Status::INVALID_ARGS);
        expect_err!(debug_read(ptr, 1, kernel_len, serial_for_len.dgetc()), Status::INVALID_ARGS);
    }

    /// An error from the blocking first read is propagated to the caller.
    #[test]
    fn test_first_read_error() {
        let user = unwrap_some!(UserMemory::create(USER_SIZE));
        let mut calls = 0;
        let mut first_waited = false;
        let dgetc = |_c: &mut c_char, wait: bool| {
            if calls == 0 {
                first_waited = wait;
            }
            calls += 1;
            Status::INTERRUPTED_RETRY.into_raw()
        };

        expect_err!(
            debug_read(user.user_out::<u8>(), 16, len_ptr(&user), dgetc),
            Status::INTERRUPTED_RETRY
        );
        expect_eq!(calls, 1);
        expect_true!(first_waited);
    }
}
