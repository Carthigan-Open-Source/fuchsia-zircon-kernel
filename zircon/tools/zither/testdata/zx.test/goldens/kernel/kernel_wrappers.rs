// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia platform tool.

// The syscall dispatch table. The `entry_<syscall>` entry points are generated alongside each
// `sys_<syscall>` implementation by `#[syscalls_macro::syscall]`; each reads and sanitizes the
// syscall's arguments from the saved user register frame, calls the implementation and copies any
// output handles back to user memory.

use super::{SyscallEntry, SyscallFrame, SyscallTableEntry, ValidSyscallPC, entry_invalid_syscall};
use crate::syscalls_rs::syscall_numbers::*;

unsafe extern "C" {
    fn entry_channel_create(frame: *mut SyscallFrame) -> u64;
    fn entry_channel_read(frame: *mut SyscallFrame) -> u64;
    fn entry_channel_write(frame: *mut SyscallFrame) -> u64;
    fn entry_clock_get_monotonic_via_kernel(frame: *mut SyscallFrame) -> u64;
    fn entry_handle_close_many(frame: *mut SyscallFrame) -> u64;
    fn entry_ktrace_control(frame: *mut SyscallFrame) -> u64;
    fn entry_nanosleep(frame: *mut SyscallFrame) -> u64;
    fn entry_process_exit(frame: *mut SyscallFrame) -> u64;
    fn entry_syscall_next(frame: *mut SyscallFrame) -> u64;
    fn entry_syscall_test0(frame: *mut SyscallFrame) -> u64;
    fn entry_syscall_test1(frame: *mut SyscallFrame) -> u64;
    fn entry_syscall_test2(frame: *mut SyscallFrame) -> u64;
}

/// Syscall entry points and the vDSO code offset of their (first) valid user PC, indexed by
/// syscall number, with a trailing sentinel for out-of-range syscall numbers.
pub(super) static SYSCALL_ENTRIES: [SyscallTableEntry; ZX_SYS_COUNT + 1] = [
    SyscallTableEntry {
        entry: entry_channel_create as SyscallEntry,
        pc_offset: ValidSyscallPC::CHANNEL_CREATE_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_channel_read as SyscallEntry,
        pc_offset: ValidSyscallPC::CHANNEL_READ_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_channel_write as SyscallEntry,
        pc_offset: ValidSyscallPC::CHANNEL_WRITE_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_clock_get_monotonic_via_kernel as SyscallEntry,
        pc_offset: ValidSyscallPC::CLOCK_GET_MONOTONIC_VIA_KERNEL_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_handle_close_many as SyscallEntry,
        pc_offset: ValidSyscallPC::HANDLE_CLOSE_MANY_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_ktrace_control as SyscallEntry,
        pc_offset: ValidSyscallPC::KTRACE_CONTROL_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_nanosleep as SyscallEntry,
        pc_offset: ValidSyscallPC::NANOSLEEP_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_process_exit as SyscallEntry,
        pc_offset: ValidSyscallPC::PROCESS_EXIT_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_syscall_next as SyscallEntry,
        pc_offset: ValidSyscallPC::SYSCALL_NEXT_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_syscall_test0 as SyscallEntry,
        pc_offset: ValidSyscallPC::SYSCALL_TEST0_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_syscall_test1 as SyscallEntry,
        pc_offset: ValidSyscallPC::SYSCALL_TEST1_PC_OFFSET,
    },
    SyscallTableEntry {
        entry: entry_syscall_test2 as SyscallEntry,
        pc_offset: ValidSyscallPC::SYSCALL_TEST2_PC_OFFSET,
    },
    SyscallTableEntry { entry: entry_invalid_syscall as SyscallEntry, pc_offset: usize::MAX },
];

/// Returns whether `pc_offset` is the vDSO code offset of any valid user PC for syscall `num`.
///
/// This is the slow path of the dispatcher's check against `SYSCALL_ENTRIES`, for the few syscalls
/// that the vDSO enters from more than one place and for invalid PCs.
#[cold]
#[inline(never)]
pub(super) fn valid_syscall_pc(num: u64, pc_offset: usize) -> bool {
    match num {
        ZX_SYS_CHANNEL_CREATE => ValidSyscallPC::channel_create(pc_offset),
        ZX_SYS_CHANNEL_READ => ValidSyscallPC::channel_read(pc_offset),
        ZX_SYS_CHANNEL_WRITE => ValidSyscallPC::channel_write(pc_offset),
        ZX_SYS_CLOCK_GET_MONOTONIC_VIA_KERNEL => {
            ValidSyscallPC::clock_get_monotonic_via_kernel(pc_offset)
        }
        ZX_SYS_HANDLE_CLOSE_MANY => ValidSyscallPC::handle_close_many(pc_offset),
        ZX_SYS_KTRACE_CONTROL => ValidSyscallPC::ktrace_control(pc_offset),
        ZX_SYS_NANOSLEEP => ValidSyscallPC::nanosleep(pc_offset),
        ZX_SYS_PROCESS_EXIT => ValidSyscallPC::process_exit(pc_offset),
        ZX_SYS_SYSCALL_NEXT => ValidSyscallPC::syscall_next(pc_offset),
        ZX_SYS_SYSCALL_TEST0 => ValidSyscallPC::syscall_test0(pc_offset),
        ZX_SYS_SYSCALL_TEST1 => ValidSyscallPC::syscall_test1(pc_offset),
        ZX_SYS_SYSCALL_TEST2 => ValidSyscallPC::syscall_test2(pc_offset),
        _ => false,
    }
}
