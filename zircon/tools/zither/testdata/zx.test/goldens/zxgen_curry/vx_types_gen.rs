// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
// platform tool.

//! Zircon ABI types and constants, as modeled by FIDL library `zx`.
//!
//! Structs that the library does not yet fully model (e.g., empty structs
//! standing in for C types not yet expressible in FIDL) are omitted.

#![no_std]

pub type ZxTime = u64;
#[allow(non_camel_case_types)]
pub type zx_time_t = ZxTime;

pub type ZxHandle = u32;
#[allow(non_camel_case_types)]
pub type zx_handle_t = ZxHandle;

pub type ZxRights = u32;
#[allow(non_camel_case_types)]
pub type zx_rights_t = ZxRights;
pub const ZX_RIGHT_DUPLICATE: ZxRights = 1 << 0;
pub const ZX_RIGHT_TRANSFER: ZxRights = 1 << 1;

pub type ZxStatus = i32;
#[allow(non_camel_case_types)]
pub type zx_status_t = ZxStatus;
pub const ZX_STATUS_OK: ZxStatus = 0;
pub const ZX_STATUS_BAD: ZxStatus = 1;

pub type ZxSubtype = u32;
#[allow(non_camel_case_types)]
pub type zx_subtype_t = ZxSubtype;
pub const ZX_SUBTYPE_CHANNEL: ZxSubtype = 1;
pub const ZX_SUBTYPE_RESOURCE: ZxSubtype = 2;

pub const ZX_CHANNEL_MAX_MSG_BYTES: u32 = 0x10000;

pub const ZX_RIGHTS_BASIC: ZxRights = 0x3;

#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxHandleInfo {
    pub handle: ZxHandle,
    pub ty: ZxSubtype,
    pub rights: ZxRights,
    pub unused: u32,
}
#[allow(non_camel_case_types)]
pub type zx_handle_info_t = ZxHandleInfo;

const _: () = assert!(core::mem::size_of::<ZxHandleInfo>() == 16);
const _: () = assert!(core::mem::align_of::<ZxHandleInfo>() == 4);
const _: () = assert!(core::mem::offset_of!(ZxHandleInfo, handle) == 0);
const _: () = assert!(core::mem::offset_of!(ZxHandleInfo, ty) == 4);
const _: () = assert!(core::mem::offset_of!(ZxHandleInfo, rights) == 8);
const _: () = assert!(core::mem::offset_of!(ZxHandleInfo, unused) == 12);

#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxIovec {
    pub buffer: *const u8,
    pub capacity: usize,
}
#[allow(non_camel_case_types)]
pub type zx_iovec_t = ZxIovec;

const _: () = assert!(core::mem::size_of::<ZxIovec>() == 16);
const _: () = assert!(core::mem::align_of::<ZxIovec>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxIovec, buffer) == 0);
const _: () = assert!(core::mem::offset_of!(ZxIovec, capacity) == 8);
