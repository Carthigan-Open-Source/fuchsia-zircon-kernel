// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Properties of pixel formats that don't depend on image dimensions.

use crate::error::{Error, Result};
use crate::format_sets;
use crate::types::{
    PixelFormatAndModifier, color_space, pixel_format, pixel_format_modifier, zbi_pixel_format,
};

/// Returns true if the pixel format and modifier combination is supported.
///
/// The other functions in this crate that take a pixel format and modifier return
/// `Error::UnsupportedPixelFormat` for combinations that aren't supported.
pub fn is_supported(pixel_format: &PixelFormatAndModifier) -> bool {
    format_sets::find(pixel_format).is_some()
}

/// Per-pixel-format properties that don't depend on the modifier.
struct Properties {
    bits_per_pixel: u32,
    stride_bytes_per_width_pixel: u32,
    surface_width_min_divisor: u32,
    surface_height_min_divisor: u32,
    sample_alignment: u32,
}

const fn properties(
    bits_per_pixel: u32,
    stride_bytes_per_width_pixel: u32,
    surface_width_min_divisor: u32,
    surface_height_min_divisor: u32,
    sample_alignment: u32,
) -> Properties {
    Properties {
        bits_per_pixel,
        stride_bytes_per_width_pixel,
        surface_width_min_divisor,
        surface_height_min_divisor,
        sample_alignment,
    }
}

/// Returns the per-pixel-format properties, or `None` for pixel formats without them (INVALID,
/// DO_NOT_CARE, MJPEG, and unknown values).
fn pixel_format_properties(value: u32) -> Option<Properties> {
    use pixel_format::*;
    Some(match value {
        R8G8B8A8 | R8G8B8X8 | B8G8R8A8 | B8G8R8X8 => properties(32, 4, 1, 1, 4),
        B8G8R8 | R8G8B8 => properties(24, 3, 1, 1, 1),
        I420 | M420 | NV12 | YV12 => properties(12, 1, 2, 2, 2),
        // Each 10-bit sample is stored in 16 bits, with 4:2:0 subsampling: 16 * 1.5.
        P010 => properties(24, 2, 2, 2, 4),
        YUY2 => properties(16, 2, 2, 2, 2),
        R5G6B5 => properties(16, 2, 1, 1, 2),
        R3G3B2 | R2G2B2X2 | L8 | R8 => properties(8, 1, 1, 1, 1),
        R8G8 | R16 => properties(16, 2, 1, 1, 2),
        A2B10G10R10 | A2R10G10B10 => properties(32, 4, 1, 1, 4),
        _ => return None,
    })
}

fn supported_properties(pixel_format: &PixelFormatAndModifier) -> Result<Properties> {
    if !is_supported(pixel_format) {
        return Err(Error::UnsupportedPixelFormat);
    }
    pixel_format_properties(pixel_format.pixel_format).ok_or(Error::UnsupportedPixelFormat)
}

/// Returns the number of bits per pixel across all the bytes that contain pixel data, accounting
/// for sub-sampling. For example, NV12 is 12 bits per pixel. Padding bits are counted, so P010
/// (10-bit samples stored in 16 bits each) is 24 bits per pixel.
pub fn bits_per_pixel(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    Ok(supported_properties(pixel_format)?.bits_per_pixel)
}

/// Returns the number of plane 0 stride bytes per pixel of width, without checking whether any
/// modifier supports the pixel format.
pub(crate) fn stride_bytes_per_width_pixel_for(pixel_format: u32) -> Option<u32> {
    pixel_format_properties(pixel_format).map(|p| p.stride_bytes_per_width_pixel)
}

/// Returns the number of plane 0 stride bytes per pixel of width (RGB pixel width or Y pixel
/// width). For formats such as NV12 that separate Y and UV data, this is for the Y plane. For
/// tiled or block-compressed formats, this is the number of bytes per pixel of width in a
/// linearized plane 0 row (for example, 4 for `R8G8B8A8` or 1 for `NV12`), not the whole row's
/// byte stride (see [`crate::minimum_row_bytes`] and [`crate::row_bytes_min_divisor`] for whole-row
/// byte stride and tile/block alignment).
pub fn stride_bytes_per_width_pixel(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    Ok(supported_properties(pixel_format)?.stride_bytes_per_width_pixel)
}

/// Returns the value that the image width must be divisible by.
pub fn surface_width_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    Ok(supported_properties(pixel_format)?.surface_width_min_divisor)
}

/// Returns the value that the image height must be divisible by.
pub fn surface_height_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    Ok(supported_properties(pixel_format)?.surface_height_min_divisor)
}

/// Returns the alignment required for the start of image data. The plane 0 stride must also be
/// divisible by this alignment.
pub fn sample_alignment(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    Ok(supported_properties(pixel_format)?.sample_alignment)
}

/// Whether sample values represent RGB or YUV.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ColorType {
    Rgb,
    Yuv,
}

/// The bits per primary sample (R, G, B, or Y), and whether the samples are RGB and/or YUV.
struct SamplingInfo {
    possible_bits_per_sample: &'static [u32],
    color_types: &'static [ColorType],
}

const fn sampling(
    possible_bits_per_sample: &'static [u32],
    color_types: &'static [ColorType],
) -> SamplingInfo {
    SamplingInfo { possible_bits_per_sample, color_types }
}

fn color_space_sampling_info(value: u32) -> Option<SamplingInfo> {
    use ColorType::*;
    use color_space::*;
    Some(match value {
        SRGB => sampling(&[8, 10, 12, 16], &[Rgb]),
        REC601_NTSC | REC601_NTSC_FULL_RANGE | REC601_PAL | REC601_PAL_FULL_RANGE | REC709 => {
            sampling(&[8, 10], &[Yuv])
        }
        REC2020 | REC2100 => sampling(&[10, 12], &[Yuv]),
        _ => return None,
    })
}

fn pixel_format_sampling_info(value: u32) -> Option<SamplingInfo> {
    use ColorType::*;
    use pixel_format::*;
    Some(match value {
        // R5G6B5, R3G3B2, and R2G2B2X2 use the same color spaces as regular 8-bit-per-component
        // formats.
        R8G8B8A8 | R8G8B8X8 | B8G8R8A8 | B8G8R8X8 | B8G8R8 | R8G8B8 | R5G6B5 | R3G3B2
        | R2G2B2X2 | R8G8 => sampling(&[8], &[Rgb]),
        A2B10G10R10 | A2R10G10B10 => sampling(&[10], &[Rgb]),
        // 8 bits RGB when uncompressed - in this context, MJPEG is essentially pretending to be
        // uncompressed.
        MJPEG => sampling(&[8], &[Rgb]),
        I420 | M420 | NV12 | YUY2 | YV12 => sampling(&[8], &[Yuv]),
        P010 => sampling(&[10], &[Yuv]),
        // Expands to RGB or YUV.
        L8 | R8 => sampling(&[8], &[Rgb, Yuv]),
        // PASSTHROUGH bypasses this check; none of the YUV color spaces support 16-bit samples.
        R16 => sampling(&[16], &[Rgb]),
        _ => return None,
    })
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
    color_space: u32,
    pixel_format: &PixelFormatAndModifier,
) -> bool {
    if color_space == color_space::PASSTHROUGH {
        return true;
    }
    let (Some(color_space_info), Some(pixel_format_info)) = (
        color_space_sampling_info(color_space),
        pixel_format_sampling_info(pixel_format.pixel_format),
    ) else {
        return false;
    };
    let color_type_matches =
        color_space_info.color_types.iter().any(|t| pixel_format_info.color_types.contains(t));
    let bits_per_sample_matches = color_space_info
        .possible_bits_per_sample
        .iter()
        .any(|b| pixel_format_info.possible_bits_per_sample.contains(b));
    color_type_matches && bits_per_sample_matches
}

/// Returns false if the pixel format and modifier can't be used with protected memory.
///
/// Formats with an ARM transaction elimination buffer occasionally need CPU writes to that buffer,
/// so they aren't compatible with protected memory. Support for the combination isn't checked.
pub fn is_compatible_with_protected_memory(pixel_format: &PixelFormatAndModifier) -> bool {
    use pixel_format_modifier::*;
    let modifier = pixel_format.pixel_format_modifier;
    if modifier == LINEAR {
        return true;
    }
    match modifier & !ARM_AFBC_MASK {
        VENDOR_ARM | ARM_AFBC_16X16 | ARM_AFBC_32X8 => modifier & ARM_TE_BIT == 0,
        _ => true,
    }
}

/// Returns true iff the pixel format and modifier are non-tiled and have a single plane.
///
/// Auxiliary data such as a transaction elimination buffer or a color control surface counts as a
/// plane, as do the separate planes of multi-plane YUV formats. MJPEG doesn't count as non-tiled
/// and single-plane. Returns false for unsupported combinations.
pub fn is_non_tiled_single_plane(pixel_format: &PixelFormatAndModifier) -> bool {
    format_sets::find(pixel_format).is_some_and(|set| set.is_non_tiled_single_plane(pixel_format))
}

/// Converts a ZBI pixel format (see `types::zbi_pixel_format`) to the corresponding
/// `fuchsia.images2/PixelFormat` value.
pub fn pixel_format_from_zbi(value: u32) -> Result<u32> {
    use pixel_format::*;
    use zbi_pixel_format as zbi;
    Ok(match value {
        zbi::RGB_565 => R5G6B5,
        zbi::RGB_332 => R3G3B2,
        zbi::RGB_2220 => R2G2B2X2,
        // Switching to using alpha.
        // TODO(b/329142833): Change RGB_X888 to B8G8R8X8 when relevant participants support
        // R8G8B8X8. The main benefit is ensuring that consumer participants reliably ignore the
        // X/A byte, treating the RGB portion as fully opaque regardless of the contents of the
        // X/A byte. Currently this happens to work out ok, but really we should ensure that
        // participants agree re. X vs. A.
        zbi::ARGB_8888 | zbi::RGB_X888 => B8G8R8A8,
        zbi::MONO_8 => L8,
        zbi::I420 => I420,
        zbi::NV12 => NV12,
        zbi::RGB_888 => B8G8R8,
        // Switching to using alpha.
        zbi::ABGR_8888 | zbi::BGR_888_X => R8G8B8A8,
        zbi::ARGB_2_10_10_10 => A2R10G10B10,
        zbi::ABGR_2_10_10_10 => A2B10G10R10,
        _ => return Err(Error::UnknownZbiPixelFormat(value)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::pixel_format_modifier::*;

    fn pfm(pixel_format: u32, pixel_format_modifier: u64) -> PixelFormatAndModifier {
        PixelFormatAndModifier { pixel_format, pixel_format_modifier }
    }

    #[test]
    fn properties_require_support() {
        let linear_nv12 = pfm(pixel_format::NV12, LINEAR);
        assert_eq!(bits_per_pixel(&linear_nv12), Ok(12));
        assert_eq!(stride_bytes_per_width_pixel(&linear_nv12), Ok(1));
        assert_eq!(surface_width_min_divisor(&linear_nv12), Ok(2));
        assert_eq!(surface_height_min_divisor(&linear_nv12), Ok(2));
        assert_eq!(sample_alignment(&linear_nv12), Ok(2));
        assert_eq!(
            bits_per_pixel(&pfm(pixel_format::NV12, ARM_AFBC_16X16)),
            Err(Error::UnsupportedPixelFormat)
        );
        // Goldfish only supports pixel formats that have a linear layout.
        let goldfish_invalid = pfm(pixel_format::INVALID, GOOGLE_GOLDFISH_OPTIMAL);
        assert!(!is_supported(&goldfish_invalid));
        assert_eq!(bits_per_pixel(&goldfish_invalid), Err(Error::UnsupportedPixelFormat));
        assert!(is_supported(&pfm(pixel_format::R8G8, GOOGLE_GOLDFISH_OPTIMAL)));
        assert_eq!(bits_per_pixel(&pfm(pixel_format::P010, LINEAR)), Ok(24));
        let linear_r16 = pfm(pixel_format::R16, LINEAR);
        assert!(is_supported(&linear_r16));
        assert!(is_non_tiled_single_plane(&linear_r16));
        assert_eq!(bits_per_pixel(&linear_r16), Ok(16));
        assert_eq!(stride_bytes_per_width_pixel(&linear_r16), Ok(2));
        assert_eq!(surface_width_min_divisor(&linear_r16), Ok(1));
        assert_eq!(surface_height_min_divisor(&linear_r16), Ok(1));
        assert_eq!(sample_alignment(&linear_r16), Ok(2));
        assert!(is_supported_color_space_for_pixel_format(color_space::PASSTHROUGH, &linear_r16));
        assert!(is_supported_color_space_for_pixel_format(color_space::SRGB, &linear_r16));
        assert!(!is_supported_color_space_for_pixel_format(color_space::REC709, &linear_r16));
    }

    #[test]
    fn protected_memory() {
        let bgra = |modifier| pfm(pixel_format::B8G8R8A8, modifier);
        assert!(is_compatible_with_protected_memory(&bgra(LINEAR)));
        assert!(!is_compatible_with_protected_memory(&bgra(ARM_LINEAR_TE)));
        assert!(is_compatible_with_protected_memory(&bgra(ARM_AFBC_16X16)));
        assert!(!is_compatible_with_protected_memory(&bgra(ARM_AFBC_16X16 | ARM_TE_BIT)));
        assert!(is_compatible_with_protected_memory(&bgra(INTEL_I915_Y_TILED)));
    }
}
