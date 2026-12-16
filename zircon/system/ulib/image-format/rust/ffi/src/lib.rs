// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! C ABI for `image_format_core`, used by the C++ `<lib/image-format/image_format.h>`
//! implementation in `//zircon/system/ulib/image-format` (and
//! `//zircon/system/ulib/image-format/rust-backed`).
//!
//! See `image_format_ffi.h` for the conventions. The structs here mirror the ones in the header.
//!
//! This crate is built as two static libraries with the same C ABI:
//!
//!  * `image_format_ffi` (with the `std` feature): uses Rust std, and its panic handler. Use this
//!    in binaries that may also contain Rust std.
//!  * `image_format_ffi_no_std` (without the `std` feature): doesn't use Rust std, so it can be
//!    linked into contexts without Rust std (for example, hermetic static libraries such as the
//!    SDK's magma_client). It defines its own panic handler, and includes its own copies of `core`
//!    and `compiler_builtins`. In GN, it's only used via the `ffi_no_std_hermetic`
//!    `hermetic_source_set` target (see `BUILD.gn`), which makes all of its symbols other than the
//!    FFI functions local so they can't conflict with Rust std or another Rust static library in
//!    the same binary. Symbol localization happens only in GN `hermetic_source_set`, so Bazel
//!    consumers linking `//zircon/system/ulib/image-format` cannot also link Rust `std` or another
//!    `rustc_staticlib` (see `BUILD.bazel`).
//!
//! The FFI functions don't panic either way.

#![cfg_attr(not(any(test, feature = "std")), no_std)]

use core::mem::offset_of;
use image_format_core::Error;
use image_format_core::types::{
    ConstrainedImageFormat, ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, Rect, Size,
};

/// Panics the process via `__zx_panic` (as `ZX_PANIC` does), with the panic message.
#[cfg(not(any(test, feature = "std")))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    use core::fmt::Write;

    /// A fixed-size message buffer that drops what doesn't fit.
    struct MessageBuffer {
        bytes: [u8; 256],
        len: usize,
    }

    impl Write for MessageBuffer {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let n = s.len().min(self.bytes.len() - self.len);
            self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }

    unsafe extern "C" {
        fn __zx_panic(format: *const core::ffi::c_char, ...) -> !;
    }

    let mut message = MessageBuffer { bytes: [0; 256], len: 0 };
    let _ = write!(message, "{info}");
    // SAFETY: The format string is NUL-terminated, and "%.*s" is passed an int length and a pointer
    // to at least that many bytes. __zx_panic doesn't return.
    unsafe {
        __zx_panic(
            c"image-format (Rust): %.*s\n".as_ptr(),
            message.len as core::ffi::c_int,
            message.bytes.as_ptr(),
        )
    }
}

/// Status values. Keep in sync with `image_format_ffi.h`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    MissingField = 1,
    UnsupportedPixelFormat = 2,
    Overflow = 3,
    InvalidPlane = 4,
    NotPermittedByConstraints = 5,
    UnknownZbiPixelFormat = 6,
    NullPointer = 7,
    BytesPerRowTooSmall = 8,
}

impl From<Error> for Status {
    fn from(error: Error) -> Self {
        match error {
            Error::MissingField(_) => Status::MissingField,
            Error::UnsupportedPixelFormat => Status::UnsupportedPixelFormat,
            Error::Overflow => Status::Overflow,
            Error::InvalidPlane(_) => Status::InvalidPlane,
            Error::NotPermittedByConstraints => Status::NotPermittedByConstraints,
            Error::UnknownZbiPixelFormat(_) => Status::UnknownZbiPixelFormat,
            Error::BytesPerRowTooSmall => Status::BytesPerRowTooSmall,
        }
    }
}

/// `image_format_ffi_size_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FfiSize {
    pub width: u32,
    pub height: u32,
}

/// `image_format_ffi_rect_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FfiRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// `image_format_ffi_image_format_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiImageFormat {
    pub pixel_format_modifier: u64,
    pub pixel_format: u32,
    pub size: FfiSize,
    pub bytes_per_row: u32,
    pub display_rect: FfiRect,
    pub valid_size: FfiSize,
    pub has_pixel_format: bool,
    pub has_pixel_format_modifier: bool,
    pub has_size: bool,
    pub has_bytes_per_row: bool,
    pub has_display_rect: bool,
    pub has_valid_size: bool,
}

/// `image_format_ffi_constraints_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiConstraints {
    pub pixel_format_modifier: u64,
    pub pixel_format: u32,
    pub min_size: FfiSize,
    pub max_size: FfiSize,
    pub size_alignment: FfiSize,
    pub min_bytes_per_row: u32,
    pub max_bytes_per_row: u32,
    pub bytes_per_row_divisor: u32,
    pub first_color_space: u32,
    pub has_pixel_format: bool,
    pub has_pixel_format_modifier: bool,
    pub has_min_size: bool,
    pub has_max_size: bool,
    pub has_size_alignment: bool,
    pub has_min_bytes_per_row: bool,
    pub has_max_bytes_per_row: bool,
    pub has_bytes_per_row_divisor: bool,
    pub has_first_color_space: bool,
}

/// `image_format_ffi_constrained_image_format_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiConstrainedImageFormat {
    pub pixel_format_modifier: u64,
    pub pixel_format: u32,
    pub color_space: u32,
    pub size: FfiSize,
    pub display_rect: FfiRect,
    pub bytes_per_row: u32,
    pub has_color_space: bool,
}

// Keep in sync with the static_asserts in image_format_ffi.h.
const _: () = {
    assert!(size_of::<Status>() == 4);
    assert!(align_of::<Status>() == 4);
    assert!(size_of::<FfiSize>() == 8);
    assert!(align_of::<FfiSize>() == 4);
    assert!(size_of::<FfiRect>() == 16);
    assert!(align_of::<FfiRect>() == 4);
    assert!(size_of::<FfiImageFormat>() == 56);
    assert!(align_of::<FfiImageFormat>() == 8);
    assert!(size_of::<FfiConstraints>() == 64);
    assert!(align_of::<FfiConstraints>() == 8);
    assert!(size_of::<FfiConstrainedImageFormat>() == 48);
    assert!(align_of::<FfiConstrainedImageFormat>() == 8);
    assert!(offset_of!(FfiSize, width) == 0);
    assert!(offset_of!(FfiSize, height) == 4);
    assert!(offset_of!(FfiRect, x) == 0);
    assert!(offset_of!(FfiRect, y) == 4);
    assert!(offset_of!(FfiRect, width) == 8);
    assert!(offset_of!(FfiRect, height) == 12);
    assert!(offset_of!(FfiImageFormat, pixel_format_modifier) == 0);
    assert!(offset_of!(FfiImageFormat, pixel_format) == 8);
    assert!(offset_of!(FfiImageFormat, size) == 12);
    assert!(offset_of!(FfiImageFormat, bytes_per_row) == 20);
    assert!(offset_of!(FfiImageFormat, display_rect) == 24);
    assert!(offset_of!(FfiImageFormat, valid_size) == 40);
    assert!(offset_of!(FfiImageFormat, has_pixel_format) == 48);
    assert!(offset_of!(FfiImageFormat, has_pixel_format_modifier) == 49);
    assert!(offset_of!(FfiImageFormat, has_size) == 50);
    assert!(offset_of!(FfiImageFormat, has_bytes_per_row) == 51);
    assert!(offset_of!(FfiImageFormat, has_display_rect) == 52);
    assert!(offset_of!(FfiImageFormat, has_valid_size) == 53);
    assert!(offset_of!(FfiConstraints, pixel_format_modifier) == 0);
    assert!(offset_of!(FfiConstraints, pixel_format) == 8);
    assert!(offset_of!(FfiConstraints, min_size) == 12);
    assert!(offset_of!(FfiConstraints, max_size) == 20);
    assert!(offset_of!(FfiConstraints, size_alignment) == 28);
    assert!(offset_of!(FfiConstraints, min_bytes_per_row) == 36);
    assert!(offset_of!(FfiConstraints, max_bytes_per_row) == 40);
    assert!(offset_of!(FfiConstraints, bytes_per_row_divisor) == 44);
    assert!(offset_of!(FfiConstraints, first_color_space) == 48);
    assert!(offset_of!(FfiConstraints, has_pixel_format) == 52);
    assert!(offset_of!(FfiConstraints, has_pixel_format_modifier) == 53);
    assert!(offset_of!(FfiConstraints, has_min_size) == 54);
    assert!(offset_of!(FfiConstraints, has_max_size) == 55);
    assert!(offset_of!(FfiConstraints, has_size_alignment) == 56);
    assert!(offset_of!(FfiConstraints, has_min_bytes_per_row) == 57);
    assert!(offset_of!(FfiConstraints, has_max_bytes_per_row) == 58);
    assert!(offset_of!(FfiConstraints, has_bytes_per_row_divisor) == 59);
    assert!(offset_of!(FfiConstraints, has_first_color_space) == 60);
    assert!(offset_of!(FfiConstrainedImageFormat, pixel_format_modifier) == 0);
    assert!(offset_of!(FfiConstrainedImageFormat, pixel_format) == 8);
    assert!(offset_of!(FfiConstrainedImageFormat, color_space) == 12);
    assert!(offset_of!(FfiConstrainedImageFormat, size) == 16);
    assert!(offset_of!(FfiConstrainedImageFormat, display_rect) == 24);
    assert!(offset_of!(FfiConstrainedImageFormat, bytes_per_row) == 40);
    assert!(offset_of!(FfiConstrainedImageFormat, has_color_space) == 44);
};

fn to_size(size: FfiSize) -> Size {
    Size { width: size.width, height: size.height }
}

fn to_rect(rect: FfiRect) -> Rect {
    Rect { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
}

impl From<Size> for FfiSize {
    fn from(size: Size) -> Self {
        FfiSize { width: size.width, height: size.height }
    }
}

impl From<Rect> for FfiRect {
    fn from(rect: Rect) -> Self {
        FfiRect { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
    }
}

impl From<&FfiImageFormat> for ImageFormat {
    fn from(f: &FfiImageFormat) -> Self {
        ImageFormat {
            pixel_format: f.has_pixel_format.then_some(f.pixel_format),
            pixel_format_modifier: f.has_pixel_format_modifier.then_some(f.pixel_format_modifier),
            size: f.has_size.then(|| to_size(f.size)),
            bytes_per_row: f.has_bytes_per_row.then_some(f.bytes_per_row),
            display_rect: f.has_display_rect.then(|| to_rect(f.display_rect)),
            valid_size: f.has_valid_size.then(|| to_size(f.valid_size)),
        }
    }
}

impl From<&FfiConstraints> for ImageFormatConstraints {
    fn from(c: &FfiConstraints) -> Self {
        ImageFormatConstraints {
            pixel_format: c.has_pixel_format.then_some(c.pixel_format),
            pixel_format_modifier: c.has_pixel_format_modifier.then_some(c.pixel_format_modifier),
            min_size: c.has_min_size.then(|| to_size(c.min_size)),
            max_size: c.has_max_size.then(|| to_size(c.max_size)),
            size_alignment: c.has_size_alignment.then(|| to_size(c.size_alignment)),
            min_bytes_per_row: c.has_min_bytes_per_row.then_some(c.min_bytes_per_row),
            max_bytes_per_row: c.has_max_bytes_per_row.then_some(c.max_bytes_per_row),
            bytes_per_row_divisor: c.has_bytes_per_row_divisor.then_some(c.bytes_per_row_divisor),
            first_color_space: c.has_first_color_space.then_some(c.first_color_space),
        }
    }
}

impl From<ConstrainedImageFormat> for FfiConstrainedImageFormat {
    fn from(f: ConstrainedImageFormat) -> Self {
        FfiConstrainedImageFormat {
            pixel_format_modifier: f.pixel_format_modifier,
            pixel_format: f.pixel_format,
            color_space: f.color_space.unwrap_or(0),
            size: FfiSize::from(f.size),
            display_rect: FfiRect::from(f.display_rect),
            bytes_per_row: f.bytes_per_row,
            has_color_space: f.color_space.is_some(),
        }
    }
}

fn pixel_format_and_modifier(
    pixel_format: u32,
    pixel_format_modifier: u64,
) -> PixelFormatAndModifier {
    PixelFormatAndModifier { pixel_format, pixel_format_modifier }
}

/// Writes `result` to `out` on success.
///
/// # Safety
///
/// `out` must be either null or properly aligned and valid for writing a `T`.
unsafe fn write_result<T>(result: Result<T, Error>, out: *mut T) -> Status {
    if out.is_null() {
        return Status::NullPointer;
    }
    match result {
        Ok(value) => {
            // SAFETY: `out` is non-null, and the caller guarantees it's properly aligned and valid
            // for writing a `T`.
            unsafe { out.write(value) };
            Status::Ok
        }
        Err(error) => error.into(),
    }
}

// Pixel format properties.

#[unsafe(no_mangle)]
pub extern "C" fn image_format_ffi_is_supported(
    pixel_format: u32,
    pixel_format_modifier: u64,
) -> bool {
    image_format_core::is_supported(&pixel_format_and_modifier(pixel_format, pixel_format_modifier))
}

/// Defines an FFI function for a pixel format property.
macro_rules! pixel_format_property {
    ($ffi_name:ident, $core_fn:path) => {
        /// # Safety
        ///
        /// `out` must be either null or properly aligned and valid for writing a `u32`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $ffi_name(
            pixel_format: u32,
            pixel_format_modifier: u64,
            out: *mut u32,
        ) -> Status {
            let pixel_format = pixel_format_and_modifier(pixel_format, pixel_format_modifier);
            // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
            unsafe { write_result($core_fn(&pixel_format), out) }
        }
    };
}

pixel_format_property!(image_format_ffi_bits_per_pixel, image_format_core::bits_per_pixel);
pixel_format_property!(
    image_format_ffi_stride_bytes_per_width_pixel,
    image_format_core::stride_bytes_per_width_pixel
);
pixel_format_property!(
    image_format_ffi_surface_width_min_divisor,
    image_format_core::surface_width_min_divisor
);
pixel_format_property!(
    image_format_ffi_surface_height_min_divisor,
    image_format_core::surface_height_min_divisor
);
pixel_format_property!(image_format_ffi_sample_alignment, image_format_core::sample_alignment);

#[unsafe(no_mangle)]
pub extern "C" fn image_format_ffi_is_supported_color_space_for_pixel_format(
    color_space: u32,
    pixel_format: u32,
    pixel_format_modifier: u64,
) -> bool {
    image_format_core::is_supported_color_space_for_pixel_format(
        color_space,
        &pixel_format_and_modifier(pixel_format, pixel_format_modifier),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn image_format_ffi_is_compatible_with_protected_memory(
    pixel_format: u32,
    pixel_format_modifier: u64,
) -> bool {
    image_format_core::is_compatible_with_protected_memory(&pixel_format_and_modifier(
        pixel_format,
        pixel_format_modifier,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn image_format_ffi_is_non_tiled_single_plane(
    pixel_format: u32,
    pixel_format_modifier: u64,
) -> bool {
    image_format_core::is_non_tiled_single_plane(&pixel_format_and_modifier(
        pixel_format,
        pixel_format_modifier,
    ))
}

/// # Safety
///
/// `out_pixel_format` must be either null or properly aligned and valid for writing a `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_pixel_format_from_zbi(
    zbi_pixel_format: u32,
    out_pixel_format: *mut u32,
) -> Status {
    let result = image_format_core::pixel_format_from_zbi(zbi_pixel_format);
    // SAFETY: The caller guarantees `out_pixel_format` is null or properly aligned and valid for
    // writes.
    unsafe { write_result(result, out_pixel_format) }
}

// Image layout and display dimensions.

/// Returns the image format pointed to by `image_format`.
///
/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` representations for `bool` fields) for the duration of this call.
unsafe fn read_image_format(image_format: *const FfiImageFormat) -> Option<ImageFormat> {
    // SAFETY: The caller guarantees `image_format` is null or properly aligned, dereferenceable,
    // and initialized for the duration of this call.
    unsafe { image_format.as_ref() }.map(ImageFormat::from)
}

/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `image_format`, and valid for writing a `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_image_size(
    image_format: *const FfiImageFormat,
    out: *mut u64,
) -> Status {
    // SAFETY: The caller guarantees `image_format` is null or valid for reads.
    let Some(image_format) = (unsafe { read_image_format(image_format) }) else {
        return Status::NullPointer;
    };
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(image_format_core::image_size(&image_format), out) }
}

/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `image_format`, and valid for writing a `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_plane_byte_offset(
    image_format: *const FfiImageFormat,
    plane: u32,
    out: *mut u64,
) -> Status {
    // SAFETY: The caller guarantees `image_format` is null or valid for reads.
    let Some(image_format) = (unsafe { read_image_format(image_format) }) else {
        return Status::NullPointer;
    };
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(image_format_core::plane_byte_offset(&image_format, plane), out) }
}

/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `image_format`, and valid for writing a `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_plane_row_bytes(
    image_format: *const FfiImageFormat,
    plane: u32,
    out: *mut u32,
) -> Status {
    // SAFETY: The caller guarantees `image_format` is null or valid for reads.
    let Some(image_format) = (unsafe { read_image_format(image_format) }) else {
        return Status::NullPointer;
    };
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(image_format_core::plane_row_bytes(&image_format, plane), out) }
}

/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `image_format`, and valid for writing an `FfiRect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_display_rect(
    image_format: *const FfiImageFormat,
    out: *mut FfiRect,
) -> Status {
    // SAFETY: The caller guarantees `image_format` is null or valid for reads.
    let Some(image_format) = (unsafe { read_image_format(image_format) }) else {
        return Status::NullPointer;
    };
    let rect = FfiRect::from(image_format_core::display_rect(&image_format));
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(Ok(rect), out) }
}

/// # Safety
///
/// `image_format` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `image_format`, and valid for writing an `FfiSize`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_display_size(
    image_format: *const FfiImageFormat,
    out: *mut FfiSize,
) -> Status {
    // SAFETY: The caller guarantees `image_format` is null or valid for reads.
    let Some(image_format) = (unsafe { read_image_format(image_format) }) else {
        return Status::NullPointer;
    };
    let size = FfiSize::from(image_format_core::display_size(&image_format));
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(Ok(size), out) }
}

// Constraints.

pixel_format_property!(
    image_format_ffi_row_bytes_min_divisor,
    image_format_core::row_bytes_min_divisor
);

/// # Safety
///
/// `constraints` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `constraints`, and valid for writing a `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_minimum_row_bytes(
    constraints: *const FfiConstraints,
    width: u32,
    out: *mut u32,
) -> Status {
    // SAFETY: The caller guarantees `constraints` is null or properly aligned, dereferenceable, and
    // initialized, and doesn't alias `out`.
    let Some(constraints) = (unsafe { constraints.as_ref() }) else {
        return Status::NullPointer;
    };
    let result = image_format_core::minimum_row_bytes(&constraints.into(), width);
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(result, out) }
}

/// # Safety
///
/// `constraints` must be either null or properly aligned, dereferenceable, and initialized (with
/// valid `0` or `1` `bool` fields), and `out` must be either null or properly aligned, non-aliasing
/// with `constraints`, and valid for writing an `FfiConstrainedImageFormat`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn image_format_ffi_constraints_to_image_format(
    constraints: *const FfiConstraints,
    width: u32,
    height: u32,
    out: *mut FfiConstrainedImageFormat,
) -> Status {
    // SAFETY: The caller guarantees `constraints` is null or properly aligned, dereferenceable, and
    // initialized, and doesn't alias `out`.
    let Some(constraints) = (unsafe { constraints.as_ref() }) else {
        return Status::NullPointer;
    };
    let result = image_format_core::constraints_to_image_format(&constraints.into(), width, height)
        .map(FfiConstrainedImageFormat::from);
    // SAFETY: The caller guarantees `out` is null or properly aligned and valid for writes.
    unsafe { write_result(result, out) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image_format_core::types::{pixel_format, pixel_format_modifier};

    #[test]
    fn image_size() {
        let image_format = FfiImageFormat {
            pixel_format: pixel_format::NV12,
            has_pixel_format: true,
            size: FfiSize { width: 64, height: 64 },
            has_size: true,
            bytes_per_row: 64,
            has_bytes_per_row: true,
            ..Default::default()
        };
        let mut size = 0u64;
        // SAFETY: `image_format` and `size` are initialized, aligned stack variables that do not
        // alias.
        let status = unsafe { image_format_ffi_image_size(&image_format, &mut size) };
        assert_eq!(status, Status::Ok);
        assert_eq!(size, 64 * 64 * 3 / 2);

        // Unset fields are ignored even if they have values.
        let missing = FfiImageFormat { has_bytes_per_row: false, ..image_format };
        // SAFETY: `missing` and `size` are initialized, aligned stack variables that do not alias.
        let status = unsafe { image_format_ffi_image_size(&missing, &mut size) };
        assert_eq!(status, Status::MissingField);

        let undersized = FfiImageFormat { bytes_per_row: 63, ..image_format };
        // SAFETY: `undersized` and `size` are initialized, aligned stack variables that do not
        // alias.
        let status = unsafe { image_format_ffi_image_size(&undersized, &mut size) };
        assert_eq!(status, Status::BytesPerRowTooSmall);
    }

    #[test]
    fn null_pointers() {
        let mut size = 0u64;
        // SAFETY: `image_format_ffi_image_size` accepts null pointers and `size` is a valid stack
        // variable.
        let status = unsafe { image_format_ffi_image_size(core::ptr::null(), &mut size) };
        assert_eq!(status, Status::NullPointer);
        let image_format = FfiImageFormat::default();
        // SAFETY: `image_format_ffi_image_size` accepts null pointers and `image_format` is an
        // initialized stack variable.
        let status = unsafe { image_format_ffi_image_size(&image_format, core::ptr::null_mut()) };
        assert_eq!(status, Status::NullPointer);
    }

    #[test]
    fn constraints_to_image_format() {
        let constraints = FfiConstraints {
            pixel_format: pixel_format::B8G8R8A8,
            has_pixel_format: true,
            pixel_format_modifier: pixel_format_modifier::LINEAR,
            has_pixel_format_modifier: true,
            first_color_space: 1,
            has_first_color_space: true,
            ..Default::default()
        };
        let mut out = FfiConstrainedImageFormat::default();
        // SAFETY: `constraints` and `out` are initialized, aligned stack variables that do not
        // alias.
        let status =
            unsafe { image_format_ffi_constraints_to_image_format(&constraints, 10, 20, &mut out) };
        assert_eq!(status, Status::Ok);
        assert_eq!(out.bytes_per_row, 40);
        assert_eq!((out.size.width, out.size.height), (10, 20));
        assert!(out.has_color_space);
        assert_eq!(out.color_space, 1);
    }

    #[test]
    fn display_rect_and_size() {
        // Non-zero payload fields with `has_* == false` must be ignored.
        let mut image_format = FfiImageFormat {
            size: FfiSize { width: 1920, height: 1088 },
            display_rect: FfiRect { x: 4, y: 8, width: 1900, height: 1080 },
            valid_size: FfiSize { width: 1912, height: 1084 },
            ..Default::default()
        };
        let mut rect = FfiRect { x: 99, y: 99, width: 99, height: 99 };
        let mut size = FfiSize { width: 99, height: 99 };

        // SAFETY: `image_format`, `rect`, and `size` are initialized, aligned stack variables that
        // do not alias.
        unsafe {
            assert_eq!(image_format_ffi_display_rect(&image_format, &mut rect), Status::Ok);
            assert_eq!(image_format_ffi_display_size(&image_format, &mut size), Status::Ok);
        }
        assert_eq!(rect, FfiRect { x: 0, y: 0, width: 0, height: 0 });
        assert_eq!(size, FfiSize { width: 0, height: 0 });

        image_format.has_size = true;
        // SAFETY: Valid non-aliasing stack pointers.
        unsafe {
            assert_eq!(image_format_ffi_display_rect(&image_format, &mut rect), Status::Ok);
            assert_eq!(image_format_ffi_display_size(&image_format, &mut size), Status::Ok);
        }
        assert_eq!(rect, FfiRect { x: 0, y: 0, width: 1920, height: 1088 });
        assert_eq!(size, FfiSize { width: 1920, height: 1088 });

        image_format.has_valid_size = true;
        // SAFETY: Valid non-aliasing stack pointers.
        unsafe {
            assert_eq!(image_format_ffi_display_rect(&image_format, &mut rect), Status::Ok);
            assert_eq!(image_format_ffi_display_size(&image_format, &mut size), Status::Ok);
        }
        assert_eq!(rect, FfiRect { x: 0, y: 0, width: 1912, height: 1084 });
        assert_eq!(size, FfiSize { width: 1912, height: 1084 });

        image_format.has_display_rect = true;
        // SAFETY: Valid non-aliasing stack pointers.
        unsafe {
            assert_eq!(image_format_ffi_display_rect(&image_format, &mut rect), Status::Ok);
            assert_eq!(image_format_ffi_display_size(&image_format, &mut size), Status::Ok);
        }
        assert_eq!(rect, FfiRect { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(size, FfiSize { width: 1900, height: 1080 });

        // SAFETY: Both FFI functions accept null input/output pointers cleanly.
        unsafe {
            assert_eq!(
                image_format_ffi_display_rect(core::ptr::null(), &mut rect),
                Status::NullPointer
            );
            assert_eq!(
                image_format_ffi_display_rect(&image_format, core::ptr::null_mut()),
                Status::NullPointer
            );
            assert_eq!(
                image_format_ffi_display_size(core::ptr::null(), &mut size),
                Status::NullPointer
            );
            assert_eq!(
                image_format_ffi_display_size(&image_format, core::ptr::null_mut()),
                Status::NullPointer
            );
        }
    }
}
