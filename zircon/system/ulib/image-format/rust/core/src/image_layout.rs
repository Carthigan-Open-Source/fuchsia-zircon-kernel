// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Memory layout and display dimensions of images.

use crate::error::{Error, Result};
use crate::format_sets::{self, pixel_format_of_image_format};
use crate::types::{ImageFormat, Rect, Size};

/// Returns the size in bytes of the image, including all planes.
///
/// Requires `image_format.size` and `image_format.bytes_per_row` to be set, and returns
/// [`Error::BytesPerRowTooSmall`] if `bytes_per_row` is smaller than the format's minimum row bytes
/// for `size.width`.
///
/// This would be height * bytes_per_row, if it weren't for formats like NV12 where it isn't.
pub fn image_size(image_format: &ImageFormat) -> Result<u64> {
    let pixel_format = pixel_format_of_image_format(image_format)?;
    let format_set = format_sets::find(&pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
    format_set.image_size(image_format, &pixel_format)
}

/// Returns the byte offset of the start of `plane` from the start of the image.
///
/// Auxiliary planes such as a transaction elimination buffer or a color control surface are plane
/// 3. Planes whose offset depends on prior plane sizes require `image_format.size` and
/// `image_format.bytes_per_row` to be set, and return [`Error::BytesPerRowTooSmall`] if
/// `bytes_per_row` is smaller than the format's minimum row bytes for `size.width`.
pub fn plane_byte_offset(image_format: &ImageFormat, plane: u32) -> Result<u64> {
    let pixel_format = pixel_format_of_image_format(image_format)?;
    let format_set = format_sets::find(&pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
    format_set.plane_byte_offset(image_format, &pixel_format, plane)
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
    let pixel_format = pixel_format_of_image_format(image_format)?;
    let format_set = format_sets::find(&pixel_format).ok_or(Error::UnsupportedPixelFormat)?;
    format_set.plane_row_bytes(image_format, &pixel_format, plane)
}

/// Returns the effective display rectangle for `image_format`, using `display_rect` if present,
/// else `(0, 0, valid_size.width, valid_size.height)` if `valid_size` is present, else
/// `(0, 0, size.width, size.height)` if `size` is present, else `(0, 0, 0, 0)`.
pub fn display_rect(image_format: &ImageFormat) -> Rect {
    if let Some(rect) = image_format.display_rect {
        return rect;
    }
    if let Some(valid_size) = image_format.valid_size {
        return Rect { x: 0, y: 0, width: valid_size.width, height: valid_size.height };
    }
    if let Some(size) = image_format.size {
        return Rect { x: 0, y: 0, width: size.width, height: size.height };
    }
    Rect { x: 0, y: 0, width: 0, height: 0 }
}

/// Returns the effective display size for `image_format`, using `(display_rect.width,
/// display_rect.height)` if `display_rect` is present, else `valid_size` if present, else `size` if
/// present, else `(0, 0)`.
///
/// Note: `display_size` does not check `display_rect.x == 0 && display_rect.y == 0`. Callers that
/// do not support non-zero display origins should check `display_rect` or call [`display_rect`].
pub fn display_size(image_format: &ImageFormat) -> Size {
    let rect = display_rect(image_format);
    Size { width: rect.width, height: rect.height }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_rect_and_size_fallback() {
        let mut format = ImageFormat::default();

        // 1. Empty fallback: neither `display_rect`, `valid_size`, nor `size` set -> (0, 0, 0, 0).
        assert_eq!(display_rect(&format), Rect { x: 0, y: 0, width: 0, height: 0 });
        assert_eq!(display_size(&format), Size { width: 0, height: 0 });

        // 2. `size` fallback when `valid_size` and `display_rect` are unset.
        format.size = Some(Size { width: 1920, height: 1088 });
        assert_eq!(display_rect(&format), Rect { x: 0, y: 0, width: 1920, height: 1088 });
        assert_eq!(display_size(&format), Size { width: 1920, height: 1088 });

        // 3. `valid_size` takes precedence over `size` (and works when `size` is unset).
        format.valid_size = Some(Size { width: 1912, height: 1084 });
        assert_eq!(display_rect(&format), Rect { x: 0, y: 0, width: 1912, height: 1084 });
        assert_eq!(display_size(&format), Size { width: 1912, height: 1084 });

        format.size = None;
        assert_eq!(display_rect(&format), Rect { x: 0, y: 0, width: 1912, height: 1084 });
        assert_eq!(display_size(&format), Size { width: 1912, height: 1084 });

        // 4. `display_rect` (including non-zero `x`/`y`) takes precedence over `valid_size` and
        //    `size` (and works when `valid_size` and `size` are unset).
        format.size = Some(Size { width: 1920, height: 1088 });
        format.display_rect = Some(Rect { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_rect(&format), Rect { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_size(&format), Size { width: 1900, height: 1080 });

        format.valid_size = None;
        format.size = None;
        assert_eq!(display_rect(&format), Rect { x: 4, y: 8, width: 1900, height: 1080 });
        assert_eq!(display_size(&format), Size { width: 1900, height: 1080 });
    }
}
