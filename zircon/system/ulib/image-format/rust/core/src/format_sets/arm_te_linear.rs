// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Linear formats followed by an ARM transaction elimination (TE) buffer.

use super::linear::{
    LinearFormats, is_linear_capable, linear_minimum_row_bytes, linear_size,
    validated_bytes_per_row,
};
use super::{FormatSet, arm_transaction_elimination as te, size};
use crate::checked::{OrOverflow, round_up_u64};
use crate::error::{Error, Result};
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, pixel_format_modifier,
};

pub(crate) struct ArmTeLinearFormats;

impl FormatSet for ArmTeLinearFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        pixel_format.pixel_format_modifier == pixel_format_modifier::ARM_LINEAR_TE
            && is_linear_capable(pixel_format.pixel_format)
    }

    fn image_size(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
    ) -> Result<u64> {
        let size = size(image_format)?;
        let bytes_per_row = validated_bytes_per_row(image_format, pixel_format)?;
        let linear_size =
            linear_size(size.height, bytes_per_row, pixel_format.pixel_format).or_overflow()?;
        // Plane 0's linear byte size (and therefore plane 3's byte offset) follows `bytes_per_row`,
        // while the TE CRC table itself is sized from logical `size.width` and `size.height`; see
        // `arm_transaction_elimination`.
        let te_size = te::buffer_size(linear_size, size.width, size.height).or_overflow()?;
        linear_size.checked_add(te_size).or_overflow()
    }

    fn plane_byte_offset(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u64> {
        if plane < te::PLANE {
            return LinearFormats.plane_byte_offset(image_format, pixel_format, plane);
        }
        if plane == te::PLANE {
            let size = size(image_format)?;
            let bytes_per_row = validated_bytes_per_row(image_format, pixel_format)?;
            let linear_size =
                linear_size(size.height, bytes_per_row, pixel_format.pixel_format).or_overflow()?;
            return round_up_u64(linear_size, te::ALIGNMENT.into()).or_overflow();
        }
        Err(Error::InvalidPlane(plane))
    }

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32> {
        if plane < te::PLANE {
            return LinearFormats.plane_row_bytes(image_format, pixel_format, plane);
        }
        if plane == te::PLANE {
            // Validate `size` and `bytes_per_row` consistently with all other layout queries, even
            // though plane 3's CRC row stride depends only on logical `size.width`.
            let size = size(image_format)?;
            let _ = validated_bytes_per_row(image_format, pixel_format)?;
            return te::row_size(size.width).or_overflow();
        }
        Err(Error::InvalidPlane(plane))
    }

    fn is_non_tiled_single_plane(&self, _pixel_format: &PixelFormatAndModifier) -> bool {
        // The TE plane is a plane other than plane 0, so the plane count is always at least 2.
        false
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
