// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/581987928): Remove `#![coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#![coverage(off)]

use core::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16,
    AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

use paste::paste;

/// Wrapper around atomic types that assumes `Ordering::Relaxed` for all
/// operations to simplify pure relaxed use cases.
#[repr(transparent)]
#[derive(Debug, Default)]
pub struct RelaxedAtomic<T> {
    wrapped: T,
}

impl RelaxedAtomic<AtomicBool> {
    /// Creates a new `RelaxedAtomic`.
    #[inline]
    pub const fn new(value: bool) -> Self {
        Self { wrapped: AtomicBool::new(value) }
    }

    /// Loads the value with relaxed ordering.
    #[inline]
    pub fn load(&self) -> bool {
        self.wrapped.load(Ordering::Relaxed)
    }

    /// Stores the value with relaxed ordering.
    #[inline]
    pub fn store(&self, desired: bool) {
        self.wrapped.store(desired, Ordering::Relaxed)
    }
}
pub type RelaxedAtomicBool = RelaxedAtomic<AtomicBool>;

// Use a macro to stamp out a bunch of implementations until generic_atomic is stabilized.
// https://github.com/rust-lang/rust/issues/130539.
macro_rules! impl_relaxed_atomic {
    ($atomic_type:ident, $prim_type:ty) => {
        impl RelaxedAtomic<$atomic_type> {
            /// Creates a new `RelaxedAtomic`.
            #[inline]
            pub const fn new(value: $prim_type) -> Self {
                Self { wrapped: $atomic_type::new(value) }
            }

            /// Loads the value with relaxed ordering.
            #[inline]
            pub fn load(&self) -> $prim_type {
                self.wrapped.load(::core::sync::atomic::Ordering::Relaxed)
            }

            /// Stores the value with relaxed ordering.
            #[inline]
            pub fn store(&self, desired: $prim_type) {
                self.wrapped.store(desired, ::core::sync::atomic::Ordering::Relaxed)
            }

            /// Stores a value into the atomic integer, returning the previous value, with relaxed
            /// ordering.
            #[inline]
            pub fn swap(&self, desired: $prim_type) -> $prim_type {
                self.wrapped.swap(desired, ::core::sync::atomic::Ordering::Relaxed)
            }

            /// Adds to the current value, returning the previous value, with relaxed ordering.
            #[inline]
            pub fn fetch_add(&self, value: $prim_type) -> $prim_type {
                self.wrapped.fetch_add(value, ::core::sync::atomic::Ordering::Relaxed)
            }

            /// Subtracts from the current value, returning the previous value, with relaxed
            /// ordering.
            #[inline]
            pub fn fetch_sub(&self, value: $prim_type) -> $prim_type {
                self.wrapped.fetch_sub(value, ::core::sync::atomic::Ordering::Relaxed)
            }

            /// Bitwise "and" with the current value, returning the previous value, with relaxed
            /// ordering.
            #[inline]
            pub fn fetch_and(&self, value: $prim_type) -> $prim_type {
                self.wrapped.fetch_and(value, ::core::sync::atomic::Ordering::Relaxed)
            }

            /// Bitwise "or" with the current value, returning the previous value, with relaxed
            /// ordering.
            #[inline]
            pub fn fetch_or(&self, value: $prim_type) -> $prim_type {
                self.wrapped.fetch_or(value, ::core::sync::atomic::Ordering::Relaxed)
            }
        }
        paste! {
            pub type [<Relaxed $atomic_type>] = RelaxedAtomic<$atomic_type>;
        }
    };
}

impl_relaxed_atomic!(AtomicI8, i8);
impl_relaxed_atomic!(AtomicI16, i16);
impl_relaxed_atomic!(AtomicI32, i32);
impl_relaxed_atomic!(AtomicI64, i64);
impl_relaxed_atomic!(AtomicIsize, isize);
impl_relaxed_atomic!(AtomicU8, u8);
impl_relaxed_atomic!(AtomicU16, u16);
impl_relaxed_atomic!(AtomicU32, u32);
impl_relaxed_atomic!(AtomicU64, u64);
impl_relaxed_atomic!(AtomicUsize, usize);

/// Tests for the relaxed atomic wrapper.
#[cfg(ktest)]
#[unittest::suite(name = "relaxed_atomic")]
mod tests {
    use core::mem::{align_of, size_of};

    use super::{
        RelaxedAtomicBool, RelaxedAtomicI8, RelaxedAtomicI16, RelaxedAtomicI32, RelaxedAtomicI64,
        RelaxedAtomicIsize, RelaxedAtomicU8, RelaxedAtomicU16, RelaxedAtomicU32, RelaxedAtomicU64,
        RelaxedAtomicUsize,
    };

    /// Boolean operations test
    #[test]
    fn bool_ops_test() {
        let value = RelaxedAtomicBool::new(true);
        unittest::assert_true!(value.load());

        value.store(false);
        unittest::assert_false!(value.load());

        let default_value = RelaxedAtomicBool::default();
        unittest::assert_false!(default_value.load());
    }

    /// Integer operations test
    #[test]
    fn integer_ops_test() {
        zr::static_assert!(size_of::<RelaxedAtomicBool>() == size_of::<bool>());
        zr::static_assert!(align_of::<RelaxedAtomicBool>() == align_of::<bool>());

        macro_rules! check_unsigned_ops {
            ($atomic:ty, $prim:ty) => {{
                zr::static_assert!(size_of::<$atomic>() == size_of::<$prim>());
                zr::static_assert!(align_of::<$atomic>() == align_of::<$prim>());

                let default_val = <$atomic>::default();
                unittest::assert_eq!(0 as $prim, default_val.load());

                let val = <$atomic>::new(10);
                unittest::assert_eq!(10 as $prim, val.load());

                val.store(20);
                unittest::assert_eq!(20 as $prim, val.load());

                unittest::assert_eq!(20 as $prim, val.swap(30));
                unittest::assert_eq!(30 as $prim, val.load());

                unittest::assert_eq!(30 as $prim, val.fetch_add(12));
                unittest::assert_eq!(42 as $prim, val.load());

                unittest::assert_eq!(42 as $prim, val.fetch_sub(7));
                unittest::assert_eq!(35 as $prim, val.load());

                unittest::assert_eq!(35 as $prim, val.fetch_and(0x0f));
                unittest::assert_eq!(3 as $prim, val.load());

                unittest::assert_eq!(3 as $prim, val.fetch_or(0x50));
                unittest::assert_eq!(0x53 as $prim, val.load());

                // Verify wrapping arithmetic across bounds.
                val.store(<$prim>::MAX);
                unittest::assert_eq!(<$prim>::MAX, val.fetch_add(1));
                unittest::assert_eq!(<$prim>::MIN, val.load());

                unittest::assert_eq!(<$prim>::MIN, val.fetch_sub(1));
                unittest::assert_eq!(<$prim>::MAX, val.load());
            }};
        }

        macro_rules! check_signed_ops {
            ($atomic:ty, $prim:ty) => {{
                zr::static_assert!(size_of::<$atomic>() == size_of::<$prim>());
                zr::static_assert!(align_of::<$atomic>() == align_of::<$prim>());

                let default_val = <$atomic>::default();
                unittest::assert_eq!(0 as $prim, default_val.load());

                let val = <$atomic>::new(-10);
                unittest::assert_eq!(-10 as $prim, val.load());

                val.store(-42);
                unittest::assert_eq!(-42 as $prim, val.load());

                unittest::assert_eq!(-42 as $prim, val.swap(-7));
                unittest::assert_eq!(-7 as $prim, val.load());

                unittest::assert_eq!(-7 as $prim, val.fetch_add(20));
                unittest::assert_eq!(13 as $prim, val.load());

                unittest::assert_eq!(13 as $prim, val.fetch_add(-5));
                unittest::assert_eq!(8 as $prim, val.load());

                unittest::assert_eq!(8 as $prim, val.fetch_sub(25));
                unittest::assert_eq!(-17 as $prim, val.load());

                unittest::assert_eq!(-17 as $prim, val.fetch_sub(-3));
                unittest::assert_eq!(-14 as $prim, val.load());

                val.store(0x3a);
                unittest::assert_eq!(0x3a as $prim, val.fetch_and(0x0f));
                unittest::assert_eq!(0x0a as $prim, val.load());

                unittest::assert_eq!(0x0a as $prim, val.fetch_or(0x50));
                unittest::assert_eq!(0x5a as $prim, val.load());

                val.store(-1);
                unittest::assert_eq!(-1 as $prim, val.fetch_and(-16));
                unittest::assert_eq!(-16 as $prim, val.load());

                unittest::assert_eq!(-16 as $prim, val.fetch_or(5));
                unittest::assert_eq!(-11 as $prim, val.load());

                // Verify two's-complement wrapping across signed bounds.
                val.store(<$prim>::MAX);
                unittest::assert_eq!(<$prim>::MAX, val.fetch_add(1));
                unittest::assert_eq!(<$prim>::MIN, val.load());

                unittest::assert_eq!(<$prim>::MIN, val.fetch_sub(1));
                unittest::assert_eq!(<$prim>::MAX, val.load());
            }};
        }

        check_signed_ops!(RelaxedAtomicI8, i8);
        check_signed_ops!(RelaxedAtomicI16, i16);
        check_signed_ops!(RelaxedAtomicI32, i32);
        check_signed_ops!(RelaxedAtomicI64, i64);
        check_signed_ops!(RelaxedAtomicIsize, isize);

        check_unsigned_ops!(RelaxedAtomicU8, u8);
        check_unsigned_ops!(RelaxedAtomicU16, u16);
        check_unsigned_ops!(RelaxedAtomicU32, u32);
        check_unsigned_ops!(RelaxedAtomicU64, u64);
        check_unsigned_ops!(RelaxedAtomicUsize, usize);
    }
}
