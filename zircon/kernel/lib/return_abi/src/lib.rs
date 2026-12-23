// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Narrow return-ABI wrapper types for keeping internal kernel Rust results in registers
//! (`ScalarPair`) instead of returning them through a hidden `sret` slot.

#![no_std]

#[cfg(test)]
extern crate self as return_abi;

pub use return_abi_macro::in_regs;

use core::ffi::CStr;
use core::mem::ManuallyDrop;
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
    pub trait RawSlot: Copy {
        /// Encodes `status` into the raw second-register slot.
        ///
        /// # Safety-usable invariant
        ///
        /// Stores `status.into_raw() as u32 as usize` so that [`Self::decode_status`] returns
        /// `status` (using `without_provenance_mut` for pointer slots).
        fn encode_status(status: zx_status::Status) -> Self;

        /// Decodes a [`zx_status::Status`] produced by [`Self::encode_status`].
        ///
        /// # Safety
        ///
        /// The caller must ensure that `self` was produced unmodified by [`Self::encode_status`].
        unsafe fn decode_status(self) -> zx_status::Status;
    }

    impl RawSlot for usize {
        #[inline(always)]
        fn encode_status(status: zx_status::Status) -> Self {
            super::encode_status(status)
        }

        #[inline(always)]
        unsafe fn decode_status(self) -> zx_status::Status {
            // SAFETY: By `decode_status`'s safety contract and `usize::encode_status`'s
            // safety-usable invariant, `self` equals `super::encode_status(status)`.
            unsafe { super::decode_status(self) }
        }
    }

    impl RawSlot for *mut () {
        #[inline(always)]
        fn encode_status(status: zx_status::Status) -> Self {
            core::ptr::without_provenance_mut(super::encode_status(status))
        }

        #[inline(always)]
        unsafe fn decode_status(self) -> zx_status::Status {
            // SAFETY: By `decode_status`'s safety contract and `(*mut ())::encode_status`'s
            // safety-usable invariant, `self` came from
            // `without_provenance_mut(super::encode_status(status))`, so `self.addr()` equals
            // `super::encode_status(status)`.
            unsafe { super::decode_status(self.addr()) }
        }
    }

    /// Internal dispatch trait mapping the `Ok` payload `Self` of `Result<Self, Status>` to its
    /// two register fields, allowing [`super::TwoRegOk`] to coexist with [`super::FullWordPair`]
    /// and `Option<P>` without overlapping `TwoRegs` impls.
    pub trait StatusResultPayload: Sized {
        type First;
        type Second;
        /// Marker type carried only in [`super::InRegs`]'s `PhantomData` (contributing zero size
        /// to `InRegs`) alongside `R` to propagate `!Send`/`!Sync` auto traits and drop-check
        /// ownership from payloads erased into `Second`. Because `InRegs<R>` projects associated
        /// types of `R`, it is unconditionally invariant in `R` (it does not preserve the erased
        /// payload's variance), and `ManuallyDrop<R::Second>` makes `*mut ()` slots conservatively
        /// `!Send + !Sync`.
        type Marker;

        fn encode_result(res: Result<Self, zx_status::Status>) -> (Self::First, Self::Second);

        /// # Safety
        ///
        /// Same contract as [`TwoRegs::decode`] for `Result<Self, zx_status::Status>`.
        unsafe fn decode_result(
            first: Self::First,
            second: Self::Second,
        ) -> Result<Self, zx_status::Status>;
    }

    pub trait TwoRegs: Sized {
        /// First register field (e.g. `Option<P>` for a niche-bearing pointer type `P`).
        type First;
        /// Second register field (e.g. `usize`, `u64`, or `*mut ()`).
        type Second;
        /// Additional marker type carried only in [`super::InRegs`]'s `PhantomData` (contributing
        /// zero size to `InRegs`) to propagate `!Send`/`!Sync` auto traits and drop-check ownership
        /// from payloads erased into `Second`. Because `InRegs<R>` projects associated types of
        /// `R`, it is unconditionally invariant in `R` (it does not preserve the erased payload's
        /// variance), and `ManuallyDrop<R::Second>` makes `*mut ()` slots conservatively
        /// `!Send + !Sync`.
        type Marker;

        /// Encodes `self` into its two register fields.
        fn encode(self) -> (Self::First, Self::Second);

        /// Decodes the two register fields back into `Self`.
        ///
        /// # Safety
        ///
        /// The caller must ensure all of the following:
        ///
        /// - `(first, second)` was produced by [`Self::encode`] for the same `Self` (or a subtype
        ///   of `Self` whose `First` and `Marker` are subtypes of `Self::First` and
        ///   `Self::Marker`) and has not been modified since.
        /// - `decode` is called at most once for each result of [`Self::encode`].
        /// - If `Self`, `Self::First`, or `Self::Marker` is `!Send`, `decode` is called on the
        ///   same thread that called [`Self::encode`]; if any of them is `!Sync`, permitted
        ///   temporary shared accesses are never concurrent across threads (no shared reference
        ///   crosses threads; any cross-thread move of a `Send` value happens-before subsequent
        ///   accesses).
        /// - Any borrows captured by `Self`, `Self::First`, or `Self::Marker` (shared or exclusive)
        ///   remain live and unviolated from [`Self::encode`] through `decode` and for the duration
        ///   of their lifetimes: no non-`UnsafeCell` mutation for shared borrows, and no external
        ///   or conflicting accesses for exclusive borrows (temporary shared accesses derived from
        ///   the encoded fields that end before `decode` and preserve provenance are permitted).
        unsafe fn decode(first: Self::First, second: Self::Second) -> Self;
    }
}

/// A `Copy` scalar type (`usize` or `*mut ()`) used as the raw second-register representation for
/// [`RegSlot`].
///
/// Sealed so downstream [`RegSlot`] implementations cannot introduce aggregates or mismatched
/// scalars that silently fall back to `sret`.
pub trait RawSlot: sealed::RawSlot + Copy {}

impl RawSlot for usize {}
impl RawSlot for *mut () {}

/// A value that fits in the second register of `InRegs<Result<T, zx_status::Status>>` by
/// round-tripping through a sealed [`RawSlot`] (`usize` for integers, `*mut ()` for pointers so
/// provenance is preserved).
///
/// Owned `Drop` types may implement this trait; [`InRegs`]'s `Drop` implementation decodes and
/// drops them if an encoded `Ok` value is discarded without calling [`InRegs::into_inner`].
///
/// This trait is intentionally safe to implement: `Raw` is sealed, [`InRegs`] never inspects an
/// `Ok` slot as a `Status`, and [`InRegs`] is responsible for upholding [`RegSlot::from_raw`]'s
/// precondition when calling it. There is no blanket impl over [`RegWord`] so that `return_abi`
/// remains free to implement `RegSlot` for `#[fundamental]` types (such as `&T` / `&mut T`) in
/// the future without coherence conflicts. Types implementing both `RegSlot<Raw = usize>` and
/// [`RegWord`] must use a matching word encoding (for example, delegating `RegSlot` to
/// [`RegWord::into_word`] and [`RegWord::from_word`]) so `Debug` for
/// `InRegs<Result<(P, W), zx_status::Status>>` agrees with [`InRegs::into_inner`]; a mismatch
/// produces inaccurate debug output rather than UB because [`RegWord::from_word`] is safe.
pub trait RegSlot: Sized {
    /// Raw register representation (`usize` or `*mut ()`).
    type Raw: RawSlot;

    /// Encodes `self` into its raw second-register representation, transferring any ownership
    /// obligation without running `Drop`.
    fn into_raw(self) -> Self::Raw;

    /// Reconstructs `Self` from a raw value produced by [`Self::into_raw`].
    ///
    /// # Safety
    ///
    /// The caller must ensure all of the following:
    ///
    /// - `raw` was produced by [`Self::into_raw`] for the same `Self` (or a subtype of `Self`) and
    ///   has not been modified since.
    /// - `from_raw` is called at most once for each result of [`Self::into_raw`].
    /// - If `Self` is `!Send`, `from_raw` is called on the same thread that called
    ///   [`Self::into_raw`]; if `Self` is `!Sync`, permitted temporary shared accesses are never
    ///   concurrent across threads (no shared reference crosses threads; any cross-thread move of
    ///   a `Send` value happens-before subsequent accesses).
    /// - Any borrows captured by `Self` (shared or exclusive) remain live and unviolated from
    ///   [`Self::into_raw`] through `from_raw` and for the duration of `Self`'s lifetimes: no
    ///   non-`UnsafeCell` mutation for shared borrows, and no external or conflicting accesses for
    ///   exclusive borrows (temporary shared accesses derived from `raw` that end before
    ///   `from_raw` and preserve provenance are permitted).
    unsafe fn from_raw(raw: Self::Raw) -> Self;
}

/// An `Ok` payload type that can be returned in `InRegs<Result<Self, zx_status::Status>>` as a
/// niche-bearing scalar [`Self::First`] paired with a [`RegSlot`] [`Self::Second`].
///
/// [`Self::First`] must have a niche and satisfy `align == size <= size_of::<usize>()` (enforced
/// at compile time) so `Option<Self::First>` carries the `Ok`/`Err` discriminant without growing.
/// Downstream crates may implement this trait directly on local structs or enums whose `Result`
/// cannot implement a trait directly due to Rust's orphan rules. Owned `Drop` fields encoded into
/// `Self::First` or `Self::Second` are decoded and dropped if the enclosing [`InRegs`] is dropped
/// unconsumed.
pub trait TwoRegOk: Sized {
    /// First register payload (stored as `Option<Self::First>`).
    type First;
    /// Second register payload (stored as `<Self::Second as RegSlot>::Raw`, sharing the register
    /// with `zx_status::Status` on `Err`).
    type Second: RegSlot;

    /// Splits `self` into its two register payloads.
    fn encode(self) -> (Self::First, Self::Second);

    /// Reconstructs `Self` from `first` and a round-tripped `second` produced by [`Self::encode`].
    ///
    /// # Safety
    ///
    /// The caller must ensure all of the following:
    ///
    /// - `first` was produced unmodified by `(first, orig_second) = Self::encode(...)` for the
    ///   same `Self` (or a subtype `S` of `Self` whose `First` and `Second` are subtypes of
    ///   `Self::First` and `Self::Second`), and `second` was produced by
    ///   `<Self::Second as RegSlot>::from_raw(orig_second.into_raw())` with no modification to
    ///   the intermediate raw slot. Because [`RegSlot`] is a safe trait, `decode` may only rely on
    ///   `second` matching `orig_second` when `Self::Second`'s [`RegSlot`] implementation
    ///   guarantees faithful round-tripping.
    /// - `decode` is called at most once for each result of [`Self::encode`].
    /// - If `Self`, `Self::First`, or `Self::Second` is `!Send`, `decode` is called on the same
    ///   thread that called [`Self::encode`]; if any of them is `!Sync`, permitted temporary
    ///   shared accesses are never concurrent across threads (no shared reference crosses threads;
    ///   any cross-thread move of a `Send` value happens-before subsequent accesses).
    /// - Any borrows captured by `Self`, `Self::First`, or `Self::Second` (shared or exclusive)
    ///   remain live and unviolated from [`Self::encode`] through `decode` and for the duration of
    ///   their lifetimes: no non-`UnsafeCell` mutation for shared borrows, and no external or
    ///   conflicting accesses for exclusive borrows (temporary shared accesses derived from the
    ///   encoded fields that end before `decode` and preserve provenance are permitted, e.g. during
    ///   `Debug::fmt` on built-in slice/`CStr` payloads).
    unsafe fn decode(first: Self::First, second: Self::Second) -> Self;
}

/// A `Copy` value that fits in one register word and round-trips through `usize` via
/// zero-extension.
///
/// Implemented for primitive integers, `bool`, `()`, and byte arrays `[u8; N]` up to word size.
/// Downstream integer newtypes may implement this trait for use with [`FullWordPair`] and
/// `Option<P>` inside [`InRegs`] (and implement [`RegSlot`] with `type Raw = usize` delegating to
/// [`RegWord::into_word`] and [`RegWord::from_word`] to also appear in `(P, S)` or
/// [`TwoRegOk::Second`]). Types implementing both `RegWord` and `RegSlot<Raw = usize>` must use a
/// matching word encoding so `Debug` for `InRegs<Result<(P, W), zx_status::Status>>` agrees with
/// [`InRegs::into_inner`]. Returning unexpected bits from `into_word` or using a mismatched
/// `RegSlot` encoding can corrupt the decoded logical or formatted value, but cannot cause
/// undefined behavior in this crate.
pub trait RegWord: Copy {
    /// Encodes `self` into the low `size_of::<Self>()` bytes of a `usize`, zero-extending any
    /// remaining upper bits.
    fn into_word(self) -> usize;

    /// Reconstructs `Self` from the low `size_of::<Self>()` bytes of `word`, ignoring any upper
    /// bits.
    fn from_word(word: usize) -> Self;
}

macro_rules! impl_reg_word_int {
    ($($ty:ty => $unsigned:ty),* $(,)?) => {
        $(
            impl RegWord for $ty {
                /// # Safety-usable invariant
                ///
                /// Returns `self` zero-extended via its same-width unsigned integer type to
                /// `usize` (identity for `usize`).
                #[inline(always)]
                fn into_word(self) -> usize {
                    const { assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<$ty>()) };
                    self as $unsigned as usize
                }

                /// # Safety-usable invariant
                ///
                /// Returns `word as Self` (identity for `usize`).
                #[inline(always)]
                fn from_word(word: usize) -> Self {
                    const { assert!(core::mem::size_of::<usize>() >= core::mem::size_of::<$ty>()) };
                    word as Self
                }
            }

            impl RegSlot for $ty {
                type Raw = usize;

                /// # Safety-usable invariant
                ///
                /// Returns `self.into_word()` (identity for `usize`).
                #[inline(always)]
                fn into_raw(self) -> usize {
                    self.into_word()
                }

                /// # Safety-usable invariant
                ///
                /// Returns `Self::from_word(raw)` (identity for `usize`).
                #[inline(always)]
                unsafe fn from_raw(raw: usize) -> Self {
                    Self::from_word(raw)
                }
            }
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

impl RegWord for bool {
    #[inline(always)]
    fn into_word(self) -> usize {
        self as usize
    }

    #[inline(always)]
    fn from_word(word: usize) -> Self {
        (word as u8) != 0
    }
}

impl RegSlot for bool {
    type Raw = usize;

    #[inline(always)]
    fn into_raw(self) -> usize {
        self.into_word()
    }

    #[inline(always)]
    unsafe fn from_raw(raw: usize) -> Self {
        Self::from_word(raw)
    }
}

impl RegWord for () {
    #[inline(always)]
    fn into_word(self) -> usize {
        0
    }

    #[inline(always)]
    fn from_word(_word: usize) -> Self {}
}

impl RegSlot for () {
    type Raw = usize;

    #[inline(always)]
    fn into_raw(self) -> usize {
        self.into_word()
    }

    #[inline(always)]
    unsafe fn from_raw(raw: usize) -> Self {
        Self::from_word(raw)
    }
}

impl<const N: usize> RegWord for [u8; N] {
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

impl<const N: usize> RegSlot for [u8; N] {
    type Raw = usize;

    #[inline(always)]
    fn into_raw(self) -> usize {
        self.into_word()
    }

    #[inline(always)]
    unsafe fn from_raw(raw: usize) -> Self {
        Self::from_word(raw)
    }
}

impl<T> RegSlot for NonNull<T> {
    type Raw = *mut ();

    /// # Safety-usable invariant
    ///
    /// Returns `self.as_ptr().cast()`, which is non-null and preserves `self`'s provenance.
    #[inline(always)]
    fn into_raw(self) -> *mut () {
        self.as_ptr().cast()
    }

    #[inline(always)]
    unsafe fn from_raw(raw: *mut ()) -> Self {
        // SAFETY: By `RegSlot::from_raw`'s safety contract and `Self::into_raw`'s safety-usable
        // invariant, `raw` equals `ptr.as_ptr().cast()` for a `NonNull<T>`, so `raw.cast::<T>()`
        // is non-null with `ptr`'s provenance intact.
        unsafe { NonNull::new_unchecked(raw.cast()) }
    }
}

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
/// This trait is sealed to restrict implementations to this crate; downstream crates extend
/// [`InRegs`] by implementing [`RegSlot`], [`TwoRegOk`], or [`RegWord`]. [`InRegs`] enforces that
/// its private fields only hold encoded values by constructing them solely in [`InRegs::new`].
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

impl<P, S: RegSlot> TwoRegOk for (P, S) {
    type First = P;
    type Second = S;

    /// # Safety-usable invariant
    ///
    /// Returns `self` unmodified.
    #[inline(always)]
    fn encode(self) -> (P, S) {
        self
    }

    #[inline(always)]
    unsafe fn decode(first: P, second: S) -> Self {
        (first, second)
    }
}

impl<T> TwoRegOk for &[T] {
    type First = NonNull<T>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(NonNull::from(self).cast::<T>(), self.len())`, preserving slice provenance,
    /// non-nullness, and `T` alignment.
    #[inline(always)]
    fn encode(self) -> (NonNull<T>, usize) {
        let len = self.len();
        (NonNull::from(self).cast::<T>(), len)
    }

    #[inline(always)]
    unsafe fn decode(first: NonNull<T>, second: usize) -> Self {
        // SAFETY: By `TwoRegOk::decode`'s safety contract and `<usize as RegSlot>`'s identity
        // safety-usable invariants (`into_raw` / `from_raw`), `(first, second)` equals the pair
        // produced by `Self::encode` on a valid `&'a [T]` (or subtype outliving `'a`), and the
        // shared borrow remains live with no non-`UnsafeCell` mutation through `decode` and for
        // all of `'a`. By `Self::encode`'s safety-usable invariant, `first` came from
        // `NonNull::from(slice).cast::<T>()`, preserving slice provenance, non-nullness, and `T`
        // alignment (including when `second == 0` or `T` is zero-sized), and points to `second`
        // initialized `T` elements in one live allocation with `second * size_of::<T>() <=
        // isize::MAX`.
        unsafe { core::slice::from_raw_parts(first.as_ptr(), second) }
    }
}

impl<T> TwoRegOk for &mut [T] {
    type First = NonNull<T>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(NonNull::from(self).cast::<T>(), self.len())`, preserving unique write provenance,
    /// non-nullness, and `T` alignment.
    #[inline(always)]
    fn encode(self) -> (NonNull<T>, usize) {
        let len = self.len();
        (NonNull::from(self).cast::<T>(), len)
    }

    #[inline(always)]
    unsafe fn decode(first: NonNull<T>, second: usize) -> Self {
        // SAFETY: By `TwoRegOk::decode`'s safety contract and `<usize as RegSlot>`'s identity
        // safety-usable invariants (`into_raw` / `from_raw`), `(first, second)` equals the pair
        // produced by `Self::encode` on a valid `&'a mut [T]` (or subtype outliving `'a`),
        // `decode` is called at most once, and the exclusive borrow remains live with no external
        // or conflicting accesses and with provenance preserved through `decode` and for all of
        // `'a`. By `Self::encode`'s safety-usable invariant, `first` came from
        // `NonNull::from(slice).cast::<T>()`, preserving unique slice provenance, non-nullness,
        // and `T` alignment (including when `second == 0` or `T` is zero-sized), and points to
        // `second` initialized `T` elements in one live allocation with `second * size_of::<T>()
        // <= isize::MAX`, exclusively accessible for reads and writes for all of `'a`.
        unsafe { core::slice::from_raw_parts_mut(first.as_ptr(), second) }
    }
}

impl TwoRegOk for &CStr {
    type First = NonNull<u8>;
    type Second = usize;

    /// # Safety-usable invariant
    ///
    /// Returns `(NonNull::from(bytes).cast::<u8>(), bytes.len())` where
    /// `bytes = self.to_bytes_with_nul()`, preserving slice provenance, non-nullness, trailing
    /// NUL, and no interior NULs.
    #[inline(always)]
    fn encode(self) -> (NonNull<u8>, usize) {
        let bytes = self.to_bytes_with_nul();
        (NonNull::from(bytes).cast::<u8>(), bytes.len())
    }

    #[inline(always)]
    unsafe fn decode(first: NonNull<u8>, second: usize) -> Self {
        // SAFETY: By `TwoRegOk::decode`'s safety contract and `<usize as RegSlot>`'s identity
        // safety-usable invariants (`into_raw` / `from_raw`), `(first, second)` equals the pair
        // produced by `Self::encode` on a valid `&'a CStr` (or subtype outliving `'a`), and the
        // shared borrow remains live with no mutation through `decode` and for all of `'a`. By
        // `Self::encode`'s safety-usable invariant, `(first, second)` came from
        // `cstr.to_bytes_with_nul()`, so `first` is non-null, preserves slice provenance, and
        // points to `second` initialized `u8` bytes in one live allocation with `second <=
        // isize::MAX`, valid for shared reads for `'a`.
        let bytes = unsafe { core::slice::from_raw_parts(first.as_ptr(), second) };
        // SAFETY: By `Self::encode`'s safety-usable invariant, `bytes` came from
        // `CStr::to_bytes_with_nul`, so it ends with a single NUL byte and contains no interior NUL
        // bytes.
        unsafe { CStr::from_bytes_with_nul_unchecked(bytes) }
    }
}

impl<T: TwoRegOk> sealed::StatusResultPayload for T {
    type First = Option<T::First>;
    type Second = <T::Second as RegSlot>::Raw;
    type Marker = T::Second;

    /// # Safety-usable invariant
    ///
    /// For `Ok(value)`, returns `(Some(first), second.into_raw())` where
    /// `(first, second) = value.encode()`. For `Err(status)`, returns
    /// `(None, <Self::Second as sealed::RawSlot>::encode_status(status))`.
    #[inline(always)]
    fn encode_result(res: Result<Self, zx_status::Status>) -> (Self::First, Self::Second) {
        const { assert_niche_scalar::<T::First>() };
        match res {
            Ok(value) => {
                let (first, second) = value.encode();
                (Some(first), second.into_raw())
            }
            Err(status) => (None, <Self::Second as sealed::RawSlot>::encode_status(status)),
        }
    }

    #[inline(always)]
    unsafe fn decode_result(
        first: Self::First,
        second: Self::Second,
    ) -> Result<Self, zx_status::Status> {
        const { assert_niche_scalar::<T::First>() };
        match first {
            Some(first) => {
                // SAFETY: By `decode_result`'s safety contract and `encode_result`'s safety-usable
                // invariant, `first` is `Some` only on `Ok(value)` where `second` came unmodified
                // from `orig_second.into_raw()` for `T::Second` (or a subtype of `T::Second`,
                // since `Self::Marker = T::Second`), this decode runs at most once, thread
                // affinity for `!Send`/`!Sync` `T::Second` holds via `Self::Marker = T::Second`,
                // and any borrows captured by `T::Second` (via `Self::Marker = T::Second`) remain
                // live and unviolated through `from_raw` and for their lifetimes.
                let second = unsafe { T::Second::from_raw(second) };
                // SAFETY: By `decode_result`'s safety contract and `encode_result`'s safety-usable
                // invariant, `first` came unmodified from `(first, orig_second) = T::encode(...)`
                // (for `T` or a subtype whose `First` and `Second` are subtypes of `T::First` and
                // `T::Second`, since `Self::First = Option<T::First>` and
                // `Self::Marker = T::Second`), `second` was just produced by
                // `<T::Second as RegSlot>::from_raw(orig_second.into_raw())` with no modification
                // to the intermediate raw slot, `decode` runs at most once, thread affinity for
                // `!Send`/`!Sync` `T`/`T::First`/`T::Second` holds, and any borrows captured by
                // `T`, `T::First`, or `T::Second` (via `Self::First` and `Self::Marker`) remain
                // live and unviolated through `decode` and for their lifetimes.
                Ok(unsafe { T::decode(first, second) })
            }
            None => {
                // SAFETY: By `decode_result`'s safety contract and `encode_result`'s safety-usable
                // invariant, `first` is `None` only on `Err(status)`, where `second` came
                // unmodified from `<Self::Second as sealed::RawSlot>::encode_status(status)`.
                Err(unsafe { <Self::Second as sealed::RawSlot>::decode_status(second) })
            }
        }
    }
}

impl<P: RegWord, W: RegWord> sealed::StatusResultPayload for FullWordPair<P, W> {
    type First = usize;
    type Second = u64;
    type Marker = ();

    #[inline(always)]
    fn encode_result(res: Result<Self, zx_status::Status>) -> (usize, u64) {
        const {
            assert!(
                core::mem::size_of::<W>() <= core::mem::size_of::<u32>(),
                "FullWordPair requires W to fit in the upper 32 bits of the second register",
            );
        };
        match res {
            Ok(FullWordPair(p, w)) => (p.into_word(), (w.into_word() as u64) << 32),
            Err(status) => (0, encode_status(status) as u64),
        }
    }

    #[inline(always)]
    unsafe fn decode_result(first: usize, second: u64) -> Result<Self, zx_status::Status> {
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

impl<P: RegWord> sealed::StatusResultPayload for Option<P> {
    type First = usize;
    type Second = u64;
    type Marker = ();

    #[inline(always)]
    fn encode_result(res: Result<Self, zx_status::Status>) -> (usize, u64) {
        match res {
            Ok(None) => (0, 0),
            Ok(Some(p)) => (p.into_word(), 1u64 << 32),
            Err(status) => (0, encode_status(status) as u64),
        }
    }

    #[inline(always)]
    unsafe fn decode_result(first: usize, second: u64) -> Result<Self, zx_status::Status> {
        match NonZero::new(second as i32) {
            Some(err) => Err(zx_status::Status::from(err)),
            None if second == 0 => Ok(None),
            None => Ok(Some(P::from_word(first))),
        }
    }
}

impl<T: sealed::StatusResultPayload> sealed::TwoRegs for Result<T, zx_status::Status> {
    type First = T::First;
    type Second = T::Second;
    type Marker = T::Marker;

    /// # Safety-usable invariant
    ///
    /// Returns `T::encode_result(self)`.
    #[inline(always)]
    fn encode(self) -> (Self::First, Self::Second) {
        T::encode_result(self)
    }

    #[inline(always)]
    unsafe fn decode(first: Self::First, second: Self::Second) -> Self {
        // SAFETY: `StatusResultPayload::decode_result` shares `TwoRegs::decode`'s exact safety
        // contract.
        unsafe { T::decode_result(first, second) }
    }
}

impl<T: sealed::StatusResultPayload> TwoRegs for Result<T, zx_status::Status> {}

/// `R`, re-encoded so that it is returned in two registers (`ScalarPair`) instead of through a
/// hidden `sret` slot.
///
/// `rustc` only returns a value in registers when its layout is a `Scalar` or `ScalarPair`. A
/// `Result<(Ptr, Word), Status>` has three scalars across its variants, so it is laid out as a
/// 16-byte `Memory` aggregate and returned via `sret` even though it fits in two registers.
/// `InRegs<R>` stores the two-scalar representation from [`TwoRegs`] (supporting niche-scalar plus
/// [`RegSlot`] pairs, custom [`TwoRegOk`] payloads, [`FullWordPair`] for a nicheless [`RegWord`]
/// plus a `<= 32`-bit [`RegWord`], `Option<RegWord>`, and `&[T]` / `&mut [T]` / `&CStr` slices
/// paired with `zx_status::Status`).
///
/// Dropping an `InRegs<R>` without calling [`InRegs::into_inner`] decodes and drops `R` so owned
/// resources encoded in either register do not leak.
///
/// Use it only as the return type of narrow, outlined internal helpers; convert back with
/// [`InRegs::into_inner`] immediately at the call site.
// Safety invariant: `self.first` and `self.second` are both initialized and hold the unmodified
// `(first, second)` pair produced by `R::encode` in `InRegs::new` until consumed once via
// `ManuallyDrop::take` in either `InRegs::into_inner` (which first wraps `self` in
// `ManuallyDrop::new` so `Drop::drop` cannot run) or `Drop::drop`. `InRegs` is neither `Copy` nor
// `Clone` and carries `ManuallyDrop<R::First>`, `ManuallyDrop<R::Second>`, and
// `PhantomData<(R, R::Marker)>`. Because those fields project associated types of `R`, `InRegs<R>`
// is unconditionally invariant in `R` (so `InRegs<R1>` cannot coerce to `InRegs<R2>` for
// `R1 != R2`). All three fields contribute to `InRegs<R>`'s auto traits, propagating `!Send` and
// `!Sync` from `R`, `R::First`, `R::Second`, and `R::Marker` (making `*mut ()` slots conservatively
// `!Send + !Sync` even when `R`, `R::First`, and `R::Marker` are `Send + Sync`), so `!Send` values
// cannot cross threads between `InRegs::new` and `into_inner`/`Drop`, and `!Sync` values cannot be
// shared across threads for `Debug::fmt`. `PhantomData<(R, R::Marker)>` records drop-check
// ownership of `(R, R::Marker)`, and together with `InRegs`'s non-`#[may_dangle]` `Drop` impl and
// invariance in `R`, keeps any borrows captured by `R`, `R::First`, or `R::Marker` live and
// protected from external conflicting accesses from `InRegs::new` through `into_inner` or `drop`
// and for their lifetimes. `InRegs`'s own `Debug` impls read the encoded fields without taking
// ownership and only form temporary shared views derived from the encoded fields that end before
// `Debug::fmt` returns and preserve provenance.
#[must_use]
pub struct InRegs<R: TwoRegs> {
    first: ManuallyDrop<R::First>,
    second: ManuallyDrop<R::Second>,
    _marker: core::marker::PhantomData<(R, R::Marker)>,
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
        Self {
            first: ManuallyDrop::new(first),
            second: ManuallyDrop::new(second),
            _marker: core::marker::PhantomData,
        }
    }

    /// Decodes the original value.
    #[inline(always)]
    pub fn into_inner(self) -> R {
        let mut this = ManuallyDrop::new(self);
        let inner = &mut *this;
        // SAFETY: By `InRegs`'s safety invariant, `inner.first` and `inner.second` are initialized
        // disjoint fields. Wrapping `self` in `ManuallyDrop` ensures `InRegs::drop` cannot run
        // (even if `R::decode` unwinds), and dereferencing `this` once before taking avoids
        // touching `this` or `inner.first` again after `take`.
        let first = unsafe { ManuallyDrop::take(&mut inner.first) };
        // SAFETY: Same as `inner.first` above.
        let second = unsafe { ManuallyDrop::take(&mut inner.second) };
        // SAFETY: By `InRegs`'s safety invariant, `(first, second)` was produced unmodified by
        // `R::encode` for the same `R` (`InRegs<R>` is invariant in `R` because its fields project
        // associated types of `R`, so no subtyping coercion can change `R`, `R::First`, or
        // `R::Marker`). Because `InRegs` is not `Copy`/`Clone` and `into_inner` consumes `self`
        // into `ManuallyDrop` before taking its fields, `R::decode` is called at most once for this
        // encoded pair. `ManuallyDrop<R::First>`, `ManuallyDrop<R::Second>`, and
        // `PhantomData<(R, R::Marker)>` propagate `!Send`/`!Sync` auto traits (so if `R`,
        // `R::First`, or `R::Marker` is `!Send`, `into_inner` runs on the same thread as
        // `InRegs::new`, and if any is `!Sync`, `&self` cannot be shared across threads, so any
        // `Debug::fmt` accesses are non-concurrent and ordered after any cross-thread move of a
        // `Send` `InRegs`), and `InRegs`'s invariance in `R` and `PhantomData<(R, R::Marker)>` keep
        // any borrows captured by `R`, `R::First`, or `R::Marker` live and free of external
        // conflicting accesses from `InRegs::new` through `into_inner` and for their lifetimes; any
        // intervening `Debug::fmt` calls on `&self` only form temporary shared views derived from
        // the encoded fields that end before `self` is moved into `into_inner` and preserve
        // provenance.
        unsafe { R::decode(first, second) }
    }
}

impl<R: TwoRegs> Drop for InRegs<R> {
    fn drop(&mut self) {
        // SAFETY: By `InRegs`'s safety invariant, `self.first` and `self.second` are initialized,
        // and `Drop::drop` runs at most once.
        let first = unsafe { ManuallyDrop::take(&mut self.first) };
        // SAFETY: Same as `self.first` above.
        let second = unsafe { ManuallyDrop::take(&mut self.second) };
        // SAFETY: By `InRegs`'s safety invariant, `(first, second)` was produced unmodified by
        // `R::encode` for the same `R` (`InRegs<R>` is invariant in `R` because its fields project
        // associated types of `R`, so no subtyping coercion can change `R`, `R::First`, or
        // `R::Marker`). Because `InRegs` is not `Copy`/`Clone` and `into_inner` wraps `self` in
        // `ManuallyDrop` before taking its fields, `R::decode` is called at most once for this
        // encoded pair. `ManuallyDrop<R::First>`, `ManuallyDrop<R::Second>`, and
        // `PhantomData<(R, R::Marker)>` propagate `!Send`/`!Sync` auto traits (so if `R`,
        // `R::First`, or `R::Marker` is `!Send`, `drop` runs on the same thread as `InRegs::new`,
        // and if any is `!Sync`, `&self` cannot be shared across threads, so any `Debug::fmt`
        // accesses are non-concurrent and ordered after any cross-thread move of a `Send`
        // `InRegs`), and non-`#[may_dangle]` drop check (with `InRegs<R>` invariant in `R` and
        // `PhantomData<(R, R::Marker)>` indicating ownership) keeps any borrows captured by `R`,
        // `R::First`, or `R::Marker` live and unviolated from `InRegs::new` through `drop` and for
        // their lifetimes; any intervening `Debug::fmt` calls on `&self` only formed temporary
        // shared views that ended before `drop` and preserved provenance.
        let _ = unsafe { R::decode(first, second) };
    }
}

impl<R: TwoRegs> From<R> for InRegs<R> {
    #[inline(always)]
    fn from(value: R) -> Self {
        Self::new(value)
    }
}

/// Formats `Ok((p, w))` by decoding `w` via [`RegWord::from_word`] rather than
/// [`RegSlot::from_raw`] (which may only be called once). Types implementing both [`RegWord`] and
/// `RegSlot<Raw = usize>` must use a matching word encoding so this output agrees with
/// [`InRegs::into_inner`]; a mismatch produces inaccurate debug output rather than UB because
/// `from_word` is safe.
impl<P, W> core::fmt::Debug for InRegs<Result<(P, W), zx_status::Status>>
where
    P: core::fmt::Debug,
    W: RegWord + RegSlot<Raw = usize> + core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let decoded: Result<(&P, W), zx_status::Status> = match &*self.first {
            Some(p) => Ok((p, W::from_word(*self.second))),
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, and `StatusResultPayload::encode_result`'s
                // safety-usable invariant, `self.first` is `None` only for `Err(status)`, where
                // `*self.second` came unmodified from `usize::encode_status(status)`.
                Err(unsafe { <usize as sealed::RawSlot>::decode_status(*self.second) })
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
        let decoded: Result<(&P, NonNull<T>), zx_status::Status> = match &*self.first {
            Some(p) => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `StatusResultPayload::encode_result`'s safety-usable
                // invariant, `<(P, NonNull<T>) as TwoRegOk>::encode`'s safety-usable invariant,
                // and `NonNull::<T>::into_raw`'s safety-usable invariant, `self.first` is `Some`
                // only on `Ok((_, ptr))`, where `*self.second` equals `ptr.as_ptr().cast()` for a
                // `NonNull<T>` and is therefore non-null with `ptr`'s provenance intact.
                Ok((p, unsafe { NonNull::new_unchecked((*self.second).cast::<T>()) }))
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, and `StatusResultPayload::encode_result`'s
                // safety-usable invariant, `self.first` is `None` only on `Err(status)`, where
                // `*self.second` came unmodified from `(*mut ())::encode_status(status)`.
                Err(unsafe { <*mut () as sealed::RawSlot>::decode_status(*self.second) })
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
        let second = *self.second;
        let decoded: Result<FullWordPair<P, W>, zx_status::Status> =
            match NonZero::new(second as i32) {
                Some(err) => Err(zx_status::Status::from(err)),
                None => Ok(FullWordPair(
                    P::from_word(*self.first),
                    W::from_word((second >> 32) as usize),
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
        let second = *self.second;
        let decoded: Result<Option<P>, zx_status::Status> = match NonZero::new(second as i32) {
            Some(err) => Err(zx_status::Status::from(err)),
            None if second == 0 => Ok(None),
            None => Ok(Some(P::from_word(*self.first))),
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl<T> core::fmt::Debug for InRegs<Result<&[T], zx_status::Status>>
where
    T: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let second = *self.second;
        let decoded: Result<&[T], zx_status::Status> = match *self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `StatusResultPayload::encode_result`'s safety-usable
                // invariant, `<&[T] as TwoRegOk>::encode`'s safety-usable invariant, and `<usize as
                // RegSlot>::into_raw`'s identity safety-usable invariant, `(ptr, second)` equals
                // the pair returned by `<&[T] as TwoRegOk>::encode` on `Ok(slice)` for a valid
                // `&'a [T]` (or subtype outliving `'a`), and `PhantomData` keeps the shared borrow
                // live with no non-`UnsafeCell` mutation while `&self` is borrowed for `fmt`.
                // `ptr` was obtained from `NonNull::from(slice).cast::<T>()`, preserving slice
                // provenance, non-nullness, and `T` alignment (including when `second == 0` or `T`
                // is zero-sized), and points to `second` initialized `T` elements in one live
                // allocation with `second * size_of::<T>() <= isize::MAX`.
                Ok(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), second) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, and `StatusResultPayload::encode_result`'s
                // safety-usable invariant, `self.first` is `None` only on `Err(status)`, where
                // `second` came unmodified from `usize::encode_status(status)`.
                Err(unsafe { <usize as sealed::RawSlot>::decode_status(second) })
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
        let second = *self.second;
        let decoded: Result<&[T], zx_status::Status> = match *self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `StatusResultPayload::encode_result`'s safety-usable
                // invariant, `<&mut [T] as TwoRegOk>::encode`'s safety-usable invariant, and
                // `<usize as RegSlot>::into_raw`'s identity safety-usable invariant, `(ptr,
                // second)` equals the pair returned by `<&mut [T] as TwoRegOk>::encode` on
                // `Ok(slice)` for a valid `&'a mut [T]` (or subtype outliving `'a`), `InRegs` is
                // not `Copy`/`Clone`, and `PhantomData` keeps the exclusive borrow held while
                // `self` exists. Borrowing `&self` prevents `into_inner(self)` from running during
                // `fmt`, so no mutable reference aliases the slice for the duration of `fmt`;
                // creating a temporary shared `&[T]` from the raw pointer `ptr` (derived via
                // `NonNull::from(slice).cast::<T>()`) preserves `ptr`'s underlying write
                // provenance for a subsequent `into_inner`. `ptr` is non-null, aligned for `T`
                // (including when `second == 0` or `T` is zero-sized), and points to `second`
                // initialized `T` elements in one live allocation with `second * size_of::<T>() <=
                // isize::MAX`, valid for shared reads with no non-`UnsafeCell` mutation during
                // `fmt`.
                Ok(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), second) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, and `StatusResultPayload::encode_result`'s
                // safety-usable invariant, `self.first` is `None` only on `Err(status)`, where
                // `second` came unmodified from `usize::encode_status(status)`.
                Err(unsafe { <usize as sealed::RawSlot>::decode_status(second) })
            }
        };
        core::fmt::Debug::fmt(&decoded, f)
    }
}

impl core::fmt::Debug for InRegs<Result<&CStr, zx_status::Status>> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let second = *self.second;
        let decoded: Result<&CStr, zx_status::Status> = match *self.first {
            Some(ptr) => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, `StatusResultPayload::encode_result`'s safety-usable
                // invariant, `<&CStr as TwoRegOk>::encode`'s safety-usable invariant, and `<usize
                // as RegSlot>::into_raw`'s identity safety-usable invariant, `(ptr, second)`
                // equals the pair returned by `<&CStr as TwoRegOk>::encode` on `Ok(cstr)` for a
                // valid `&'a CStr` (or subtype outliving `'a`), where `(ptr, second)` came from
                // `cstr.to_bytes_with_nul()`, and `PhantomData` keeps the shared borrow live with
                // no mutation while `&self` is borrowed for `fmt`. `ptr` is non-null, preserves
                // slice provenance, and points to `second` initialized `u8` bytes in one live
                // allocation with `second <= isize::MAX`, valid for shared reads during `fmt`.
                let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), second) };
                // SAFETY: By `<&CStr as TwoRegOk>::encode`'s safety-usable invariant, `bytes` came
                // from `CStr::to_bytes_with_nul`, so it ends with a single NUL byte and contains
                // no interior NUL bytes.
                Ok(unsafe { CStr::from_bytes_with_nul_unchecked(bytes) })
            }
            None => {
                // SAFETY: By `InRegs`'s safety invariant, `sealed::TwoRegs::encode`'s
                // safety-usable invariant, and `StatusResultPayload::encode_result`'s
                // safety-usable invariant, `self.first` is `None` only on `Err(status)`, where
                // `second` came unmodified from `usize::encode_status(status)`.
                Err(unsafe { <usize as sealed::RawSlot>::decode_status(second) })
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

    use super::{FullWordPair, InRegs, RegSlot, RegWord, TwoRegOk};
    use core::cell::Cell;
    use core::ffi::CStr;
    use core::marker::PhantomData;
    use core::num::NonZero;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use zx_status::Status;

    struct DropCounter<'a>(&'a AtomicUsize);

    impl Drop for DropCounter<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl RegSlot for DropCounter<'_> {
        type Raw = *mut ();

        fn into_raw(self) -> *mut () {
            let ptr = core::ptr::from_ref(self.0).cast_mut().cast();
            core::mem::forget(self);
            ptr
        }

        unsafe fn from_raw(raw: *mut ()) -> Self {
            // SAFETY: `raw` came unmodified from `into_raw` for a live `AtomicUsize` borrow.
            Self(unsafe { &*raw.cast::<AtomicUsize>() })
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
        fn assert_round_trip<W: RegWord + RegSlot + Eq + core::fmt::Debug>(word: W) {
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

    /// Verifies `RegSlot` handles owned `Drop` types (both pointer- and word-backed), preserves
    /// pointer provenance, and never runs `from_raw` or `Drop` on `Err`.
    #[test]
    fn custom_reg_slot_round_trip_and_drop() {
        assert_eq!(
            core::mem::size_of::<InRegs<Result<(DropCounter<'_>, DropCounter<'_>), Status>>>(),
            2 * core::mem::size_of::<usize>(),
        );

        let d0 = AtomicUsize::new(0);
        let d1 = AtomicUsize::new(0);
        let encoded: InRegs<Result<(DropCounter<'_>, DropCounter<'_>), Status>> =
            InRegs::new(Ok((DropCounter(&d0), DropCounter(&d1))));
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (0, 0));
        let (c0, c1) = encoded.into_inner().ok().unwrap();
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (0, 0));
        drop(c0);
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (1, 0));
        drop(c1);
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (1, 1));

        // Dropping an unconsumed `InRegs` drops both `First` and `Second`.
        drop(InRegs::<Result<(DropCounter<'_>, DropCounter<'_>), Status>>::new(Ok((
            DropCounter(&d0),
            DropCounter(&d1),
        ))));
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (2, 2));

        // `Err` round-trip and drop must not invoke `from_raw` or `Drop`.
        for status in [Status::NO_MEMORY, Status::err_from_raw(i32::MIN)] {
            let res =
                InRegs::<Result<(DropCounter<'_>, DropCounter<'_>), Status>>::new(Err(status))
                    .into_inner();
            assert_eq!(res.err(), Some(status));
            drop(InRegs::<Result<(DropCounter<'_>, DropCounter<'_>), Status>>::new(Err(status)));
        }
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (2, 2));

        // Pointer-backed `RegSlot` preserves mutable provenance across `InRegs`.
        struct MutSlot<'a>(&'a mut u32);
        impl RegSlot for MutSlot<'_> {
            type Raw = *mut ();

            fn into_raw(self) -> *mut () {
                core::ptr::from_mut(self.0).cast()
            }

            unsafe fn from_raw(raw: *mut ()) -> Self {
                // SAFETY: `raw` came unmodified from `into_raw` with unique write provenance and
                // is decoded once while the borrow remains live.
                Self(unsafe { &mut *raw.cast::<u32>() })
            }
        }
        let mut target = 11u32;
        let (_, slot): (DropCounter<'_>, MutSlot<'_>) =
            InRegs::new(Ok((DropCounter(&d0), MutSlot(&mut target)))).into_inner().ok().unwrap();
        *slot.0 = 29;
        assert_eq!(target, 29);

        // Word-backed `Drop` `RegSlot` is also decoded and dropped on unconsumed `Ok` only.
        static WORD_DROPS: AtomicUsize = AtomicUsize::new(0);
        struct WordDrop(usize);
        impl Drop for WordDrop {
            fn drop(&mut self) {
                WORD_DROPS.fetch_add(self.0, Ordering::Relaxed);
            }
        }
        impl RegSlot for WordDrop {
            type Raw = usize;

            fn into_raw(self) -> usize {
                let v = self.0;
                core::mem::forget(self);
                v
            }

            unsafe fn from_raw(raw: usize) -> Self {
                Self(raw)
            }
        }
        let base = WORD_DROPS.load(Ordering::Relaxed);
        let (_, wd): (&u32, WordDrop) =
            InRegs::new(Ok((&target, WordDrop(3)))).into_inner().unwrap();
        assert_eq!(WORD_DROPS.load(Ordering::Relaxed), base);
        drop(wd);
        assert_eq!(WORD_DROPS.load(Ordering::Relaxed), base + 3);
        drop(InRegs::<Result<(&u32, WordDrop), Status>>::new(Ok((&target, WordDrop(5)))));
        assert_eq!(WORD_DROPS.load(Ordering::Relaxed), base + 8);
        drop(InRegs::<Result<(&u32, WordDrop), Status>>::new(Err(Status::BAD_STATE)));
        assert_eq!(WORD_DROPS.load(Ordering::Relaxed), base + 8);
    }

    /// Verifies a custom `TwoRegOk` payload round-trips and drops the right variant when discarded.
    #[test]
    fn custom_two_reg_ok_round_trip_and_drop() {
        enum Tagged<'a> {
            A(DropCounter<'a>),
            B(DropCounter<'a>),
        }

        impl TwoRegOk for Tagged<'_> {
            type First = NonNull<AtomicUsize>;
            type Second = u8;

            fn encode(self) -> (NonNull<AtomicUsize>, u8) {
                match self {
                    Self::A(c) => (NonNull::new(c.into_raw().cast()).unwrap(), 0),
                    Self::B(c) => (NonNull::new(c.into_raw().cast()).unwrap(), 1),
                }
            }

            unsafe fn decode(first: NonNull<AtomicUsize>, second: u8) -> Self {
                // SAFETY: `first` came from `DropCounter::into_raw` inside `encode` and is decoded
                // once while the counter borrow remains live.
                let counter = unsafe { DropCounter::from_raw(first.as_ptr().cast()) };
                match second {
                    0 => Self::A(counter),
                    1 => Self::B(counter),
                    _ => unreachable!("invalid Tagged discriminant"),
                }
            }
        }

        assert_eq!(
            core::mem::size_of::<InRegs<Result<Tagged<'_>, Status>>>(),
            2 * core::mem::size_of::<usize>(),
        );

        let a = AtomicUsize::new(0);
        let b = AtomicUsize::new(0);
        assert!(matches!(
            InRegs::new(Ok(Tagged::A(DropCounter(&a)))).into_inner(),
            Ok(Tagged::A(_))
        ));
        assert_eq!((a.load(Ordering::Relaxed), b.load(Ordering::Relaxed)), (1, 0));
        assert!(matches!(
            InRegs::new(Ok(Tagged::B(DropCounter(&b)))).into_inner(),
            Ok(Tagged::B(_))
        ));
        assert_eq!((a.load(Ordering::Relaxed), b.load(Ordering::Relaxed)), (1, 1));

        drop(InRegs::<Result<Tagged<'_>, Status>>::new(Ok(Tagged::B(DropCounter(&b)))));
        assert_eq!((a.load(Ordering::Relaxed), b.load(Ordering::Relaxed)), (1, 2));
        drop(InRegs::<Result<Tagged<'_>, Status>>::new(Err(Status::NOT_FOUND)));
        assert_eq!((a.load(Ordering::Relaxed), b.load(Ordering::Relaxed)), (1, 2));
        assert_eq!(
            InRegs::<Result<Tagged<'_>, Status>>::new(Err(Status::err_from_raw(i32::MIN)))
                .into_inner()
                .err(),
            Some(Status::err_from_raw(i32::MIN)),
        );
    }

    /// Verifies unsealed `RegWord` works with `FullWordPair`, `Option<P>`, and `RegSlot`.
    #[test]
    fn custom_reg_word_newtypes() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct NewWord(u64);
        impl RegWord for NewWord {
            fn into_word(self) -> usize {
                self.0 as usize
            }
            fn from_word(word: usize) -> Self {
                Self(word as u64)
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct DirtyTag(u8);
        impl RegWord for DirtyTag {
            fn into_word(self) -> usize {
                (!0xffusize) | usize::from(self.0)
            }
            fn from_word(word: usize) -> Self {
                Self(word as u8)
            }
        }
        impl RegSlot for DirtyTag {
            type Raw = usize;
            fn into_raw(self) -> usize {
                self.into_word()
            }
            unsafe fn from_raw(raw: usize) -> Self {
                Self::from_word(raw)
            }
        }

        let pair = FullWordPair(NewWord(0xfeed_face_dead_beef), DirtyTag(0x5a));
        let encoded = InRegs::new(Ok(pair));
        assert_eq!(std::format!("{encoded:?}"), std::format!("{:?}", Ok::<_, Status>(pair)));
        assert_eq!(encoded.into_inner(), Ok(pair));

        let opt = Some(NewWord(0x1234));
        let encoded_opt = InRegs::new(Ok(opt));
        assert_eq!(std::format!("{encoded_opt:?}"), std::format!("{:?}", Ok::<_, Status>(opt)));
        assert_eq!(encoded_opt.into_inner(), Ok(opt));
        assert_eq!(InRegs::<Result<Option<NewWord>, Status>>::new(Ok(None)).into_inner(), Ok(None));

        let marker = 1u8;
        let encoded_slot = InRegs::new(Ok((&marker, DirtyTag(0x3c))));
        assert_eq!(
            std::format!("{encoded_slot:?}"),
            std::format!("{:?}", Ok::<_, Status>((&marker, DirtyTag(0x3c)))),
        );
        assert_eq!(encoded_slot.into_inner(), Ok((&marker, DirtyTag(0x3c))));
    }

    /// Verifies `InRegs` propagates `TwoRegOk::Second`'s `!Send`/`!Sync` auto traits (even when
    /// `Second::Raw` is `usize` and the `TwoRegOk` wrapper itself is `Send + Sync`) and
    /// round-trips a non-`'static` `RegSlot` type at a fixed lifetime.
    #[test]
    fn two_reg_ok_propagates_second_auto_traits_and_non_static_slot() {
        trait NotSendFallback {
            fn is_send(&self) -> bool {
                false
            }
        }
        impl<T> NotSendFallback for &T {}
        struct SendProbe<T>(PhantomData<T>);
        impl<T: Send> SendProbe<T> {
            fn is_send(&self) -> bool {
                true
            }
        }

        trait NotSyncFallback {
            fn is_sync(&self) -> bool {
                false
            }
        }
        impl<T> NotSyncFallback for &T {}
        struct SyncProbe<T>(PhantomData<T>);
        impl<T: Sync> SyncProbe<T> {
            fn is_sync(&self) -> bool {
                true
            }
        }

        struct NotSendWord(usize, PhantomData<*const ()>);
        impl RegSlot for NotSendWord {
            type Raw = usize;
            fn into_raw(self) -> usize {
                self.0
            }
            unsafe fn from_raw(raw: usize) -> Self {
                Self(raw, PhantomData)
            }
        }

        struct NotSyncWord(usize, PhantomData<Cell<u8>>);
        impl RegSlot for NotSyncWord {
            type Raw = usize;
            fn into_raw(self) -> usize {
                self.0
            }
            unsafe fn from_raw(raw: usize) -> Self {
                Self(raw, PhantomData)
            }
        }

        #[derive(Debug, PartialEq, Eq)]
        struct SendWrapperWithNotSendSecond(NonZero<u8>, usize);
        impl TwoRegOk for SendWrapperWithNotSendSecond {
            type First = NonZero<u8>;
            type Second = NotSendWord;

            fn encode(self) -> (NonZero<u8>, NotSendWord) {
                (self.0, NotSendWord(self.1, PhantomData))
            }

            unsafe fn decode(first: NonZero<u8>, second: NotSendWord) -> Self {
                Self(first, second.0)
            }
        }

        #[derive(Debug, PartialEq, Eq)]
        struct SendWrapperWithNotSyncSecond(NonZero<u8>, usize);
        impl TwoRegOk for SendWrapperWithNotSyncSecond {
            type First = NonZero<u8>;
            type Second = NotSyncWord;

            fn encode(self) -> (NonZero<u8>, NotSyncWord) {
                (self.0, NotSyncWord(self.1, PhantomData))
            }

            unsafe fn decode(first: NonZero<u8>, second: NotSyncWord) -> Self {
                Self(first, second.0)
            }
        }

        // Baseline checks confirming the probes distinguish `Send`/`Sync` from `!Send`/`!Sync`.
        let send_ok = SendProbe::<InRegs<Result<(&'static u8, u32), Status>>>(PhantomData);
        let sync_ok = SyncProbe::<InRegs<Result<(&'static u8, u32), Status>>>(PhantomData);
        assert!((&send_ok).is_send());
        assert!((&sync_ok).is_sync());

        let wrapper_send = SendProbe::<SendWrapperWithNotSendSecond>(PhantomData);
        let wrapper_sync = SyncProbe::<SendWrapperWithNotSendSecond>(PhantomData);
        assert!((&wrapper_send).is_send());
        assert!((&wrapper_sync).is_sync());

        // `InRegs` must inherit `!Send` and `!Sync` from `TwoRegOk::Second`.
        let inregs_not_send =
            SendProbe::<InRegs<Result<SendWrapperWithNotSendSecond, Status>>>(PhantomData);
        let inregs_not_sync =
            SyncProbe::<InRegs<Result<SendWrapperWithNotSendSecond, Status>>>(PhantomData);
        assert!(!(&inregs_not_send).is_send());
        assert!(!(&inregs_not_sync).is_sync());
        assert_eq!(
            core::mem::size_of::<InRegs<Result<SendWrapperWithNotSendSecond, Status>>>(),
            2 * core::mem::size_of::<usize>(),
        );

        // `Send + !Sync` `Second` keeps `InRegs` `Send` while propagating `!Sync`.
        let inregs_send_only =
            SendProbe::<InRegs<Result<SendWrapperWithNotSyncSecond, Status>>>(PhantomData);
        let inregs_sync_only =
            SyncProbe::<InRegs<Result<SendWrapperWithNotSyncSecond, Status>>>(PhantomData);
        assert!((&inregs_send_only).is_send());
        assert!(!(&inregs_sync_only).is_sync());

        let val = SendWrapperWithNotSendSecond(NonZero::new(7).unwrap(), 0x1234);
        assert_eq!(
            InRegs::new(Ok(val)).into_inner(),
            Ok(SendWrapperWithNotSendSecond(NonZero::new(7).unwrap(), 0x1234)),
        );
        assert_eq!(
            InRegs::<Result<SendWrapperWithNotSendSecond, Status>>::new(Err(Status::INTERNAL))
                .into_inner(),
            Err(Status::INTERNAL),
        );

        let sync_val = SendWrapperWithNotSyncSecond(NonZero::new(9).unwrap(), 0x5678);
        assert_eq!(
            InRegs::new(Ok(sync_val)).into_inner(),
            Ok(SendWrapperWithNotSyncSecond(NonZero::new(9).unwrap(), 0x5678)),
        );

        // Non-`'static` contravariant `RegSlot` round-trips cleanly at a fixed lifetime.
        struct Contra<'a>(usize, PhantomData<fn(&'a str)>);
        impl RegSlot for Contra<'_> {
            type Raw = usize;
            fn into_raw(self) -> usize {
                self.0
            }
            unsafe fn from_raw(raw: usize) -> Self {
                Self(raw, PhantomData)
            }
        }
        static TARGET: u8 = 1;
        fn check_short<'a>(_local: &'a str) {
            let encoded: InRegs<Result<(&'static u8, Contra<'a>), Status>> =
                InRegs::new(Ok((&TARGET, Contra(0xbeef, PhantomData))));
            assert_eq!(encoded.into_inner().ok().unwrap().1.0, 0xbeef);
        }
        let local = std::string::String::from("short");
        check_short(&local);
    }

    #[test]
    fn in_regs_attribute_round_trip() {
        use return_abi::in_regs;

        struct S {
            base: u32,
        }

        #[warn(clippy::too_many_arguments)]
        impl S {
            #[in_regs]
            fn assoc(
                drops: &AtomicUsize,
                mut add: u32,
                _ignored: u32,
                (a, b): (u32, u32),
            ) -> Result<(DropCounter<'_>, u32), Status> {
                if add == 0 {
                    return Err(Status::INVALID_ARGS);
                }
                add += a + b;
                Ok((DropCounter(drops), add))
            }

            #[in_regs]
            fn with_ref<'a>(&self, buf: &'a [u8]) -> Result<&'a [u8], Status> {
                let _ = self.base;
                if buf.is_empty() { Err(Status::OUT_OF_RANGE) } else { Ok(buf) }
            }

            #[in_regs]
            fn with_self_ref(&self) -> Result<(&u32, u32), Status> {
                Ok((&self.base, 1))
            }

            #[in_regs]
            fn with_mut_ref(&mut self, delta: u32) -> Result<Option<u32>, Status> {
                self.base += delta;
                Ok(Some(self.base))
            }

            #[in_regs]
            fn with_owned_mut(mut self) -> Result<Option<u32>, Status> {
                self.base += 1;
                Ok(Some(self.base))
            }

            #[in_regs]
            fn with_drop_pair<'a>(
                a: &'a AtomicUsize,
                b: &'a AtomicUsize,
            ) -> Result<(DropCounter<'a>, DropCounter<'a>), Status> {
                Ok((DropCounter(a), DropCounter(b)))
            }

            #[in_regs]
            #[inline(never)]
            #[cold]
            #[track_caller]
            fn caller_line(&self) -> Result<Option<u32>, Status> {
                let _ = self.base;
                Ok(Some(core::panic::Location::caller().line()))
            }

            #[in_regs]
            fn with_cfg_param(
                &self,
                #[cfg(any())] _disabled: u32,
                #[cfg(test)] add: u32,
            ) -> Result<Option<u32>, Status> {
                Ok(Some(self.base + add))
            }

            #[in_regs]
            fn with_disabled_receiver(#[cfg(any())] &self, x: u32) -> Result<Option<u32>, Status> {
                Ok(Some(x))
            }

            #[in_regs]
            fn non_inferable_generic<T, const N: usize>(&self) -> Result<Option<usize>, Status> {
                Ok(Some(self.base as usize + core::mem::size_of::<T>() + N))
            }

            #[in_regs]
            fn early_bound_generic<'a, 'b: 'a, T, const N: usize>(
                &'a self,
                buf: &'b [u8],
            ) -> Result<&'a [u8], Status> {
                let _ = self.base;
                let min_len = core::mem::size_of::<T>() + N;
                if buf.len() < min_len {
                    Err(Status::BUFFER_TOO_SMALL)
                } else {
                    Ok(&buf[..min_len])
                }
            }

            #[in_regs]
            #[expect(non_snake_case)]
            fn NonSnakeCase(&self) -> Result<Option<u32>, Status> {
                Ok(Some(self.base))
            }

            #[in_regs]
            #[expect(clippy::too_many_arguments)]
            #[expect(unused_variables)]
            fn many_args(
                &self,
                a: u32,
                b: u32,
                c: u32,
                d: u32,
                e: u32,
                f: u32,
                g: u32,
            ) -> Result<Option<u32>, Status> {
                let unused_local = 0u32;
                Ok(Some(self.base + a + b + c + d + e + f + g))
            }
        }

        #[in_regs(free)]
        fn free_slice(buf: &[u8]) -> Result<&[u8], Status> {
            if buf.len() < 2 { Err(Status::BUFFER_TOO_SMALL) } else { Ok(&buf[1..]) }
        }

        #[in_regs(free)]
        #[track_caller]
        fn free_generic<T, const N: usize>(
            #[cfg(any())] _disabled: u32,
        ) -> Result<Option<usize>, Status> {
            let _ = core::panic::Location::caller();
            Ok(Some(core::mem::size_of::<T>() + N))
        }

        let drops = AtomicUsize::new(0);
        let (counter, sum) = S::assoc(&drops, 10, 99, (2, 3)).unwrap();
        assert_eq!(sum, 15);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(counter);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(S::assoc(&drops, 0, 0, (0, 0)).err(), Some(Status::INVALID_ARGS));

        // Verify the generated shim carries `InRegs`.
        let raw: InRegs<Result<Option<u32>, Status>> = S::__with_owned_mut_in_regs(S { base: 4 });
        assert_eq!(raw.into_inner(), Ok(Some(5)));

        let mut s = S { base: 7 };
        assert_eq!(s.with_self_ref(), Ok((&7, 1)));
        assert_eq!(s.with_ref(&[1, 2, 3]), Ok(&[1, 2, 3][..]));
        assert_eq!(s.with_ref(&[]), Err(Status::OUT_OF_RANGE));
        assert_eq!(s.with_mut_ref(5), Ok(Some(12)));
        assert_eq!(s.caller_line(), Ok(Some(line!())));
        assert_eq!(s.with_cfg_param(3), Ok(Some(15)));
        assert_eq!(S::with_disabled_receiver(42), Ok(Some(42)));
        assert_eq!(s.non_inferable_generic::<u64, 5>(), Ok(Some(12 + 8 + 5)));
        assert_eq!(s.early_bound_generic::<u16, 1>(&[1, 2, 3, 4]), Ok(&[1, 2, 3][..]),);
        assert_eq!(s.NonSnakeCase(), Ok(Some(12)));
        assert_eq!(s.many_args(1, 2, 3, 4, 5, 6, 7), Ok(Some(12 + 28)));
        assert_eq!(s.with_owned_mut(), Ok(Some(13)));

        assert_eq!(free_slice(&[10, 20, 30]), Ok(&[20, 30][..]));
        assert_eq!(free_slice(&[10]), Err(Status::BUFFER_TOO_SMALL));
        assert_eq!(free_generic::<u32, 9>(), Ok(Some(4 + 9)));

        let d0 = AtomicUsize::new(0);
        let d1 = AtomicUsize::new(0);
        assert!(S::with_drop_pair(&d0, &d1).is_ok());
        assert_eq!((d0.load(Ordering::Relaxed), d1.load(Ordering::Relaxed)), (1, 1));
    }
}
