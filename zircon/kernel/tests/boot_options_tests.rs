// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Boot options tests.
#[cfg(ktest)]
#[unittest::suite(name = "boot_options")]
mod boot_options_tests {
    use core::mem::MaybeUninit;
    use kalloc::prelude::*;

    use boot_options::BootOptions;
    use kalloc::Box;
    use unittest::{expect_true, unwrap_ok};

    // SAFETY: This matches the declaration in <lib/boot-options/boot-options.h>,
    // where `ffi::Uninitialized<BootOptions>` is storage for a C++ `BootOptions`,
    // the layout of which the Rust `BootOptions` shares (asserted in
    // `boot_options`).
    unsafe extern "C" {
        /// Constructs a default C++ `BootOptions` at `opts`.
        ///
        /// TODO(https://fxbug.dev/576429247): Remove once the Rust is the
        /// source of truth and there are no C++ defaults to check against.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `opts` is non-null, aligned, and
        /// points to a single allocation of `size_of::<BootOptions>()`
        /// writable bytes that nothing else accesses for the duration of the
        /// call. On return, `*opts` is a valid `BootOptions` and `opts` is not
        /// retained. The C++ `BootOptions` is trivially destructible, so the
        /// value may be dropped or deallocated without running a destructor.
        fn cpp_boot_options_init_default(opts: *mut MaybeUninit<BootOptions>);
    }

    /// Tests that the Rust defaults are those of a default C++ `BootOptions`.
    #[test]
    fn test_defaults_match_cpp() {
        static RUST_DEFAULTED: BootOptions = BootOptions::new();

        let mut cpp_defaulted = unwrap_ok!(Box::<BootOptions>::try_new_uninit());
        // SAFETY: `&raw mut *cpp_defaulted` is non-null and aligned, and
        // points to the box's heap allocation for one `BootOptions`, which is
        // writable and to which the box has exclusive access.
        unsafe { cpp_boot_options_init_default(&raw mut *cpp_defaulted) };
        // SAFETY: `cpp_defaulted` was initialized by the call above.
        let cpp_defaulted = unsafe { cpp_defaulted.assume_init() };
        expect_true!(RUST_DEFAULTED == *cpp_defaulted);
    }
}
