// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Bidirectional conversion helpers between `fuchsia.sysmem` (v1) and
//! `fuchsia.sysmem2` / `fuchsia.images2` (v2) FIDL types, plus v2 handle-cloning
//! and error-translation utilities.

use bind_fuchsia_amlogic_platform_sysmem_heap as amlogic_heap;
use bind_fuchsia_goldfish_platform_sysmem_heap as goldfish_heap;
use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use log::warn;
use thiserror::Error;

/// Error returned when converting between `fuchsia.sysmem` (v1) and
/// `fuchsia.sysmem2` / `fuchsia.images2` (v2) types fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ConversionError {
    /// A required FIDL table field was `None`.
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    /// A fixed-size v1 array count exceeded its FIDL maximum bound.
    #[error("array count {count} exceeds maximum {max} for {field}")]
    CountExceedsMax { field: &'static str, count: usize, max: usize },
    /// A v2 `u64` field (other than `u64::MAX`) did not fit in a v1 `u32`.
    #[error("v2 field `{field}` value {value} is too large for v1 u32")]
    ValueTooLargeForV1 { field: &'static str, value: u64 },
    /// A v1 `layers` field exceeded 1.
    #[error("unsupported v1 layers value {0} (must be 0 or 1)")]
    UnsupportedLayers(u32),
    /// Exactly one of a paired width/height required-dimension field was zero.
    #[error("{field_a} and {field_b} must both be set or both be zero")]
    MismatchedRequiredDimension { field_a: &'static str, field_b: &'static str },
    /// A v2 heap type bind string has no corresponding v1 `HeapType` enum variant.
    #[error("unrecognized heap type for v1 conversion: {0}")]
    UnrecognizedHeapType(String),
    /// A v2 heap carried a non-zero `id`, which v1 cannot represent.
    #[error("v2 heap id {0} != 0 cannot be represented in v1")]
    NonZeroHeapId(u64),
    /// A v2 `PixelFormat` variant has no v1 `PixelFormatType` equivalent.
    #[error("v2 pixel format {0:?} cannot be represented in v1")]
    UnsupportedPixelFormatForV1(fimages2::PixelFormat),
    /// A v2 `ColorSpace` variant has no v1 `ColorSpaceType` equivalent.
    #[error("v2 color space {0:?} cannot be represented in v1")]
    UnsupportedColorSpaceForV1(fimages2::ColorSpace),
    /// A v2 `CoherencyDomain` variant has no v1 `CoherencyDomain` equivalent.
    #[error("v2 coherency domain {0:?} cannot be represented in v1")]
    UnsupportedCoherencyDomainForV1(fsysmem2::CoherencyDomain),
    /// A v2 `display_rect` had a non-zero `(x, y)` origin, which v1 cannot represent.
    #[error("v2 display_rect origin ({x}, {y}) != (0, 0) cannot be represented in v1")]
    NonZeroDisplayRectOrigin { x: u32, y: u32 },
    /// A v2 `pad_beyond_image_size_bytes` field was non-zero, which v1 cannot represent.
    #[error("v2 pad_beyond_image_size_bytes ({0}) != 0 cannot be represented in v1")]
    NonZeroPadBeyondImageSize(u64),
    /// A v2 `pad_for_block_size` field was not `(1, 1)`, which v1 cannot represent.
    #[error("v2 pad_for_block_size ({width}, {height}) != (1, 1) cannot be represented in v1")]
    NonTrivialPadForBlockSize { width: u32, height: u32 },
}

/// Convenience result alias for fallible v1 <-> v2 conversions returning [`ConversionError`].
pub type ConversionResult<T> = std::result::Result<T, ConversionError>;

// LINT.IfChange(pixel_format_and_modifier_from)
/// Extracts a [`fsysmem2::PixelFormatAndModifier`] from `constraints`, returning `None` if
/// `constraints.pixel_format` is `None`.
///
/// In v1 there is a `PixelFormat` FIDL struct combining pixel format and modifier. In v2 these are
/// separate fields on `ImageFormatConstraints` / `ImageFormat`; this helper bundles them together
/// (defaulting an absent modifier to [`fimages2::PixelFormatModifier::Linear`]).
// Intentional Rust adaptation: returns `Option` instead of panicking like C++'s `ZX_ASSERT` so
// callers can fallibly inspect unvalidated FIDL tables.
#[must_use]
pub fn pixel_format_and_modifier_from_constraints(
    constraints: &fsysmem2::ImageFormatConstraints,
) -> Option<fsysmem2::PixelFormatAndModifier> {
    let pixel_format = constraints.pixel_format?;
    let pixel_format_modifier =
        constraints.pixel_format_modifier.unwrap_or(fimages2::PixelFormatModifier::Linear);
    Some(fsysmem2::PixelFormatAndModifier { pixel_format, pixel_format_modifier })
}

/// Extracts a [`fsysmem2::PixelFormatAndModifier`] from `image_format`, returning `None` if
/// `image_format.pixel_format` is `None`.
// Intentional Rust adaptation: returns `Option` instead of panicking like C++'s `ZX_ASSERT` so
// callers can fallibly inspect unvalidated FIDL tables.
#[must_use]
pub fn pixel_format_and_modifier_from_image_format(
    image_format: &fimages2::ImageFormat,
) -> Option<fsysmem2::PixelFormatAndModifier> {
    let pixel_format = image_format.pixel_format?;
    let pixel_format_modifier =
        image_format.pixel_format_modifier.unwrap_or(fimages2::PixelFormatModifier::Linear);
    Some(fsysmem2::PixelFormatAndModifier { pixel_format, pixel_format_modifier })
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/include/lib/sysmem-version/sysmem-version.h:pixel_format_and_modifier_from)

/// Converts a v1 flat-struct numeric `u32` field (where `0` means unset) to an optional v2 field.
fn non_zero_u32(value: u32) -> Option<u32> {
    (value != 0).then_some(value)
}

/// Converts a v1 flat-struct numeric `u32` field (where `0` means unset) to a widened
/// `Option<u64>`.
fn non_zero_u32_to_u64(value: u32) -> Option<u64> {
    (value != 0).then(|| u64::from(value))
}

/// Converts a v1 flat-struct numeric `u64` field (where `0` means unset) to an optional v2 field.
fn non_zero_u64(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

/// Converts an `Option<u64>` v2 field into a narrower `u32` v1 field.
///
/// `None` maps to `0`. `Some(u64::MAX)` saturates to `u32::MAX` (preserving the "unlimited"
/// sentinel across versions). Any other value exceeding `u32::MAX` fails conversion.
fn v1_u32_from_v2_u64(field: &'static str, value: Option<u64>) -> ConversionResult<u32> {
    let Some(value) = value else {
        return Ok(0);
    };
    if value == u64::MAX {
        return Ok(u32::MAX);
    }
    u32::try_from(value).map_err(|_| {
        warn!("V2 field value too large for V1: {field} {value}");
        ConversionError::ValueTooLargeForV1 { field, value }
    })
}

///////////////////////
// V2 Copy/Move from V1
///////////////////////
//
// Value types without handles use `*_copy_from_*` (taking `&T`); resource types containing
// Zircon handles use `*_move_from_*` (taking `T` by value to transfer handle ownership without
// duplicating handles).

// LINT.IfChange(v2_from_v1_heap_type)
/// Converts a v1 [`fsysmem::HeapType`] to its v2 bind-string heap type name.
#[must_use]
pub fn v2_copy_from_v1_heap_type(heap_type: fsysmem::HeapType) -> &'static str {
    match heap_type {
        fsysmem::HeapType::SystemRam => sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
        fsysmem::HeapType::AmlogicSecure => amlogic_heap::HEAP_TYPE_SECURE,
        fsysmem::HeapType::AmlogicSecureVdec => amlogic_heap::HEAP_TYPE_SECURE_VDEC,
        fsysmem::HeapType::GoldfishDeviceLocal => goldfish_heap::HEAP_TYPE_DEVICE_LOCAL,
        fsysmem::HeapType::GoldfishHostVisible => goldfish_heap::HEAP_TYPE_HOST_VISIBLE,
        fsysmem::HeapType::Framebuffer => sysmem_heap::HEAP_TYPE_FRAMEBUFFER,
    }
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_from_v1_heap_type)

// LINT.IfChange(v2_from_v1_pixel_format_type_and_modifier)
/// Converts a v1 [`fsysmem::PixelFormatType`] to [`fimages2::PixelFormat`].
///
/// For cases that also need to convey `pixel_format_modifier`, see
/// [`v2_copy_from_v1_pixel_format`]. The implied modifier when not provided or not set is
/// `FORMAT_MODIFIER_NONE` (aka `PixelFormatModifier::Linear`).
#[must_use]
pub fn v2_copy_from_v1_pixel_format_type(v1: fsysmem::PixelFormatType) -> fimages2::PixelFormat {
    fimages2::PixelFormat::from_primitive_allow_unknown(v1.into_primitive())
}

/// Converts a v1 raw `u64` pixel format modifier to [`fimages2::PixelFormatModifier`].
#[must_use]
pub fn v2_convert_from_v1_pixel_format_modifier(
    v1_pixel_format_modifier: u64,
) -> fimages2::PixelFormatModifier {
    if v1_pixel_format_modifier == fsysmem::FORMAT_MODIFIER_GOOGLE_GOLDFISH_OPTIMAL {
        return fimages2::PixelFormatModifier::GoogleGoldfishOptimal;
    }
    fimages2::PixelFormatModifier::from_primitive_allow_unknown(v1_pixel_format_modifier)
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_from_v1_pixel_format_type_and_modifier)

// LINT.IfChange(v2_from_v1_pixel_format_and_color_space)
/// Converts a v1 [`fsysmem::PixelFormat`] to [`fsysmem2::PixelFormatAndModifier`].
#[must_use]
pub fn v2_copy_from_v1_pixel_format(v1: &fsysmem::PixelFormat) -> fsysmem2::PixelFormatAndModifier {
    let pixel_format = v2_copy_from_v1_pixel_format_type(v1.type_);
    let pixel_format_modifier = if v1.has_format_modifier {
        v2_convert_from_v1_pixel_format_modifier(v1.format_modifier.value)
    } else {
        fimages2::PixelFormatModifier::Linear
    };
    fsysmem2::PixelFormatAndModifier { pixel_format, pixel_format_modifier }
}

/// Converts a v1 [`fsysmem::ColorSpace`] to [`fimages2::ColorSpace`].
#[must_use]
pub fn v2_copy_from_v1_color_space(v1: &fsysmem::ColorSpace) -> fimages2::ColorSpace {
    fimages2::ColorSpace::from_primitive_allow_unknown(v1.type_.into_primitive())
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_from_v1_pixel_format_and_color_space)

// LINT.IfChange(v2_from_v1_arrays)
/// Converts the first `v1_count` entries of a v1 permitted-heaps array to v2 [`fsysmem2::Heap`]s.
fn v2_copy_from_v1_heap_permitted_array(
    v1_heaps: &[fsysmem::HeapType],
    v1_count: u32,
) -> ConversionResult<Vec<fsysmem2::Heap>> {
    debug_assert!(v1_count > 0);
    let count = v1_count as usize;
    if count > v1_heaps.len() {
        warn!("v1_count > v1_heaps.len() - v1_count: {v1_count} len: {}", v1_heaps.len());
        return Err(ConversionError::CountExceedsMax {
            field: "heap_permitted",
            count,
            max: v1_heaps.len(),
        });
    }
    let mut v2_heaps = Vec::with_capacity(count);
    for &heap_type in &v1_heaps[..count] {
        v2_heaps.push(make_heap(v2_copy_from_v1_heap_type(heap_type), 0));
    }
    Ok(v2_heaps)
}

/// Converts the first `v1_count` entries of a v1 color-spaces array to v2 [`fimages2::ColorSpace`]s.
fn v2_copy_from_v1_color_space_array(
    v1_color_spaces: &[fsysmem::ColorSpace],
    v1_count: u32,
) -> ConversionResult<Vec<fimages2::ColorSpace>> {
    debug_assert!(v1_count > 0);
    let count = v1_count as usize;
    if count > v1_color_spaces.len() {
        warn!(
            "v1_count > v1_color_spaces.len() - v1_count: {v1_count} len: {}",
            v1_color_spaces.len()
        );
        return Err(ConversionError::CountExceedsMax {
            field: "color_space",
            count,
            max: v1_color_spaces.len(),
        });
    }
    Ok(v1_color_spaces[..count].iter().map(v2_copy_from_v1_color_space).collect())
}

/// Converts the first `v1_count` entries of a v1 `ImageFormatConstraints` array to v2.
fn v2_copy_from_v1_image_format_constraints_array(
    v1_constraints: &[fsysmem::ImageFormatConstraints],
    v1_count: u32,
) -> ConversionResult<Vec<fsysmem2::ImageFormatConstraints>> {
    debug_assert!(v1_count > 0);
    let count = v1_count as usize;
    if count > v1_constraints.len() {
        warn!(
            "v1_count > v1_constraints.len() - v1_count: {v1_count} len: {}",
            v1_constraints.len()
        );
        return Err(ConversionError::CountExceedsMax {
            field: "image_format_constraints",
            count,
            max: v1_constraints.len(),
        });
    }
    let mut v2_constraints = Vec::with_capacity(count);
    for entry in &v1_constraints[..count] {
        v2_constraints.push(v2_copy_from_v1_image_format_constraints(entry)?);
    }
    Ok(v2_constraints)
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_from_v1_arrays)

// LINT.IfChange(v2_from_v1_conversions)
/// Converts a v1 [`fsysmem::ImageFormatConstraints`] to [`fsysmem2::ImageFormatConstraints`].
pub fn v2_copy_from_v1_image_format_constraints(
    v1: &fsysmem::ImageFormatConstraints,
) -> ConversionResult<fsysmem2::ImageFormatConstraints> {
    let v2_pixel_format = v2_copy_from_v1_pixel_format(&v1.pixel_format);

    let color_spaces = if v1.color_spaces_count != 0 {
        Some(v2_copy_from_v1_color_space_array(&v1.color_space, v1.color_spaces_count)?)
    } else {
        None
    };

    let min_size = if v1.min_coded_width != 0 || v1.min_coded_height != 0 {
        Some(fmath::SizeU { width: v1.min_coded_width, height: v1.min_coded_height })
    } else {
        None
    };

    let max_size = if v1.max_coded_width != 0 || v1.max_coded_height != 0 {
        Some(fmath::SizeU { width: v1.max_coded_width, height: v1.max_coded_height })
    } else {
        None
    };

    // v2 ImageFormatConstraints intentionally doesn't have the layers field. In practice this v1
    // field is always either 0 implying a default of 1, or 1.
    if v1.layers > 1 {
        warn!("v1.layers > 1");
        return Err(ConversionError::UnsupportedLayers(v1.layers));
    }

    let size_alignment = if v1.coded_width_divisor != 0 || v1.coded_height_divisor != 0 {
        Some(fmath::SizeU {
            width: 1.max(v1.coded_width_divisor),
            height: 1.max(v1.coded_height_divisor),
        })
    } else {
        None
    };

    let display_rect_alignment = if v1.display_width_divisor != 0 || v1.display_height_divisor != 0
    {
        Some(fmath::SizeU {
            width: 1.max(v1.display_width_divisor),
            height: 1.max(v1.display_height_divisor),
        })
    } else {
        None
    };

    let required_min_size = if v1.required_min_coded_width != 0 || v1.required_min_coded_height != 0
    {
        if v1.required_min_coded_width == 0 || v1.required_min_coded_height == 0 {
            warn!(
                "required_min_coded_width and required_min_coded_height must both be set \
                 or both be un-set"
            );
            return Err(ConversionError::MismatchedRequiredDimension {
                field_a: "required_min_coded_width",
                field_b: "required_min_coded_height",
            });
        }
        Some(fmath::SizeU {
            width: v1.required_min_coded_width,
            height: v1.required_min_coded_height,
        })
    } else {
        None
    };

    let required_max_size = if v1.required_max_coded_width != 0 || v1.required_max_coded_height != 0
    {
        if v1.required_max_coded_width == 0 || v1.required_max_coded_height == 0 {
            warn!(
                "required_max_coded_width and required_max_coded_height must both be set \
                 or both be un-set"
            );
            return Err(ConversionError::MismatchedRequiredDimension {
                field_a: "required_max_coded_width",
                field_b: "required_max_coded_height",
            });
        }
        Some(fmath::SizeU {
            width: v1.required_max_coded_width,
            height: v1.required_max_coded_height,
        })
    } else {
        None
    };

    Ok(fsysmem2::ImageFormatConstraints {
        pixel_format: Some(v2_pixel_format.pixel_format),
        pixel_format_modifier: Some(v2_pixel_format.pixel_format_modifier),
        color_spaces,
        min_size,
        max_size,
        min_bytes_per_row: non_zero_u32(v1.min_bytes_per_row),
        max_bytes_per_row: non_zero_u32(v1.max_bytes_per_row),
        max_width_times_height: non_zero_u32_to_u64(v1.max_coded_width_times_coded_height),
        size_alignment,
        display_rect_alignment,
        required_min_size,
        required_max_size,
        bytes_per_row_divisor: non_zero_u32(v1.bytes_per_row_divisor),
        start_offset_divisor: non_zero_u32(v1.start_offset_divisor),
        ..Default::default()
    })
}

/// Converts a v1 [`fsysmem::BufferUsage`] to [`fsysmem2::BufferUsage`].
#[must_use]
pub fn v2_copy_from_v1_buffer_usage(v1: &fsysmem::BufferUsage) -> fsysmem2::BufferUsage {
    fsysmem2::BufferUsage {
        none: non_zero_u32(v1.none),
        cpu: non_zero_u32(v1.cpu),
        vulkan: non_zero_u32(v1.vulkan),
        display: non_zero_u32(v1.display),
        video: non_zero_u32(v1.video),
        ..Default::default()
    }
}

/// Converts a v1 [`fsysmem::BufferMemoryConstraints`] to [`fsysmem2::BufferMemoryConstraints`].
pub fn v2_copy_from_v1_buffer_memory_constraints(
    v1: &fsysmem::BufferMemoryConstraints,
) -> ConversionResult<fsysmem2::BufferMemoryConstraints> {
    let permitted_heaps = if v1.heap_permitted_count != 0 {
        Some(v2_copy_from_v1_heap_permitted_array(&v1.heap_permitted, v1.heap_permitted_count)?)
    } else {
        None
    };

    // All bool fields in v1 flat structs are always populated in v2 regardless of `false` vs
    // `true` (unlike numeric fields where `0` maps to `None`).
    Ok(fsysmem2::BufferMemoryConstraints {
        min_size_bytes: non_zero_u32_to_u64(v1.min_size_bytes),
        max_size_bytes: non_zero_u32_to_u64(v1.max_size_bytes),
        physically_contiguous_required: Some(v1.physically_contiguous_required),
        secure_required: Some(v1.secure_required),
        ram_domain_supported: Some(v1.ram_domain_supported),
        cpu_domain_supported: Some(v1.cpu_domain_supported),
        inaccessible_domain_supported: Some(v1.inaccessible_domain_supported),
        permitted_heaps,
        ..Default::default()
    })
}

/// Converts an optional v1 [`fsysmem::BufferCollectionConstraints`] to
/// [`fsysmem2::BufferCollectionConstraints`].
///
/// If `v1` is `None`, returns `Ok(BufferCollectionConstraints::default())` (an empty v2 table).
pub fn v2_copy_from_v1_buffer_collection_constraints(
    v1: Option<&fsysmem::BufferCollectionConstraints>,
) -> ConversionResult<fsysmem2::BufferCollectionConstraints> {
    let Some(v1) = v1 else {
        return Ok(fsysmem2::BufferCollectionConstraints::default());
    };

    // This sets usage regardless of whether the client set any usage bits within usage. That's
    // checked later (regardless of v1 or v2 client). If a v1 client said !has_constraints, the
    // caller passes `None` above and usage remains un-set so that the v2 constraints table is
    // empty overall.
    let usage = Some(v2_copy_from_v1_buffer_usage(&v1.usage));

    let buffer_memory_constraints = if v1.has_buffer_memory_constraints {
        Some(v2_copy_from_v1_buffer_memory_constraints(&v1.buffer_memory_constraints)?)
    } else {
        None
    };

    let image_format_constraints = if v1.image_format_constraints_count != 0 {
        Some(v2_copy_from_v1_image_format_constraints_array(
            &v1.image_format_constraints,
            v1.image_format_constraints_count,
        )?)
    } else {
        None
    };

    Ok(fsysmem2::BufferCollectionConstraints {
        usage,
        min_buffer_count_for_camping: non_zero_u32(v1.min_buffer_count_for_camping),
        min_buffer_count_for_dedicated_slack: non_zero_u32(v1.min_buffer_count_for_dedicated_slack),
        min_buffer_count_for_shared_slack: non_zero_u32(v1.min_buffer_count_for_shared_slack),
        min_buffer_count: non_zero_u32(v1.min_buffer_count),
        max_buffer_count: non_zero_u32(v1.max_buffer_count),
        buffer_memory_constraints,
        image_format_constraints,
        ..Default::default()
    })
}

/// Converts a v1 [`fsysmem::ImageFormat2`] to [`fimages2::ImageFormat`].
pub fn v2_copy_from_v1_image_format(
    v1: &fsysmem::ImageFormat2,
) -> ConversionResult<fimages2::ImageFormat> {
    if v1.layers > 1 {
        warn!("v1.layers > 1");
        return Err(ConversionError::UnsupportedLayers(v1.layers));
    }

    let v2_pixel_format = v2_copy_from_v1_pixel_format(&v1.pixel_format);
    let pixel_format_modifier =
        v1.pixel_format.has_format_modifier.then_some(v2_pixel_format.pixel_format_modifier);

    // V2 is more expressive in these fields, so the conversion is intentionally asymmetric.
    //
    // The coded_width and coded_height may or may not actually be the "valid" pixels from a video
    // decoder. V2 allows us to be more precise here. Since output from a video decoder will
    // _typically_ have size == valid_size, and because coded_width,coded_height is documented
    // to be the valid non-padding actual pixels, which can include some that are outside the
    // display_rect, we go ahead and place coded_width,coded_height in valid_size as well as in
    // size. The ability to be more precise here in V2 is one of the reasons to switch to V2.
    // V1 lacks any way to specify the UV plane offset separately from the coded_height, so there
    // can be situations in which coded_height is artificially larger than valid_size.height as
    // the only way to make the UV offset correct, which sacrifices the ability to specify the real
    // valid_size.height (in the V1 struct; in V2 it's conveyed separately).
    let coded_size = fmath::SizeU { width: v1.coded_width, height: v1.coded_height };

    let pixel_aspect_ratio = v1.has_pixel_aspect_ratio.then_some(fmath::SizeU {
        width: v1.pixel_aspect_ratio_width,
        height: v1.pixel_aspect_ratio_height,
    });

    Ok(fimages2::ImageFormat {
        pixel_format: Some(v2_pixel_format.pixel_format),
        pixel_format_modifier,
        color_space: Some(v2_copy_from_v1_color_space(&v1.color_space)),
        size: Some(coded_size),
        bytes_per_row: non_zero_u32(v1.bytes_per_row),
        display_rect: Some(fmath::RectU {
            x: 0,
            y: 0,
            width: v1.display_width,
            height: v1.display_height,
        }),
        valid_size: Some(coded_size),
        pixel_aspect_ratio,
        ..Default::default()
    })
}

/// Converts a v1 [`fsysmem::BufferMemorySettings`] to [`fsysmem2::BufferMemorySettings`].
#[must_use]
pub fn v2_copy_from_v1_buffer_memory_settings(
    v1: &fsysmem::BufferMemorySettings,
) -> fsysmem2::BufferMemorySettings {
    // In v1 flat structs, enum value 0 (`Cpu`) leaves the optional v2 field unset, while non-zero
    // values populate it.
    let coherency_domain = (v1.coherency_domain.into_primitive() != 0).then(|| {
        fsysmem2::CoherencyDomain::from_primitive_allow_unknown(
            v1.coherency_domain.into_primitive(),
        )
    });

    // v1 HeapType can only refer to singleton heaps (id = 0).
    let heap = Some(make_heap(v2_copy_from_v1_heap_type(v1.heap), 0));

    fsysmem2::BufferMemorySettings {
        size_bytes: non_zero_u32_to_u64(v1.size_bytes),
        is_physically_contiguous: Some(v1.is_physically_contiguous),
        is_secure: Some(v1.is_secure),
        coherency_domain,
        heap,
        ..Default::default()
    }
}

/// Converts a v1 [`fsysmem::SingleBufferSettings`] to [`fsysmem2::SingleBufferSettings`].
pub fn v2_copy_from_v1_single_buffer_settings(
    v1: &fsysmem::SingleBufferSettings,
) -> ConversionResult<fsysmem2::SingleBufferSettings> {
    let buffer_settings = Some(v2_copy_from_v1_buffer_memory_settings(&v1.buffer_settings));
    let image_format_constraints = if v1.has_image_format_constraints {
        Some(v2_copy_from_v1_image_format_constraints(&v1.image_format_constraints)?)
    } else {
        None
    };
    Ok(fsysmem2::SingleBufferSettings {
        buffer_settings,
        image_format_constraints,
        ..Default::default()
    })
}

/// Moves a v1 [`fsysmem::VmoBuffer`] into a v2 [`fsysmem2::VmoBuffer`].
#[must_use]
pub fn v2_move_from_v1_vmo_buffer(v1: fsysmem::VmoBuffer) -> fsysmem2::VmoBuffer {
    let vmo = v1.vmo.filter(|vmo| !vmo.is_invalid());
    fsysmem2::VmoBuffer {
        vmo,
        vmo_usable_start: non_zero_u64(v1.vmo_usable_start),
        ..Default::default()
    }
}

/// Moves a v1 [`fsysmem::BufferCollectionInfo2`] into a v2 [`fsysmem2::BufferCollectionInfo`].
pub fn v2_move_from_v1_buffer_collection_info(
    v1: fsysmem::BufferCollectionInfo2,
) -> ConversionResult<fsysmem2::BufferCollectionInfo> {
    let settings = Some(v2_copy_from_v1_single_buffer_settings(&v1.settings)?);
    let count = v1.buffer_count as usize;
    if count > v1.buffers.len() {
        return Err(ConversionError::CountExceedsMax {
            field: "buffers",
            count,
            max: v1.buffers.len(),
        });
    }
    let buffers = if count != 0 {
        Some(v1.buffers.into_iter().take(count).map(v2_move_from_v1_vmo_buffer).collect())
    } else {
        None
    };
    Ok(fsysmem2::BufferCollectionInfo { settings, buffers, ..Default::default() })
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_from_v1_conversions)

///////////////////////
// V1 Copy/Move from V2
///////////////////////

// LINT.IfChange(v1_from_v2_heap_type)
/// Converts a v2 bind-string heap type name to a v1 [`fsysmem::HeapType`].
pub fn v1_copy_from_v2_heap_type(heap_type: &str) -> ConversionResult<fsysmem::HeapType> {
    match heap_type {
        sysmem_heap::HEAP_TYPE_SYSTEM_RAM => Ok(fsysmem::HeapType::SystemRam),
        amlogic_heap::HEAP_TYPE_SECURE => Ok(fsysmem::HeapType::AmlogicSecure),
        amlogic_heap::HEAP_TYPE_SECURE_VDEC => Ok(fsysmem::HeapType::AmlogicSecureVdec),
        goldfish_heap::HEAP_TYPE_DEVICE_LOCAL => Ok(fsysmem::HeapType::GoldfishDeviceLocal),
        goldfish_heap::HEAP_TYPE_HOST_VISIBLE => Ok(fsysmem::HeapType::GoldfishHostVisible),
        sysmem_heap::HEAP_TYPE_FRAMEBUFFER => Ok(fsysmem::HeapType::Framebuffer),
        _ => Err(ConversionError::UnrecognizedHeapType(heap_type.to_string())),
    }
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v1_from_v2_heap_type)

// LINT.IfChange(v1_from_v2_pixel_format_modifier)
/// Converts a v2 [`fimages2::PixelFormatModifier`] to its v1 raw `u64` modifier value.
#[must_use]
pub fn v1_convert_from_v2_pixel_format_modifier(
    v2_pixel_format_modifier: fimages2::PixelFormatModifier,
) -> u64 {
    if v2_pixel_format_modifier == fimages2::PixelFormatModifier::GoogleGoldfishOptimal {
        return fsysmem::FORMAT_MODIFIER_GOOGLE_GOLDFISH_OPTIMAL;
    }
    v2_pixel_format_modifier.into_primitive()
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v1_from_v2_pixel_format_modifier)

// LINT.IfChange(v1_from_v2_conversions)
/// Converts a v2 [`fimages2::PixelFormat`] to a v1 [`fsysmem::PixelFormatType`].
///
/// For cases that also need to convey `pixel_format_modifier`, see
/// [`v1_copy_from_v2_pixel_format`]. When `pixel_format_modifier` is not provided/set, the implied
/// modifier is `FORMAT_MODIFIER_NONE` (aka [`fimages2::PixelFormatModifier::Linear`]). Returns an
/// error if `v2` is a v2-only or unknown pixel format that has no valid v1 `PixelFormatType`
/// discriminant.
pub fn v1_copy_from_v2_pixel_format_type(
    v2: fimages2::PixelFormat,
) -> ConversionResult<fsysmem::PixelFormatType> {
    fsysmem::PixelFormatType::from_primitive(v2.into_primitive())
        .ok_or(ConversionError::UnsupportedPixelFormatForV1(v2))
}

/// Converts a v2 [`fsysmem2::PixelFormatAndModifier`] to a v1 [`fsysmem::PixelFormat`].
pub fn v1_copy_from_v2_pixel_format(
    v2: &fsysmem2::PixelFormatAndModifier,
) -> ConversionResult<fsysmem::PixelFormat> {
    Ok(fsysmem::PixelFormat {
        type_: v1_copy_from_v2_pixel_format_type(v2.pixel_format)?,
        has_format_modifier: true,
        format_modifier: fsysmem::FormatModifier {
            value: v1_convert_from_v2_pixel_format_modifier(v2.pixel_format_modifier),
        },
    })
}

/// Converts a v2 [`fimages2::ColorSpace`] to a v1 [`fsysmem::ColorSpace`].
pub fn v1_copy_from_v2_color_space(
    v2: fimages2::ColorSpace,
) -> ConversionResult<fsysmem::ColorSpace> {
    let type_ = fsysmem::ColorSpaceType::from_primitive(v2.into_primitive())
        .ok_or(ConversionError::UnsupportedColorSpaceForV1(v2))?;
    Ok(fsysmem::ColorSpace { type_ })
}

/// Returns a zero-initialized v1 [`fsysmem::ColorSpace`] (`Invalid`).
fn default_v1_color_space() -> fsysmem::ColorSpace {
    fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Invalid }
}

/// Returns a zero-initialized v1 [`fsysmem::PixelFormat`] (`Invalid`, no modifier).
fn default_v1_pixel_format() -> fsysmem::PixelFormat {
    fsysmem::PixelFormat {
        type_: fsysmem::PixelFormatType::Invalid,
        has_format_modifier: false,
        format_modifier: fsysmem::FormatModifier { value: 0 },
    }
}

/// Returns a zero-initialized v1 [`fsysmem::BufferUsage`].
fn default_v1_buffer_usage() -> fsysmem::BufferUsage {
    fsysmem::BufferUsage { none: 0, cpu: 0, vulkan: 0, display: 0, video: 0 }
}

/// Returns a zero-initialized v1 [`fsysmem::BufferMemoryConstraints`] (matching C++ wire `{}`
/// rather than `@allow_deprecated_struct_defaults`).
#[must_use]
pub fn default_v1_buffer_memory_constraints() -> fsysmem::BufferMemoryConstraints {
    fsysmem::BufferMemoryConstraints {
        min_size_bytes: 0,
        max_size_bytes: 0,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: false,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam;
            fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED as usize],
    }
}

/// Returns a zero-initialized v1 [`fsysmem::ImageFormatConstraints`].
#[must_use]
pub fn default_v1_image_format_constraints() -> fsysmem::ImageFormatConstraints {
    fsysmem::ImageFormatConstraints {
        pixel_format: default_v1_pixel_format(),
        color_spaces_count: 0,
        color_space: [default_v1_color_space();
            fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES as usize],
        min_coded_width: 0,
        max_coded_width: 0,
        min_coded_height: 0,
        max_coded_height: 0,
        min_bytes_per_row: 0,
        max_bytes_per_row: 0,
        max_coded_width_times_coded_height: 0,
        layers: 0,
        coded_width_divisor: 0,
        coded_height_divisor: 0,
        bytes_per_row_divisor: 0,
        start_offset_divisor: 0,
        display_width_divisor: 0,
        display_height_divisor: 0,
        required_min_coded_width: 0,
        required_max_coded_width: 0,
        required_min_coded_height: 0,
        required_max_coded_height: 0,
        required_min_bytes_per_row: 0,
        required_max_bytes_per_row: 0,
    }
}

/// Returns a zero-initialized v1 [`fsysmem::BufferCollectionConstraints`].
#[must_use]
pub fn default_v1_buffer_collection_constraints() -> fsysmem::BufferCollectionConstraints {
    fsysmem::BufferCollectionConstraints {
        usage: default_v1_buffer_usage(),
        min_buffer_count_for_camping: 0,
        min_buffer_count_for_dedicated_slack: 0,
        min_buffer_count_for_shared_slack: 0,
        min_buffer_count: 0,
        max_buffer_count: 0,
        has_buffer_memory_constraints: false,
        buffer_memory_constraints: default_v1_buffer_memory_constraints(),
        image_format_constraints_count: 0,
        image_format_constraints: [default_v1_image_format_constraints();
            fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize],
    }
}

/// Returns a zero-initialized v1 [`fsysmem::BufferCollectionInfo2`] suitable for v1 error replies.
#[must_use]
pub fn default_v1_buffer_collection_info() -> fsysmem::BufferCollectionInfo2 {
    fsysmem::BufferCollectionInfo2 {
        buffer_count: 0,
        settings: fsysmem::SingleBufferSettings {
            buffer_settings: fsysmem::BufferMemorySettings {
                size_bytes: 0,
                is_physically_contiguous: false,
                is_secure: false,
                coherency_domain: fsysmem::CoherencyDomain::Cpu,
                heap: fsysmem::HeapType::SystemRam,
            },
            has_image_format_constraints: false,
            image_format_constraints: default_v1_image_format_constraints(),
        },
        buffers: std::array::from_fn(|_| fsysmem::VmoBuffer { vmo: None, vmo_usable_start: 0 }),
    }
}

/// Converts a v2 [`fsysmem2::BufferUsage`] to a v1 [`fsysmem::BufferUsage`].
#[must_use]
pub fn v1_copy_from_v2_buffer_usage(v2: &fsysmem2::BufferUsage) -> fsysmem::BufferUsage {
    fsysmem::BufferUsage {
        none: v2.none.unwrap_or(0),
        cpu: v2.cpu.unwrap_or(0),
        vulkan: v2.vulkan.unwrap_or(0),
        display: v2.display.unwrap_or(0),
        video: v2.video.unwrap_or(0),
    }
}

/// Converts a v2 [`fsysmem2::BufferMemoryConstraints`] to a v1
/// [`fsysmem::BufferMemoryConstraints`].
pub fn v1_copy_from_v2_buffer_memory_constraints(
    v2: &fsysmem2::BufferMemoryConstraints,
) -> ConversionResult<fsysmem::BufferMemoryConstraints> {
    let min_size_bytes = v1_u32_from_v2_u64("min_size_bytes", v2.min_size_bytes)?;
    let max_size_bytes = v1_u32_from_v2_u64("max_size_bytes", v2.max_size_bytes)?;
    if let Some(permitted_heaps) = &v2.permitted_heaps {
        let max = fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED as usize;
        if permitted_heaps.len() > max {
            warn!(
                "v2 permitted_heaps count > v1 MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED"
            );
            return Err(ConversionError::CountExceedsMax {
                field: "permitted_heaps",
                count: permitted_heaps.len(),
                max,
            });
        }
    }

    let mut v1 = default_v1_buffer_memory_constraints();
    v1.min_size_bytes = min_size_bytes;
    v1.max_size_bytes = max_size_bytes;
    v1.physically_contiguous_required = v2.physically_contiguous_required.unwrap_or(false);
    v1.secure_required = v2.secure_required.unwrap_or(false);
    v1.ram_domain_supported = v2.ram_domain_supported.unwrap_or(false);
    v1.cpu_domain_supported = v2.cpu_domain_supported.unwrap_or(false);
    v1.inaccessible_domain_supported = v2.inaccessible_domain_supported.unwrap_or(false);

    if let Some(permitted_heaps) = &v2.permitted_heaps {
        v1.heap_permitted_count = permitted_heaps.len() as u32;
        for (i, heap) in permitted_heaps.iter().enumerate() {
            let Some(heap_type) = heap.heap_type.as_deref() else {
                warn!("v2 heap_type not set");
                return Err(ConversionError::MissingField("heap.heap_type"));
            };
            if let Some(id) = heap.id
                && id != 0
            {
                warn!("v2 heap id != 0 can't convert to v1");
                return Err(ConversionError::NonZeroHeapId(id));
            }
            v1.heap_permitted[i] = v1_copy_from_v2_heap_type(heap_type).inspect_err(|_| {
                warn!("v2 heap_type failed conversion to v1: {heap_type}");
            })?;
        }
    }

    Ok(v1)
}

/// Converts a v2 [`fsysmem2::BufferCollectionConstraints`] to an optional v1
/// [`fsysmem::BufferCollectionConstraints`].
///
/// If `v2` is empty (all fields `None`), returns `Ok(None)`.
pub fn v1_copy_from_v2_buffer_collection_constraints(
    v2: &fsysmem2::BufferCollectionConstraints,
) -> ConversionResult<Option<fsysmem::BufferCollectionConstraints>> {
    if v2 == &fsysmem2::BufferCollectionConstraints::default() {
        return Ok(None);
    }

    if let Some(v2_ifc_list) = &v2.image_format_constraints {
        let max =
            fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize;
        if v2_ifc_list.len() > max {
            warn!(
                "v2 image_format_constraints count > v1 \
                 MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS"
            );
            return Err(ConversionError::CountExceedsMax {
                field: "image_format_constraints",
                count: v2_ifc_list.len(),
                max,
            });
        }
    }

    let usage =
        v2.usage.as_ref().map(v1_copy_from_v2_buffer_usage).unwrap_or_else(default_v1_buffer_usage);

    let (has_buffer_memory_constraints, buffer_memory_constraints) =
        if let Some(bmc) = &v2.buffer_memory_constraints {
            (true, v1_copy_from_v2_buffer_memory_constraints(bmc)?)
        } else {
            (false, default_v1_buffer_memory_constraints())
        };

    let mut image_format_constraints_count = 0u32;
    let mut image_format_constraints = [default_v1_image_format_constraints();
        fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize];
    if let Some(v2_ifc_list) = &v2.image_format_constraints {
        image_format_constraints_count = v2_ifc_list.len() as u32;
        for (i, ifc) in v2_ifc_list.iter().enumerate() {
            image_format_constraints[i] = v1_copy_from_v2_image_format_constraints(ifc)?;
        }
    }

    Ok(Some(fsysmem::BufferCollectionConstraints {
        usage,
        min_buffer_count_for_camping: v2.min_buffer_count_for_camping.unwrap_or(0),
        min_buffer_count_for_dedicated_slack: v2.min_buffer_count_for_dedicated_slack.unwrap_or(0),
        min_buffer_count_for_shared_slack: v2.min_buffer_count_for_shared_slack.unwrap_or(0),
        min_buffer_count: v2.min_buffer_count.unwrap_or(0),
        max_buffer_count: v2.max_buffer_count.unwrap_or(0),
        has_buffer_memory_constraints,
        buffer_memory_constraints,
        image_format_constraints_count,
        image_format_constraints,
    }))
}

/// Converts a v2 [`fsysmem2::BufferMemorySettings`] to a v1 [`fsysmem::BufferMemorySettings`].
///
/// `v2.heap` must be set with a v1-convertible `heap_type` and `id == Some(0)`.
pub fn v1_copy_from_v2_buffer_memory_settings(
    v2: &fsysmem2::BufferMemorySettings,
) -> ConversionResult<fsysmem::BufferMemorySettings> {
    let size_bytes = v1_u32_from_v2_u64("size_bytes", v2.size_bytes)?;
    let is_physically_contiguous = v2.is_physically_contiguous.unwrap_or(false);
    let is_secure = v2.is_secure.unwrap_or(false);
    let coherency_domain = match v2.coherency_domain {
        Some(cd) => fsysmem::CoherencyDomain::from_primitive(cd.into_primitive())
            .ok_or(ConversionError::UnsupportedCoherencyDomainForV1(cd))?,
        None => fsysmem::CoherencyDomain::Cpu,
    };

    let Some(heap) = &v2.heap else {
        return Err(ConversionError::MissingField("heap"));
    };
    let Some(heap_type) = heap.heap_type.as_deref() else {
        return Err(ConversionError::MissingField("heap.heap_type"));
    };
    let Some(heap_id) = heap.id else {
        return Err(ConversionError::MissingField("heap.id"));
    };
    if heap_id != 0 {
        // sysmem(1) doesn't have heap id so can't represent this.
        return Err(ConversionError::NonZeroHeapId(heap_id));
    }
    let heap = v1_copy_from_v2_heap_type(heap_type)?;

    Ok(fsysmem::BufferMemorySettings {
        size_bytes,
        is_physically_contiguous,
        is_secure,
        coherency_domain,
        heap,
    })
}

/// Converts a v2 [`fsysmem2::ImageFormatConstraints`] to a v1
/// [`fsysmem::ImageFormatConstraints`].
pub fn v1_copy_from_v2_image_format_constraints(
    v2: &fsysmem2::ImageFormatConstraints,
) -> ConversionResult<fsysmem::ImageFormatConstraints> {
    let Some(v2_pixel_format) = pixel_format_and_modifier_from_constraints(v2) else {
        warn!("v2.pixel_format is None");
        return Err(ConversionError::MissingField("pixel_format"));
    };
    let pixel_format = v1_copy_from_v2_pixel_format(&v2_pixel_format)?;
    if let Some(color_spaces) = &v2.color_spaces {
        let max = fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES as usize;
        if color_spaces.len() > max {
            warn!("v2.color_spaces.len() > MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES");
            return Err(ConversionError::CountExceedsMax {
                field: "color_spaces",
                count: color_spaces.len(),
                max,
            });
        }
    }

    let mut v1 = default_v1_image_format_constraints();
    v1.pixel_format = pixel_format;

    if let Some(color_spaces) = &v2.color_spaces {
        v1.color_spaces_count = color_spaces.len() as u32;
        for (i, &color_space) in color_spaces.iter().enumerate() {
            v1.color_space[i] = v1_copy_from_v2_color_space(color_space)?;
        }
    }

    if let Some(min_size) = v2.min_size {
        v1.min_coded_width = min_size.width;
        v1.min_coded_height = min_size.height;
    }
    if let Some(max_size) = v2.max_size {
        v1.max_coded_width = max_size.width;
        v1.max_coded_height = max_size.height;
    }

    v1.min_bytes_per_row = v2.min_bytes_per_row.unwrap_or(0);
    v1.max_bytes_per_row = v2.max_bytes_per_row.unwrap_or(0);
    // Preserve `fuchsia.sysmem/ImageFormatConstraints`'s `@allow_deprecated_struct_defaults`
    // (`0xFFFF_FFFF` for max area and `1` for alignment divisors) when unset in v2, matching C++
    // `V1CopyFromV2ImageFormatConstraints`.
    v1.max_coded_width_times_coded_height = if v2.max_width_times_height.is_some() {
        v1_u32_from_v2_u64("max_width_times_height", v2.max_width_times_height)?
    } else {
        u32::MAX
    };
    v1.layers = 1;

    if let Some(size_alignment) = v2.size_alignment {
        v1.coded_width_divisor = size_alignment.width;
        v1.coded_height_divisor = size_alignment.height;
    } else {
        v1.coded_width_divisor = 1;
        v1.coded_height_divisor = 1;
    }

    v1.bytes_per_row_divisor = v2.bytes_per_row_divisor.unwrap_or(0);
    v1.start_offset_divisor = v2.start_offset_divisor.unwrap_or(0);

    if let Some(display_rect_alignment) = v2.display_rect_alignment {
        v1.display_width_divisor = display_rect_alignment.width;
        v1.display_height_divisor = display_rect_alignment.height;
    } else {
        v1.display_width_divisor = 1;
        v1.display_height_divisor = 1;
    }

    if let Some(required_min_size) = v2.required_min_size {
        v1.required_min_coded_width = required_min_size.width;
        v1.required_min_coded_height = required_min_size.height;
    }

    if let Some(required_max_size) = v2.required_max_size {
        v1.required_max_coded_width = required_max_size.width;
        v1.required_max_coded_height = required_max_size.height;
    }

    // The v2.required_max_size_list is intentionally not converted here, as there is no v1
    // equivalent, unless the v2.required_max_size conversion above has already done all the
    // conversion that's relevant to this particular v2 data.
    //
    // In general the v1.required_max_coded_width/height don't mean the same thing, and trying to
    // convert the list to those two fields wouldn't guarantee that those two fields represent an
    // image size that can actually be allocated. So instead, we don't convert
    // v2.required_max_size_list here.
    //
    // Overall this means that if a client is providing constraints that get run through this
    // function, it'll lose the ability to specify required_max_size_list and may be forced to use
    // required_max_size instead despite that field being deprecated. In this case we should make
    // the data flow v2-clean instead of converting to v1 and back.
    //
    // A potential use of this function is to convert results from the sysmem2 connection to the
    // sysmem server into sysmem(1) ImageFormatConstraints for the caller to track in their own
    // data structures etc. When required_max_size_list comes back from the sysmem server, it's
    // generally not super critical for the client to have the required_max_size_list (in contrast
    // to sending to the sysmem server where it's more important).
    //
    // Because this is a fidelity loss, we detect if this particular v2 data represents additional
    // information beyond what is also in required_max_size, and if so, we output a warning, which
    // should be interpreted as a nudge to make the relevant data flow path v2-clean.
    //
    // These warnings should not be output when running sysmem-test-v1, since it only ever sends
    // v1-representable requests, so converting back to v1 is full fidelity since no other
    // participant ever added anything that's only representable in v2.
    if let Some(required_max_size_list) = &v2.required_max_size_list
        && !required_max_size_list.is_empty()
    {
        if required_max_size_list.len() > 1 {
            // Please consider moving whichever path is hitting this to be v2-clean.
            warn!("v2.required_max_size_list has more than one entry, which v1 can't represent");
        } else {
            let entry = required_max_size_list[0];
            if entry.width != v1.required_max_coded_width
                || entry.height != v1.required_max_coded_height
            {
                // Please consider moving whichever path is hitting this to be v2-clean.
                warn!("v2.required_max_size_list contains info not representable in v1");
            }
        }
    }

    if let Some(pad_beyond_image_size_bytes) = v2.pad_beyond_image_size_bytes
        && pad_beyond_image_size_bytes != 0
    {
        warn!(
            "v2.pad_beyond_image_size_bytes != 0 cannot be represented in v1 - \
             0x{pad_beyond_image_size_bytes:x} ({pad_beyond_image_size_bytes})"
        );
        return Err(ConversionError::NonZeroPadBeyondImageSize(pad_beyond_image_size_bytes));
    }

    if let Some(pad_for_block_size) = v2.pad_for_block_size
        && (pad_for_block_size.width != 1 || pad_for_block_size.height != 1)
    {
        warn!(
            "v2.pad_for_block_size != {{1, 1}} cannot be represented in v1 - {{{}, {}}}",
            pad_for_block_size.width, pad_for_block_size.height
        );
        return Err(ConversionError::NonTrivialPadForBlockSize {
            width: pad_for_block_size.width,
            height: pad_for_block_size.height,
        });
    }

    // V2 doesn't have these fields. A similar constraint, though not exactly the same, can be
    // achieved with required_min_size.width, required_max_size_list[n].width.
    v1.required_min_bytes_per_row = 0;
    v1.required_max_bytes_per_row = 0;

    Ok(v1)
}

/// Converts a v2 [`fimages2::ImageFormat`] to a v1 [`fsysmem::ImageFormat2`].
pub fn v1_copy_from_v2_image_format(
    v2: &fimages2::ImageFormat,
) -> ConversionResult<fsysmem::ImageFormat2> {
    let Some(v2_pixel_format) = pixel_format_and_modifier_from_image_format(v2) else {
        warn!("v2.pixel_format is None");
        return Err(ConversionError::MissingField("pixel_format"));
    };

    let mut pixel_format = v1_copy_from_v2_pixel_format(&v2_pixel_format)?;
    // Preserve round-trip "has" bit for pixel_format_modifier conversion from V1 to V2 and back.
    if v2.pixel_format_modifier.is_none() {
        pixel_format.has_format_modifier = false;
    }

    // The conversion is intentionally asymmetric, in that conversion from V2 to V1 loses the
    // ability to have valid_size different from size. The conversion is based mostly on typical
    // usage of V1 fields, and to a lesser extent, V1 field comments in the V1 FIDL file.
    //
    // Specifically, in typical usage, coded_width and coded_height are actually conveying
    // size.width and size.height, not valid_size.width and valid_size.height, because in V1,
    // coded_height being larger than the actual valid pixels height is the only way to indicate a
    // UV plane offset that's larger than the minimum required to hold the valid pixels. In
    // contrast to the height situation, re. width, both V1 and V2 have the ability to indicate
    // bytes_per_row separately from the width in pixels, so it's possible in V1 to indicate
    // coded_width * bytes per pixel substantially smaller than bytes_per_row. In other words, in
    // V1, for width, it's possible to indicate the amount of padding between valid pixels width
    // and bytes_per_row, so it's possible to convey both valid_size.width and a larger
    // bytes_per_row (with width converted to bytes for "larger" comparison purposes). In V1 this
    // can mean that coded_height is unnaturally larger than it "should be" per V1 doc comments
    // because it's the only way to indicate UV plane offset, while coded_width is the valid pixels
    // width as it "should be" per V1 doc comments. In V2 the situation is cleaned up by providing
    // a way to specify valid_size and size separately, both with width and height in pixels, and
    // retain bytes_per_row since that's still needed for formats like BGR24 (3 bytes per pixel but
    // fairly often 4 byte aligned row start offsets), where the row start alignment isn't a
    // multiple of the bytes per pixel * width in valid pixels.
    //
    // In practice, V1 coded_height is size.height, despite the V1 FIDL comments making it sound
    // like coded_height holds valid_size.height. Essentially, in V1 it's not actually possible to
    // convey the valid_size.height in all situations, as the coded_height is the only way to
    // specify the UV plane offset, so coded_height must be used to define the UV plane offset, not
    // the valid_size.height.
    //
    // In practice, V1 coded_width can be size.width (typically with little or no padding implied
    // by bytes_per_row) or can be valid_size.width (sometimes with a lot more padding implied by
    // bytes_per_row). In this V2 -> V1 conversion we choose to store V2 size.width in coded_width,
    // partly for consistency with coded_height being size.height, partly so that we're eliminating
    // both parts of valid_size instead of trying to keep only one part of it, and partly because
    // the more typical V1 usage is for coded_width and coded_height to store the size.width and
    // size.height (in contrast to splitting them and "leaning harder" on bytes_per_row), so we go
    // with that more typical V1 usage pattern here, despite some unfortunate mismatch with V1 FIDL
    // doc comments stemming from V1 limitations.
    let (coded_width, coded_height) = v2.size.map(|s| (s.width, s.height)).unwrap_or((0, 0));

    let (display_width, display_height) = if let Some(display_rect) = v2.display_rect {
        if display_rect.x != 0 || display_rect.y != 0 {
            warn!("v2.display_rect.x != 0 || v2.display_rect.y != 0 can't convert to v1");
            return Err(ConversionError::NonZeroDisplayRectOrigin {
                x: display_rect.x,
                y: display_rect.y,
            });
        }
        (display_rect.width, display_rect.height)
    } else {
        (0, 0)
    };

    let color_space = match v2.color_space {
        Some(cs) => v1_copy_from_v2_color_space(cs)?,
        None => default_v1_color_space(),
    };

    // Preserve `fuchsia.sysmem/ImageFormat_2`'s `@allow_deprecated_struct_defaults` (1:1) when
    // `v2.pixel_aspect_ratio` is unset, matching C++ `V1CopyFromV2ImageFormat`.
    let (has_pixel_aspect_ratio, pixel_aspect_ratio_width, pixel_aspect_ratio_height) =
        match v2.pixel_aspect_ratio {
            Some(sar) => (true, sar.width, sar.height),
            None => (false, 1, 1),
        };

    Ok(fsysmem::ImageFormat2 {
        pixel_format,
        coded_width,
        coded_height,
        bytes_per_row: v2.bytes_per_row.unwrap_or(0),
        display_width,
        display_height,
        layers: 1,
        color_space,
        has_pixel_aspect_ratio,
        pixel_aspect_ratio_width,
        pixel_aspect_ratio_height,
    })
}

/// Converts a v2 [`fsysmem2::SingleBufferSettings`] to a v1 [`fsysmem::SingleBufferSettings`].
pub fn v1_copy_from_v2_single_buffer_settings(
    v2: &fsysmem2::SingleBufferSettings,
) -> ConversionResult<fsysmem::SingleBufferSettings> {
    let Some(v2_buffer_settings) = &v2.buffer_settings else {
        return Err(ConversionError::MissingField("buffer_settings"));
    };
    let buffer_settings = v1_copy_from_v2_buffer_memory_settings(v2_buffer_settings)?;
    let (has_image_format_constraints, image_format_constraints) =
        if let Some(ifc) = &v2.image_format_constraints {
            (true, v1_copy_from_v2_image_format_constraints(ifc)?)
        } else {
            (false, default_v1_image_format_constraints())
        };
    Ok(fsysmem::SingleBufferSettings {
        buffer_settings,
        has_image_format_constraints,
        image_format_constraints,
    })
}

/// Moves a v2 [`fsysmem2::VmoBuffer`] into a v1 [`fsysmem::VmoBuffer`].
#[must_use]
pub fn v1_move_from_v2_vmo_buffer(v2: fsysmem2::VmoBuffer) -> fsysmem::VmoBuffer {
    let vmo = v2.vmo.filter(|vmo| !vmo.is_invalid());
    fsysmem::VmoBuffer { vmo, vmo_usable_start: v2.vmo_usable_start.unwrap_or(0) }
}

/// Moves a v2 [`fsysmem2::BufferCollectionInfo`] into a v1 [`fsysmem::BufferCollectionInfo2`].
pub fn v1_move_from_v2_buffer_collection_info(
    v2: fsysmem2::BufferCollectionInfo,
) -> ConversionResult<fsysmem::BufferCollectionInfo2> {
    if let Some(v2_buffers) = &v2.buffers {
        let max = fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS as usize;
        if v2_buffers.len() > max {
            warn!("v2.buffers.len() > MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS");
            return Err(ConversionError::CountExceedsMax {
                field: "buffers",
                count: v2_buffers.len(),
                max,
            });
        }
    }

    let Some(v2_settings) = &v2.settings else {
        return Err(ConversionError::MissingField("settings"));
    };
    let settings = v1_copy_from_v2_single_buffer_settings(v2_settings)?;

    let mut buffer_count = 0u32;
    let mut buffers = std::array::from_fn::<
        fsysmem::VmoBuffer,
        { fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS as usize },
        _,
    >(|_| fsysmem::VmoBuffer { vmo: None, vmo_usable_start: 0 });

    if let Some(v2_buffers) = v2.buffers {
        buffer_count = v2_buffers.len() as u32;
        for (i, buffer) in v2_buffers.into_iter().enumerate() {
            buffers[i] = v1_move_from_v2_vmo_buffer(buffer);
        }
    }

    Ok(fsysmem::BufferCollectionInfo2 { buffer_count, settings, buffers })
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v1_from_v2_conversions)

///////////
// V2 Clone
///////////

// Non-resource FIDL tables derive `Clone` directly (`BufferMemorySettings`,
// `ImageFormatConstraints`, `SingleBufferSettings`, `BufferCollectionConstraints`, `BufferUsage`,
// `BufferMemoryConstraints`). Only resource types containing handles (`VmoBuffer`,
// `BufferCollectionInfo`) require explicit handle-duplicating clone helpers.

// LINT.IfChange(v2_clone)
/// Clones a v2 [`fsysmem2::VmoBuffer`], duplicating its VMO handle (if present and
/// `vmo_rights_mask` is non-zero) with rights attenuated by `vmo_rights_mask`, and duplicating
/// `close_weak_asap` (if present) with `zx::Rights::SAME_RIGHTS`.
///
/// Passing `zx::Rights::SAME_RIGHTS`, `zx::Rights::all()`, or all bits set (`u32::MAX`) preserves
/// all existing rights on the source VMO handle directly without querying `basic_info()`.
/// Otherwise, attempts a direct `duplicate_handle(vmo_rights_mask)` first and falls back to
/// `basic_info()` attenuation only on `ZX_ERR_INVALID_ARGS` (when `vmo_rights_mask` includes
/// rights not held by the source handle). Passing `zx::Rights::NONE` (0) omits the VMO handle
/// from the clone while preserving `vmo_usable_start` and `close_weak_asap`.
pub fn v2_clone_vmo_buffer(
    src: &fsysmem2::VmoBuffer,
    vmo_rights_mask: zx::Rights,
) -> Result<fsysmem2::VmoBuffer, zx::Status> {
    let vmo = if let Some(src_vmo) = &src.vmo
        && !src_vmo.is_invalid()
        && !vmo_rights_mask.is_empty()
    {
        let duplicated = if vmo_rights_mask == zx::Rights::SAME_RIGHTS
            || vmo_rights_mask.bits() == u32::MAX
            || vmo_rights_mask == zx::Rights::all()
        {
            src_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).inspect_err(|status| {
                warn!("vmo duplicate_handle(SAME_RIGHTS) failed: {status}");
            })?
        } else {
            match src_vmo.duplicate_handle(vmo_rights_mask) {
                Ok(v) => v,
                Err(zx::Status::INVALID_ARGS) => {
                    let info = src_vmo.basic_info().inspect_err(|status| {
                        warn!("vmo basic_info failed: {status}");
                    })?;
                    src_vmo.duplicate_handle(info.rights & vmo_rights_mask).inspect_err(
                        |status| {
                            warn!("vmo duplicate_handle failed: {status}");
                        },
                    )?
                }
                Err(status) => {
                    warn!("vmo duplicate_handle failed: {status}");
                    return Err(status);
                }
            }
        };
        Some(duplicated)
    } else {
        None
    };

    let close_weak_asap = if let Some(src_eventpair) = &src.close_weak_asap {
        let duplicated =
            src_eventpair.duplicate_handle(zx::Rights::SAME_RIGHTS).inspect_err(|status| {
                warn!("close_weak_asap duplicate_handle failed: {status}");
            })?;
        Some(duplicated)
    } else {
        None
    };

    Ok(fsysmem2::VmoBuffer {
        vmo,
        vmo_usable_start: src.vmo_usable_start,
        close_weak_asap,
        ..Default::default()
    })
}

/// Clones a v2 [`fsysmem2::BufferCollectionInfo`], cloning `settings` and `buffer_collection_id`
/// and duplicating each buffer in `buffers` with `vmo_rights_mask` via [`v2_clone_vmo_buffer`].
pub fn v2_clone_buffer_collection_info(
    src: &fsysmem2::BufferCollectionInfo,
    vmo_rights_mask: zx::Rights,
) -> Result<fsysmem2::BufferCollectionInfo, zx::Status> {
    let buffers = match &src.buffers {
        Some(src_buffers) => {
            let mut cloned = Vec::with_capacity(src_buffers.len());
            for buffer in src_buffers {
                cloned.push(v2_clone_vmo_buffer(buffer, vmo_rights_mask)?);
            }
            Some(cloned)
        }
        None => None,
    };

    Ok(fsysmem2::BufferCollectionInfo {
        settings: src.settings.clone(),
        buffers,
        buffer_collection_id: src.buffer_collection_id,
        ..Default::default()
    })
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:v2_clone)

///////////////////////
// V2 error translation
///////////////////////

// LINT.IfChange(error_translation)
/// Translates a [`fsysmem2::Error`] to the corresponding v1 [`zx::Status`].
///
/// Passing `fsysmem2::Error::Invalid` is not permitted - debug-asserts in debug builds and
/// translates to `zx::Status::INTERNAL` in release builds.
#[must_use]
pub fn v1_copy_from_v2_error(error: fsysmem2::Error) -> zx::Status {
    // Caller must specify a valid error code. This translates to `zx::Status::INTERNAL` in
    // release, but asserts in debug.
    debug_assert_ne!(error, fsysmem2::Error::Invalid);
    match error {
        fsysmem2::Error::ProtocolDeviation => zx::Status::INVALID_ARGS,
        fsysmem2::Error::NotFound => zx::Status::NOT_FOUND,
        fsysmem2::Error::HandleAccessDenied => zx::Status::ACCESS_DENIED,
        fsysmem2::Error::NoMemory => zx::Status::NO_MEMORY,
        fsysmem2::Error::ConstraintsIntersectionEmpty => zx::Status::NOT_SUPPORTED,
        fsysmem2::Error::Pending => zx::Status::UNAVAILABLE,
        fsysmem2::Error::TooManyGroupChildCombinations => zx::Status::OUT_OF_RANGE,
        fsysmem2::Error::Invalid | fsysmem2::Error::Unspecified | _ => zx::Status::INTERNAL,
    }
}

/// Translates a v1 error [`zx::Status`] to the corresponding [`fsysmem2::Error`].
///
/// Because [`zx::Status`] is non-zero (`ZX_OK` cannot be represented), callers can only pass error
/// statuses. Passing any unexpected error value returns [`fsysmem2::Error::Invalid`].
#[must_use]
pub fn v2_copy_from_v1_error(error: zx::Status) -> fsysmem2::Error {
    // This function must never be passed a success code. It's only for errors. In Rust,
    // `zx::Status` wraps a `NonZero<zx_status_t>`, enforcing at compile time that `ZX_OK` cannot
    // be passed here. Returning a `Result` from an error-translation function is error-prone, so
    // unrecognized statuses return `fsysmem2::Error::Invalid` directly.
    match error {
        zx::Status::INTERNAL => fsysmem2::Error::Unspecified,
        zx::Status::INVALID_ARGS => fsysmem2::Error::ProtocolDeviation,
        zx::Status::NOT_FOUND => fsysmem2::Error::NotFound,
        zx::Status::ACCESS_DENIED => fsysmem2::Error::HandleAccessDenied,
        zx::Status::NO_MEMORY => fsysmem2::Error::NoMemory,
        zx::Status::NOT_SUPPORTED => fsysmem2::Error::ConstraintsIntersectionEmpty,
        zx::Status::UNAVAILABLE => fsysmem2::Error::Pending,
        zx::Status::OUT_OF_RANGE => fsysmem2::Error::TooManyGroupChildCombinations,
        _ => fsysmem2::Error::Invalid,
    }
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:error_translation)

///////////
// V2 utils
///////////

// LINT.IfChange(make_heap)
/// Constructs a [`fsysmem2::Heap`] from `heap_type` and `heap_id`.
#[must_use]
pub fn make_heap(heap_type: impl Into<String>, heap_id: u64) -> fsysmem2::Heap {
    fsysmem2::Heap { heap_type: Some(heap_type.into()), id: Some(heap_id), ..Default::default() }
}
// LINT.ThenChange(//zircon/system/ulib/sysmem-version/sysmem-version.cc:make_heap)

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt as _, SeedableRng as _};

    const RUN_COUNT: u32 = 50;

    fn random_non_zero_u32(rng: &mut StdRng) -> u32 {
        loop {
            let value: u32 = rng.random();
            // Avoid picking 0, because that'd cause fields to be set or not-set inconsistently
            // across round-trips.
            if value != 0 {
                return value;
            }
        }
    }

    fn random_non_zero_u64(rng: &mut StdRng) -> u64 {
        loop {
            let value: u64 = rng.random();
            if value != 0 {
                return value;
            }
        }
    }

    fn random_heap_type(rng: &mut StdRng) -> fsysmem::HeapType {
        // TODO(https://fxbug.dev/42130439): Use generated-code array of valid values instead,
        // when/if available.
        const VALID: &[fsysmem::HeapType] = &[
            fsysmem::HeapType::SystemRam,
            fsysmem::HeapType::AmlogicSecure,
            fsysmem::HeapType::AmlogicSecureVdec,
            fsysmem::HeapType::GoldfishDeviceLocal,
            fsysmem::HeapType::GoldfishHostVisible,
            fsysmem::HeapType::Framebuffer,
        ];
        VALID[rng.random_range(0..VALID.len())]
    }

    fn random_pixel_format_type(rng: &mut StdRng) -> fsysmem::PixelFormatType {
        // TODO(https://fxbug.dev/42130439): Use generated-code array of valid values instead,
        // when/if available.
        const VALID: &[fsysmem::PixelFormatType] = &[
            fsysmem::PixelFormatType::Invalid,
            fsysmem::PixelFormatType::R8G8B8A8,
            fsysmem::PixelFormatType::Bgra32,
            fsysmem::PixelFormatType::I420,
            fsysmem::PixelFormatType::M420,
            fsysmem::PixelFormatType::Nv12,
            fsysmem::PixelFormatType::Yuy2,
            fsysmem::PixelFormatType::Mjpeg,
            fsysmem::PixelFormatType::Yv12,
            fsysmem::PixelFormatType::Bgr24,
            fsysmem::PixelFormatType::Rgb565,
            fsysmem::PixelFormatType::Rgb332,
            fsysmem::PixelFormatType::Rgb2220,
            fsysmem::PixelFormatType::L8,
            fsysmem::PixelFormatType::R8,
            fsysmem::PixelFormatType::R8G8,
            fsysmem::PixelFormatType::A2R10G10B10,
            fsysmem::PixelFormatType::A2B10G10R10,
            fsysmem::PixelFormatType::DoNotCare,
        ];
        VALID[rng.random_range(0..VALID.len())]
    }

    fn random_color_space_type(rng: &mut StdRng) -> fsysmem::ColorSpaceType {
        // TODO(https://fxbug.dev/42130439): Use generated-code array of valid values instead,
        // when/if available.
        const VALID: &[fsysmem::ColorSpaceType] = &[
            fsysmem::ColorSpaceType::Invalid,
            fsysmem::ColorSpaceType::Srgb,
            fsysmem::ColorSpaceType::Rec601Ntsc,
            fsysmem::ColorSpaceType::Rec601NtscFullRange,
            fsysmem::ColorSpaceType::Rec601Pal,
            fsysmem::ColorSpaceType::Rec601PalFullRange,
            fsysmem::ColorSpaceType::Rec709,
            fsysmem::ColorSpaceType::Rec2020,
            fsysmem::ColorSpaceType::Rec2100,
            fsysmem::ColorSpaceType::PassThrough,
            fsysmem::ColorSpaceType::DoNotCare,
        ];
        VALID[rng.random_range(0..VALID.len())]
    }

    fn random_coherency_domain(rng: &mut StdRng) -> fsysmem::CoherencyDomain {
        // TODO(https://fxbug.dev/42130439): Use generated-code array of valid values instead,
        // when/if available.
        const VALID: &[fsysmem::CoherencyDomain] = &[
            fsysmem::CoherencyDomain::Cpu,
            fsysmem::CoherencyDomain::Ram,
            fsysmem::CoherencyDomain::Inaccessible,
        ];
        VALID[rng.random_range(0..VALID.len())]
    }

    fn v1_random_buffer_usage(rng: &mut StdRng) -> fsysmem::BufferUsage {
        fsysmem::BufferUsage {
            none: random_non_zero_u32(rng),
            cpu: random_non_zero_u32(rng),
            vulkan: random_non_zero_u32(rng),
            display: random_non_zero_u32(rng),
            video: random_non_zero_u32(rng),
        }
    }

    fn v1_random_buffer_memory_constraints(rng: &mut StdRng) -> fsysmem::BufferMemoryConstraints {
        let mut r = default_v1_buffer_memory_constraints();
        r.min_size_bytes = random_non_zero_u32(rng);
        r.max_size_bytes = random_non_zero_u32(rng);
        r.physically_contiguous_required = rng.random();
        r.secure_required = rng.random();
        r.ram_domain_supported = rng.random();
        r.cpu_domain_supported = rng.random();
        r.inaccessible_domain_supported = rng.random();
        r.heap_permitted_count =
            rng.random_range(0..fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED);
        for i in 0..r.heap_permitted_count as usize {
            r.heap_permitted[i] = random_heap_type(rng);
        }
        r
    }

    fn v1_random_pixel_format(rng: &mut StdRng) -> fsysmem::PixelFormat {
        // `v1_copy_from_v2_pixel_format` always sets `has_format_modifier = true` (unlike
        // `v1_copy_from_v2_image_format`, which preserves `false` when `v2.pixel_format_modifier`
        // is `None`), so generate `has_format_modifier: true` for deterministic v1 -> v2 -> v1
        // round-trip equality.
        fsysmem::PixelFormat {
            type_: random_pixel_format_type(rng),
            has_format_modifier: true,
            format_modifier: fsysmem::FormatModifier { value: random_non_zero_u64(rng) },
        }
    }

    fn v1_random_color_space(rng: &mut StdRng) -> fsysmem::ColorSpace {
        fsysmem::ColorSpace { type_: random_color_space_type(rng) }
    }

    fn v1_random_image_format_constraints(rng: &mut StdRng) -> fsysmem::ImageFormatConstraints {
        let mut r = default_v1_image_format_constraints();
        r.pixel_format = v1_random_pixel_format(rng);
        r.color_spaces_count =
            rng.random_range(0..fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES);
        for i in 0..r.color_spaces_count as usize {
            r.color_space[i] = v1_random_color_space(rng);
        }
        r.min_coded_width = random_non_zero_u32(rng);
        r.max_coded_width = random_non_zero_u32(rng);
        r.min_coded_height = random_non_zero_u32(rng);
        r.max_coded_height = random_non_zero_u32(rng);
        r.min_bytes_per_row = random_non_zero_u32(rng);
        r.max_bytes_per_row = random_non_zero_u32(rng);
        r.max_coded_width_times_coded_height = random_non_zero_u32(rng);
        // Both 0 and 1 are accepted by conversion code - but only 1 allows the value to be equal
        // after round trip, so just use that.
        r.layers = 1;
        r.coded_width_divisor = random_non_zero_u32(rng);
        r.coded_height_divisor = random_non_zero_u32(rng);
        r.bytes_per_row_divisor = random_non_zero_u32(rng);
        r.start_offset_divisor = random_non_zero_u32(rng);
        r.display_width_divisor = random_non_zero_u32(rng);
        r.display_height_divisor = random_non_zero_u32(rng);
        r.required_min_coded_width = random_non_zero_u32(rng);
        r.required_max_coded_width = random_non_zero_u32(rng);
        r.required_min_coded_height = random_non_zero_u32(rng);
        r.required_max_coded_height = random_non_zero_u32(rng);
        // V2 does not have required_min_bytes_per_row, required_max_bytes_per_row, so leave 0.
        debug_assert_eq!(r.required_min_bytes_per_row, 0);
        debug_assert_eq!(r.required_max_bytes_per_row, 0);
        r
    }

    fn v1_random_image_format(rng: &mut StdRng) -> fsysmem::ImageFormat2 {
        let has_pixel_aspect_ratio: bool = rng.random();
        let (sar_w, sar_h) = if has_pixel_aspect_ratio {
            (random_non_zero_u32(rng), random_non_zero_u32(rng))
        } else {
            (1, 1)
        };
        let has_format_modifier: bool = rng.random();
        let pixel_format = fsysmem::PixelFormat {
            type_: random_pixel_format_type(rng),
            has_format_modifier,
            format_modifier: fsysmem::FormatModifier {
                value: if has_format_modifier { random_non_zero_u64(rng) } else { 0 },
            },
        };
        fsysmem::ImageFormat2 {
            pixel_format,
            coded_width: random_non_zero_u32(rng),
            coded_height: random_non_zero_u32(rng),
            bytes_per_row: random_non_zero_u32(rng),
            display_width: random_non_zero_u32(rng),
            display_height: random_non_zero_u32(rng),
            // By design, the only value that'll round-trip is 1, so just use 1 here.
            layers: 1,
            color_space: v1_random_color_space(rng),
            has_pixel_aspect_ratio,
            pixel_aspect_ratio_width: sar_w,
            pixel_aspect_ratio_height: sar_h,
        }
    }

    fn v1_random_buffer_memory_settings(rng: &mut StdRng) -> fsysmem::BufferMemorySettings {
        fsysmem::BufferMemorySettings {
            size_bytes: random_non_zero_u32(rng),
            is_physically_contiguous: rng.random(),
            is_secure: rng.random(),
            coherency_domain: random_coherency_domain(rng),
            heap: random_heap_type(rng),
        }
    }

    fn v1_random_single_buffer_settings(rng: &mut StdRng) -> fsysmem::SingleBufferSettings {
        let has_image_format_constraints: bool = rng.random();
        let image_format_constraints = if has_image_format_constraints {
            v1_random_image_format_constraints(rng)
        } else {
            default_v1_image_format_constraints()
        };
        fsysmem::SingleBufferSettings {
            buffer_settings: v1_random_buffer_memory_settings(rng),
            has_image_format_constraints,
            image_format_constraints,
        }
    }

    fn v1_random_vmo_buffer(rng: &mut StdRng) -> fsysmem::VmoBuffer {
        let arbitrary_vmo = zx::Vmo::create(zx::system_get_page_size() as u64).unwrap();
        fsysmem::VmoBuffer { vmo: Some(arbitrary_vmo), vmo_usable_start: random_non_zero_u64(rng) }
    }

    fn v1_random_buffer_collection_info(rng: &mut StdRng) -> fsysmem::BufferCollectionInfo2 {
        let buffer_count = rng.random_range(0..fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS);
        let buffers = std::array::from_fn(|i| {
            if i < buffer_count as usize {
                v1_random_vmo_buffer(rng)
            } else {
                fsysmem::VmoBuffer { vmo: None, vmo_usable_start: 0 }
            }
        });
        fsysmem::BufferCollectionInfo2 {
            buffer_count,
            settings: v1_random_single_buffer_settings(rng),
            buffers,
        }
    }

    fn v1_random_buffer_collection_constraints(
        rng: &mut StdRng,
    ) -> fsysmem::BufferCollectionConstraints {
        let has_buffer_memory_constraints: bool = rng.random();
        let buffer_memory_constraints = if has_buffer_memory_constraints {
            v1_random_buffer_memory_constraints(rng)
        } else {
            default_v1_buffer_memory_constraints()
        };
        let image_format_constraints_count = rng.random_range(
            0..fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS,
        );
        let mut image_format_constraints = [default_v1_image_format_constraints();
            fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize];
        for i in 0..image_format_constraints_count as usize {
            image_format_constraints[i] = v1_random_image_format_constraints(rng);
        }
        fsysmem::BufferCollectionConstraints {
            usage: v1_random_buffer_usage(rng),
            min_buffer_count_for_camping: random_non_zero_u32(rng),
            min_buffer_count_for_dedicated_slack: random_non_zero_u32(rng),
            min_buffer_count_for_shared_slack: random_non_zero_u32(rng),
            min_buffer_count: random_non_zero_u32(rng),
            max_buffer_count: random_non_zero_u32(rng),
            has_buffer_memory_constraints,
            buffer_memory_constraints,
            image_format_constraints_count,
            image_format_constraints,
        }
    }

    fn assert_vmo_buffer_same_koid(a: &fsysmem::VmoBuffer, b: &fsysmem::VmoBuffer) {
        assert_eq!(a.vmo_usable_start, b.vmo_usable_start);
        match (&a.vmo, &b.vmo) {
            (Some(av), Some(bv)) => assert_eq!(av.koid().unwrap(), bv.koid().unwrap()),
            (None, None) => {}
            _ => panic!("mismatched vmo presence: {a:?} vs {b:?}"),
        }
    }

    #[fuchsia::test]
    fn buffer_usage_round_trip() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_buffer_usage(&mut rng);
            let v2 = v2_copy_from_v1_buffer_usage(&v1_1);
            let v1_2 = v1_copy_from_v2_buffer_usage(&v2);
            assert_eq!(v1_1, v1_2);
        }
    }

    #[fuchsia::test]
    fn pixel_format_round_trip() {
        let mut rng = StdRng::seed_from_u64(2);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_pixel_format(&mut rng);
            let v2 = v2_copy_from_v1_pixel_format(&v1_1);
            let v1_2 = v1_copy_from_v2_pixel_format(&v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }

        // Verify GoogleGoldfishOptimal translates between its distinct V1 and V2 numeric values.
        let v1_goldfish = fsysmem::PixelFormat {
            type_: fsysmem::PixelFormatType::Bgra32,
            has_format_modifier: true,
            format_modifier: fsysmem::FormatModifier {
                value: fsysmem::FORMAT_MODIFIER_GOOGLE_GOLDFISH_OPTIMAL,
            },
        };
        let v2_goldfish = v2_copy_from_v1_pixel_format(&v1_goldfish);
        assert_eq!(
            v2_goldfish.pixel_format_modifier,
            fimages2::PixelFormatModifier::GoogleGoldfishOptimal
        );
        assert_eq!(v1_copy_from_v2_pixel_format(&v2_goldfish).unwrap(), v1_goldfish);
    }

    #[fuchsia::test]
    fn pixel_format_type_round_trip() {
        let mut rng = StdRng::seed_from_u64(3);
        for _ in 0..RUN_COUNT {
            let v1_1 = random_pixel_format_type(&mut rng);
            let v2 = v2_copy_from_v1_pixel_format_type(v1_1);
            let v1_2 = v1_copy_from_v2_pixel_format_type(v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }
        // V2-only pixel formats fail cleanly instead of producing an invalid enum discriminant.
        assert_eq!(
            v1_copy_from_v2_pixel_format_type(fimages2::PixelFormat::P010),
            Err(ConversionError::UnsupportedPixelFormatForV1(fimages2::PixelFormat::P010))
        );
    }

    #[fuchsia::test]
    fn color_space_round_trip() {
        let mut rng = StdRng::seed_from_u64(4);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_color_space(&mut rng);
            let v2 = v2_copy_from_v1_color_space(&v1_1);
            let v1_2 = v1_copy_from_v2_color_space(v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }
    }

    #[fuchsia::test]
    fn image_format_constraints_round_trip() {
        let mut rng = StdRng::seed_from_u64(5);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_image_format_constraints(&mut rng);
            let v2 = v2_copy_from_v1_image_format_constraints(&v1_1).unwrap();
            let v1_2 = v1_copy_from_v2_image_format_constraints(&v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }

        // Unsupported v1 layers > 1 fails.
        let mut bad_layers = default_v1_image_format_constraints();
        bad_layers.layers = 2;
        assert_eq!(
            v2_copy_from_v1_image_format_constraints(&bad_layers),
            Err(ConversionError::UnsupportedLayers(2))
        );

        // Half-set required_min/max fails.
        let mut half_min = default_v1_image_format_constraints();
        half_min.required_min_coded_width = 16;
        assert!(v2_copy_from_v1_image_format_constraints(&half_min).is_err());

        let mut half_max = default_v1_image_format_constraints();
        half_max.required_max_coded_height = 16;
        assert!(v2_copy_from_v1_image_format_constraints(&half_max).is_err());

        // Non-zero pad_beyond_image_size_bytes or non-(1,1) pad_for_block_size fails v2->v1.
        let mut v2_pad_bytes = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pad_beyond_image_size_bytes: Some(4096),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_image_format_constraints(&v2_pad_bytes),
            Err(ConversionError::NonZeroPadBeyondImageSize(4096))
        );
        v2_pad_bytes.pad_beyond_image_size_bytes = Some(0);
        v2_pad_bytes.pad_for_block_size = Some(fmath::SizeU { width: 4, height: 4 });
        assert_eq!(
            v1_copy_from_v2_image_format_constraints(&v2_pad_bytes),
            Err(ConversionError::NonTrivialPadForBlockSize { width: 4, height: 4 })
        );
        v2_pad_bytes.pad_for_block_size = Some(fmath::SizeU { width: 1, height: 1 });
        assert!(v1_copy_from_v2_image_format_constraints(&v2_pad_bytes).is_ok());

        // max_width_times_height: u64::MAX saturates to u32::MAX; u32::MAX + 1 fails.
        let mut v2_area = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            max_width_times_height: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_image_format_constraints(&v2_area)
                .unwrap()
                .max_coded_width_times_coded_height,
            u32::MAX
        );
        v2_area.max_width_times_height = Some(u64::from(u32::MAX) + 1);
        assert!(v1_copy_from_v2_image_format_constraints(&v2_area).is_err());

        // Minimal v2 ImageFormatConstraints preserves v1 @allow_deprecated_struct_defaults.
        let minimal_v2 = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            ..Default::default()
        };
        let minimal_v1 = v1_copy_from_v2_image_format_constraints(&minimal_v2).unwrap();
        assert_eq!(minimal_v1.max_coded_width_times_coded_height, u32::MAX);
        assert_eq!(minimal_v1.coded_width_divisor, 1);
        assert_eq!(minimal_v1.coded_height_divisor, 1);
        assert_eq!(minimal_v1.display_width_divisor, 1);
        assert_eq!(minimal_v1.display_height_divisor, 1);
        assert_eq!(minimal_v1.bytes_per_row_divisor, 0);
        assert_eq!(minimal_v1.start_offset_divisor, 0);
    }

    #[fuchsia::test]
    fn buffer_memory_constraints_round_trip() {
        let mut rng = StdRng::seed_from_u64(6);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_buffer_memory_constraints(&mut rng);
            let v2 = v2_copy_from_v1_buffer_memory_constraints(&v1_1).unwrap();
            let v1_2 = v1_copy_from_v2_buffer_memory_constraints(&v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }

        // Non-zero heap id fails v2->v1.
        let bad_heap = fsysmem2::BufferMemoryConstraints {
            permitted_heaps: Some(vec![make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 1)]),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_buffer_memory_constraints(&bad_heap),
            Err(ConversionError::NonZeroHeapId(1))
        );
    }

    #[fuchsia::test]
    fn image_format_round_trip_and_non_zero_display_rect_origin() {
        let mut rng = StdRng::seed_from_u64(7);
        for run in 0..RUN_COUNT {
            let v1_1 = v1_random_image_format(&mut rng);
            let mut v2 = v2_copy_from_v1_image_format(&v1_1).unwrap();
            let v1_2 = v1_copy_from_v2_image_format(&v2).unwrap();
            assert_eq!(v1_1, v1_2);

            let display_rect = v2.display_rect.as_mut().unwrap();
            assert_eq!(display_rect.x, 0);
            assert_eq!(display_rect.y, 0);
            match run % 3 {
                0 => assert!(v1_copy_from_v2_image_format(&v2).is_ok()),
                1 => {
                    display_rect.x = 1;
                    assert_eq!(
                        v1_copy_from_v2_image_format(&v2),
                        Err(ConversionError::NonZeroDisplayRectOrigin { x: 1, y: 0 })
                    );
                }
                _ => {
                    display_rect.y = 1;
                    assert_eq!(
                        v1_copy_from_v2_image_format(&v2),
                        Err(ConversionError::NonZeroDisplayRectOrigin { x: 0, y: 1 })
                    );
                }
            }
        }
    }

    #[fuchsia::test]
    fn buffer_memory_settings_round_trip() {
        let mut rng = StdRng::seed_from_u64(8);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_buffer_memory_settings(&mut rng);
            let v2 = v2_copy_from_v1_buffer_memory_settings(&v1_1);
            let v1_2 = v1_copy_from_v2_buffer_memory_settings(&v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }
    }

    #[fuchsia::test]
    fn single_buffer_settings_round_trip() {
        let mut rng = StdRng::seed_from_u64(9);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_single_buffer_settings(&mut rng);
            let v2 = v2_copy_from_v1_single_buffer_settings(&v1_1).unwrap();
            let v1_2 = v1_copy_from_v2_single_buffer_settings(&v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }
    }

    #[fuchsia::test]
    fn vmo_buffer_round_trip_and_clone() {
        let mut rng = StdRng::seed_from_u64(10);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_vmo_buffer(&mut rng);
            let orig_koid = v1_1.vmo.as_ref().unwrap().koid().unwrap();
            let orig_start = v1_1.vmo_usable_start;

            let v2_1 = v2_move_from_v1_vmo_buffer(v1_1);
            let v2_2 = v2_clone_vmo_buffer(&v2_1, zx::Rights::from_bits_retain(u32::MAX)).unwrap();

            let v1_2 = v1_move_from_v2_vmo_buffer(v2_1);
            let v1_3 = v1_move_from_v2_vmo_buffer(v2_2);

            assert_eq!(v1_2.vmo_usable_start, orig_start);
            assert_eq!(v1_2.vmo.as_ref().unwrap().koid().unwrap(), orig_koid);
            assert_ne!(
                v1_2.vmo.as_ref().unwrap().raw_handle(),
                v1_3.vmo.as_ref().unwrap().raw_handle()
            );
            assert_vmo_buffer_same_koid(&v1_2, &v1_3);
        }
    }

    #[fuchsia::test]
    fn vmo_buffer_v2_clone_rights_and_weak_eventpair() {
        let mut rng = StdRng::seed_from_u64(11);
        for run in 0..RUN_COUNT {
            for is_writable in [false, true] {
                let (ep0, _ep1) = zx::EventPair::create();
                let v2_1 = fsysmem2::VmoBuffer {
                    vmo: Some(zx::Vmo::create(zx::system_get_page_size() as u64).unwrap()),
                    vmo_usable_start: Some(random_non_zero_u64(&mut rng)),
                    close_weak_asap: Some(ep0),
                    ..Default::default()
                };
                let rights_mask = if is_writable {
                    if run % 2 == 0 {
                        zx::Rights::from_bits_retain(u32::MAX)
                    } else {
                        zx::Rights::SAME_RIGHTS
                    }
                } else {
                    zx::Rights::from_bits_retain(u32::MAX) & !zx::Rights::WRITE
                };

                let v2_2 = v2_clone_vmo_buffer(&v2_1, rights_mask).unwrap();
                assert_eq!(v2_1.vmo_usable_start, v2_2.vmo_usable_start);
                assert_ne!(
                    v2_1.vmo.as_ref().unwrap().raw_handle(),
                    v2_2.vmo.as_ref().unwrap().raw_handle()
                );
                assert_eq!(
                    v2_1.vmo.as_ref().unwrap().koid().unwrap(),
                    v2_2.vmo.as_ref().unwrap().koid().unwrap()
                );
                assert_ne!(
                    v2_1.close_weak_asap.as_ref().unwrap().raw_handle(),
                    v2_2.close_weak_asap.as_ref().unwrap().raw_handle()
                );
                assert_eq!(
                    v2_1.close_weak_asap.as_ref().unwrap().koid().unwrap(),
                    v2_2.close_weak_asap.as_ref().unwrap().koid().unwrap()
                );
                let info = v2_2.vmo.as_ref().unwrap().basic_info().unwrap();
                assert_eq!(info.rights.contains(zx::Rights::WRITE), is_writable);

                // Rights mask 0 omits the VMO handle while keeping vmo_usable_start & eventpair.
                let v2_no_vmo = v2_clone_vmo_buffer(&v2_1, zx::Rights::NONE).unwrap();
                assert!(v2_no_vmo.vmo.is_none());
                assert_eq!(v2_no_vmo.vmo_usable_start, v2_1.vmo_usable_start);
                assert!(v2_no_vmo.close_weak_asap.is_some());
            }
        }
    }

    #[fuchsia::test]
    fn buffer_collection_info_round_trip_and_clone() {
        let mut rng = StdRng::seed_from_u64(12);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_buffer_collection_info(&mut rng);
            let orig_count = v1_1.buffer_count;
            let orig_settings = v1_1.settings;
            let orig_koids: Vec<zx::Koid> = v1_1.buffers[..orig_count as usize]
                .iter()
                .map(|b| b.vmo.as_ref().unwrap().koid().unwrap())
                .collect();

            let mut v2_1 = v2_move_from_v1_buffer_collection_info(v1_1).unwrap();
            v2_1.buffer_collection_id = Some(42);
            let v2_2 =
                v2_clone_buffer_collection_info(&v2_1, zx::Rights::from_bits_retain(u32::MAX))
                    .unwrap();
            assert_eq!(v2_2.buffer_collection_id, Some(42));

            let v1_2 = v1_move_from_v2_buffer_collection_info(v2_1).unwrap();
            let v1_3 = v1_move_from_v2_buffer_collection_info(v2_2).unwrap();

            assert_eq!(v1_2.buffer_count, orig_count);
            assert_eq!(v1_3.buffer_count, orig_count);
            assert_eq!(v1_2.settings, orig_settings);
            assert_eq!(v1_3.settings, orig_settings);
            for i in 0..orig_count as usize {
                assert_eq!(v1_2.buffers[i].vmo.as_ref().unwrap().koid().unwrap(), orig_koids[i]);
                assert_ne!(
                    v1_2.buffers[i].vmo.as_ref().unwrap().raw_handle(),
                    v1_3.buffers[i].vmo.as_ref().unwrap().raw_handle()
                );
                assert_vmo_buffer_same_koid(&v1_2.buffers[i], &v1_3.buffers[i]);
            }
        }
    }

    #[fuchsia::test]
    fn buffer_collection_constraints_round_trip() {
        let mut rng = StdRng::seed_from_u64(13);
        for _ in 0..RUN_COUNT {
            let v1_1 = v1_random_buffer_collection_constraints(&mut rng);
            let v2 = v2_copy_from_v1_buffer_collection_constraints(Some(&v1_1)).unwrap();
            let v1_2 = v1_copy_from_v2_buffer_collection_constraints(&v2).unwrap();
            assert_eq!(v1_2, Some(v1_1));
        }

        // None -> empty v2 -> Ok(None)
        let empty_v2 = v2_copy_from_v1_buffer_collection_constraints(None).unwrap();
        assert_eq!(empty_v2, fsysmem2::BufferCollectionConstraints::default());
        assert_eq!(v1_copy_from_v2_buffer_collection_constraints(&empty_v2).unwrap(), None);
    }

    #[fuchsia::test]
    fn heap_type_round_trip() {
        let mut rng = StdRng::seed_from_u64(14);
        for _ in 0..RUN_COUNT {
            let v1_1 = random_heap_type(&mut rng);
            let heap_type_v2 = v2_copy_from_v1_heap_type(v1_1);
            let v1_2 = v1_copy_from_v2_heap_type(heap_type_v2).unwrap();
            assert_eq!(v1_1, v1_2);
        }
        assert!(v1_copy_from_v2_heap_type("fuchsia.unknown.heap").is_err());
    }

    #[fuchsia::test]
    fn error_space_conversion() {
        const PAIRS: &[(fsysmem2::Error, zx::Status)] = &[
            (fsysmem2::Error::Unspecified, zx::Status::INTERNAL),
            (fsysmem2::Error::ProtocolDeviation, zx::Status::INVALID_ARGS),
            (fsysmem2::Error::NotFound, zx::Status::NOT_FOUND),
            (fsysmem2::Error::HandleAccessDenied, zx::Status::ACCESS_DENIED),
            (fsysmem2::Error::NoMemory, zx::Status::NO_MEMORY),
            (fsysmem2::Error::ConstraintsIntersectionEmpty, zx::Status::NOT_SUPPORTED),
            (fsysmem2::Error::Pending, zx::Status::UNAVAILABLE),
            (fsysmem2::Error::TooManyGroupChildCombinations, zx::Status::OUT_OF_RANGE),
        ];
        for &(v2_err, v1_status) in PAIRS {
            assert_eq!(v1_copy_from_v2_error(v2_err), v1_status);
            assert_eq!(v2_copy_from_v1_error(v1_status), v2_err);
        }
        assert_eq!(v2_copy_from_v1_error(zx::Status::TIMED_OUT), fsysmem2::Error::Invalid);
    }

    #[fuchsia::test]
    fn pixel_format_and_modifier_none_when_pixel_format_missing() {
        let empty = fsysmem2::ImageFormatConstraints::default();
        assert_eq!(pixel_format_and_modifier_from_constraints(&empty), None);
        assert_eq!(
            pixel_format_and_modifier_from_constraints(&fsysmem2::ImageFormatConstraints {
                pixel_format: None,
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc16X16),
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            pixel_format_and_modifier_from_constraints(&fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                pixel_format_modifier: None,
                ..Default::default()
            }),
            Some(fsysmem2::PixelFormatAndModifier {
                pixel_format: fimages2::PixelFormat::R8G8B8A8,
                pixel_format_modifier: fimages2::PixelFormatModifier::Linear,
            })
        );

        assert_eq!(
            pixel_format_and_modifier_from_image_format(&fimages2::ImageFormat::default()),
            None
        );
        assert_eq!(
            pixel_format_and_modifier_from_image_format(&fimages2::ImageFormat {
                pixel_format: None,
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc16X16),
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            pixel_format_and_modifier_from_image_format(&fimages2::ImageFormat {
                pixel_format: Some(fimages2::PixelFormat::Nv12),
                pixel_format_modifier: None,
                ..Default::default()
            }),
            Some(fsysmem2::PixelFormatAndModifier {
                pixel_format: fimages2::PixelFormat::Nv12,
                pixel_format_modifier: fimages2::PixelFormatModifier::Linear,
            })
        );

        assert_eq!(
            v1_copy_from_v2_image_format_constraints(&fsysmem2::ImageFormatConstraints::default()),
            Err(ConversionError::MissingField("pixel_format"))
        );
        assert_eq!(
            v1_copy_from_v2_image_format(&fimages2::ImageFormat::default()),
            Err(ConversionError::MissingField("pixel_format"))
        );
    }

    #[fuchsia::test]
    fn default_v1_buffer_collection_constraints_values() {
        let c = default_v1_buffer_collection_constraints();
        assert_eq!(
            c.usage,
            fsysmem::BufferUsage { none: 0, cpu: 0, vulkan: 0, display: 0, video: 0 }
        );
        assert_eq!(c.min_buffer_count_for_camping, 0);
        assert_eq!(c.min_buffer_count_for_dedicated_slack, 0);
        assert_eq!(c.min_buffer_count_for_shared_slack, 0);
        assert_eq!(c.min_buffer_count, 0);
        assert_eq!(c.max_buffer_count, 0);
        assert!(!c.has_buffer_memory_constraints);
        assert_eq!(c.buffer_memory_constraints, default_v1_buffer_memory_constraints());
        assert_eq!(c.image_format_constraints_count, 0);
        assert_eq!(c.image_format_constraints.len(), 32);
        assert_eq!(c.image_format_constraints, [default_v1_image_format_constraints(); 32]);

        let v2 = v2_copy_from_v1_buffer_collection_constraints(Some(&c)).unwrap();
        assert_eq!(v1_copy_from_v2_buffer_collection_constraints(&v2).unwrap(), Some(c));
    }

    #[fuchsia::test]
    fn negative_conversion_errors_and_clone_failures() {
        // 1. `CountExceedsMax` (`max + 1`) on every V1 array bound (both V1->V2 and V2->V1).
        let mut v1_bmc = default_v1_buffer_memory_constraints();
        v1_bmc.heap_permitted_count =
            fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED + 1;
        assert_eq!(
            v2_copy_from_v1_buffer_memory_constraints(&v1_bmc),
            Err(ConversionError::CountExceedsMax {
                field: "heap_permitted",
                count: (fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED as usize,
            })
        );

        let mut v1_ifc = default_v1_image_format_constraints();
        v1_ifc.color_spaces_count = fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES + 1;
        assert_eq!(
            v2_copy_from_v1_image_format_constraints(&v1_ifc),
            Err(ConversionError::CountExceedsMax {
                field: "color_space",
                count: (fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES + 1) as usize,
                max: fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES as usize,
            })
        );

        let mut v1_bcc = default_v1_buffer_collection_constraints();
        v1_bcc.image_format_constraints_count =
            fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS + 1;
        assert_eq!(
            v2_copy_from_v1_buffer_collection_constraints(Some(&v1_bcc)),
            Err(ConversionError::CountExceedsMax {
                field: "image_format_constraints",
                count: (fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS
                    + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS
                    as usize,
            })
        );

        let v1_bci = fsysmem::BufferCollectionInfo2 {
            buffer_count: fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS + 1,
            settings: fsysmem::SingleBufferSettings {
                buffer_settings: fsysmem::BufferMemorySettings {
                    size_bytes: 4096,
                    is_physically_contiguous: false,
                    is_secure: false,
                    coherency_domain: fsysmem::CoherencyDomain::Cpu,
                    heap: fsysmem::HeapType::SystemRam,
                },
                has_image_format_constraints: false,
                image_format_constraints: default_v1_image_format_constraints(),
            },
            buffers: std::array::from_fn(|_| fsysmem::VmoBuffer { vmo: None, vmo_usable_start: 0 }),
        };
        assert_eq!(
            v2_move_from_v1_buffer_collection_info(v1_bci),
            Err(ConversionError::CountExceedsMax {
                field: "buffers",
                count: (fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS as usize,
            })
        );

        let v2_bmc_too_many = fsysmem2::BufferMemoryConstraints {
            permitted_heaps: Some(vec![
                make_heap("HEAP_TYPE.SYSTEM_RAM", 0);
                (fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED + 1)
                    as usize
            ]),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_buffer_memory_constraints(&v2_bmc_too_many),
            Err(ConversionError::CountExceedsMax {
                field: "permitted_heaps",
                count: (fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_HEAP_PERMITTED as usize,
            })
        );

        let v2_ifc_too_many_cs = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            color_spaces: Some(vec![
                fimages2::ColorSpace::Srgb;
                (fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES + 1)
                    as usize
            ]),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_image_format_constraints(&v2_ifc_too_many_cs),
            Err(ConversionError::CountExceedsMax {
                field: "color_spaces",
                count: (fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES + 1) as usize,
                max: fsysmem::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES as usize,
            })
        );

        let v2_bcc_too_many_ifcs = fsysmem2::BufferCollectionConstraints {
            image_format_constraints: Some(vec![
                fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    ..Default::default()
                };
                (fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS + 1)
                    as usize
            ]),
            ..Default::default()
        };
        assert_eq!(
            v1_copy_from_v2_buffer_collection_constraints(&v2_bcc_too_many_ifcs),
            Err(ConversionError::CountExceedsMax {
                field: "image_format_constraints",
                count: (fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS
                    + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS
                    as usize,
            })
        );

        let v2_bci_too_many = fsysmem2::BufferCollectionInfo {
            buffers: Some(
                (0..(fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS + 1))
                    .map(|_| fsysmem2::VmoBuffer::default())
                    .collect(),
            ),
            ..Default::default()
        };
        assert_eq!(
            v1_move_from_v2_buffer_collection_info(v2_bci_too_many),
            Err(ConversionError::CountExceedsMax {
                field: "buffers",
                count: (fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS + 1) as usize,
                max: fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS as usize,
            })
        );

        // 2. `UnsupportedLayers` (`layers > 1`) and `UnsupportedColorSpaceForV1`.
        let mut v1_ifc_layers = default_v1_image_format_constraints();
        v1_ifc_layers.layers = 2;
        assert_eq!(
            v2_copy_from_v1_image_format_constraints(&v1_ifc_layers),
            Err(ConversionError::UnsupportedLayers(2))
        );
        let v1_if_layers = fsysmem::ImageFormat2 {
            pixel_format: fsysmem::PixelFormat {
                type_: fsysmem::PixelFormatType::R8G8B8A8,
                has_format_modifier: false,
                format_modifier: fsysmem::FormatModifier { value: 0 },
            },
            coded_width: 64,
            coded_height: 64,
            bytes_per_row: 256,
            display_width: 64,
            display_height: 64,
            layers: 2,
            color_space: fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Srgb },
            has_pixel_aspect_ratio: false,
            pixel_aspect_ratio_width: 0,
            pixel_aspect_ratio_height: 0,
        };
        assert_eq!(
            v2_copy_from_v1_image_format(&v1_if_layers),
            Err(ConversionError::UnsupportedLayers(2))
        );
        let unknown_cs = fimages2::ColorSpace::from_primitive_allow_unknown(0x1234_5678);
        assert_eq!(
            v1_copy_from_v2_color_space(unknown_cs),
            Err(ConversionError::UnsupportedColorSpaceForV1(unknown_cs))
        );

        // 3. `v1_copy_from_v2_buffer_memory_settings()` errors.
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: None,
                ..Default::default()
            }),
            Err(ConversionError::MissingField("heap"))
        );
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: Some(fsysmem2::Heap { heap_type: None, id: Some(0), ..Default::default() }),
                ..Default::default()
            }),
            Err(ConversionError::MissingField("heap.heap_type"))
        );
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: Some(fsysmem2::Heap {
                    heap_type: Some("HEAP_TYPE.SYSTEM_RAM".to_string()),
                    id: None,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Err(ConversionError::MissingField("heap.id"))
        );
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: Some(make_heap("HEAP_TYPE.SYSTEM_RAM", 7)),
                ..Default::default()
            }),
            Err(ConversionError::NonZeroHeapId(7))
        );
        let unknown_cd = fsysmem2::CoherencyDomain::from_primitive_allow_unknown(0x9999);
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                coherency_domain: Some(unknown_cd),
                heap: Some(make_heap("HEAP_TYPE.SYSTEM_RAM", 0)),
                ..Default::default()
            }),
            Err(ConversionError::UnsupportedCoherencyDomainForV1(unknown_cd))
        );
        let too_large = (u32::MAX as u64) + 1;
        assert_eq!(
            v1_copy_from_v2_buffer_memory_settings(&fsysmem2::BufferMemorySettings {
                size_bytes: Some(too_large),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: Some(make_heap("HEAP_TYPE.SYSTEM_RAM", 0)),
                ..Default::default()
            }),
            Err(ConversionError::ValueTooLargeForV1 { field: "size_bytes", value: too_large })
        );

        // 4. `MissingField("buffer_settings")` and `MissingField("settings")`.
        assert_eq!(
            v1_copy_from_v2_single_buffer_settings(&fsysmem2::SingleBufferSettings::default()),
            Err(ConversionError::MissingField("buffer_settings"))
        );
        assert_eq!(
            v1_move_from_v2_buffer_collection_info(fsysmem2::BufferCollectionInfo {
                settings: None,
                buffers: Some(vec![]),
                ..Default::default()
            }),
            Err(ConversionError::MissingField("settings"))
        );

        // 5. `v2_clone_vmo_buffer()` and `v2_clone_buffer_collection_info()` with
        //    `ZX_RIGHT_DUPLICATE` stripped and with `vmo: None` under a non-empty mask.
        let vmo_no_dup = zx::Vmo::create(4096)
            .unwrap()
            .replace_handle(zx::Rights::READ | zx::Rights::INSPECT)
            .unwrap();
        let buf_no_dup = fsysmem2::VmoBuffer {
            vmo: Some(vmo_no_dup),
            vmo_usable_start: Some(0),
            ..Default::default()
        };
        assert_eq!(
            v2_clone_vmo_buffer(&buf_no_dup, zx::Rights::READ),
            Err(zx::Status::ACCESS_DENIED)
        );
        let bci_no_dup = fsysmem2::BufferCollectionInfo {
            buffers: Some(vec![buf_no_dup]),
            ..Default::default()
        };
        assert_eq!(
            v2_clone_buffer_collection_info(&bci_no_dup, zx::Rights::READ),
            Err(zx::Status::ACCESS_DENIED)
        );

        let buf_none_vmo =
            fsysmem2::VmoBuffer { vmo: None, vmo_usable_start: Some(0), ..Default::default() };
        let cloned_none = v2_clone_vmo_buffer(&buf_none_vmo, zx::Rights::READ).unwrap();
        assert!(cloned_none.vmo.is_none());
        let bci_none_vmo = fsysmem2::BufferCollectionInfo {
            buffers: Some(vec![buf_none_vmo]),
            ..Default::default()
        };
        let cloned_bci_none =
            v2_clone_buffer_collection_info(&bci_none_vmo, zx::Rights::READ).unwrap();
        assert_eq!(cloned_bci_none.buffers.as_ref().unwrap().len(), 1);
        assert!(cloned_bci_none.buffers.unwrap()[0].vmo.is_none());
    }

    #[fuchsia::test]
    fn v2_clone_vmo_buffer_rights_fast_path_and_fallback() {
        let full_vmo = zx::Vmo::create(4096).unwrap();
        let full_rights = full_vmo.basic_info().unwrap().rights;
        let ro_vmo = full_vmo
            .duplicate_handle(zx::Rights::DUPLICATE | zx::Rights::INSPECT | zx::Rights::READ)
            .unwrap();
        let ro_buf = fsysmem2::VmoBuffer {
            vmo: Some(ro_vmo),
            vmo_usable_start: Some(128),
            ..Default::default()
        };

        // Fast path: `Rights::all()` preserves source rights via `SAME_RIGHTS`.
        let all_clone = v2_clone_vmo_buffer(&ro_buf, zx::Rights::all()).unwrap();
        assert_eq!(
            all_clone.vmo.as_ref().unwrap().basic_info().unwrap().rights,
            zx::Rights::DUPLICATE | zx::Rights::INSPECT | zx::Rights::READ
        );

        // Fast path: mask is a subset of source rights (single `duplicate_handle` syscall).
        let subset_clone =
            v2_clone_vmo_buffer(&ro_buf, zx::Rights::INSPECT | zx::Rights::READ).unwrap();
        assert_eq!(
            subset_clone.vmo.as_ref().unwrap().basic_info().unwrap().rights,
            zx::Rights::INSPECT | zx::Rights::READ
        );

        // Fallback path: mask includes `WRITE` not held by `ro_vmo`; `duplicate_handle` returns
        // `INVALID_ARGS` and falls back to `basic_info()` intersection.
        let fallback_clone = v2_clone_vmo_buffer(
            &ro_buf,
            zx::Rights::INSPECT | zx::Rights::READ | zx::Rights::WRITE,
        )
        .unwrap();
        assert_eq!(
            fallback_clone.vmo.as_ref().unwrap().basic_info().unwrap().rights,
            zx::Rights::INSPECT | zx::Rights::READ
        );
        assert_eq!(fallback_clone.vmo_usable_start, Some(128));

        // Full-rights VMO with `u32::MAX` raw mask preserves all rights.
        let full_buf = fsysmem2::VmoBuffer { vmo: Some(full_vmo), ..Default::default() };
        let max_clone =
            v2_clone_vmo_buffer(&full_buf, zx::Rights::from_bits_retain(u32::MAX)).unwrap();
        assert_eq!(max_clone.vmo.as_ref().unwrap().basic_info().unwrap().rights, full_rights);
    }
}
