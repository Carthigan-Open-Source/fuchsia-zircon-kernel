// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! ARM frame buffer compression (AFBC) formats, optionally with a transaction elimination (TE)
//! buffer.

use super::{
    FormatSet, align_and_check_width, apply_row_bytes_constraints,
    arm_transaction_elimination as te, bytes_per_row, is_8888_rgb, size,
};
use crate::checked::{OrOverflow, round_up_u32, round_up_u64};
use crate::error::{Error, Result};
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, pixel_format_modifier,
};

pub(crate) struct AfbcFormats;

const BYTES_PER_PIXEL: u32 = 4;

/// The AFBC superblock size, and the alignment of the image size in pixels.
struct BlockLayout {
    block_width: u32,
    block_height: u32,
    width_alignment: u32,
    height_alignment: u32,
    tiled_header: bool,
}

fn block_layout(pixel_format: &PixelFormatAndModifier) -> Option<BlockLayout> {
    // For <=32-bpp formats (all formats supported by `AfbcFormats`), `ARM_TILED_HEADER_BIT` groups
    // 8x8 blocks into each header tile.
    const TILED_HEADER_WIDTH_IN_BLOCKS: u32 = 8;
    const TILED_HEADER_HEIGHT_IN_BLOCKS: u32 = 8;

    let raw = pixel_format.pixel_format_modifier;
    let tiled_header = raw & pixel_format_modifier::ARM_TILED_HEADER_BIT != 0;
    let (block_width, block_height) = match raw & !pixel_format_modifier::ARM_AFBC_MASK {
        pixel_format_modifier::ARM_AFBC_16X16 => (16, 16),
        pixel_format_modifier::ARM_AFBC_32X8 => (32, 8),
        _ => return None,
    };
    let (width_alignment, height_alignment) = if tiled_header {
        (block_width * TILED_HEADER_WIDTH_IN_BLOCKS, block_height * TILED_HEADER_HEIGHT_IN_BLOCKS)
    } else {
        (block_width, block_height)
    };
    Some(BlockLayout { block_width, block_height, width_alignment, height_alignment, tiled_header })
}

fn has_te(pixel_format: &PixelFormatAndModifier) -> bool {
    pixel_format.pixel_format_modifier & pixel_format_modifier::ARM_TE_BIT != 0
}

// Computed AFBC layout follows `bytes_per_row` (matching `IntelTiledFormats` and `PvricFormats`
// when `bytes_per_row` is populated by `constraints_to_image_format()` or sysmem), rounding any
// unaligned `bytes_per_row` at or above the minimum for `size.width` up to
// `width_alignment * BYTES_PER_PIXEL`. Hardware without a compressed row-stride register, such as
// the Amlogic VIU OSD, would not match a padded `bytes_per_row`, and nothing enforces no padding
// today. Sysmem is the place to enforce no stride padding, if it is ever modeled.
fn aligned_row_bytes(image_format: &ImageFormat, layout: &BlockLayout) -> Result<u32> {
    let size = size(image_format)?;
    let bytes_per_row = bytes_per_row(image_format)?;
    let min_bytes_per_row = round_up_u32(size.width, layout.width_alignment)
        .and_then(|v| v.checked_mul(BYTES_PER_PIXEL))
        .or_overflow()?;
    if bytes_per_row < min_bytes_per_row {
        return Err(Error::BytesPerRowTooSmall);
    }
    let row_bytes_divisor = layout.width_alignment * BYTES_PER_PIXEL;
    round_up_u32(bytes_per_row, row_bytes_divisor).or_overflow()
}

// Returns the horizontal pixel span implied by `aligned_row_bytes()`, including
// `layout.width_alignment` (so 32x8 with `ARM_TILED_HEADER_BIT` aligns width to 256 pixels) and any
// `bytes_per_row` padding, for computing plane 0's `non_te_size()` (and therefore plane 3's byte
// offset when TE is present). Plane 3's own CRC row stride and size depend only on logical
// `size.width` and `size.height`; see `arm_transaction_elimination`.
fn aligned_width(image_format: &ImageFormat, layout: &BlockLayout) -> Result<u32> {
    Ok(aligned_row_bytes(image_format, layout)? / BYTES_PER_PIXEL)
}

/// Returns the size of the AFBC image data, not including any TE buffer.
fn non_te_size(image_format: &ImageFormat, pixel_format: &PixelFormatAndModifier) -> Result<u64> {
    // See
    // https://android.googlesource.com/device/linaro/hikey/+/android-o-preview-3/gralloc960/alloc_device.cpp
    const BODY_ALIGNMENT: u64 = 1024;
    const TILED_BODY_ALIGNMENT: u64 = 4096;
    const BYTES_PER_BLOCK_HEADER: u64 = 16;

    let Some(layout) = block_layout(pixel_format) else {
        return Ok(0);
    };
    let body_alignment = if layout.tiled_header { TILED_BODY_ALIGNMENT } else { BODY_ALIGNMENT };
    let size = size(image_format)?;
    let aligned_width = u64::from(aligned_width(image_format, &layout)?);
    let aligned_height =
        round_up_u64(size.height.into(), layout.height_alignment.into()).or_overflow()?;
    let block_width = u64::from(layout.block_width);
    let block_height = u64::from(layout.block_height);
    // Evaluated left to right as ((aligned_width / block_width) * aligned_height) / block_height, to
    // match the legacy C++ implementation.
    let block_count =
        (aligned_width / block_width).checked_mul(aligned_height).or_overflow()? / block_height;
    let body_size = block_count
        .checked_mul(block_width)
        .and_then(|v| v.checked_mul(block_height))
        .and_then(|v| v.checked_mul(BYTES_PER_PIXEL.into()))
        .or_overflow()?;
    let header_size = round_up_u64(
        block_count.checked_mul(BYTES_PER_BLOCK_HEADER).or_overflow()?,
        body_alignment,
    )
    .or_overflow()?;
    body_size.checked_add(header_size).or_overflow()
}

impl FormatSet for AfbcFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        is_8888_rgb(pixel_format.pixel_format) && block_layout(pixel_format).is_some()
    }

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64> {
        let size = non_te_size(image_format, pixel_format)?;
        if !has_te(pixel_format) {
            return Ok(size);
        }
        // Plane 0's size `size` (and therefore plane 3's byte offset) follows `aligned_width()` /
        // `bytes_per_row`, while the TE CRC table itself is sized from logical `size.width` and
        // `size.height`; see `arm_transaction_elimination`.
        let image_size = super::size(image_format)?;
        let te_size = te::buffer_size(size, image_size.width, image_size.height).or_overflow()?;
        size.checked_add(te_size).or_overflow()
    }

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64> {
        match plane {
            0 => Ok(0),
            te::PLANE if has_te(pixel_format) => {
                let size = non_te_size(image_format, pixel_format)?;
                round_up_u64(size, te::ALIGNMENT.into()).or_overflow()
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
        let layout = block_layout(pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
        match plane {
            0 => aligned_row_bytes(image_format, &layout),
            te::PLANE if has_te(pixel_format) => {
                // Validate `size` and `bytes_per_row` consistently with all other layout queries,
                // even though plane 3's CRC row stride depends only on logical `size.width`.
                let _ = aligned_row_bytes(image_format, &layout)?;
                let image_size = super::size(image_format)?;
                te::row_size(image_size.width).or_overflow()
            }
            _ => Err(Error::InvalidPlane(plane)),
        }
    }

    fn is_non_tiled_single_plane(&self, _pixel_format: &PixelFormatAndModifier) -> bool {
        // Only tiled formats are supported by this format set.
        false
    }

    fn row_bytes_min_divisor(&self, pixel_format: &PixelFormatAndModifier) -> u32 {
        let layout = block_layout(pixel_format).expect("supported AFBC format");
        layout.width_alignment * BYTES_PER_PIXEL
    }

    fn minimum_row_bytes(
        &self,
        constraints: &ImageFormatConstraints,
        pixel_format: &PixelFormatAndModifier,
        width: u32,
    ) -> Result<u32> {
        let width = align_and_check_width(constraints, width)?;
        let layout = block_layout(pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
        // The image is laid out in whole blocks, and with a tiled header the width is aligned
        // further to a whole number of header tiles.
        let width_in_bytes = round_up_u32(width, layout.width_alignment)
            .and_then(|v| v.checked_mul(BYTES_PER_PIXEL))
            .or_overflow()?;
        apply_row_bytes_constraints(
            constraints,
            width_in_bytes,
            self.row_bytes_min_divisor(pixel_format),
        )
    }
}
