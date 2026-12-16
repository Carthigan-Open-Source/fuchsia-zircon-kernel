// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Image layout from image format constraints.

use crate::error::{Error, Result};
use crate::format_sets::{self, pixel_format_of_constraints};
use crate::types::{
    ConstrainedImageFormat, ImageFormatConstraints, PixelFormatAndModifier, Rect, Size,
};

/// Returns the minimum divisor that `ImageFormat.bytes_per_row` must be a multiple of for the
/// pixel format and modifier (such as the tile or block width in bytes for tiled formats, or 1
/// for linear formats).
pub fn row_bytes_min_divisor(pixel_format: &PixelFormatAndModifier) -> Result<u32> {
    let format_set = format_sets::find(pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
    Ok(format_set.row_bytes_min_divisor(pixel_format))
}

/// Returns the minimum bytes per row for an image `width` pixels wide that satisfies the
/// constraints.
///
/// The width isn't required to be aligned to `constraints.size_alignment.width` by the caller;
/// the alignment is applied as needed.
pub fn minimum_row_bytes(constraints: &ImageFormatConstraints, width: u32) -> Result<u32> {
    let pixel_format = pixel_format_of_constraints(constraints)?;
    let format_set = format_sets::find(&pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
    format_set.minimum_row_bytes(constraints, &pixel_format, width)
}

/// Returns an image format for an image of `width` x `height` pixels that satisfies the
/// constraints, using the minimum bytes per row.
///
/// The display rect is the whole image (at 0, 0), and the color space is the first of the
/// constraints' color spaces (if any).
///
/// As in `minimum_row_bytes`, an unset `constraints.pixel_format_modifier` is treated as LINEAR.
pub fn constraints_to_image_format(
    constraints: &ImageFormatConstraints,
    width: u32,
    height: u32,
) -> Result<ConstrainedImageFormat> {
    if constraints
        .min_size
        .is_some_and(|min_size| width < min_size.width || height < min_size.height)
        || constraints
            .max_size
            .is_some_and(|max_size| width > max_size.width || height > max_size.height)
    {
        return Err(Error::NotPermittedByConstraints);
    }
    if let Some(size_alignment) = constraints.size_alignment {
        // A zero alignment can't be satisfied.
        if width.checked_rem(size_alignment.width) != Some(0)
            || height.checked_rem(size_alignment.height) != Some(0)
        {
            return Err(Error::NotPermittedByConstraints);
        }
    }
    let bytes_per_row = minimum_row_bytes(constraints, width)?;
    // A width of 0 can have a minimum bytes per row of 0, but isn't a valid image.
    if bytes_per_row == 0 {
        return Err(Error::NotPermittedByConstraints);
    }
    let pixel_format = pixel_format_of_constraints(constraints)?;
    Ok(ConstrainedImageFormat {
        pixel_format: pixel_format.pixel_format,
        pixel_format_modifier: pixel_format.pixel_format_modifier,
        color_space: constraints.first_color_space,
        size: Size { width, height },
        bytes_per_row,
        // The caller can adjust the display rect if needed, but 0, 0 is by far the most common.
        display_rect: Rect { x: 0, y: 0, width, height },
    })
}
