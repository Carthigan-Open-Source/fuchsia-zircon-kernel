// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Simple map-backed `efi_disk_io_protocol` fake for unit testing.

use core::cell::{RefCell, RefMut};
use core::ffi::c_void;
use core::ops::Range;
use core::pin::Pin;
use std::collections::BTreeMap;

use efi::{
    EFI_DISK_IO_PROTOCOL_REVISION, EFI_END_OF_MEDIA, EFI_INVALID_PARAMETER, EFI_NO_MEDIA,
    EFI_SUCCESS, efi_disk_io_protocol, efi_status,
};

use crate::{ProtocolObject, ProtocolWrapper, efiapi_fn};

/// Wraps `efi_disk_io_protocol` to support reading/writing a fake disk.
///
/// Example usage:
/// ```ignore
/// let fake = FakeDiskIoProtocol::new();
/// let protocol = fake.as_ref().protocol();
///
/// // Register media 5 with some contents.
/// *fake.contents(5) = vec![0x00, 0x88, 0xFF];
///
/// // Functions that read using the EFI protocol will see the above contents.
/// assert_eq!(EFI_SUCCESS, my_test_read_func(protocol));
///
/// // Functions that write using the EFI protocol will update the contents.
/// assert_eq!(EFI_SUCCESS, my_test_write_func(protocol));
/// assert_eq!(&[0xAA, 0xAA, 0xAA], fake.contents(5).as_slice());
/// ```
#[derive(Debug)]
#[repr(C)]
pub struct FakeDiskIoProtocol {
    /// Note: this MUST be the first data member in the struct so that we can convert
    /// `efi_disk_io_protocol*` <-> `FakeDiskIoProtocol*`.
    wrapper: ProtocolWrapper<efi_disk_io_protocol, Self>,
    /// Maps a `media_id` param to its fake contents.
    media_contents: RefCell<BTreeMap<u32, Vec<u8>>>,
}

// SAFETY: `FakeDiskIoProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is `!Unpin`
// via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_disk_io_protocol> for FakeDiskIoProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl FakeDiskIoProtocol {
    /// Creates a new heap-pinned `FakeDiskIoProtocol` with an empty set of media contents.
    pub fn new() -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_disk_io_protocol {
                Revision: EFI_DISK_IO_PROTOCOL_REVISION,
                ReadDisk: Some(Self::c_read_disk),
                WriteDisk: Some(Self::c_write_disk),
            }),
            media_contents: RefCell::new(BTreeMap::new()),
        })
    }

    /// Returns a mutable guard over the test disk contents for the given `media_id`.
    ///
    /// This can be modified to change what the disk looks like on subsequent reads. If the given
    /// `media_id` doesn't exist yet, a new empty disk will be created and returned.
    ///
    /// Trying to use the EFI APIs to read/write from a `media_id` before it has been created here
    /// will fail.
    ///
    /// # Panics
    ///
    /// Drop the returned [`RefMut`] before calling `contents` again or invoking `ReadDisk` /
    /// `WriteDisk` on the protocol pointer. Overlapping `contents` calls panic immediately via
    /// [`RefCell`]. Under `panic = "unwind"`, an overlapping borrow inside `ReadDisk` or
    /// `WriteDisk` is caught at the non-unwinding `extern` trampoline boundary (returning
    /// `EFI_ABORTED`) and resumed on the next `contents` call or when `self` is dropped. Under
    /// `panic = "abort"` (for example, Fuchsia target tests where each test runs in its own
    /// process), it aborts immediately.
    pub fn contents(&self, media_id: u32) -> RefMut<'_, Vec<u8>> {
        crate::resume_pending_trampoline_panic();
        RefMut::map(self.media_contents.borrow_mut(), |media| media.entry(media_id).or_default())
    }

    /// Returns a pointer to the underlying `efi_disk_io_protocol` struct.
    ///
    /// # Safety-usable invariant
    ///
    /// The returned pointer is non-null, aligned, and points to the initialized protocol table
    /// with shared full-`Self` provenance (including interior mutability for `media_contents`). It
    /// stays valid across [`Self::contents`] calls until `self` is dropped. Callers must not
    /// modify the protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_disk_io_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_disk_io_protocol {
        self.protocol_ptr()
    }

    /// Validates `offset..offset + buffer_size` against `contents_len`.
    fn validated_range(
        contents_len: usize,
        offset: u64,
        buffer_size: u64,
    ) -> Result<Range<usize>, efi_status> {
        let Some(end) = offset.checked_add(buffer_size) else {
            return Err(EFI_END_OF_MEDIA);
        };
        if end > contents_len as u64 {
            return Err(EFI_END_OF_MEDIA);
        }
        Ok(offset as usize..end as usize)
    }

    /// EFI read function implementation.
    ///
    /// # Safety
    ///
    /// When `media_id` exists, `offset + buffer_size <= contents.len()`, and `buffer_size > 0`,
    /// non-null `buffer` must be valid for writes of `buffer_size` bytes and must not overlap
    /// `self`'s internal storage.
    unsafe fn read_disk(
        &self,
        media_id: u32,
        offset: u64,
        buffer_size: u64,
        buffer: *mut c_void,
    ) -> efi_status {
        let media = self.media_contents.borrow();
        let Some(contents) = media.get(&media_id) else {
            return EFI_NO_MEDIA;
        };
        let range = match Self::validated_range(contents.len(), offset, buffer_size) {
            Ok(range) => range,
            Err(status) => return status,
        };
        if range.is_empty() {
            return EFI_SUCCESS;
        }
        if buffer.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        let src = &contents[range];
        // SAFETY: `validated_range` verified `offset + buffer_size <= contents.len()`, and caller
        // guarantees non-null `buffer` is writable for `buffer_size` bytes and disjoint from
        // `self.media_contents`.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buffer.cast::<u8>(), src.len());
        }
        EFI_SUCCESS
    }

    /// EFI write function implementation.
    ///
    /// # Safety
    ///
    /// When `media_id` exists, `offset + buffer_size <= contents.len()`, and `buffer_size > 0`,
    /// non-null `buffer` must be valid for reads of `buffer_size` initialized bytes and must not
    /// overlap `self`'s internal storage.
    unsafe fn write_disk(
        &self,
        media_id: u32,
        offset: u64,
        buffer_size: u64,
        buffer: *const c_void,
    ) -> efi_status {
        let mut media = self.media_contents.borrow_mut();
        let Some(contents) = media.get_mut(&media_id) else {
            return EFI_NO_MEDIA;
        };
        let range = match Self::validated_range(contents.len(), offset, buffer_size) {
            Ok(range) => range,
            Err(status) => return status,
        };
        if range.is_empty() {
            return EFI_SUCCESS;
        }
        if buffer.is_null() {
            return EFI_INVALID_PARAMETER;
        }
        let dst = &mut contents[range];
        // SAFETY: `validated_range` verified `offset + buffer_size <= contents.len()`, and caller
        // guarantees non-null `buffer` is readable for `buffer_size` initialized bytes and
        // disjoint from `self.media_contents`.
        unsafe {
            core::ptr::copy_nonoverlapping(buffer.cast::<u8>(), dst.as_mut_ptr(), dst.len());
        }
        EFI_SUCCESS
    }

    efiapi_fn! {
        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `FakeDiskIoProtocol`
        /// (including no concurrent cross-thread access, since `FakeDiskIoProtocol` is `!Sync`).
        /// `buffer` must satisfy [`Self::read_disk`].
        unsafe fn c_read_disk(
            self_ptr: *mut efi_disk_io_protocol,
            media_id: u32,
            offset: u64,
            buffer_size: u64,
            buffer: *mut c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let fake = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees `buffer` satisfies `read_disk`'s `# Safety` preconditions.
            unsafe { fake.read_disk(media_id, offset, buffer_size, buffer) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for `FakeDiskIoProtocol`
        /// (including no concurrent cross-thread access, since `FakeDiskIoProtocol` is `!Sync`).
        /// `buffer` must satisfy [`Self::write_disk`].
        unsafe fn c_write_disk(
            self_ptr: *mut efi_disk_io_protocol,
            media_id: u32,
            offset: u64,
            buffer_size: u64,
            buffer: *const c_void,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let fake = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees `buffer` satisfies `write_disk`'s `# Safety` preconditions.
            unsafe { fake.write_disk(media_id, offset, buffer_size, buffer) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read() {
        let fake = FakeDiskIoProtocol::new();
        let expected = vec![0u8, 1, 2, 3, 4, 5];
        *fake.contents(0) = expected.clone();

        let mut actual = vec![0u8; 6];
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` and `actual` are valid for 6 bytes.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 6, actual.as_mut_ptr().cast())
        });
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_write() {
        let fake = FakeDiskIoProtocol::new();
        fake.contents(0).resize(6, 0u8);

        let expected = vec![0u8, 1, 2, 3, 4, 5];
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` and `expected` are valid for 6 bytes.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).WriteDisk.unwrap())(protocol, 0, 0, 6, expected.as_ptr().cast())
        });
        assert_eq!(expected, *fake.contents(0));
    }

    #[test]
    fn test_read_offset() {
        let fake = FakeDiskIoProtocol::new();
        *fake.contents(0) = vec![0u8, 1, 2, 3, 4, 5];

        let mut byte = 0u8;
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` and `byte` are valid for 1 byte at offset 3.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).ReadDisk.unwrap())(protocol, 0, 3, 1, (&raw mut byte).cast())
        });
        assert_eq!(3, byte);
    }

    #[test]
    fn test_write_offset() {
        let fake = FakeDiskIoProtocol::new();
        fake.contents(0).resize(6, 0u8);

        let byte = 4u8;
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` and `byte` are valid for 1 byte at offset 2.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).WriteDisk.unwrap())(protocol, 0, 2, 1, (&raw const byte).cast())
        });
        assert_eq!(4, fake.contents(0)[2]);
    }

    /// Trying to read/write a MediaId before it's been created in the fake should error.
    #[test]
    fn test_bad_media_id() {
        let fake = FakeDiskIoProtocol::new();
        let mut byte = 0u8;
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` and `byte` are valid for 1 byte.
        unsafe {
            assert_eq!(
                EFI_NO_MEDIA,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 1, (&raw mut byte).cast())
            );
            assert_eq!(
                EFI_NO_MEDIA,
                ((*protocol).WriteDisk.unwrap())(protocol, 0, 0, 1, (&raw const byte).cast())
            );
        }
    }

    /// Trying to read/write past the end of the created disk should be an error.
    #[test]
    fn test_disk_overflow() {
        let fake = FakeDiskIoProtocol::new();
        fake.contents(0).resize(1, 0u8);

        let mut bytes = [0u8; 2];
        let protocol = fake.as_ref().protocol();
        // SAFETY: `protocol` came from `fake.as_ref().protocol()`, and `bytes` is a valid
        // initialized/writable 2-byte stack buffer disjoint from `fake`.
        unsafe {
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 2, bytes.as_mut_ptr().cast())
            );
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).WriteDisk.unwrap())(protocol, 0, 0, 2, bytes.as_ptr().cast())
            );
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, 1, 1, bytes.as_mut_ptr().cast())
            );
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).WriteDisk.unwrap())(protocol, 0, 1, 1, bytes.as_ptr().cast())
            );
        }
    }

    #[test]
    fn test_protocol_pointer_survives_contents_access() {
        let fake = FakeDiskIoProtocol::new();
        let protocol = fake.as_ref().protocol();

        *fake.contents(5) = vec![0x11, 0x22, 0x33];
        let mut buf = [0u8; 3];
        // SAFETY: `protocol` stays valid across dropped `contents` borrows; `buf` is disjoint.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).ReadDisk.unwrap())(protocol, 5, 0, 3, buf.as_mut_ptr().cast())
        });
        assert_eq!([0x11, 0x22, 0x33], buf);

        fake.contents(5)[1] = 0x99;
        // SAFETY: `protocol` stays valid across dropped `contents` borrows; `buf` is disjoint.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).ReadDisk.unwrap())(protocol, 5, 0, 3, buf.as_mut_ptr().cast())
        });
        assert_eq!([0x11, 0x99, 0x33], buf);

        let replacement = [0xAAu8, 0xBB];
        // SAFETY: `protocol` stays valid across dropped `contents` borrows; `replacement` is
        // disjoint.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).WriteDisk.unwrap())(protocol, 5, 1, 2, replacement.as_ptr().cast())
        });
        assert_eq!(&[0x11, 0xAA, 0xBB], fake.contents(5).as_slice());
    }

    #[test]
    fn test_overflow_zero_size_and_null_buffer() {
        let fake = FakeDiskIoProtocol::new();
        *fake.contents(0) = vec![0x42];
        let protocol = fake.as_ref().protocol();
        let mut byte = 0u8;

        // SAFETY: `protocol` is valid on the current thread; `byte` is valid and disjoint; null
        // buffers are checked before dereference.
        unsafe {
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, u64::MAX, 1, (&raw mut byte).cast())
            );
            assert_eq!(
                EFI_END_OF_MEDIA,
                ((*protocol).WriteDisk.unwrap())(
                    protocol,
                    0,
                    u64::MAX,
                    1,
                    (&raw const byte).cast(),
                )
            );
            assert_eq!(
                EFI_SUCCESS,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 0, core::ptr::null_mut())
            );
            assert_eq!(
                EFI_SUCCESS,
                ((*protocol).WriteDisk.unwrap())(protocol, 0, 1, 0, core::ptr::null())
            );
            assert_eq!(
                EFI_INVALID_PARAMETER,
                ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 1, core::ptr::null_mut())
            );
            assert_eq!(
                EFI_INVALID_PARAMETER,
                ((*protocol).WriteDisk.unwrap())(protocol, 0, 0, 1, core::ptr::null())
            );
        }
        assert_eq!(&[0x42], fake.contents(0).as_slice());
    }

    #[test]
    #[should_panic(expected = "already")]
    fn test_overlapping_borrow_resumes_on_drop() {
        let fake = FakeDiskIoProtocol::new();
        let protocol = fake.as_ref().protocol();
        let _guard = fake.contents(0);
        let mut byte = 0u8;
        // SAFETY: `protocol` is valid on the current thread; `byte` is valid and disjoint.
        let status =
            unsafe { ((*protocol).ReadDisk.unwrap())(protocol, 0, 0, 1, (&raw mut byte).cast()) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;
    }
}
