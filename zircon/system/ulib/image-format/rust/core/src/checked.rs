// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Checked arithmetic helpers.
//!
//! The width of each intermediate value in this crate intentionally matches the width used by the
//! legacy C++ implementation (which used `safemath::CheckedNumeric`), so that overflow is detected
//! in the same situations. In particular, a 32-bit intermediate product can overflow even when the
//! final 64-bit result would fit.

use crate::error::{Error, Result};

/// Rounds `value` up to a multiple of `multiple`.
///
/// Returns `None` on overflow or when `multiple` is zero.
pub(crate) fn round_up_u32(value: u32, multiple: u32) -> Option<u32> {
    value.checked_next_multiple_of(multiple)
}

/// Rounds `value` up to a multiple of `multiple`.
///
/// Returns `None` on overflow or when `multiple` is zero.
pub(crate) fn round_up_u64(value: u64, multiple: u64) -> Option<u64> {
    value.checked_next_multiple_of(multiple)
}

/// Returns the least common multiple of `a` and `b`, or `None` if either is 0 or it overflows.
pub(crate) fn least_common_multiple(a: u32, b: u32) -> Option<u32> {
    if a == 0 || b == 0 {
        return None;
    }
    (a / greatest_common_divisor(a, b)).checked_mul(b)
}

fn greatest_common_divisor(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Converts an arithmetic `Option` into a `Result`.
pub(crate) trait OrOverflow<T> {
    fn or_overflow(self) -> Result<T>;
}

impl<T> OrOverflow<T> for Option<T> {
    fn or_overflow(self) -> Result<T> {
        self.ok_or(Error::Overflow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_up() {
        assert_eq!(round_up_u32(0, 8), Some(0));
        assert_eq!(round_up_u32(1, 8), Some(8));
        assert_eq!(round_up_u32(8, 8), Some(8));
        assert_eq!(round_up_u32(9, 8), Some(16));
        assert_eq!(round_up_u32(5, 0), None);
        assert_eq!(round_up_u32(0, 0), None);
        assert_eq!(round_up_u32(u32::MAX, 2), None);
        assert_eq!(round_up_u32(u32::MAX, 1), Some(u32::MAX));
        assert_eq!(round_up_u32(u32::MAX, u32::MAX), Some(u32::MAX));
        assert_eq!(round_up_u32(u32::MAX - 1, u32::MAX), Some(u32::MAX));
        assert_eq!(round_up_u32(4294950912, 344064), Some(4294950912));
        assert_eq!(round_up_u32(4294950911, 344064), Some(4294950912));
        assert_eq!(round_up_u32(4294950913, 344064), None);
        assert_eq!(round_up_u64(u64::from(u32::MAX), 2), Some(u64::from(u32::MAX) + 1));
        assert_eq!(round_up_u64(u64::MAX - 1, 4), None);
        assert_eq!(round_up_u64(u64::MAX, u64::MAX), Some(u64::MAX));
        assert_eq!(round_up_u64(u64::MAX - 1, u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn lcm() {
        assert_eq!(least_common_multiple(100, 512), Some(12800));
        assert_eq!(least_common_multiple(1024, 512), Some(1024));
        assert_eq!(least_common_multiple(64, 512), Some(512));
        assert_eq!(least_common_multiple(1, 128), Some(128));
        assert_eq!(least_common_multiple(u32::MAX, 512), None);
        assert_eq!(least_common_multiple(0, 512), None);
    }
}
