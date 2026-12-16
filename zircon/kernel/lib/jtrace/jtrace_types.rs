// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Field and entry types for jump trace (`jtrace`).

#![no_std]

use core::ffi::{CStr, c_char};
use core::mem::size_of;
use core::ptr::NonNull;

use fbl::{HasRefCount, Recyclable, RefPtr};
use kalloc::Box;
use zx_types::{zx_koid_t, zx_ticks_t};

/// Which trace buffer to inspect when dumping jump trace entries.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceBufferType {
    /// Active in-memory or persistent trace buffer for the current boot.
    Current = 0,
    /// Persistent trace buffer recovered from a previous boot.
    Recovered = 1,
}

/// Selects between [`SmallEntry`] and [`LargeEntry`] trace records.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseLargeEntries {
    /// Use 24-byte [`SmallEntry`] records.
    No = 0,
    /// Use 72-byte [`LargeEntry`] records.
    Yes = 1,
}

/// Selects whether the trace buffer lives in persistent RAM across reboots.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsPersistent {
    /// Standard non-persistent RAM buffer.
    No = 0,
    /// Persistent RAM buffer recovered across warm reboots.
    Yes = 1,
}

/// Selects the clock timeline recorded in trace entry timestamps.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseMonoTimestamps {
    /// Record boot-timeline ticks.
    No = 0,
    /// Record monotonic-timeline ticks.
    Yes = 1,
}

/// Source file, function, and line metadata referenced by trace entries.
///
/// Generating these structures as `'static` read-only data and storing a single pointer in each
/// [`LargeEntry`] saves 12 bytes per trace entry.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFuncLineInfo {
    /// NUL-terminated source file path literal.
    pub file: *const c_char,
    /// NUL-terminated function name literal.
    pub func: *const c_char,
    /// 1-based source line number.
    pub line: i32,
}

/// Compact 24-byte jump trace entry (`UseLargeEntries::No`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmallEntry {
    /// Timestamp in boot ticks (or monotonic ticks when `UseMonoTimestamps::Yes`).
    pub ts_ticks: zx_ticks_t,
    /// NUL-terminated static tag string.
    pub tag: *const c_char,
    /// Logical CPU ID (`cpu_num_t`) that recorded this entry.
    pub cpu_id: u32,
    /// 32-bit trace payload argument.
    pub a: u32,
}

/// Extended 72-byte jump trace entry (`UseLargeEntries::Yes`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LargeEntry {
    /// Timestamp in boot ticks (or monotonic ticks when `UseMonoTimestamps::Yes`).
    pub ts_ticks: zx_ticks_t,
    /// NUL-terminated static tag string.
    pub tag: *const c_char,
    /// Call-site file/function/line metadata.
    pub ffl_info: *const FileFuncLineInfo,
    /// Thread KOID (or `UNKNOWN_TID` during early boot).
    pub tid: zx_koid_t,
    /// First 64-bit trace payload argument.
    pub e: u64,
    /// Second 64-bit trace payload argument.
    pub f: u64,
    /// First 32-bit trace payload argument.
    pub a: u32,
    /// Second 32-bit trace payload argument.
    pub b: u32,
    /// Third 32-bit trace payload argument.
    pub c: u32,
    /// Fourth 32-bit trace payload argument.
    pub d: u32,
    /// Logical CPU ID (`cpu_num_t`) that recorded this entry.
    pub cpu_id: u32,
    /// Explicit trailing padding to 72 bytes.
    pub padding: u32,
}

// All arguments provided to trace entries are either 32 or 64 bits, and will be
// rendered as just hex when the trace needs to be dumped. Define a few helper
// structs which will allow users to pass _any_ data type to a trace entry,
// provided that it will fit in the storage.

/// Helper converting up to 32-bit non-float values into a `u32` trace field.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field32 {
    /// Stored 32-bit field value.
    pub val: u32,
}

impl Field32 {
    /// Creates a `Field32` from a `u32`.
    #[inline]
    pub const fn new(val: u32) -> Self {
        Self { val }
    }
}

// Macro used to implement `From<T>` for primitive integer types up to 32 bits because Rust
// coherence rules forbid a blanket `impl<T> From<T> for Field32` (which conflicts with
// reflexive `impl<T> From<T> for T`).
macro_rules! impl_from_for_field32 {
    ($($t:ty),* $(,)?) => {
        $(
            impl From<$t> for Field32 {
                #[inline]
                fn from(v: $t) -> Self {
                    const { assert!(size_of::<$t>() <= 4) };
                    Self { val: v as u32 }
                }
            }
        )*
    };
}

impl_from_for_field32!(u8, u16, u32, i8, i16, i32, char);

/// Helper converting up to 64-bit non-float values and pointers into a `u64` trace field.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field64 {
    /// Stored 64-bit field value.
    pub val: u64,
}

impl Field64 {
    /// Creates a `Field64` from a `u64`.
    #[inline]
    pub const fn new(val: u64) -> Self {
        Self { val }
    }
}

// Macro used to implement `From<T>` for primitive integer types up to 64 bits because Rust
// coherence rules forbid a blanket `impl<T> From<T> for Field64` (which conflicts with
// reflexive `impl<T> From<T> for T`).
macro_rules! impl_from_for_field64 {
    ($($t:ty),* $(,)?) => {
        $(
            impl From<$t> for Field64 {
                #[inline]
                fn from(v: $t) -> Self {
                    const { assert!(size_of::<$t>() <= 8) };
                    Self { val: v as u64 }
                }
            }
        )*
    };
}

impl_from_for_field64!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize, char);

impl<T> From<*const T> for Field64 {
    #[inline]
    fn from(ptr: *const T) -> Self {
        Self { val: ptr.addr() as u64 }
    }
}

impl<T> From<*mut T> for Field64 {
    #[inline]
    fn from(ptr: *mut T) -> Self {
        Self { val: ptr.addr() as u64 }
    }
}

impl<T> From<NonNull<T>> for Field64 {
    #[inline]
    fn from(ptr: NonNull<T>) -> Self {
        Self { val: ptr.addr().get() as u64 }
    }
}

impl<T> From<&Box<T>> for Field64 {
    #[inline]
    fn from(b: &Box<T>) -> Self {
        Self { val: Box::as_ptr(b).addr() as u64 }
    }
}

impl<T: HasRefCount + Recyclable> From<&RefPtr<T>> for Field64 {
    #[inline]
    fn from(r: &RefPtr<T>) -> Self {
        Self { val: RefPtr::as_ptr(r).addr() as u64 }
    }
}

impl FileFuncLineInfo {
    /// Creates a new `FileFuncLineInfo` from static C string literals and a line number.
    #[inline]
    pub const fn new(file: &'static CStr, func: &'static CStr, line: i32) -> Self {
        Self { file: file.as_ptr(), func: func.as_ptr(), line }
    }
}

// SAFETY: `FileFuncLineInfo` has no interior mutability, and its `file` and `func` pointers
// only ever point to immutable `'static` C string literals.
unsafe impl Sync for FileFuncLineInfo {}

impl Default for SmallEntry {
    #[inline]
    fn default() -> Self {
        Self { ts_ticks: 0, tag: core::ptr::null(), cpu_id: 0, a: 0 }
    }
}

impl SmallEntry {
    /// Creates a new `SmallEntry` from a static tag string and a 32-bit field value.
    #[inline]
    pub fn new(
        tag: &'static CStr,
        _ffl_info: &'static FileFuncLineInfo,
        a: impl Into<Field32>,
    ) -> Self {
        Self { ts_ticks: 0, tag: tag.as_ptr(), cpu_id: 0, a: a.into().val }
    }
}

impl Default for LargeEntry {
    #[inline]
    fn default() -> Self {
        Self {
            ts_ticks: 0,
            tag: core::ptr::null(),
            ffl_info: core::ptr::null(),
            tid: 0,
            e: 0,
            f: 0,
            a: 0,
            b: 0,
            c: 0,
            d: 0,
            cpu_id: 0,
            padding: 0,
        }
    }
}

impl LargeEntry {
    /// Creates a new `LargeEntry` from a static tag, call-site metadata, and trace field values.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tag: &'static CStr,
        ffl_info: &'static FileFuncLineInfo,
        a: impl Into<Field32>,
        b: impl Into<Field32>,
        c: impl Into<Field32>,
        d: impl Into<Field32>,
        e: impl Into<Field64>,
        f: impl Into<Field64>,
    ) -> Self {
        Self {
            ts_ticks: 0,
            tag: tag.as_ptr(),
            ffl_info,
            tid: 0,
            e: e.into().val,
            f: f.into().val,
            a: a.into().val,
            b: b.into().val,
            c: c.into().val,
            d: d.into().val,
            cpu_id: 0,
            padding: 0,
        }
    }
}
