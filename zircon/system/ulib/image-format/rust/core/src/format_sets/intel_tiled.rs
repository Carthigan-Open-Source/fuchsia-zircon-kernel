// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Intel X, Y, and Yf tiled formats, optionally with a color control surface (CCS).
//!
//! See
//! https://01.org/sites/default/files/documentation/intel-gfx-prm-osrc-skl-vol05-memory_views.pdf

use super::{
    FormatSet, align_and_check_width, apply_row_bytes_constraints, bytes_per_row, is_8888_rgb, size,
};
use crate::checked::{OrOverflow, round_up_u32, round_up_u64};
use crate::error::{Error, Result};
use crate::pixel_format::stride_bytes_per_width_pixel_for;
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, pixel_format,
    pixel_format_modifier,
};

pub(crate) struct IntelTiledFormats;

const TILE_BYTE_SIZE: u32 = 4096;

/// Auxiliary buffers use fixed plane index 3 across `image-format` (matching
/// `arm_transaction_elimination::PLANE`) so callers do not depend on the number of color planes.
/// Must remain 3 for ABI compatibility with callers (e.g. Magma).
const CCS_PLANE: u32 = 3;

/// See https://01.org/sites/default/files/documentation/intel-gfx-prm-osrc-kbl-vol12-display.pdf
/// for a description of the color control surface. The CCS is always Y-tiled. A CCS cache-line (64
/// bytes, so 2 fit horizontally in a tile) represents 16 horizontal cache line pairs (so 16 tiles)
/// and 16 pixels tall.
const CCS_TILE_WIDTH_RATIO: u32 = 2 * 16;
const CCS_TILE_HEIGHT_RATIO: u32 = 16;

/// The dimensions of a tile.
#[derive(Clone, Copy)]
struct Tiling {
    tile_rows: u32,
    bytes_per_row_per_tile: u32,
}

const X_TILING: Tiling = Tiling { tile_rows: 8, bytes_per_row_per_tile: 512 };
const Y_TILING: Tiling = Tiling { tile_rows: 32, bytes_per_row_per_tile: 128 };
const YF_TILING: Tiling = Tiling { tile_rows: 32, bytes_per_row_per_tile: 128 };

/// Returns the base tiling (without any aux buffers) for a supported pixel format and modifier.
fn tiling(pixel_format: &PixelFormatAndModifier) -> Tiling {
    match pixel_format.pixel_format_modifier & !pixel_format_modifier::INTEL_CCS_BIT {
        pixel_format_modifier::INTEL_I915_X_TILED => X_TILING,
        pixel_format_modifier::INTEL_I915_Y_TILED => Y_TILING,
        pixel_format_modifier::INTEL_I915_YF_TILED => YF_TILING,
        // Not reachable for supported formats.
        _ => X_TILING,
    }
}

fn has_ccs(pixel_format: &PixelFormatAndModifier) -> bool {
    pixel_format.pixel_format_modifier & pixel_format_modifier::INTEL_CCS_BIT != 0
}

/// Returns the number of image data planes, not including aux planes.
fn num_planes(pixel_format: u32) -> u32 {
    if pixel_format == pixel_format::NV12 { 2 } else { 1 }
}

/// The size of one image data plane in tiles. `None` if the size overflows.
#[derive(Clone, Copy)]
struct SizeInTiles {
    width: u32,
    height: u32,
}

impl SizeInTiles {
    /// Returns the size of the plane in bytes. The product is 32 bits, to match the legacy C++
    /// implementation.
    fn byte_size(&self) -> Option<u32> {
        self.width.checked_mul(self.height)?.checked_mul(TILE_BYTE_SIZE)
    }
}

/// Returns the size in tiles of an image data (non-aux) plane.
fn size_in_tiles(
    image_format: &ImageFormat,
    pixel_format: &PixelFormatAndModifier,
    plane: u32,
) -> Result<Option<SizeInTiles>> {
    let tiling = tiling(pixel_format);
    let size = size(image_format)?;
    let bytes_per_row = bytes_per_row(image_format)?;
    let stride_bytes_per_width_pixel = stride_bytes_per_width_pixel_for(pixel_format.pixel_format)
        .ok_or(Error::UnsupportedPixelFormat)?;
    let min_bytes_per_row = round_up_u64(
        u64::from(size.width) * u64::from(stride_bytes_per_width_pixel),
        tiling.bytes_per_row_per_tile.into(),
    )
    .and_then(|v| u32::try_from(v).ok())
    .or_overflow()?;
    if bytes_per_row < min_bytes_per_row {
        return Err(Error::BytesPerRowTooSmall);
    }
    let plane_height = if pixel_format.pixel_format == pixel_format::NV12 && plane == 1 {
        // The UV plane is subsampled at 4:2:0, so it has half the height of the Y plane (aligned to
        // 2 before dividing). The UV plane has the same width as the Y plane. From
        // https://github.com/intel/gmmlib/blob/e1f634c5d5a41ac48756b25697ea499605711747/Source/GmmLib/Texture/GmmTextureAlloc.cpp#L1192:
        // "For Tiled Planar surfaces, the planes must be tile-boundary aligned." Meaning that each
        // plane must be separately tile aligned.
        match round_up_u32(size.height, 2) {
            Some(aligned_height) => aligned_height / 2,
            None => return Ok(None),
        }
    } else {
        size.height
    };
    let width = round_up_u32(bytes_per_row, tiling.bytes_per_row_per_tile)
        .map(|v| v / tiling.bytes_per_row_per_tile);
    let height = round_up_u32(plane_height, tiling.tile_rows).map(|v| v / tiling.tile_rows);
    Ok(width.zip(height).map(|(width, height)| SizeInTiles { width, height }))
}

fn ccs_width_in_tiles(main_plane_width_in_tiles: u32) -> Option<u32> {
    Some(round_up_u32(main_plane_width_in_tiles, CCS_TILE_WIDTH_RATIO)? / CCS_TILE_WIDTH_RATIO)
}

fn ccs_size(main_plane_size_in_tiles: SizeInTiles) -> Option<u64> {
    let height_in_ccs_tiles = round_up_u32(main_plane_size_in_tiles.height, CCS_TILE_HEIGHT_RATIO)?
        / CCS_TILE_HEIGHT_RATIO;
    u64::from(ccs_width_in_tiles(main_plane_size_in_tiles.width)?)
        .checked_mul(height_in_ccs_tiles.into())?
        .checked_mul(TILE_BYTE_SIZE.into())
}

/// Returns the total size in bytes of the image data planes before `end_plane`.
fn size_of_planes_before(
    image_format: &ImageFormat,
    pixel_format: &PixelFormatAndModifier,
    end_plane: u32,
) -> Result<u64> {
    let mut size: u64 = 0;
    for plane in 0..end_plane {
        let plane_size = size_in_tiles(image_format, pixel_format, plane)?
            .and_then(|s| s.byte_size())
            .or_overflow()?;
        size = size.checked_add(plane_size.into()).or_overflow()?;
    }
    Ok(size)
}

impl FormatSet for IntelTiledFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        if !is_8888_rgb(pixel_format.pixel_format)
            && pixel_format.pixel_format != pixel_format::NV12
        {
            return false;
        }
        match pixel_format.pixel_format_modifier {
            pixel_format_modifier::INTEL_I915_X_TILED
            | pixel_format_modifier::INTEL_I915_Y_TILED
            | pixel_format_modifier::INTEL_I915_YF_TILED => true,
            // X-tiled CCS isn't supported. Y-tiled and Yf-tiled CCS (Gen9-11 render compression)
            // are only supported for the 8:8:8:8 RGB formats (drm_fourcc.h; Gen9 display and
            // <32-bpp / YUV hardware restrictions), not planar formats such as NV12.
            pixel_format_modifier::INTEL_I915_Y_TILED_CCS
            | pixel_format_modifier::INTEL_I915_YF_TILED_CCS => {
                is_8888_rgb(pixel_format.pixel_format)
            }
            _ => false,
        }
    }

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64> {
        let num_planes = num_planes(pixel_format.pixel_format);
        let mut size = size_of_planes_before(image_format, pixel_format, num_planes)?;
        if has_ccs(pixel_format) {
            // CCS is only supported for single-plane formats, so this covers the only plane.
            let plane_size_in_tiles =
                size_in_tiles(image_format, pixel_format, 0)?.or_overflow()?;
            size = size.checked_add(ccs_size(plane_size_in_tiles).or_overflow()?).or_overflow()?;
        }
        Ok(size)
    }

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64> {
        let num_planes = num_planes(pixel_format.pixel_format);
        let end_plane = if plane < num_planes {
            // The size of all the previous image data planes.
            plane
        } else if plane == CCS_PLANE && has_ccs(pixel_format) {
            // The CCS plane follows all the image data planes.
            num_planes
        } else {
            return Err(Error::InvalidPlane(plane));
        };
        size_of_planes_before(image_format, pixel_format, end_plane)
    }

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32> {
        if plane < num_planes(pixel_format.pixel_format) {
            let size_in_tiles = size_in_tiles(image_format, pixel_format, plane)?.or_overflow()?;
            return size_in_tiles
                .width
                .checked_mul(tiling(pixel_format).bytes_per_row_per_tile)
                .or_overflow();
        }
        if plane == CCS_PLANE && has_ccs(pixel_format) {
            // Only the width matters, so use the first plane.
            let size_in_tiles = size_in_tiles(image_format, pixel_format, 0)?.or_overflow()?;
            // The CCS is always Y-tiled.
            return ccs_width_in_tiles(size_in_tiles.width)
                .and_then(|w| w.checked_mul(Y_TILING.bytes_per_row_per_tile))
                .or_overflow();
        }
        Err(Error::InvalidPlane(plane))
    }

    fn is_non_tiled_single_plane(&self, _pixel_format: &PixelFormatAndModifier) -> bool {
        // Only tiled formats are supported by this format set.
        false
    }

    fn row_bytes_min_divisor(&self, pixel_format: &PixelFormatAndModifier) -> u32 {
        tiling(pixel_format).bytes_per_row_per_tile
    }

    fn minimum_row_bytes(
        &self,
        constraints: &ImageFormatConstraints,
        pixel_format: &PixelFormatAndModifier,
        width: u32,
    ) -> Result<u32> {
        let width = align_and_check_width(constraints, width)?;
        let stride_bytes_per_width_pixel =
            stride_bytes_per_width_pixel_for(pixel_format.pixel_format)
                .ok_or(Error::UnsupportedPixelFormat)?;
        let non_padding_bytes_per_row =
            stride_bytes_per_width_pixel.checked_mul(width).or_overflow()?;
        apply_row_bytes_constraints(
            constraints,
            non_padding_bytes_per_row,
            self.row_bytes_min_divisor(pixel_format),
        )
    }
}
