// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::task::copy_user_name;
use crate::arch_rs::UserEntryState;
#[cfg(target_arch = "x86_64")]
use crate::arch_rs::x86::vm::is_vaddr_canonical;
use crate::counters::define_kcounter;
use crate::kernel::thread::ThreadPtr;
use crate::object::{HandleValue, ProcessDispatcher, ThreadDispatcher, VmObjectDispatcher};
use crate::page_map::{Accessor, PageMap};
use crate::user_copy::{UserInPtr, UserOutPtr};
use crate::vm::vm_object::VmObjectInterface;
use boot_options::BootOptions;
use core::mem::MaybeUninit;
use debug::{ltrace_entry, ltracef};
use syscalls_macro::syscall;
use zx_status::Status;
use zx_types::{
    ZX_HANDLE_INVALID, ZX_MAX_NAME_LEN, ZX_RIGHT_DUPLICATE, ZX_RIGHT_MANAGE_THREAD, ZX_RIGHT_READ,
    ZX_RIGHT_WRITE, ZX_THREAD_STATE_DEBUG_REGS, zx_exception_context_t, zx_excp_type_t, zx_rseq_t,
};

define_kcounter!(THREAD_LEGACY_YIELD, "thread.legacy_yield", Sum);

const LOCAL_TRACE: u32 = 0;

#[syscall]
pub fn sys_thread_create(
    process_handle: HandleValue,
    name_ptr: UserInPtr<u8>,
    name_len: usize,
    options: u32,
    out: &mut HandleValue,
) -> Result<(), Status> {
    ltracef!("process handle {:#x}, options {:#x}\n", process_handle.raw_value(), options);

    // currently, the only valid option value is 0
    if options != 0 {
        return Err(Status::INVALID_ARGS);
    }

    // copy out the name
    let mut name_buf = [MaybeUninit::<u8>::uninit(); ZX_MAX_NAME_LEN];
    let slice = copy_user_name(name_ptr, name_len, &mut name_buf)?;

    ltracef!("name {}\n", core::str::from_utf8(slice).unwrap_or("<non-utf8>"));

    // convert process handle to process dispatcher
    let process = ProcessDispatcher::with_current(|up| {
        up.handle_table().get_dispatcher_with_rights::<ProcessDispatcher>(
            up,
            process_handle,
            ZX_RIGHT_MANAGE_THREAD,
        )
    })?;
    // create the thread dispatcher
    let (handle, rights) = ThreadDispatcher::create(process, options, slice)?;
    // SAFETY: The thread has not started running, and no chain lock transaction is active on this
    // CPU.
    unsafe { handle.dispatcher().initialize() }?;

    *out = ProcessDispatcher::with_current(|up| up.make_and_add_handle(handle, rights))?;
    Ok(())
}

#[syscall]
pub fn sys_thread_start_regs(
    handle: HandleValue,
    thread_entry: u64,
    stack: u64,
    arg1: u64,
    arg2: u64,
    tp: u64,
    abi_reg: u64,
) -> Result<(), Status> {
    ltracef!(
        "handle {:#x}, entry {:#x}, sp {:#x}, arg1 {:#x}, arg2 {:#x}\n",
        handle.raw_value(),
        thread_entry,
        stack,
        arg1,
        arg2
    );

    let thread = ProcessDispatcher::with_current(|up| {
        up.handle_table().get_dispatcher_with_rights::<ThreadDispatcher>(
            up,
            handle,
            ZX_RIGHT_MANAGE_THREAD,
        )
    })?;

    #[cfg(target_arch = "x86_64")]
    {
        // A noncanonical address cannot be written into the MSR.
        if !is_vaddr_canonical(tp as usize) {
            return Err(Status::INVALID_ARGS);
        }
    }

    let entry = UserEntryState { pc: thread_entry, sp: stack, arg1, arg2, tp, abi_reg };
    thread.start(entry, false)?;
    Ok(())
}

#[syscall]
pub fn sys_thread_exit() {
    ltrace_entry!();
    // SAFETY: Upholds the `ThreadDispatcher::exit_current` preconditions. Syscalls execute on a
    // live, non-idle running user thread after `ConstructFirstThread` with interrupts enabled and
    // blocking permitted. This syscall holds no `ChainLockTransaction`, thread lock,
    // `Thread::get_list_lock()`, scheduler lock, spinlock, or lock conflicting with queued
    // deferred object destructors. The only active `DeferredDeleteScope` is the syscall root
    // scope embedded in `Thread`, which is only reached through raw pointers.
    unsafe { ThreadDispatcher::exit_current() };
}

#[syscall]
pub fn sys_thread_read_state(
    handle: HandleValue,
    kind: u32,
    buffer: UserOutPtr<u8>,
    buffer_size: usize,
) -> Result<(), Status> {
    ltracef!("handle {:#x}, kind {}\n", handle.raw_value(), kind);

    // TODO(https://fxbug.dev/42105831): debug rights
    let thread = ProcessDispatcher::with_current(|up| {
        up.handle_table().get_dispatcher_with_rights::<ThreadDispatcher>(up, handle, ZX_RIGHT_READ)
    })?;
    thread.read_state(kind, buffer, buffer_size)?;
    Ok(())
}

#[syscall]
pub fn sys_thread_write_state(
    handle: HandleValue,
    kind: u32,
    buffer: UserInPtr<u8>,
    buffer_size: usize,
) -> Result<(), Status> {
    ltracef!("handle {:#x}, kind {}\n", handle.raw_value(), kind);

    if kind == ZX_THREAD_STATE_DEBUG_REGS && !BootOptions::get().enable_debugging_syscalls {
        return Err(Status::NOT_SUPPORTED);
    }

    // TODO(https://fxbug.dev/42105831): debug rights
    let thread = ProcessDispatcher::with_current(|up| {
        up.handle_table().get_dispatcher_with_rights::<ThreadDispatcher>(up, handle, ZX_RIGHT_WRITE)
    })?;
    thread.write_state(kind, buffer, buffer_size)?;
    Ok(())
}

#[syscall]
pub fn sys_thread_raise_exception(
    options: u32,
    exception_type: zx_excp_type_t,
    user_context_ptr: UserInPtr<zx_exception_context_t>,
) -> Result<(), Status> {
    ltracef!("options {:#x}, exception type {:#x}\n", options, exception_type);

    if user_context_ptr.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let mut context = MaybeUninit::<zx_exception_context_t>::uninit();
    let context_ref =
        user_context_ptr.copy_from_user(&mut context).map_err(|_| Status::INVALID_ARGS)?;

    // SAFETY: `sys_thread_raise_exception` runs as a syscall body under `do_syscall` with no
    // locks held, and the only active `DeferredDeleteScope` is the syscall root scope embedded in
    // `Thread`, which is reached only through raw pointers with no aliasing Rust references (`&`
    // or `&mut`).
    unsafe { ThreadDispatcher::raise_user_exception(options, exception_type, context_ref) }?;
    Ok(())
}

#[syscall]
pub fn sys_thread_set_rseq(vmo_handle: HandleValue, offset: u64, size: u64) -> Result<(), Status> {
    ltracef!("vmo handle {:#x}, offset {}, size {}\n", vmo_handle.raw_value(), offset, size);

    // Is this an "unregister" operation?
    if vmo_handle.raw_value() == ZX_HANDLE_INVALID {
        if offset != 0 || size != 0 {
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: Multithreading is initialized when handling a syscall on the current thread,
        // `ThreadPtr::current()` is the currently executing thread (guaranteeing exclusive access
        // to its `rseq_accessor_`), and syscall context is a normal thread context where acquiring
        // VM locks is permitted.
        unsafe { ThreadPtr::current().set_rseq_accessor(Accessor::default()) };
        return Ok(());
    }

    // It's a register operation.
    //
    // Validate arguments.
    if size != core::mem::size_of::<zx_rseq_t>() as u64 {
        return Err(Status::INVALID_ARGS);
    }
    if !offset.is_multiple_of(core::mem::align_of::<zx_rseq_t>() as u64) {
        return Err(Status::INVALID_ARGS);
    }

    // Get the VMO dispatcher.
    let vmo_dispatcher = ProcessDispatcher::with_current(|up| {
        up.handle_table().get_dispatcher_with_rights::<VmObjectDispatcher>(
            up,
            vmo_handle,
            ZX_RIGHT_READ | ZX_RIGHT_WRITE | ZX_RIGHT_DUPLICATE,
        )
    })?;

    let vmo = vmo_dispatcher.vmo();
    if vmo.is_user_pager_backed() {
        return Err(Status::INVALID_ARGS);
    }
    let vmo_paged =
        crate::vm::vm_object::VmObject::downcast_paged(vmo.clone()).ok_or(Status::INVALID_ARGS)?;

    const { assert!(size_of::<usize>() == size_of::<u64>()) };
    let accessor = PageMap::get().make_accessor::<zx_rseq_t>(vmo_paged, offset as usize)?;
    // SAFETY: Multithreading is initialized when handling a syscall on the current thread,
    // `ThreadPtr::current()` is the currently executing thread (guaranteeing exclusive access to
    // its `rseq_accessor_`), and syscall context is a normal thread context where acquiring VM
    // locks is permitted. Installing a valid accessor also raises `THREAD_SIGNAL_CHECK_RSEQ` so we
    // write out the `cpu_id` field before returning to user mode.
    unsafe { ThreadPtr::current().set_rseq_accessor(accessor) };
    Ok(())
}

#[syscall]
pub fn sys_thread_legacy_yield(options: u32) -> Result<(), Status> {
    ltracef!("options {:#x}\n", options);

    if options != 0 {
        return Err(Status::INVALID_ARGS);
    }
    THREAD_LEGACY_YIELD.add(1);
    crate::kernel::thread::r#yield();
    Ok(())
}
