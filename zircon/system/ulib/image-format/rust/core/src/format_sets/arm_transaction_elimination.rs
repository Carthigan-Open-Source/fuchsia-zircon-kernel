// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! ARM Mali transaction elimination (TE) plane 3 layout, used by the AFBC and ARM linear TE
//! formats.
//!
//! Fuchsia's `ARM_TE_BIT` (on AFBC) and `ARM_LINEAR_TE` modifiers are Fuchsia/sysmem conventions
//! for appending the ARM Mali GPU's per-surface Transaction Elimination CRC signature buffer at the
//! end of the shared VMO (reported as plane 3) so CRC state persists across processes. TE is a Mali
//! render-output feature independent of the AFBC bitstream format.
//!
//! Plane 3 memory layout:
//!   1. Starts at `round_up(start, 64)` ([`ALIGNMENT`]), matching Mali's 64-byte CRC base-address
//!      alignment after the non-TE image data of size `start`.
//!   2. Begins with a 64-byte cache-line-aligned software "CRC valid" flag header placed ahead of
//!      the hardware CRC base address by the Mali Vulkan ICD so CPU/GPU updates to the valid flag
//!      do not share a cache line with hardware-written CRC entries.
//!   3. Followed by a 2D array of 64-bit (8-byte) CRC signatures, one per 16x16 pixel render tile.
//!      Mali v12+ GPUs prefetch CRC entries in 64x64 pixel (4x4 tile) chunks (earlier Bifrost and
//!      Valhall GPUs use 32x32 chunks, so rounding up to 64x64 satisfies all generations):
//!        - Horizontally, each 64-pixel chunk spans 4 tiles (4 * 8 = 32 bytes per CRC row), and
//!          each CRC row stride is rounded up to a 64-byte cache line:
//!          `round_up(ceil(width / 64) * 32, 64)` (`64 * ceil(width / 128)` bytes).
//!        - Vertically, each 64-pixel chunk spans 4 tile rows, giving `4 * ceil(height / 64)` CRC
//!          rows after the 64-byte header.
//!
//! Why `width` and `height` are logical `ImageFormat.size` dimensions (not `bytes_per_row`):
//!   In Mali's Multi-Frame Buffer Descriptor and Depth/CRC Buffer Descriptor, rendered 16x16 tile
//!   coordinates and `crc_row_stride` are configured from the logical framebuffer extent
//!   (`size.width`, `size.height`) independently of plane 0's `color_row_stride` or
//!   `afbc_line_stride`, and the Mali Vulkan ICD always sizes and strides plane 3 from `size.width`
//!   and `size.height` (ignoring plane 3 `bytes_per_row` while requiring plane 3's byte offset to
//!   be `round_up(plane0_size, 64)`). Plane 0's size `start` (and therefore plane 3's byte offset)
//!   still follows `ImageFormat.bytes_per_row` (and AFBC `width_alignment`).

use crate::checked::{round_up_u32, round_up_u64};

/// The TE buffer starts at this alignment, and each TE row is a multiple of this size.
pub(super) const ALIGNMENT: u32 = 64;

/// The TE buffer is always reported as plane 3.
pub(super) const PLANE: u32 = 3;

/// Returns the size in bytes of one row of the TE CRC table for a logical image `width` pixels
/// wide.
pub(super) fn row_size(width: u32) -> Option<u32> {
    const TILE_SIZE: u32 = 64;
    const BYTES_PER_TILE_PER_ROW: u32 = 32;
    let width_in_tiles = round_up_u32(width, TILE_SIZE)? / TILE_SIZE;
    round_up_u32(width_in_tiles.checked_mul(BYTES_PER_TILE_PER_ROW)?, ALIGNMENT)
}

/// Returns the number of bytes from `start` (the end of the image data) to the end of the TE
/// buffer for a logical `width` x `height` image, including the padding needed to align the start
/// of the TE buffer.
pub(super) fn buffer_size(start: u64, width: u32, height: u32) -> Option<u64> {
    const TILE_SIZE: u32 = 64;
    const HEADER_SIZE: u64 = ALIGNMENT as u64;
    let mut end = round_up_u64(start, ALIGNMENT.into())?;
    end = end.checked_add(HEADER_SIZE)?;
    let height_in_tiles = round_up_u32(height, TILE_SIZE)? / TILE_SIZE;
    let crc_table_size =
        u64::from(row_size(width)?).checked_mul(4)?.checked_mul(height_in_tiles.into())?;
    end = end.checked_add(crc_table_size)?;
    Some(end - start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(row_size(100), Some(64));
        assert_eq!(row_size(1280), Some(640));
        assert_eq!(row_size(u32::MAX), None);
        // 1280x800: 52 rows of 640 bytes plus the 64 byte header.
        assert_eq!(buffer_size(1280 * 800 * 4, 1280, 800), Some(33344));
        assert_eq!(buffer_size(u64::MAX, 64, 64), None);
    }
}
