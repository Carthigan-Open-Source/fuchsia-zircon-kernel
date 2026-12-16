// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_SYSTEM_ULIB_IMAGE_FORMAT_RUST_FFI_IMAGE_FORMAT_FFI_H_
#define ZIRCON_SYSTEM_ULIB_IMAGE_FORMAT_RUST_FFI_IMAGE_FORMAT_FFI_H_

// C ABI for the Rust image-format implementation (//zircon/system/ulib/image-format/rust/core).
//
// This is an internal interface for the C++ <lib/image-format/image_format.h> implementation in
// //zircon/system/ulib/image-format (and //zircon/system/ulib/image-format/rust-backed). Other
// code should use that C++ API (or the Rust crates directly).
//
// Conventions:
//  * Pixel formats, pixel format modifiers, and color spaces are the underlying values of
//    fuchsia.images2/PixelFormat, fuchsia.images2/PixelFormatModifier, and
//    fuchsia.images2/ColorSpace.
//  * The structs carry the fields of the FIDL tables that image-format uses. Each optional field
//    has a has_* flag; the field's value is ignored when the flag is false.
//  * Non-null struct and output pointers must be properly aligned for their pointee type, input
//    structs must be initialized (for example with `{}` zero-initialization; `bool` fields must be
//    `0` or `1`), and `out` pointers must not alias input pointers.
//  * Functions returning image_format_ffi_status_t write their result to the out parameter only on
//    IMAGE_FORMAT_FFI_OK.
//  * The functions don't panic or abort.
//
// Keep in sync with src/lib.rs (the struct sizes, alignments, and field offsets are checked on
// both sides).

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef int32_t image_format_ffi_status_t;

#define IMAGE_FORMAT_FFI_OK ((image_format_ffi_status_t)0)
// A field needed for the computation isn't set.
#define IMAGE_FORMAT_FFI_ERR_MISSING_FIELD ((image_format_ffi_status_t)1)
// The pixel format and modifier combination isn't supported, or the requested property isn't
// defined for it.
#define IMAGE_FORMAT_FFI_ERR_UNSUPPORTED_PIXEL_FORMAT ((image_format_ffi_status_t)2)
// Arithmetic overflow (including a zero divisor or alignment where rounding up is required).
#define IMAGE_FORMAT_FFI_ERR_OVERFLOW ((image_format_ffi_status_t)3)
// The requested plane doesn't exist.
#define IMAGE_FORMAT_FFI_ERR_INVALID_PLANE ((image_format_ffi_status_t)4)
// The size or bytes per row isn't permitted by the constraints.
#define IMAGE_FORMAT_FFI_ERR_NOT_PERMITTED_BY_CONSTRAINTS ((image_format_ffi_status_t)5)
// The ZBI pixel format doesn't correspond to a fuchsia.images2/PixelFormat.
#define IMAGE_FORMAT_FFI_ERR_UNKNOWN_ZBI_PIXEL_FORMAT ((image_format_ffi_status_t)6)
// A required pointer argument is null.
#define IMAGE_FORMAT_FFI_ERR_NULL_POINTER ((image_format_ffi_status_t)7)
// bytes_per_row is smaller than the format's minimum row bytes for size.width.
#define IMAGE_FORMAT_FFI_ERR_BYTES_PER_ROW_TOO_SMALL ((image_format_ffi_status_t)8)

// fuchsia.math/SizeU.
typedef struct image_format_ffi_size {
  uint32_t width;
  uint32_t height;
} image_format_ffi_size_t;

// fuchsia.math/RectU.
typedef struct image_format_ffi_rect {
  uint32_t x;
  uint32_t y;
  uint32_t width;
  uint32_t height;
} image_format_ffi_rect_t;

// The fields of fuchsia.images2/ImageFormat used by image-format.
typedef struct image_format_ffi_image_format {
  uint64_t pixel_format_modifier;
  uint32_t pixel_format;
  image_format_ffi_size_t size;
  uint32_t bytes_per_row;
  image_format_ffi_rect_t display_rect;
  image_format_ffi_size_t valid_size;
  bool has_pixel_format;
  bool has_pixel_format_modifier;
  bool has_size;
  bool has_bytes_per_row;
  bool has_display_rect;
  bool has_valid_size;
} image_format_ffi_image_format_t;

// The fields of fuchsia.sysmem2/ImageFormatConstraints used by image-format.
typedef struct image_format_ffi_constraints {
  uint64_t pixel_format_modifier;
  uint32_t pixel_format;
  image_format_ffi_size_t min_size;
  image_format_ffi_size_t max_size;
  image_format_ffi_size_t size_alignment;
  uint32_t min_bytes_per_row;
  uint32_t max_bytes_per_row;
  uint32_t bytes_per_row_divisor;
  // The first entry of color_spaces, if any.
  uint32_t first_color_space;
  bool has_pixel_format;
  bool has_pixel_format_modifier;
  bool has_min_size;
  bool has_max_size;
  bool has_size_alignment;
  bool has_min_bytes_per_row;
  bool has_max_bytes_per_row;
  bool has_bytes_per_row_divisor;
  bool has_first_color_space;
} image_format_ffi_constraints_t;

// The result of image_format_ffi_constraints_to_image_format(): a fuchsia.images2/ImageFormat
// with these fields set (color_space only if has_color_space), and the other fields unset.
typedef struct image_format_ffi_constrained_image_format {
  uint64_t pixel_format_modifier;
  uint32_t pixel_format;
  uint32_t color_space;
  image_format_ffi_size_t size;
  image_format_ffi_rect_t display_rect;
  uint32_t bytes_per_row;
  bool has_color_space;
} image_format_ffi_constrained_image_format_t;

// All FFI functions are internal to //zircon/system/ulib/image-format and must not be re-exported
// by shared libraries or hermetic static libraries (such as magma_client) that link it.
#pragma GCC visibility push(hidden)

// Pixel format properties.

bool image_format_ffi_is_supported(uint32_t pixel_format, uint64_t pixel_format_modifier);
image_format_ffi_status_t image_format_ffi_bits_per_pixel(uint32_t pixel_format,
                                                          uint64_t pixel_format_modifier,
                                                          uint32_t* out);
image_format_ffi_status_t image_format_ffi_stride_bytes_per_width_pixel(
    uint32_t pixel_format, uint64_t pixel_format_modifier, uint32_t* out);
image_format_ffi_status_t image_format_ffi_surface_width_min_divisor(uint32_t pixel_format,
                                                                     uint64_t pixel_format_modifier,
                                                                     uint32_t* out);
image_format_ffi_status_t image_format_ffi_surface_height_min_divisor(
    uint32_t pixel_format, uint64_t pixel_format_modifier, uint32_t* out);
image_format_ffi_status_t image_format_ffi_sample_alignment(uint32_t pixel_format,
                                                            uint64_t pixel_format_modifier,
                                                            uint32_t* out);
bool image_format_ffi_is_supported_color_space_for_pixel_format(uint32_t color_space,
                                                                uint32_t pixel_format,
                                                                uint64_t pixel_format_modifier);
bool image_format_ffi_is_compatible_with_protected_memory(uint32_t pixel_format,
                                                          uint64_t pixel_format_modifier);
bool image_format_ffi_is_non_tiled_single_plane(uint32_t pixel_format,
                                                uint64_t pixel_format_modifier);
image_format_ffi_status_t image_format_ffi_pixel_format_from_zbi(uint32_t zbi_pixel_format,
                                                                 uint32_t* out_pixel_format);

// Image layout and display dimensions.

image_format_ffi_status_t image_format_ffi_image_size(
    const image_format_ffi_image_format_t* image_format, uint64_t* out);
image_format_ffi_status_t image_format_ffi_plane_byte_offset(
    const image_format_ffi_image_format_t* image_format, uint32_t plane, uint64_t* out);
image_format_ffi_status_t image_format_ffi_plane_row_bytes(
    const image_format_ffi_image_format_t* image_format, uint32_t plane, uint32_t* out);
image_format_ffi_status_t image_format_ffi_display_rect(
    const image_format_ffi_image_format_t* image_format, image_format_ffi_rect_t* out);
image_format_ffi_status_t image_format_ffi_display_size(
    const image_format_ffi_image_format_t* image_format, image_format_ffi_size_t* out);

// Constraints.

image_format_ffi_status_t image_format_ffi_row_bytes_min_divisor(uint32_t pixel_format,
                                                                 uint64_t pixel_format_modifier,
                                                                 uint32_t* out);
image_format_ffi_status_t image_format_ffi_minimum_row_bytes(
    const image_format_ffi_constraints_t* constraints, uint32_t width, uint32_t* out);
image_format_ffi_status_t image_format_ffi_constraints_to_image_format(
    const image_format_ffi_constraints_t* constraints, uint32_t width, uint32_t height,
    image_format_ffi_constrained_image_format_t* out);

#pragma GCC visibility pop

#ifdef __cplusplus
}  // extern "C"

static_assert(sizeof(image_format_ffi_status_t) == 4);
static_assert(alignof(image_format_ffi_status_t) == 4);
static_assert(sizeof(image_format_ffi_size_t) == 8);
static_assert(alignof(image_format_ffi_size_t) == 4);
static_assert(sizeof(image_format_ffi_rect_t) == 16);
static_assert(alignof(image_format_ffi_rect_t) == 4);
static_assert(sizeof(image_format_ffi_image_format_t) == 56);
static_assert(alignof(image_format_ffi_image_format_t) == 8);
static_assert(sizeof(image_format_ffi_constraints_t) == 64);
static_assert(alignof(image_format_ffi_constraints_t) == 8);
static_assert(sizeof(image_format_ffi_constrained_image_format_t) == 48);
static_assert(alignof(image_format_ffi_constrained_image_format_t) == 8);
static_assert(offsetof(image_format_ffi_size_t, width) == 0);
static_assert(offsetof(image_format_ffi_size_t, height) == 4);
static_assert(offsetof(image_format_ffi_rect_t, x) == 0);
static_assert(offsetof(image_format_ffi_rect_t, y) == 4);
static_assert(offsetof(image_format_ffi_rect_t, width) == 8);
static_assert(offsetof(image_format_ffi_rect_t, height) == 12);
static_assert(offsetof(image_format_ffi_image_format_t, pixel_format_modifier) == 0);
static_assert(offsetof(image_format_ffi_image_format_t, pixel_format) == 8);
static_assert(offsetof(image_format_ffi_image_format_t, size) == 12);
static_assert(offsetof(image_format_ffi_image_format_t, bytes_per_row) == 20);
static_assert(offsetof(image_format_ffi_image_format_t, display_rect) == 24);
static_assert(offsetof(image_format_ffi_image_format_t, valid_size) == 40);
static_assert(offsetof(image_format_ffi_image_format_t, has_pixel_format) == 48);
static_assert(offsetof(image_format_ffi_image_format_t, has_pixel_format_modifier) == 49);
static_assert(offsetof(image_format_ffi_image_format_t, has_size) == 50);
static_assert(offsetof(image_format_ffi_image_format_t, has_bytes_per_row) == 51);
static_assert(offsetof(image_format_ffi_image_format_t, has_display_rect) == 52);
static_assert(offsetof(image_format_ffi_image_format_t, has_valid_size) == 53);
static_assert(offsetof(image_format_ffi_constraints_t, pixel_format_modifier) == 0);
static_assert(offsetof(image_format_ffi_constraints_t, pixel_format) == 8);
static_assert(offsetof(image_format_ffi_constraints_t, min_size) == 12);
static_assert(offsetof(image_format_ffi_constraints_t, max_size) == 20);
static_assert(offsetof(image_format_ffi_constraints_t, size_alignment) == 28);
static_assert(offsetof(image_format_ffi_constraints_t, min_bytes_per_row) == 36);
static_assert(offsetof(image_format_ffi_constraints_t, max_bytes_per_row) == 40);
static_assert(offsetof(image_format_ffi_constraints_t, bytes_per_row_divisor) == 44);
static_assert(offsetof(image_format_ffi_constraints_t, first_color_space) == 48);
static_assert(offsetof(image_format_ffi_constraints_t, has_pixel_format) == 52);
static_assert(offsetof(image_format_ffi_constraints_t, has_pixel_format_modifier) == 53);
static_assert(offsetof(image_format_ffi_constraints_t, has_min_size) == 54);
static_assert(offsetof(image_format_ffi_constraints_t, has_max_size) == 55);
static_assert(offsetof(image_format_ffi_constraints_t, has_size_alignment) == 56);
static_assert(offsetof(image_format_ffi_constraints_t, has_min_bytes_per_row) == 57);
static_assert(offsetof(image_format_ffi_constraints_t, has_max_bytes_per_row) == 58);
static_assert(offsetof(image_format_ffi_constraints_t, has_bytes_per_row_divisor) == 59);
static_assert(offsetof(image_format_ffi_constraints_t, has_first_color_space) == 60);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, pixel_format_modifier) == 0);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, pixel_format) == 8);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, color_space) == 12);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, size) == 16);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, display_rect) == 24);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, bytes_per_row) == 40);
static_assert(offsetof(image_format_ffi_constrained_image_format_t, has_color_space) == 44);
#endif

#endif  // ZIRCON_SYSTEM_ULIB_IMAGE_FORMAT_RUST_FFI_IMAGE_FORMAT_FFI_H_
