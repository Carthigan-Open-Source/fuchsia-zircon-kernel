// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `StdioFileProtocol` wrapper around a C standard library `FILE*`.

use core::cell::Cell;
use core::ffi::{c_long, c_void};
use core::marker::{PhantomData, PhantomPinned};
use core::pin::Pin;

use efi::{
    EFI_BAD_BUFFER_SIZE, EFI_BUFFER_TOO_SMALL, EFI_DEVICE_ERROR, EFI_FILE_INFO_GUID,
    EFI_FILE_INFO_HEADER_SIZE, EFI_FILE_PROTOCOL_LATEST_REVISION, EFI_INVALID_PARAMETER,
    EFI_SUCCESS, EFI_UNSUPPORTED, char16_t, efi_file_info, efi_file_io_token, efi_file_protocol,
    efi_guid, efi_status,
};

use crate::{ProtocolObject, ProtocolWrapper, efiapi_fn};

/// Opaque C `FILE` handle used by [`StdioFileProtocol`].
#[repr(C)]
pub struct CFile {
    _data: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

mod stdio_ffi {
    use core::ffi::{c_int, c_long, c_void};

    use super::CFile;

    pub const SEEK_SET: c_int = 0;
    pub const SEEK_END: c_int = 2;

    // SAFETY: Standard C stdio functions from libc and POSIX fstat/ftruncate shims defined in
    // `stdio_file_shim.c` with matching C signatures.
    unsafe extern "C" {
        pub fn fclose(stream: *mut CFile) -> c_int;
        pub fn fflush(stream: *mut CFile) -> c_int;
        pub fn fread(ptr: *mut c_void, size: usize, nmemb: usize, stream: *mut CFile) -> usize;
        pub fn fwrite(ptr: *const c_void, size: usize, nmemb: usize, stream: *mut CFile) -> usize;
        pub fn ftell(stream: *mut CFile) -> c_long;
        pub fn fseek(stream: *mut CFile, offset: c_long, whence: c_int) -> c_int;

        pub fn efi_testing_stdio_file_stat(
            file: *mut CFile,
            file_size: *mut u64,
            physical_size: *mut u64,
        ) -> c_int;
        pub fn efi_testing_stdio_file_truncate(file: *mut CFile, file_size: u64) -> c_int;
    }
}

/// Wraps `efi_file_protocol` to support reading/writing a host file via stdio.
#[repr(C)]
pub struct StdioFileProtocol {
    wrapper: ProtocolWrapper<efi_file_protocol, Self>,
    stdio_file: Cell<*mut CFile>,
}

// SAFETY: `StdioFileProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is `!Unpin`
// via `ProtocolWrapper`, and mutates only through `Cell`.
unsafe impl ProtocolObject<efi_file_protocol> for StdioFileProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl StdioFileProtocol {
    /// Creates a new heap-pinned `StdioFileProtocol`, taking ownership of `stdio_file`.
    ///
    /// # Safety
    ///
    /// `stdio_file` must be either null or a valid, open, exclusively owned C `FILE*` that may be
    /// closed with `fclose` when [`Self::close`] or [`Drop::drop`] runs.
    pub unsafe fn new(stdio_file: *mut CFile) -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_file_protocol {
                Revision: EFI_FILE_PROTOCOL_LATEST_REVISION,
                Open: Some(Self::open_trampoline),
                Close: Some(Self::close_trampoline),
                Delete: Some(Self::delete_trampoline),
                Read: Some(Self::read_trampoline),
                Write: Some(Self::write_trampoline),
                GetPosition: Some(Self::get_position_trampoline),
                SetPosition: Some(Self::set_position_trampoline),
                GetInfo: Some(Self::get_info_trampoline),
                SetInfo: Some(Self::set_info_trampoline),
                Flush: Some(Self::flush_trampoline),
                OpenEx: Some(Self::open_ex_trampoline),
                ReadEx: Some(Self::read_ex_trampoline),
                WriteEx: Some(Self::write_ex_trampoline),
                FlushEx: Some(Self::flush_ex_trampoline),
            }),
            stdio_file: Cell::new(stdio_file),
        })
    }

    /// Returns a pointer to the underlying `efi_file_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, aligned pointer to the initialized protocol table with shared
    /// full-`Self` provenance that remains valid until `self` is dropped. Callers must not mutate
    /// the protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_file_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_file_protocol {
        self.protocol_ptr()
    }

    /// Returns the underlying `FILE*`.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns either null (if constructed with null or already closed) or a valid, open `FILE*`
    /// exclusively owned by `self` until [`Self::close`] or [`Drop::drop`]. Callers must not
    /// call `fclose` on the returned pointer.
    pub fn stdio_file(&self) -> *mut CFile {
        crate::resume_pending_trampoline_panic();
        self.stdio_file.get()
    }

    /// Recovers the `StdioFileProtocol` instance from its `efi_file_protocol` pointer.
    ///
    /// # Safety
    ///
    /// `file` must satisfy [`ProtocolObject::from_protocol`] for `StdioFileProtocol` (including
    /// no concurrent cross-thread access, as `StdioFileProtocol` is `!Sync`, and calls only on the
    /// owning thread, as it is `!Send`).
    pub unsafe fn from_protocol<'a>(file: *mut efi_file_protocol) -> &'a Self {
        // SAFETY: Caller guarantees `file` satisfies `ProtocolObject::from_protocol`.
        unsafe { <Self as ProtocolObject<efi_file_protocol>>::from_protocol(file) }
    }

    /// Opens a file relative to this file (unsupported on `StdioFileProtocol`).
    ///
    /// # Safety
    ///
    /// Raw pointers may be passed by EFI callers; none are dereferenced.
    pub unsafe fn open(
        &self,
        _new_handle: *mut *mut efi_file_protocol,
        _filename: *const char16_t,
        _open_mode: u64,
        _attributes: u64,
    ) -> efi_status {
        EFI_UNSUPPORTED
    }

    /// Closes the underlying `FILE*`.
    pub fn close(&self) -> efi_status {
        let file = self.stdio_file.replace(core::ptr::null_mut());
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        // SAFETY: `file` is a non-null, exclusively owned open `FILE*`.
        if unsafe { stdio_ffi::fclose(file) } == 0 { EFI_SUCCESS } else { EFI_DEVICE_ERROR }
    }

    /// Deletes the file (unsupported on `StdioFileProtocol`).
    pub fn delete(&self) -> efi_status {
        EFI_UNSUPPORTED
    }

    /// Reads up to `*len` bytes from `stdio_file` into `buf`.
    ///
    /// # Safety
    ///
    /// - If non-null, `len` must be aligned, valid for reads and writes of `usize`, and disjoint
    ///   from `self` and the underlying `FILE`.
    /// - If `*len > 0` and `buf` is non-null, `buf` must be valid for writes of `*len` bytes and
    ///   disjoint from `self`, `len`, and the underlying `FILE` (null `buf` returns
    ///   `EFI_INVALID_PARAMETER`).
    /// - For update streams (such as `tmpfile()`), callers must observe ISO C11 7.21.5.3p7 by
    ///   calling `flush` or `set_position` between writes and reads.
    pub unsafe fn read(&self, len: *mut usize, buf: *mut c_void) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        if len.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `len` is non-null and caller guarantees it is valid for reads.
        let requested = unsafe { *len };
        if requested == 0 {
            return EFI_SUCCESS;
        }
        if buf.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `file` is an open owned `FILE*`, `requested > 0`, and caller guarantees non-null
        // `buf` is valid for writes of `requested` bytes and `len` is valid for writes.
        unsafe {
            *len = stdio_ffi::fread(buf, 1, requested, file);
        }
        EFI_SUCCESS
    }

    /// Writes up to `*len` bytes from `buf` into `stdio_file`.
    ///
    /// # Safety
    ///
    /// - If non-null, `len` must be aligned, valid for reads and writes of `usize`, and disjoint
    ///   from `self` and the underlying `FILE`.
    /// - If `*len > 0` and `buf` is non-null, `buf` must be valid for reads of `*len` initialized
    ///   bytes and disjoint from `self`, `len`, and the underlying `FILE` (null `buf` returns
    ///   `EFI_INVALID_PARAMETER`).
    /// - For update streams (such as `tmpfile()`), callers must observe ISO C11 7.21.5.3p7 by
    ///   calling `set_position` after a non-EOF read before writing.
    pub unsafe fn write(&self, len: *mut usize, buf: *const c_void) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        if len.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `len` is non-null and caller guarantees it is valid for reads.
        let requested = unsafe { *len };
        if requested == 0 {
            return EFI_SUCCESS;
        }
        if buf.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `file` is an open owned `FILE*`, `requested > 0`, and caller guarantees non-null
        // `buf` is valid for reads of `requested` initialized bytes and `len` is valid for writes.
        unsafe {
            *len = stdio_ffi::fwrite(buf, 1, requested, file);
        }
        EFI_SUCCESS
    }

    /// Retrieves the current file cursor position.
    ///
    /// # Safety
    ///
    /// If non-null, `position` must be aligned, valid for writes of `u64`, and disjoint from
    /// `self` and the underlying `FILE`.
    pub unsafe fn get_position(&self, position: *mut u64) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        if position.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `file` is a non-null open owned `FILE*`.
        let pos = unsafe { stdio_ffi::ftell(file) };
        if pos < 0 {
            return EFI_DEVICE_ERROR;
        }
        // SAFETY: `position` is non-null and caller guarantees it is valid for writes.
        unsafe {
            *position = pos as u64;
        }
        EFI_SUCCESS
    }

    /// Sets the current file cursor position (`u64::MAX` seeks to end of file per UEFI).
    pub fn set_position(&self, position: u64) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        let (offset, whence) = if position == u64::MAX {
            (0, stdio_ffi::SEEK_END)
        } else {
            let Ok(offset) = c_long::try_from(position) else {
                return EFI_DEVICE_ERROR;
            };
            (offset, stdio_ffi::SEEK_SET)
        };
        // SAFETY: `file` is a non-null open owned `FILE*`.
        if unsafe { stdio_ffi::fseek(file, offset, whence) } == 0 {
            EFI_SUCCESS
        } else {
            EFI_DEVICE_ERROR
        }
    }

    /// Queries `efi_file_info` metadata (`FileSize` and `PhysicalSize`) via `fstat`.
    ///
    /// # Safety
    ///
    /// - If non-null, `info_type` must be aligned and valid for reads of `efi_guid`, and
    ///   `buf_size` must be aligned, valid for reads and writes of `usize`, and disjoint from
    ///   `self` and the underlying `FILE`.
    /// - If `*buf_size >= EFI_FILE_INFO_HEADER_SIZE + size_of::<char16_t>()` and `buf` is
    ///   non-null, `[buf, buf + INFO_SIZE)` must lie within a single allocation valid for writes
    ///   and disjoint from `self`, `buf_size`, and the underlying `FILE` (null `buf` returns
    ///   `EFI_INVALID_PARAMETER`).
    pub unsafe fn get_info(
        &self,
        info_type: *const efi_guid,
        buf_size: *mut usize,
        buf: *mut c_void,
    ) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        if info_type.is_null() || buf_size.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `info_type` is non-null and caller guarantees it is valid for reads.
        if unsafe { *info_type } != EFI_FILE_INFO_GUID {
            return EFI_UNSUPPORTED;
        }

        const {
            assert!(EFI_FILE_INFO_HEADER_SIZE == core::mem::size_of::<efi_file_info>());
        }
        const INFO_SIZE: usize = EFI_FILE_INFO_HEADER_SIZE + core::mem::size_of::<char16_t>();

        // SAFETY: `buf_size` is non-null and caller guarantees it is valid for reads and writes.
        let requested_size = unsafe { *buf_size };
        // SAFETY: `buf_size` is non-null and caller guarantees it is valid for writes.
        unsafe {
            *buf_size = INFO_SIZE;
        }
        if requested_size < INFO_SIZE {
            return EFI_BUFFER_TOO_SMALL;
        }
        if buf.is_null() {
            return EFI_INVALID_PARAMETER;
        }

        let mut file_size = 0u64;
        let mut physical_size = 0u64;
        // SAFETY: `file` is a non-null open owned `FILE*` and the output pointers are valid stack
        // locals.
        if unsafe {
            stdio_ffi::efi_testing_stdio_file_stat(file, &mut file_size, &mut physical_size)
        } != 0
        {
            return EFI_DEVICE_ERROR;
        }

        // SAFETY: `buf` is non-null and caller guarantees it is valid for writes of `INFO_SIZE`
        // bytes. `efi_file_info` is a plain C struct for which all-zero is valid. Using
        // `write_unaligned` avoids requiring caller alignment on `void* buf`, and deriving the
        // trailing `FileName` NUL terminator pointer from `buf` preserves full buffer provenance.
        unsafe {
            buf.cast::<efi_file_info>().write_unaligned(efi_file_info {
                Size: INFO_SIZE as u64,
                FileSize: file_size,
                PhysicalSize: physical_size,
                ..core::mem::zeroed()
            });
            buf.cast::<u8>().add(EFI_FILE_INFO_HEADER_SIZE).cast::<char16_t>().write_unaligned(0);
        }

        EFI_SUCCESS
    }

    /// Updates `efi_file_info` metadata (`FileSize`) via `ftruncate`.
    ///
    /// # Safety
    ///
    /// - If non-null, `info_type` must be aligned and valid for reads of `efi_guid`.
    /// - If `buf_size >= size_of::<efi_file_info>()` and `buf` is non-null,
    ///   `[buf, buf + offset_of!(efi_file_info, FileSize) + size_of::<u64>())` must lie within a
    ///   single allocation with initialized `FileSize` bytes valid for reads (null `buf` returns
    ///   `EFI_INVALID_PARAMETER`).
    pub unsafe fn set_info(
        &self,
        info_type: *const efi_guid,
        buf_size: usize,
        buf: *mut c_void,
    ) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        if info_type.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        // SAFETY: `info_type` is non-null and caller guarantees it is valid for reads.
        if unsafe { *info_type } != EFI_FILE_INFO_GUID {
            return EFI_UNSUPPORTED;
        }

        if buf_size < core::mem::size_of::<efi_file_info>() {
            return EFI_BAD_BUFFER_SIZE;
        }
        if buf.is_null() {
            return EFI_INVALID_PARAMETER;
        }

        // Read only `FileSize` so callers that leave unrelated `efi_file_info` fields
        // uninitialized (or pass an unaligned buffer) do not trigger UB.
        // SAFETY: `buf` is non-null, `buf_size >= size_of::<efi_file_info>()`, and caller
        // guarantees `FileSize` at `offset_of!(efi_file_info, FileSize)` is readable.
        let file_size = unsafe {
            buf.cast::<u8>()
                .add(core::mem::offset_of!(efi_file_info, FileSize))
                .cast::<u64>()
                .read_unaligned()
        };
        // SAFETY: `file` is a non-null open owned `FILE*`.
        if unsafe { stdio_ffi::efi_testing_stdio_file_truncate(file, file_size) } < 0 {
            return EFI_DEVICE_ERROR;
        }

        EFI_SUCCESS
    }

    /// Flushes `stdio_file` via `fflush`.
    pub fn flush(&self) -> efi_status {
        let file = self.stdio_file.get();
        if file.is_null() {
            return EFI_DEVICE_ERROR;
        }
        // SAFETY: `file` is a non-null open owned `FILE*`.
        if unsafe { stdio_ffi::fflush(file) } == 0 { EFI_SUCCESS } else { EFI_DEVICE_ERROR }
    }

    /// Opens a file asynchronously (unsupported on `StdioFileProtocol`).
    ///
    /// # Safety
    ///
    /// Raw pointers may be passed by EFI callers; none are dereferenced.
    pub unsafe fn open_ex(
        &self,
        _new_handle: *mut *mut efi_file_protocol,
        _filename: *mut char16_t,
        _open_mode: u64,
        _attributes: u64,
        _token: *mut efi_file_io_token,
    ) -> efi_status {
        EFI_UNSUPPORTED
    }

    /// Reads from a file asynchronously (unsupported on `StdioFileProtocol`).
    ///
    /// # Safety
    ///
    /// Raw pointers may be passed by EFI callers; none are dereferenced.
    pub unsafe fn read_ex(&self, _token: *mut efi_file_io_token) -> efi_status {
        EFI_UNSUPPORTED
    }

    /// Writes to a file asynchronously (unsupported on `StdioFileProtocol`).
    ///
    /// # Safety
    ///
    /// Raw pointers may be passed by EFI callers; none are dereferenced.
    pub unsafe fn write_ex(&self, _token: *mut efi_file_io_token) -> efi_status {
        EFI_UNSUPPORTED
    }

    /// Flushes a file asynchronously (unsupported on `StdioFileProtocol`).
    ///
    /// # Safety
    ///
    /// Raw pointers may be passed by EFI callers; none are dereferenced.
    pub unsafe fn flush_ex(&self, _token: *mut efi_file_io_token) -> efi_status {
        EFI_UNSUPPORTED
    }

    efiapi_fn! {
        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::open`].
        unsafe fn open_trampoline(
            self_ptr: *mut efi_file_protocol,
            new_handle: *mut *mut efi_file_protocol,
            filename: *const char16_t,
            open_mode: u64,
            attributes: u64,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `open`'s `# Safety` preconditions.
            unsafe { proto.open(new_handle, filename, open_mode, attributes) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`].
        unsafe fn close_trampoline(self_ptr: *mut efi_file_protocol) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            proto.close()
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`].
        unsafe fn delete_trampoline(self_ptr: *mut efi_file_protocol) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            proto.delete()
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::read`].
        unsafe fn read_trampoline(
            self_ptr: *mut efi_file_protocol,
            len: *mut usize,
            buf: *mut c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `read`'s `# Safety` preconditions.
            unsafe { proto.read(len, buf) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::write`].
        unsafe fn write_trampoline(
            self_ptr: *mut efi_file_protocol,
            len: *mut usize,
            buf: *const c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `write`'s `# Safety` preconditions.
            unsafe { proto.write(len, buf) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::get_position`].
        unsafe fn get_position_trampoline(
            self_ptr: *mut efi_file_protocol,
            position: *mut u64,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `get_position`'s `# Safety`
            // preconditions.
            unsafe { proto.get_position(position) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`].
        unsafe fn set_position_trampoline(
            self_ptr: *mut efi_file_protocol,
            position: u64,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            proto.set_position(position)
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::get_info`].
        unsafe fn get_info_trampoline(
            self_ptr: *mut efi_file_protocol,
            info_type: *const efi_guid,
            buf_size: *mut usize,
            buf: *mut c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `get_info`'s `# Safety` preconditions.
            unsafe { proto.get_info(info_type, buf_size, buf) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::set_info`].
        unsafe fn set_info_trampoline(
            self_ptr: *mut efi_file_protocol,
            info_type: *const efi_guid,
            buf_size: usize,
            buf: *mut c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `set_info`'s `# Safety` preconditions.
            unsafe { proto.set_info(info_type, buf_size, buf) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`].
        unsafe fn flush_trampoline(self_ptr: *mut efi_file_protocol) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            proto.flush()
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::open_ex`].
        unsafe fn open_ex_trampoline(
            self_ptr: *mut efi_file_protocol,
            new_handle: *mut *mut efi_file_protocol,
            filename: *mut char16_t,
            open_mode: u64,
            attributes: u64,
            token: *mut efi_file_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `open_ex`'s `# Safety` preconditions.
            unsafe { proto.open_ex(new_handle, filename, open_mode, attributes, token) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::read_ex`].
        unsafe fn read_ex_trampoline(
            self_ptr: *mut efi_file_protocol,
            token: *mut efi_file_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `read_ex`'s `# Safety` preconditions.
            unsafe { proto.read_ex(token) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::write_ex`].
        unsafe fn write_ex_trampoline(
            self_ptr: *mut efi_file_protocol,
            token: *mut efi_file_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `write_ex`'s `# Safety` preconditions.
            unsafe { proto.write_ex(token) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`Self::from_protocol`]; remaining parameters must satisfy
        /// [`Self::flush_ex`].
        unsafe fn flush_ex_trampoline(
            self_ptr: *mut efi_file_protocol,
            token: *mut efi_file_io_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let proto = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees arguments satisfy `flush_ex`'s `# Safety` preconditions.
            unsafe { proto.flush_ex(token) }
        }
    }
}

impl Drop for StdioFileProtocol {
    fn drop(&mut self) {
        let file = *self.stdio_file.get_mut();
        if !file.is_null() {
            // SAFETY: `StdioFileProtocol` owns `file` (`FILE*`) and closes it on drop.
            unsafe {
                let _ = stdio_ffi::fclose(file);
            }
        }
    }
}

#[cfg(all(test, not(target_os = "fuchsia")))]
mod tests {
    use super::*;

    #[test]
    fn test_stdio_file_protocol() {
        // SAFETY: Standard libc `tmpfile` declaration with matching C signature.
        unsafe extern "C" {
            fn tmpfile() -> *mut CFile;
        }
        // SAFETY: `tmpfile()` creates an anonymous temporary `FILE*`.
        let fp = unsafe { tmpfile() };
        assert!(!fp.is_null());

        // SAFETY: `fp` is a valid, exclusively owned `FILE*` returned by `tmpfile()`.
        let stdio_proto = unsafe { StdioFileProtocol::new(fp) };
        let protocol = stdio_proto.as_ref().protocol();

        let data = b"hello uefi stdio";
        let mut write_len = data.len();
        // SAFETY: `protocol` and `data` are valid for `write_len` bytes.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).Write.unwrap())(protocol, &mut write_len, data.as_ptr().cast())
        });
        assert_eq!(data.len(), write_len);

        // SAFETY: `protocol` is valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Flush.unwrap())(protocol) });

        // Seek back to start and read back.
        // SAFETY: `protocol` is valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).SetPosition.unwrap())(protocol, 0) });

        let mut pos = 99u64;
        // SAFETY: `protocol` and `pos` are valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).GetPosition.unwrap())(protocol, &mut pos) });
        assert_eq!(0, pos);

        let mut read_buf = [0u8; 16];
        let mut read_len = read_buf.len();
        // SAFETY: `protocol` and `read_buf` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).Read.unwrap())(protocol, &mut read_len, read_buf.as_mut_ptr().cast())
        });
        assert_eq!(data.len(), read_len);
        assert_eq!(data, &read_buf);

        // Zero-length read/write with null buffer must succeed without calling C `fread`/`fwrite`.
        let mut zero_len = 0usize;
        // SAFETY: `protocol` and `zero_len` are valid; null buffer is permitted when `*len == 0`.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).Write.unwrap())(protocol, &mut zero_len, core::ptr::null())
        });
        assert_eq!(0, zero_len);
        // SAFETY: `protocol` and `zero_len` are valid; null buffer is permitted when `*len == 0`.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).Read.unwrap())(protocol, &mut zero_len, core::ptr::null_mut())
        });
        assert_eq!(0, zero_len);

        // Query file info via GetInfo (buffer must hold `efi_file_info` + 1 `char16_t`).
        #[repr(C)]
        struct FileInfoWithChar {
            info: efi_file_info,
            name: [char16_t; 1],
        }
        // SAFETY: Zero-initializing `FileInfoWithChar`.
        let mut info_buf: FileInfoWithChar = unsafe { core::mem::zeroed() };
        let mut small_size = 0usize;
        // SAFETY: `protocol`, `EFI_FILE_INFO_GUID`, and `small_size` are valid.
        assert_eq!(EFI_BUFFER_TOO_SMALL, unsafe {
            ((*protocol).GetInfo.unwrap())(
                protocol,
                &EFI_FILE_INFO_GUID,
                &mut small_size,
                core::ptr::null_mut(),
            )
        });
        assert_eq!(EFI_FILE_INFO_HEADER_SIZE + core::mem::size_of::<char16_t>(), small_size);

        let mut info_size = core::mem::size_of::<FileInfoWithChar>();
        // SAFETY: `protocol`, `EFI_FILE_INFO_GUID`, `info_size`, and `info_buf` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).GetInfo.unwrap())(
                protocol,
                &EFI_FILE_INFO_GUID,
                &mut info_size,
                (&raw mut info_buf).cast(),
            )
        });
        assert_eq!(data.len() as u64, info_buf.info.FileSize);

        // Truncate to 5 bytes via SetInfo.
        info_buf.info.FileSize = 5;
        // SAFETY: `protocol`, `EFI_FILE_INFO_GUID`, and `info_buf` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).SetInfo.unwrap())(
                protocol,
                &EFI_FILE_INFO_GUID,
                info_size,
                (&raw mut info_buf).cast(),
            )
        });
        // SAFETY: `protocol`, `EFI_FILE_INFO_GUID`, `info_size`, and `info_buf` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).GetInfo.unwrap())(
                protocol,
                &EFI_FILE_INFO_GUID,
                &mut info_size,
                (&raw mut info_buf).cast(),
            )
        });
        assert_eq!(5, info_buf.info.FileSize);

        // Close and verify subsequent operations fail gracefully instead of dereferencing null.
        // SAFETY: `protocol` is valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Close.unwrap())(protocol) });
        assert_eq!(EFI_DEVICE_ERROR, stdio_proto.close());
        assert_eq!(EFI_DEVICE_ERROR, stdio_proto.set_position(0));
        assert_eq!(EFI_DEVICE_ERROR, stdio_proto.flush());
        // SAFETY: `pos` is valid; `stdio_file` is null so `get_position` returns error.
        assert_eq!(EFI_DEVICE_ERROR, unsafe { stdio_proto.get_position(&mut pos) });
        // SAFETY: `read_len` and `read_buf` are valid; `stdio_file` is null.
        assert_eq!(EFI_DEVICE_ERROR, unsafe {
            stdio_proto.read(&mut read_len, read_buf.as_mut_ptr().cast())
        });
        // SAFETY: `write_len` and `data` are valid; `stdio_file` is null.
        assert_eq!(EFI_DEVICE_ERROR, unsafe {
            stdio_proto.write(&mut write_len, data.as_ptr().cast())
        });
        // SAFETY: Pointers are valid; `stdio_file` is null.
        assert_eq!(EFI_DEVICE_ERROR, unsafe {
            stdio_proto.get_info(&EFI_FILE_INFO_GUID, &mut info_size, (&raw mut info_buf).cast())
        });
        // SAFETY: Pointers are valid; `stdio_file` is null.
        assert_eq!(EFI_DEVICE_ERROR, unsafe {
            stdio_proto.set_info(&EFI_FILE_INFO_GUID, info_size, (&raw mut info_buf).cast())
        });
    }
}
