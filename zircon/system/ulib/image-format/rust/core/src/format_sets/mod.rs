// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Groups of pixel format and modifier combinations that share a memory layout scheme.

mod afbc;
mod arm_te_linear;
mod arm_transaction_elimination;
mod goldfish;
mod intel_tiled;
mod linear;
mod pvric;

use crate::checked::{OrOverflow, least_common_multiple, round_up_u32};
use crate::error::{Error, Result};
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, Size, pixel_format,
    pixel_format_modifier,
};

/// A set of supported pixel format and modifier combinations and their memory layout.
///
/// Except for `is_supported`, the methods may only be called for pixel formats and modifiers for
/// which `is_supported` is true, with the `pixel_format` that corresponds to the `image_format` or
/// `constraints` argument.
pub(crate) trait FormatSet: Sync {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool;

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64>;

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64>;

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32>;

    fn is_non_tiled_single_plane(&self, pixel_format: &PixelFormatAndModifier) -> bool;

    fn row_bytes_min_divisor(&self, pixel_format: &PixelFormatAndModifier) -> u32;

    fn minimum_row_bytes(
        &self,
        constraints: &ImageFormatConstraints,
        pixel_format: &PixelFormatAndModifier,
        width: u32,
    ) -> Result<u32>;
}

/// The format sets, in lookup order. At most one format set supports any given pixel format and
/// modifier combination.
static FORMAT_SETS: [&dyn FormatSet; 6] = [
    &linear::LinearFormats,
    &intel_tiled::IntelTiledFormats,
    &afbc::AfbcFormats,
    &arm_te_linear::ArmTeLinearFormats,
    &goldfish::GoldfishFormats,
    &pvric::PvricFormats,
];

/// Returns the format set that supports the pixel format and modifier, if any.
pub(crate) fn find(pixel_format: &PixelFormatAndModifier) -> Option<&'static dyn FormatSet> {
    FORMAT_SETS.iter().copied().find(|set| set.is_supported(pixel_format))
}

/// Returns the pixel format and modifier of `image_format`. An unset modifier is treated as
/// LINEAR.
pub(crate) fn pixel_format_of_image_format(
    image_format: &ImageFormat,
) -> Result<PixelFormatAndModifier> {
    Ok(PixelFormatAndModifier {
        pixel_format: image_format.pixel_format.ok_or(Error::MissingField("pixel_format"))?,
        pixel_format_modifier: image_format
            .pixel_format_modifier
            .unwrap_or(pixel_format_modifier::LINEAR),
    })
}

/// Returns the pixel format and modifier of `constraints`. An unset modifier is treated as LINEAR.
pub(crate) fn pixel_format_of_constraints(
    constraints: &ImageFormatConstraints,
) -> Result<PixelFormatAndModifier> {
    Ok(PixelFormatAndModifier {
        pixel_format: constraints.pixel_format.ok_or(Error::MissingField("pixel_format"))?,
        pixel_format_modifier: constraints
            .pixel_format_modifier
            .unwrap_or(pixel_format_modifier::LINEAR),
    })
}

pub(crate) fn size(image_format: &ImageFormat) -> Result<Size> {
    image_format.size.ok_or(Error::MissingField("size"))
}

pub(crate) fn bytes_per_row(image_format: &ImageFormat) -> Result<u32> {
    image_format.bytes_per_row.ok_or(Error::MissingField("bytes_per_row"))
}

/// Aligns `width` to `constraints.size_alignment` (if set) and checks it against
/// `constraints.min_size` and `constraints.max_size`.
///
/// The caller isn't required to align the width to `size_alignment.width`, but producers are
/// expected to conform to `size_alignment.width` for the `ImageFormat.size.width` they generate.
/// The aligned width is what the row bytes are computed for, so it's the aligned width that must
/// be within `min_size` and `max_size`.
pub(crate) fn align_and_check_width(
    constraints: &ImageFormatConstraints,
    width: u32,
) -> Result<u32> {
    let width = match constraints.size_alignment {
        Some(size_alignment) => round_up_u32(width, size_alignment.width).or_overflow()?,
        None => width,
    };
    if constraints.min_size.is_some_and(|min_size| width < min_size.width)
        || constraints.max_size.is_some_and(|max_size| width > max_size.width)
    {
        return Err(Error::NotPermittedByConstraints);
    }
    Ok(width)
}

/// Applies `constraints.min_bytes_per_row`, `constraints.bytes_per_row_divisor` (and
/// `format_bytes_per_row_divisor`, using their least common multiple), and
/// `constraints.max_bytes_per_row` to `non_padding_bytes_per_row`.
pub(crate) fn apply_row_bytes_constraints(
    constraints: &ImageFormatConstraints,
    non_padding_bytes_per_row: u32,
    format_bytes_per_row_divisor: u32,
) -> Result<u32> {
    let min_bytes_per_row = constraints.min_bytes_per_row.unwrap_or(0);
    // The row bytes must be a multiple of both the constraints' divisor and the format's row
    // divisor (such as the tile width in bytes), so use their least common multiple.
    let bytes_per_row_divisor = least_common_multiple(
        constraints.bytes_per_row_divisor.unwrap_or(1),
        format_bytes_per_row_divisor,
    )
    .or_overflow()?;
    let minimum_row_bytes =
        round_up_u32(non_padding_bytes_per_row.max(min_bytes_per_row), bytes_per_row_divisor)
            .or_overflow()?;
    if constraints.max_bytes_per_row.is_some_and(|max| minimum_row_bytes > max) {
        return Err(Error::NotPermittedByConstraints);
    }
    Ok(minimum_row_bytes)
}

/// Returns true for the 8:8:8:8 RGB formats (`R8G8B8A8`, `R8G8B8X8`, `B8G8R8A8`, `B8G8R8X8`).
pub(crate) fn is_8888_rgb(pixel_format: u32) -> bool {
    matches!(
        pixel_format,
        pixel_format::R8G8B8A8
            | pixel_format::R8G8B8X8
            | pixel_format::B8G8R8A8
            | pixel_format::B8G8R8X8
    )
}
