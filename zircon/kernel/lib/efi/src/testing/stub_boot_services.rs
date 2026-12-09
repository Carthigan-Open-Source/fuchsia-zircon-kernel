// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `StubBootServices` and `MockBootServices` implementations for UEFI unit testing.

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::alloc::{Layout, alloc, dealloc};
use std::boxed::Box;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::vec::Vec;

use efi::{
    EFI_INVALID_PARAMETER, EFI_NOT_FOUND, EFI_NOT_READY, EFI_OUT_OF_RESOURCES, EFI_SUCCESS,
    EFI_UNSUPPORTED, efi_allocate_type, efi_boot_services, efi_event, efi_event_notify, efi_guid,
    efi_handle, efi_locate_search_type, efi_memory_descriptor, efi_memory_type, efi_physical_addr,
    efi_status, efi_timer_delay, efi_tpl,
};

use crate::efiapi_fn;

/// Defined by the EFI standard.
const MEMORY_PAGE_SIZE: usize = 4096;

struct OpenExpectation {
    handle: efi_handle,
    guid: efi_guid,
    protocol: *mut c_void,
}

struct CloseExpectation {
    handle: efi_handle,
    guid: efi_guid,
}

struct DefaultProtocolEntry {
    handle: efi_handle,
    guid: efi_guid,
    protocol: *mut c_void,
}

enum CbState<T: ?Sized> {
    Empty,
    Installed(Box<T>),
    Running,
}

type OpenProtocolCallback = dyn FnMut(
    efi_handle,
    *const efi_guid,
    *mut *mut c_void,
    efi_handle,
    efi_handle,
    u32,
) -> efi_status;

type CloseProtocolCallback =
    dyn FnMut(efi_handle, *const efi_guid, efi_handle, efi_handle) -> efi_status;

type LocateProtocolCallback =
    dyn FnMut(*const efi_guid, *mut c_void, *mut *mut c_void) -> efi_status;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AllocKind {
    Pool,
    Pages(usize),
}

struct StubBootServicesState {
    pool_allocations: BTreeMap<usize, (*mut u8, Layout, AllocKind)>,
    open_expectations: Vec<OpenExpectation>,
    close_expectations: Vec<CloseExpectation>,
    has_open_expectations: bool,
    has_close_expectations: bool,
    default_protocols: Vec<DefaultProtocolEntry>,
    open_protocol_cb: CbState<OpenProtocolCallback>,
    close_protocol_cb: CbState<CloseProtocolCallback>,
    locate_protocol_cb: CbState<LocateProtocolCallback>,
}

struct StubBootServicesInner {
    services: efi_boot_services,
    state: RefCell<StubBootServicesState>,
}

// We need to stash the global StubBootServices object here since there's
// no "self" parameter to any of these functions.
std::thread_local! {
    static ACTIVE_STUB: core::cell::Cell<*mut StubBootServicesInner> =
        const { core::cell::Cell::new(core::ptr::null_mut()) };
}

fn get_active_stub() -> *mut StubBootServicesInner {
    ACTIVE_STUB.with(|cell| cell.get())
}

fn set_active_stub(ptr: *mut StubBootServicesInner) {
    ACTIVE_STUB.with(|cell| cell.set(ptr));
}

/// Runs `func` with the active thread-local stub's state cell, or returns `EFI_NOT_READY` if no
/// stub is currently live.
fn wrap_state(func: impl FnOnce(&RefCell<StubBootServicesState>) -> efi_status) -> efi_status {
    let active = get_active_stub();
    if active.is_null() {
        // Someone held onto the underlying function table after deleting
        // the parent StubBootServices.
        return EFI_NOT_READY;
    }
    // SAFETY: `active` points to the live `StubBootServicesInner` for this thread, and we only
    // access the disjoint `state` `RefCell` field (never touching `services`).
    func(unsafe { &(*active).state })
}

/// Wrapper to bounce the EFI C function pointer into our global `StubBootServices` object.
fn wrap(func: impl FnOnce(&mut StubBootServicesState) -> efi_status) -> efi_status {
    wrap_state(|state| func(&mut state.borrow_mut()))
}

/// Wrapper for `BootServices` functions which return `void`.
///
/// Under `panic = "unwind"`, `efiapi_fn!` catches the `assert!` below and stashes the payload in
/// thread-local storage. If a caller saved a `CopyMem` or `SetMem` function pointer and invokes it
/// after dropping `StubBootServices`, no live stub remains to re-raise that panic until another
/// `efi_testing` object drops or a safe accessor runs. Under `panic = "abort"`, the assertion
/// aborts immediately.
fn wrap_void(func: impl FnOnce(&mut StubBootServicesState)) {
    let active = get_active_stub();
    assert!(!active.is_null(), "BootServices stub does not exist");
    // SAFETY: `active` points to the live `StubBootServicesInner` for this thread, and we only
    // borrow the disjoint `state` `RefCell` field (never touching `services`).
    let mut state = unsafe { &(*active).state }.borrow_mut();
    func(&mut state);
}

/// Moves an installed callback out of `slot` and marks it `Running` while invoking `call`, or
/// invokes `fallback` with the mutable state guard when the slot is `Empty`.
///
/// Releases the `RefCell` borrow before invoking `call` so callbacks can re-entrantly invoke other
/// boot services. A re-entrant call to the same method while `Running` panics (caught by
/// `efiapi_fn!` on trampoline paths). Re-entrant replacement or clearing via `on_*` or `clear_*`
/// is preserved when `call` returns or unwinds.
fn dispatch_cb<T: ?Sized>(
    state: &RefCell<StubBootServicesState>,
    slot: fn(&mut StubBootServicesState) -> &mut CbState<T>,
    method: &'static str,
    call: impl FnOnce(&mut T) -> efi_status,
    fallback: impl FnOnce(&mut StubBootServicesState) -> efi_status,
) -> efi_status {
    let cb = {
        let mut guard = state.borrow_mut();
        let entry = slot(&mut guard);
        match core::mem::replace(entry, CbState::Empty) {
            CbState::Empty => return fallback(&mut guard),
            CbState::Running => {
                *entry = CbState::Running;
                panic!("re-entrant MockBootServices::{method} call");
            }
            CbState::Installed(cb) => {
                *entry = CbState::Running;
                cb
            }
        }
    };
    struct Restore<'a, T: ?Sized> {
        state: &'a RefCell<StubBootServicesState>,
        slot: fn(&mut StubBootServicesState) -> &mut CbState<T>,
        cb: Option<Box<T>>,
    }
    impl<T: ?Sized> Drop for Restore<'_, T> {
        fn drop(&mut self) {
            let Some(cb) = self.cb.take() else {
                return;
            };
            match self.state.try_borrow_mut() {
                Ok(mut guard) => {
                    let entry = (self.slot)(&mut guard);
                    if matches!(*entry, CbState::Running) {
                        *entry = CbState::Installed(cb);
                    }
                }
                Err(_) => {
                    debug_assert!(
                        std::thread::panicking(),
                        "StubBootServices state unexpectedly borrowed while restoring callback",
                    );
                }
            }
        }
    }
    let mut restore = Restore { state, slot, cb: Some(cb) };
    call(restore.cb.as_deref_mut().unwrap())
}

/// Boot services EFI stubs.
///
/// The boot services EFI table is complicated enough that it would be difficult to fake out all the
/// APIs properly. Instead, we provide these stubs to allow tests to easily mock out the
/// functionality they need.
///
/// Some of the more trivial functionality is implemented, and tests that need protocol expectation
/// helpers should generally prefer to use [`MockBootServices`].
///
/// All unfreed buffers returned by [`StubBootServices::allocate_pool`] or
/// [`StubBootServices::allocate_pages`] (directly or through [`StubBootServices::services`]) are
/// owned by this `StubBootServices` instance and automatically deallocated when it is dropped.
/// Callers must not retain live references or access any such buffer (or the table pointer from
/// [`StubBootServices::services`]) after this `StubBootServices` is dropped.
pub struct StubBootServices {
    inner: NonNull<StubBootServicesInner>,
}

impl StubBootServices {
    /// Creates a new `StubBootServices`.
    ///
    /// IMPORTANT: only ONE `StubBootServices` can exist at a time. Since this is intended to be a
    /// global singleton in EFI this shouldn't be a problem, but if a test does attempt to create a
    /// second it will cause a panic.
    pub fn new() -> Self {
        if !get_active_stub().is_null() {
            // We cannot support multiple StubBootServices due to the global singleton
            // nature. Rather than causing hard-to-debug test behavior here, just fail
            // loudly and immediately.
            panic!("ERROR: cannot create multiple StubBootService objects - exiting");
        }

        let mut services = efi_boot_services::default();
        services.AllocatePages = Some(Self::allocate_pages_trampoline);
        services.FreePages = Some(Self::free_pages_trampoline);
        services.GetMemoryMap = Some(Self::get_memory_map_trampoline);
        services.AllocatePool = Some(Self::allocate_pool_trampoline);
        services.FreePool = Some(Self::free_pool_trampoline);
        services.CreateEvent = Some(Self::create_event_trampoline);
        services.SetTimer = Some(Self::set_timer_trampoline);
        services.CloseEvent = Some(Self::close_event_trampoline);
        services.CheckEvent = Some(Self::check_event_trampoline);
        services.LocateHandle = Some(Self::locate_handle_trampoline);
        services.OpenProtocol = Some(Self::open_protocol_trampoline);
        services.CloseProtocol = Some(Self::close_protocol_trampoline);
        services.LocateHandleBuffer = Some(Self::locate_handle_buffer_trampoline);
        services.LocateProtocol = Some(Self::locate_protocol_trampoline);
        services.CopyMem = Some(Self::copy_mem_trampoline);
        services.SetMem = Some(Self::set_mem_trampoline);

        let inner = NonNull::new(Box::into_raw(Box::new(StubBootServicesInner {
            services,
            state: RefCell::new(StubBootServicesState {
                pool_allocations: BTreeMap::new(),
                open_expectations: Vec::new(),
                close_expectations: Vec::new(),
                has_open_expectations: false,
                has_close_expectations: false,
                default_protocols: Vec::new(),
                open_protocol_cb: CbState::Empty,
                close_protocol_cb: CbState::Empty,
                locate_protocol_cb: CbState::Empty,
            }),
        })))
        .expect("Box::into_raw is non-null");

        set_active_stub(inner.as_ptr());
        Self { inner }
    }

    fn state(&self) -> &RefCell<StubBootServicesState> {
        // SAFETY: `self.inner` points to a live `StubBootServicesInner` owned by `self`, and we
        // only borrow the disjoint `state` field (never touching `services`).
        unsafe { &(*self.inner.as_ptr()).state }
    }

    /// Returns a pointer to the underlying `efi_boot_services` struct.
    ///
    /// The returned pointer and its function pointers must only be called while `self` is alive.
    /// Under `panic = "unwind"`, invoking a saved `CopyMem` or `SetMem` pointer after drop stashes
    /// the assertion failure in thread-local storage with no live stub left to re-raise it until
    /// another `efi_testing` object drops or a safe accessor runs.
    pub fn services(&mut self) -> *mut efi_boot_services {
        crate::resume_pending_trampoline_panic();
        // SAFETY: `self.inner` points to a live `StubBootServicesInner` owned by `self`. Taking a
        // raw pointer directly to the `services` field avoids creating `&mut StubBootServicesInner`
        // and keeps the pointer valid across trampoline calls.
        unsafe { &raw mut (*self.inner.as_ptr()).services }
    }

    /// Allocates `MEMORY_PAGE_SIZE`-aligned memory tracked as pages (distinct from pool
    /// allocations, so [`StubBootServices::free_pool`] returns `EFI_INVALID_PARAMETER` on it).
    ///
    /// `type` and `memory_type` are ignored, and freeing a different number of pages than were
    /// initially allocated is unsupported.
    ///
    /// Also initializes memory to some non-zero value. Unfreed allocations are owned by `self` and
    /// automatically freed on [`Drop`], so callers must not retain live references or access the
    /// returned buffer after `self` is dropped.
    ///
    /// # Safety
    ///
    /// If non-null, `memory` must be aligned and valid for writes of `efi_physical_addr`.
    pub unsafe fn allocate_pages(
        &mut self,
        r#type: efi_allocate_type,
        memory_type: efi_memory_type,
        pages: usize,
        memory: *mut efi_physical_addr,
    ) -> efi_status {
        let mut state = self.state().borrow_mut();
        // SAFETY: Caller guarantees `memory` satisfies `inner_allocate_pages`'s `# Safety`.
        unsafe { Self::inner_allocate_pages(&mut state, r#type, memory_type, pages, memory) }
    }

    /// Frees pages previously allocated with [`StubBootServices::allocate_pages`].
    ///
    /// Returns `EFI_INVALID_PARAMETER` without freeing if `memory` is unknown, belongs to a pool
    /// allocation, or `pages` does not match the allocated page count.
    ///
    /// # Safety
    ///
    /// If `memory` matches an active allocation created by [`StubBootServices::allocate_pages`]
    /// on this instance with the same `pages` count, no live references or subsequent accesses may
    /// use that allocation.
    pub unsafe fn free_pages(&mut self, memory: efi_physical_addr, pages: usize) -> efi_status {
        let mut state = self.state().borrow_mut();
        // SAFETY: Caller guarantees no live references remain if `memory` matches an active
        // `allocate_pages` allocation with `pages` pages on this instance.
        unsafe { Self::inner_free_pages(&mut state, memory, pages) }
    }

    /// Default pool allocation implementation.
    ///
    /// Unfreed allocations are owned by `self` and automatically freed on [`Drop`], so callers
    /// must not retain live references or access the returned buffer after `self` is dropped.
    ///
    /// # Safety
    ///
    /// If non-null, `buf` must be aligned and valid for writes of `*mut c_void`.
    pub unsafe fn allocate_pool(
        &mut self,
        pool_type: efi_memory_type,
        size: usize,
        buf: *mut *mut c_void,
    ) -> efi_status {
        let mut state = self.state().borrow_mut();
        // SAFETY: Caller guarantees `buf` satisfies `inner_allocate_pool`'s `# Safety`.
        unsafe { Self::inner_allocate_pool(&mut state, pool_type, size, buf) }
    }

    /// Frees a pool buffer previously allocated by [`StubBootServices::allocate_pool`].
    ///
    /// # Safety
    ///
    /// If `buf.addr()` matches an active allocation created by [`StubBootServices::allocate_pool`]
    /// on this instance, no live references or subsequent accesses may use that allocation.
    pub unsafe fn free_pool(&mut self, buf: *mut c_void) -> efi_status {
        let mut state = self.state().borrow_mut();
        // SAFETY: Caller guarantees no live references remain if `buf.addr()` matches an active
        // `allocate_pool` allocation on this instance.
        unsafe { Self::inner_free_pool(&mut state, buf) }
    }

    /// Queries a handle to determine if it supports a specified protocol.
    ///
    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`, and `intf` must
    /// be aligned and valid for writes of `*mut c_void`. If a custom `OpenProtocol` callback is
    /// installed, all arguments must satisfy its safety preconditions.
    pub unsafe fn open_protocol(
        &mut self,
        handle: efi_handle,
        protocol: *const efi_guid,
        intf: *mut *mut c_void,
        agent_handle: efi_handle,
        controller_handle: efi_handle,
        attributes: u32,
    ) -> efi_status {
        // SAFETY: Forwarding caller-guaranteed arguments to `dispatch_open_protocol`.
        unsafe {
            Self::dispatch_open_protocol(
                self.state(),
                handle,
                protocol,
                intf,
                agent_handle,
                controller_handle,
                attributes,
            )
        }
    }

    /// Closes a protocol on a handle that was opened using `open_protocol`.
    ///
    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`. If a custom
    /// `CloseProtocol` callback is installed, all arguments must satisfy its safety preconditions.
    pub unsafe fn close_protocol(
        &mut self,
        handle: efi_handle,
        protocol: *const efi_guid,
        agent_handle: efi_handle,
        controller_handle: efi_handle,
    ) -> efi_status {
        // SAFETY: Forwarding caller-guaranteed arguments to `dispatch_close_protocol`.
        unsafe {
            Self::dispatch_close_protocol(
                self.state(),
                handle,
                protocol,
                agent_handle,
                controller_handle,
            )
        }
    }

    /// Returns the first protocol instance that matches the given protocol.
    ///
    /// Returns `EFI_UNSUPPORTED` unless a custom callback is installed via
    /// [`MockBootServices::on_locate_protocol`].
    ///
    /// # Safety
    ///
    /// If a custom `LocateProtocol` callback is installed, all arguments must satisfy its safety
    /// preconditions.
    pub unsafe fn locate_protocol(
        &mut self,
        protocol: *const efi_guid,
        registration: *mut c_void,
        intf: *mut *mut c_void,
    ) -> efi_status {
        Self::dispatch_locate_protocol(self.state(), protocol, registration, intf)
    }

    /// Default implementation is `memmove()`.
    ///
    /// UEFI documentation doesn't mention whether the pointers have to be valid when length is 0,
    /// so to be cautious the default implementation will also explicitly fail the test if the
    /// pointers are invalid.
    ///
    /// # Safety
    ///
    /// `dest` and `src` must be valid non-null pointers for `len` bytes (`src` readable, `dest`
    /// writable; overlapping regions are allowed).
    pub unsafe fn copy_mem(&mut self, dest: *mut c_void, src: *const c_void, len: usize) {
        // SAFETY: Forwarding `dest`, `src`, and `len` to `inner_copy_mem`.
        unsafe {
            Self::inner_copy_mem(dest, src, len);
        }
    }

    /// Default implementation is `memset()`.
    ///
    /// # Safety
    ///
    /// `buf` must be a valid non-null writable pointer for `len` bytes.
    pub unsafe fn set_mem(&mut self, buf: *mut c_void, len: usize, val: u8) {
        // SAFETY: Forwarding `buf`, `len`, and `val` to `inner_set_mem`.
        unsafe {
            Self::inner_set_mem(buf, len, val);
        }
    }

    /// # Safety
    ///
    /// If non-null, `out_ptr` must be aligned and valid for writes of `*mut c_void`.
    unsafe fn allocate_aligned(
        state: &mut StubBootServicesState,
        size: usize,
        align: usize,
        kind: AllocKind,
        out_ptr: *mut *mut c_void,
    ) -> efi_status {
        if out_ptr.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        let alloc_size = size.max(1);
        let Ok(layout) = Layout::from_size_align(alloc_size, align) else {
            return EFI_OUT_OF_RESOURCES;
        };
        // SAFETY: `layout.size() >= 1`.
        let raw = unsafe { alloc(layout) };
        if raw.is_null() {
            return EFI_OUT_OF_RESOURCES;
        }
        // Initialize to some garbage to try to catch any code that might be assuming
        // memory will always be 0-initialized.
        // SAFETY: `raw` is valid for writes of `alloc_size` bytes, and non-null `out_ptr` is valid
        // for writes.
        unsafe {
            core::ptr::write_bytes(raw, 0x5Au8, alloc_size);
            *out_ptr = raw.cast::<c_void>();
        }
        state.pool_allocations.insert(raw.addr(), (raw, layout, kind));
        EFI_SUCCESS
    }

    /// # Safety
    ///
    /// If non-null, `memory` must be aligned and valid for writes of `efi_physical_addr`.
    unsafe fn inner_allocate_pages(
        state: &mut StubBootServicesState,
        _type: efi_allocate_type,
        _memory_type: efi_memory_type,
        pages: usize,
        memory: *mut efi_physical_addr,
    ) -> efi_status {
        if memory.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        let Some(size) = pages.checked_mul(MEMORY_PAGE_SIZE) else {
            return EFI_OUT_OF_RESOURCES;
        };
        let mut addr: *mut c_void = core::ptr::null_mut();
        // SAFETY: `&mut addr` is a valid non-null writable pointer.
        let result = unsafe {
            Self::allocate_aligned(
                state,
                size,
                MEMORY_PAGE_SIZE,
                AllocKind::Pages(pages),
                &mut addr,
            )
        };
        if result == EFI_SUCCESS {
            // SAFETY: Caller guarantees non-null `memory` is aligned and valid for writes.
            unsafe {
                *memory = addr.expose_provenance() as efi_physical_addr;
            }
        }
        result
    }

    /// # Safety
    ///
    /// If `addr` matches an active `expected_kind` entry in `state.pool_allocations`, no live
    /// references or subsequent accesses may use that allocation.
    unsafe fn inner_free_by_addr(
        state: &mut StubBootServicesState,
        addr: usize,
        expected_kind: AllocKind,
    ) -> efi_status {
        let Entry::Occupied(entry) = state.pool_allocations.entry(addr) else {
            return EFI_INVALID_PARAMETER;
        };
        if entry.get().2 != expected_kind {
            return EFI_INVALID_PARAMETER;
        }
        let (raw, layout, _) = entry.remove();
        // SAFETY: `raw` was allocated with `alloc(layout)` in `allocate_aligned` with original
        // provenance preserved, has not been freed yet because it was just removed from
        // `pool_allocations`, and caller guarantees no live references remain for `expected_kind`.
        unsafe {
            dealloc(raw, layout);
        }
        EFI_SUCCESS
    }

    /// # Safety
    ///
    /// If `memory` matches an active `inner_allocate_pages` allocation with `pages` pages, no live
    /// references or subsequent accesses may use that allocation.
    unsafe fn inner_free_pages(
        state: &mut StubBootServicesState,
        memory: efi_physical_addr,
        pages: usize,
    ) -> efi_status {
        let Ok(addr) = usize::try_from(memory) else {
            return EFI_INVALID_PARAMETER;
        };
        // SAFETY: Caller guarantees no live references remain if `addr` matches an active
        // `AllocKind::Pages(pages)` entry.
        unsafe { Self::inner_free_by_addr(state, addr, AllocKind::Pages(pages)) }
    }

    /// # Safety
    ///
    /// If non-null, `buf` must be aligned and valid for writes of `*mut c_void`.
    unsafe fn inner_allocate_pool(
        state: &mut StubBootServicesState,
        _pool_type: efi_memory_type,
        size: usize,
        buf: *mut *mut c_void,
    ) -> efi_status {
        // UEFI pool allocations are 8-byte aligned.
        // SAFETY: Caller guarantees `buf` satisfies `allocate_aligned`'s `# Safety`.
        unsafe { Self::allocate_aligned(state, size, 8, AllocKind::Pool, buf) }
    }

    /// # Safety
    ///
    /// If `buf.addr()` matches an active `inner_allocate_pool` allocation, no live references or
    /// subsequent accesses may use that allocation.
    unsafe fn inner_free_pool(state: &mut StubBootServicesState, buf: *mut c_void) -> efi_status {
        // SAFETY: Caller guarantees no live references remain if `buf.addr()` matches an active
        // `AllocKind::Pool` entry.
        unsafe { Self::inner_free_by_addr(state, buf.addr(), AllocKind::Pool) }
    }

    /// # Safety
    ///
    /// `dest` and `src` must be valid non-null pointers for `len` bytes.
    unsafe fn inner_copy_mem(dest: *mut c_void, src: *const c_void, len: usize) {
        assert!(!dest.is_null(), "CopyMem() should always supply a valid destination buffer");
        assert!(!src.is_null(), "CopyMem() should always supply a valid source buffer");
        // Use memmove() rather than memcpy(); the UEFI CopyMem() function supports
        // overlapping buffers.
        // SAFETY: Caller guarantees `src` and `dest` are valid for `len` bytes.
        unsafe {
            core::ptr::copy(src.cast::<u8>(), dest.cast::<u8>(), len);
        }
    }

    /// # Safety
    ///
    /// `buf` must be a valid non-null writable pointer for `len` bytes.
    unsafe fn inner_set_mem(buf: *mut c_void, len: usize, val: u8) {
        assert!(!buf.is_null(), "SetMem() should always supply a valid buffer");
        // SAFETY: Caller guarantees `buf` is writable for `len` bytes.
        unsafe {
            core::ptr::write_bytes(buf.cast::<u8>(), val, len);
        }
    }

    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`, and `interface`
    /// must be aligned and valid for writes of `*mut c_void`.
    unsafe fn inner_open_protocol(
        state: &mut StubBootServicesState,
        handle: efi_handle,
        protocol: *const efi_guid,
        interface: *mut *mut c_void,
        _agent_handle: efi_handle,
        _controller_handle: efi_handle,
        _attributes: u32,
    ) -> efi_status {
        if protocol.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: Caller guarantees non-null `protocol` is aligned and valid for reads.
        let req_guid = unsafe { *protocol };

        if let Some(pos) = state
            .open_expectations
            .as_slice()
            .iter()
            .position(|e| e.handle == handle && e.guid == req_guid)
        {
            let exp = state.open_expectations.remove(pos);
            if !interface.is_null() {
                // SAFETY: Caller guarantees non-null `interface` is aligned and valid for writes.
                unsafe {
                    *interface = exp.protocol;
                }
            }
            return EFI_SUCCESS;
        }

        for entry in state.default_protocols.as_slice() {
            if entry.handle == handle && entry.guid == req_guid {
                if !interface.is_null() {
                    // SAFETY: Caller guarantees non-null `interface` is aligned and valid for
                    // writes.
                    unsafe {
                        *interface = entry.protocol;
                    }
                }
                return EFI_SUCCESS;
            }
        }

        if state.has_open_expectations {
            panic!(
                "unexpected MockBootServices::OpenProtocol call for handle {handle:?}, protocol {req_guid:?}"
            );
        }
        if !state.default_protocols.is_empty() { EFI_NOT_FOUND } else { EFI_UNSUPPORTED }
    }

    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`.
    unsafe fn inner_close_protocol(
        state: &mut StubBootServicesState,
        handle: efi_handle,
        protocol: *const efi_guid,
        _agent_handle: efi_handle,
        _controller_handle: efi_handle,
    ) -> efi_status {
        if protocol.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: Caller guarantees non-null `protocol` is aligned and valid for reads.
        let req_guid = unsafe { *protocol };

        if let Some(pos) = state
            .close_expectations
            .as_slice()
            .iter()
            .position(|e| e.handle == handle && e.guid == req_guid)
        {
            let _ = state.close_expectations.remove(pos);
            return EFI_SUCCESS;
        }

        for entry in state.default_protocols.as_slice() {
            if entry.handle == handle && entry.guid == req_guid {
                return EFI_SUCCESS;
            }
        }

        if state.has_close_expectations {
            panic!(
                "unexpected MockBootServices::CloseProtocol call for handle {handle:?}, protocol {req_guid:?}"
            );
        }
        if !state.default_protocols.is_empty() { EFI_NOT_FOUND } else { EFI_UNSUPPORTED }
    }

    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`, and `interface`
    /// must be aligned and valid for writes of `*mut c_void`. If a custom `OpenProtocol` callback
    /// is installed, all arguments must satisfy its safety preconditions.
    unsafe fn dispatch_open_protocol(
        state: &RefCell<StubBootServicesState>,
        handle: efi_handle,
        protocol: *const efi_guid,
        interface: *mut *mut c_void,
        agent_handle: efi_handle,
        controller_handle: efi_handle,
        attributes: u32,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.open_protocol_cb,
            "OpenProtocol",
            |cb| cb(handle, protocol, interface, agent_handle, controller_handle, attributes),
            |s| {
                // SAFETY: Caller guarantees `protocol` and `interface` satisfy
                // `inner_open_protocol`'s `# Safety`.
                unsafe {
                    Self::inner_open_protocol(
                        s,
                        handle,
                        protocol,
                        interface,
                        agent_handle,
                        controller_handle,
                        attributes,
                    )
                }
            },
        )
    }

    /// # Safety
    ///
    /// If non-null, `protocol` must be aligned and valid for reads of `efi_guid`. If a custom
    /// `CloseProtocol` callback is installed, all arguments must satisfy its safety preconditions.
    unsafe fn dispatch_close_protocol(
        state: &RefCell<StubBootServicesState>,
        handle: efi_handle,
        protocol: *const efi_guid,
        agent_handle: efi_handle,
        controller_handle: efi_handle,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.close_protocol_cb,
            "CloseProtocol",
            |cb| cb(handle, protocol, agent_handle, controller_handle),
            |s| {
                // SAFETY: Caller guarantees `protocol` satisfies `inner_close_protocol`'s
                // `# Safety`.
                unsafe {
                    Self::inner_close_protocol(s, handle, protocol, agent_handle, controller_handle)
                }
            },
        )
    }

    fn dispatch_locate_protocol(
        state: &RefCell<StubBootServicesState>,
        protocol: *const efi_guid,
        registration: *mut c_void,
        interface: *mut *mut c_void,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.locate_protocol_cb,
            "LocateProtocol",
            |cb| cb(protocol, registration, interface),
            |_| EFI_UNSUPPORTED,
        )
    }

    efiapi_fn! {
        unsafe fn allocate_pages_trampoline(
            r#type: efi_allocate_type,
            memory_type: efi_memory_type,
            pages: usize,
            memory: *mut efi_physical_addr,
        ) -> efi_status {
            wrap(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `memory` satisfies
                // `inner_allocate_pages`'s `# Safety`.
                unsafe { Self::inner_allocate_pages(state, r#type, memory_type, pages, memory) }
            })
        }

        unsafe fn free_pages_trampoline(
            memory: efi_physical_addr,
            pages: usize,
        ) -> efi_status {
            wrap(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `memory` satisfies
                // `inner_free_pages`'s `# Safety`.
                unsafe { Self::inner_free_pages(state, memory, pages) }
            })
        }

        unsafe fn get_memory_map_trampoline(
            _memory_map_size: *mut usize,
            _memory_map: *mut efi_memory_descriptor,
            _map_key: *mut usize,
            _descriptor_size: *mut usize,
            _descriptor_version: *mut u32,
        ) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn allocate_pool_trampoline(
            pool_type: efi_memory_type,
            size: usize,
            buf: *mut *mut c_void,
        ) -> efi_status {
            wrap(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `buf` satisfies
                // `inner_allocate_pool`'s `# Safety`.
                unsafe { Self::inner_allocate_pool(state, pool_type, size, buf) }
            })
        }

        unsafe fn free_pool_trampoline(buf: *mut c_void) -> efi_status {
            wrap(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `buf` satisfies
                // `inner_free_pool`'s `# Safety`.
                unsafe { Self::inner_free_pool(state, buf) }
            })
        }

        unsafe fn create_event_trampoline(
            _type: u32,
            _notify_tpl: efi_tpl,
            _notify_function: efi_event_notify,
            _notify_context: *mut c_void,
            _event: *mut efi_event,
        ) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn set_timer_trampoline(
            _event: efi_event,
            _type: efi_timer_delay,
            _trigger_time: u64,
        ) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn close_event_trampoline(_event: efi_event) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn check_event_trampoline(_event: efi_event) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn locate_handle_trampoline(
            _search_type: efi_locate_search_type,
            _protocol: *const efi_guid,
            _search_key: *mut c_void,
            _buffer_size: *mut usize,
            _buffer: *mut efi_handle,
        ) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn open_protocol_trampoline(
            handle: efi_handle,
            protocol: *const efi_guid,
            interface: *mut *mut c_void,
            agent_handle: efi_handle,
            controller_handle: efi_handle,
            attributes: u32,
        ) -> efi_status {
            wrap_state(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees EFI pointer arguments
                // satisfy `dispatch_open_protocol`'s `# Safety`.
                unsafe {
                    Self::dispatch_open_protocol(
                        state,
                        handle,
                        protocol,
                        interface,
                        agent_handle,
                        controller_handle,
                        attributes,
                    )
                }
            })
        }

        unsafe fn close_protocol_trampoline(
            handle: efi_handle,
            protocol: *const efi_guid,
            agent_handle: efi_handle,
            controller_handle: efi_handle,
        ) -> efi_status {
            wrap_state(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees EFI pointer arguments
                // satisfy `dispatch_close_protocol`'s `# Safety`.
                unsafe {
                    Self::dispatch_close_protocol(
                        state,
                        handle,
                        protocol,
                        agent_handle,
                        controller_handle,
                    )
                }
            })
        }

        unsafe fn locate_handle_buffer_trampoline(
            _search_type: efi_locate_search_type,
            _protocol: *const efi_guid,
            _search_key: *mut c_void,
            _no_handles: *mut usize,
            _buffer: *mut *mut efi_handle,
        ) -> efi_status {
            wrap(|_| EFI_UNSUPPORTED)
        }

        unsafe fn locate_protocol_trampoline(
            protocol: *const efi_guid,
            registration: *mut c_void,
            interface: *mut *mut c_void,
        ) -> efi_status {
            wrap_state(|state| {
                Self::dispatch_locate_protocol(state, protocol, registration, interface)
            })
        }

        unsafe fn copy_mem_trampoline(dest: *mut c_void, src: *const c_void, len: usize) -> () {
            wrap_void(|_| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `dest`, `src`, and `len`
                // satisfy `inner_copy_mem`'s `# Safety`.
                unsafe {
                    Self::inner_copy_mem(dest, src, len);
                }
            });
        }

        unsafe fn set_mem_trampoline(buffer: *mut c_void, size: usize, value: u8) -> () {
            wrap_void(|_| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees `buffer`, `size`, and
                // `value` satisfy `inner_set_mem`'s `# Safety`.
                unsafe {
                    Self::inner_set_mem(buffer, size, value);
                }
            });
        }
    }
}

impl Default for StubBootServices {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StubBootServices {
    fn drop(&mut self) {
        set_active_stub(core::ptr::null_mut());
        // SAFETY: `self.inner` was allocated via `Box::into_raw` in `Self::new`, is uniquely
        // owned by `self`, and `ACTIVE_STUB` has been cleared so no trampoline can access it.
        let inner = unsafe { Box::from_raw(self.inner.as_ptr()) };
        let allocations = inner.state.into_inner().pool_allocations;
        for (_addr, (raw, layout, _kind)) in allocations {
            // SAFETY: Every `(raw, layout, _)` entry in `pool_allocations` was allocated via
            // `std::alloc::alloc(layout)` with preserved provenance and has not yet been freed.
            // Per the documented lifetime contract on `StubBootServices`, `allocate_pool`, and
            // `allocate_pages`, callers must not retain live references or access any unfreed
            // allocation once `self` is dropped.
            unsafe {
                dealloc(raw, layout);
            }
        }
        crate::resume_pending_trampoline_panic();
    }
}

/// Wraps [`StubBootServices`] to mock out methods and protocol expectations.
///
/// This will likely be the most common way to test boot services, while [`StubBootServices`]
/// remains available for direct use.
///
/// Exposes callbacks for `OpenProtocol`, `CloseProtocol`, and `LocateProtocol`. Remaining table
/// entries return `EFI_UNSUPPORTED`. Unconsumed expectations registered with `expect_*` are
/// verified automatically on [`Drop`] (when not already unwinding) or explicitly via
/// [`MockBootServices::verify`].
pub struct MockBootServices {
    stub: StubBootServices,
}

impl MockBootServices {
    /// Creates a new `MockBootServices` instance.
    ///
    /// # Panics
    ///
    /// Panics if another [`StubBootServices`] or `MockBootServices` is already active on the
    /// current thread.
    pub fn new() -> Self {
        Self { stub: StubBootServices::new() }
    }

    /// Returns a pointer to the underlying `efi_boot_services` table.
    pub fn services(&mut self) -> *mut efi_boot_services {
        self.stub.services()
    }

    /// Registers an expectation for protocol opening and closing.
    ///
    /// This sets up expectations for the most common case, where a protocol is successfully opened
    /// and closed. See below for variants that open or close only. When multiple expectations
    /// share the same `(handle, guid)`, they are matched in FIFO order (oldest first, unlike gmock
    /// LIFO order).
    ///
    /// Currently `agent_handle`, `controller_handle`, and `attributes` parameters to
    /// `OpenProtocol()`/`CloseProtocol()` are not checked and can be anything.
    ///
    /// * `handle`: expected handle.
    /// * `guid`: expected protocol GUID.
    /// * `protocol`: the protocol table to copy out from `OpenProtocol()`.
    pub fn expect_protocol(&mut self, handle: efi_handle, guid: efi_guid, protocol: *mut c_void) {
        self.expect_open_protocol(handle, guid, protocol);
        self.expect_close_protocol(handle, guid);
    }

    /// Registers an expectation for protocol opening only.
    ///
    /// Used less commonly, in cases like helper functions opening a protocol and returning it to
    /// the caller rather than closing it. Multiple expectations for the same `(handle, guid)` are
    /// matched in FIFO order (oldest first, unlike gmock LIFO order). Once any `OpenProtocol`
    /// expectation has been registered, an unmatched or extra `OpenProtocol` call (that also does
    /// not match a default protocol) panics.
    pub fn expect_open_protocol(
        &mut self,
        handle: efi_handle,
        guid: efi_guid,
        protocol: *mut c_void,
    ) {
        crate::resume_pending_trampoline_panic();
        let mut state = self.stub.state().borrow_mut();
        state.has_open_expectations = true;
        state.open_expectations.push(OpenExpectation { handle, guid, protocol });
    }

    /// Registers an expectation for protocol closing only.
    ///
    /// Multiple expectations for the same `(handle, guid)` are matched in FIFO order (oldest
    /// first, unlike gmock LIFO order). Once any `CloseProtocol` expectation has been registered,
    /// an unmatched or extra `CloseProtocol` call (that also does not match a default protocol)
    /// panics.
    pub fn expect_close_protocol(&mut self, handle: efi_handle, guid: efi_guid) {
        crate::resume_pending_trampoline_panic();
        let mut state = self.stub.state().borrow_mut();
        state.has_close_expectations = true;
        state.close_expectations.push(CloseExpectation { handle, guid });
    }

    /// Registers default `OpenProtocol` and `CloseProtocol` behavior for `(handle, guid)` without
    /// requiring a specific call count.
    ///
    /// Re-registering the same `(handle, guid)` updates its protocol pointer in place. Does not
    /// affect `LocateProtocol`, matching C++ `MockBootServices::SetDefaultProtocol`. When default
    /// protocols exist and no expectation was registered for a method, unmatched `OpenProtocol`
    /// and `CloseProtocol` calls return `EFI_NOT_FOUND`.
    pub fn set_default_protocol(
        &mut self,
        handle: efi_handle,
        guid: efi_guid,
        protocol: *mut c_void,
    ) {
        crate::resume_pending_trampoline_panic();
        let mut state = self.stub.state().borrow_mut();
        if let Some(entry) =
            state.default_protocols.iter_mut().find(|e| e.handle == handle && e.guid == guid)
        {
            entry.protocol = protocol;
        } else {
            state.default_protocols.push(DefaultProtocolEntry { handle, guid, protocol });
        }
    }

    /// Installs a custom callback for `OpenProtocol`.
    ///
    /// While installed, `cb` takes precedence over queued expectations and default protocols, so
    /// expectations registered alongside `cb` are not consumed and fail verification on [`Drop`].
    ///
    /// Callers invoking `OpenProtocol` through the EFI table or [`StubBootServices::open_protocol`]
    /// are responsible for satisfying any raw-pointer preconditions of `cb`. `cb` must not drop
    /// this `MockBootServices` while executing.
    pub fn on_open_protocol(
        &mut self,
        cb: impl FnMut(
            efi_handle,
            *const efi_guid,
            *mut *mut c_void,
            efi_handle,
            efi_handle,
            u32,
        ) -> efi_status
        + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().open_protocol_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `OpenProtocol` callback installed by [`Self::on_open_protocol`].
    pub fn clear_open_protocol(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().open_protocol_cb,
            CbState::Empty,
        );
        drop(old);
    }

    /// Installs a custom callback for `CloseProtocol`.
    ///
    /// While installed, `cb` takes precedence over queued expectations and default protocols, so
    /// expectations registered alongside `cb` are not consumed and fail verification on [`Drop`].
    ///
    /// Callers invoking `CloseProtocol` through the EFI table or
    /// [`StubBootServices::close_protocol`] are responsible for satisfying any raw-pointer
    /// preconditions of `cb`. `cb` must not drop this `MockBootServices` while executing.
    pub fn on_close_protocol(
        &mut self,
        cb: impl FnMut(efi_handle, *const efi_guid, efi_handle, efi_handle) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().close_protocol_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `CloseProtocol` callback installed by [`Self::on_close_protocol`].
    pub fn clear_close_protocol(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().close_protocol_cb,
            CbState::Empty,
        );
        drop(old);
    }

    /// Installs a custom callback for `LocateProtocol`.
    ///
    /// While installed, `cb` overrides the default `EFI_UNSUPPORTED` behavior.
    ///
    /// Callers invoking `LocateProtocol` through the EFI table or
    /// [`StubBootServices::locate_protocol`] are responsible for satisfying any raw-pointer
    /// preconditions of `cb`. `cb` must not drop this `MockBootServices` while executing.
    pub fn on_locate_protocol(
        &mut self,
        cb: impl FnMut(*const efi_guid, *mut c_void, *mut *mut c_void) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().locate_protocol_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `LocateProtocol` callback installed by [`Self::on_locate_protocol`].
    pub fn clear_locate_protocol(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().locate_protocol_cb,
            CbState::Empty,
        );
        drop(old);
    }

    /// Panics if any trampoline failure is pending or any queued `OpenProtocol` or `CloseProtocol`
    /// expectation was not consumed.
    ///
    /// Also invoked automatically in [`Drop`] when the current thread is not already unwinding.
    pub fn verify(&self) {
        crate::resume_pending_trampoline_panic();
        let state = self.stub.state().borrow();
        let remaining_open = state.open_expectations.len();
        let remaining_close = state.close_expectations.len();
        assert!(
            remaining_open == 0 && remaining_close == 0,
            "MockBootServices has {remaining_open} unconsumed OpenProtocol and {remaining_close} unconsumed CloseProtocol expectation(s)"
        );
    }
}

impl Drop for MockBootServices {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.verify();
        }
    }
}

impl Default for MockBootServices {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use efi::{EFI_BLOCK_IO_PROTOCOL_GUID, EFI_TIMEOUT, efi_block_io_protocol};

    use super::*;

    const TEST_HANDLE: efi_handle = core::ptr::without_provenance_mut(0x10);

    /// Creating a second is OK as long as the first has gone out of scope.
    #[test]
    fn test_create_twice() {
        {
            let _stub = StubBootServices::new();
        }
        let _stub = StubBootServices::new();
    }

    /// Creating a second while the first is still up is a fatal error.
    #[test]
    #[should_panic(expected = "ERROR: cannot create multiple StubBootService objects - exiting")]
    fn test_create_duplicate() {
        let _stub1 = StubBootServices::new();
        let _stub2 = StubBootServices::new();
    }

    #[test]
    fn test_allocate_and_free_pool() {
        let mut stub = StubBootServices::new();
        const POOL_SIZE: usize = 16;

        let services = stub.services();
        let mut memory: *mut c_void = core::ptr::null_mut();
        // SAFETY: `services` and `memory` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).AllocatePool.unwrap())(
                    efi_memory_type::EfiConventionalMemory,
                    POOL_SIZE,
                    &mut memory,
                )
            );
            assert!(!memory.is_null());

            // Make sure we initialized the memory to something nonzero.
            for i in 0..POOL_SIZE {
                assert_ne!(0, *memory.cast::<u8>().add(i));
            }

            assert_eq!(EFI_SUCCESS, ((*services).FreePool.unwrap())(memory));
        }
    }

    #[test]
    fn test_allocate_and_free_pages() {
        let mut stub = StubBootServices::new();
        let services = stub.services();
        let mut addr: efi_physical_addr = 0;
        // SAFETY: `services` and `addr` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).AllocatePages.unwrap())(
                    efi_allocate_type::AllocateAnyPages,
                    efi_memory_type::EfiConventionalMemory,
                    2,
                    &mut addr,
                )
            );
            assert_ne!(0, addr);
            assert_eq!(0, (addr as usize) % MEMORY_PAGE_SIZE);
            // Mismatched `FreePool` must not free a page allocation.
            assert_eq!(
                EFI_INVALID_PARAMETER,
                ((*services).FreePool.unwrap())(core::ptr::with_exposed_provenance_mut(
                    addr as usize
                ))
            );
            // Mismatched page count must fail without freeing the allocation.
            assert_eq!(EFI_INVALID_PARAMETER, ((*services).FreePages.unwrap())(addr, 1));
            assert_eq!(EFI_SUCCESS, ((*services).FreePages.unwrap())(addr, 2));

            // Zero-page allocation checks exact page count too.
            let mut zero_addr: efi_physical_addr = 0;
            assert_eq!(
                EFI_SUCCESS,
                ((*services).AllocatePages.unwrap())(
                    efi_allocate_type::AllocateAnyPages,
                    efi_memory_type::EfiConventionalMemory,
                    0,
                    &mut zero_addr,
                )
            );
            assert_eq!(EFI_INVALID_PARAMETER, ((*services).FreePages.unwrap())(zero_addr, 1));
            assert_eq!(EFI_SUCCESS, ((*services).FreePages.unwrap())(zero_addr, 0));
        }
    }

    #[test]
    fn test_expect_protocol() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut protocol = efi_block_io_protocol::default();
        let protocol_ptr = (&raw mut protocol).cast::<c_void>();

        let mut mock = MockBootServices::new();
        mock.expect_protocol(TEST_HANDLE, GUID, protocol_ptr);
        let services = mock.services();

        let mut protocol_out: *mut c_void = core::ptr::null_mut();
        // SAFETY: `services`, `GUID`, and `protocol_out` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut protocol_out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            assert_eq!(protocol_out, protocol_ptr);
            assert_eq!(
                EFI_SUCCESS,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
        }
        mock.verify();
    }

    #[test]
    fn test_expect_open_protocol() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut protocol = efi_block_io_protocol::default();
        let protocol_ptr = (&raw mut protocol).cast::<c_void>();

        let mut mock = MockBootServices::new();
        mock.expect_open_protocol(TEST_HANDLE, GUID, protocol_ptr);
        let services = mock.services();

        let mut protocol_out: *mut c_void = core::ptr::null_mut();
        // SAFETY: `services`, `GUID`, and `protocol_out` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut protocol_out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
        }
        assert_eq!(protocol_out, protocol_ptr);
        mock.verify();
    }

    #[test]
    fn test_expect_close_protocol() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;

        let mut mock = MockBootServices::new();
        mock.expect_close_protocol(TEST_HANDLE, GUID);
        let services = mock.services();

        // SAFETY: `services` and `GUID` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
        }
        mock.verify();
    }

    #[test]
    fn test_set_default_protocol_replaces_existing() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut proto1 = efi_block_io_protocol::default();
        let mut proto2 = efi_block_io_protocol::default();
        let ptr1 = (&raw mut proto1).cast::<c_void>();
        let ptr2 = (&raw mut proto2).cast::<c_void>();

        let mut mock = MockBootServices::new();
        mock.set_default_protocol(TEST_HANDLE, GUID, ptr1);
        mock.set_default_protocol(TEST_HANDLE, GUID, ptr2);
        let services = mock.services();

        let mut out: *mut c_void = core::ptr::null_mut();
        // SAFETY: `services`, `GUID`, and `out` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*services).OpenProtocol.unwrap())(
                TEST_HANDLE,
                &GUID,
                &mut out,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                0,
            )
        });
        assert_eq!(ptr2, out);
    }

    #[test]
    fn test_locate_protocol_and_reentrant_callback() {
        const PROTOCOL_GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut protocol: *mut c_void = core::ptr::null_mut();

        let mut mock = MockBootServices::new();
        mock.on_locate_protocol(|guid, _reg, _intf| {
            // SAFETY: `guid` is valid in this test.
            assert_eq!(PROTOCOL_GUID, unsafe { *guid });
            // Re-entrantly invoke `AllocatePool` and `FreePool` via the active stub.
            let mut buf: *mut c_void = core::ptr::null_mut();
            // SAFETY: `buf` is a valid stack pointer.
            assert_eq!(EFI_SUCCESS, unsafe {
                StubBootServices::allocate_pool_trampoline(
                    efi_memory_type::EfiConventionalMemory,
                    8,
                    &mut buf,
                )
            });
            // SAFETY: `buf` was just allocated by `allocate_pool_trampoline`.
            assert_eq!(EFI_SUCCESS, unsafe { StubBootServices::free_pool_trampoline(buf) });
            EFI_TIMEOUT
        });
        let services = mock.services();

        // SAFETY: `services`, `PROTOCOL_GUID`, and `protocol` are valid.
        assert_eq!(EFI_TIMEOUT, unsafe {
            ((*services).LocateProtocol.unwrap())(
                &PROTOCOL_GUID,
                core::ptr::null_mut(),
                &mut protocol,
            )
        });
        mock.clear_locate_protocol();
        // SAFETY: `services`, `PROTOCOL_GUID`, and `protocol` are valid.
        assert_eq!(EFI_UNSUPPORTED, unsafe {
            ((*services).LocateProtocol.unwrap())(
                &PROTOCOL_GUID,
                core::ptr::null_mut(),
                &mut protocol,
            )
        });
    }

    #[test]
    fn test_open_and_close_protocol_callbacks_capture_and_clear() {
        use core::cell::Cell;
        use std::rc::Rc;

        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let open_calls = Rc::new(Cell::new(0usize));
        let close_calls = Rc::new(Cell::new(0usize));
        let open_count = Rc::clone(&open_calls);
        let close_count = Rc::clone(&close_calls);

        let mut mock = MockBootServices::new();
        mock.on_open_protocol(move |handle, guid, _intf, _agent, _ctrl, _attrs| {
            assert_eq!(TEST_HANDLE, handle);
            // SAFETY: `guid` is valid in this test.
            assert_eq!(GUID, unsafe { *guid });
            open_count.set(open_count.get() + 1);
            EFI_TIMEOUT
        });
        mock.on_close_protocol(move |handle, guid, _agent, _ctrl| {
            assert_eq!(TEST_HANDLE, handle);
            // SAFETY: `guid` is valid in this test.
            assert_eq!(GUID, unsafe { *guid });
            close_count.set(close_count.get() + 1);
            EFI_TIMEOUT
        });
        let services = mock.services();
        let mut out: *mut c_void = core::ptr::null_mut();

        // SAFETY: `services`, `GUID`, and `out` are valid.
        unsafe {
            assert_eq!(
                EFI_TIMEOUT,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            assert_eq!(
                EFI_TIMEOUT,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
        }
        assert_eq!(1, open_calls.get());
        assert_eq!(1, close_calls.get());

        mock.clear_open_protocol();
        mock.clear_close_protocol();
        // SAFETY: `services`, `GUID`, and `out` are valid.
        unsafe {
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
        }
    }

    #[test]
    #[should_panic(expected = "re-entrant MockBootServices::LocateProtocol call")]
    fn test_reentrant_same_callback_panics() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut mock = MockBootServices::new();
        mock.on_locate_protocol(|guid, reg, intf| {
            // SAFETY: Arguments are valid for this test's re-entrant call.
            unsafe { StubBootServices::locate_protocol_trampoline(guid, reg, intf) }
        });
        let services = mock.services();
        let mut out: *mut c_void = core::ptr::null_mut();
        // SAFETY: `services`, `GUID`, and `out` are valid.
        let status = unsafe {
            ((*services).LocateProtocol.unwrap())(&GUID, core::ptr::null_mut(), &mut out)
        };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    fn test_default_protocol_close_and_unmatched_statuses() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        const OTHER_HANDLE: efi_handle = core::ptr::without_provenance_mut(0x20);
        let mut proto = efi_block_io_protocol::default();
        let ptr = (&raw mut proto).cast::<c_void>();
        let mut out: *mut c_void = core::ptr::null_mut();

        let mut mock = MockBootServices::new();
        let services = mock.services();

        // Without defaults or expectations, all three return `EFI_UNSUPPORTED`.
        // SAFETY: `services`, `GUID`, and `out` are valid.
        unsafe {
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).LocateProtocol.unwrap())(&GUID, core::ptr::null_mut(), &mut out)
            );
        }

        // With a default registered, matching open/close succeed, unmatched return
        // `EFI_NOT_FOUND`, and `LocateProtocol` remains `EFI_UNSUPPORTED`.
        mock.set_default_protocol(TEST_HANDLE, GUID, ptr);
        // SAFETY: `services`, `GUID`, and `out` are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
            assert_eq!(
                EFI_NOT_FOUND,
                ((*services).OpenProtocol.unwrap())(
                    OTHER_HANDLE,
                    &GUID,
                    &mut out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            assert_eq!(
                EFI_NOT_FOUND,
                ((*services).CloseProtocol.unwrap())(
                    OTHER_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).LocateProtocol.unwrap())(&GUID, core::ptr::null_mut(), &mut out)
            );
        }
    }

    #[test]
    #[should_panic(expected = "unexpected MockBootServices::OpenProtocol call")]
    fn test_unexpected_extra_open_protocol_panics() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut proto = efi_block_io_protocol::default();
        let ptr = (&raw mut proto).cast::<c_void>();
        let mut out: *mut c_void = core::ptr::null_mut();

        let mut mock = MockBootServices::new();
        mock.expect_open_protocol(TEST_HANDLE, GUID, ptr);
        let services = mock.services();

        // SAFETY: `services`, `GUID`, and `out` are valid.
        let status = unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).OpenProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    &mut out,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            );
            ((*services).OpenProtocol.unwrap())(
                TEST_HANDLE,
                &GUID,
                &mut out,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                0,
            )
        };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "unexpected MockBootServices::CloseProtocol call")]
    fn test_unexpected_extra_close_protocol_panics() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut mock = MockBootServices::new();
        mock.expect_close_protocol(TEST_HANDLE, GUID);
        let services = mock.services();

        // SAFETY: `services` and `GUID` are valid.
        let status = unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).CloseProtocol.unwrap())(
                    TEST_HANDLE,
                    &GUID,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            );
            ((*services).CloseProtocol.unwrap())(
                TEST_HANDLE,
                &GUID,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "unconsumed OpenProtocol")]
    fn test_unconsumed_expectation_panics_on_drop() {
        const GUID: efi_guid = EFI_BLOCK_IO_PROTOCOL_GUID;
        let mut mock = MockBootServices::new();
        mock.expect_open_protocol(TEST_HANDLE, GUID, core::ptr::null_mut());
    }

    #[test]
    fn test_copy_mem_and_set_mem() {
        let mut stub = StubBootServices::new();
        let services = stub.services();
        let mut buf = [0u8, 1, 2, 3, 4, 5];

        // SAFETY: `services` and sub-ranges of `buf` are valid.
        unsafe {
            // Overlapping forward copy (`memmove` semantics).
            ((*services).CopyMem.unwrap())(
                buf.as_mut_ptr().add(2).cast::<c_void>(),
                buf.as_ptr().cast::<c_void>(),
                4,
            );
            assert_eq!([0, 1, 0, 1, 2, 3], buf);

            ((*services).SetMem.unwrap())(buf.as_mut_ptr().add(1).cast::<c_void>(), 3, 0xAB);
            assert_eq!([0, 0xAB, 0xAB, 0xAB, 2, 3], buf);
        }
    }

    #[test]
    #[should_panic(expected = "CopyMem() should always supply a valid destination buffer")]
    fn test_copy_mem_null_dest_panics_on_drop() {
        let mut stub = StubBootServices::new();
        let services = stub.services();
        let src = [1u8; 4];
        // SAFETY: Passing null `dest` triggers the assertion before any memory access.
        unsafe {
            ((*services).CopyMem.unwrap())(core::ptr::null_mut(), src.as_ptr().cast::<c_void>(), 0);
        }
    }

    #[test]
    #[should_panic(expected = "SetMem() should always supply a valid buffer")]
    fn test_set_mem_null_buf_panics_on_accessor() {
        let mut stub = StubBootServices::new();
        let services = stub.services();
        // SAFETY: Passing null `buf` triggers the assertion before any memory access.
        unsafe {
            ((*services).SetMem.unwrap())(core::ptr::null_mut(), 0, 0);
        }
        let _ = stub.services();
    }
}
