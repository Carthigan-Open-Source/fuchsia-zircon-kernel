// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! PowerVR Frame Buffer Compression and Decompression (FBCDC / PVRIC) V14 formats.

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

pub(crate) struct PvricFormats;

const TILES_PLANE: u32 = 0;
const HEADER_PLANE: u32 = 3;
// Each PVRIC tile represents 256 bytes of uncompressed pixel data, with a 1-byte header per tile
// in the header section aligned to 256 bytes.
const TILE_BYTE_SIZE: u64 = 256;
const HEADER_ALIGNMENT: u64 = 256;

/// The dimensions of a tile.
#[derive(Clone, Copy)]
struct Tiling {
    tile_rows: u32,
    bytes_per_row_per_tile: u32,
}

// 8x8 at 32-bpp, 16x8 at 16-bpp.
const TILING_8X8: Tiling = Tiling { tile_rows: 8, bytes_per_row_per_tile: 32 };
// 16x4 at 32-bpp, 32x4 at 16-bpp.
const TILING_16X4: Tiling = Tiling { tile_rows: 4, bytes_per_row_per_tile: 64 };

fn tiling(pixel_format: &PixelFormatAndModifier) -> Tiling {
    match pixel_format.pixel_format_modifier {
        pixel_format_modifier::PVR_FBCDC_8X8_V14 => TILING_8X8,
        pixel_format_modifier::PVR_FBCDC_16X4_V14 => TILING_16X4,
        // Not reachable for supported formats.
        _ => TILING_8X8,
    }
}

/// The size of the image in tiles.
#[derive(Clone, Copy)]
struct SizeInTiles {
    width: u32,
    height: u32,
}

fn size_in_tiles(
    image_format: &ImageFormat,
    pixel_format: &PixelFormatAndModifier,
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
    let width = round_up_u32(bytes_per_row, tiling.bytes_per_row_per_tile)
        .map(|v| v / tiling.bytes_per_row_per_tile);
    let height = round_up_u32(size.height, tiling.tile_rows).map(|v| v / tiling.tile_rows);
    Ok(width.zip(height).map(|(width, height)| SizeInTiles { width, height }))
}

fn header_size(size_in_tiles: SizeInTiles) -> Option<u64> {
    let num_tiles = u64::from(size_in_tiles.width) * u64::from(size_in_tiles.height);
    round_up_u64(num_tiles, HEADER_ALIGNMENT)
}

fn data_size(size_in_tiles: SizeInTiles) -> Option<u64> {
    let num_tiles = u64::from(size_in_tiles.width) * u64::from(size_in_tiles.height);
    num_tiles.checked_mul(TILE_BYTE_SIZE)
}

impl FormatSet for PvricFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        if !is_8888_rgb(pixel_format.pixel_format)
            && !matches!(
                pixel_format.pixel_format,
                pixel_format::A2R10G10B10 | pixel_format::A2B10G10R10 | pixel_format::R5G6B5
            )
        {
            return false;
        }
        matches!(
            pixel_format.pixel_format_modifier,
            pixel_format_modifier::PVR_FBCDC_8X8_V14 | pixel_format_modifier::PVR_FBCDC_16X4_V14
        )
    }

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64> {
        let tiles = size_in_tiles(image_format, pixel_format)?.or_overflow()?;
        let header = header_size(tiles).or_overflow()?;
        let data = data_size(tiles).or_overflow()?;
        header.checked_add(data).or_overflow()
    }

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64> {
        if plane == TILES_PLANE {
            let tiles = size_in_tiles(image_format, pixel_format)?.or_overflow()?;
            return header_size(tiles).or_overflow();
        }
        if plane == HEADER_PLANE {
            return Ok(0);
        }
        Err(Error::InvalidPlane(plane))
    }

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32> {
        if plane == TILES_PLANE {
            let tiles = size_in_tiles(image_format, pixel_format)?.or_overflow()?;
            return tiles
                .width
                .checked_mul(tiling(pixel_format).bytes_per_row_per_tile)
                .or_overflow();
        }
        if plane == HEADER_PLANE {
            let tiles = size_in_tiles(image_format, pixel_format)?.or_overflow()?;
            return Ok(tiles.width);
        }
        Err(Error::InvalidPlane(plane))
    }

    fn is_non_tiled_single_plane(&self, _pixel_format: &PixelFormatAndModifier) -> bool {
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
