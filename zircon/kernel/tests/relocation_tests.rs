// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// relocation tests
#[cfg(ktest)]
#[unittest::suite(name = "relocation")]
mod relocation_tests {
    use core::sync::atomic::{AtomicPtr, Ordering};

    /// Hide a pointer from the compiler, preventing it from optimising
    /// away memory accesses we want it to perform.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns `ptr` unchanged without mutating its pointee.
    #[inline]
    fn hide_pointer<T>(ptr: &T) -> &T {
        // `black_box` acts as an optimization barrier on `ptr`, so that the
        // compiler can no longer reason about the output of this function.
        core::hint::black_box(ptr)
    }

    /// Set up a trait hierarchy that requires use of dynamic dispatch, which may
    /// require vtables to have relocations applied to them.
    trait BaseClass: Sync {
        /// Returns the expected value for this concrete implementation.
        fn value(&self) -> u64;
    }

    /// First concrete implementation of [`BaseClass`].
    struct DerivedA {
        /// Non-zero-sized field read by [`BaseClass::value`] so static instances occupy
        /// a real relocated address that is dereferenced during dynamic dispatch.
        mask: u64,
    }

    impl DerivedA {
        /// Expected value returned by [`DerivedA::value`].
        const EXPECTED: u64 = 0xaaaa_aaaa_aaaa_aaaa;
    }

    impl BaseClass for DerivedA {
        fn value(&self) -> u64 {
            Self::EXPECTED ^ self.mask
        }
    }

    /// Second concrete implementation of [`BaseClass`].
    struct DerivedB {
        /// Non-zero-sized field read by [`BaseClass::value`] so static instances occupy
        /// a real relocated address that is dereferenced during dynamic dispatch.
        mask: u64,
    }

    impl DerivedB {
        /// Expected value returned by [`DerivedB::value`].
        const EXPECTED: u64 = 0xbbbb_bbbb_bbbb_bbbb;
    }

    impl BaseClass for DerivedB {
        fn value(&self) -> u64 {
            Self::EXPECTED ^ self.mask
        }
    }

    /// static pointer
    #[test]
    fn test_static_pointer() {
        // Create static pointers to another global: an immutable reference placed in
        // `.data.rel.ro` (`PT_GNU_RELRO`) and an interior-mutable `AtomicPtr` placed in
        // writable `.data`, so both relocated segments are exercised.
        const EXPECTED_VALUE: u64 = 0x1122_3344_aabb_ccdd;
        static STATIC_VALUE: u64 = EXPECTED_VALUE;
        static STATIC_VALUE_PTR: &u64 = &STATIC_VALUE; // expected to be patched (.data.rel.ro)
        static WRITABLE_STATIC_VALUE_PTR: AtomicPtr<u64> =
            AtomicPtr::new((&raw const STATIC_VALUE).cast_mut()); // expected to be patched (.data)

        unittest::expect_eq!(**hide_pointer(&STATIC_VALUE_PTR), EXPECTED_VALUE);

        let ptr: *const u64 =
            hide_pointer(&WRITABLE_STATIC_VALUE_PTR).load(Ordering::Relaxed).cast_const();
        // SAFETY:
        // Operation: raw pointer read `*ptr` (for `u64: Copy`, no ownership transfer occurs).
        // Contract: `ptr` must be non-null, aligned for `u64`, valid for reads of
        // `size_of::<u64>()` bytes within a single live allocation, point to an initialized
        // valid `u64`, and have no concurrent writes.
        // Evidence:
        // - `WRITABLE_STATIC_VALUE_PTR` is local to this function, initialized to
        //   `(&raw const STATIC_VALUE).cast_mut()`, and never mutated; by `hide_pointer`'s
        //   `# Safety-usable invariant`, `hide_pointer(&WRITABLE_STATIC_VALUE_PTR)` returns the
        //   same reference without mutating it, so `load(Ordering::Relaxed).cast_const()` yields
        //   the pointer to `STATIC_VALUE` with its original address and read provenance preserved
        //   (per `core` pointer `.cast_mut()` / `.cast_const()` docs).
        // - `STATIC_VALUE` is an immutable `'static` `u64` initialized to `EXPECTED_VALUE` with no
        //   interior mutability, so by the Rust Reference it is a single live, non-null,
        //   `align_of::<u64>()`-aligned, initialized allocation for `'static` with no writes.
        let writable_value = unsafe { *ptr };
        unittest::expect_eq!(writable_value, EXPECTED_VALUE);
    }

    /// static function pointer
    #[test]
    fn test_static_function_pointer() {
        // Set up a static variable containing a statically initialized function pointer.
        //
        // This requires a relocation to be processed to ensure that it points to the
        // right location.
        const EXPECTED_VALUE: u64 = 0xaabb_ccdd_1234_5678;

        /// Callback invoked indirectly through a relocated function pointer.
        fn callback() -> u64 {
            EXPECTED_VALUE
        }
        static CALLBACK_PTR: fn() -> u64 = callback; // expected to be patched

        // Call the function pointer.
        unittest::expect_eq!((*hide_pointer(&CALLBACK_PTR))(), EXPECTED_VALUE);
    }

    /// virtual dispatch
    #[test]
    fn test_virtual_dispatch() {
        // Set up statically defined subclasses.
        static DERIVED_A: DerivedA = DerivedA { mask: 0 };
        static DERIVED_B: DerivedB = DerivedB { mask: 0 };
        static ABSTRACT_A: &dyn BaseClass = &DERIVED_A; // expected to be patched
        static ABSTRACT_B: &dyn BaseClass = &DERIVED_B; // expected to be patched

        // Call into the derived classes.
        unittest::expect_eq!((*hide_pointer(&ABSTRACT_A)).value(), DerivedA::EXPECTED);
        unittest::expect_eq!((*hide_pointer(&ABSTRACT_B)).value(), DerivedB::EXPECTED);
    }
}
