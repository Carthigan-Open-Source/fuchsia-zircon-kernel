// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::fmt;

/// Errors returned by image-format functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A table field needed for the computation isn't set.
    MissingField(&'static str),

    /// The pixel format and modifier combination isn't supported, or the requested property isn't
    /// defined for the pixel format and modifier combination.
    UnsupportedPixelFormat,

    /// Arithmetic overflow, including a zero divisor or alignment where rounding up is required.
    Overflow,

    /// The requested plane doesn't exist for the image format.
    InvalidPlane(u32),

    /// The size or bytes per row isn't permitted by the constraints.
    NotPermittedByConstraints,

    /// The ZBI pixel format doesn't correspond to a `fuchsia.images2/PixelFormat`.
    UnknownZbiPixelFormat(u32),

    /// `ImageFormat.bytes_per_row` is smaller than the format's minimum row bytes for `size.width`.
    BytesPerRowTooSmall,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::MissingField(field) => write!(f, "required field not set: {field}"),
            Error::UnsupportedPixelFormat => write!(f, "pixel format not supported"),
            Error::Overflow => write!(f, "arithmetic overflow"),
            Error::InvalidPlane(plane) => write!(f, "invalid plane: {plane}"),
            Error::NotPermittedByConstraints => write!(f, "not permitted by constraints"),
            Error::UnknownZbiPixelFormat(value) => {
                write!(f, "unknown ZBI pixel format: {value:#x}")
            }
            Error::BytesPerRowTooSmall => {
                write!(f, "bytes_per_row smaller than minimum for width")
            }
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;
