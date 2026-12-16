// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
// platform tool.

//! Direct-vDSO dispatch table, O(1) loop-based `vx_vdso_init`, and
//! 4-instruction naked AArch64 syscall trampolines for the Zircon syscalls
//! modeled by FIDL library `zx`.
//!
//! Zero dynamic relocations (`CURRY_VDSO_NAMES` + `CURRY_VDSO_LENS` hold no
//! pointers), zero panics, zero `x18` use.

#![no_std]

use vx_types::{ZxHandle, ZxStatus, ZxTime};
use vx_vdso::vx_vdso_lookup_symbol;

/// Number of Zircon syscalls in [`VdsoDispatchTable`].
pub const VDSO_DISPATCH_COUNT: usize = 13;

pub const SLOT_ZX_CHANNEL_CREATE: usize = 0;
pub const SLOT_ZX_CHANNEL_READ: usize = 1;
pub const SLOT_ZX_CHANNEL_WRITE: usize = 2;
pub const SLOT_ZX_CLOCK_GET_MONOTONIC: usize = 3;
pub const SLOT_ZX_HANDLE_CLOSE_MANY: usize = 4;
pub const SLOT_ZX_KTRACE_CONTROL: usize = 5;
pub const SLOT_ZX_NANOSLEEP: usize = 6;
pub const SLOT_ZX_PROCESS_EXIT: usize = 7;
pub const SLOT_ZX_SYSCALL_NEXT: usize = 8;
pub const SLOT_ZX_SYSCALL_TEST0: usize = 9;
pub const SLOT_ZX_SYSCALL_TEST1: usize = 10;
pub const SLOT_ZX_SYSCALL_TEST2: usize = 11;
pub const SLOT_ZX_SYSTEM_GET_PAGE_SIZE: usize = 12;

/// Byte size of one dispatch slot (`usize` on AArch64).
const SLOT_SIZE: usize = core::mem::size_of::<usize>();

/// Direct-vDSO Zircon syscall dispatch table, holding one resolved address
/// per slot (8-byte aligned, even when empty).
#[repr(C, align(8))]
#[derive(Copy, Clone)]
pub struct VdsoDispatchTable {
    pub zx_channel_create: usize,
    pub zx_channel_read: usize,
    pub zx_channel_write: usize,
    pub zx_clock_get_monotonic: usize,
    pub zx_handle_close_many: usize,
    pub zx_ktrace_control: usize,
    pub zx_nanosleep: usize,
    pub zx_process_exit: usize,
    pub zx_syscall_next: usize,
    pub zx_syscall_test0: usize,
    pub zx_syscall_test1: usize,
    pub zx_syscall_test2: usize,
    pub zx_system_get_page_size: usize,
}

const _: () = assert!(core::mem::size_of::<VdsoDispatchTable>() == VDSO_DISPATCH_COUNT * SLOT_SIZE);
const _: () = assert!(core::mem::align_of::<VdsoDispatchTable>() == SLOT_SIZE);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_channel_create)
        == SLOT_ZX_CHANNEL_CREATE * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_channel_read) == SLOT_ZX_CHANNEL_READ * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_channel_write) == SLOT_ZX_CHANNEL_WRITE * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_clock_get_monotonic)
        == SLOT_ZX_CLOCK_GET_MONOTONIC * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_handle_close_many)
        == SLOT_ZX_HANDLE_CLOSE_MANY * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_ktrace_control)
        == SLOT_ZX_KTRACE_CONTROL * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_nanosleep) == SLOT_ZX_NANOSLEEP * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_process_exit) == SLOT_ZX_PROCESS_EXIT * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_syscall_next) == SLOT_ZX_SYSCALL_NEXT * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_syscall_test0) == SLOT_ZX_SYSCALL_TEST0 * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_syscall_test1) == SLOT_ZX_SYSCALL_TEST1 * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_syscall_test2) == SLOT_ZX_SYSCALL_TEST2 * SLOT_SIZE
);
const _: () = assert!(
    core::mem::offset_of!(VdsoDispatchTable, zx_system_get_page_size)
        == SLOT_ZX_SYSTEM_GET_PAGE_SIZE * SLOT_SIZE
);

impl VdsoDispatchTable {
    /// Zero-initialized (unresolved) dispatch table.
    pub const ZEROED: Self = Self {
        zx_channel_create: 0,
        zx_channel_read: 0,
        zx_channel_write: 0,
        zx_clock_get_monotonic: 0,
        zx_handle_close_many: 0,
        zx_ktrace_control: 0,
        zx_nanosleep: 0,
        zx_process_exit: 0,
        zx_syscall_next: 0,
        zx_syscall_test0: 0,
        zx_syscall_test1: 0,
        zx_syscall_test2: 0,
        zx_system_get_page_size: 0,
    };

    /// Raw pointer to the contiguous `usize` dispatch slots.
    #[inline(always)]
    pub fn as_mut_ptr(&mut self) -> *mut usize {
        self as *mut Self as *mut usize
    }

    /// Invokes the resolved `zx_channel_create`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_channel_create(
        &self,
        options: u32,
        out0: *mut ZxHandle,
        out1: *mut ZxHandle,
    ) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<
                usize,
                unsafe extern "C" fn(u32, *mut ZxHandle, *mut ZxHandle) -> ZxStatus,
            >(self.zx_channel_create)(options, out0, out1)
        }
    }

    /// Invokes the resolved `zx_channel_read`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_channel_read(
        &self,
        handle: ZxHandle,
        options: u32,
        bytes: *mut u8,
        handles: *mut ZxHandle,
        num_bytes: u32,
        num_handles: u32,
        actual_bytes: *mut u32,
        actual_handles: *mut u32,
    ) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<
                usize,
                unsafe extern "C" fn(
                    ZxHandle,
                    u32,
                    *mut u8,
                    *mut ZxHandle,
                    u32,
                    u32,
                    *mut u32,
                    *mut u32,
                ) -> ZxStatus,
            >(self.zx_channel_read)(
                handle,
                options,
                bytes,
                handles,
                num_bytes,
                num_handles,
                actual_bytes,
                actual_handles,
            )
        }
    }

    /// Invokes the resolved `zx_channel_write`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_channel_write(
        &self,
        handle: ZxHandle,
        options: u32,
        bytes: *const u8,
        num_bytes: u32,
        handles: *const ZxHandle,
        num_handles: u32,
    ) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<
                usize,
                unsafe extern "C" fn(
                    ZxHandle,
                    u32,
                    *const u8,
                    u32,
                    *const ZxHandle,
                    u32,
                ) -> ZxStatus,
            >(self.zx_channel_write)(
                handle, options, bytes, num_bytes, handles, num_handles
            )
        }
    }

    /// Invokes the resolved `zx_clock_get_monotonic`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_clock_get_monotonic(&self) -> ZxTime {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<usize, unsafe extern "C" fn() -> ZxTime>(
                self.zx_clock_get_monotonic,
            )()
        }
    }

    /// Invokes the resolved `zx_handle_close_many`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_handle_close_many(
        &self,
        handles: *const ZxHandle,
        num_handles: usize,
    ) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<usize, unsafe extern "C" fn(*const ZxHandle, usize) -> ZxStatus>(
                self.zx_handle_close_many,
            )(handles, num_handles)
        }
    }

    /// Invokes the resolved `zx_ktrace_control`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_ktrace_control(
        &self,
        handle: ZxHandle,
        action: u32,
        options: u32,
        ptr: *mut u8,
    ) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<
                usize,
                unsafe extern "C" fn(ZxHandle, u32, u32, *mut u8) -> ZxStatus,
            >(self.zx_ktrace_control)(handle, action, options, ptr)
        }
    }

    /// Invokes the resolved `zx_nanosleep`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_nanosleep(&self, deadline: ZxTime) -> ZxStatus {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<usize, unsafe extern "C" fn(ZxTime) -> ZxStatus>(
                self.zx_nanosleep,
            )(deadline)
        }
    }

    /// Invokes the resolved `zx_process_exit`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_process_exit(&self, retcode: i64) -> ! {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<usize, unsafe extern "C" fn(i64) -> !>(self.zx_process_exit)(
                retcode,
            )
        }
    }

    /// Invokes the resolved `zx_syscall_next`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_syscall_next(&self) {
        // No local bindings, lest they be shadowed by parameters.
        unsafe { core::mem::transmute::<usize, unsafe extern "C" fn()>(self.zx_syscall_next)() }
    }

    /// Invokes the resolved `zx_syscall_test0`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_syscall_test0(&self) {
        // No local bindings, lest they be shadowed by parameters.
        unsafe { core::mem::transmute::<usize, unsafe extern "C" fn()>(self.zx_syscall_test0)() }
    }

    /// Invokes the resolved `zx_syscall_test1`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_syscall_test1(&self) {
        // No local bindings, lest they be shadowed by parameters.
        unsafe { core::mem::transmute::<usize, unsafe extern "C" fn()>(self.zx_syscall_test1)() }
    }

    /// Invokes the resolved `zx_syscall_test2`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_syscall_test2(&self) {
        // No local bindings, lest they be shadowed by parameters.
        unsafe { core::mem::transmute::<usize, unsafe extern "C" fn()>(self.zx_syscall_test2)() }
    }

    /// Invokes the resolved `zx_system_get_page_size`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn call_system_get_page_size(&self) -> u32 {
        // No local bindings, lest they be shadowed by parameters.
        unsafe {
            core::mem::transmute::<usize, unsafe extern "C" fn() -> u32>(
                self.zx_system_get_page_size,
            )()
        }
    }
}

/// Process-global direct-vDSO dispatch table (`.bss`), populated by [`vx_vdso_init`].
#[unsafe(no_mangle)]
pub static mut CURRY_VDSO_TABLE: VdsoDispatchTable = VdsoDispatchTable::ZEROED;

/// Flat concatenated ASCII bytes of all Zircon symbol names in slot order.
/// Contains zero pointers so `-pie` binaries emit zero `R_AARCH64_RELATIVE` relocations.
#[unsafe(no_mangle)]
pub static CURRY_VDSO_NAMES: [u8; 220] = *b"zx_channel_createzx_channel_readzx_channel_writezx_clock_get_monotoniczx_handle_close_manyzx_ktrace_controlzx_nanosleepzx_process_exitzx_syscall_nextzx_syscall_test0zx_syscall_test1zx_syscall_test2zx_system_get_page_size";

/// Per-slot byte lengths corresponding to [`CURRY_VDSO_NAMES`] in slot order.
#[unsafe(no_mangle)]
pub static CURRY_VDSO_LENS: [u8; 13] = [17, 15, 16, 22, 20, 17, 12, 15, 15, 16, 16, 16, 23];

/// PC-relative address of [`CURRY_VDSO_TABLE`] via explicit `adrp`/`add` (zero GOT/relocs).
#[inline(always)]
fn pc_rel_table() -> *mut usize {
    let ptr: *mut usize;
    unsafe {
        core::arch::asm!(
            "adrp {p}, {sym}",
            "add {p}, {p}, :lo12:{sym}",
            p = out(reg) ptr,
            sym = sym CURRY_VDSO_TABLE,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    ptr
}

/// PC-relative address of [`CURRY_VDSO_NAMES`] via explicit `adrp`/`add` (zero GOT/relocs).
#[inline(always)]
fn pc_rel_names() -> *const u8 {
    let ptr: *const u8;
    unsafe {
        core::arch::asm!(
            "adrp {p}, {sym}",
            "add {p}, {p}, :lo12:{sym}",
            p = out(reg) ptr,
            sym = sym CURRY_VDSO_NAMES,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    ptr
}

/// PC-relative address of [`CURRY_VDSO_LENS`] via explicit `adrp`/`add` (zero GOT/relocs).
#[inline(always)]
fn pc_rel_lens() -> *const u8 {
    let ptr: *const u8;
    unsafe {
        core::arch::asm!(
            "adrp {p}, {sym}",
            "add {p}, {p}, :lo12:{sym}",
            p = out(reg) ptr,
            sym = sym CURRY_VDSO_LENS,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    ptr
}

/// Generic O(1)-code-size vDSO resolution loop over flat packed `.rodata` name/length tables.
///
/// Iterates `i = 0..count`, calling `vx_vdso_lookup_symbol(vdso_base, vdso_max_len, name_ptr, lens[i])`,
/// writing every resolved address (or `0`) into `tbl[i]`, advancing `name_ptr += lens[i]`,
/// and returning `1` iff all `count` symbols resolved to non-zero addresses (`0` otherwise).
/// Machine code is 100% independent of `VDSO_DISPATCH_COUNT`.
#[curry::verified(c)]
pub unsafe fn vx_vdso_init_loop(
    vdso_base: usize,
    vdso_max_len: usize,
    mut tbl: *mut usize,
    mut name_ptr: *const u8,
    mut len_ptr: *const u8,
    mut rem: usize,
) -> u32 {
    let mut ok: u32 = 1;
    while rem != 0 {
        let name_len = unsafe { *len_ptr } as usize;
        let resolved = unsafe {
            vx_vdso_lookup_symbol(vdso_base as *const u8, vdso_max_len, name_ptr, name_len)
        };
        unsafe {
            *tbl = resolved;
            tbl = tbl.add(1);
            name_ptr = name_ptr.add(name_len);
            len_ptr = len_ptr.add(1);
        }
        ok &= (resolved != 0) as u32;
        rem -= 1;
    }
    ok
}

/// Resolves all Zircon syscalls from the mapped vDSO image
/// `vdso_base[0..vdso_max_len]` into [`CURRY_VDSO_TABLE`] by tail-calling
/// [`vx_vdso_init_loop`] with PC-relative pointers to [`CURRY_VDSO_TABLE`],
/// [`CURRY_VDSO_NAMES`], and [`CURRY_VDSO_LENS`] (zero dynamic relocations).
#[curry::verified(c)]
pub unsafe fn vx_vdso_init(vdso_base: usize, vdso_max_len: usize) -> u32 {
    unsafe {
        vx_vdso_init_loop(
            vdso_base,
            vdso_max_len,
            pc_rel_table(),
            pc_rel_names(),
            pc_rel_lens(),
            VDSO_DISPATCH_COUNT,
        )
    }
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_channel_create` (slot 0).
#[curry::verified(naked)]
pub unsafe fn zx_channel_create() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_CHANNEL_CREATE * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_channel_read` (slot 1).
#[curry::verified(naked)]
pub unsafe fn zx_channel_read() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_CHANNEL_READ * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_channel_write` (slot 2).
#[curry::verified(naked)]
pub unsafe fn zx_channel_write() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_CHANNEL_WRITE * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_clock_get_monotonic` (slot 3).
#[curry::verified(naked)]
pub unsafe fn zx_clock_get_monotonic() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_CLOCK_GET_MONOTONIC * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_handle_close_many` (slot 4).
#[curry::verified(naked)]
pub unsafe fn zx_handle_close_many() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_HANDLE_CLOSE_MANY * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_ktrace_control` (slot 5).
#[curry::verified(naked)]
pub unsafe fn zx_ktrace_control() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_KTRACE_CONTROL * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_nanosleep` (slot 6).
#[curry::verified(naked)]
pub unsafe fn zx_nanosleep() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_NANOSLEEP * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_process_exit` (slot 7).
#[curry::verified(naked)]
pub unsafe fn zx_process_exit() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_PROCESS_EXIT * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_syscall_next` (slot 8).
#[curry::verified(naked)]
pub unsafe fn zx_syscall_next() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_SYSCALL_NEXT * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_syscall_test0` (slot 9).
#[curry::verified(naked)]
pub unsafe fn zx_syscall_test0() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_SYSCALL_TEST0 * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_syscall_test1` (slot 10).
#[curry::verified(naked)]
pub unsafe fn zx_syscall_test1() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_SYSCALL_TEST1 * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_syscall_test2` (slot 11).
#[curry::verified(naked)]
pub unsafe fn zx_syscall_test2() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_SYSCALL_TEST2 * SLOT_SIZE,
    );
}

/// Naked 4-instruction direct-vDSO trampoline for `zx_system_get_page_size` (slot 12).
#[curry::verified(naked)]
pub unsafe fn zx_system_get_page_size() {
    core::arch::naked_asm!(
        "adrp x16, {tbl}",
        "add x16, x16, :lo12:{tbl}",
        "ldr x16, [x16, #{off}]",
        "br x16",
        tbl = sym CURRY_VDSO_TABLE,
        off = const SLOT_ZX_SYSTEM_GET_PAGE_SIZE * SLOT_SIZE,
    );
}
