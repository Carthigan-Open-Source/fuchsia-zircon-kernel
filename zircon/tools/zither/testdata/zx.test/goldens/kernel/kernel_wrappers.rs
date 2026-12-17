// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia platform tool.

// The syscall dispatch table. The `entry_<syscall>` entry points are generated alongside each
// `sys_<syscall>` implementation by `#[syscalls_macro::syscall]`; each validates the user program
// counter, reads and sanitizes the syscall's arguments from the saved user register frame, calls
// the implementation and copies any output handles back to user memory.

use super::{SyscallEntry, SyscallFrame, entry_invalid_syscall};
use crate::syscalls_rs::syscall_numbers::ZX_SYS_COUNT;

unsafe extern "C" {
    fn entry_channel_create(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_channel_read(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_channel_write(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_clock_get_monotonic_via_kernel(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_handle_close_many(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_ktrace_control(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_nanosleep(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_process_exit(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_syscall_next(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_syscall_test0(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_syscall_test1(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
    fn entry_syscall_test2(frame: *mut SyscallFrame, pc_offset: usize) -> u64;
}

/// Syscall entry points, indexed by syscall number, with a trailing sentinel for out-of-range
/// syscall numbers.
pub(super) static SYSCALL_ENTRIES: [SyscallEntry; ZX_SYS_COUNT + 1] = [
    entry_channel_create,
    entry_channel_read,
    entry_channel_write,
    entry_clock_get_monotonic_via_kernel,
    entry_handle_close_many,
    entry_ktrace_control,
    entry_nanosleep,
    entry_process_exit,
    entry_syscall_next,
    entry_syscall_test0,
    entry_syscall_test1,
    entry_syscall_test2,
    entry_invalid_syscall,
];
