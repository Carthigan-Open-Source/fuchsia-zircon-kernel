// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Plain types for the inputs and outputs of this crate.
//!
//! These mirror the subset of the fuchsia.images2 and fuchsia.sysmem2 FIDL types that image-format
//! uses, so that this crate doesn't depend on FIDL bindings (and can be `no_std`). Enums are
//! represented by their underlying values; see the `pixel_format`, `color_space`, and
//! `pixel_format_modifier` modules for the values. The `image_format` crate provides the same API
//! in terms of the FIDL binding types.

/// Underlying values of `fuchsia.images2/PixelFormat`.
pub mod pixel_format {
    pub const INVALID: u32 = 0;
    pub const R8G8B8A8: u32 = 1;
    pub const R8G8B8X8: u32 = 119;
    pub const B8G8R8A8: u32 = 101;
    pub const B8G8R8X8: u32 = 120;
    pub const I420: u32 = 102;
    pub const M420: u32 = 103;
    pub const NV12: u32 = 104;
    pub const YUY2: u32 = 105;
    pub const MJPEG: u32 = 106;
    pub const YV12: u32 = 107;
    pub const B8G8R8: u32 = 108;
    pub const R5G6B5: u32 = 109;
    pub const R3G3B2: u32 = 110;
    pub const R2G2B2X2: u32 = 111;
    pub const L8: u32 = 112;
    pub const R8: u32 = 113;
    pub const R8G8: u32 = 114;
    pub const A2R10G10B10: u32 = 115;
    pub const A2B10G10R10: u32 = 116;
    pub const P010: u32 = 117;
    pub const R8G8B8: u32 = 118;
    pub const R16: u32 = 121;
    pub const DO_NOT_CARE: u32 = 0xFFFFFFFE;
}

/// Underlying values of `fuchsia.images2/ColorSpace`.
pub mod color_space {
    pub const INVALID: u32 = 0;
    pub const SRGB: u32 = 1;
    pub const REC601_NTSC: u32 = 2;
    pub const REC601_NTSC_FULL_RANGE: u32 = 3;
    pub const REC601_PAL: u32 = 4;
    pub const REC601_PAL_FULL_RANGE: u32 = 5;
    pub const REC709: u32 = 6;
    pub const REC2020: u32 = 7;
    pub const REC2100: u32 = 8;
    pub const PASSTHROUGH: u32 = 9;
    pub const DO_NOT_CARE: u32 = 0xFFFFFFFE;
}

/// Underlying values of `fuchsia.images2/PixelFormatModifier`, and the modifier bits from
/// `fuchsia.images2`.
///
/// Modifiers are bit fields, and many valid combinations of bits don't have a named value.
pub mod pixel_format_modifier {
    pub const LINEAR: u64 = 0x0000000000000000;

    pub const INTEL_I915_X_TILED: u64 = 0x0100000000000001;
    pub const INTEL_I915_Y_TILED: u64 = 0x0100000000000002;
    pub const INTEL_I915_YF_TILED: u64 = 0x0100000000000003;
    pub const INTEL_I915_Y_TILED_CCS: u64 = 0x0100000001000002;
    pub const INTEL_I915_YF_TILED_CCS: u64 = 0x0100000001000003;
    pub const INTEL_CCS_BIT: u64 = 0x1000000;

    pub const ARM_AFBC_16X16: u64 = 0x0800000000000001;
    pub const ARM_AFBC_32X8: u64 = 0x0800000000000002;
    pub const ARM_LINEAR_TE: u64 = 0x0800000000001000;
    pub const ARM_YUV_BIT: u64 = 0x10;
    pub const ARM_SPLIT_BLOCK_BIT: u64 = 0x20;
    pub const ARM_SPARSE_BIT: u64 = 0x40;
    pub const ARM_BCH_BIT: u64 = 0x800;
    pub const ARM_TE_BIT: u64 = 0x1000;
    pub const ARM_TILED_HEADER_BIT: u64 = 0x2000;
    /// The ARM vendor code with no other bits set.
    pub const VENDOR_ARM: u64 = 0x0800000000000000;

    pub const GOOGLE_GOLDFISH_OPTIMAL: u64 = 0x6700000000000001;

    pub const PVR_FBCDC_8X8_V14: u64 = 0x9200000000000022;
    pub const PVR_FBCDC_16X4_V14: u64 = 0x9200000000000027;
    pub const VENDOR_PVR: u64 = 0x9200000000000000;

    /// The AFBC option bits, which can be combined with the AFBC block size modifiers.
    pub(crate) const ARM_AFBC_MASK: u64 = ARM_TE_BIT
        | ARM_SPLIT_BLOCK_BIT
        | ARM_SPARSE_BIT
        | ARM_YUV_BIT
        | ARM_BCH_BIT
        | ARM_TILED_HEADER_BIT;
}

/// Values of the ZBI pixel format (`zbi_pixel_format_t` in `<lib/zbi-format/graphics.h>`).
pub mod zbi_pixel_format {
    pub const NONE: u32 = 0x00000000;
    pub const RGB_565: u32 = 0x00020001;
    pub const RGB_332: u32 = 0x00010002;
    pub const RGB_2220: u32 = 0x00010003;
    pub const ARGB_8888: u32 = 0x00040004;
    pub const RGB_X888: u32 = 0x00040005;
    pub const MONO_8: u32 = 0x00010007;
    pub const NV12: u32 = 0x00010008;
    pub const I420: u32 = 0x00010009;
    pub const RGB_888: u32 = 0x00030009;
    pub const ABGR_8888: u32 = 0x0004000a;
    pub const BGR_888_X: u32 = 0x0004000b;
    pub const ARGB_2_10_10_10: u32 = 0x0004000c;
    pub const ABGR_2_10_10_10: u32 = 0x0004000d;
}

/// A pixel format and modifier (`fuchsia.sysmem2/PixelFormatAndModifier`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelFormatAndModifier {
    pub pixel_format: u32,
    pub pixel_format_modifier: u64,
}

/// `fuchsia.math/SizeU`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// `fuchsia.math/RectU`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The fields of `fuchsia.images2/ImageFormat` used by image-format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ImageFormat {
    pub pixel_format: Option<u32>,
    pub pixel_format_modifier: Option<u64>,
    pub size: Option<Size>,
    pub bytes_per_row: Option<u32>,
    pub display_rect: Option<Rect>,
    pub valid_size: Option<Size>,
}

/// The fields of `fuchsia.sysmem2/ImageFormatConstraints` used by image-format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ImageFormatConstraints {
    pub pixel_format: Option<u32>,
    pub pixel_format_modifier: Option<u64>,
    pub min_size: Option<Size>,
    pub max_size: Option<Size>,
    pub size_alignment: Option<Size>,
    pub min_bytes_per_row: Option<u32>,
    pub max_bytes_per_row: Option<u32>,
    pub bytes_per_row_divisor: Option<u32>,
    /// The first entry of `color_spaces`, if any.
    pub first_color_space: Option<u32>,
}

/// An image format produced from constraints by `constraints_to_image_format()`. This corresponds
/// to a `fuchsia.images2/ImageFormat` with these fields set (other than `color_space` when it's
/// `None`), and the other fields unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConstrainedImageFormat {
    pub pixel_format: u32,
    pub pixel_format_modifier: u64,
    pub color_space: Option<u32>,
    pub size: Size,
    pub bytes_per_row: u32,
    pub display_rect: Rect,
}
