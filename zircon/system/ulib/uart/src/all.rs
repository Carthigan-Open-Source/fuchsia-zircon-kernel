// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::fmt;
use core::mem::MaybeUninit;
use core::str::FromStr;

use uart_bindings as bindings;
use zr::static_assert;

// SAFETY: These match the signatures of the C++ definitions in ffi.cc, where
// `Config` stands for `uart::all::Config<>` - having the same size and
// alignment (asserted below) - and `bindings::UartAllConfigParts` is generated
// from its C++ definition.
unsafe extern "C" {
    /// Returns whether the two configurations are equal.
    ///
    /// # Safety
    ///
    /// `lhs` and `rhs` must each point to a valid `uart::all::Config<>`. Both
    /// are only read and neither is retained.
    fn cpp_uart_all_config_eq(lhs: *const Config, rhs: *const Config) -> bool;

    /// Default-constructs a configuration in place.
    ///
    /// # Safety
    ///
    /// `config` must point to aligned, writable, unaliased storage for a
    /// `uart::all::Config<>`, which may be uninitialized. On return it holds
    /// a valid `uart::all::Config<>`.
    fn cpp_uart_all_config_init_default(config: *mut Config);

    /// Gives the parts of a configuration as it would be spelled for
    /// `kernel.serial`.
    ///
    /// # Safety
    ///
    /// `config` must point to a valid `uart::all::Config<>`, which is only
    /// read and not retained. In the returned value, `name` is non-null and
    /// points to `name_len` bytes of static, immutable storage.
    fn cpp_uart_all_config_parts(config: *const Config) -> bindings::UartAllConfigParts;

    /// Parses a configuration as it would be spelled for `kernel.serial`,
    /// returning whether it gave one of a supported driver.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for reads of `len` bytes, and is ignored if `len`
    /// is zero; the bytes are not retained. `config` must point to aligned,
    /// writable, unaliased storage for a `uart::all::Config<>`, which may be
    /// uninitialized. It holds a valid `uart::all::Config<>` on return if and
    /// only if the return value is true, and is otherwise untouched.
    fn cpp_uart_all_config_parse(ptr: *const u8, len: usize, config: *mut Config) -> bool;
}

const CONFIG_SIZE: usize = size_of::<bindings::UartAllConfigLayout>();

/// An opaque representation of the C++ `uart::all::Config<>`.
///
/// Every value is a valid C++ `uart::all::Config<>`: it was either
/// initialized by C++ - as when parsed from a string - or is
/// `Config::NULL`.
//
// TODO(https://fxbug.dev/591559854): Migrate callers (notably `BootOptions`) to
// `crate::Config` and remove this opaque FFI wrapper once C++ layout
// compatibility with `uart::all::Config<>` is no longer needed.
#[derive(Clone, Copy)]
#[repr(C, align(8))]
pub struct Config {
    // Safety invariant: These bytes are the object representation of a valid
    // C++ `uart::all::Config<>`, which is trivially copyable (asserted in
    // ffi.cc).
    _opaque: [MaybeUninit<u8>; CONFIG_SIZE],
}

static_assert!(size_of::<Config>() == size_of::<bindings::UartAllConfigLayout>());
static_assert!(align_of::<Config>() == align_of::<bindings::UartAllConfigLayout>());

impl Config {
    /// The default-constructed configuration, which represents the null
    /// driver.
    //
    // All zeroes is a valid `uart::all::Config<>`, being the first variant
    // alternative (the null driver) with a zeroed configuration. Static
    // assertions in ffi.cc check the assumptions behind that, and a unit test
    // checks that a default-constructed C++ instance is indeed all zeroes.
    pub const NULL: Self = Self { _opaque: [MaybeUninit::new(0); CONFIG_SIZE] };
}

impl Default for Config {
    fn default() -> Self {
        let mut config = MaybeUninit::<Self>::uninit();
        // SAFETY: `Config` has the same size and alignment as C++
        // `uart::all::Config<>` (asserted above), and `config.as_mut_ptr()`
        // points to valid, aligned, writable, unaliased storage for one
        // instance, which `cpp_uart_all_config_init_default` constructs in
        // place via placement new.
        unsafe { cpp_uart_all_config_init_default(config.as_mut_ptr()) };
        // SAFETY: `config` was initialized as a valid C++ `uart::all::Config<>`
        // by the call above, and `_opaque` uses `MaybeUninit<u8>` so any
        // uninitialized variant/padding bytes remain valid in Rust.
        unsafe { config.assume_init() }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config").finish_non_exhaustive()
    }
}

impl fmt::Display for Config {
    /// Formats the configuration as it would be given by `kernel.serial`:
    /// `<name>[,<arg>...]`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: `self` is a valid C++ `uart::all::Config<>` by the type's
        // invariant, with the same size and alignment (asserted above), and
        // is only read and not retained.
        let parts = unsafe { cpp_uart_all_config_parts(self) };

        // SAFETY: When `name_len > 0`, `name` points to `name_len`
        // initialized, immutable bytes of a driver's name, which is a C++
        // string constant with static storage and so no larger than
        // `isize::MAX`. `c_char` and `u8` have the same size and alignment.
        let name: &[u8] = unsafe { zr::slice_from_raw_parts(parts.name.cast(), parts.name_len) };
        f.write_str(str::from_utf8(name).map_err(|_| fmt::Error)?)?;

        // Each argument is formatted in the manner of `%#x` in C: in
        // hexadecimal, with a "0x" prefix unless the value is zero.
        for &arg in parts.args.get(..parts.num_args).ok_or(fmt::Error)? {
            if arg == 0 { f.write_str(",0") } else { write!(f, ",{arg:#x}") }?;
        }
        Ok(())
    }
}

/// The error of parsing a string that does not give the configuration of a
/// supported driver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParseConfigError;

impl FromStr for Config {
    type Err = ParseConfigError;

    /// Parses a configuration as it would be given by `kernel.serial`. This
    /// is the inverse of its `Display` implementation, but further admits
    /// the aliases that particular drivers define (e.g., "legacy").
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut config = MaybeUninit::<Self>::uninit();
        // SAFETY: `s` is valid for reads of its length and is not retained;
        // when empty, its (dangling) pointer is ignored. `config` is valid,
        // aligned, writable, unaliased storage for a C++
        // `uart::all::Config<>` (layout asserted above).
        let parsed = unsafe { cpp_uart_all_config_parse(s.as_ptr(), s.len(), config.as_mut_ptr()) };
        if !parsed {
            return Err(ParseConfigError);
        }
        // SAFETY: A true return value means that C++ constructed a
        // `uart::all::Config<>` in `config`.
        Ok(unsafe { config.assume_init() })
    }
}

impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: Every `Config` is a valid C++ `uart::all::Config<>`. That is
        // an invariant of the type: safe code cannot construct one, any
        // instance from outside this crate was initialized by C++, and
        // `NULL` is the representation of a default-constructed one (see
        // its documentation).
        unsafe { cpp_uart_all_config_eq(self, other) }
    }
}

impl Eq for Config {}

// TODO(https://fxbug.dev/591559854): Delete the tests that only check for
// drift from C++ once `Config` is defined in Rust rather than being an opaque
// stand-in for the C++ type.
#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;

    use super::*;

    /// The spellings of configurations of each supported driver, as `Display`
    /// gives them. Which drivers are supported varies by architecture.
    const SPELLINGS: &[&str] = &[
        "none",
        "ns8250-8bit,0x10000000,0xa,0",
        "pxa,0xd4017000,0x1b,0x1",
        "dw8250,0xfe660000,0x16,0",
        #[cfg(not(target_arch = "x86_64"))]
        "ns8250,0x10000000,0xa,0",
        #[cfg(target_arch = "aarch64")]
        "amlogic,0xff803000,0xe1,0",
        #[cfg(target_arch = "aarch64")]
        "geni,0xa90000,0x1a5,0x4",
        #[cfg(target_arch = "aarch64")]
        "pl011,0x9000000,0x21,0",
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        "exynos_usi,0x10870000,0x2a3,0",
        #[cfg(target_arch = "x86_64")]
        "ioport,0x3f8,0x4",
        #[cfg(target_arch = "x86_64")]
        "mmio,0xfe034000,0x21,0",
    ];

    /// Asserts that the configurations of the given spellings are equal only
    /// to themselves.
    fn assert_pairwise_distinct(spellings: &[&str]) {
        for (i, spelling) in spellings.iter().enumerate() {
            let config: Config = spelling.parse().unwrap();
            for (j, other) in spellings.iter().enumerate() {
                let other: Config = other.parse().unwrap();
                assert_eq!(config == other, i == j, "{spelling} vs. {other}");
            }
        }
    }

    #[test]
    fn default_matches_cpp() {
        // The bytes are checked before C++ is given `Config::NULL` to
        // interpret. The storage is zeroed first so that any bytes that
        // default construction leaves unwritten (i.e., padding) are
        // well-defined.
        let mut config = MaybeUninit::<Config>::zeroed();
        // SAFETY: `config.as_mut_ptr()` points to valid, aligned, writable,
        // unaliased storage for a C++ `uart::all::Config<>` (layout asserted
        // above).
        unsafe { cpp_uart_all_config_init_default(config.as_mut_ptr()) };
        // SAFETY: Every byte of `config` was initialized by `zeroed()`, if
        // not subsequently by the call above, and `[u8; CONFIG_SIZE]` has the
        // same size as `Config` with no stricter an alignment.
        let bytes = unsafe { config.as_ptr().cast::<[u8; CONFIG_SIZE]>().read() };
        assert_eq!(bytes, [0; CONFIG_SIZE]);

        assert_eq!(Config::NULL, Config::default());
    }

    #[test]
    fn default_is_none() {
        assert_eq!(Config::NULL.to_string(), "none");
        assert_eq!("none".parse::<Config>(), Ok(Config::NULL));
    }

    #[test]
    fn spellings_round_trip() {
        for spelling in SPELLINGS {
            let config: Config = spelling.parse().unwrap();
            assert_eq!(config.to_string(), *spelling);
        }
    }

    #[test]
    fn different_spellings_differ() {
        assert_pairwise_distinct(SPELLINGS);
    }

    #[test]
    fn same_driver_configs_differ() {
        assert_pairwise_distinct(&[
            "dw8250,0xfe660000,0x16,0",
            "dw8250,0xfe661000,0x16,0",
            "dw8250,0xfe660000,0x17,0",
            "dw8250,0xfe660000,0x16,0x1",
        ]);
    }

    #[test]
    fn aliases_parse_to_canonical_spellings() {
        const ALIASES: &[(&str, &str)] = &[
            #[cfg(target_arch = "x86_64")]
            ("legacy", "ioport,0x3f8,0x4"),
            #[cfg(target_arch = "aarch64")]
            ("qemu", "pl011,0x9000000,0x21,0xa"),
        ];
        for (alias, spelling) in ALIASES {
            let config: Config = alias.parse().unwrap();
            assert_eq!(config.to_string(), *spelling, "{alias}");
        }
    }

    #[test]
    fn omitted_mmio_flags_default_to_zero() {
        let config: Config = "dw8250,0xfe660000,0x16".parse().unwrap();
        assert_eq!(config.to_string(), "dw8250,0xfe660000,0x16,0");
    }

    #[test]
    fn unparsable_strings_are_rejected() {
        for string in ["", "bogus", "none,0x1", "dw8250", "dw8250,"] {
            assert_eq!(string.parse::<Config>(), Err(ParseConfigError), "{string:?}");
        }
    }
}
