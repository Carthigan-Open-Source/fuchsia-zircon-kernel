// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Boot options tests.
#[cfg(ktest)]
#[unittest::suite(name = "boot_options")]
mod boot_options_tests {
    use core::fmt;
    use core::mem::MaybeUninit;

    use boot_options::BootOptions;
    use kalloc::Box;
    use unittest::{assert_true, expect_eq, expect_true, unwrap_ok};

    // SAFETY: These match the declarations in <lib/boot-options/boot-options.h>,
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

        /// Writes out what the C++ `BootOptions::Show()` does to `buffer`,
        /// truncating if need be and leaving room for a NUL terminator, and
        /// returns the number of bytes written.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `opts` points to a valid
        /// `BootOptions`, which is only read, and that `buffer` is valid for
        /// writes of `size` bytes that nothing else accesses for the duration
        /// of the call. Neither is retained.
        fn cpp_boot_options_show(
            opts: *const BootOptions,
            defaults: bool,
            buffer: *mut u8,
            size: usize,
        ) -> usize;
    }

    /// A writer that just counts the bytes written to it.
    struct SinkSizeCounter(usize);

    impl fmt::Write for SinkSizeCounter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }

    /// A writer that succeeds only so long as what is written to it is the
    /// rest of what is expected.
    struct Expected<'a>(&'a [u8]);

    impl fmt::Write for Expected<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 = self.0.strip_prefix(s.as_bytes()).ok_or(fmt::Error)?;
            Ok(())
        }
    }

    /// Writes out each option as the C++ `BootOptions::Show()` does: on a
    /// line of its own as `<name>=<value>`, followed by
    /// ` (default <name>=<default>)` if the defaults are to be shown.
    fn show(options: &BootOptions, defaults: bool, out: &mut dyn fmt::Write) -> fmt::Result {
        let mut result = Ok(());
        options.for_each_option(&mut |name, value, default| {
            let written = if defaults {
                writeln!(out, "{name}={value} (default {name}={default})")
            } else {
                writeln!(out, "{name}={value}")
            };
            result = result.and(written);
        });
        result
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

    /// Tests that `for_each_option()` gives what the C++ `Show()` writes out.
    #[test]
    fn test_for_each_option_matches_cpp_show() {
        let boot_options = BootOptions::get();
        for defaults in [true, false] {
            // The buffer for the C++ output is only as large as it would
            // need to be for the Rust output: that, plus two more bytes so
            // that there is room for a NUL terminator even if C++ writes
            // more than expected.
            let mut size = SinkSizeCounter(0);
            assert_true!(show(boot_options, defaults, &mut size).is_ok());
            let size = size.0;
            let mut buffer = unwrap_ok!(Box::<[u8]>::try_new_zeroed_slice(size + 2));

            // The length is taken first, as borrowing the buffer for it
            // after the pointer was derived would invalidate the latter for
            // writes.
            let buffer_len = buffer.len();

            // SAFETY: Layout matches C++ (asserted in `boot_options`), and
            // `buffer` is valid for writes of its length.
            let len = unsafe {
                cpp_boot_options_show(boot_options, defaults, buffer.as_mut_ptr(), buffer_len)
            };
            expect_eq!(len, size);

            let mut expected = Expected(&buffer[..len]);
            expect_true!(show(boot_options, defaults, &mut expected).is_ok());
            expect_true!(expected.0.is_empty());
        }
    }
}
