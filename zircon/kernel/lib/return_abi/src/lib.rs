// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Narrow return-ABI wrapper types for keeping internal kernel Rust results in registers
//! (`ScalarPair`) instead of returning them through a hidden `sret` slot.

#![no_std]

use core::ffi::CStr;
use core::num::NonZero;
use core::ptr::NonNull;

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

/// Fails at compile time unless `P` is a single-register type with a niche whose alignment equals
/// its size.
///
/// Checking `align_of::<P>() == size_of::<P>()` implies a non-zero power-of-two size and rejects
/// un-overaligned multi-scalar aggregates (such as `(u32, bool)`, `(u32, NonZero<u8>)`,
/// `[bool; 4]`, multi-field enums, and `#[repr(packed)]` structs) whose `Option<P>` keeps the same
/// size yet lowers to `Memory` (`sret`) instead of a single `Scalar`.
///
/// Limitation: in stable Rust without a closed marker trait or layout introspection, some shapes
/// cannot be distinguished here and will still fall back to `sret` (never UB), including:
///
/// - Explicitly overaligned `#[repr(align(N))]` structs whose size equals `N` (for example,
///   `#[repr(align(8))] struct Pair(u32, NonZero<u32>)` or `#[repr(align(8))] struct Flag(bool)`).
/// - Single-field `#[repr(C)]` wrappers around a niche scalar (for example,
///   `#[repr(C)] struct Ptr(NonNull<T>)`); mark such wrappers `#[repr(transparent)]` instead.
/// - Single-element arrays of a niche scalar (for example, `[bool; 1]` or `[NonNull<T>; 1]`), and
///   wrappers around them, because `rustc` lays out arrays as `Memory` rather than `Scalar`.
#[inline(always)]
const fn assert_niche_scalar<P>() {
    assert!(
        core::mem::size_of::<Option<P>>() == core::mem::size_of::<P>(),
        "InRegs requires P to have a niche so Option<P> does not grow",
    );
    assert!(
        core::mem::align_of::<P>() == core::mem::size_of::<P>(),
        "InRegs requires P to be a single scalar (align == size), not a multi-scalar aggregate",
    );
    assert!(
        core::mem::align_of::<Option<P>>() == core::mem::size_of::<Option<P>>(),
        "InRegs requires Option<P> to remain naturally aligned to its size",
    );
    assert!(
        core::mem::size_of::<P>() <= core::mem::size_of::<usize>(),
        "InRegs requires P to fit in one machine word",
    );
}

mod sealed {
    pub trait RegWord: Copy {
        /// Encodes `self` into the low `size_of::<Self>()` bytes of a `usize`, zero-extending any
        /// remaining upper bits.
        fn into_word(self) -> usize;

        /// Reconstructs `Self` from the low `size_of::<Self>()` bytes of `word`, ignoring any
        /// upper bits.
        fn from_word(word: usize) -> Self;
    }

    pub trait TwoRegs: Sized {
        /// First register field (e.g. `Option<P>` for a niche-bearing pointer type `P`).
        type First;
        /// Second register field (e.g. `usize`, `u64`, or `*mut T`).
        type Second;

        /// Encodes `self` into its two register fields.
        fn encode(self) -> (Self::First, Self::Second);

        /// Decodes the two register fields back into `Self`.
        ///
        /// # Safety
        ///
        /// The caller must ensure all of the following:
        ///
        /// - `(first, second)` was produced by [`Self::encode`] for the same `Self` (or a subtype
        ///   whose lifetimes outlive `Self`'s) and has not been modified since.
        /// - `decode` is called at most once for each result of [`Self::encode`].
        /// - Any borrows captured by `Self` (shared or exclusive) remain live and unviolated from
        ///   [`Self::encode`] through `decode` and for the duration of `Self`'s lifetimes: no
        ///   non-`UnsafeCell` mutation for shared borrows, and no external or conflicting accesses
        ///   for exclusive borrows (temporary shared accesses derived from the encoded fields that
        ///   end before `decode` and preserve provenance are permitted).
        unsafe fn decode(first: Self::First, second: Self::Second) -> Self;
    }
}

/// A value (primitive integer, `bool`, `()`, or byte array `[u8; N]` up to word size) that fits in
/// one register word and round-trips through `usize` via zero-extension.
///
/// This trait is sealed to restrict implementations to this crate.
pub trait RegWord: sealed::RegWord {}

macro_rules! impl_reg_word_int {
    ($($ty:ty => $unsigned:ty),* $(,)?) => {
        $(
            impl sealed::RegWord for $ty {
                #[inline(always)]
                fn into_word(self) -> usize {
                    const { assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<$ty>()) };
                    self as $unsigned as usize
                }

                #[inline(always)]
                fn from_word(word: usize) -> Self {
                    const { assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<$ty>()) };
                    word as Self
                }
            }

            impl RegWord for $ty {}
        )*
    };
}

impl_reg_word_int!(
    u8 => u8,
    u16 => u16,
    u32 => u32,
    u64 => u64,
    usize => usize,
    i8 => u8,
    i16 => u16,
    i32 => u32,
    i64 => u64,
    isize => usize,
);

impl sealed::RegWord for bool {
    #[inline(always)]
    fn into_word(self) -> usize {
        self as usize
    }

    #[inline(always)]
    fn from_word(word: usize) -> Self {
        (word as u8) != 0
    }
}

impl RegWord for bool {}

impl sealed::RegWord for () {
    #[inline(always)]
    fn into_word(self) -> usize {
        0
    }

    #[inline(always)]
    fn from_word(_word: usize) -> Self {}
}

impl RegWord for () {}

impl<const N: usize> sealed::RegWord for [u8; N] {
    #[inline(always)]
    fn into_word(self) -> usize {
        const { assert!(N <= core::mem::size_of::<usize>()) };
        let mut bytes = [0u8; core::mem::size_of::<usize>()];
        bytes[..N].copy_from_slice(&self);
        usize::from_le_bytes(bytes)
    }

    #[inline(always)]
    fn from_word(word: usize) -> Self {
        const { assert!(N <= core::mem::size_of::<usize>()) };
        let bytes = word.to_le_bytes();
        let mut out = [0u8; N];
        out.copy_from_slice(&bytes[..N]);
        out
    }
}

impl<const N: usize> RegWord for [u8; N] {}

/// A full-width, nicheless [`RegWord`] (such as `u64`, `i64`, or `usize`) paired with a value of
/// at most 32 bits for returning `Result<FullWordPair<P, W>, Status>` in [`InRegs`].
///
/// Because `P` has no niche for the error discriminant, `InRegs` packs `Status` (zero on `Ok`,
/// non-zero on `Err`) in the low 32 bits of the second 64-bit register and `W` in the upper 32
/// bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullWordPair<P, W>(pub P, pub W);

/// A logical type that can be re-encoded into two register-sized scalars so that wrapping it in
/// [`InRegs`] is returned in two registers (`ScalarPair`) instead of through a hidden `sret` slot.
///
/// This trait is sealed to restrict implementations to this crate. [`InRegs`] enforces that its
/// private fields only hold encoded values by constructing them solely in [`InRegs::new`].
pub trait TwoRegs: sealed::TwoRegs {}

zr::static_assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<i32>());

/// Encodes `status` into a `usize` for storage in the second register field.
///
/// # Safety-usable invariant
///
/// Returns `status.into_raw() as u32 as usize`.
#[inline(always)]
fn encode_status(status: zx_status::Status) -> usize {
    status.into_raw() as u32 as usize
}

/// Decodes a [`zx_status::Status`] encoded into a `usize` by [`encode_status`].
///
/// # Safety
///
/// The caller must ensure that `second` equals `status.into_raw() as u32 as usize` for a valid
/// [`zx_status::Status`].
#[inline(always)]
unsafe fn decode_status(second: usize) -> zx_status::Status {
    // SAFETY: By the caller's precondition, `second` equals `status.into_raw() as u32 as usize`
    // for a valid `Status`, which wraps `NonZero<i32>`. The `zr::static_assert!` above guarantees
    // `size_of::<usize>() >= size_of::<i32>()`, so `second as i32` preserves all 32 bits, is
    // non-zero, and equals `status.into_raw()`.
    zx_status::Status::from(unsafe { NonZero::new_unchecked(second as i32) })
}

impl<P, W: RegWord> sealed::TwoRegs for Result<(P, W), zx_status::Status> {
    type First = Option<P>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(Some(p), w.into_word())` for `Ok((p, w))` and `(None, encode_status(status))` for
    /// `Err(status)`.
    #[inline(always)]
    fn encode(self) -> (Option<P>, usize) {
        const { assert_niche_scalar::<P>() };
        match self {
            Ok((p, w)) => (Some(p), w.into_word()),
            Err(status) => (None, encode_status(status)),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<P>, second: usize) -> Self {
        const { assert_niche_scalar::<P>() };
        match first {
            Some(p) => Ok((p, W::from_word(second))),
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `None`
                // only for `Err(status)`, which stores `encode_status(status)` in `second`; by
                // `encode_status`'s safety-usable invariant, `second` equals
                // `status.into_raw() as u32 as usize`.
                Err(unsafe { decode_status(second) })
            }
        }
    }
}

impl<P, W: RegWord> TwoRegs for Result<(P, W), zx_status::Status> {}

impl<P, T> sealed::TwoRegs for Result<(P, NonNull<T>), zx_status::Status> {
    type First = Option<P>;
    type Second = *mut T;

    /// # Safety-usable invariant
    ///
    /// Returns `(Some(p), ptr.as_ptr())` (a non-null pointer with `ptr`'s provenance) for
    /// `Ok((p, ptr))`, and `(None, core::ptr::without_provenance_mut(encode_status(status)))` for
    /// `Err(status)`.
    #[inline(always)]
    fn encode(self) -> (Option<P>, *mut T) {
        const { assert_niche_scalar::<P>() };
        match self {
            Ok((p, ptr)) => (Some(p), ptr.as_ptr()),
            Err(status) => (None, core::ptr::without_provenance_mut(encode_status(status))),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<P>, second: *mut T) -> Self {
        const { assert_niche_scalar::<P>() };
        match first {
            Some(p) => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `Some`
                // only on `Ok((_, ptr))`, where `second` equals `ptr.as_ptr()` for a `NonNull<T>`
                // and is therefore non-null with `ptr`'s provenance intact.
                Ok((p, unsafe { NonNull::new_unchecked(second) }))
            }
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `None`
                // only on `Err(status)`, where `second` was created via
                // `without_provenance_mut(encode_status(status))`, so `second.addr()` equals
                // `encode_status(status)`, which equals `status.into_raw() as u32 as usize` by
                // `encode_status`'s safety-usable invariant.
                Err(unsafe { decode_status(second.addr()) })
            }
        }
    }
}

impl<P, T> TwoRegs for Result<(P, NonNull<T>), zx_status::Status> {}

impl<P: RegWord, W: RegWord> sealed::TwoRegs for Result<FullWordPair<P, W>, zx_status::Status> {
    type First = usize;
    type Second = u64;

    #[inline(always)]
    fn encode(self) -> (usize, u64) {
        const {
            assert!(
                core::mem::size_of::<W>() <= core::mem::size_of::<u32>(),
                "FullWordPair requires W to fit in the upper 32 bits of the second register",
            );
        };
        match self {
            Ok(FullWordPair(p, w)) => (p.into_word(), (w.into_word() as u64) << 32),
            Err(status) => (0, encode_status(status) as u64),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: usize, second: u64) -> Self {
        const {
            assert!(
                core::mem::size_of::<W>() <= core::mem::size_of::<u32>(),
                "FullWordPair requires W to fit in the upper 32 bits of the second register",
            );
        };
        match NonZero::new(second as i32) {
            Some(err) => Err(zx_status::Status::from(err)),
            None => Ok(FullWordPair(P::from_word(first), W::from_word((second >> 32) as usize))),
        }
    }
}

impl<P: RegWord, W: RegWord> TwoRegs for Result<FullWordPair<P, W>, zx_status::Status> {}

impl<P: RegWord> sealed::TwoRegs for Result<Option<P>, zx_status::Status> {
    type First = usize;
    type Second = u64;

    #[inline(always)]
    fn encode(self) -> (usize, u64) {
        match self {
            Ok(None) => (0, 0),
            Ok(Some(p)) => (p.into_word(), 1u64 << 32),
            Err(status) => (0, encode_status(status) as u64),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: usize, second: u64) -> Self {
        match NonZero::new(second as i32) {
            Some(err) => Err(zx_status::Status::from(err)),
            None if second == 0 => Ok(None),
            None => Ok(Some(P::from_word(first))),
        }
    }
}

impl<P: RegWord> TwoRegs for Result<Option<P>, zx_status::Status> {}

impl<T> sealed::TwoRegs for Result<&[T], zx_status::Status> {
    type First = Option<NonNull<T>>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(Some(NonNull::from(slice).cast::<T>()), slice.len())` (preserving slice
    /// provenance, non-nullness, and `T` alignment) for `Ok(slice)`, and
    /// `(None, encode_status(status))` for `Err(status)`.
    #[inline(always)]
    fn encode(self) -> (Option<NonNull<T>>, usize) {
        match self {
            Ok(slice) => {
                let len = slice.len();
                (Some(NonNull::from(slice).cast::<T>()), len)
            }
            Err(status) => (None, encode_status(status)),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<NonNull<T>>, second: usize) -> Self {
        match first {
            Some(ptr) => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode` on `Ok(slice)` for a valid `&'a [T]` (or subtype outliving `'a`),
                // and the shared borrow remains live with no non-`UnsafeCell` mutation through
                // `decode` and for all of `'a`. By `Self::encode`'s safety-usable invariant, `ptr`
                // was obtained from `NonNull::from(slice).cast::<T>()`, preserving slice
                // provenance, non-nullness, and `T` alignment (including when `second == 0` or `T`
                // is zero-sized), and points to `second` initialized `T` elements in one live
                // allocation with `second * size_of::<T>() <= isize::MAX`.
                Ok(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), second) })
            }
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `None`
                // only on `Err(status)`, where `second` equals `encode_status(status)`, which
                // equals `status.into_raw() as u32 as usize` by `encode_status`'s safety-usable
                // invariant.
                Err(unsafe { decode_status(second) })
            }
        }
    }
}

impl<T> TwoRegs for Result<&[T], zx_status::Status> {}

impl<T> sealed::TwoRegs for Result<&mut [T], zx_status::Status> {
    type First = Option<NonNull<T>>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(Some(NonNull::from(slice).cast::<T>()), slice.len())` (preserving unique write
    /// provenance, non-nullness, and `T` alignment) for `Ok(slice)`, and
    /// `(None, encode_status(status))` for `Err(status)`.
    #[inline(always)]
    fn encode(self) -> (Option<NonNull<T>>, usize) {
        match self {
            Ok(slice) => {
                let len = slice.len();
                (Some(NonNull::from(slice).cast::<T>()), len)
            }
            Err(status) => (None, encode_status(status)),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<NonNull<T>>, second: usize) -> Self {
        match first {
            Some(ptr) => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode` on `Ok(slice)` for a valid `&'a mut [T]` (or subtype outliving
                // `'a`), `decode` is called at most once, and the exclusive borrow remains live
                // with no external or conflicting accesses and with provenance preserved through
                // `decode` and for all of `'a`. By `Self::encode`'s safety-usable invariant, `ptr`
                // was obtained from `NonNull::from(slice).cast::<T>()`, preserving unique slice
                // provenance, non-nullness, and `T` alignment (including when `second == 0` or `T`
                // is zero-sized), and points to `second` initialized `T` elements in one live
                // allocation with `second * size_of::<T>() <= isize::MAX`, exclusively accessible
                // for reads and writes for all of `'a`.
                Ok(unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), second) })
            }
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `None`
                // only on `Err(status)`, where `second` equals `encode_status(status)`, which
                // equals `status.into_raw() as u32 as usize` by `encode_status`'s safety-usable
                // invariant.
                Err(unsafe { decode_status(second) })
            }
        }
    }
}

impl<T> TwoRegs for Result<&mut [T], zx_status::Status> {}

impl sealed::TwoRegs for Result<&CStr, zx_status::Status> {
    type First = Option<NonNull<u8>>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(Some(NonNull::from(bytes).cast::<u8>()), bytes.len())` where
    /// `bytes = cstr.to_bytes_with_nul()` (preserving slice provenance, non-nullness, trailing
    /// NUL, and no interior NULs) for `Ok(cstr)`, and `(None, encode_status(status))` for
    /// `Err(status)`.
    #[inline(always)]
    fn encode(self) -> (Option<NonNull<u8>>, usize) {
        match self {
            Ok(cstr) => {
                let bytes = cstr.to_bytes_with_nul();
                (Some(NonNull::from(bytes).cast::<u8>()), bytes.len())
            }
            Err(status) => (None, encode_status(status)),
        }
    }

    #[inline(always)]
    unsafe fn decode(first: Option<NonNull<u8>>, second: usize) -> Self {
        match first {
            Some(ptr) => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode` on `Ok(cstr)` for a valid `&'a CStr` (or subtype outliving `'a`),
                // and the shared borrow remains live with no mutation through `decode` and for all
                // of `'a`. By `Self::encode`'s safety-usable invariant, `(ptr, second)` came from
                // `cstr.to_bytes_with_nul()`, so `ptr` is non-null, preserves slice provenance,
                // and points to `second` initialized `u8` bytes in one live allocation with
                // `second <= isize::MAX`, valid for shared reads for `'a`.
                let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), second) };
                // SAFETY: By `Self::encode`'s safety-usable invariant, `bytes` came from
                // `CStr::to_bytes_with_nul`, so it ends with a single NUL byte and contains no
                // interior NUL bytes.
                Ok(unsafe { CStr::from_bytes_with_nul_unchecked(bytes) })
            }
            None => {
                // SAFETY: By `decode`'s safety contract, `(first, second)` came unmodified from
                // `Self::encode`. By `Self::encode`'s safety-usable invariant, `first` is `None`
                // only on `Err(status)`, where `second` equals `encode_status(status)`, which
                // equals `status.into_raw() as u32 as usize` by `encode_status`'s safety-usable
                // invariant.
                Err(unsafe { decode_status(second) })
            }
        }
    }
}

impl TwoRegs for Result<&CStr, zx_status::Status> {}

/// `R`, re-encoded so that it is returned in two registers (`ScalarPair`) instead of through a
/// hidden `sret` slot.
///
/// `rustc` only returns a value in registers when its layout is a `Scalar` or `ScalarPair`. A
/// `Result<(Ptr, Word), Status>` has three scalars across its variants, so it is laid out as a
/// 16-byte `Memory` aggregate and returned via `sret` even though it fits in two registers.
/// `InRegs<R>` stores the two-scalar representation from [`TwoRegs`] (supporting niche-scalar plus
/// [`RegWord`] or `NonNull<T>` pairs, [`FullWordPair`] for a nicheless [`RegWord`] plus a
/// `<= 32`-bit [`RegWord`], `Option<RegWord>`, and `&[T]` / `&mut [T]` / `&CStr` slices paired
/// with `zx_status::Status`).
///
/// Use it only as the return type of narrow, outlined internal helpers; convert back with
/// [`InRegs::into_inner`] immediately at the call site.
// Safety invariant: `(self.first, self.second)` was produced by `R::encode` in `InRegs::new` and
// is never modified while `self` exists. `InRegs` is neither `Copy` nor `Clone` and carries
// `PhantomData<R>`, keeping any borrows captured by `R` live and protected from external
// conflicting accesses (according to `R`'s variance) until `self` is consumed by `into_inner` or
// dropped; `InRegs`'s own `Debug` impls only form temporary shared views derived from the encoded
// fields that end before `Debug::fmt` returns and preserve provenance.
#[must_use]
pub struct InRegs<R: TwoRegs> {
    first: R::First,
    second: R::Second,
    _marker: core::marker::PhantomData<R>,
}
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<(NonNull<()>, u32), zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<(NonNull<()>, bool), zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<(NonNull<()>, NonNull<u8>), zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<FullWordPair<u64, u32>, zx_status::Status>>>()
        == core::mem::size_of::<(usize, u64)>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<Option<u64>, zx_status::Status>>>()
        == core::mem::size_of::<(usize, u64)>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<&[u8], zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<&mut [u8], zx_status::Status>>>()
        == 2 * core::mem::size_of::<usize>()
);
zr::static_assert!(
    core::mem::size_of::<InRegs<Result<&CStr, zx_status::Status>>>()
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
        // SAFETY: By `InRegs`'s safety invariant, `(self.first, self.second)` was produced
        // unmodified by `R::encode` for the same `R` (or a subtype via `PhantomData<R>`'s
        // variance). Because `InRegs` is not `Copy`/`Clone` and `into_inner` consumes `self` by
        // value, `R::decode` is called at most once for this encoded pair. `PhantomData<R>` keeps
        // any borrows captured by `R` live and free of external conflicting accesses from
        // `InRegs::new` through `into_inner` and for `R`'s lifetimes, and any intervening
        // `Debug::fmt` calls on `&self` only form temporary shared views derived from the encoded
        // fields that end before `self` is moved into `into_inner` and preserve provenance.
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
    W: RegWord + core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<(&P, W), zx_status::Status> = match &self.first {
            Some(p) => Ok((p, W::from_word(self.second))),
            None => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `None` only for `Err(status)`, where `self.second`
                // equals `encode_status(status)`; by `encode_status`'s safety-usable invariant,
                // `self.second` equals `status.into_raw() as u32 as usize`.
                Err(unsafe { decode_status(self.second) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<P, T> core::fmt::Debug for InRegs<Result<(P, NonNull<T>), zx_status::Status>>
where
    P: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<(&P, NonNull<T>), zx_status::Status> = match &self.first {
            Some(p) => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `Some` only on `Ok((_, ptr))`, where `self.second`
                // equals `ptr.as_ptr()` for a `NonNull<T>` and is therefore non-null.
                Ok((p, unsafe { NonNull::new_unchecked(self.second) }))
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `None` only on `Err(status)`, where `self.second`
                // was created via `without_provenance_mut(encode_status(status))`, so
                // `self.second.addr()` equals `encode_status(status)`, which equals
                // `status.into_raw() as u32 as usize` by `encode_status`'s safety-usable
                // invariant.
                Err(unsafe { decode_status(self.second.addr()) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<P, W> core::fmt::Debug for InRegs<Result<FullWordPair<P, W>, zx_status::Status>>
where
    P: RegWord + core::fmt::Debug,
    W: RegWord + core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        const {
            assert!(
                core::mem::size_of::<W>() <= core::mem::size_of::<u32>(),
                "FullWordPair requires W to fit in the upper 32 bits of the second register",
            );
        };
        let decoded: Result<FullWordPair<P, W>, zx_status::Status> =
            match NonZero::new(self.second as i32) {
                Some(err) => Err(zx_status::Status::from(err)),
                None => Ok(FullWordPair(
                    P::from_word(self.first),
                    W::from_word((self.second >> 32) as usize),
                )),
            };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<P> core::fmt::Debug for InRegs<Result<Option<P>, zx_status::Status>>
where
    P: RegWord + core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<Option<P>, zx_status::Status> = match NonZero::new(self.second as i32) {
            Some(err) => Err(zx_status::Status::from(err)),
            None if self.second == 0 => Ok(None),
            None => Ok(Some(P::from_word(self.first))),
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<T> core::fmt::Debug for InRegs<Result<&[T], zx_status::Status>>
where
    T: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<&[T], zx_status::Status> = match self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode` on `Ok(slice)` for a valid `&'a [T]` (or subtype outliving `'a`), and
                // `PhantomData` keeps the shared borrow live with no non-`UnsafeCell` mutation
                // while `&self` is borrowed for `fmt`. `ptr` was obtained from
                // `NonNull::from(slice).cast::<T>()`, preserving slice provenance, non-nullness,
                // and `T` alignment (including when `self.second == 0` or `T` is zero-sized), and
                // points to `self.second` initialized `T` elements in one live allocation with
                // `self.second * size_of::<T>() <= isize::MAX`.
                Ok(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), self.second) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `None` only on `Err(status)`, where `self.second`
                // equals `encode_status(status)`, which equals `status.into_raw() as u32 as usize`
                // by `encode_status`'s safety-usable invariant.
                Err(unsafe { decode_status(self.second) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<T> core::fmt::Debug for InRegs<Result<&mut [T], zx_status::Status>>
where
    T: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<&[T], zx_status::Status> = match self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode` on `Ok(slice)` for a valid `&'a mut [T]` (or subtype outliving `'a`),
                // `InRegs` is not `Copy`/`Clone`, and `PhantomData` keeps the exclusive borrow
                // held while `self` exists. Borrowing `&self` prevents `into_inner(self)` from
                // running during `fmt`, so no mutable reference aliases the slice for the duration
                // of `fmt`; creating a temporary shared `&[T]` from the raw pointer `ptr` (derived
                // via `NonNull::from(slice).cast::<T>()`) preserves `ptr`'s underlying write
                // provenance for a subsequent `into_inner`. `ptr` is non-null, aligned for `T`
                // (including when `self.second == 0` or `T` is zero-sized), and points to
                // `self.second` initialized `T` elements in one live allocation with
                // `self.second * size_of::<T>() <= isize::MAX`, valid for shared reads with no
                // non-`UnsafeCell` mutation during `fmt`.
                Ok(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), self.second) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `None` only on `Err(status)`, where `self.second`
                // equals `encode_status(status)`, which equals `status.into_raw() as u32 as usize`
                // by `encode_status`'s safety-usable invariant.
                Err(unsafe { decode_status(self.second) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl core::fmt::Debug for InRegs<Result<&CStr, zx_status::Status>> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<&CStr, zx_status::Status> = match self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode` on `Ok(cstr)` for a valid `&'a CStr` (or subtype outliving `'a`), where
                // `(ptr, self.second)` came from `cstr.to_bytes_with_nul()`, and `PhantomData`
                // keeps the shared borrow live with no mutation while `&self` is borrowed for
                // `fmt`. `ptr` is non-null, preserves slice provenance, and points to
                // `self.second` initialized `u8` bytes in one live allocation with
                // `self.second <= isize::MAX`, valid for shared reads during `fmt`.
                let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), self.second) };
                // SAFETY: By `sealed::TwoRegs::encode`'s safety-usable invariant, `bytes` came
                // from `CStr::to_bytes_with_nul`, so it ends with a single NUL byte and contains
                // no interior NUL bytes.
                Ok(unsafe { CStr::from_bytes_with_nul_unchecked(bytes) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant and `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `(self.first, self.second)` came unmodified from
                // `encode`, and `self.first` is `None` only on `Err(status)`, where `self.second`
                // equals `encode_status(status)`, which equals `status.into_raw() as u32 as usize`
                // by `encode_status`'s safety-usable invariant.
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

    use super::{FullWordPair, InRegs, RegWord};
    use core::ffi::CStr;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicUsize, Ordering};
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
        fn assert_round_trip<W: RegWord + Eq + core::fmt::Debug>(word: W) {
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

    /// Verifies `Debug` matches the decoded `Result` for the remaining `TwoRegs` variants.
    #[test]
    fn debug_matches_result_extended() {
        #[derive(Debug)]
        struct NonCopy<'a>(&'a AtomicUsize);

        impl Drop for NonCopy<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Result<(P, NonNull<T>), Status>
        let drops = AtomicUsize::new(0);
        let mut target = 0x1234_u32;
        let ptr = NonNull::from(&mut target);
        {
            let encoded: InRegs<Result<(NonCopy<'_>, NonNull<u32>), Status>> =
                InRegs::new(Ok((NonCopy(&drops), ptr)));
            assert_eq!(
                std::format!("{encoded:?}"),
                std::format!("{:?}", Ok::<_, Status>((NonCopy(&AtomicUsize::new(0)), ptr))),
            );
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        for status in [Status::NO_MEMORY, Status::err_from_raw(i32::MIN)] {
            let err: InRegs<Result<(NonCopy<'_>, NonNull<u32>), Status>> = InRegs::new(Err(status));
            let expected: Result<(NonCopy<'_>, NonNull<u32>), Status> = Err(status);
            assert_eq!(std::format!("{err:?}"), std::format!("{expected:?}"));
        }

        // Result<FullWordPair<P, W>, Status>
        let pair = FullWordPair(0xdead_beef_cafe_babe_u64, 0x1234_5678_u32);
        let ok_pair: InRegs<Result<FullWordPair<u64, u32>, Status>> = InRegs::new(Ok(pair));
        assert_eq!(std::format!("{ok_pair:?}"), std::format!("{:?}", Ok::<_, Status>(pair)));
        let err_pair: InRegs<Result<FullWordPair<u64, u32>, Status>> =
            InRegs::new(Err(Status::INTERNAL));
        assert_eq!(
            std::format!("{err_pair:?}"),
            std::format!("{:?}", Err::<FullWordPair<u64, u32>, _>(Status::INTERNAL)),
        );

        // Result<Option<P>, Status>
        for value in [None, Some(42_u64)] {
            let encoded: InRegs<Result<Option<u64>, Status>> = InRegs::new(Ok(value));
            assert_eq!(std::format!("{encoded:?}"), std::format!("{:?}", Ok::<_, Status>(value)));
        }
        let err_opt: InRegs<Result<Option<u64>, Status>> = InRegs::new(Err(Status::BAD_STATE));
        assert_eq!(
            std::format!("{err_opt:?}"),
            std::format!("{:?}", Err::<Option<u64>, _>(Status::BAD_STATE)),
        );

        // Result<&[T], Status>
        let data = [1_u8, 2, 3];
        let ok_slice: InRegs<Result<&[u8], Status>> = InRegs::new(Ok(&data[..]));
        assert_eq!(std::format!("{ok_slice:?}"), std::format!("{:?}", Ok::<_, Status>(&data[..])));
        let err_slice: InRegs<Result<&[u8], Status>> = InRegs::new(Err(Status::OUT_OF_RANGE));
        assert_eq!(
            std::format!("{err_slice:?}"),
            std::format!("{:?}", Err::<&[u8], _>(Status::OUT_OF_RANGE)),
        );

        // Result<&mut [T], Status> (also verifies mutation after formatting)
        let mut buf = [10_u32, 20, 30];
        let ok_mut: InRegs<Result<&mut [u32], Status>> = InRegs::new(Ok(&mut buf[..]));
        assert_eq!(
            std::format!("{ok_mut:?}"),
            std::format!("{:?}", Ok::<_, Status>(&[10_u32, 20, 30][..])),
        );
        let decoded_mut = ok_mut.into_inner().unwrap();
        decoded_mut[0] = 99;
        assert_eq!(buf, [99, 20, 30]);
        let err_mut: InRegs<Result<&mut [u32], Status>> = InRegs::new(Err(Status::INVALID_ARGS));
        assert_eq!(
            std::format!("{err_mut:?}"),
            std::format!("{:?}", Err::<&mut [u32], _>(Status::INVALID_ARGS)),
        );

        // Result<&CStr, Status>
        let ok_cstr: InRegs<Result<&CStr, Status>> = InRegs::new(Ok(c"hello"));
        assert_eq!(std::format!("{ok_cstr:?}"), std::format!("{:?}", Ok::<_, Status>(c"hello")));
        let err_cstr: InRegs<Result<&CStr, Status>> = InRegs::new(Err(Status::IO_DATA_INTEGRITY));
        assert_eq!(
            std::format!("{err_cstr:?}"),
            std::format!("{:?}", Err::<&CStr, _>(Status::IO_DATA_INTEGRITY)),
        );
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

    #[test]
    fn round_trip_bool_and_signed_words() {
        let mut x = 7u32;
        let ptr = NonNull::from(&mut x);
        for flag in [false, true] {
            let decoded: Result<(NonNull<u32>, bool), Status> =
                InRegs::new(Ok((ptr, flag))).into_inner();
            assert_eq!(decoded, Ok((ptr, flag)));
        }
        for val in [i32::MIN, -1, 0, 1, i32::MAX] {
            let decoded: Result<(NonNull<u32>, i32), Status> =
                InRegs::new(Ok((ptr, val))).into_inner();
            assert_eq!(decoded, Ok((ptr, val)));
        }
        let min_err = Status::err_from_raw(i32::MIN);
        let decoded: Result<(NonNull<u32>, bool), Status> = InRegs::new(Err(min_err)).into_inner();
        assert_eq!(decoded, Err(min_err));
    }

    /// Verifies `RegWord::from_word` inspects only the low `size_of::<Self>()` bytes.
    #[test]
    fn reg_word_from_word_ignores_upper_bits() {
        use super::sealed::RegWord as _;

        let upper_u8_mask = !0xffusize;
        assert!(!bool::from_word(0));
        assert!(!bool::from_word(0x0100));
        assert!(!bool::from_word(upper_u8_mask));
        assert!(bool::from_word(1));
        assert!(bool::from_word(0x0101));
        assert!(bool::from_word(upper_u8_mask | 0x01));
        assert_eq!(u8::from_word(upper_u8_mask | 0x42), 0x42);
        assert_eq!(i8::from_word(upper_u8_mask | 0xfe), -2);
        assert_eq!(<[u8; 2]>::from_word(!0xffffusize | 0x3412), [0x12, 0x34]);
    }

    #[test]
    fn round_trip_non_null_pair() {
        let drops = AtomicUsize::new(0);
        let mut target = 0x1234u32;
        let ptr = NonNull::from(&mut target);
        let res: Result<(DropCounter<'_>, NonNull<u32>), Status> =
            InRegs::new(Ok((DropCounter(&drops), ptr))).into_inner();
        let (counter, decoded_ptr) = res.ok().unwrap();
        assert_eq!(decoded_ptr, ptr);
        // SAFETY: `target` is still live and uniquely borrowed via `decoded_ptr`.
        unsafe { *decoded_ptr.as_ptr() = 0x5678 };
        drop(counter);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(target, 0x5678);

        for status in [Status::NO_MEMORY, Status::err_from_raw(i32::MIN)] {
            let res: Result<(DropCounter<'_>, NonNull<u32>), Status> =
                InRegs::new(Err(status)).into_inner();
            assert_eq!(res.err(), Some(status));
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn round_trip_full_word_pairs() {
        for first in [0u64, 1, 0xdead_beef_cafe_babe, u64::MAX] {
            for second in [0u8, 1, 0x7f, 0xff] {
                let decoded: Result<FullWordPair<u64, u8>, Status> =
                    InRegs::new(Ok(FullWordPair(first, second))).into_inner();
                assert_eq!(decoded, Ok(FullWordPair(first, second)));
            }
        }
        for first in [i64::MIN, -1, 0, i64::MAX] {
            for second in [i32::MIN, -1, 0, i32::MAX] {
                let decoded: Result<FullWordPair<i64, i32>, Status> =
                    InRegs::new(Ok(FullWordPair(first, second))).into_inner();
                assert_eq!(decoded, Ok(FullWordPair(first, second)));
            }
        }
        for status in [Status::NOT_FOUND, Status::INTERNAL, Status::err_from_raw(i32::MIN)] {
            let decoded: Result<FullWordPair<u64, u32>, Status> =
                InRegs::new(Err(status)).into_inner();
            assert_eq!(decoded, Err(status));
        }
    }

    #[test]
    fn round_trip_option_word() {
        for value in [None, Some(0u64), Some(1), Some(u64::MAX)] {
            let decoded: Result<Option<u64>, Status> = InRegs::new(Ok(value)).into_inner();
            assert_eq!(decoded, Ok(value));
        }
        for value in [None, Some(i64::MIN), Some(-1), Some(0), Some(i64::MAX)] {
            let decoded: Result<Option<i64>, Status> = InRegs::new(Ok(value)).into_inner();
            assert_eq!(decoded, Ok(value));
        }
        for status in [Status::BAD_STATE, Status::err_from_raw(i32::MIN)] {
            let decoded: Result<Option<u64>, Status> = InRegs::new(Err(status)).into_inner();
            assert_eq!(decoded, Err(status));
        }
    }

    #[test]
    fn round_trip_slices_and_cstr() {
        let data = [1u8, 2, 3, 4];
        assert_eq!(InRegs::new(Ok(&data[..])).into_inner(), Ok(&data[..]));
        let empty: &[u8] = &[];
        assert_eq!(InRegs::new(Ok(empty)).into_inner(), Ok(empty));
        let zst: &[()] = &[(), (), ()];
        assert_eq!(InRegs::new(Ok(zst)).into_inner(), Ok(zst));
        assert_eq!(
            InRegs::<Result<&[u8], Status>>::new(Err(Status::OUT_OF_RANGE)).into_inner(),
            Err(Status::OUT_OF_RANGE),
        );

        let mut buf = [10u32, 20, 30];
        let decoded = InRegs::new(Ok(&mut buf[..])).into_inner().unwrap();
        decoded[1] = 99;
        assert_eq!(buf, [10, 99, 30]);
        let empty_mut: &mut [u32] = &mut [];
        assert_eq!(InRegs::new(Ok(empty_mut)).into_inner().unwrap().len(), 0);
        let mut zst_mut = [(), ()];
        assert_eq!(InRegs::new(Ok(&mut zst_mut[..])).into_inner().unwrap().len(), 2);
        assert_eq!(
            InRegs::<Result<&mut [u32], Status>>::new(Err(Status::INVALID_ARGS)).into_inner(),
            Err(Status::INVALID_ARGS),
        );

        for cstr in [c"", c"hello"] {
            let decoded: Result<&CStr, Status> = InRegs::new(Ok(cstr)).into_inner();
            assert_eq!(decoded, Ok(cstr));
        }
        assert_eq!(
            InRegs::<Result<&CStr, Status>>::new(Err(Status::IO_DATA_INTEGRITY)).into_inner(),
            Err(Status::IO_DATA_INTEGRITY),
        );
    }
}
