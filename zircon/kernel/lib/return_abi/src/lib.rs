// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Narrow return-ABI wrapper types for keeping internal kernel Rust results in registers
//! (`ScalarPair`) instead of returning them through a hidden `sret` slot.

#![no_std]

/// A [`zx_status::Status`] widened to `NonZero<i64>` for narrow internal return paths where
/// pairing a 4-byte `Status` with an 8-byte pointer or scalar in `Result<T, Status>` causes
/// `rustc` to return via a hidden 16-byte `sret` slot instead of two registers (`ScalarPair`).
///
/// The inner value is private and constructible only via `From<Status>`; prefer
/// [`zx_status::Status`] in structs and ordinary APIs.
// Safety invariant: The inner `NonZero<i64>` is always a sign-extended `NonZero<i32>` produced by
// `From<zx_status::Status>`, so its low 32 bits (`self.0.get() as i32`) are always non-zero.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Status64(core::num::NonZero<i64>);
zr::static_assert!(core::mem::size_of::<Status64>() == core::mem::size_of::<i64>());
zr::static_assert!(core::mem::size_of::<Option<Status64>>() == core::mem::size_of::<i64>());
zr::static_assert!(core::mem::size_of::<Result<(), Status64>>() == core::mem::size_of::<i64>());

impl core::fmt::Debug for Status64 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&zx_status::Status::from(*self), f)
    }
}

impl From<zx_status::Status> for Status64 {
    #[inline]
    fn from(status: zx_status::Status) -> Self {
        Self(core::num::NonZero::<i64>::from(core::num::NonZero::<i32>::from(status)))
    }
}

impl From<Status64> for zx_status::Status {
    #[inline]
    fn from(status: Status64) -> Self {
        // SAFETY: By `Status64`'s safety invariant, `status.0` is a sign-extended `NonZero<i32>`
        // constructed only via `From<zx_status::Status>`, so `status.0.get() as i32` is non-zero.
        Self::from(unsafe { core::num::NonZero::new_unchecked(status.0.get() as i32) })
    }
}

#[cfg(test)]
mod tests {
    use super::Status64;
    use zx_status::Status;

    #[test]
    fn status64_round_trip() {
        for status in [
            Status::INTERNAL,
            Status::BAD_HANDLE,
            Status::NO_MEMORY,
            Status::err_from_raw(i32::MIN),
        ] {
            let widened = Status64::from(status);
            assert_eq!(Status::from(widened), status);
        }
    }
}
