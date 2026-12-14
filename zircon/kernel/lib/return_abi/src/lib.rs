// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Narrow return-ABI wrapper types for keeping internal kernel Rust results in registers
//! (`ScalarPair`) instead of returning them through a hidden `sret` slot.

#![no_std]

use zerocopy::{FromBytes, Immutable, IntoBytes};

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

#[inline(always)]
fn pack_word<T: Copy + IntoBytes + Immutable>(value: T) -> usize {
    const { assert!(core::mem::size_of::<T>() <= core::mem::size_of::<usize>()) };
    let mut word = 0usize;
    match value.write_to_prefix(word.as_mut_bytes()) {
        Ok(()) => word,
        Err(_) => unreachable!(),
    }
}

#[inline(always)]
fn unpack_word<T: Copy + FromBytes>(word: usize) -> T {
    const { assert!(core::mem::size_of::<T>() <= core::mem::size_of::<usize>()) };
    match T::read_from_prefix(word.as_bytes()) {
        Ok((value, _)) => value,
        Err(_) => unreachable!(),
    }
}

mod sealed {
    pub trait TwoRegs: Sized {
        /// First register field (e.g. `Option<P>` for a niche-bearing pointer type `P`).
        type First;
        /// Second register field (e.g. `usize`).
        type Second;

        /// Encodes `self` into its two register fields.
        fn encode(self) -> (Self::First, Self::Second);

        /// Decodes the two register fields back into `Self`.
        ///
        /// # Safety
        ///
        /// `(first, second)` must have been produced by [`Self::encode`] and not modified since.
        unsafe fn decode(first: Self::First, second: Self::Second) -> Self;
    }
}

/// A logical type that can be re-encoded into two register-sized scalars so that wrapping it in
/// [`InRegs`] is returned in two registers (`ScalarPair`) instead of through a hidden `sret` slot.
///
/// This trait is sealed to restrict implementations to this crate. [`InRegs`] enforces that its
/// private fields only hold encoded values by constructing them solely in [`InRegs::new`].
pub trait TwoRegs: sealed::TwoRegs {}

zr::static_assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<i32>());

/// Decodes a [`zx_status::Status`] encoded into a `usize` by `sealed::TwoRegs::encode`.
///
/// # Safety
///
/// `second` must equal `status.into_raw() as u32 as usize` for a valid `zx_status::Status`.
#[inline(always)]
unsafe fn decode_status(second: usize) -> zx_status::Status {
    // SAFETY: By the caller's precondition, `second` equals `status.into_raw() as u32 as usize`
    // for a valid `Status`, which wraps `NonZero<i32>`. The `zr::static_assert!` above guarantees
    // `size_of::<usize>() >= size_of::<i32>()`, so `second as i32` preserves all 32 bits, is
    // non-zero, and equals `status.into_raw()`.
    zx_status::Status::from(unsafe { core::num::NonZero::new_unchecked(second as i32) })
}

impl<P, W> sealed::TwoRegs for Result<(P, W), zx_status::Status>
where
    W: Copy + IntoBytes + FromBytes + Immutable,
{
    type First = Option<P>;
    type Second = usize;

    #[inline(always)]
    fn encode(self) -> (Option<P>, usize) {
        // Require `P` to have a niche and fit in one register so `Option<P>` stays a single
        // scalar alongside `usize`. (A multi-scalar niche struct would still pass this check and
        // simply fall back to `sret`, never UB.)
        const {
            assert!(core::mem::size_of::<Option<P>>() == core::mem::size_of::<P>());
            assert!(core::mem::size_of::<P>() <= core::mem::size_of::<usize>());
        };
        match self {
            Ok((p, w)) => (Some(p), pack_word(w)),
            Err(status) => (None, status.into_raw() as u32 as usize),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<P>, second: usize) -> Self {
        match first {
            Some(p) => Ok((p, unpack_word(second))),
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came from
                // `Self::encode`. `first` is `None` only for `Err(status)`, which stores
                // `status.into_raw() as u32 as usize` in `second`.
                Err(unsafe { decode_status(second) })
            }
        }
    }
}

impl<P, W> TwoRegs for Result<(P, W), zx_status::Status> where
    W: Copy + IntoBytes + FromBytes + Immutable
{
}

/// `R`, re-encoded so that it is returned in two registers (`ScalarPair`) instead of through a
/// hidden `sret` slot.
///
/// `rustc` only returns a value in registers when its layout is a `Scalar` or `ScalarPair`. A
/// `Result<(Ptr, Word), Status>` has three scalars across its variants, so it is laid out as a
/// 16-byte `Memory` aggregate and returned via `sret` even though it fits in two registers.
/// `InRegs<R>` stores the two-scalar representation from [`TwoRegs`] (for
/// `Result<(P, W), Status>`, an `Option<P>` and a `usize`), which is a `ScalarPair`.
///
/// Use it only as the return type of narrow, outlined internal helpers; convert back with
/// [`InRegs::into_inner`] immediately at the call site.
// Safety invariant: `(self.first, self.second)` was produced by `R::encode` in `InRegs::new` and
// is never modified before being passed to `R::decode` in `InRegs::into_inner`.
#[must_use]
pub struct InRegs<R: TwoRegs> {
    first: R::First,
    second: R::Second,
    _marker: core::marker::PhantomData<R>,
}
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<(core::ptr::NonNull<()>, u32), zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);

impl<R: TwoRegs> InRegs<R> {
    /// Encodes `value` for a register-pair return.
    #[inline(always)]
    pub fn new(value: R) -> Self {
        let (first, second) = value.encode();
        Self { first, second, _marker: core::marker::PhantomData }
    }

    /// Decodes the original value.
    #[inline(always)]
    pub fn into_inner(self) -> R {
        // SAFETY: By `InRegs`'s safety invariant, `(self.first, self.second)` was produced by
        // `R::encode` and has not been modified.
        unsafe { R::decode(self.first, self.second) }
    }
}

impl<R: TwoRegs> From<R> for InRegs<R> {
    #[inline(always)]
    fn from(value: R) -> Self {
        Self::new(value)
    }
}

impl<P, W> core::fmt::Debug for InRegs<Result<(P, W), zx_status::Status>>
where
    P: core::fmt::Debug,
    W: Copy + IntoBytes + FromBytes + Immutable + core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<(&P, W), zx_status::Status> = match &self.first {
            Some(p) => Ok((p, unpack_word(self.second))),
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `(self.first, self.second)` came from
                // `sealed::TwoRegs::encode` and has not been modified. `self.first` is `None`
                // only for `Err(status)`, which stores `status.into_raw() as u32 as usize` in
                // `self.second`.
                Err(unsafe { decode_status(self.second) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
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

/// [`InRegs`] encoding, decoding, and drop unit tests.
#[cfg(test)]
mod in_regs_tests {
    extern crate std;

    use super::InRegs;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use zerocopy::{FromBytes, Immutable, IntoBytes};
    use zx_status::Status;

    struct DropCounter<'a>(&'a AtomicUsize);

    impl Drop for DropCounter<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Verifies `InRegs` round-trips both `Ok` and `Err` payloads without dropping early.
    #[test]
    fn round_trip_ok_and_err() {
        let drops = AtomicUsize::new(0);
        for word in [0u32, 1, 0x1234_5678, u32::MAX] {
            let encoded: InRegs<Result<(DropCounter<'_>, u32), Status>> =
                InRegs::new(Ok((DropCounter(&drops), word)));
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            let res = encoded.into_inner();
            assert!(res.is_ok());
            let (counter, decoded_word) = res.ok().unwrap();
            assert_eq!(decoded_word, word);
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            drop(counter);
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            drops.store(0, Ordering::Relaxed);
        }

        for status in [
            Status::BAD_HANDLE,
            Status::WRONG_TYPE,
            Status::ACCESS_DENIED,
            Status::err_from_raw(i32::MIN),
        ] {
            let encoded: InRegs<Result<(DropCounter<'_>, u32), Status>> = InRegs::new(Err(status));
            let res = encoded.into_inner();
            assert_eq!(res.err(), Some(status));
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        }
    }

    /// Verifies `InRegs` round-trips full-width, sub-word, and unit `W` payloads.
    #[test]
    fn round_trip_payload_widths() {
        fn assert_round_trip<W>(word: W)
        where
            W: Copy + Eq + core::fmt::Debug + IntoBytes + FromBytes + Immutable,
        {
            let target = 0x55u8;
            let encoded: InRegs<Result<(&u8, W), Status>> = InRegs::new(Ok((&target, word)));
            let (ptr, decoded) = encoded.into_inner().unwrap();
            assert!(core::ptr::eq(ptr, &target));
            assert_eq!(decoded, word);
        }

        for word in [0usize, 1, usize::MAX ^ (usize::MAX >> 1), usize::MAX] {
            assert_round_trip(word);
        }
        for word in [0u8, 0x5a, u8::MAX] {
            assert_round_trip(word);
        }
        for word in [[0u8, 0, 0], [0x12, 0x34, 0x56], [0xff; 3]] {
            assert_round_trip(word);
        }
        assert_round_trip(());
    }

    /// Verifies `From<R>` round-trips both `Ok` and `Err` values.
    #[test]
    fn from_impl_round_trip() {
        let target = 0x55u8;
        let ok: InRegs<Result<(&u8, u32), Status>> = InRegs::from(Ok((&target, 0xdead_beef)));
        let (ptr, word) = ok.into_inner().unwrap();
        assert!(core::ptr::eq(ptr, &target));
        assert_eq!(word, 0xdead_beef);

        let err: InRegs<Result<(&u8, u32), Status>> = InRegs::from(Err(Status::NO_MEMORY));
        assert_eq!(err.into_inner(), Err(Status::NO_MEMORY));
    }

    /// Verifies `Debug` matches the decoded `Result` without dropping non-`Copy` payloads.
    #[test]
    fn debug_matches_result() {
        #[derive(Debug)]
        struct NonCopy<'a>(&'a AtomicUsize);

        impl Drop for NonCopy<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let drops = AtomicUsize::new(0);
        {
            let encoded: InRegs<Result<(NonCopy<'_>, u32), Status>> =
                InRegs::new(Ok((NonCopy(&drops), 0x1234)));
            assert_eq!(
                std::format!("{encoded:?}"),
                std::format!("{:?}", Ok::<_, Status>((NonCopy(&AtomicUsize::new(0)), 0x1234u32))),
            );
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        for status in [Status::BAD_HANDLE, Status::err_from_raw(i32::MIN)] {
            let encoded: InRegs<Result<(NonCopy<'_>, u32), Status>> = InRegs::new(Err(status));
            let expected: Result<(NonCopy<'_>, u32), Status> = Err(status);
            assert_eq!(std::format!("{encoded:?}"), std::format!("{expected:?}"));
        }
    }

    /// Verifies dropping an undecoded `InRegs` drops `Ok`'s pointer payload and is a no-op on
    /// `Err`.
    #[test]
    fn drop_undecoded_releases_ok_only() {
        let drops = AtomicUsize::new(0);
        {
            let _encoded: InRegs<Result<(DropCounter<'_>, u32), Status>> =
                InRegs::new(Ok((DropCounter(&drops), 42)));
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        {
            let _encoded: InRegs<Result<(DropCounter<'_>, u32), Status>> =
                InRegs::new(Err(Status::BAD_HANDLE));
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
}
