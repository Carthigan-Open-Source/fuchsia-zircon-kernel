// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `StubRuntimeServices` and `MockRuntimeServices` implementations for UEFI unit testing.

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::boxed::Box;
use std::vec::Vec;

use efi::{
    EFI_BUFFER_TOO_SMALL, EFI_INVALID_PARAMETER, EFI_NOT_FOUND, EFI_NOT_READY, EFI_SUCCESS,
    EFI_UNSUPPORTED, EfiString, INVALID_VARIABLE_NAME, Variable, VariableId, char16_t,
    efi_capsule_header, efi_guid, efi_memory_descriptor, efi_physical_addr, efi_reset_type,
    efi_runtime_services, efi_status, efi_time, efi_time_capabilities,
};

use crate::efiapi_fn;

/// Safe `length()` implementation. Returns number of elements before `u'\0'` or `max_len`.
///
/// # Safety
///
/// If `max_len > 0` and `str` is non-null, `str` must be aligned for `char16_t` and initialized
/// and readable up to and including the first `0` element (or `max_len` elements if none is `0`).
unsafe fn str_n_length(str: *const char16_t, max_len: usize) -> usize {
    if max_len == 0 || str.is_null() {
        return 0;
    }
    let mut len = 0;
    while len < max_len {
        // SAFETY: Caller guarantees `str` is aligned and initialized up to the first NUL element
        // or `max_len` elements. Scanning element-by-element avoids reading uninitialized trailing
        // buffer capacity past the NUL terminator.
        if unsafe { *str.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    len
}

/// Constructs an [`EfiString`] from a NUL-terminated `char16_t` pointer.
///
/// # Safety
///
/// `str` must be non-null, aligned for `char16_t`, and point to a NUL-terminated `char16_t`
/// string.
unsafe fn efi_string_from_cstr16(str: *const char16_t) -> EfiString {
    let mut len = 0;
    // SAFETY: Caller guarantees `str` is aligned and NUL-terminated.
    while unsafe { *str.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `str` is non-null, aligned, and valid for `len` initialized `char16_t` elements.
    EfiString::from_utf16(unsafe { core::slice::from_raw_parts(str, len) })
}

enum CbState<T: ?Sized> {
    Empty,
    Installed(Box<T>),
    Running,
}

type GetVariableCallback =
    dyn FnMut(*mut char16_t, *mut efi_guid, *mut u32, *mut usize, *mut c_void) -> efi_status;
type SetVariableCallback =
    dyn FnMut(*mut char16_t, *mut efi_guid, u32, usize, *const c_void) -> efi_status;
type GetNextVariableNameCallback =
    dyn FnMut(*mut usize, *mut char16_t, *mut efi_guid) -> efi_status;
type QueryVariableInfoCallback = dyn FnMut(u32, *mut u64, *mut u64, *mut u64) -> efi_status;

struct StubRuntimeServicesState {
    vars: Option<Vec<Variable>>,
    var_it: usize,
    get_variable_cb: CbState<GetVariableCallback>,
    set_variable_cb: CbState<SetVariableCallback>,
    get_next_variable_name_cb: CbState<GetNextVariableNameCallback>,
    query_variable_info_cb: CbState<QueryVariableInfoCallback>,
}

struct StubRuntimeServicesInner {
    services: efi_runtime_services,
    state: RefCell<StubRuntimeServicesState>,
}

// We need to stash the global StubRuntimeServices object here since there's
// no "self" parameter to any of these functions.
std::thread_local! {
    static ACTIVE_STUB: core::cell::Cell<*mut StubRuntimeServicesInner> =
        const { core::cell::Cell::new(core::ptr::null_mut()) };
}

fn get_active_stub() -> *mut StubRuntimeServicesInner {
    ACTIVE_STUB.with(|cell| cell.get())
}

fn set_active_stub(ptr: *mut StubRuntimeServicesInner) {
    ACTIVE_STUB.with(|cell| cell.set(ptr));
}

/// Returns `EFI_UNSUPPORTED` when a stub is active on the current thread, or `EFI_NOT_READY`
/// after it has been dropped, without borrowing `state`.
fn unsupported_if_active() -> efi_status {
    if get_active_stub().is_null() { EFI_NOT_READY } else { EFI_UNSUPPORTED }
}

/// Runs `func` with the active thread-local stub's state cell, or returns `EFI_NOT_READY` if no
/// stub is currently live.
fn wrap_state(func: impl FnOnce(&RefCell<StubRuntimeServicesState>) -> efi_status) -> efi_status {
    let active = get_active_stub();
    if active.is_null() {
        // Someone held onto the underlying function table after deleting
        // the parent StubRuntimeServices.
        return EFI_NOT_READY;
    }
    // SAFETY: `active` points to the live `StubRuntimeServicesInner` for this thread, and we only
    // access the disjoint `state` `RefCell` field (never touching `services`).
    func(unsafe { &(*active).state })
}

/// Moves an installed callback out of `slot` and marks it `Running` while invoking `call`, or
/// invokes `fallback` with the mutable state guard when the slot is `Empty`.
///
/// Releases the `RefCell` borrow before invoking `call` so callbacks can re-entrantly invoke other
/// runtime services. A re-entrant call to the same method while `Running` panics (caught by
/// `efiapi_fn!` on trampoline paths). Re-entrant replacement or clearing via `on_*` or `clear_*`
/// is preserved when `call` returns or unwinds.
fn dispatch_cb<T: ?Sized>(
    state: &RefCell<StubRuntimeServicesState>,
    slot: fn(&mut StubRuntimeServicesState) -> &mut CbState<T>,
    method: &'static str,
    call: impl FnOnce(&mut T) -> efi_status,
    fallback: impl FnOnce(&mut StubRuntimeServicesState) -> efi_status,
) -> efi_status {
    let cb = {
        let mut guard = state.borrow_mut();
        let entry = slot(&mut guard);
        match core::mem::replace(entry, CbState::Empty) {
            CbState::Empty => return fallback(&mut guard),
            CbState::Running => {
                *entry = CbState::Running;
                panic!("re-entrant MockRuntimeServices::{method} call");
            }
            CbState::Installed(cb) => {
                *entry = CbState::Running;
                cb
            }
        }
    };
    struct Restore<'a, T: ?Sized> {
        state: &'a RefCell<StubRuntimeServicesState>,
        slot: fn(&mut StubRuntimeServicesState) -> &mut CbState<T>,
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
                        "StubRuntimeServices state unexpectedly borrowed while restoring callback",
                    );
                }
            }
        }
    }
    let mut restore = Restore { state, slot, cb: Some(cb) };
    call(restore.cb.as_deref_mut().unwrap())
}

/// Runtime services EFI stubs.
///
/// The runtime services EFI table is complicated enough that it would be difficult to fake out all
/// the APIs properly. Instead, we provide these stubs to allow tests to easily mock out the
/// functionality they need.
///
/// Some of the more trivial functionality is implemented, and tests that need custom callbacks
/// can use [`MockRuntimeServices`].
pub struct StubRuntimeServices {
    inner: NonNull<StubRuntimeServicesInner>,
}

impl StubRuntimeServices {
    /// Creates a new `StubRuntimeServices` instance.
    ///
    /// IMPORTANT: only ONE `StubRuntimeServices` can exist at a time. Since this is intended to be
    /// a global singleton in EFI this shouldn't be a problem, but if a test does attempt to create
    /// a second it will cause a panic.
    pub fn new() -> Self {
        if !get_active_stub().is_null() {
            // We cannot support multiple StubRuntimeServices due to the global singleton
            // nature. Rather than causing hard-to-debug test behavior here, just fail
            // loudly and immediately.
            panic!("ERROR: cannot create multiple StubRuntimeService objects - exiting");
        }

        let mut services = efi_runtime_services::default();
        services.GetTime = Some(Self::get_time_trampoline);
        services.SetTime = Some(Self::set_time_trampoline);
        services.GetWakeupTime = Some(Self::get_wakeup_time_trampoline);
        services.SetWakeupTime = Some(Self::set_wakeup_time_trampoline);
        services.SetVirtualAddressMap = Some(Self::set_virtual_address_map_trampoline);
        services.ConvertPointer = Some(Self::convert_pointer_trampoline);
        services.GetVariable = Some(Self::get_variable_trampoline);
        services.GetNextVariableName = Some(Self::get_next_variable_name_trampoline);
        services.SetVariable = Some(Self::set_variable_trampoline);
        services.GetNextHighMonotonicCount = Some(Self::get_next_high_monotonic_count_trampoline);
        services.ResetSystem = Some(Self::reset_system_trampoline);
        services.UpdateCapsule = Some(Self::update_capsule_trampoline);
        services.QueryCapsuleCapabilities = Some(Self::query_capsule_capabilities_trampoline);
        services.QueryVariableInfo = Some(Self::query_variable_info_trampoline);

        let inner = NonNull::new(Box::into_raw(Box::new(StubRuntimeServicesInner {
            services,
            state: RefCell::new(StubRuntimeServicesState {
                vars: None,
                var_it: 0,
                get_variable_cb: CbState::Empty,
                set_variable_cb: CbState::Empty,
                get_next_variable_name_cb: CbState::Empty,
                query_variable_info_cb: CbState::Empty,
            }),
        })))
        .expect("Box::into_raw is non-null");

        set_active_stub(inner.as_ptr());
        Self { inner }
    }

    fn state(&self) -> &RefCell<StubRuntimeServicesState> {
        // SAFETY: `self.inner` points to a live `StubRuntimeServicesInner` owned by `self`, and we
        // only borrow the disjoint `state` field (never touching `services`).
        unsafe { &(*self.inner.as_ptr()).state }
    }

    /// Returns a pointer to the underlying `efi_runtime_services` struct.
    pub fn services(&mut self) -> *mut efi_runtime_services {
        crate::resume_pending_trampoline_panic();
        // SAFETY: `self.inner` points to a live `StubRuntimeServicesInner` owned by `self`. Taking
        // a raw pointer directly to the `services` field avoids creating
        // `&mut StubRuntimeServicesInner` and keeps the pointer valid across trampoline calls.
        unsafe { &raw mut (*self.inner.as_ptr()).services }
    }

    /// Populates the internal variable list with `vars` for `GetVariable` and
    /// `GetNextVariableName`.
    pub fn set_variables(&mut self, vars: impl IntoIterator<Item = Variable>) {
        crate::resume_pending_trampoline_panic();
        let list: Vec<_> = vars.into_iter().collect();
        let end = list.len();
        let mut state = self.state().borrow_mut();
        state.vars = Some(list);
        state.var_it = end;
    }

    /// Resets the internal variable list.
    pub fn unset_variables(&mut self) {
        crate::resume_pending_trampoline_panic();
        let mut state = self.state().borrow_mut();
        state.vars = None;
        state.var_it = 0;
    }

    /// Returns the value of a variable.
    ///
    /// # Safety
    ///
    /// If non-null, `var_name` must be aligned and point to a NUL-terminated `char16_t` string,
    /// `vendor_guid` must be aligned and valid for reads of `efi_guid`, `data_size` must be
    /// aligned and valid for reads and writes of `usize`, and `data` must be writable for
    /// `*data_size` bytes when the buffer is large enough and non-empty. If a custom `GetVariable`
    /// callback is installed, all arguments must satisfy its safety preconditions.
    pub unsafe fn get_variable(
        &mut self,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
        attributes: *mut u32,
        data_size: *mut usize,
        data: *mut c_void,
    ) -> efi_status {
        // SAFETY: Forwarding caller-guaranteed arguments to `dispatch_get_variable`.
        unsafe {
            Self::dispatch_get_variable(
                self.state(),
                var_name,
                vendor_guid,
                attributes,
                data_size,
                data,
            )
        }
    }

    /// Enumerates the current variable names.
    ///
    /// # Safety
    ///
    /// If non-null, `var_name_size` must be aligned and valid for reads and writes of `usize`,
    /// `vendor_guid` must be aligned and valid for reads and writes of `efi_guid`, and `var_name`
    /// must be aligned for `char16_t`, initialized up to its first NUL terminator (or
    /// `*var_name_size / size_of::<char16_t>()` elements), and writable for `*var_name_size`
    /// bytes. If a custom `GetNextVariableName` callback is installed, all arguments must satisfy
    /// its safety preconditions.
    pub unsafe fn get_next_variable_name(
        &mut self,
        var_name_size: *mut usize,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
    ) -> efi_status {
        // SAFETY: Forwarding caller-guaranteed arguments to `dispatch_get_next_variable_name`.
        unsafe {
            Self::dispatch_get_next_variable_name(
                self.state(),
                var_name_size,
                var_name,
                vendor_guid,
            )
        }
    }

    /// Sets the value of a variable (returns `EFI_UNSUPPORTED` by default).
    ///
    /// # Safety
    ///
    /// If a custom `SetVariable` callback is installed, `var_name`, `vendor_guid`, `data`, and
    /// `data_size` must satisfy its safety preconditions (aligned, valid for reads up to their
    /// expected sizes).
    pub unsafe fn set_variable(
        &mut self,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
        attributes: u32,
        data_size: usize,
        data: *const c_void,
    ) -> efi_status {
        Self::dispatch_set_variable(
            self.state(),
            var_name,
            vendor_guid,
            attributes,
            data_size,
            data,
        )
    }

    /// Returns information about the EFI variables.
    ///
    /// # Safety
    ///
    /// If non-null, `max_var_storage_size`, `remaining_var_storage_size`, and `max_var_size` must
    /// be aligned and valid for writes of `u64`. If a custom `QueryVariableInfo` callback is
    /// installed, all arguments must satisfy its safety preconditions.
    pub unsafe fn query_variable_info(
        &mut self,
        attributes: u32,
        max_var_storage_size: *mut u64,
        remaining_var_storage_size: *mut u64,
        max_var_size: *mut u64,
    ) -> efi_status {
        // SAFETY: Forwarding caller-guaranteed arguments to `dispatch_query_variable_info`.
        unsafe {
            Self::dispatch_query_variable_info(
                self.state(),
                attributes,
                max_var_storage_size,
                remaining_var_storage_size,
                max_var_size,
            )
        }
    }

    /// # Safety
    ///
    /// If non-null, `var_name` must be aligned and point to a NUL-terminated `char16_t` string,
    /// `vendor_guid` must be aligned and valid for reads of `efi_guid`, `data_size` must be
    /// aligned and valid for reads and writes of `usize`, and `data` must be writable for
    /// `*data_size` bytes when the buffer is large enough and non-empty.
    unsafe fn inner_get_variable(
        state: &mut StubRuntimeServicesState,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
        _attributes: *mut u32,
        data_size: *mut usize,
        data: *mut c_void,
    ) -> efi_status {
        let Some(vars) = state.vars.as_ref() else {
            return EFI_UNSUPPORTED;
        };
        if var_name.is_null() || vendor_guid.is_null() || data_size.is_null() {
            return EFI_INVALID_PARAMETER;
        }

        let target_id = VariableId {
            // SAFETY: `var_name` is non-null and caller guarantees it is aligned and
            // NUL-terminated.
            name: unsafe { efi_string_from_cstr16(var_name) },
            // SAFETY: `vendor_guid` is non-null and caller guarantees it is aligned and valid for
            // reads.
            vendor_guid: unsafe { *vendor_guid },
        };

        let Some(it) = vars.as_slice().iter().find(|it| it.id == target_id) else {
            return EFI_NOT_FOUND;
        };

        // SAFETY: `data_size` is non-null and caller guarantees it is aligned and valid for reads
        // and writes.
        if unsafe { *data_size } < it.value.len() {
            // SAFETY: `data_size` is non-null and valid for writes.
            unsafe {
                *data_size = it.value.len();
            }
            return EFI_BUFFER_TOO_SMALL;
        }

        if !it.value.is_empty() {
            if data.is_null() {
                return EFI_INVALID_PARAMETER;
            }
            // SAFETY: `data` is non-null, caller guarantees it is valid for writes of
            // `it.value.len()` bytes, and `it.value` is an owned heap buffer disjoint from `data`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    it.value.as_ptr(),
                    data.cast::<u8>(),
                    it.value.len(),
                );
            }
        }
        // SAFETY: `data_size` is non-null and valid for writes.
        unsafe {
            *data_size = it.value.len();
        }

        EFI_SUCCESS
    }

    /// # Safety
    ///
    /// If non-null, `var_name_size` must be aligned and valid for reads and writes of `usize`,
    /// `vendor_guid` must be aligned and valid for reads and writes of `efi_guid`, and `var_name`
    /// must be aligned for `char16_t`, initialized up to its first NUL terminator (or
    /// `*var_name_size / size_of::<char16_t>()` elements), and writable for `*var_name_size`
    /// bytes.
    unsafe fn inner_get_next_variable_name(
        state: &mut StubRuntimeServicesState,
        var_name_size: *mut usize,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
    ) -> efi_status {
        let Some(vars) = state.vars.as_ref() else {
            return EFI_UNSUPPORTED;
        };
        if var_name_size.is_null() || var_name.is_null() || vendor_guid.is_null() {
            return EFI_INVALID_PARAMETER;
        }

        // SAFETY: `var_name_size` is non-null and caller guarantees it is aligned and valid for
        // reads.
        let max_elements = unsafe { *var_name_size } / core::mem::size_of::<char16_t>();
        // SAFETY: `var_name` is non-null and caller guarantees it is aligned and initialized up to
        // its first NUL terminator or `max_elements`.
        let str_len_safe = unsafe { str_n_length(var_name, max_elements) };
        let name_slice = if str_len_safe == 0 {
            &[]
        } else {
            // SAFETY: `str_len_safe` elements were read above without hitting NUL, so `var_name`
            // is aligned and initialized for `str_len_safe` `char16_t` elements.
            unsafe { core::slice::from_raw_parts(var_name, str_len_safe) }
        };
        let var_name_str = EfiString::from_utf16(name_slice);
        let mut it = state.var_it;
        if var_name_str == INVALID_VARIABLE_NAME {
            // startover from the beginning
            state.var_it = 0;
            it = state.var_it;
        } else {
            // If last value is passed increment tmp iterator
            if it == vars.len() {
                return EFI_NOT_FOUND;
            }

            // SAFETY: `vendor_guid` is non-null and caller guarantees it is aligned and valid for
            // reads.
            let guid = unsafe { *vendor_guid };
            if vars[it].id == (VariableId { name: var_name_str, vendor_guid: guid }) {
                it += 1;
            }
        }

        if it == vars.len() {
            return EFI_NOT_FOUND;
        }

        let it_var_name = vars[it].id.name.as_utf16();
        let it_var_name_size = (it_var_name.len() + 1) * core::mem::size_of::<char16_t>();
        // SAFETY: `var_name_size` is non-null and valid for reads and writes.
        if it_var_name_size > unsafe { *var_name_size } {
            // SAFETY: `var_name_size` is non-null and valid for writes.
            unsafe {
                *var_name_size = it_var_name_size;
            }
            return EFI_BUFFER_TOO_SMALL;
        }

        // SAFETY: `*var_name_size >= it_var_name_size`, so aligned non-null `var_name` can hold
        // `it_var_name.len() + 1` `char16_t` elements including the NUL terminator, disjoint from
        // `it_var_name`; `vendor_guid` and `var_name_size` are non-null, aligned, and writable.
        unsafe {
            core::ptr::copy_nonoverlapping(it_var_name.as_ptr(), var_name, it_var_name.len());
            *var_name.add(it_var_name.len()) = 0;
            *vendor_guid = vars[it].id.vendor_guid;
            *var_name_size = it_var_name_size;
        }
        state.var_it = it;

        EFI_SUCCESS
    }

    /// # Safety
    ///
    /// If non-null, `var_name` must be aligned and point to a NUL-terminated `char16_t` string,
    /// `vendor_guid` must be aligned and valid for reads of `efi_guid`, `data_size` must be
    /// aligned and valid for reads and writes of `usize`, and `data` must be writable for
    /// `*data_size` bytes when the buffer is large enough and non-empty. If a custom `GetVariable`
    /// callback is installed, all arguments must satisfy its safety preconditions.
    unsafe fn dispatch_get_variable(
        state: &RefCell<StubRuntimeServicesState>,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
        attributes: *mut u32,
        data_size: *mut usize,
        data: *mut c_void,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.get_variable_cb,
            "GetVariable",
            |cb| cb(var_name, vendor_guid, attributes, data_size, data),
            |s| {
                // SAFETY: Caller guarantees raw EFI parameters satisfy `inner_get_variable`'s
                // `# Safety`.
                unsafe {
                    Self::inner_get_variable(s, var_name, vendor_guid, attributes, data_size, data)
                }
            },
        )
    }

    /// # Safety
    ///
    /// If non-null, `var_name_size` must be aligned and valid for reads and writes of `usize`,
    /// `vendor_guid` must be aligned and valid for reads and writes of `efi_guid`, and `var_name`
    /// must be aligned for `char16_t`, initialized up to its first NUL terminator (or
    /// `*var_name_size / size_of::<char16_t>()` elements), and writable for `*var_name_size`
    /// bytes. If a custom `GetNextVariableName` callback is installed, all arguments must satisfy
    /// its safety preconditions.
    unsafe fn dispatch_get_next_variable_name(
        state: &RefCell<StubRuntimeServicesState>,
        var_name_size: *mut usize,
        var_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.get_next_variable_name_cb,
            "GetNextVariableName",
            |cb| cb(var_name_size, var_name, vendor_guid),
            |s| {
                // SAFETY: Caller guarantees raw EFI parameters satisfy
                // `inner_get_next_variable_name`'s `# Safety`.
                unsafe {
                    Self::inner_get_next_variable_name(s, var_name_size, var_name, vendor_guid)
                }
            },
        )
    }

    fn dispatch_set_variable(
        state: &RefCell<StubRuntimeServicesState>,
        variable_name: *mut char16_t,
        vendor_guid: *mut efi_guid,
        attributes: u32,
        data_size: usize,
        data: *const c_void,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.set_variable_cb,
            "SetVariable",
            |cb| cb(variable_name, vendor_guid, attributes, data_size, data),
            |_| EFI_UNSUPPORTED,
        )
    }

    /// # Safety
    ///
    /// If non-null, `max_var_storage_size`, `remaining_var_storage_size`, and `max_var_size` must
    /// be aligned and valid for writes of `u64`. If a custom `QueryVariableInfo` callback is
    /// installed, all arguments must satisfy its safety preconditions.
    unsafe fn dispatch_query_variable_info(
        state: &RefCell<StubRuntimeServicesState>,
        attributes: u32,
        max_var_storage_size: *mut u64,
        remaining_var_storage_size: *mut u64,
        max_var_size: *mut u64,
    ) -> efi_status {
        dispatch_cb(
            state,
            |s| &mut s.query_variable_info_cb,
            "QueryVariableInfo",
            |cb| cb(attributes, max_var_storage_size, remaining_var_storage_size, max_var_size),
            |_| {
                // SAFETY: Caller guarantees output pointers satisfy
                // `inner_query_variable_info`'s `# Safety`.
                unsafe {
                    Self::inner_query_variable_info(
                        attributes,
                        max_var_storage_size,
                        remaining_var_storage_size,
                        max_var_size,
                    )
                }
            },
        )
    }

    /// # Safety
    ///
    /// If non-null, `max_var_storage_size`, `remaining_var_storage_size`, and `max_var_size` must
    /// be aligned and valid for writes of `u64`.
    unsafe fn inner_query_variable_info(
        _attributes: u32,
        max_var_storage_size: *mut u64,
        remaining_var_storage_size: *mut u64,
        max_var_size: *mut u64,
    ) -> efi_status {
        if max_var_storage_size.is_null()
            || remaining_var_storage_size.is_null()
            || max_var_size.is_null()
        {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: Output pointers are non-null and caller guarantees they are aligned and valid
        // for writes.
        unsafe {
            *max_var_storage_size = 1;
            *remaining_var_storage_size = 2;
            *max_var_size = 3;
        }
        EFI_SUCCESS
    }

    efiapi_fn! {
        unsafe fn get_time_trampoline(
            _time: *mut efi_time,
            _capabilities: *mut efi_time_capabilities,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn set_time_trampoline(_time: *mut efi_time) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn get_wakeup_time_trampoline(
            _enabled: *mut bool,
            _pending: *mut bool,
            _time: *mut efi_time,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn set_wakeup_time_trampoline(
            _enable: bool,
            _time: *mut efi_time,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn set_virtual_address_map_trampoline(
            _memory_map_size: usize,
            _descriptor_size: usize,
            _descriptor_version: u32,
            _virtual_map: *mut efi_memory_descriptor,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn convert_pointer_trampoline(
            _debug_disposition: usize,
            _address: *mut *mut c_void,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn get_variable_trampoline(
            var_name: *mut char16_t,
            vendor_guid: *mut efi_guid,
            attributes: *mut u32,
            data_size: *mut usize,
            data: *mut c_void,
        ) -> efi_status {
            wrap_state(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees EFI pointer arguments
                // satisfy `dispatch_get_variable`'s `# Safety`.
                unsafe {
                    Self::dispatch_get_variable(
                        state,
                        var_name,
                        vendor_guid,
                        attributes,
                        data_size,
                        data,
                    )
                }
            })
        }

        unsafe fn get_next_variable_name_trampoline(
            var_name_size: *mut usize,
            var_name: *mut char16_t,
            vendor_guid: *mut efi_guid,
        ) -> efi_status {
            wrap_state(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees EFI pointer arguments
                // satisfy `dispatch_get_next_variable_name`'s `# Safety`.
                unsafe {
                    Self::dispatch_get_next_variable_name(
                        state,
                        var_name_size,
                        var_name,
                        vendor_guid,
                    )
                }
            })
        }

        unsafe fn set_variable_trampoline(
            variable_name: *mut char16_t,
            vendor_guid: *mut efi_guid,
            attributes: u32,
            data_size: usize,
            data: *const c_void,
        ) -> efi_status {
            wrap_state(|state| {
                Self::dispatch_set_variable(
                    state,
                    variable_name,
                    vendor_guid,
                    attributes,
                    data_size,
                    data,
                )
            })
        }

        unsafe fn get_next_high_monotonic_count_trampoline(_high_count: *mut u32) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn reset_system_trampoline(
            _reset_type: efi_reset_type,
            _reset_status: efi_status,
            _data_size: usize,
            _reset_data: *mut c_void,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn update_capsule_trampoline(
            _capsule_header_array: *mut *mut efi_capsule_header,
            _capsule_count: usize,
            _scatter_gather_list: efi_physical_addr,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn query_capsule_capabilities_trampoline(
            _capsule_header_array: *mut *mut efi_capsule_header,
            _capsule_count: usize,
            _maximum_capsule_size: *mut u64,
            _reset_type: *mut efi_reset_type,
        ) -> efi_status {
            unsupported_if_active()
        }

        unsafe fn query_variable_info_trampoline(
            attributes: u32,
            maximum_variable_storage_size: *mut u64,
            remaining_variable_storage_size: *mut u64,
            maximum_variable_size: *mut u64,
        ) -> efi_status {
            wrap_state(|state| {
                // SAFETY: Caller of this `unsafe extern` fn guarantees EFI pointer arguments
                // satisfy `dispatch_query_variable_info`'s `# Safety`.
                unsafe {
                    Self::dispatch_query_variable_info(
                        state,
                        attributes,
                        maximum_variable_storage_size,
                        remaining_variable_storage_size,
                        maximum_variable_size,
                    )
                }
            })
        }
    }
}

impl Default for StubRuntimeServices {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StubRuntimeServices {
    fn drop(&mut self) {
        set_active_stub(core::ptr::null_mut());
        // SAFETY: `self.inner` was allocated via `Box::into_raw` in `Self::new`, is uniquely
        // owned by `self`, and `ACTIVE_STUB` has been cleared so no trampoline can access it.
        unsafe {
            drop(Box::from_raw(self.inner.as_ptr()));
        }
        crate::resume_pending_trampoline_panic();
    }
}

/// Configurable mock implementation of `efi_runtime_services` built on [`StubRuntimeServices`].
///
/// Exposes capturing callbacks and clear helpers for the four variable services (`GetVariable`,
/// `GetNextVariableName`, `SetVariable`, and `QueryVariableInfo`), covering all runtime service
/// hooks used by existing tests. Remaining table entries return `EFI_UNSUPPORTED`.
pub struct MockRuntimeServices {
    stub: StubRuntimeServices,
}

impl MockRuntimeServices {
    /// Creates a new `MockRuntimeServices` instance.
    ///
    /// # Panics
    ///
    /// Panics if another [`StubRuntimeServices`] or `MockRuntimeServices` is already active on the
    /// current thread.
    pub fn new() -> Self {
        Self { stub: StubRuntimeServices::new() }
    }

    /// Returns a pointer to the underlying `efi_runtime_services` table.
    pub fn services(&mut self) -> *mut efi_runtime_services {
        self.stub.services()
    }

    /// Populates the internal variable list with `vars`.
    pub fn set_variables(&mut self, vars: impl IntoIterator<Item = Variable>) {
        self.stub.set_variables(vars);
    }

    /// Resets the internal variable list.
    pub fn unset_variables(&mut self) {
        self.stub.unset_variables();
    }

    /// Installs a custom callback for `GetVariable`.
    ///
    /// While installed, `cb` takes precedence over the stub's internal variable list.
    ///
    /// Callers invoking `GetVariable` through the EFI table or
    /// [`StubRuntimeServices::get_variable`] are responsible for satisfying any raw-pointer
    /// preconditions of `cb`. `cb` must not drop this `MockRuntimeServices` while executing.
    pub fn on_get_variable(
        &mut self,
        cb: impl FnMut(*mut char16_t, *mut efi_guid, *mut u32, *mut usize, *mut c_void) -> efi_status
        + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().get_variable_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `GetVariable` callback installed by [`Self::on_get_variable`].
    pub fn clear_get_variable(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old =
            core::mem::replace(&mut self.stub.state().borrow_mut().get_variable_cb, CbState::Empty);
        drop(old);
    }

    /// Installs a custom callback for `SetVariable`.
    ///
    /// While installed, `cb` overrides the default `EFI_UNSUPPORTED` behavior.
    ///
    /// Callers invoking `SetVariable` through the EFI table or
    /// [`StubRuntimeServices::set_variable`] are responsible for satisfying any raw-pointer
    /// preconditions of `cb`. `cb` must not drop this `MockRuntimeServices` while executing.
    pub fn on_set_variable(
        &mut self,
        cb: impl FnMut(*mut char16_t, *mut efi_guid, u32, usize, *const c_void) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().set_variable_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `SetVariable` callback installed by [`Self::on_set_variable`].
    pub fn clear_set_variable(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old =
            core::mem::replace(&mut self.stub.state().borrow_mut().set_variable_cb, CbState::Empty);
        drop(old);
    }

    /// Installs a custom callback for `GetNextVariableName`.
    ///
    /// While installed, `cb` takes precedence over the stub's internal variable list.
    ///
    /// Callers invoking `GetNextVariableName` through the EFI table or
    /// [`StubRuntimeServices::get_next_variable_name`] are responsible for satisfying any
    /// raw-pointer preconditions of `cb`. `cb` must not drop this `MockRuntimeServices` while
    /// executing.
    pub fn on_get_next_variable_name(
        &mut self,
        cb: impl FnMut(*mut usize, *mut char16_t, *mut efi_guid) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().get_next_variable_name_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `GetNextVariableName` callback installed by
    /// [`Self::on_get_next_variable_name`].
    pub fn clear_get_next_variable_name(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().get_next_variable_name_cb,
            CbState::Empty,
        );
        drop(old);
    }

    /// Installs a custom callback for `QueryVariableInfo`.
    ///
    /// While installed, `cb` overrides the stub's default `(1, 2, 3)` values.
    ///
    /// Callers invoking `QueryVariableInfo` through the EFI table or
    /// [`StubRuntimeServices::query_variable_info`] are responsible for satisfying any raw-pointer
    /// preconditions of `cb`. `cb` must not drop this `MockRuntimeServices` while executing.
    pub fn on_query_variable_info(
        &mut self,
        cb: impl FnMut(u32, *mut u64, *mut u64, *mut u64) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().query_variable_info_cb,
            CbState::Installed(Box::new(cb)),
        );
        drop(old);
    }

    /// Removes any custom `QueryVariableInfo` callback installed by
    /// [`Self::on_query_variable_info`].
    pub fn clear_query_variable_info(&mut self) {
        crate::resume_pending_trampoline_panic();
        let old = core::mem::replace(
            &mut self.stub.state().borrow_mut().query_variable_info_cb,
            CbState::Empty,
        );
        drop(old);
    }
}

impl Default for MockRuntimeServices {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;

    use efi::{VariableValue, efi_error};

    use super::*;

    fn u16_str(s: &str) -> EfiString {
        let utf16: Vec<_> = s.encode_utf16().collect();
        EfiString::from_utf16(utf16.as_slice())
    }

    fn make_var(name: &str, guid: efi_guid, val: &[u8]) -> Variable {
        let value = VariableValue::try_from_iter(val.iter().copied()).unwrap();
        Variable { id: VariableId { name: u16_str(name), vendor_guid: guid }, value }
    }

    fn nul_terminated_utf16(s: &str) -> Vec<char16_t> {
        let efi_str = u16_str(s);
        let mut v = Vec::from(efi_str.as_utf16());
        v.push(0);
        v
    }

    /// Creating a second is OK as long as the first has gone out of scope.
    #[test]
    fn test_create_twice() {
        {
            let _stub = StubRuntimeServices::new();
        }
        let _stub = StubRuntimeServices::new();
    }

    /// Creating a second while the first is still up is a fatal error.
    #[test]
    #[should_panic(expected = "ERROR: cannot create multiple StubRuntimeService objects - exiting")]
    fn test_create_duplicate() {
        let _stub1 = StubRuntimeServices::new();
        let _stub2 = StubRuntimeServices::new();
    }

    #[test]
    fn test_no_variables_set() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u16; 1];
        let mut buf_size = 1usize;
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 1];
        let mut data_size = 1usize;

        // SAFETY: `services`, `buf`, `buf_size`, `vendor_guid`, `attr`, `data`, and `data_size`
        // are valid.
        let get_time = unsafe {
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                ),
                EFI_UNSUPPORTED
            );
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_UNSUPPORTED
            );
            let get_time = (*services).GetTime.unwrap();
            assert_eq!(get_time(core::ptr::null_mut(), core::ptr::null_mut()), EFI_UNSUPPORTED);
            get_time
        };
        drop(stub);
        // SAFETY: Unhooked trampoline only checks `ACTIVE_STUB` and ignores null pointers.
        assert_eq!(
            unsafe { get_time(core::ptr::null_mut(), core::ptr::null_mut()) },
            EFI_NOT_READY
        );
    }

    #[test]
    fn test_some_variables_return_correct_errors() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u16; 1];
        let mut buf_size = core::mem::size_of_val(&buf);
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 1];
        let mut data_size = 1usize;
        let mut test_var_name = nul_terminated_utf16("test");

        stub.set_variables([]);

        // SAFETY: All pointers are valid.
        unsafe {
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                ),
                EFI_NOT_FOUND
            );
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    test_var_name.as_mut_slice().as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_NOT_FOUND
            );
        }
    }

    #[test]
    fn test_some_variables_set_ask_for_bigger_buffer() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u16; 1];
        let mut buf_size = core::mem::size_of_val(&buf);
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 1];
        let mut data_size = core::mem::size_of_val(&data);
        let mut test_var_name = nul_terminated_utf16("test");
        let test_var_val = [0x00u8, 0x01];

        stub.set_variables([make_var("test", vendor_guid, &test_var_val)]);

        // SAFETY: All pointers are valid.
        unsafe {
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                ),
                EFI_BUFFER_TOO_SMALL
            );
            assert_eq!(buf_size, test_var_name.len() * core::mem::size_of::<char16_t>());
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    test_var_name.as_mut_slice().as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_BUFFER_TOO_SMALL
            );
            assert_eq!(data_size, test_var_val.len());
        }
    }

    #[test]
    fn test_get_one_variable() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 2];
        let mut data_size = core::mem::size_of_val(&data);
        let mut test_var_name = nul_terminated_utf16("test");
        let mut buf = [MaybeUninit::<char16_t>::uninit(); 5];
        buf[0].write(0);
        let mut buf_size = core::mem::size_of_val(&buf);
        let test_var_val = [0x00u8, 0x01];

        stub.set_variables([make_var("test", vendor_guid, &test_var_val)]);

        // SAFETY: `buf[0]` is NUL-initialized and `buf` is writable for `buf_size` bytes; after
        // `EFI_SUCCESS` with `buf_size == test_var_name.len() * 2`, `buf[..test_var_name.len()]`
        // is initialized for `from_raw_parts`; all pointers passed to `GetVariable` are valid
        // stack/heap buffers.
        unsafe {
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr().cast::<char16_t>(),
                    &mut vendor_guid,
                ),
                EFI_SUCCESS
            );
            assert_eq!(buf_size, test_var_name.len() * core::mem::size_of::<char16_t>());
            let initialized =
                core::slice::from_raw_parts(buf.as_ptr().cast::<char16_t>(), test_var_name.len());
            assert_eq!(initialized, test_var_name.as_slice());
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    test_var_name.as_mut_slice().as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_SUCCESS
            );
            assert_eq!(data_size, test_var_val.len());
            assert_eq!(data, test_var_val);
        }
    }

    #[test]
    fn test_get_one_variable_after_small_buffer() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 2];
        let mut data_size = 0usize;
        let mut test_var_name = nul_terminated_utf16("test");
        let mut buf = [0u16; 5];
        let mut buf_size = core::mem::size_of::<char16_t>();
        let test_var_val = [0x00u8, 0x01];

        stub.set_variables([make_var("test", vendor_guid, &test_var_val)]);

        // SAFETY: All pointers are valid.
        unsafe {
            // Small buffer fails
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                ),
                EFI_BUFFER_TOO_SMALL
            );
            // Big buffer succeeds
            buf_size = core::mem::size_of_val(&buf);
            assert_eq!(
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                ),
                EFI_SUCCESS
            );

            // Small buffer fails
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    test_var_name.as_mut_slice().as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_BUFFER_TOO_SMALL
            );
            // Big buffer succeeds
            data_size = core::mem::size_of_val(&data);
            assert_eq!(
                ((*services).GetVariable.unwrap())(
                    test_var_name.as_mut_slice().as_mut_ptr(),
                    &mut vendor_guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                ),
                EFI_SUCCESS
            );
            assert_eq!(data, test_var_val);
        }
    }

    #[test]
    fn test_get_all_variable_names() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u16; 128];
        let mut buf_size: usize;
        let mut vendor_guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let test_vars = [
            make_var("var_1", vendor_guid, &[0x00]),
            make_var("var_2", vendor_guid, &[0x00, 0x01]),
            make_var("abcDEF123!@#Δ☹☼", vendor_guid, &[0x01, 0x02, 0x03]),
            make_var("\u{feff}", vendor_guid, &[0xff, 0xf1, 0xf2, 0xf3]),
            make_var("var_3", vendor_guid, &[0x00]),
        ];
        let expected_var_names: Vec<_> = test_vars.iter().map(|it| it.id.clone()).collect();

        stub.set_variables(test_vars);

        let mut processed = Vec::new();
        loop {
            // Big buffer succeeds
            buf_size = core::mem::size_of_val(&buf);
            // SAFETY: `services`, `buf_size`, `buf`, and `vendor_guid` are valid.
            let res = unsafe {
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                )
            };
            if efi_error(res) {
                break;
            }
            // SAFETY: `buf` is a NUL-terminated UTF-16 string.
            let len = unsafe { str_n_length(buf.as_ptr(), buf.len()) };
            processed.push(VariableId { name: EfiString::from_utf16(&buf[..len]), vendor_guid });
        }

        assert_eq!(processed, expected_var_names);
    }

    const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> efi_guid {
        efi_guid { data1, data2, data3, data4 }
    }

    #[test]
    fn test_different_guid_same_variable_name() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u16; 128];
        let mut buf_size: usize;
        let mut vendor_guid = guid(0, 0, 0, [0; 8]);
        let test_vars = [
            make_var("var_1", guid(0x00, 0x00, 0x00, [0x00, 0, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x01, 0x00, 0x00, [0x00, 0, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x01, 0x00, [0x00, 0, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x02, [0x00, 0, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0x03, 0, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0x04, 0, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0x05, 0, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0, 0x06, 0, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0, 0, 0x07, 0, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0, 0, 0, 0x08, 0, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0, 0, 0, 0, 0x09, 0]), &[0x00]),
            make_var("var_1", guid(0x00, 0x00, 0x00, [0, 0, 0, 0, 0, 0, 0, 0x0a]), &[0x00]),
        ];
        let expected_var_names: Vec<_> = test_vars.iter().map(|it| it.id.clone()).collect();

        stub.set_variables(test_vars);

        let mut processed = Vec::new();
        loop {
            // Big buffer succeeds
            buf_size = core::mem::size_of_val(&buf);
            // SAFETY: `services`, `buf_size`, `buf`, and `vendor_guid` are valid.
            let res = unsafe {
                ((*services).GetNextVariableName.unwrap())(
                    &mut buf_size,
                    buf.as_mut_ptr(),
                    &mut vendor_guid,
                )
            };
            if efi_error(res) {
                break;
            }
            // SAFETY: `buf` is a NUL-terminated UTF-16 string.
            let len = unsafe { str_n_length(buf.as_ptr(), buf.len()) };
            processed.push(VariableId { name: EfiString::from_utf16(&buf[..len]), vendor_guid });
        }

        assert_eq!(processed, expected_var_names);
    }

    #[test]
    fn test_get_correct_variable_value() {
        let mut stub = StubRuntimeServices::new();
        let services = stub.services();
        let mut buf = [0u8; 128];
        let mut buf_size: usize;
        let mut attr = 0u32;
        let vendor_guid = guid(0, 0, 0, [0; 8]);
        let test_vars = [
            make_var("var_1", vendor_guid, &[0x00]),
            make_var("var_2", vendor_guid, &[0x00, 0x01]),
            make_var("var_3", vendor_guid, &[0xff, 0xff, 0xff]),
        ];

        stub.set_variables(test_vars.clone());

        for it in &test_vars {
            buf_size = core::mem::size_of_val(&buf);
            let mut name_buf = Vec::from(it.id.name.as_utf16());
            name_buf.push(0);
            let mut guid = it.id.vendor_guid;
            // SAFETY: `services`, `name_buf`, `guid`, `attr`, `buf_size`, and `buf` are valid.
            assert_eq!(
                unsafe {
                    ((*services).GetVariable.unwrap())(
                        name_buf.as_mut_slice().as_mut_ptr(),
                        &mut guid,
                        &mut attr,
                        &mut buf_size,
                        buf.as_mut_ptr().cast(),
                    )
                },
                EFI_SUCCESS
            );
            assert_eq!(buf_size, it.value.len());
            assert_eq!(&buf[..buf_size], &it.value[..]);
        }
    }

    #[test]
    fn test_mock_runtime_services_callbacks() {
        use core::cell::Cell;
        use std::rc::Rc;

        let calls = Rc::new(Cell::new(0usize));
        let get_calls = Rc::clone(&calls);
        let set_calls = Rc::clone(&calls);
        let next_calls = Rc::clone(&calls);
        let query_calls = Rc::clone(&calls);

        let mut mock = MockRuntimeServices::new();
        mock.on_get_variable(move |_name, _guid, attr, size, data| {
            get_calls.set(get_calls.get() + 1);
            // SAFETY: `attr`, `size`, and `data` are valid in this test.
            unsafe {
                *attr = 0x7;
                *size = 2;
                *data.cast::<u8>() = 0xAA;
                *data.cast::<u8>().add(1) = 0xBB;
            }
            EFI_SUCCESS
        });
        mock.on_set_variable(move |_name, _guid, attr, size, _data| {
            set_calls.set(set_calls.get() + 1);
            assert_eq!(attr, 0x3);
            assert_eq!(size, 4);
            // Re-entrantly invoke `QueryVariableInfo` via the active stub.
            let (mut max_s, mut rem_s, mut max_v) = (0u64, 0u64, 0u64);
            // SAFETY: Output pointers are valid stack locals.
            assert_eq!(EFI_SUCCESS, unsafe {
                StubRuntimeServices::query_variable_info_trampoline(
                    0, &mut max_s, &mut rem_s, &mut max_v,
                )
            });
            assert_eq!((10, 20, 30), (max_s, rem_s, max_v));
            EFI_SUCCESS
        });
        mock.on_get_next_variable_name(move |size, _name, guid| {
            next_calls.set(next_calls.get() + 1);
            // SAFETY: `size` and `guid` are valid in this test.
            unsafe {
                *size = 10;
                (*guid).data1 = 0x12345678;
            }
            EFI_SUCCESS
        });
        mock.on_query_variable_info(move |_attr, max_s, rem_s, max_v| {
            query_calls.set(query_calls.get() + 1);
            // SAFETY: Output pointers are valid in this test.
            unsafe {
                *max_s = 10;
                *rem_s = 20;
                *max_v = 30;
            }
            EFI_SUCCESS
        });

        let services = mock.services();
        let mut name = [0u16; 8];
        let mut guid = efi_guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut attr = 0u32;
        let mut data = [0u8; 4];
        let mut data_size = data.len();

        // SAFETY: `services` and all pointers are valid.
        unsafe {
            assert_eq!(
                EFI_SUCCESS,
                ((*services).GetVariable.unwrap())(
                    name.as_mut_ptr(),
                    &mut guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                )
            );
            assert_eq!(attr, 0x7);
            assert_eq!(data_size, 2);
            assert_eq!(&data[..2], &[0xAA, 0xBB]);

            assert_eq!(
                EFI_SUCCESS,
                ((*services).SetVariable.unwrap())(
                    name.as_mut_ptr(),
                    &mut guid,
                    0x3,
                    4,
                    data.as_ptr().cast(),
                )
            );

            let mut name_size = core::mem::size_of_val(&name);
            assert_eq!(
                EFI_SUCCESS,
                ((*services).GetNextVariableName.unwrap())(
                    &mut name_size,
                    name.as_mut_ptr(),
                    &mut guid,
                )
            );
            assert_eq!(name_size, 10);
            assert_eq!(guid.data1, 0x12345678);
        }
        assert_eq!(calls.get(), 4);

        mock.clear_get_variable();
        mock.clear_set_variable();
        mock.clear_get_next_variable_name();
        mock.clear_query_variable_info();
        let (mut max_s, mut rem_s, mut max_v) = (0u64, 0u64, 0u64);
        let mut name_size = core::mem::size_of_val(&name);
        // SAFETY: `services` and all pointers are valid.
        unsafe {
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).GetVariable.unwrap())(
                    name.as_mut_ptr(),
                    &mut guid,
                    &mut attr,
                    &mut data_size,
                    data.as_mut_ptr().cast(),
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).SetVariable.unwrap())(
                    name.as_mut_ptr(),
                    &mut guid,
                    0,
                    0,
                    core::ptr::null(),
                )
            );
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*services).GetNextVariableName.unwrap())(
                    &mut name_size,
                    name.as_mut_ptr(),
                    &mut guid,
                )
            );
            assert_eq!(
                EFI_SUCCESS,
                ((*services).QueryVariableInfo.unwrap())(0, &mut max_s, &mut rem_s, &mut max_v)
            );
        }
        assert_eq!((1, 2, 3), (max_s, rem_s, max_v));
    }

    #[test]
    #[should_panic(expected = "re-entrant MockRuntimeServices::GetVariable call")]
    fn test_reentrant_same_callback_panics() {
        let mut mock = MockRuntimeServices::new();
        mock.on_get_variable(|name, guid, attr, size, data| {
            // SAFETY: Arguments are valid for this test's re-entrant call.
            unsafe { StubRuntimeServices::get_variable_trampoline(name, guid, attr, size, data) }
        });
        let services = mock.services();
        let mut name = [0u16; 1];
        let mut guid = efi_guid::default();
        let mut attr = 0u32;
        let mut size = 0usize;
        // SAFETY: `services` and stack pointers are valid.
        let status = unsafe {
            ((*services).GetVariable.unwrap())(
                name.as_mut_ptr(),
                &mut guid,
                &mut attr,
                &mut size,
                core::ptr::null_mut(),
            )
        };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }
}
