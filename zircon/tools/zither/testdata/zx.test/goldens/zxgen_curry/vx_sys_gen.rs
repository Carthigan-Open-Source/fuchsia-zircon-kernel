// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
// platform tool.

//! Raw FFI declarations of the Zircon vDSO syscalls, as modeled by FIDL
//! library `zx`.

#![no_std]

use vx_types::{ZxHandle, ZxStatus, ZxTime};

unsafe extern "C" {
    pub fn zx_channel_create(options: u32, out0: *mut ZxHandle, out1: *mut ZxHandle) -> ZxStatus;
    pub fn zx_channel_read(
        handle: ZxHandle,
        options: u32,
        bytes: *mut u8,
        handles: *mut ZxHandle,
        num_bytes: u32,
        num_handles: u32,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
    ) -> ZxStatus;
    pub fn zx_channel_write(
        handle: ZxHandle,
        options: u32,
        bytes: *const u8,
        num_bytes: u32,
        handles: *const ZxHandle,
        num_handles: u32,
    ) -> ZxStatus;
    pub fn zx_clock_get_monotonic() -> ZxTime;
    pub fn zx_handle_close_many(handles: *const ZxHandle, num_handles: usize) -> ZxStatus;
    pub fn zx_ktrace_control(handle: ZxHandle, action: u32, options: u32, ptr: *mut u8)
    -> ZxStatus;
    pub fn zx_nanosleep(deadline: ZxTime) -> ZxStatus;
    pub fn zx_process_exit(retcode: i64) -> !;
    pub fn zx_syscall_next();
    pub fn zx_syscall_test0();
    pub fn zx_syscall_test1();
    pub fn zx_syscall_test2();
    pub fn zx_system_get_page_size() -> u32;
}
