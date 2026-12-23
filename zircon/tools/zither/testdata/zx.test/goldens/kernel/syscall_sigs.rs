// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia platform tool.

#[allow(unused_imports)]
use crate::object::HandleValue;
#[allow(unused_imports)]
use crate::user_copy::{UserInOutPtr, UserInPtr, UserOutPtr};
#[allow(unused_imports)]
use zx_status::Status;
#[allow(unused_imports)]
use zx_types::*;

#[allow(non_camel_case_types)]
pub type channel_create = fn(u32) -> Result<(HandleValue, HandleValue), Status>;

#[allow(non_camel_case_types)]
pub type channel_read = fn(
    HandleValue,
    u32,
    UserOutPtr<u8>,
    UserOutPtr<zx_handle_t>,
    u32,
    u32,
    UserOutPtr<u32>,
    UserOutPtr<u32>,
) -> Result<(), Status>;

#[allow(non_camel_case_types)]
pub type channel_write =
    fn(HandleValue, u32, UserInPtr<u8>, u32, UserInPtr<zx_handle_t>, u32) -> Result<(), Status>;

#[allow(non_camel_case_types)]
pub type clock_get_monotonic = fn() -> zx_time_t;

#[allow(non_camel_case_types)]
pub type clock_get_monotonic_via_kernel = fn() -> zx_time_t;

#[allow(non_camel_case_types)]
pub type handle_close_many = fn(UserInPtr<zx_handle_t>, usize) -> Result<(), Status>;

#[allow(non_camel_case_types)]
pub type ktrace_control = fn(HandleValue, u32, u32, UserInOutPtr<u8>) -> Result<(), Status>;

#[allow(non_camel_case_types)]
pub type nanosleep = fn(zx_time_t) -> Result<(), Status>;

#[allow(non_camel_case_types)]
pub type process_exit = fn(i64) -> ();

#[allow(non_camel_case_types)]
pub type syscall_next = fn() -> ();

#[allow(non_camel_case_types)]
pub type syscall_test0 = fn() -> ();

#[allow(non_camel_case_types)]
pub type syscall_test1 = fn() -> ();

#[allow(non_camel_case_types)]
pub type syscall_test2 = fn() -> ();

#[allow(non_camel_case_types)]
pub type system_get_page_size = fn() -> u32;

/// For each syscall, the argument register indices of the parameters that its `sys_<syscall>`
/// implementation takes (`IN`), and of the user pointers to which the output handles it returns
/// are copied (`OUT_HANDLES`).
pub mod args {
    pub mod channel_create {
        pub const IN: [usize; 1] = [0];
        pub const OUT_HANDLES: [usize; 2] = [1, 2];
    }
    pub mod channel_read {
        pub const IN: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod channel_write {
        pub const IN: [usize; 6] = [0, 1, 2, 3, 4, 5];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod clock_get_monotonic_via_kernel {
        pub const IN: [usize; 0] = [];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod handle_close_many {
        pub const IN: [usize; 2] = [0, 1];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod ktrace_control {
        pub const IN: [usize; 4] = [0, 1, 2, 3];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod nanosleep {
        pub const IN: [usize; 1] = [0];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod process_exit {
        pub const IN: [usize; 1] = [0];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod syscall_next {
        pub const IN: [usize; 0] = [];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod syscall_test0 {
        pub const IN: [usize; 0] = [];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod syscall_test1 {
        pub const IN: [usize; 0] = [];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
    pub mod syscall_test2 {
        pub const IN: [usize; 0] = [];
        pub const OUT_HANDLES: [usize; 0] = [];
    }
}
