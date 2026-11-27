// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Computes properties of images in particular pixel formats, such as the image size in bytes,
//! plane offsets, display dimensions, and minimum bytes per row given image format constraints.
//!
//! This is the `no_std`, dependency-free core of the Rust implementation of
//! `//zircon/system/ulib/image-format`. It works on plain types (see `types`) that mirror the
//! fields of the fuchsia.images2 and fuchsia.sysmem2 FIDL types that image-format uses. Rust code
//! should normally use the `image_format` crate (`//zircon/system/ulib/image-format/rust/fidl`),
//! which provides the same API in terms of the FIDL binding types. The C++
//! `<lib/image-format/image_format.h>` API in `//zircon/system/ulib/image-format` is backed by
//! this crate via FFI (`//zircon/system/ulib/image-format/rust/ffi`).

#![cfg_attr(not(test), no_std)]

mod checked;
mod constraints;
mod error;
mod format_sets;
mod image_layout;
mod pixel_format;
pub mod types;

pub use constraints::{constraints_to_image_format, minimum_row_bytes, row_bytes_min_divisor};
pub use error::{Error, Result};
pub use image_layout::{
    display_rect, display_size, image_size, plane_byte_offset, plane_row_bytes,
};
pub use pixel_format::{
    bits_per_pixel, is_compatible_with_protected_memory, is_non_tiled_single_plane, is_supported,
    is_supported_color_space_for_pixel_format, pixel_format_from_zbi, sample_alignment,
    stride_bytes_per_width_pixel, surface_height_min_divisor, surface_width_min_divisor,
};
