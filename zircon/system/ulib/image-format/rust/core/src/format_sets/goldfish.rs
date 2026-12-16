// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The goldfish (emulator) optimal layout, which is host-managed and opaque
//! while guest-side image size, plane layout, and minimum row bytes are
//! modeled as linear.

use super::linear::{
    LinearFormats, is_linear_capable, linear_minimum_row_bytes, linear_size,
    validated_bytes_per_row,
};
use super::{FormatSet, size};
use crate::checked::OrOverflow;
use crate::error::Result;
use crate::types::{
    ImageFormat, ImageFormatConstraints, PixelFormatAndModifier, pixel_format_modifier,
};

pub(crate) struct GoldfishFormats;

impl FormatSet for GoldfishFormats {
    fn is_supported(&self, pixel_format: &PixelFormatAndModifier) -> bool {
        // The goldfish-optimal layout is host-managed and opaque, but guest-side image size, plane
        // layout, and minimum row bytes are modeled as linear, so only pixel formats with a linear
        // layout are supported.
        pixel_format.pixel_format_modifier == pixel_format_modifier::GOOGLE_GOLDFISH_OPTIMAL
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
        LinearFormats.plane_byte_offset(image_format, pixel_format, plane)
    }

    fn plane_row_bytes(
        &self,
        image_format: &ImageFormat,
        pixel_format: &PixelFormatAndModifier,
        plane: u32,
    ) -> Result<u32> {
        LinearFormats.plane_row_bytes(image_format, pixel_format, plane)
    }

    fn is_non_tiled_single_plane(&self, _pixel_format: &PixelFormatAndModifier) -> bool {
        // The host-managed layout is opaque and may be tiled. Returning false here causes sysmem
        // to reject `pad_for_block_size` > 1 in either dimension, which is acceptable for now
        // since Goldfish buffer size is host-managed anyway and no guest participant should be
        // demanding `pad_for_block_size` adjustments.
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
        // Although the GOOGLE_GOLDFISH_OPTIMAL layout is host-managed, GoldfishFormats models the
        // guest-side image size and plane layout as linear (requiring ImageFormat.bytes_per_row).
        // Computing minimum row bytes using the linear rules keeps GoldfishFormats internally
        // consistent, enables `constraints_to_image_format`, and lets sysmem validate and size
        // GOOGLE_GOLDFISH_OPTIMAL uniformly alongside all other supported formats.
        linear_minimum_row_bytes(constraints, pixel_format, width)
    }
}
