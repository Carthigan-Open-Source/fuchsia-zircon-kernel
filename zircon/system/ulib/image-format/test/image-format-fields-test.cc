// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Tests that image-format uses each FIDL table field that it should, and handles FIDL vectors of
// any length. These matter in particular for implementations that convert the FIDL tables to
// other types.

#include <lib/image-format/image_format.h>

#include <vector>

#include <zxtest/zxtest.h>

namespace {

using fuchsia_images2::ColorSpace;
using fuchsia_images2::PixelFormat;
using fuchsia_images2::PixelFormatModifier;

fuchsia_sysmem2::ImageFormatConstraints ValidConstraints() {
  fuchsia_sysmem2::ImageFormatConstraints constraints;
  constraints.pixel_format() = PixelFormat::kB8G8R8A8;
  constraints.pixel_format_modifier() = PixelFormatModifier::kLinear;
  return constraints;
}

TEST(ImageFormatFields, VectorsOverTheirFidlBoundsAreFine) {
  // Only the first color space is used, and the other vectors aren't used at all, so FIDL vector
  // bounds don't matter.
  auto constraints = ValidConstraints();
  constraints.color_spaces() = std::vector<ColorSpace>(
      fuchsia_sysmem2::kMaxCountImageFormatConstraintsColorSpaces + 1, ColorSpace::kRec709);
  constraints.pixel_format_and_modifiers() = std::vector<fuchsia_sysmem2::PixelFormatAndModifier>(
      fuchsia_sysmem2::kMaxCountPixelFormatAndModifiers + 1,
      fuchsia_sysmem2::PixelFormatAndModifier(PixelFormat::kR8G8B8A8,
                                              PixelFormatModifier::kLinear));
  constraints.required_max_size_list() = std::vector<fuchsia_math::SizeU>(
      fuchsia_sysmem2::kMaxCountImageFormatConstraintsRequiredMaxSizeList + 1,
      fuchsia_math::SizeU{10, 10});
  auto row_bytes = ImageFormatMinimumRowBytesChecked(constraints, 10);
  ASSERT_TRUE(row_bytes.IsValid());
  EXPECT_EQ(40u, row_bytes.ValueOrDie());
  auto result = ImageConstraintsToFormat(constraints, 10, 10);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(ColorSpace::kRec709, result.value().color_space());
}

TEST(ImageFormatFields, AllConstraintsFieldsAreConverted) {
  // Each constraints field that image-format uses affects the result.
  auto constraints = ValidConstraints();
  EXPECT_EQ(40u, ImageFormatMinimumRowBytesChecked(constraints, 10).ValueOrDie());
  auto baseline_format = ImageConstraintsToFormat(constraints, 10, 12);
  ASSERT_TRUE(baseline_format.is_ok());
  EXPECT_FALSE(baseline_format.value().color_space().has_value());

  constraints.min_size() = {11, 1};
  EXPECT_FALSE(ImageFormatMinimumRowBytesChecked(constraints, 10).IsValid());
  constraints.min_size() = {1, 13};
  EXPECT_TRUE(ImageConstraintsToFormat(constraints, 10, 12).is_error());
  constraints.min_size().reset();

  constraints.max_size() = {9, 1};
  EXPECT_FALSE(ImageFormatMinimumRowBytesChecked(constraints, 10).IsValid());
  constraints.max_size() = {100, 11};
  EXPECT_TRUE(ImageConstraintsToFormat(constraints, 10, 12).is_error());
  constraints.max_size().reset();

  constraints.size_alignment() = {16, 1};
  EXPECT_EQ(64u, ImageFormatMinimumRowBytesChecked(constraints, 10).ValueOrDie());
  constraints.size_alignment() = {1, 6};
  EXPECT_TRUE(ImageConstraintsToFormat(constraints, 10, 12).is_ok());
  constraints.size_alignment() = {1, 5};
  EXPECT_TRUE(ImageConstraintsToFormat(constraints, 10, 12).is_error());
  constraints.size_alignment().reset();

  constraints.min_bytes_per_row() = 100;
  EXPECT_EQ(100u, ImageFormatMinimumRowBytesChecked(constraints, 10).ValueOrDie());
  constraints.min_bytes_per_row().reset();

  constraints.max_bytes_per_row() = 39;
  EXPECT_FALSE(ImageFormatMinimumRowBytesChecked(constraints, 10).IsValid());
  constraints.max_bytes_per_row().reset();

  constraints.bytes_per_row_divisor() = 64;
  EXPECT_EQ(64u, ImageFormatMinimumRowBytesChecked(constraints, 10).ValueOrDie());
  constraints.bytes_per_row_divisor().reset();

  constraints.color_spaces() = {ColorSpace::kRec709};
  auto with_color_space = ImageConstraintsToFormat(constraints, 10, 12);
  ASSERT_TRUE(with_color_space.is_ok());
  EXPECT_EQ(ColorSpace::kRec709, with_color_space.value().color_space());
  constraints.color_spaces().reset();

  constraints.pixel_format() = PixelFormat::kB8G8R8;
  EXPECT_EQ(30u, ImageFormatMinimumRowBytesChecked(constraints, 10).ValueOrDie());

  constraints.pixel_format_modifier() = PixelFormatModifier::kArmAfbc16X16;
  EXPECT_FALSE(ImageFormatMinimumRowBytesChecked(constraints, 10).IsValid());
}

TEST(ImageFormatFields, ImageFormatWithAllFields) {
  // Fields that layout functions don't use are ignored.
  fuchsia_images2::ImageFormat image_format;
  image_format.pixel_format() = PixelFormat::kNv12;
  image_format.pixel_format_modifier() = PixelFormatModifier::kLinear;
  image_format.color_space() = ColorSpace::kRec709;
  image_format.size() = {64, 64};
  image_format.bytes_per_row() = 64;
  image_format.display_rect() = {1, 2, 60, 58};
  image_format.valid_size() = {62, 62};
  image_format.pixel_aspect_ratio() = {1, 1};
  EXPECT_EQ(64u * 64u * 3 / 2, ImageFormatImageSize(image_format));
  EXPECT_EQ(64u * 64u, ImageFormatPlaneByteOffsetChecked(image_format, 1).ValueOrDie());
  EXPECT_EQ(64u, ImageFormatPlaneRowBytesChecked(image_format, 1).ValueOrDie());
}

}  // namespace
