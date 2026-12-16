// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Computes properties of images in particular pixel formats, such as the image size in bytes,
//! plane offsets, display dimensions, and minimum bytes per row given
//! `fuchsia.sysmem2/ImageFormatConstraints`.
//!
//! This is the Rust API of `//zircon/system/ulib/image-format`, in terms of the Rust FIDL binding
//! types. It's a thin layer over `image_format_core`, which works on plain types (so it can be
//! `no_std`, and so it can be shared with the C++ API via FFI).
//!
//! New code should use this crate rather than the overlapping functions in
//! `//src/lib/fuchsia-image-format` (`fuchsia_image_format`), which are a separate implementation
//! that isn't validated against `//zircon/system/ulib/image-format` and its coverage goldens.

use fidl_fuchsia_images2::{ColorSpace, ImageFormat, PixelFormat, PixelFormatModifier};
use fidl_fuchsia_math::{RectU, SizeU};
use fidl_fuchsia_sysmem2::{ImageFormatConstraints, PixelFormatAndModifier};
use image_format_core::types as core_types;

pub use image_format_core::{Error, Result};

fn to_core_pixel_format(
    pixel_format: &PixelFormatAndModifier,
) -> core_types::PixelFormatAndModifier {
    core_types::PixelFormatAndModifier {
        pixel_format: pixel_format.pixel_format.into_primitive(),
        pixel_format_modifier: pixel_format.pixel_format_modifier.into_primitive(),
    }
}

fn to_core_size(size: SizeU) -> core_types::Size {
    core_types::Size { width: size.width, height: size.height }
}

fn from_core_size(size: core_types::Size) -> SizeU {
    SizeU { width: size.width, height: size.height }
}

fn to_core_rect(rect: RectU) -> core_types::Rect {
    core_types::Rect { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
}

fn from_core_rect(rect: core_types::Rect) -> RectU {
    RectU { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
}

fn to_core_image_format(image_format: &ImageFormat) -> core_types::ImageFormat {
    core_types::ImageFormat {
        pixel_format: image_format.pixel_format.map(PixelFormat::into_primitive),
        pixel_format_modifier: image_format
            .pixel_format_modifier
            .map(PixelFormatModifier::into_primitive),
        size: image_format.size.map(to_core_size),
        bytes_per_row: image_format.bytes_per_row,
        display_rect: image_format.display_rect.map(to_core_rect),
        valid_size: image_format.valid_size.map(to_core_size),
    }
}

fn to_core_constraints(constraints: &ImageFormatConstraints) -> core_types::ImageFormatConstraints {
    core_types::ImageFormatConstraints {
        pixel_format: constraints.pixel_format.map(PixelFormat::into_primitive),
        pixel_format_modifier: constraints
            .pixel_format_modifier
            .map(PixelFormatModifier::into_primitive),
        min_size: constraints.min_size.map(to_core_size),
        max_size: constraints.max_size.map(to_core_size),
        size_alignment: constraints.size_alignment.map(to_core_size),
        min_bytes_per_row: constraints.min_bytes_per_row,
        max_bytes_per_row: constraints.max_bytes_per_row,
        bytes_per_row_divisor: constraints.bytes_per_row_divisor,
        first_color_space: constraints
            .color_spaces
            .as_ref()
            .and_then(|color_spaces| color_spaces.first())
            .map(|color_space| color_space.into_primitive()),
    }
}

/// Returns true if the pixel format and modifier combination is supported.
///
/// The other functions in this crate that take a pixel format and modifier return
/// `Error::UnsupportedPixelFormat` for combinations that aren't supported.
pub fn is_supported(pixel_format: &PixelFormatAndModifier) -> bool {
    image_format_core::is_supported(&to_core_pixel_format(pixel_format))
}

/// Returns the number of bits per pixel across all the bytes that contain pixel data, accounting
/// for sub-sampling. For example, NV12 is 12 bits per pixel. Padding bits are counted, so P010
/// (10-bit samples stored in 16 bits each) is 24 bits per pixel.
pub fn bits_per_pixel(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::bits_per_pixel(&to_core_pixel_format(pixel_format))
}

/// Returns the number of plane 0 stride bytes per pixel of width (RGB pixel width or Y pixel
/// width). For formats such as NV12 that separate Y and UV data, this is for the Y plane. For
/// tiled or block-compressed formats, this is the number of bytes per pixel of width in a
/// linearized plane 0 row (for example, 4 for `R8G8B8A8` or 1 for `NV12`), not the whole row's
/// byte stride (see [`minimum_row_bytes`] and [`row_bytes_min_divisor`] for whole-row byte stride
/// and tile/block alignment).
pub fn stride_bytes_per_width_pixel(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::stride_bytes_per_width_pixel(&to_core_pixel_format(pixel_format))
}

/// Returns the value that the image width must be divisible by.
pub fn surface_width_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::surface_width_min_divisor(&to_core_pixel_format(pixel_format))
}

/// Returns the value that the image height must be divisible by.
pub fn surface_height_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::surface_height_min_divisor(&to_core_pixel_format(pixel_format))
}

/// Returns the alignment required for the start of image data. The plane 0 stride must also be
/// divisible by this alignment.
pub fn sample_alignment(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::sample_alignment(&to_core_pixel_format(pixel_format))
}

/// Returns true if `color_space` is potentially compatible with the pixel format, assuming the
/// correct variant of the color space is used (with correct bits per sample).
///
/// Returns false if the pixel format's bits per sample aren't supported by the color space (for
/// example, BT.2100 specifies 10 or 12 bits per sample while NV12 has 8), or if the system doesn't
/// support the combination.
///
/// The pixel format modifier is ignored.
pub fn is_supported_color_space_for_pixel_format(
    color_space: ColorSpace,
    pixel_format: &PixelFormatAndModifier,
) -> bool {
    image_format_core::is_supported_color_space_for_pixel_format(
        color_space.into_primitive(),
        &to_core_pixel_format(pixel_format),
    )
}

/// Returns false if the pixel format and modifier can't be used with protected memory.
///
/// Formats with an ARM transaction elimination buffer occasionally need CPU writes to that buffer,
/// so they aren't compatible with protected memory. Support for the combination isn't checked.
pub fn is_compatible_with_protected_memory(pixel_format: &PixelFormatAndModifier) -> bool {
    image_format_core::is_compatible_with_protected_memory(&to_core_pixel_format(pixel_format))
}

/// Returns true iff the pixel format and modifier are non-tiled and have a single plane.
///
/// Auxiliary data such as a transaction elimination buffer or a color control surface counts as a
/// plane, as do the separate planes of multi-plane YUV formats. MJPEG doesn't count as non-tiled
/// and single-plane. Returns false for unsupported combinations.
pub fn is_non_tiled_single_plane(pixel_format: &PixelFormatAndModifier) -> bool {
    image_format_core::is_non_tiled_single_plane(&to_core_pixel_format(pixel_format))
}

/// Converts a ZBI pixel format to the corresponding `fuchsia.images2/PixelFormat`.
pub fn pixel_format_from_zbi(zbi_pixel_format: zbi::PixelFormat) -> Result<PixelFormat> {
    image_format_core::pixel_format_from_zbi(zbi_pixel_format.as_raw())
        .map(PixelFormat::from_primitive_allow_unknown)
}

/// Returns the size in bytes of the image, including all planes.
///
/// Requires `image_format.size` and `image_format.bytes_per_row` to be set, and returns
/// [`Error::BytesPerRowTooSmall`] if `bytes_per_row` is smaller than the format's minimum row bytes
/// for `size.width`.
///
/// This would be height * bytes_per_row, if it weren't for formats like NV12 where it isn't.
pub fn image_size(image_format: &ImageFormat) -> Result<u64> {
    image_format_core::image_size(&to_core_image_format(image_format))
}

/// Returns the byte offset of the start of `plane` from the start of the image.
///
/// Auxiliary planes such as a transaction elimination buffer or a color control surface are plane
/// 3. Planes whose offset depends on prior plane sizes require `image_format.size` and
/// `image_format.bytes_per_row` to be set, and return [`Error::BytesPerRowTooSmall`] if
/// `bytes_per_row` is smaller than the format's minimum row bytes for `size.width`.
pub fn plane_byte_offset(image_format: &ImageFormat, plane: u32) -> Result<u64> {
    image_format_core::plane_byte_offset(&to_core_image_format(image_format), plane)
}

/// Returns the bytes per row of `plane`.
///
/// For color planes (plane 0, and YUV planes 1..2), returns the row byte stride (for tiled or
/// block-compressed formats, the tile/block-aligned linearized row byte width).
///
/// Auxiliary planes such as a transaction elimination buffer, PVRIC header, or a color control
/// surface are plane 3, and return the byte stride of one horizontal memory row of the auxiliary
/// plane's own structure (Intel CCS: one internal row of the Y-tiled CCS surface; PVRIC header:
/// one row of 1-byte tile headers; ARM transaction elimination: one 64-byte-aligned row of 8-byte
/// CRC blocks).
///
/// Valid planes require `image_format.size` and `image_format.bytes_per_row` to be set, and return
/// [`Error::BytesPerRowTooSmall`] if `bytes_per_row` is smaller than the format's minimum row bytes
/// for `size.width`.
pub fn plane_row_bytes(image_format: &ImageFormat, plane: u32) -> Result<u32> {
    image_format_core::plane_row_bytes(&to_core_image_format(image_format), plane)
}

/// Returns the effective display rectangle for `image_format`, using `display_rect` if present,
/// else `(0, 0, valid_size.width, valid_size.height)` if `valid_size` is present, else
/// `(0, 0, size.width, size.height)` if `size` is present, else `(0, 0, 0, 0)`.
pub fn display_rect(image_format: &ImageFormat) -> RectU {
    from_core_rect(image_format_core::display_rect(&to_core_image_format(image_format)))
}

/// Returns the effective display size for `image_format`, using `(display_rect.width,
/// display_rect.height)` if `display_rect` is present, else `valid_size` if present, else `size` if
/// present, else `(0, 0)`.
///
/// Note: `display_size` does not check `display_rect.x == 0 && display_rect.y == 0`. Callers that
/// do not support non-zero display origins should check `display_rect` or call [`display_rect`].
pub fn display_size(image_format: &ImageFormat) -> SizeU {
    from_core_size(image_format_core::display_size(&to_core_image_format(image_format)))
}

/// Returns the minimum divisor that `ImageFormat.bytes_per_row` must be a multiple of for the
/// pixel format and modifier (such as the tile or block width in bytes for tiled formats, or 1
/// for linear formats).
///
/// Note that sysmem also requires `bytes_per_row` to be a multiple of [`sample_alignment`] (and
/// [`stride_bytes_per_width_pixel`] when `require_bytes_per_row_at_pixel_boundary` is true).
pub fn row_bytes_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    image_format_core::row_bytes_min_divisor(&to_core_pixel_format(pixel_format))
}

/// Returns the minimum bytes per row for an image `width` pixels wide that satisfies the
/// constraints.
///
/// The width isn't required to be aligned to `constraints.size_alignment.width` by the caller;
/// the alignment is applied as needed.
pub fn minimum_row_bytes(constraints: &ImageFormatConstraints, width: u32) -> Result<u32> {
    image_format_core::minimum_row_bytes(&to_core_constraints(constraints), width)
}

/// Returns an `ImageFormat` for an image of `width` x `height` pixels that satisfies the
/// constraints, using the minimum bytes per row.
///
/// The display rect is the whole image (at 0, 0), the color space is the first of
/// `constraints.color_spaces` (if any), and the pixel aspect ratio is left unset (equivalent to
/// 1:1).
///
/// As in `minimum_row_bytes`, an unset `constraints.pixel_format_modifier` is treated as
/// `PixelFormatModifier::Linear`.
pub fn constraints_to_image_format(
    constraints: &ImageFormatConstraints,
    width: u32,
    height: u32,
) -> Result<ImageFormat> {
    let result = image_format_core::constraints_to_image_format(
        &to_core_constraints(constraints),
        width,
        height,
    )?;
    Ok(ImageFormat {
        pixel_format: Some(PixelFormat::from_primitive_allow_unknown(result.pixel_format)),
        pixel_format_modifier: Some(PixelFormatModifier::from_primitive_allow_unknown(
            result.pixel_format_modifier,
        )),
        color_space: result.color_space.map(ColorSpace::from_primitive_allow_unknown),
        size: Some(from_core_size(result.size)),
        bytes_per_row: Some(result.bytes_per_row),
        display_rect: Some(from_core_rect(result.display_rect)),
        ..Default::default()
    })
}

// The core crate uses the underlying values of the FIDL enums and bits, and of the ZBI pixel
// formats; check that they match.
const _: () = {
    use core_types::{
        color_space as cs, pixel_format as pf, pixel_format_modifier as pfm,
        zbi_pixel_format as zpf,
    };
    use fidl_fuchsia_images2 as fimages2;

    assert!(pf::INVALID == PixelFormat::Invalid.into_primitive());
    assert!(pf::R8G8B8A8 == PixelFormat::R8G8B8A8.into_primitive());
    assert!(pf::R8G8B8X8 == PixelFormat::R8G8B8X8.into_primitive());
    assert!(pf::B8G8R8A8 == PixelFormat::B8G8R8A8.into_primitive());
    assert!(pf::B8G8R8X8 == PixelFormat::B8G8R8X8.into_primitive());
    assert!(pf::I420 == PixelFormat::I420.into_primitive());
    assert!(pf::M420 == PixelFormat::M420.into_primitive());
    assert!(pf::NV12 == PixelFormat::Nv12.into_primitive());
    assert!(pf::YUY2 == PixelFormat::Yuy2.into_primitive());
    assert!(pf::MJPEG == PixelFormat::Mjpeg.into_primitive());
    assert!(pf::YV12 == PixelFormat::Yv12.into_primitive());
    assert!(pf::B8G8R8 == PixelFormat::B8G8R8.into_primitive());
    assert!(pf::R5G6B5 == PixelFormat::R5G6B5.into_primitive());
    assert!(pf::R3G3B2 == PixelFormat::R3G3B2.into_primitive());
    assert!(pf::R2G2B2X2 == PixelFormat::R2G2B2X2.into_primitive());
    assert!(pf::L8 == PixelFormat::L8.into_primitive());
    assert!(pf::R8 == PixelFormat::R8.into_primitive());
    assert!(pf::R8G8 == PixelFormat::R8G8.into_primitive());
    assert!(pf::A2R10G10B10 == PixelFormat::A2R10G10B10.into_primitive());
    assert!(pf::A2B10G10R10 == PixelFormat::A2B10G10R10.into_primitive());
    assert!(pf::P010 == PixelFormat::P010.into_primitive());
    assert!(pf::R8G8B8 == PixelFormat::R8G8B8.into_primitive());
    assert!(pf::R16 == PixelFormat::R16.into_primitive());
    assert!(pf::DO_NOT_CARE == PixelFormat::DoNotCare.into_primitive());

    assert!(cs::INVALID == ColorSpace::Invalid.into_primitive());
    assert!(cs::SRGB == ColorSpace::Srgb.into_primitive());
    assert!(cs::REC601_NTSC == ColorSpace::Rec601Ntsc.into_primitive());
    assert!(cs::REC601_NTSC_FULL_RANGE == ColorSpace::Rec601NtscFullRange.into_primitive());
    assert!(cs::REC601_PAL == ColorSpace::Rec601Pal.into_primitive());
    assert!(cs::REC601_PAL_FULL_RANGE == ColorSpace::Rec601PalFullRange.into_primitive());
    assert!(cs::REC709 == ColorSpace::Rec709.into_primitive());
    assert!(cs::REC2020 == ColorSpace::Rec2020.into_primitive());
    assert!(cs::REC2100 == ColorSpace::Rec2100.into_primitive());
    assert!(cs::PASSTHROUGH == ColorSpace::Passthrough.into_primitive());
    assert!(cs::DO_NOT_CARE == ColorSpace::DoNotCare.into_primitive());

    assert!(pfm::LINEAR == PixelFormatModifier::Linear.into_primitive());
    assert!(pfm::INTEL_I915_X_TILED == PixelFormatModifier::IntelI915XTiled.into_primitive());
    assert!(pfm::INTEL_I915_Y_TILED == PixelFormatModifier::IntelI915YTiled.into_primitive());
    assert!(pfm::INTEL_I915_YF_TILED == PixelFormatModifier::IntelI915YfTiled.into_primitive());
    assert!(
        pfm::INTEL_I915_Y_TILED_CCS == PixelFormatModifier::IntelI915YTiledCcs.into_primitive()
    );
    assert!(
        pfm::INTEL_I915_YF_TILED_CCS == PixelFormatModifier::IntelI915YfTiledCcs.into_primitive()
    );
    assert!(pfm::INTEL_CCS_BIT == fimages2::FORMAT_MODIFIER_INTEL_CCS_BIT);
    assert!(pfm::ARM_AFBC_16X16 == PixelFormatModifier::ArmAfbc16X16.into_primitive());
    assert!(pfm::ARM_AFBC_32X8 == PixelFormatModifier::ArmAfbc32X8.into_primitive());
    assert!(pfm::ARM_LINEAR_TE == PixelFormatModifier::ArmLinearTe.into_primitive());
    assert!(pfm::ARM_YUV_BIT == fimages2::FORMAT_MODIFIER_ARM_YUV_BIT);
    assert!(pfm::ARM_SPLIT_BLOCK_BIT == fimages2::FORMAT_MODIFIER_ARM_SPLIT_BLOCK_BIT);
    assert!(pfm::ARM_SPARSE_BIT == fimages2::FORMAT_MODIFIER_ARM_SPARSE_BIT);
    assert!(pfm::ARM_BCH_BIT == fimages2::FORMAT_MODIFIER_ARM_BCH_BIT);
    assert!(pfm::ARM_TE_BIT == fimages2::FORMAT_MODIFIER_ARM_TE_BIT);
    assert!(pfm::ARM_TILED_HEADER_BIT == fimages2::FORMAT_MODIFIER_ARM_TILED_HEADER_BIT);
    assert!(pfm::VENDOR_ARM == fimages2::FORMAT_MODIFIER_VENDOR_ARM);
    assert!(
        pfm::GOOGLE_GOLDFISH_OPTIMAL == PixelFormatModifier::GoogleGoldfishOptimal.into_primitive()
    );
    assert!(pfm::PVR_FBCDC_8X8_V14 == PixelFormatModifier::PvrFbcdc8X8V14.into_primitive());
    assert!(pfm::PVR_FBCDC_16X4_V14 == PixelFormatModifier::PvrFbcdc16X4V14.into_primitive());
    assert!(pfm::VENDOR_PVR == fimages2::FORMAT_MODIFIER_VENDOR_PVR);

    assert!(zpf::NONE == zbi::PixelFormat::NONE.as_raw());
    assert!(zpf::RGB_565 == zbi::PixelFormat::RGB_565.as_raw());
    assert!(zpf::RGB_332 == zbi::PixelFormat::RGB_332.as_raw());
    assert!(zpf::RGB_2220 == zbi::PixelFormat::RGB_2220.as_raw());
    assert!(zpf::ARGB_8888 == zbi::PixelFormat::ARGB_8888.as_raw());
    assert!(zpf::RGB_X888 == zbi::PixelFormat::RGB_X888.as_raw());
    assert!(zpf::MONO_8 == zbi::PixelFormat::MONO_8.as_raw());
    assert!(zpf::NV12 == zbi::PixelFormat::NV12.as_raw());
    assert!(zpf::I420 == zbi::PixelFormat::I420.as_raw());
    assert!(zpf::RGB_888 == zbi::PixelFormat::RGB_888.as_raw());
    assert!(zpf::ABGR_8888 == zbi::PixelFormat::ABGR_8888.as_raw());
    assert!(zpf::BGR_888_X == zbi::PixelFormat::BGR_888_X.as_raw());
    assert!(zpf::ARGB_2_10_10_10 == zbi::PixelFormat::ARGB_2_10_10_10.as_raw());
    assert!(zpf::ABGR_2_10_10_10 == zbi::PixelFormat::ABGR_2_10_10_10.as_raw());
};

#[cfg(test)]
mod tests {
    use super::*;

    fn pfm(pixel_format: PixelFormat, modifier: PixelFormatModifier) -> PixelFormatAndModifier {
        PixelFormatAndModifier { pixel_format, pixel_format_modifier: modifier }
    }

    fn image_format(
        pixel_format: PixelFormat,
        modifier: PixelFormatModifier,
        width: u32,
        height: u32,
        bytes_per_row: u32,
    ) -> ImageFormat {
        ImageFormat {
            pixel_format: Some(pixel_format),
            pixel_format_modifier: Some(modifier),
            size: Some(SizeU { width, height }),
            bytes_per_row: Some(bytes_per_row),
            ..Default::default()
        }
    }

    fn constraints(
        pixel_format: PixelFormat,
        modifier: PixelFormatModifier,
    ) -> ImageFormatConstraints {
        ImageFormatConstraints {
            pixel_format: Some(pixel_format),
            pixel_format_modifier: Some(modifier),
            ..Default::default()
        }
    }

    #[test]
    fn pixel_format_properties() {
        let linear_nv12 = pfm(PixelFormat::Nv12, PixelFormatModifier::Linear);
        assert!(is_supported(&linear_nv12));
        assert_eq!(bits_per_pixel(&linear_nv12), Ok(12));
        assert_eq!(stride_bytes_per_width_pixel(&linear_nv12), Ok(1));
        assert_eq!(surface_width_min_divisor(&linear_nv12), Ok(2));
        assert_eq!(surface_height_min_divisor(&linear_nv12), Ok(2));
        assert_eq!(sample_alignment(&linear_nv12), Ok(2));
        assert_eq!(row_bytes_min_divisor(&linear_nv12), Ok(1));
        assert!(!is_non_tiled_single_plane(&linear_nv12));
        let afbc_nv12 = pfm(PixelFormat::Nv12, PixelFormatModifier::ArmAfbc16X16);
        assert!(!is_supported(&afbc_nv12));
        assert_eq!(bits_per_pixel(&afbc_nv12), Err(Error::UnsupportedPixelFormat));
        assert_eq!(row_bytes_min_divisor(&afbc_nv12), Err(Error::UnsupportedPixelFormat));
        let x_tiled_bgra = pfm(PixelFormat::B8G8R8A8, PixelFormatModifier::IntelI915XTiled);
        assert_eq!(row_bytes_min_divisor(&x_tiled_bgra), Ok(512));
        let afbc_bgra = pfm(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmAfbc16X16);
        assert_eq!(row_bytes_min_divisor(&afbc_bgra), Ok(64));
        let linear_bgra = pfm(PixelFormat::B8G8R8A8, PixelFormatModifier::Linear);
        assert!(is_non_tiled_single_plane(&linear_bgra));
        assert!(is_compatible_with_protected_memory(&linear_bgra));
        let te_bgra = pfm(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmLinearTe);
        assert!(!is_compatible_with_protected_memory(&te_bgra));
    }

    #[test]
    fn color_spaces() {
        let nv12 = pfm(PixelFormat::Nv12, PixelFormatModifier::Linear);
        assert!(is_supported_color_space_for_pixel_format(ColorSpace::Rec709, &nv12));
        assert!(!is_supported_color_space_for_pixel_format(ColorSpace::Rec2100, &nv12));
        assert!(!is_supported_color_space_for_pixel_format(ColorSpace::Srgb, &nv12));
        assert!(is_supported_color_space_for_pixel_format(ColorSpace::Passthrough, &nv12));
        let p010 = pfm(PixelFormat::P010, PixelFormatModifier::Linear);
        assert!(is_supported_color_space_for_pixel_format(ColorSpace::Rec2100, &p010));
        let r16 = pfm(PixelFormat::R16, PixelFormatModifier::Linear);
        assert!(is_supported(&r16));
        assert!(is_non_tiled_single_plane(&r16));
        assert_eq!(bits_per_pixel(&r16), Ok(16));
        assert_eq!(stride_bytes_per_width_pixel(&r16), Ok(2));
        assert_eq!(sample_alignment(&r16), Ok(2));
        assert!(is_supported_color_space_for_pixel_format(ColorSpace::Passthrough, &r16));
        assert!(is_supported_color_space_for_pixel_format(ColorSpace::Srgb, &r16));
        assert!(!is_supported_color_space_for_pixel_format(ColorSpace::Rec709, &r16));
        assert!(!is_supported_color_space_for_pixel_format(ColorSpace::Rec2100, &r16));
    }

    #[test]
    fn zbi() {
        assert_eq!(pixel_format_from_zbi(zbi::PixelFormat::RGB_565), Ok(PixelFormat::R5G6B5));
        assert_eq!(pixel_format_from_zbi(zbi::PixelFormat::RGB_X888), Ok(PixelFormat::B8G8R8A8));
        assert!(pixel_format_from_zbi(zbi::PixelFormat::NONE).is_err());
    }

    #[test]
    fn linear_layout() {
        let f = image_format(PixelFormat::I420, PixelFormatModifier::Linear, 18, 20, 32);
        assert_eq!(image_size(&f), Ok(32 * 20 * 3 / 2));
        assert_eq!(plane_byte_offset(&f, 0), Ok(0));
        assert_eq!(plane_byte_offset(&f, 1), Ok(32 * 20));
        assert_eq!(plane_byte_offset(&f, 2), Ok(32 * 20 + 32 / 2 * 20 / 2));
        assert_eq!(plane_byte_offset(&f, 3), Err(Error::InvalidPlane(3)));
        assert_eq!(plane_row_bytes(&f, 0), Ok(32));
        assert_eq!(plane_row_bytes(&f, 1), Ok(16));
        assert_eq!(plane_row_bytes(&f, 2), Ok(16));
        assert_eq!(plane_row_bytes(&f, 3), Err(Error::InvalidPlane(3)));
    }

    #[test]
    fn intel_tile_product_is_32_bit() {
        let tiles = 1u32 << 20;
        let f = image_format(
            PixelFormat::B8G8R8A8,
            PixelFormatModifier::IntelI915YTiled,
            tiles * 32,
            32,
            tiles * 128,
        );
        assert_eq!(image_size(&f), Err(Error::Overflow));
        let f = image_format(
            PixelFormat::B8G8R8A8,
            PixelFormatModifier::IntelI915YTiled,
            (tiles - 1) * 32,
            32,
            (tiles - 1) * 128,
        );
        assert_eq!(image_size(&f), Ok(u64::from(tiles - 1) * 4096));
    }

    #[test]
    fn pvric_layout() {
        let c = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::PvrFbcdc8X8V14);
        let f = constraints_to_image_format(&c, 10 * 8, 5 * 8).unwrap();
        assert_eq!(f.bytes_per_row, Some(10 * 32));
        assert_eq!(image_size(&f), Ok(256 + 10 * 5 * 256));
        assert_eq!(plane_byte_offset(&f, 0), Ok(256));
        assert_eq!(plane_byte_offset(&f, 3), Ok(0));
        assert_eq!(plane_byte_offset(&f, 1), Err(Error::InvalidPlane(1)));
        assert_eq!(plane_row_bytes(&f, 0), Ok(10 * 32));
        assert_eq!(plane_row_bytes(&f, 3), Ok(10));
        assert_eq!(plane_row_bytes(&f, 1), Err(Error::InvalidPlane(1)));
    }

    #[test]
    fn afbc_and_goldfish_row_bytes() {
        let mut afbc = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmAfbc16X16Te);
        let base = constraints_to_image_format(&afbc, 17, 16).unwrap();
        assert_eq!(base.bytes_per_row, Some(128));
        assert_eq!(plane_row_bytes(&base, 0), Ok(128));
        assert_eq!(plane_row_bytes(&base, 3), Ok(64));
        assert_eq!(plane_byte_offset(&base, 3), Ok(3072));
        assert_eq!(image_size(&base), Ok(3392));

        afbc.min_bytes_per_row = Some(512);
        let padded = constraints_to_image_format(&afbc, 17, 16).unwrap();
        assert_eq!(padded.bytes_per_row, Some(512));
        assert_eq!(plane_row_bytes(&padded, 0), Ok(512));
        assert_eq!(plane_row_bytes(&padded, 3), Ok(64));
        assert_eq!(plane_byte_offset(&padded, 3), Ok(9216));
        assert_eq!(image_size(&padded), Ok(9536));

        afbc.min_bytes_per_row = Some(1000);
        let wide = constraints_to_image_format(&afbc, 17, 16).unwrap();
        assert_eq!(wide.bytes_per_row, Some(1024));
        assert_eq!(plane_row_bytes(&wide, 0), Ok(1024));
        assert_eq!(plane_row_bytes(&wide, 3), Ok(64));
        assert_eq!(plane_byte_offset(&wide, 3), Ok(17408));
        assert_eq!(image_size(&wide), Ok(17728));

        let wide_logical = constraints_to_image_format(&afbc, 129, 16).unwrap();
        assert_eq!(wide_logical.bytes_per_row, Some(1024));
        assert_eq!(plane_row_bytes(&wide_logical, 3), Ok(128));
        assert_eq!(plane_byte_offset(&wide_logical, 3), Ok(17408));
        assert_eq!(image_size(&wide_logical), Ok(17984));

        // Hand-built unaligned bytes_per_row >= minimum rounds up to 256.
        let unaligned_afbc =
            image_format(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmAfbc16X16, 17, 16, 200);
        let mut expected_afbc_c =
            constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmAfbc16X16);
        expected_afbc_c.min_bytes_per_row = Some(256);
        let expected_afbc = constraints_to_image_format(&expected_afbc_c, 17, 16).unwrap();
        assert_eq!(plane_row_bytes(&unaligned_afbc, 0), Ok(256));
        assert_eq!(image_size(&unaligned_afbc), image_size(&expected_afbc));

        // 32x8 AFBC non-tiled and tiled-header sizes (with and without TE).
        let afbc_32x8 = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmAfbc32X8);
        let f_32x8 = constraints_to_image_format(&afbc_32x8, 17, 9).unwrap();
        assert_eq!(f_32x8.bytes_per_row, Some(128));
        assert_eq!(image_size(&f_32x8), Ok(3072));
        let afbc_32x8_tiled = constraints(
            PixelFormat::B8G8R8A8,
            PixelFormatModifier::from_primitive_allow_unknown(
                PixelFormatModifier::ArmAfbc32X8.into_primitive()
                    | fidl_fuchsia_images2::FORMAT_MODIFIER_ARM_TILED_HEADER_BIT,
            ),
        );
        let f_32x8_tiled = constraints_to_image_format(&afbc_32x8_tiled, 17, 9).unwrap();
        assert_eq!(f_32x8_tiled.bytes_per_row, Some(1024));
        assert_eq!(image_size(&f_32x8_tiled), Ok(69632));
        let afbc_32x8_tiled_te = constraints(
            PixelFormat::B8G8R8A8,
            PixelFormatModifier::from_primitive_allow_unknown(
                PixelFormatModifier::ArmAfbc32X8.into_primitive()
                    | fidl_fuchsia_images2::FORMAT_MODIFIER_ARM_TILED_HEADER_BIT
                    | fidl_fuchsia_images2::FORMAT_MODIFIER_ARM_TE_BIT,
            ),
        );
        let f_32x8_tiled_te = constraints_to_image_format(&afbc_32x8_tiled_te, 17, 9).unwrap();
        assert_eq!(plane_byte_offset(&f_32x8_tiled_te, 3), Ok(69632));
        assert_eq!(plane_row_bytes(&f_32x8_tiled_te, 3), Ok(64));
        assert_eq!(image_size(&f_32x8_tiled_te), Ok(69952));

        // ARM linear TE row bytes scaling (4-byte and 3-byte formats): plane 3 offset follows
        // bytes_per_row while plane 3 row bytes and TE buffer size follow logical size.width.
        let mut linear_te = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::ArmLinearTe);
        linear_te.min_bytes_per_row = Some(1024);
        let f_te = constraints_to_image_format(&linear_te, 10, 10).unwrap();
        assert_eq!(plane_row_bytes(&f_te, 3), Ok(64));
        assert_eq!(plane_byte_offset(&f_te, 3), Ok(10240));
        assert_eq!(image_size(&f_te), Ok(10560));

        let f_te_wide = constraints_to_image_format(&linear_te, 129, 10).unwrap();
        assert_eq!(plane_row_bytes(&f_te_wide, 3), Ok(128));
        assert_eq!(plane_byte_offset(&f_te_wide, 3), Ok(10240));
        assert_eq!(image_size(&f_te_wide), Ok(10816));

        let mut rgb_te = constraints(PixelFormat::R8G8B8, PixelFormatModifier::ArmLinearTe);
        rgb_te.min_bytes_per_row = Some(384);
        let f_rgb_384 = constraints_to_image_format(&rgb_te, 10, 10).unwrap();
        assert_eq!(plane_row_bytes(&f_rgb_384, 3), Ok(64));
        assert_eq!(image_size(&f_rgb_384), Ok(4160));
        rgb_te.min_bytes_per_row = Some(385);
        let f_rgb_385 = constraints_to_image_format(&rgb_te, 10, 10).unwrap();
        assert_eq!(plane_byte_offset(&f_rgb_385, 3), Ok(3904));
        assert_eq!(plane_row_bytes(&f_rgb_385, 3), Ok(64));
        assert_eq!(image_size(&f_rgb_385), Ok(4224));

        let goldfish = constraints(PixelFormat::Nv12, PixelFormatModifier::GoogleGoldfishOptimal);
        let gf = constraints_to_image_format(&goldfish, 64, 32).unwrap();
        assert_eq!(gf.bytes_per_row, Some(64));
        assert_eq!(plane_byte_offset(&gf, 1), Ok(64 * 32));
        assert_eq!(plane_row_bytes(&gf, 1), Ok(64));
    }

    #[test]
    fn undersized_bytes_per_row() {
        for bad_bpr in [0, 1000, 7679] {
            let afbc = image_format(
                PixelFormat::B8G8R8A8,
                PixelFormatModifier::ArmAfbc16X16Te,
                1920,
                1080,
                bad_bpr,
            );
            assert_eq!(image_size(&afbc), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_row_bytes(&afbc, 0), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_row_bytes(&afbc, 3), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_byte_offset(&afbc, 3), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_byte_offset(&afbc, 0), Ok(0));
        }

        let intel = image_format(
            PixelFormat::B8G8R8A8,
            PixelFormatModifier::IntelI915XTiled,
            1921,
            1080,
            7684,
        );
        assert_eq!(image_size(&intel), Err(Error::BytesPerRowTooSmall));
        assert_eq!(plane_row_bytes(&intel, 0), Err(Error::BytesPerRowTooSmall));
        assert_eq!(plane_byte_offset(&intel, 0), Ok(0));

        let pvric =
            image_format(PixelFormat::B8G8R8A8, PixelFormatModifier::PvrFbcdc8X8V14, 17, 16, 68);
        assert_eq!(image_size(&pvric), Err(Error::BytesPerRowTooSmall));
        assert_eq!(plane_byte_offset(&pvric, 0), Err(Error::BytesPerRowTooSmall));
        assert_eq!(plane_row_bytes(&pvric, 0), Err(Error::BytesPerRowTooSmall));
        assert_eq!(plane_byte_offset(&pvric, 3), Ok(0));

        for modifier in [
            PixelFormatModifier::Linear,
            PixelFormatModifier::GoogleGoldfishOptimal,
            PixelFormatModifier::ArmLinearTe,
        ] {
            let fmt = image_format(PixelFormat::Nv12, modifier, 1920, 1080, 1919);
            assert_eq!(image_size(&fmt), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_row_bytes(&fmt, 0), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_row_bytes(&fmt, 1), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_byte_offset(&fmt, 1), Err(Error::BytesPerRowTooSmall));
            assert_eq!(plane_byte_offset(&fmt, 0), Ok(0));
        }
    }

    #[test]
    fn missing_and_unsupported() {
        let mut f = image_format(PixelFormat::B8G8R8A8, PixelFormatModifier::Linear, 10, 10, 40);
        f.pixel_format = None;
        assert_eq!(image_size(&f), Err(Error::MissingField("pixel_format")));
        f.pixel_format = Some(PixelFormat::B8G8R8A8);
        f.pixel_format_modifier = None;
        assert_eq!(image_size(&f), Ok(400));
        f.bytes_per_row = None;
        assert_eq!(image_size(&f), Err(Error::MissingField("bytes_per_row")));
        f.pixel_format_modifier = Some(PixelFormatModifier::from_primitive_allow_unknown(1));
        assert_eq!(image_size(&f), Err(Error::UnsupportedPixelFormat));
    }

    #[test]
    fn linear_row_bytes() {
        let mut c = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::Linear);
        c.min_size = Some(SizeU { width: 12, height: 1 });
        c.max_size = Some(SizeU { width: 100, height: u32::MAX });
        c.bytes_per_row_divisor = Some(32);
        c.max_bytes_per_row = Some(100000);
        assert_eq!(minimum_row_bytes(&c, 17), Ok(4 * 24));
        assert_eq!(minimum_row_bytes(&c, 11), Err(Error::NotPermittedByConstraints));
        assert_eq!(minimum_row_bytes(&c, 101), Err(Error::NotPermittedByConstraints));
        c.bytes_per_row_divisor = Some(0);
        assert_eq!(minimum_row_bytes(&c, 17), Err(Error::Overflow));

        // Large values near u32::MAX where value + divisor - 1 would overflow u32.
        c.min_size = Some(SizeU { width: 1, height: 1 });
        c.max_size = Some(SizeU { width: u32::MAX, height: u32::MAX });
        c.max_bytes_per_row = None;
        c.bytes_per_row_divisor = Some(344064);
        assert_eq!(minimum_row_bytes(&c, 1073737728), Ok(4294950912));
        assert_eq!(minimum_row_bytes(&c, 1073737727), Ok(4294950912));
        assert_eq!(minimum_row_bytes(&c, 1073737729), Err(Error::Overflow));
    }

    #[test]
    fn to_image_format() {
        let mut c = constraints(PixelFormat::Nv12, PixelFormatModifier::Linear);
        c.color_spaces = Some(vec![ColorSpace::Rec709, ColorSpace::Rec601Pal]);
        c.bytes_per_row_divisor = Some(64);
        c.size_alignment = Some(SizeU { width: 2, height: 2 });
        let f = constraints_to_image_format(&c, 1920, 1080).unwrap();
        assert_eq!(f.pixel_format, Some(PixelFormat::Nv12));
        assert_eq!(f.pixel_format_modifier, Some(PixelFormatModifier::Linear));
        assert_eq!(f.color_space, Some(ColorSpace::Rec709));
        assert_eq!(f.size, Some(SizeU { width: 1920, height: 1080 }));
        assert_eq!(f.bytes_per_row, Some(1920));
        assert_eq!(f.display_rect, Some(RectU { x: 0, y: 0, width: 1920, height: 1080 }));
        assert_eq!(f.valid_size, None);
        assert_eq!(f.pixel_aspect_ratio, None);
        assert_eq!(
            constraints_to_image_format(&c, 1921, 1080),
            Err(Error::NotPermittedByConstraints)
        );

        c.color_spaces = Some(vec![]);
        assert_eq!(constraints_to_image_format(&c, 1920, 1080).unwrap().color_space, None);

        c.size_alignment = Some(SizeU { width: 0, height: 2 });
        assert_eq!(
            constraints_to_image_format(&c, 1920, 1080),
            Err(Error::NotPermittedByConstraints)
        );

        // Width 0 has a minimum bytes per row of 0, but isn't a valid image.
        c.size_alignment = None;
        assert_eq!(minimum_row_bytes(&c, 0), Ok(0));
        assert_eq!(constraints_to_image_format(&c, 0, 1080), Err(Error::NotPermittedByConstraints));

        // An unset modifier is treated as LINEAR.
        c.pixel_format_modifier = None;
        let f = constraints_to_image_format(&c, 1920, 1080).unwrap();
        assert_eq!(f.pixel_format_modifier, Some(PixelFormatModifier::Linear));
    }

    #[test]
    fn unknown_enum_values_round_trip() {
        // A supported modifier that isn't a named FIDL value: AFBC 16x16 with the BCH bit.
        let unnamed_modifier =
            PixelFormatModifier::from_primitive_allow_unknown(0x0800000000000801);
        assert!(unnamed_modifier.is_unknown());
        // A color space that isn't a known FIDL value.
        let unknown_color_space = ColorSpace::from_primitive_allow_unknown(100);
        let mut c = constraints(PixelFormat::B8G8R8A8, unnamed_modifier);
        c.color_spaces = Some(vec![unknown_color_space, ColorSpace::Srgb]);
        let f = constraints_to_image_format(&c, 64, 64).unwrap();
        assert_eq!(f.pixel_format_modifier, Some(unnamed_modifier));
        assert_eq!(f.color_space, Some(unknown_color_space));
    }

    #[test]
    fn no_color_spaces() {
        let c = constraints(PixelFormat::B8G8R8A8, PixelFormatModifier::Linear);
        assert_eq!(c.color_spaces, None);
        assert_eq!(constraints_to_image_format(&c, 64, 64).unwrap().color_space, None);
    }

    #[test]
    fn display_rect_and_size_fallback() {
        let mut f = ImageFormat::default();
        assert_eq!(display_rect(&f), RectU { x: 0, y: 0, width: 0, height: 0 });
        assert_eq!(display_size(&f), SizeU { width: 0, height: 0 });

        f.size = Some(SizeU { width: 1920, height: 1088 });
        assert_eq!(display_rect(&f), RectU { x: 0, y: 0, width: 1920, height: 1088 });
        assert_eq!(display_size(&f), SizeU { width: 1920, height: 1088 });

        f.valid_size = Some(SizeU { width: 1912, height: 1084 });
        assert_eq!(display_rect(&f), RectU { x: 0, y: 0, width: 1912, height: 1084 });
        assert_eq!(display_size(&f), SizeU { width: 1912, height: 1084 });

        f.size = None;
        assert_eq!(display_rect(&f), RectU { x: 0, y: 0, width: 1912, height: 1084 });
        assert_eq!(display_size(&f), SizeU { width: 1912, height: 1084 });

        f.size = Some(SizeU { width: 1920, height: 1088 });
        f.display_rect = Some(RectU { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_rect(&f), RectU { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_size(&f), SizeU { width: 1900, height: 1080 });

        f.valid_size = None;
        f.size = None;
        assert_eq!(display_rect(&f), RectU { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_size(&f), SizeU { width: 1900, height: 1080 });
    }
}
