// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Linear (non-tiled) formats.

use super::{FormatSet, align_and_check_width, apply_row_bytes_constraints, bytes_per_row, size};
use crate::checked::{OrOverflow, round_up_u64};
use crate::error::{Error, Result};
use crate::pixel_format::stride_bytes_per_width_pixel_for;
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, pixel_format,
    pixel_format_modifier,
};

pub(crate) struct LinearFormats;

/// In 4:2:0 YUV formats, each row of chroma samples covers 2 rows of luma samples.
const YUV_420_LUMA_ROWS_PER_CHROMA_ROW: u64 = 2;

/// Returns the number of chroma rows for `luma_rows` in a 4:2:0 YUV format. An odd last luma
/// row still needs a chroma row, so the chroma row count is rounded up.
fn yuv420_chroma_rows(luma_rows: u64) -> Option<u64> {
    Some(
        round_up_u64(luma_rows, YUV_420_LUMA_ROWS_PER_CHROMA_ROW)?
            / YUV_420_LUMA_ROWS_PER_CHROMA_ROW,
    )
}

/// Returns true for the pixel formats that can be laid out linearly (see `linear_size`), possibly
/// with auxiliary planes in other format sets.
pub(super) fn is_linear_capable(pixel_format: u32) -> bool {
    matches!(
        pixel_format,
        pixel_format::R8G8B8A8
            | pixel_format::R8G8B8X8
            | pixel_format::B8G8R8A8
            | pixel_format::B8G8R8X8
            | pixel_format::B8G8R8
            | pixel_format::R8G8B8
            | pixel_format::I420
            | pixel_format::M420
            | pixel_format::NV12
            | pixel_format::P010
            | pixel_format::YUY2
            | pixel_format::YV12
            | pixel_format::R5G6B5
            | pixel_format::R3G3B2
            | pixel_format::R2G2B2X2
            | pixel_format::L8
            | pixel_format::R8
            | pixel_format::R8G8
            | pixel_format::R16
            | pixel_format::A2B10G10R10
            | pixel_format::A2R10G10B10
    )
}

/// Returns the size in bytes of a linear image. Pixel formats that aren't linear-capable have a
/// size of 0.
pub(super) fn linear_size(
    surface_height: u32,
    bytes_per_row: u32,
    pixel_format: u32,
) -> Option<u64> {
    let surface_height = u64::from(surface_height);
    match pixel_format {
        pixel_format::R8G8B8A8
        | pixel_format::R8G8B8X8
        | pixel_format::B8G8R8A8
        | pixel_format::B8G8R8X8
        | pixel_format::B8G8R8
        | pixel_format::R8G8B8
        | pixel_format::R5G6B5
        | pixel_format::R3G3B2
        | pixel_format::R2G2B2X2
        | pixel_format::L8
        | pixel_format::R8
        | pixel_format::R8G8
        | pixel_format::R16
        | pixel_format::A2B10G10R10
        | pixel_format::A2R10G10B10
        | pixel_format::YUY2 => surface_height.checked_mul(bytes_per_row.into()),
        pixel_format::I420
        | pixel_format::M420
        | pixel_format::NV12
        | pixel_format::YV12
        | pixel_format::P010 => {
            // 4:2:0: each chroma row takes bytes_per_row bytes (for I420 and YV12, two planes of
            // bytes_per_row / 2 bytes). For an even height, the size is 1.5 times the luma size.
            let chroma_rows = yuv420_chroma_rows(surface_height)?;
            surface_height.checked_add(chroma_rows)?.checked_mul(bytes_per_row.into())
        }
        _ => Some(0),
    }
}

/// Returns the minimum bytes per row of a linear image, or of plane 0 of a multi-plane linear
/// image.
pub(super) fn linear_minimum_row_bytes(
    constraints: &ImageFormatConstraints,
    pixel_format: &PixelFormatAndModifier,
    width: u32,
) -> Result<u32> {
    let width = align_and_check_width(constraints, width)?;
    let stride_bytes_per_width_pixel = stride_bytes_per_width_pixel_for(pixel_format.pixel_format)
        .ok_or(Error::UnsupportedPixelFormat)?;
    let non_padding_bytes_per_row =
        stride_bytes_per_width_pixel.checked_mul(width).or_overflow()?;
    apply_row_bytes_constraints(constraints, non_padding_bytes_per_row, 1)
}

/// Returns whether a linear-capable pixel format has a single plane.
///
/// M420 has only plane 0 (its chroma rows are interleaved with its luma rows), but its rows aren't
/// all the same kind, so it isn't treated as a simple single-plane format.
pub(super) fn linear_is_single_plane(pixel_format: u32) -> bool {
    matches!(
        pixel_format,
        pixel_format::R8G8B8A8
            | pixel_format::R8G8B8X8
            | pixel_format::B8G8R8A8
            | pixel_format::B8G8R8X8
            | pixel_format::B8G8R8
            | pixel_format::R5G6B5
            | pixel_format::R3G3B2
            | pixel_format::R2G2B2X2
            | pixel_format::L8
            | pixel_format::R8
            | pixel_format::R8G8
            | pixel_format::R16
            | pixel_format::A2R10G10B10
            | pixel_format::A2B10G10R10
            | pixel_format::YUY2
            | pixel_format::R8G8B8
    )
}

/// Validates that `size` and `bytes_per_row` are present and that `bytes_per_row` is at least the
/// linear minimum row bytes (`size.width * stride_bytes_per_width_pixel`) for `pixel_format`.
pub(super) fn validated_bytes_per_row(
    image_format: &ImageFormat,
    pixel_format: &PixelFormatAndModifier,
) -> Result<u32> {
    let size = size(image_format)?;
    let bytes_per_row = bytes_per_row(image_format)?;
    let stride_bytes_per_width_pixel = stride_bytes_per_width_pixel_for(pixel_format.pixel_format)
        .ok_or(Error::UnsupportedPixelFormat)?;
    let min_bytes_per_row =
        u32::try_from(u64::from(size.width) * u64::from(stride_bytes_per_width_pixel))
            .ok()
            .or_overflow()?;
    if bytes_per_row < min_bytes_per_row {
        return Err(Error::BytesPerRowTooSmall);
    }
    Ok(bytes_per_row)
}

impl FormatSet for LinearFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        pixel_format.pixel_format_modifier == pixel_format_modifier::LINEAR
            && is_linear_capable(pixel_format.pixel_format)
    }

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64> {
        let surface_height = size(image_format)?.height;
        let bytes_per_row = validated_bytes_per_row(image_format, pixel_format)?;
        linear_size(surface_height, bytes_per_row, pixel_format.pixel_format).or_overflow()
    }

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64> {
        match (plane, pixel_format.pixel_format) {
            (0, _) => Ok(0),
            (
                1,
                pixel_format::P010 | pixel_format::NV12 | pixel_format::I420 | pixel_format::YV12,
            ) => {
                let height = u64::from(size(image_format)?.height);
                let bytes_per_row = validated_bytes_per_row(image_format, pixel_format)?;
                height.checked_mul(bytes_per_row.into()).or_overflow()
            }
            (2, pixel_format::I420 | pixel_format::YV12) => {
                let height = u64::from(size(image_format)?.height);
                let bytes_per_row = u64::from(validated_bytes_per_row(image_format, pixel_format)?);
                let luma_bytes = height.checked_mul(bytes_per_row).or_overflow()?;
                let chroma_rows = yuv420_chroma_rows(height).or_overflow()?;
                let one_chroma_plane_bytes =
                    chroma_rows.checked_mul(bytes_per_row / 2).or_overflow()?;
                // The second chroma plane is just past the luma plane and the first chroma plane.
                luma_bytes.checked_add(one_chroma_plane_bytes).or_overflow()
            }
            _ => Err(Error::InvalidPlane(plane)),
        }
    }

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32> {
        match (plane, pixel_format.pixel_format) {
            (0, _) | (1, pixel_format::NV12 | pixel_format::P010) => {
                validated_bytes_per_row(image_format, pixel_format)
            }
            (1 | 2, pixel_format::I420 | pixel_format::YV12) => {
                Ok(validated_bytes_per_row(image_format, pixel_format)? / 2)
            }
            _ => Err(Error::InvalidPlane(plane)),
        }
    }

    fn is_non_tiled_single_plane(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        linear_is_single_plane(pixel_format.pixel_format)
    }

    fn row_bytes_min_divisor(&self, _pixel_format: &PixelFormatAndModifier) -> u32 {
        1
    }

    fn minimum_row_bytes(
        &self,
        constraints: &ImageFormatConstraints,
        pixel_format: &PixelFormatAndModifier,
        width: u32,
    ) -> Result<u32> {
        linear_minimum_row_bytes(constraints, pixel_format, width)
    }
}
