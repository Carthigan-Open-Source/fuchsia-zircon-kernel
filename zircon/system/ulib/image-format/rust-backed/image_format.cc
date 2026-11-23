// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Implementation of <lib/image-format/image_format.h> backed by the Rust implementation of
// image-format (//zircon/system/ulib/image-format/rust/core), via FFI.
//
// Behavior matches the C++ implementation (//zircon/system/ulib/image-format:image-format):
//  * Where the C++ implementation crashes (ZX_ASSERT, ZX_PANIC, or accessing an unset table
//    field), this implementation panics.
//  * Where the C++ implementation fails cleanly (invalid CheckedNumeric, false, or an error), so
//    does this implementation.
//
// Conversions between FIDL binding flavors (wire, natural) and from fuchsia.sysmem (V1) types are
// done here in C++. The fields of the fuchsia.images2 and fuchsia.sysmem2 types that image-format
// uses are passed to Rust in plain C structs.

#include "zircon/system/ulib/image-format/include/lib/image-format/image_format.h"

#include <lib/fidl/cpp/wire_natural_conversions.h>
#include <lib/sysmem-version/sysmem-version.h>
#include <zircon/assert.h>

#include <cinttypes>
#include <limits>
#include <utility>

#include <safemath/safe_math.h>

#include "zircon/system/ulib/image-format/rust/ffi/image_format_ffi.h"

using safemath::CheckedNumeric;

namespace {

using ImageFormat = fuchsia_images2::ImageFormat;
using ImageFormatConstraints = fuchsia_sysmem2::ImageFormatConstraints;
using PixelFormat = fuchsia_images2::PixelFormat;

constexpr CheckedNumeric<uint32_t> kInvalidCheckedNumeric32 =
    safemath::CheckAdd(CheckedNumeric(std::numeric_limits<uint32_t>::max()), 1);
static_assert(!kInvalidCheckedNumeric32.IsValid());
constexpr CheckedNumeric<uint64_t> kInvalidCheckedNumeric64 =
    safemath::CheckAdd(CheckedNumeric(std::numeric_limits<uint64_t>::max()), 1);
static_assert(!kInvalidCheckedNumeric64.IsValid());

const char* StatusString(image_format_ffi_status_t status) {
  switch (status) {
    case IMAGE_FORMAT_FFI_OK:
      return "OK";
    case IMAGE_FORMAT_FFI_ERR_MISSING_FIELD:
      return "MISSING_FIELD";
    case IMAGE_FORMAT_FFI_ERR_UNSUPPORTED_PIXEL_FORMAT:
      return "UNSUPPORTED_PIXEL_FORMAT";
    case IMAGE_FORMAT_FFI_ERR_OVERFLOW:
      return "OVERFLOW";
    case IMAGE_FORMAT_FFI_ERR_INVALID_PLANE:
      return "INVALID_PLANE";
    case IMAGE_FORMAT_FFI_ERR_NOT_PERMITTED_BY_CONSTRAINTS:
      return "NOT_PERMITTED_BY_CONSTRAINTS";
    case IMAGE_FORMAT_FFI_ERR_UNKNOWN_ZBI_PIXEL_FORMAT:
      return "UNKNOWN_ZBI_PIXEL_FORMAT";
    case IMAGE_FORMAT_FFI_ERR_NULL_POINTER:
      return "NULL_POINTER";
    case IMAGE_FORMAT_FFI_ERR_BYTES_PER_ROW_TOO_SMALL:
      return "BYTES_PER_ROW_TOO_SMALL";
    default:
      return "<unknown>";
  }
}

// Panics if |status| is one for which the C++ implementation of image-format crashes, or that
// indicates a bug in this file.
//
// MISSING_FIELD corresponds to the C++ implementation asserting that a field is set. NULL_POINTER
// indicates a bug in how this file calls the FFI.
void PanicIfFatal(const char* function, image_format_ffi_status_t status) {
  switch (status) {
    case IMAGE_FORMAT_FFI_ERR_MISSING_FIELD:
    case IMAGE_FORMAT_FFI_ERR_NULL_POINTER:
      ZX_PANIC("%s: %s", function, StatusString(status));
    default:
      break;
  }
}

image_format_ffi_size_t ToFfi(const fuchsia_math::SizeU& size) {
  return {.width = size.width(), .height = size.height()};
}

image_format_ffi_size_t ToFfi(const fuchsia_math::wire::SizeU& size) {
  return {.width = size.width, .height = size.height};
}

image_format_ffi_rect_t ToFfi(const fuchsia_math::RectU& rect) {
  return {.x = rect.x(), .y = rect.y(), .width = rect.width(), .height = rect.height()};
}

image_format_ffi_rect_t ToFfi(const fuchsia_math::wire::RectU& rect) {
  return {.x = rect.x, .y = rect.y, .width = rect.width, .height = rect.height};
}

image_format_ffi_image_format_t ToFfi(const ImageFormat& image_format) {
  image_format_ffi_image_format_t result = {};
  if (image_format.pixel_format().has_value()) {
    result.has_pixel_format = true;
    result.pixel_format = fidl::ToUnderlying(*image_format.pixel_format());
  }
  if (image_format.pixel_format_modifier().has_value()) {
    result.has_pixel_format_modifier = true;
    result.pixel_format_modifier = fidl::ToUnderlying(*image_format.pixel_format_modifier());
  }
  if (image_format.size().has_value()) {
    result.has_size = true;
    result.size = ToFfi(*image_format.size());
  }
  if (image_format.bytes_per_row().has_value()) {
    result.has_bytes_per_row = true;
    result.bytes_per_row = *image_format.bytes_per_row();
  }
  if (image_format.display_rect().has_value()) {
    result.has_display_rect = true;
    result.display_rect = ToFfi(*image_format.display_rect());
  }
  if (image_format.valid_size().has_value()) {
    result.has_valid_size = true;
    result.valid_size = ToFfi(*image_format.valid_size());
  }
  return result;
}

image_format_ffi_image_format_t ToFfi(const fuchsia_images2::wire::ImageFormat& image_format) {
  image_format_ffi_image_format_t result = {};
  if (image_format.has_pixel_format()) {
    result.has_pixel_format = true;
    result.pixel_format = fidl::ToUnderlying(image_format.pixel_format());
  }
  if (image_format.has_pixel_format_modifier()) {
    result.has_pixel_format_modifier = true;
    result.pixel_format_modifier = fidl::ToUnderlying(image_format.pixel_format_modifier());
  }
  if (image_format.has_size()) {
    result.has_size = true;
    result.size = ToFfi(image_format.size());
  }
  if (image_format.has_bytes_per_row()) {
    result.has_bytes_per_row = true;
    result.bytes_per_row = image_format.bytes_per_row();
  }
  if (image_format.has_display_rect()) {
    result.has_display_rect = true;
    result.display_rect = ToFfi(image_format.display_rect());
  }
  if (image_format.has_valid_size()) {
    result.has_valid_size = true;
    result.valid_size = ToFfi(image_format.valid_size());
  }
  return result;
}

image_format_ffi_constraints_t ToFfi(const ImageFormatConstraints& constraints) {
  image_format_ffi_constraints_t result = {};
  if (constraints.pixel_format().has_value()) {
    result.has_pixel_format = true;
    result.pixel_format = fidl::ToUnderlying(*constraints.pixel_format());
  }
  if (constraints.pixel_format_modifier().has_value()) {
    result.has_pixel_format_modifier = true;
    result.pixel_format_modifier = fidl::ToUnderlying(*constraints.pixel_format_modifier());
  }
  if (constraints.min_size().has_value()) {
    result.has_min_size = true;
    result.min_size = ToFfi(*constraints.min_size());
  }
  if (constraints.max_size().has_value()) {
    result.has_max_size = true;
    result.max_size = ToFfi(*constraints.max_size());
  }
  if (constraints.size_alignment().has_value()) {
    result.has_size_alignment = true;
    result.size_alignment = ToFfi(*constraints.size_alignment());
  }
  if (constraints.min_bytes_per_row().has_value()) {
    result.has_min_bytes_per_row = true;
    result.min_bytes_per_row = *constraints.min_bytes_per_row();
  }
  if (constraints.max_bytes_per_row().has_value()) {
    result.has_max_bytes_per_row = true;
    result.max_bytes_per_row = *constraints.max_bytes_per_row();
  }
  if (constraints.bytes_per_row_divisor().has_value()) {
    result.has_bytes_per_row_divisor = true;
    result.bytes_per_row_divisor = *constraints.bytes_per_row_divisor();
  }
  if (constraints.color_spaces().has_value() && !constraints.color_spaces()->empty()) {
    result.has_first_color_space = true;
    result.first_color_space = fidl::ToUnderlying(constraints.color_spaces()->at(0));
  }
  return result;
}

image_format_ffi_constraints_t ToFfi(
    const fuchsia_sysmem2::wire::ImageFormatConstraints& constraints) {
  image_format_ffi_constraints_t result = {};
  if (constraints.has_pixel_format()) {
    result.has_pixel_format = true;
    result.pixel_format = fidl::ToUnderlying(constraints.pixel_format());
  }
  if (constraints.has_pixel_format_modifier()) {
    result.has_pixel_format_modifier = true;
    result.pixel_format_modifier = fidl::ToUnderlying(constraints.pixel_format_modifier());
  }
  if (constraints.has_min_size()) {
    result.has_min_size = true;
    result.min_size = ToFfi(constraints.min_size());
  }
  if (constraints.has_max_size()) {
    result.has_max_size = true;
    result.max_size = ToFfi(constraints.max_size());
  }
  if (constraints.has_size_alignment()) {
    result.has_size_alignment = true;
    result.size_alignment = ToFfi(constraints.size_alignment());
  }
  if (constraints.has_min_bytes_per_row()) {
    result.has_min_bytes_per_row = true;
    result.min_bytes_per_row = constraints.min_bytes_per_row();
  }
  if (constraints.has_max_bytes_per_row()) {
    result.has_max_bytes_per_row = true;
    result.max_bytes_per_row = constraints.max_bytes_per_row();
  }
  if (constraints.has_bytes_per_row_divisor()) {
    result.has_bytes_per_row_divisor = true;
    result.bytes_per_row_divisor = constraints.bytes_per_row_divisor();
  }
  if (constraints.has_color_spaces() && !constraints.color_spaces().empty()) {
    result.has_first_color_space = true;
    result.first_color_space = fidl::ToUnderlying(constraints.color_spaces()[0]);
  }
  return result;
}

ImageFormat FromFfi(const image_format_ffi_constrained_image_format_t& constrained) {
  ImageFormat result;
  result.pixel_format() = PixelFormat(constrained.pixel_format);
  result.pixel_format_modifier() =
      fuchsia_images2::PixelFormatModifier(constrained.pixel_format_modifier);
  if (constrained.has_color_space) {
    result.color_space() = fuchsia_images2::ColorSpace(constrained.color_space);
  }
  result.size() = {constrained.size.width, constrained.size.height};
  result.bytes_per_row() = constrained.bytes_per_row;
  result.display_rect() = {constrained.display_rect.x, constrained.display_rect.y,
                           constrained.display_rect.width, constrained.display_rect.height};
  return result;
}

uint32_t PixelFormatValue(const PixelFormatAndModifier& pixel_format) {
  return fidl::ToUnderlying(pixel_format.pixel_format);
}

uint64_t ModifierValue(const PixelFormatAndModifier& pixel_format) {
  return fidl::ToUnderlying(pixel_format.pixel_format_modifier);
}

using PixelFormatPropertyFn = image_format_ffi_status_t (*)(uint32_t, uint64_t, uint32_t*);

// Returns a per-pixel-format property. As in the C++ implementation, the pixel format and modifier
// must be supported (all supported pixel formats have properties).
uint32_t PixelFormatProperty(const PixelFormatAndModifier& pixel_format, PixelFormatPropertyFn fn) {
  uint32_t result;
  image_format_ffi_status_t status =
      fn(PixelFormatValue(pixel_format), ModifierValue(pixel_format), &result);
  if (status != IMAGE_FORMAT_FFI_OK) {
    ZX_PANIC("Unknown Pixel Format: %u (modifier 0x%" PRIx64 "): %s",
             PixelFormatValue(pixel_format), ModifierValue(pixel_format), StatusString(status));
  }
  return result;
}

// Returns the image size, or invalid on overflow. Panics if the pixel format isn't supported, like
// the C++ implementation.
CheckedNumeric<uint64_t> ImageSize(const image_format_ffi_image_format_t& ffi_image_format) {
  uint64_t size;
  image_format_ffi_status_t status = image_format_ffi_image_size(&ffi_image_format, &size);
  if (status == IMAGE_FORMAT_FFI_OK) {
    return size;
  }
  PanicIfFatal(__func__, status);
  if (status == IMAGE_FORMAT_FFI_ERR_UNSUPPORTED_PIXEL_FORMAT) {
    ZX_PANIC("Unknown Pixel Format: %u", ffi_image_format.pixel_format);
  }
  return kInvalidCheckedNumeric64;
}

CheckedNumeric<uint64_t> PlaneByteOffset(const image_format_ffi_image_format_t& ffi_image_format,
                                         uint32_t plane) {
  uint64_t offset;
  image_format_ffi_status_t status =
      image_format_ffi_plane_byte_offset(&ffi_image_format, plane, &offset);
  if (status == IMAGE_FORMAT_FFI_OK) {
    return offset;
  }
  PanicIfFatal(__func__, status);
  return kInvalidCheckedNumeric64;
}

CheckedNumeric<uint32_t> PlaneRowBytes(const image_format_ffi_image_format_t& ffi_image_format,
                                       uint32_t plane) {
  uint32_t row_bytes;
  image_format_ffi_status_t status =
      image_format_ffi_plane_row_bytes(&ffi_image_format, plane, &row_bytes);
  if (status == IMAGE_FORMAT_FFI_OK) {
    return row_bytes;
  }
  PanicIfFatal(__func__, status);
  return kInvalidCheckedNumeric32;
}

image_format_ffi_rect_t DisplayRect(const image_format_ffi_image_format_t& ffi_image_format) {
  image_format_ffi_rect_t rect;
  image_format_ffi_status_t status = image_format_ffi_display_rect(&ffi_image_format, &rect);
  if (status != IMAGE_FORMAT_FFI_OK) {
    ZX_PANIC("%s: %s", __func__, StatusString(status));
  }
  return rect;
}

image_format_ffi_size_t DisplaySize(const image_format_ffi_image_format_t& ffi_image_format) {
  image_format_ffi_size_t size;
  image_format_ffi_status_t status = image_format_ffi_display_size(&ffi_image_format, &size);
  if (status != IMAGE_FORMAT_FFI_OK) {
    ZX_PANIC("%s: %s", __func__, StatusString(status));
  }
  return size;
}

CheckedNumeric<uint32_t> MinimumRowBytes(const image_format_ffi_constraints_t& ffi_constraints,
                                         uint32_t width) {
  uint32_t row_bytes;
  image_format_ffi_status_t status =
      image_format_ffi_minimum_row_bytes(&ffi_constraints, width, &row_bytes);
  if (status == IMAGE_FORMAT_FFI_OK) {
    return row_bytes;
  }
  PanicIfFatal(__func__, status);
  return kInvalidCheckedNumeric32;
}

fpromise::result<ImageFormat> ConstraintsToFormat(
    const image_format_ffi_constraints_t& ffi_constraints, uint32_t width, uint32_t height) {
  image_format_ffi_constrained_image_format_t constrained;
  image_format_ffi_status_t status =
      image_format_ffi_constraints_to_image_format(&ffi_constraints, width, height, &constrained);
  if (status != IMAGE_FORMAT_FFI_OK) {
    PanicIfFatal(__func__, status);
    return fpromise::error();
  }
  return fpromise::ok(FromFfi(constrained));
}

// Converts a V1 `ImageFormat2` struct to a V2 `ImageFormat` table for layout queries.
//
// `sysmem::V2CopyFromV1ImageFormat()` leaves `bytes_per_row()` unset when `v1.bytes_per_row == 0`
// because general V1-to-V2 table conversion treats `0` scalar fields as unset, whereas `size()` is
// always populated from `{coded_width, coded_height}`. Because `fuchsia.sysmem/ImageFormat_2` is a
// struct where `bytes_per_row` is always present on the wire (with `0` as default), we explicitly
// populate `bytes_per_row() = wire_image_format_v1.bytes_per_row` here so fallible V1 layout
// overloads (`*Checked` and `bool`-returning overloads) treat `0` as an undersized value and return
// invalid/`false` instead of panicking on `MISSING_FIELD` (while the infallible
// `ImageFormatImageSize(v1)` overload still panics via `!size.IsValid()`).
fpromise::result<ImageFormat> V2ImageFormatFromV1ForLayout(
    const fuchsia_sysmem::wire::ImageFormat2& wire_image_format_v1) {
  auto image_format_v2_result =
      sysmem::V2CopyFromV1ImageFormat(fidl::ToNatural(wire_image_format_v1));
  if (!image_format_v2_result.is_ok()) {
    return fpromise::error();
  }
  ImageFormat image_format_v2 = image_format_v2_result.take_value();
  image_format_v2.bytes_per_row() = wire_image_format_v1.bytes_per_row;
  return fpromise::ok(std::move(image_format_v2));
}

}  // namespace

bool ImageFormatIsPixelFormatEqual(const PixelFormatAndModifier& a,
                                   const PixelFormatAndModifier& b) {
  return a.pixel_format == b.pixel_format && a.pixel_format_modifier == b.pixel_format_modifier;
}

bool ImageFormatIsPixelFormatEqual(const fuchsia_sysmem::wire::PixelFormat& wire_a_v1,
                                   const fuchsia_sysmem::wire::PixelFormat& wire_b_v1) {
  auto a_v2 = sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_a_v1));
  auto b_v2 = sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_b_v1));
  return ImageFormatIsPixelFormatEqual(a_v2, b_v2);
}

bool ImageFormatIsSupportedColorSpaceForPixelFormat(const fuchsia_images2::ColorSpace& color_space,
                                                    const PixelFormatAndModifier& pixel_format) {
  return image_format_ffi_is_supported_color_space_for_pixel_format(
      fidl::ToUnderlying(color_space), PixelFormatValue(pixel_format), ModifierValue(pixel_format));
}

bool ImageFormatIsSupportedColorSpaceForPixelFormat(
    const fuchsia_sysmem::wire::ColorSpace& wire_color_space_v1,
    const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  auto color_space_v2 = sysmem::V2CopyFromV1ColorSpace(fidl::ToNatural(wire_color_space_v1));
  auto pixel_format_v2 = sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1));
  return ImageFormatIsSupportedColorSpaceForPixelFormat(color_space_v2, pixel_format_v2);
}

bool ImageFormatIsSupported(const PixelFormatAndModifier& pixel_format) {
  return image_format_ffi_is_supported(PixelFormatValue(pixel_format), ModifierValue(pixel_format));
}

bool ImageFormatIsSupported(const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatIsSupported(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

uint32_t ImageFormatBitsPerPixel(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_bits_per_pixel);
}

uint32_t ImageFormatBitsPerPixel(const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatBitsPerPixel(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

uint32_t ImageFormatStrideBytesPerWidthPixel(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_stride_bytes_per_width_pixel);
}

uint32_t ImageFormatStrideBytesPerWidthPixel(
    const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatStrideBytesPerWidthPixel(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

#if FUCHSIA_API_LEVEL_AT_LEAST(32)

safemath::CheckedNumeric<uint64_t> ImageFormatImageSizeChecked(const ImageFormat& image_format) {
  return ImageSize(ToFfi(image_format));
}

safemath::CheckedNumeric<uint64_t> ImageFormatImageSizeChecked(
    const fuchsia_images2::wire::ImageFormat& image_format) {
  return ImageSize(ToFfi(image_format));
}

safemath::CheckedNumeric<uint64_t> ImageFormatImageSizeChecked(
    const fuchsia_sysmem::wire::ImageFormat2& wire_image_format_v1) {
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(wire_image_format_v1);
  if (!image_format_v2_result.is_ok()) {
    return kInvalidCheckedNumeric64;
  }
  return ImageFormatImageSizeChecked(image_format_v2_result.value());
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(32)

uint64_t ImageFormatImageSize(const ImageFormat& image_format) {
  CheckedNumeric<uint64_t> size = ImageSize(ToFfi(image_format));
  if (!size.IsValid()) {
    // Switch to ImageFormatImageSizeChecked instead.
    ZX_PANIC("!size.IsValid()");
  }
  return size.ValueOrDie();
}

uint64_t ImageFormatImageSize(const fuchsia_images2::wire::ImageFormat& image_format) {
  CheckedNumeric<uint64_t> size = ImageSize(ToFfi(image_format));
  if (!size.IsValid()) {
    // Switch to ImageFormatImageSizeChecked instead.
    ZX_PANIC("!size.IsValid()");
  }
  return size.ValueOrDie();
}

uint64_t ImageFormatImageSize(const fuchsia_sysmem::wire::ImageFormat2& wire_image_format_v1) {
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(wire_image_format_v1);
  if (!image_format_v2_result.is_ok()) {
    // Like an invalid size in the V2 overload; switch to ImageFormatImageSizeChecked instead.
    ZX_PANIC("V2CopyFromV1ImageFormat() failed");
  }
  return ImageFormatImageSize(image_format_v2_result.value());
}

uint32_t ImageFormatSurfaceWidthMinDivisor(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_surface_width_min_divisor);
}

uint32_t ImageFormatCodedWidthMinDivisor(
    const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatSurfaceWidthMinDivisor(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

uint32_t ImageFormatSurfaceHeightMinDivisor(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_surface_height_min_divisor);
}

uint32_t ImageFormatCodedHeightMinDivisor(
    const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatSurfaceHeightMinDivisor(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

uint32_t ImageFormatSampleAlignment(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_sample_alignment);
}

uint32_t ImageFormatSampleAlignment(const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatSampleAlignment(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

#if FUCHSIA_API_LEVEL_AT_LEAST(NEXT)

uint32_t ImageFormatRowBytesMinDivisor(const PixelFormatAndModifier& pixel_format) {
  return PixelFormatProperty(pixel_format, image_format_ffi_row_bytes_min_divisor);
}

uint32_t ImageFormatRowBytesMinDivisor(const fuchsia_sysmem::wire::PixelFormat& pixel_format) {
  return ImageFormatRowBytesMinDivisor(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(pixel_format)));
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(NEXT)

// This is not under FUCHSIA_API_LEVEL_AT_LEAST(32) due to being used by ImageConstraintsToFormat
// which is available in prior API levels.
safemath::CheckedNumeric<uint32_t> ImageFormatMinimumRowBytesChecked(
    const ImageFormatConstraints& constraints, safemath::CheckedNumeric<uint32_t> width) {
  if (!width.IsValid()) {
    return kInvalidCheckedNumeric32;
  }
  return MinimumRowBytes(ToFfi(constraints), width.ValueOrDie());
}

#if FUCHSIA_API_LEVEL_AT_LEAST(32)

safemath::CheckedNumeric<uint32_t> ImageFormatMinimumRowBytesChecked(
    const fuchsia_sysmem2::wire::ImageFormatConstraints& wire_constraints,
    safemath::CheckedNumeric<uint32_t> width) {
  if (!width.IsValid()) {
    return kInvalidCheckedNumeric32;
  }
  return MinimumRowBytes(ToFfi(wire_constraints), width.ValueOrDie());
}

safemath::CheckedNumeric<uint32_t> ImageFormatMinimumRowBytesChecked(
    const fuchsia_sysmem::wire::ImageFormatConstraints& constraints,
    safemath::CheckedNumeric<uint32_t> width) {
  auto image_format_constraints_v2_result =
      sysmem::V2CopyFromV1ImageFormatConstraints(fidl::ToNatural(constraints));
  if (!image_format_constraints_v2_result.is_ok()) {
    return kInvalidCheckedNumeric32;
  }
  return ImageFormatMinimumRowBytesChecked(image_format_constraints_v2_result.value(), width);
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(32)

bool ImageFormatMinimumRowBytes(const ImageFormatConstraints& constraints, uint32_t width,
                                uint32_t* minimum_row_bytes_out) {
  ZX_ASSERT(width != 0);
  ZX_ASSERT(minimum_row_bytes_out);
  CheckedNumeric<uint32_t> minimum_row_bytes = MinimumRowBytes(ToFfi(constraints), width);
  ZX_ASSERT(!minimum_row_bytes.IsValid() || minimum_row_bytes.ValueOrDie() != 0);
  if (!minimum_row_bytes.IsValid()) {
    return false;
  }
  *minimum_row_bytes_out = minimum_row_bytes.ValueOrDie();
  return true;
}

bool ImageFormatMinimumRowBytes(
    const fuchsia_sysmem2::wire::ImageFormatConstraints& wire_constraints, uint32_t width,
    uint32_t* minimum_row_bytes_out) {
  ZX_ASSERT(width != 0);
  ZX_ASSERT(minimum_row_bytes_out);
  CheckedNumeric<uint32_t> minimum_row_bytes = MinimumRowBytes(ToFfi(wire_constraints), width);
  ZX_ASSERT(!minimum_row_bytes.IsValid() || minimum_row_bytes.ValueOrDie() != 0);
  if (!minimum_row_bytes.IsValid()) {
    return false;
  }
  *minimum_row_bytes_out = minimum_row_bytes.ValueOrDie();
  return true;
}

bool ImageFormatMinimumRowBytes(
    const fuchsia_sysmem::wire::ImageFormatConstraints& wire_image_format_constraints_v1,
    uint32_t width, uint32_t* minimum_row_bytes_out) {
  auto image_format_constraints_v2_result =
      sysmem::V2CopyFromV1ImageFormatConstraints(fidl::ToNatural(wire_image_format_constraints_v1));
  if (!image_format_constraints_v2_result.is_ok()) {
    return false;
  }
  return ImageFormatMinimumRowBytes(image_format_constraints_v2_result.value(), width,
                                    minimum_row_bytes_out);
}

fpromise::result<fuchsia_images2::wire::PixelFormat> ImageFormatConvertZbiToSysmemPixelFormat_v2(
    zbi_pixel_format_t zbi_pixel_format) {
  uint32_t pixel_format;
  if (image_format_ffi_pixel_format_from_zbi(zbi_pixel_format, &pixel_format) !=
      IMAGE_FORMAT_FFI_OK) {
    return fpromise::error();
  }
  return fpromise::ok(PixelFormat(pixel_format));
}

fpromise::result<ImageFormat> ImageConstraintsToFormat(const ImageFormatConstraints& constraints,
                                                       uint32_t width, uint32_t height) {
  return ConstraintsToFormat(ToFfi(constraints), width, height);
}

fpromise::result<fuchsia_images2::wire::ImageFormat> ImageConstraintsToFormat(
    fidl::AnyArena& allocator,
    const fuchsia_sysmem2::wire::ImageFormatConstraints& wire_constraints, uint32_t width,
    uint32_t height) {
  auto result = ConstraintsToFormat(ToFfi(wire_constraints), width, height);
  if (!result.is_ok()) {
    return fpromise::error();
  }
  return fpromise::ok(fidl::ToWire(allocator, result.take_value()));
}

fpromise::result<fuchsia_sysmem::wire::ImageFormat2> ImageConstraintsToFormat(
    const fuchsia_sysmem::wire::ImageFormatConstraints& wire_image_format_constraints_v1,
    uint32_t width, uint32_t height) {
  auto image_format_constraints_v2_result =
      sysmem::V2CopyFromV1ImageFormatConstraints(fidl::ToNatural(wire_image_format_constraints_v1));
  if (!image_format_constraints_v2_result.is_ok()) {
    return fpromise::error();
  }
  auto v2_out_result =
      ImageConstraintsToFormat(image_format_constraints_v2_result.value(), width, height);
  if (!v2_out_result.is_ok()) {
    return fpromise::error();
  }
  auto v1_out_result = sysmem::V1CopyFromV2ImageFormat(v2_out_result.value());
  if (!v1_out_result) {
    return fpromise::error();
  }
  // This arena isn't relied upon by the returned value, because kMaxOutOfLine == 0.
  fidl::Arena arena;
  static_assert(fidl::TypeTraits<fuchsia_sysmem::wire::ImageFormat2>::kMaxOutOfLine == 0);
  return fpromise::ok(fidl::ToWire(arena, v1_out_result.take_value()));
}

#if FUCHSIA_API_LEVEL_AT_LEAST(32)

safemath::CheckedNumeric<uint64_t> ImageFormatPlaneByteOffsetChecked(
    const ImageFormat& image_format, uint32_t plane) {
  return PlaneByteOffset(ToFfi(image_format), plane);
}

safemath::CheckedNumeric<uint64_t> ImageFormatPlaneByteOffsetChecked(
    const fuchsia_images2::wire::ImageFormat& image_format, uint32_t plane) {
  return PlaneByteOffset(ToFfi(image_format), plane);
}

safemath::CheckedNumeric<uint64_t> ImageFormatPlaneByteOffsetChecked(
    const fuchsia_sysmem::wire::ImageFormat2& image_format, uint32_t plane) {
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(image_format);
  if (!image_format_v2_result.is_ok()) {
    return kInvalidCheckedNumeric64;
  }
  return ImageFormatPlaneByteOffsetChecked(image_format_v2_result.value(), plane);
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(32)

bool ImageFormatPlaneByteOffset(const ImageFormat& image_format, uint32_t plane,
                                uint64_t* offset_out) {
  ZX_ASSERT(offset_out);
  CheckedNumeric<uint64_t> offset = PlaneByteOffset(ToFfi(image_format), plane);
  if (!offset.IsValid()) {
    return false;
  }
  *offset_out = offset.ValueOrDie();
  return true;
}

bool ImageFormatPlaneByteOffset(const fuchsia_images2::wire::ImageFormat& image_format,
                                uint32_t plane, uint64_t* offset_out) {
  ZX_ASSERT(offset_out);
  CheckedNumeric<uint64_t> offset = PlaneByteOffset(ToFfi(image_format), plane);
  if (!offset.IsValid()) {
    return false;
  }
  *offset_out = offset.ValueOrDie();
  return true;
}

bool ImageFormatPlaneByteOffset(const fuchsia_sysmem::wire::ImageFormat2& wire_image_format_v1,
                                uint32_t plane, uint64_t* offset_out) {
  ZX_ASSERT(offset_out);
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(wire_image_format_v1);
  if (!image_format_v2_result.is_ok()) {
    return false;
  }
  return ImageFormatPlaneByteOffset(image_format_v2_result.value(), plane, offset_out);
}

#if FUCHSIA_API_LEVEL_AT_LEAST(32)

safemath::CheckedNumeric<uint32_t> ImageFormatPlaneRowBytesChecked(const ImageFormat& image_format,
                                                                   uint32_t plane) {
  return PlaneRowBytes(ToFfi(image_format), plane);
}

safemath::CheckedNumeric<uint32_t> ImageFormatPlaneRowBytesChecked(
    const fuchsia_images2::wire::ImageFormat& image_format, uint32_t plane) {
  return PlaneRowBytes(ToFfi(image_format), plane);
}

safemath::CheckedNumeric<uint32_t> ImageFormatPlaneRowBytesChecked(
    const fuchsia_sysmem::wire::ImageFormat2& image_format, uint32_t plane) {
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(image_format);
  if (!image_format_v2_result.is_ok()) {
    return kInvalidCheckedNumeric32;
  }
  return ImageFormatPlaneRowBytesChecked(image_format_v2_result.value(), plane);
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(32)

bool ImageFormatPlaneRowBytes(const ImageFormat& image_format, uint32_t plane,
                              uint32_t* row_bytes_out) {
  ZX_ASSERT(row_bytes_out);
  CheckedNumeric<uint32_t> row_bytes = PlaneRowBytes(ToFfi(image_format), plane);
  if (!row_bytes.IsValid()) {
    return false;
  }
  *row_bytes_out = row_bytes.ValueOrDie();
  return true;
}

bool ImageFormatPlaneRowBytes(const fuchsia_images2::wire::ImageFormat& wire_image_format,
                              uint32_t plane, uint32_t* row_bytes_out) {
  ZX_ASSERT(row_bytes_out);
  CheckedNumeric<uint32_t> row_bytes = PlaneRowBytes(ToFfi(wire_image_format), plane);
  if (!row_bytes.IsValid()) {
    return false;
  }
  *row_bytes_out = row_bytes.ValueOrDie();
  return true;
}

bool ImageFormatPlaneRowBytes(const fuchsia_sysmem::wire::ImageFormat2& wire_image_format_v1,
                              uint32_t plane, uint32_t* row_bytes_out) {
  ZX_ASSERT(row_bytes_out);
  auto image_format_v2_result = V2ImageFormatFromV1ForLayout(wire_image_format_v1);
  if (!image_format_v2_result.is_ok()) {
    return false;
  }
  return ImageFormatPlaneRowBytes(image_format_v2_result.value(), plane, row_bytes_out);
}

bool ImageFormatCompatibleWithProtectedMemory(const PixelFormatAndModifier& pixel_format) {
  return image_format_ffi_is_compatible_with_protected_memory(PixelFormatValue(pixel_format),
                                                              ModifierValue(pixel_format));
}

bool ImageFormatCompatibleWithProtectedMemory(
    const fuchsia_sysmem::wire::PixelFormat& wire_pixel_format_v1) {
  return ImageFormatCompatibleWithProtectedMemory(
      sysmem::V2CopyFromV1PixelFormat(fidl::ToNatural(wire_pixel_format_v1)));
}

#if FUCHSIA_API_LEVEL_AT_LEAST(30)
bool ImageFormatIsNonTiledSinglePlane(const PixelFormatAndModifier& pixel_format_and_modifier) {
  return image_format_ffi_is_non_tiled_single_plane(PixelFormatValue(pixel_format_and_modifier),
                                                    ModifierValue(pixel_format_and_modifier));
}
#endif  // FUCHSIA_API_LEVEL_AT_LEAST(30)

#if FUCHSIA_API_LEVEL_AT_LEAST(NEXT)

fuchsia_math::RectU ImageFormatDisplayRect(const fuchsia_images2::ImageFormat& image_format) {
  image_format_ffi_rect_t rect = DisplayRect(ToFfi(image_format));
  return fuchsia_math::RectU(rect.x, rect.y, rect.width, rect.height);
}

fuchsia_math::wire::RectU ImageFormatDisplayRect(
    const fuchsia_images2::wire::ImageFormat& image_format) {
  image_format_ffi_rect_t rect = DisplayRect(ToFfi(image_format));
  return fuchsia_math::wire::RectU{
      .x = rect.x,
      .y = rect.y,
      .width = rect.width,
      .height = rect.height,
  };
}

fuchsia_math::SizeU ImageFormatDisplaySize(const fuchsia_images2::ImageFormat& image_format) {
  image_format_ffi_size_t size = DisplaySize(ToFfi(image_format));
  return fuchsia_math::SizeU(size.width, size.height);
}

fuchsia_math::wire::SizeU ImageFormatDisplaySize(
    const fuchsia_images2::wire::ImageFormat& image_format) {
  image_format_ffi_size_t size = DisplaySize(ToFfi(image_format));
  return fuchsia_math::wire::SizeU{.width = size.width, .height = size.height};
}

#endif  // FUCHSIA_API_LEVEL_AT_LEAST(NEXT)
