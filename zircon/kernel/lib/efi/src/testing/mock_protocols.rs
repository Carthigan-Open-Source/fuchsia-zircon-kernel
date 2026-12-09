// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Mock protocol wrappers (`MockSerialIoProtocol`, `MockServiceBindingProtocol`,
//! `MockSimpleTextInputProtocol`, `MockSimpleTextOutputProtocol`, and `MockTcp6Protocol`).

use core::cell::{Ref, RefCell};
use core::ffi::c_void;
use core::pin::Pin;
use core::ptr::NonNull;
use std::collections::VecDeque;

use efi::{
    EFI_INVALID_PARAMETER, EFI_NOT_READY, EFI_SERIAL_IO_PROTOCOL_REVISION, EFI_SUCCESS, char16_t,
    efi_handle, efi_input_key, efi_ip6_mode_data, efi_managed_network_config_data, efi_parity_type,
    efi_serial_io_protocol, efi_service_binding_protocol, efi_simple_network_mode,
    efi_simple_text_input_protocol, efi_simple_text_output_protocol, efi_status,
    efi_stop_bits_type, efi_tcp6_close_token, efi_tcp6_completion_token, efi_tcp6_config_data,
    efi_tcp6_connection_state, efi_tcp6_connection_token, efi_tcp6_io_token, efi_tcp6_listen_token,
    efi_tcp6_protocol, serial_io_mode, simple_text_output_mode,
};

use crate::{ProtocolObject, ProtocolWrapper, efiapi_fn};

struct MockSerialIoState {
    expected_reads: VecDeque<Vec<u8>>,
    written_bytes: Vec<u8>,
}

/// Mock implementation of `efi_serial_io_protocol`.
#[repr(C)]
pub struct MockSerialIoProtocol {
    wrapper: ProtocolWrapper<efi_serial_io_protocol, Self>,
    /// Heap-allocated immutable `serial_io_mode` referenced by `wrapper.protocol.Mode`.
    mode: NonNull<serial_io_mode>,
    state: RefCell<MockSerialIoState>,
}

// SAFETY: `MockSerialIoProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is
// `!Unpin` via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_serial_io_protocol> for MockSerialIoProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl MockSerialIoProtocol {
    /// Creates a new heap-pinned `MockSerialIoProtocol`.
    pub fn new() -> Pin<Box<Self>> {
        let mode = NonNull::new(Box::into_raw(Box::new(serial_io_mode {
            Parity: efi_parity_type::DefaultParity,
            StopBits: efi_stop_bits_type::DefaultStopBits,
            ..Default::default()
        })))
        .expect("Box::into_raw is non-null");

        let mut proto = efi_serial_io_protocol::default();
        proto.Revision = EFI_SERIAL_IO_PROTOCOL_REVISION;
        proto.Reset = Some(Self::reset_trampoline);
        proto.SetAttributes = Some(Self::set_attributes_trampoline);
        proto.SetControl = Some(Self::set_control_trampoline);
        proto.GetControl = Some(Self::get_control_trampoline);
        proto.Write = Some(Self::write_trampoline);
        proto.Read = Some(Self::read_trampoline);
        proto.Mode = mode.as_ptr();

        Box::pin(Self {
            wrapper: ProtocolWrapper::new(proto),
            mode,
            state: RefCell::new(MockSerialIoState {
                expected_reads: VecDeque::new(),
                written_bytes: Vec::new(),
            }),
        })
    }

    /// Returns a pointer to the underlying `efi_serial_io_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table or `(*protocol).Mode`, and must not narrow provenance through a `&` /
    /// `&mut` reborrow of `efi_serial_io_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_serial_io_protocol {
        self.protocol_ptr()
    }

    /// Returns a reference to the current `serial_io_mode`.
    pub fn mode(&self) -> &serial_io_mode {
        crate::resume_pending_trampoline_panic();
        // SAFETY: `self.mode` is heap-allocated for the lifetime of `self` and never mutated after
        // construction.
        unsafe { self.mode.as_ref() }
    }

    /// Registers an expected `Read` call that copies `contents` into the caller's buffer.
    pub fn expect_read(&self, contents: &str) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().expected_reads.push_back(Vec::from(contents.as_bytes()));
    }

    /// Returns a guard over all bytes written via `Write`.
    ///
    /// # Panics
    ///
    /// Drop the returned [`Ref`] before calling `expect_read` or invoking `Read` / `Write` on the
    /// protocol pointer. Overlapping Rust accessor calls panic immediately via [`RefCell`]. Under
    /// `panic = "unwind"`, an overlapping borrow inside `Read` or `Write` is caught at the
    /// non-unwinding `extern` trampoline boundary (returning `EFI_ABORTED`) and resumed on the
    /// next accessor call or when `self` is dropped. Under `panic = "abort"` (for example, Fuchsia
    /// target tests where each test runs in its own process), it aborts immediately.
    pub fn written_bytes(&self) -> Ref<'_, [u8]> {
        crate::resume_pending_trampoline_panic();
        Ref::map(self.state.borrow(), |state| state.written_bytes.as_slice())
    }

    /// Panics if any trampoline failure is pending or any queued `Read` expectation was not
    /// consumed.
    ///
    /// Also invoked automatically in [`Drop`] when the current thread is not already unwinding.
    pub fn verify(&self) {
        crate::resume_pending_trampoline_panic();
        let remaining = self.state.borrow().expected_reads.len();
        assert_eq!(
            0, remaining,
            "MockSerialIoProtocol has {remaining} unconsumed Read expectation(s)"
        );
    }

    efiapi_fn! {
        unsafe fn reset_trampoline(_self_ptr: *mut efi_serial_io_protocol) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn set_attributes_trampoline(
            _self_ptr: *mut efi_serial_io_protocol,
            _baud_rate: u64,
            _receive_fifo_depth: u32,
            _timeout: u32,
            _parity: efi_parity_type,
            _data_bits: u8,
            _stop_bits: efi_stop_bits_type,
        ) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn set_control_trampoline(
            _self_ptr: *mut efi_serial_io_protocol,
            _control: u32,
        ) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn get_control_trampoline(
            _self_ptr: *mut efi_serial_io_protocol,
            _control: *mut u32,
        ) -> efi_status {
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockSerialIoProtocol`
        /// (no concurrent cross-thread access, as it is `!Sync`). When both `buffer_size` and
        /// `buffer` are non-null, `buffer_size` must be aligned and readable for `usize`, and if
        /// `*buffer_size > 0`, `buffer` must point to `*buffer_size` (`<= isize::MAX`) initialized
        /// bytes in a single allocation, disjoint from `self` (including `self.state` and
        /// `written_bytes` storage) and unmutated during the call.
        unsafe fn write_trampoline(
            self_ptr: *mut efi_serial_io_protocol,
            buffer_size: *mut usize,
            buffer: *mut c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            if !buffer_size.is_null() && !buffer.is_null() {
                // SAFETY: `buffer_size` is non-null, aligned, and valid for reads of `usize`.
                let len = unsafe { *buffer_size };
                if len > 0 {
                    // SAFETY: Caller guarantees non-null `buffer` points to `len <= isize::MAX`
                    // initialized bytes in one allocation, disjoint from `mock` (including
                    // `mock.state` and `written_bytes` storage) and unmutated during this call.
                    let slice = unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), len) };
                    mock.state.borrow_mut().written_bytes.extend_from_slice(slice);
                }
            }
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockSerialIoProtocol`
        /// (no concurrent cross-thread access, as it is `!Sync`). When non-null, `buffer_size`
        /// must be aligned and valid for reads and writes of `usize` without aliasing `self`. When
        /// a queued read is non-empty and `buffer` is non-null, `buffer` must be valid for writes
        /// of at least `*buffer_size` bytes and disjoint from `self` and `buffer_size`.
        unsafe fn read_trampoline(
            self_ptr: *mut efi_serial_io_protocol,
            buffer_size: *mut usize,
            buffer: *mut c_void,
        ) -> efi_status {
            if buffer_size.is_null() {
                return EFI_INVALID_PARAMETER;
            }
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            let expected = {
                let mut state = mock.state.borrow_mut();
                let Some(front) = state.expected_reads.front() else {
                    return EFI_NOT_READY;
                };
                if !front.is_empty() && buffer.is_null() {
                    return EFI_INVALID_PARAMETER;
                }
                // SAFETY: `buffer_size` is non-null, aligned, and valid for reads of `usize`.
                let requested = unsafe { *buffer_size };
                assert!(
                    requested >= front.len(),
                    "MockSerialIoProtocol::Read buffer too small: requested {requested}, expected at least {}",
                    front.len()
                );
                state.expected_reads.pop_front().unwrap()
            };
            if !expected.is_empty() {
                // SAFETY: `expected` is a freshly moved-out uniquely owned `Vec<u8>`, and caller
                // guarantees non-null `buffer` is valid for writes of `requested >= expected.len()`
                // bytes without aliasing `expected` or `mock`.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        expected.as_ptr(),
                        buffer.cast::<u8>(),
                        expected.len(),
                    );
                }
            }
            // SAFETY: `buffer_size` is non-null, aligned, valid for writes of `usize`, and
            // disjoint from `mock`.
            unsafe {
                *buffer_size = expected.len();
            }
            EFI_SUCCESS
        }
    }
}

impl Drop for MockSerialIoProtocol {
    fn drop(&mut self) {
        // SAFETY: `self.mode` was allocated via `Box::into_raw` in `Self::new` and is uniquely
        // owned by `self`. Free before any panic check so nothing leaks.
        unsafe {
            drop(Box::from_raw(self.mode.as_ptr()));
        }
        if !std::thread::panicking() {
            self.verify();
        }
    }
}

struct MockServiceBindingState {
    create_child_queue: VecDeque<(efi_handle, efi_status)>,
    destroy_child_queue: VecDeque<(efi_handle, efi_status)>,
}

/// Mock implementation of `efi_service_binding_protocol`.
#[repr(C)]
pub struct MockServiceBindingProtocol {
    wrapper: ProtocolWrapper<efi_service_binding_protocol, Self>,
    state: RefCell<MockServiceBindingState>,
}

// SAFETY: `MockServiceBindingProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is
// `!Unpin` via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_service_binding_protocol> for MockServiceBindingProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl MockServiceBindingProtocol {
    /// Creates a new heap-pinned `MockServiceBindingProtocol`.
    pub fn new() -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_service_binding_protocol {
                CreateChild: Some(Self::create_child_trampoline),
                DestroyChild: Some(Self::destroy_child_trampoline),
            }),
            state: RefCell::new(MockServiceBindingState {
                create_child_queue: VecDeque::new(),
                destroy_child_queue: VecDeque::new(),
            }),
        })
    }

    /// Returns a pointer to the underlying `efi_service_binding_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_service_binding_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_service_binding_protocol {
        self.protocol_ptr()
    }

    /// Enqueues an expected `CreateChild` call that writes `child_handle` and returns `status`.
    pub fn expect_create_child(&self, child_handle: efi_handle, status: efi_status) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().create_child_queue.push_back((child_handle, status));
    }

    /// Enqueues an expected `DestroyChild` call for `expected_handle` returning `status`.
    pub fn expect_destroy_child(&self, expected_handle: efi_handle, status: efi_status) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().destroy_child_queue.push_back((expected_handle, status));
    }

    /// Panics if any trampoline failure is pending or any queued `CreateChild` or `DestroyChild`
    /// expectation was not consumed.
    ///
    /// Also invoked automatically in [`Drop`] when the current thread is not already unwinding.
    pub fn verify(&self) {
        crate::resume_pending_trampoline_panic();
        let state = self.state.borrow();
        let remaining_create = state.create_child_queue.len();
        let remaining_destroy = state.destroy_child_queue.len();
        assert!(
            remaining_create == 0 && remaining_destroy == 0,
            "MockServiceBindingProtocol has {remaining_create} unconsumed CreateChild and {remaining_destroy} unconsumed DestroyChild expectation(s)"
        );
    }

    efiapi_fn! {
        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockServiceBindingProtocol` (no concurrent cross-thread access, as it is `!Sync`).
        /// When non-null, `child_handle` must be aligned, valid for writes of `efi_handle`, and
        /// disjoint from `self`.
        unsafe fn create_child_trampoline(
            self_ptr: *mut efi_service_binding_protocol,
            child_handle: *mut efi_handle,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            let (handle, status) = mock
                .state
                .borrow_mut()
                .create_child_queue
                .pop_front()
                .expect("unexpected MockServiceBindingProtocol::CreateChild call");
            if !child_handle.is_null() {
                // SAFETY: Caller guarantees non-null `child_handle` is aligned, valid for writes
                // of `efi_handle`, and disjoint from `mock`.
                unsafe {
                    *child_handle = handle;
                }
            }
            status
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockServiceBindingProtocol` (no concurrent cross-thread access, as it is `!Sync`).
        unsafe fn destroy_child_trampoline(
            self_ptr: *mut efi_service_binding_protocol,
            child_handle: efi_handle,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            let mut state = mock.state.borrow_mut();
            let &(expected_handle, status) = state
                .destroy_child_queue
                .front()
                .unwrap_or_else(|| {
                    panic!("unexpected MockServiceBindingProtocol::DestroyChild({child_handle:?}) call")
                });
            assert_eq!(expected_handle, child_handle);
            let _ = state.destroy_child_queue.pop_front();
            status
        }
    }
}

impl Drop for MockServiceBindingProtocol {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.verify();
        }
    }
}

fn ucs2_key(input: char) -> efi_input_key {
    let code_unit = char16_t::try_from(u32::from(input))
        .expect("UEFI UCS-2 key must be in the BMP (<= U+FFFF)");
    efi_input_key { ScanCode: 0, UnicodeChar: code_unit }
}

struct MockSimpleTextInputState {
    expected_keys: VecDeque<efi_input_key>,
    repeated_key: Option<efi_input_key>,
}

/// Mock implementation of `efi_simple_text_input_protocol`.
#[repr(C)]
pub struct MockSimpleTextInputProtocol {
    wrapper: ProtocolWrapper<efi_simple_text_input_protocol, Self>,
    state: RefCell<MockSimpleTextInputState>,
}

// SAFETY: `MockSimpleTextInputProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is
// `!Unpin` via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_simple_text_input_protocol> for MockSimpleTextInputProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl MockSimpleTextInputProtocol {
    /// Creates a new heap-pinned `MockSimpleTextInputProtocol`.
    pub fn new() -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_simple_text_input_protocol {
                Reset: Some(Self::reset_trampoline),
                ReadKeyStroke: Some(Self::read_key_stroke_trampoline),
                WaitForKey: core::ptr::null_mut(),
            }),
            state: RefCell::new(MockSimpleTextInputState {
                expected_keys: VecDeque::new(),
                repeated_key: None,
            }),
        })
    }

    /// Returns a pointer to the underlying `efi_simple_text_input_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_simple_text_input_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_simple_text_input_protocol {
        self.protocol_ptr()
    }

    /// Enqueues a single key stroke with `UnicodeChar = input` and `ScanCode = 0`.
    ///
    /// # Panics
    ///
    /// Panics if `input` is outside the Basic Multilingual Plane (`> U+FFFF`).
    pub fn expect_read_key_stroke(&self, input: char) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().expected_keys.push_back(ucs2_key(input));
    }

    /// Enqueues a sequence of key strokes.
    ///
    /// # Panics
    ///
    /// Panics if any character in `inputs` is outside the Basic Multilingual Plane (`> U+FFFF`).
    pub fn expect_read_key_strokes(&self, inputs: &[char]) {
        crate::resume_pending_trampoline_panic();
        let mut state = self.state.borrow_mut();
        for &ch in inputs {
            state.expected_keys.push_back(ucs2_key(ch));
        }
    }

    /// Sets a key stroke to be returned repeatedly whenever the queued key strokes are exhausted.
    ///
    /// # Panics
    ///
    /// Panics if `input` is outside the Basic Multilingual Plane (`> U+FFFF`).
    pub fn expect_repeated_read_key_stroke(&self, input: char) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().repeated_key = Some(ucs2_key(input));
    }

    /// Panics if any trampoline failure is pending or any queued key stroke was not consumed.
    ///
    /// Also invoked automatically in [`Drop`] when the current thread is not already unwinding.
    /// A key configured via [`Self::expect_repeated_read_key_stroke`] is not counted as queued.
    pub fn verify(&self) {
        crate::resume_pending_trampoline_panic();
        let remaining = self.state.borrow().expected_keys.len();
        assert_eq!(
            0, remaining,
            "MockSimpleTextInputProtocol has {remaining} unconsumed ReadKeyStroke expectation(s)"
        );
    }

    efiapi_fn! {
        unsafe fn reset_trampoline(
            _self_ptr: *mut efi_simple_text_input_protocol,
            _extended_verification: bool,
        ) -> efi_status {
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockSimpleTextInputProtocol` (no concurrent cross-thread access, as it is `!Sync`).
        /// When non-null, `key` must be aligned, valid for writes of `efi_input_key`, and disjoint
        /// from `self`.
        unsafe fn read_key_stroke_trampoline(
            self_ptr: *mut efi_simple_text_input_protocol,
            key: *mut efi_input_key,
        ) -> efi_status {
            if key.is_null() {
                return EFI_INVALID_PARAMETER;
            }
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            let next_key = {
                let mut state = mock.state.borrow_mut();
                state.expected_keys.pop_front().or(state.repeated_key)
            };
            let Some(k) = next_key else {
                return EFI_NOT_READY;
            };
            // SAFETY: Caller guarantees non-null `key` is aligned, valid for writes of
            // `efi_input_key`, and disjoint from `mock`.
            unsafe {
                *key = k;
            }
            EFI_SUCCESS
        }
    }
}

impl Drop for MockSimpleTextInputProtocol {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.verify();
        }
    }
}

/// Mock implementation of `efi_simple_text_output_protocol`.
#[repr(C)]
pub struct MockSimpleTextOutputProtocol {
    wrapper: ProtocolWrapper<efi_simple_text_output_protocol, Self>,
    /// Heap-allocated `simple_text_output_mode` accessed only through raw pointers so
    /// `wrapper.protocol.Mode` and trampoline writes never alias a Rust reference.
    mode: NonNull<simple_text_output_mode>,
}

// SAFETY: `MockSimpleTextOutputProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is
// `!Unpin` via `ProtocolWrapper`, and mutates only the separate heap allocation at `mode` via raw
// pointers.
unsafe impl ProtocolObject<efi_simple_text_output_protocol> for MockSimpleTextOutputProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl MockSimpleTextOutputProtocol {
    /// Creates a new heap-pinned `MockSimpleTextOutputProtocol` with `CursorVisible` set to
    /// `cursor_visibility`.
    pub fn new(cursor_visibility: bool) -> Pin<Box<Self>> {
        let mode = NonNull::new(Box::into_raw(Box::new(simple_text_output_mode {
            CursorVisible: cursor_visibility,
            ..Default::default()
        })))
        .expect("Box::into_raw is non-null");

        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_simple_text_output_protocol {
                Reset: Some(Self::reset_trampoline),
                OutputString: Some(Self::output_string_trampoline),
                TestString: Some(Self::test_string_trampoline),
                QueryMode: Some(Self::query_mode_trampoline),
                SetMode: Some(Self::set_mode_trampoline),
                SetAttribute: Some(Self::set_attribute_trampoline),
                ClearScreen: Some(Self::clear_screen_trampoline),
                SetCursorPosition: Some(Self::set_cursor_position_trampoline),
                EnableCursor: Some(Self::enable_cursor_trampoline),
                Mode: mode.as_ptr(),
            }),
            mode,
        })
    }

    /// Returns a pointer to the underlying `efi_simple_text_output_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table, must not narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_simple_text_output_protocol`, and must not hold a `&simple_text_output_mode` or
    /// `&mut simple_text_output_mode` reference to `(*protocol).Mode` across `SetMode`,
    /// `SetAttribute`, `SetCursorPosition`, or `EnableCursor` calls.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_simple_text_output_protocol {
        self.protocol_ptr()
    }

    /// Returns a copy of the current `simple_text_output_mode`.
    ///
    /// Returning by value prevents callers from holding a shared reference across trampoline
    /// writes to the heap-allocated `Mode` struct.
    pub fn mode(&self) -> simple_text_output_mode {
        crate::resume_pending_trampoline_panic();
        // SAFETY: `self.mode` points to a valid initialized `simple_text_output_mode` owned by
        // `self`, and `MockSimpleTextOutputProtocol` is `!Sync`.
        unsafe { self.mode.as_ptr().read() }
    }

    efiapi_fn! {
        unsafe fn reset_trampoline(
            _self_ptr: *mut efi_simple_text_output_protocol,
            _extended_verification: bool,
        ) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn output_string_trampoline(
            _self_ptr: *mut efi_simple_text_output_protocol,
            _string: *mut char16_t,
        ) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn test_string_trampoline(
            _self_ptr: *mut efi_simple_text_output_protocol,
            _string: *mut char16_t,
        ) -> efi_status {
            EFI_SUCCESS
        }

        unsafe fn query_mode_trampoline(
            _self_ptr: *mut efi_simple_text_output_protocol,
            _mode_number: usize,
            _columns: *mut usize,
            _rows: *mut usize,
        ) -> efi_status {
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockSimpleTextOutputProtocol` (no concurrent cross-thread access, as it is `!Sync`),
        /// and no `&simple_text_output_mode` or `&mut simple_text_output_mode` reference to
        /// `(*self_ptr).Mode` may be live during this call.
        unsafe fn set_mode_trampoline(
            self_ptr: *mut efi_simple_text_output_protocol,
            mode_number: usize,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: `mock.mode` is a separate heap allocation owned by `mock`. `Self` is `!Sync`,
            // `mode()` returns by value, and caller guarantees no live reference to `Mode` or
            // concurrent call.
            unsafe {
                (*mock.mode.as_ptr()).Mode = mode_number as i32;
            }
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockSimpleTextOutputProtocol` (no concurrent cross-thread access, as it is `!Sync`),
        /// and no `&simple_text_output_mode` or `&mut simple_text_output_mode` reference to
        /// `(*self_ptr).Mode` may be live during this call.
        unsafe fn set_attribute_trampoline(
            self_ptr: *mut efi_simple_text_output_protocol,
            attribute: usize,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: `mock.mode` is a separate heap allocation owned by `mock`. `Self` is `!Sync`,
            // `mode()` returns by value, and caller guarantees no live reference to `Mode` or
            // concurrent call.
            unsafe {
                (*mock.mode.as_ptr()).Attribute = attribute as i32;
            }
            EFI_SUCCESS
        }

        unsafe fn clear_screen_trampoline(
            _self_ptr: *mut efi_simple_text_output_protocol,
        ) -> efi_status {
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockSimpleTextOutputProtocol` (no concurrent cross-thread access, as it is `!Sync`),
        /// and no `&simple_text_output_mode` or `&mut simple_text_output_mode` reference to
        /// `(*self_ptr).Mode` may be live during this call.
        unsafe fn set_cursor_position_trampoline(
            self_ptr: *mut efi_simple_text_output_protocol,
            column: usize,
            row: usize,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: `mock.mode` is a separate heap allocation owned by `mock`. `Self` is `!Sync`,
            // `mode()` returns by value, and caller guarantees no live reference to `Mode` or
            // concurrent call.
            unsafe {
                (*mock.mode.as_ptr()).CursorColumn = column as i32;
                (*mock.mode.as_ptr()).CursorRow = row as i32;
            }
            EFI_SUCCESS
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `MockSimpleTextOutputProtocol` (no concurrent cross-thread access, as it is `!Sync`),
        /// and no `&simple_text_output_mode` or `&mut simple_text_output_mode` reference to
        /// `(*self_ptr).Mode` may be live during this call.
        unsafe fn enable_cursor_trampoline(
            self_ptr: *mut efi_simple_text_output_protocol,
            visible: bool,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: `mock.mode` is a separate heap allocation owned by `mock`. `Self` is `!Sync`,
            // `mode()` returns by value, and caller guarantees no live reference to `Mode` or
            // concurrent call.
            unsafe {
                (*mock.mode.as_ptr()).CursorVisible = visible;
            }
            EFI_SUCCESS
        }
    }
}

impl Drop for MockSimpleTextOutputProtocol {
    fn drop(&mut self) {
        // SAFETY: `self.mode` was allocated via `Box::into_raw` in `Self::new` and is uniquely
        // owned by `self`.
        unsafe {
            drop(Box::from_raw(self.mode.as_ptr()));
        }
    }
}

enum Tcp6CbState<T: ?Sized> {
    Empty,
    Installed(Box<T>),
    Running,
}

type Tcp6CbSlot<T> = RefCell<Tcp6CbState<T>>;
type Tcp6GetModeDataCb = dyn FnMut(
    *mut efi_tcp6_connection_state,
    *mut efi_tcp6_config_data,
    *mut efi_ip6_mode_data,
    *mut efi_managed_network_config_data,
    *mut efi_simple_network_mode,
) -> efi_status;

/// Moves an installed callback out of `slot` and marks the slot `Running` for the duration of
/// `call`. Re-entrant replacement via `on_*` is preserved; a re-entrant call to the same method
/// while `Running` panics (caught by `efiapi_fn!`) instead of silently returning `EFI_SUCCESS`.
fn invoke_tcp6_cb<T: ?Sized>(
    slot: &Tcp6CbSlot<T>,
    method: &'static str,
    call: impl FnOnce(&mut T) -> efi_status,
) -> efi_status {
    let cb = {
        let mut state = slot.borrow_mut();
        match core::mem::replace(&mut *state, Tcp6CbState::Empty) {
            Tcp6CbState::Empty => return EFI_SUCCESS,
            Tcp6CbState::Running => {
                *state = Tcp6CbState::Running;
                panic!("re-entrant MockTcp6Protocol::{method} call");
            }
            Tcp6CbState::Installed(cb) => {
                *state = Tcp6CbState::Running;
                cb
            }
        }
    };
    struct Restore<'a, T: ?Sized> {
        slot: &'a Tcp6CbSlot<T>,
        cb: Option<Box<T>>,
    }
    impl<T: ?Sized> Drop for Restore<'_, T> {
        fn drop(&mut self) {
            if let Some(cb) = self.cb.take()
                && let Ok(mut guard) = self.slot.try_borrow_mut()
                && matches!(*guard, Tcp6CbState::Running)
            {
                *guard = Tcp6CbState::Installed(cb);
            }
        }
    }
    let mut restore = Restore { slot, cb: Some(cb) };
    call(restore.cb.as_deref_mut().unwrap())
}

/// Mock implementation of `efi_tcp6_protocol`.
#[repr(C)]
pub struct MockTcp6Protocol {
    wrapper: ProtocolWrapper<efi_tcp6_protocol, Self>,
    get_mode_data_cb: Tcp6CbSlot<Tcp6GetModeDataCb>,
    configure_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_config_data) -> efi_status>,
    connect_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_connection_token) -> efi_status>,
    accept_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_listen_token) -> efi_status>,
    transmit_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_io_token) -> efi_status>,
    receive_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_io_token) -> efi_status>,
    close_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_close_token) -> efi_status>,
    cancel_cb: Tcp6CbSlot<dyn FnMut(*mut efi_tcp6_completion_token) -> efi_status>,
    poll_cb: Tcp6CbSlot<dyn FnMut() -> efi_status>,
}

// SAFETY: `MockTcp6Protocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is `!Unpin`
// via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_tcp6_protocol> for MockTcp6Protocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl MockTcp6Protocol {
    /// Creates a new heap-pinned `MockTcp6Protocol`.
    pub fn new() -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_tcp6_protocol {
                GetModeData: Some(Self::get_mode_data_trampoline),
                Configure: Some(Self::configure_trampoline),
                Connect: Some(Self::connect_trampoline),
                Accept: Some(Self::accept_trampoline),
                Transmit: Some(Self::transmit_trampoline),
                Receive: Some(Self::receive_trampoline),
                Close: Some(Self::close_trampoline),
                Cancel: Some(Self::cancel_trampoline),
                Poll: Some(Self::poll_trampoline),
            }),
            get_mode_data_cb: RefCell::new(Tcp6CbState::Empty),
            configure_cb: RefCell::new(Tcp6CbState::Empty),
            connect_cb: RefCell::new(Tcp6CbState::Empty),
            accept_cb: RefCell::new(Tcp6CbState::Empty),
            transmit_cb: RefCell::new(Tcp6CbState::Empty),
            receive_cb: RefCell::new(Tcp6CbState::Empty),
            close_cb: RefCell::new(Tcp6CbState::Empty),
            cancel_cb: RefCell::new(Tcp6CbState::Empty),
            poll_cb: RefCell::new(Tcp6CbState::Empty),
        })
    }

    /// Returns a pointer to the underlying `efi_tcp6_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_tcp6_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_tcp6_protocol {
        self.protocol_ptr()
    }

    /// Sets a custom callback for `GetModeData`.
    pub fn on_get_mode_data(
        &self,
        cb: impl FnMut(
            *mut efi_tcp6_connection_state,
            *mut efi_tcp6_config_data,
            *mut efi_ip6_mode_data,
            *mut efi_managed_network_config_data,
            *mut efi_simple_network_mode,
        ) -> efi_status
        + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        *self.get_mode_data_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Configure`.
    pub fn on_configure(&self, cb: impl FnMut(*mut efi_tcp6_config_data) -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.configure_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Connect`.
    pub fn on_connect(
        &self,
        cb: impl FnMut(*mut efi_tcp6_connection_token) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        *self.connect_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Accept`.
    pub fn on_accept(&self, cb: impl FnMut(*mut efi_tcp6_listen_token) -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.accept_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Transmit`.
    pub fn on_transmit(&self, cb: impl FnMut(*mut efi_tcp6_io_token) -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.transmit_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Receive`.
    pub fn on_receive(&self, cb: impl FnMut(*mut efi_tcp6_io_token) -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.receive_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Close`.
    pub fn on_close(&self, cb: impl FnMut(*mut efi_tcp6_close_token) -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.close_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Cancel`.
    pub fn on_cancel(
        &self,
        cb: impl FnMut(*mut efi_tcp6_completion_token) -> efi_status + 'static,
    ) {
        crate::resume_pending_trampoline_panic();
        *self.cancel_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    /// Sets a custom callback for `Poll`.
    pub fn on_poll(&self, cb: impl FnMut() -> efi_status + 'static) {
        crate::resume_pending_trampoline_panic();
        *self.poll_cb.borrow_mut() = Tcp6CbState::Installed(Box::new(cb));
    }

    efiapi_fn! {
        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn get_mode_data_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            tcp6_state: *mut efi_tcp6_connection_state,
            tcp6_config_data: *mut efi_tcp6_config_data,
            ip6_mode_data: *mut efi_ip6_mode_data,
            mnp_config_data: *mut efi_managed_network_config_data,
            snp_mode_data: *mut efi_simple_network_mode,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.get_mode_data_cb, "GetModeData", |cb| {
                cb(tcp6_state, tcp6_config_data, ip6_mode_data, mnp_config_data, snp_mode_data)
            })
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn configure_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            tcp6_config_data: *mut efi_tcp6_config_data,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.configure_cb, "Configure", |cb| cb(tcp6_config_data))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn connect_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            connection_token: *mut efi_tcp6_connection_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.connect_cb, "Connect", |cb| cb(connection_token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn accept_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            listen_token: *mut efi_tcp6_listen_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.accept_cb, "Accept", |cb| cb(listen_token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn transmit_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            token: *mut efi_tcp6_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.transmit_cb, "Transmit", |cb| cb(token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn receive_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            token: *mut efi_tcp6_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.receive_cb, "Receive", |cb| cb(token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn close_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            close_token: *mut efi_tcp6_close_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.close_cb, "Close", |cb| cb(close_token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn cancel_trampoline(
            self_ptr: *mut efi_tcp6_protocol,
            completion_token: *mut efi_tcp6_completion_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.cancel_cb, "Cancel", |cb| cb(completion_token))
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `MockTcp6Protocol` (no
        /// concurrent cross-thread access, as it is `!Sync`).
        unsafe fn poll_trampoline(self_ptr: *mut efi_tcp6_protocol) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let mock = unsafe { Self::from_protocol(self_ptr) };
            invoke_tcp6_cb(&mock.poll_cb, "Poll", |cb| cb())
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn test_mock_service_binding_protocol() {
        let binding = MockServiceBindingProtocol::new();
        let proto = binding.as_ref().protocol();
        let fake_child: efi_handle = core::ptr::without_provenance_mut(0x1234);
        binding.expect_create_child(fake_child, EFI_SUCCESS);
        binding.expect_destroy_child(fake_child, EFI_SUCCESS);

        let mut out_handle: efi_handle = core::ptr::null_mut();
        // SAFETY: `proto` and `out_handle` are valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*proto).CreateChild.unwrap())(proto, &mut out_handle) });
        assert_eq!(fake_child, out_handle);
        // SAFETY: `proto` is valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*proto).DestroyChild.unwrap())(proto, fake_child) });
        binding.verify();
    }

    #[test]
    #[should_panic(expected = "unexpected MockServiceBindingProtocol::CreateChild")]
    fn test_service_binding_unexpected_create_child_panics() {
        let binding = MockServiceBindingProtocol::new();
        let proto = binding.as_ref().protocol();
        let mut out_handle: efi_handle = core::ptr::null_mut();
        // SAFETY: `proto` and `out_handle` are valid.
        let status = unsafe { ((*proto).CreateChild.unwrap())(proto, &mut out_handle) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "unexpected MockServiceBindingProtocol::DestroyChild")]
    fn test_service_binding_unexpected_destroy_child_panics() {
        let binding = MockServiceBindingProtocol::new();
        let proto = binding.as_ref().protocol();
        // SAFETY: `proto` is valid.
        let status = unsafe { ((*proto).DestroyChild.unwrap())(proto, core::ptr::null_mut()) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "assertion `left == right` failed")]
    fn test_service_binding_mismatched_destroy_child_preserves_expectation() {
        let binding = MockServiceBindingProtocol::new();
        let proto = binding.as_ref().protocol();
        let expected: efi_handle = core::ptr::without_provenance_mut(0x1234);
        let wrong: efi_handle = core::ptr::without_provenance_mut(0x5678);
        binding.expect_destroy_child(expected, EFI_SUCCESS);
        // SAFETY: `proto` is valid.
        let status = unsafe { ((*proto).DestroyChild.unwrap())(proto, wrong) };
        #[cfg(panic = "unwind")]
        {
            assert_eq!(efi::EFI_ABORTED, status);
            assert_eq!(1, binding.state.borrow().destroy_child_queue.len());
        }
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "unconsumed Read expectation")]
    fn test_serial_unconsumed_expectation_panics_on_drop() {
        let serial = MockSerialIoProtocol::new();
        serial.expect_read("never_read");
    }

    #[test]
    #[should_panic(expected = "buffer too small")]
    fn test_serial_read_small_buffer_preserves_expectation() {
        let serial = MockSerialIoProtocol::new();
        let proto = serial.as_ref().protocol();
        serial.expect_read("abcd");
        let mut buf = [0u8; 2];
        let mut len = buf.len();
        // SAFETY: `proto` and `buf` are valid.
        let status = unsafe { ((*proto).Read.unwrap())(proto, &mut len, buf.as_mut_ptr().cast()) };
        #[cfg(panic = "unwind")]
        {
            assert_eq!(efi::EFI_ABORTED, status);
            assert_eq!(1, serial.state.borrow().expected_reads.len());
        }
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "BMP")]
    fn test_text_input_rejects_non_bmp_char() {
        let text_in = MockSimpleTextInputProtocol::new();
        text_in.expect_read_key_stroke('\u{1F600}');
    }

    #[test]
    fn test_mock_serial_and_text_input() {
        let serial = MockSerialIoProtocol::new();
        let serial_proto = serial.as_ref().protocol();
        serial.expect_read("abc");
        serial.expect_read("");
        let mut buf = [0u8; 3];
        let mut len = buf.len();
        // SAFETY: `serial_proto` and `buf` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*serial_proto).Read.unwrap())(serial_proto, &mut len, buf.as_mut_ptr().cast())
        });
        assert_eq!(b"abc", &buf);

        // Empty read succeeds even with a null buffer.
        // SAFETY: `serial_proto` and `len` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*serial_proto).Read.unwrap())(serial_proto, &mut len, core::ptr::null_mut())
        });
        assert_eq!(0, len);

        // Write records bytes into `written_bytes`.
        let mut out = *b"hi";
        let mut out_len = out.len();
        // SAFETY: `serial_proto` and `out` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*serial_proto).Write.unwrap())(serial_proto, &mut out_len, out.as_mut_ptr().cast())
        });
        assert_eq!(b"hi", &*serial.written_bytes());
        assert_eq!(efi_parity_type::DefaultParity, serial.mode().Parity);
        serial.verify();

        let text_in = MockSimpleTextInputProtocol::new();
        let text_proto = text_in.as_ref().protocol();
        text_in.expect_read_key_strokes(&['x', 'y']);
        let mut key = efi_input_key { ScanCode: 0, UnicodeChar: 0 };
        // SAFETY: `text_proto` and `key` are valid.
        unsafe {
            assert_eq!(EFI_SUCCESS, ((*text_proto).ReadKeyStroke.unwrap())(text_proto, &mut key));
            assert_eq!('x' as u16, key.UnicodeChar);
            assert_eq!(EFI_SUCCESS, ((*text_proto).ReadKeyStroke.unwrap())(text_proto, &mut key));
            assert_eq!('y' as u16, key.UnicodeChar);
            assert_eq!(EFI_NOT_READY, ((*text_proto).ReadKeyStroke.unwrap())(text_proto, &mut key));
        }
        text_in.verify();

        let text_out = MockSimpleTextOutputProtocol::new(true);
        let out_proto = text_out.as_ref().protocol();
        // SAFETY: `out_proto` and `(*out_proto).Mode` are valid.
        unsafe {
            assert!((*(*out_proto).Mode).CursorVisible);
            assert_eq!(EFI_SUCCESS, ((*out_proto).EnableCursor.unwrap())(out_proto, false));
            assert!(!(*(*out_proto).Mode).CursorVisible);
            assert_eq!(EFI_SUCCESS, ((*out_proto).SetCursorPosition.unwrap())(out_proto, 3, 7));
        }
        assert_eq!(3, text_out.mode().CursorColumn);
        assert_eq!(7, text_out.mode().CursorRow);
    }

    #[test]
    fn test_mock_tcp6_protocol() {
        let poll_count = Rc::new(Cell::new(0usize));
        let poll_count_cb = Rc::clone(&poll_count);

        let tcp6 = MockTcp6Protocol::new();
        let proto = tcp6.as_ref().protocol();
        tcp6.on_poll(move || {
            poll_count_cb.set(poll_count_cb.get() + 1);
            EFI_NOT_READY
        });

        // SAFETY: `proto` is valid.
        assert_eq!(EFI_NOT_READY, unsafe { ((*proto).Poll.unwrap())(proto) });
        // SAFETY: `proto` is valid.
        assert_eq!(EFI_NOT_READY, unsafe { ((*proto).Poll.unwrap())(proto) });
        assert_eq!(2, poll_count.get());
        // SAFETY: `proto` is valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*proto).Configure.unwrap())(proto, core::ptr::null_mut())
        });
    }

    #[test]
    #[should_panic(expected = "tcp6 boom")]
    fn test_tcp6_callback_panic_resumes_on_drop() {
        let tcp6 = MockTcp6Protocol::new();
        let proto = tcp6.as_ref().protocol();
        tcp6.on_poll(|| panic!("tcp6 boom"));
        // SAFETY: `proto` is valid.
        let status = unsafe { ((*proto).Poll.unwrap())(proto) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }

    #[test]
    #[should_panic(expected = "re-entrant MockTcp6Protocol::Poll call")]
    fn test_tcp6_reentrant_same_method_panics() {
        let tcp6 = MockTcp6Protocol::new();
        let proto = tcp6.as_ref().protocol();
        tcp6.on_poll(move || {
            // SAFETY: `proto` stays valid for the duration of the test on the current thread.
            unsafe { ((*proto).Poll.unwrap())(proto) }
        });
        // SAFETY: `proto` is valid.
        let status = unsafe { ((*proto).Poll.unwrap())(proto) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }
}
