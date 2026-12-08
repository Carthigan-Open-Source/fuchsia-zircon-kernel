// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of architecture-agnostic boot options, in alphabetical order,
//! preceded by the `OptionType` trait that all option types implement.

use core::fmt;
use core::str::Utf8Error;

use boot_options_macro::{check_cpp_layout, option_enum};

/// The type of a boot option.
pub(crate) trait OptionType: Sized {
    /// The default value of an option of this type, unless the option
    /// specifies otherwise.
    const DEFAULT: Self;

    /// Formats the syntax of the values of this type on the kernel command
    /// line: either a placeholder like `<u32>` or the alternatives, as in
    /// `[auto | <u32>]`.
    //
    // TODO(https://fxbug.dev/576429247): Outside of serialization, this is
    // to be used in complaints about values that do not parse.
    #[cfg_attr(not(any(test, feature = "serde")), expect(dead_code))]
    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// Formats the value as it would be spelled on the kernel command line.
    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// Sets the option to the value as it is spelled on the kernel command
    /// line: what follows the '=' of the option, which is empty if there is
    /// no '='. Returns false, leaving both the option and the spelling as
    /// they were, if that is not the spelling of a value of this type.
    ///
    /// The value is written in place rather than returned so that no copy of
    /// it need be left behind elsewhere, and its spelling is mutable so that
    /// a type whose values are secret may redact it once parsed.
    //
    // TODO(https://fxbug.dev/576429247): To be used in a follow-up change.
    #[cfg_attr(not(test), expect(dead_code))]
    fn parse(&mut self, value: &mut str) -> bool;
}

impl OptionType for bool {
    const DEFAULT: Self = false;

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<bool>")
    }

    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if *self { "true" } else { "false" })
    }

    /// Any value other than "false", "0", and "off" - even an empty one -
    /// parses as true.
    fn parse(&mut self, value: &mut str) -> bool {
        *self = !matches!(&*value, "false" | "0" | "off");
        true
    }
}

/// Implements `OptionType` for the integer type `$ty`, which defaults to zero
/// and is formatted in the manner of `%#x` in C: in hexadecimal, with a "0x"
/// prefix unless the value is zero.
///
/// It is parsed as the standard library does: in decimal or, given a "0x",
/// "0o", or "0b" prefix, in hexadecimal, octal, or binary. A leading "0" does
/// not make for octal, and a value that is out of range - as any negative one
/// is, the types being unsigned - does not parse.
macro_rules! impl_integer_option_type {
    ($ty:ty) => {
        impl OptionType for $ty {
            const DEFAULT: Self = 0;

            fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!("<", stringify!($ty), ">"))
            }

            fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                if *self == 0 { f.write_str("0") } else { write!(f, "{self:#x}") }
            }

            fn parse(&mut self, value: &mut str) -> bool {
                let (radix, digits) = match value.as_bytes() {
                    [b'0', b'x', ..] => (16, &value[2..]),
                    [b'0', b'o', ..] => (8, &value[2..]),
                    [b'0', b'b', ..] => (2, &value[2..]),
                    _ => (10, &*value),
                };
                // from_str_radix() would admit a sign after the prefix.
                if radix != 10 && digits.starts_with('+') {
                    return false;
                }
                let Ok(parsed) = <$ty>::from_str_radix(digits, radix) else {
                    return false;
                };
                *self = parsed;
                true
            }
        }
    };
}

impl_integer_option_type!(u8);
impl_integer_option_type!(u32);
impl_integer_option_type!(u64);

/// A thin wrapper around [`stdbind::Optional`] for which "auto" parses as
/// the empty value, indicating some context-defined default value.
///
/// As this is an alias and not a type of its own, any `stdbind::Optional<T>`
/// of an option type `T` is an option type of these semantics. An option
/// whose empty value is to mean something other than "auto" cannot then be an
/// `Optional` of an option type.
pub type AutoOr<T> = stdbind::Optional<T>;

impl<T: OptionType> OptionType for AutoOr<T> {
    const DEFAULT: Self = Self::None;

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[auto | ")?;
        T::syntax(f)?;
        f.write_str("]")
    }

    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Some(value) => value.format(f),
            Self::None => f.write_str("auto"),
        }
    }

    fn parse(&mut self, value: &mut str) -> bool {
        if &*value == "auto" {
            *self = Self::None;
            return true;
        }
        let mut parsed = T::DEFAULT;
        if !parsed.parse(value) {
            return false;
        }
        *self = Self::Some(parsed);
        true
    }
}

/// See `kernel.pmm-checker.action` and `kernel.ubsan.action`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckFailAction {
    #[default]
    #[value("oops")]
    Oops,

    #[value("panic")]
    Panic,
}

/// See `kernel.pmm-checker.enable`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckerEnable {
    #[value("true")]
    True,

    #[default]
    #[value("false")]
    False,

    #[value("auto")]
    Auto,
}

/// See `kernel.compression.storage-strategy`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStorageStrategy {
    #[default]
    #[value("none")]
    None,

    #[value("slot")]
    Slot,
}

/// See `kernel.compression.strategy`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStrategy {
    #[default]
    #[value("none")]
    None,

    #[value("lz4")]
    Lz4,
}

/// See `kernel.entropy-test.src`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntropyTestSource {
    #[default]
    #[value("hw_rng")]
    HwRng,

    #[value("jitterentropy")]
    JitterEntropy,
}

/// See `kernel.entropy-test.len`.
pub const MAX_ENTROPY_LENGTH: u64 = 1 << 20;

/// See `kernel.scheduler.fair-placement-affinity`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FairPlacementAffinity {
    #[value("cluster")]
    Cluster,

    #[default]
    #[value("idle")]
    Idle,

    #[value("headroom")]
    Headroom,

    #[value("queue-time")]
    QueueTime,
}

/// See `kernel.oom.behavior`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OomBehavior {
    #[default]
    #[value("reboot")]
    Reboot,

    #[value("jobkill")]
    JobKill,
}

/// See `kernel.page-scanner.page-table-eviction-policy`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageTableEvictionPolicy {
    #[value("on_request")]
    OnRequest,

    #[value("never")]
    Never,

    #[default]
    #[value("always")]
    Always,
}

/// See `kernel.test.ram.reserve`.
#[check_cpp_layout]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RamReservation {
    pub paddr: stdbind::Optional<u64>,
    pub size: u64,
}

impl OptionType for stdbind::Optional<RamReservation> {
    const DEFAULT: Self = Self::None;

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[<size> | <size>,<address>]")
    }

    /// Formats as `SIZE` or - once an address has been assigned -
    /// `SIZE,ADDRESS`.
    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Some(reservation) = self else {
            return Ok(());
        };
        reservation.size.format(f)?;
        if let stdbind::Optional::Some(paddr) = &reservation.paddr {
            f.write_str(",")?;
            paddr.format(f)?;
        }
        Ok(())
    }

    /// Parses `SIZE` or `SIZE,ADDRESS`, with an empty value being no
    /// reservation.
    fn parse(&mut self, value: &mut str) -> bool {
        if value.is_empty() {
            *self = Self::None;
            return true;
        }
        let (size, paddr) = match value.find(',') {
            Some(comma) => {
                let (size, rest) = value.split_at_mut(comma);
                (size, Some(&mut rest[1..]))
            }
            None => (value, None),
        };
        let mut reservation = RamReservation { paddr: stdbind::Optional::None, size: 0 };
        if !reservation.size.parse(size) {
            return false;
        }
        if let Some(paddr) = paddr {
            let mut address = 0u64;
            if !address.parse(paddr) {
                return false;
            }
            reservation.paddr = stdbind::Optional::Some(address);
        }
        *self = Self::Some(reservation);
        true
    }
}

/// Used for passing in secure random bits as ASCII hex digits. As a special
/// exception to the normal constraint that the command line text be left as
/// is in the ZBI item memory, the original command line text of the option's
/// value is redacted (the buffer modified in place) so it does not propagate
/// to userland.
#[check_cpp_layout]
#[repr(C)]
#[derive(Clone, Eq)]
pub struct RedactedHex {
    pub hex: SmallString,
    pub len: usize,
}

impl fmt::Debug for RedactedHex {
    /// Shows only the length of the value, which is itself never shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedHex").field("len", &self.len).finish_non_exhaustive()
    }
}

impl PartialEq for RedactedHex {
    fn eq(&self, other: &Self) -> bool {
        let lhs = &self.hex.0[..self.len.min(self.hex.0.len())];
        let rhs = &other.hex.0[..other.len.min(other.hex.0.len())];
        lhs == rhs
    }
}

impl OptionType for RedactedHex {
    const DEFAULT: Self = Self { hex: SmallString::DEFAULT, len: 0 };

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<hexadecimal>")
    }

    /// Formats as a description of the value, which is itself never shown.
    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.len > 0 {
            write!(f, "<redacted.{}.hex.chars>", self.len)?;
        }
        Ok(())
    }

    /// Parses hexadecimal digits, keeping only as many as fit, and then
    /// redacts them all in the original command line text. The digits are
    /// copied straight from that text so that they are held nowhere else.
    fn parse(&mut self, value: &mut str) -> bool {
        if !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let len = value.len().min(self.hex.0.len());
        let (digits, rest) = self.hex.0.split_at_mut(len);
        digits.copy_from_slice(&value.as_bytes()[..len]);
        rest.fill(0);
        self.len = len;

        // SAFETY: Every byte is replaced by an ASCII one, which leaves the
        // string as valid UTF-8.
        unsafe { value.as_bytes_mut() }.fill(b'x');
        true
    }
}

/// See `kernel.root-job.behavior`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootJobBehavior {
    #[value("halt")]
    Halt,

    #[default]
    #[value("reboot")]
    Reboot,

    #[value("bootloader")]
    Bootloader,

    #[value("recovery")]
    Recovery,

    #[value("shutdown")]
    Shutdown,
}

/// See `kernel.page-scanner.lru-action`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScannerLruAction {
    #[default]
    #[value("none")]
    None,

    #[value("evict_only")]
    EvictOnly,

    #[value("compress_only")]
    CompressOnly,

    #[value("evict_and_compress")]
    EvictAndCompress,
}

/// See `kernel.enable-serial-syscalls`.
#[check_cpp_layout]
#[option_enum]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialDebugSyscalls {
    #[default]
    #[value("false")]
    Disabled,

    #[value("true")]
    Enabled,

    #[value("output-only")]
    OutputOnly,
}

/// Holds a C string that, as the value of an option of this type, has a NUL
/// terminator: the last byte is NUL, even if there is an earlier terminator.
///
/// That is a convention upheld by C++ parsing and not an invariant of the
/// type that `unsafe` code may rely on. In particular, `RedactedHex::hex` may
/// be filled in its entirety with no terminator.
#[check_cpp_layout]
#[repr(transparent)]
#[derive(Clone, Debug, Eq)]
pub struct SmallString([u8; 160]);

impl PartialEq for SmallString {
    fn eq(&self, other: &Self) -> bool {
        self.bytes_until_nul() == other.bytes_until_nul()
    }
}

impl OptionType for SmallString {
    const DEFAULT: Self = Self::new("");

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<string>")
    }

    /// Formats the string up to its first NUL terminator.
    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.bytes_until_nul().utf8_chunks() {
            f.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                f.write_str("\u{fffd}")?;
            }
        }
        Ok(())
    }

    /// Any value parses, being truncated if need be to leave room for the
    /// NUL terminator. It is truncated at a character boundary, so that what
    /// is kept is still UTF-8.
    fn parse(&mut self, value: &mut str) -> bool {
        let len = value.floor_char_boundary(self.0.len() - 1);
        let (contents, rest) = self.0.split_at_mut(len);
        contents.copy_from_slice(&value.as_bytes()[..len]);
        rest.fill(0);
        true
    }
}

impl SmallString {
    /// Returns the string with the given contents. Should those contain a
    /// NUL, the string held ends at the first one.
    ///
    /// # Panics
    ///
    /// Panics if the contents do not leave room for the NUL terminator.
    pub const fn new(contents: &str) -> Self {
        assert!(contents.len() < size_of::<Self>());
        let mut bytes = [0; size_of::<Self>()];
        bytes.split_at_mut(contents.len()).0.copy_from_slice(contents.as_bytes());
        Self(bytes)
    }

    /// Returns the string held, which is the content up to the first NUL
    /// terminator (or that of the entire buffer if there is none), or an
    /// error if that is not valid UTF-8.
    pub const fn to_str(&self) -> Result<&str, Utf8Error> {
        str::from_utf8(self.bytes_until_nul())
    }

    /// Returns the bytes up to the first NUL terminator (or the entire buffer
    /// if there is none).
    const fn bytes_until_nul(&self) -> &[u8] {
        let mut len = 0;
        while len < self.0.len() && self.0[len] != 0 {
            len += 1;
        }
        self.0.split_at(len).0
    }
}

impl OptionType for uart::all::Config {
    const DEFAULT: Self = Self::NULL;

    fn syntax(f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[none | legacy | qemu | <type>,<base>,<irq>]")
    }

    fn format(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }

    fn parse(&mut self, value: &mut str) -> bool {
        let Ok(config) = value.parse() else {
            return false;
        };
        *self = config;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::string::String;

    use super::*;

    fn format_value<T: OptionType>(value: &T) -> String {
        let mut out = String::new();
        write!(&mut out, "{}", fmt::from_fn(|f| value.format(f))).unwrap();
        out
    }

    /// Returns the value that the given spelling parses as, if it does.
    fn parse<T: OptionType>(value: &str) -> Option<T> {
        let mut option = T::DEFAULT;
        option.parse(&mut String::from(value)).then_some(option)
    }

    #[test]
    fn primitive_formatting() {
        assert_eq!(format_value(&false), "false");
        assert_eq!(format_value(&true), "true");
        assert_eq!(format_value(&0u8), "0");
        assert_eq!(format_value(&0x1au8), "0x1a");
        assert_eq!(format_value(&0u32), "0");
        assert_eq!(format_value(&123u32), "0x7b");
        assert_eq!(format_value(&0u64), "0");
        assert_eq!(format_value(&456u64), "0x1c8");
    }

    #[test]
    fn auto_or_formatting() {
        assert_eq!(format_value(&AutoOr::<u32>::None), "auto");
        assert_eq!(format_value(&AutoOr::Some(0u32)), "0");
        assert_eq!(format_value(&AutoOr::Some(123u32)), "0x7b");
        assert_eq!(format_value(&AutoOr::<u64>::None), "auto");
        assert_eq!(format_value(&AutoOr::Some(456u64)), "0x1c8");
    }

    #[test]
    fn ram_reservation_formatting() {
        assert_eq!(format_value(&stdbind::Optional::<RamReservation>::None), "");
        assert_eq!(
            format_value(&stdbind::Optional::Some(RamReservation {
                paddr: stdbind::Optional::None,
                size: 0x1000,
            })),
            "0x1000"
        );
        assert_eq!(
            format_value(&stdbind::Optional::Some(RamReservation {
                paddr: stdbind::Optional::Some(0x20000),
                size: 0x1000,
            })),
            "0x1000,0x20000"
        );
    }

    #[test]
    fn small_string_eq_and_formatting() {
        let mut with_trailing = [0u8; 160];
        with_trailing[..3].copy_from_slice(b"abc");
        with_trailing[4] = b'z';
        assert_eq!(SmallString::new("abc"), SmallString(with_trailing));
        assert_eq!(format_value(&SmallString(with_trailing)), "abc");

        // Distinct non-NUL-terminated buffers must not compare equal.
        assert_ne!(SmallString([b'a'; 160]), SmallString([b'b'; 160]));
        assert_eq!(SmallString([b'a'; 160]), SmallString([b'a'; 160]));

        // Invalid UTF-8 bytes are formatted with the replacement character.
        let mut invalid_utf8 = [0u8; 160];
        invalid_utf8[..4].copy_from_slice(b"a\xffb\0");
        assert_eq!(format_value(&SmallString(invalid_utf8)), "a\u{fffd}b");
    }

    #[test]
    fn redacted_hex_eq_and_formatting() {
        assert_eq!(format_value(&RedactedHex::DEFAULT), "");

        let mut a_buf = [0u8; 160];
        a_buf[..6].copy_from_slice(b"abc123");
        let mut b_buf = [0u8; 160];
        b_buf[..10].copy_from_slice(b"abc123dead");
        // Trailing bytes past `len` are ignored, matching C++.
        let a = RedactedHex { hex: SmallString(a_buf), len: 6 };
        let b = RedactedHex { hex: SmallString(b_buf), len: 6 };
        assert_eq!(a, b);
        assert_eq!(format_value(&a), "<redacted.6.hex.chars>");

        // Distinct 160-byte non-NUL-terminated values must not compare equal.
        let full_a = RedactedHex { hex: SmallString([b'a'; 160]), len: 160 };
        let full_b = RedactedHex { hex: SmallString([b'b'; 160]), len: 160 };
        assert_ne!(full_a, full_b);
        assert_eq!(full_a, full_a.clone());
    }

    #[test]
    fn enum_formatting() {
        assert_eq!(format_value(&SerialDebugSyscalls::Disabled), "false");
        assert_eq!(format_value(&SerialDebugSyscalls::Enabled), "true");
        assert_eq!(format_value(&SerialDebugSyscalls::OutputOnly), "output-only");
    }

    #[test]
    fn syntax() {
        fn syntax<T: OptionType>() -> String {
            let mut out = String::new();
            write!(&mut out, "{}", fmt::from_fn(T::syntax)).unwrap();
            out
        }

        assert_eq!(syntax::<bool>(), "<bool>");
        assert_eq!(syntax::<u8>(), "<u8>");
        assert_eq!(syntax::<u32>(), "<u32>");
        assert_eq!(syntax::<u64>(), "<u64>");
        assert_eq!(syntax::<AutoOr<u32>>(), "[auto | <u32>]");
        assert_eq!(syntax::<AutoOr<u64>>(), "[auto | <u64>]");
        assert_eq!(syntax::<stdbind::Optional<RamReservation>>(), "[<size> | <size>,<address>]");
        assert_eq!(syntax::<RedactedHex>(), "<hexadecimal>");
        assert_eq!(syntax::<SmallString>(), "<string>");
        assert_eq!(syntax::<SerialDebugSyscalls>(), "[false | true | output-only]");
        assert_eq!(syntax::<uart::all::Config>(), "[none | legacy | qemu | <type>,<base>,<irq>]");
    }

    #[test]
    fn bool_parsing() {
        assert_eq!(parse::<bool>("false"), Some(false));
        assert_eq!(parse::<bool>("0"), Some(false));
        assert_eq!(parse::<bool>("off"), Some(false));
        assert_eq!(parse::<bool>("true"), Some(true));
        assert_eq!(parse::<bool>("1"), Some(true));
        assert_eq!(parse::<bool>(""), Some(true));
        assert_eq!(parse::<bool>("FALSE"), Some(true));
    }

    #[test]
    fn integer_parsing() {
        // Decimal, which a leading zero does not change.
        assert_eq!(parse::<u64>("0"), Some(0));
        assert_eq!(parse::<u64>("123"), Some(123));
        assert_eq!(parse::<u64>("+123"), Some(123));
        assert_eq!(parse::<u64>("010"), Some(10));
        assert_eq!(parse::<u64>("18446744073709551615"), Some(u64::MAX));

        // Hexadecimal.
        assert_eq!(parse::<u64>("0x1c8"), Some(0x1c8));
        assert_eq!(parse::<u64>("0xFF"), Some(0xff));
        assert_eq!(parse::<u64>("0xffffffffffffffff"), Some(u64::MAX));
        assert_eq!(parse::<u64>("0XFF"), None);
        assert_eq!(parse::<u64>("0x"), None);
        assert_eq!(parse::<u64>("0xg"), None);

        // Octal.
        assert_eq!(parse::<u64>("0o10"), Some(8));
        assert_eq!(parse::<u64>("0o1777777777777777777777"), Some(u64::MAX));
        assert_eq!(parse::<u64>("0o18"), None);
        assert_eq!(parse::<u64>("0o"), None);

        // Binary.
        assert_eq!(parse::<u64>("0b101"), Some(5));
        assert_eq!(parse::<u8>("0b11111111"), Some(u8::MAX));
        assert_eq!(parse::<u64>("0b102"), None);
        assert_eq!(parse::<u64>("0b"), None);

        // A sign may only precede decimal digits.
        assert_eq!(parse::<u64>("+0x10"), None);
        assert_eq!(parse::<u64>("0x+10"), None);
        assert_eq!(parse::<u64>("0x-10"), None);

        // Values too large for the type are out of range, in any base.
        assert_eq!(parse::<u64>("18446744073709551616"), None);
        assert_eq!(parse::<u64>("0x10000000000000000"), None);
        assert_eq!(parse::<u64>("0o2000000000000000000000"), None);
        assert_eq!(parse::<u32>("0xffffffff"), Some(u32::MAX));
        assert_eq!(parse::<u32>("0x100000000"), None);
        assert_eq!(parse::<u8>("255"), Some(u8::MAX));
        assert_eq!(parse::<u8>("256"), None);
        assert_eq!(parse::<u8>("0b100000000"), None);

        assert_eq!(parse::<u64>(""), None);
        assert_eq!(parse::<u64>("-"), None);
        assert_eq!(parse::<u64>("+"), None);
        assert_eq!(parse::<u64>("+-1"), None);
        assert_eq!(parse::<u64>("12a"), None);
        assert_eq!(parse::<u64>("1 "), None);
        assert_eq!(parse::<u64>("true"), None);
        assert_eq!(parse::<u64>("-true"), None);

        // Negative values do not parse, the types being unsigned.
        assert_eq!(parse::<u64>("-1"), None);
        assert_eq!(parse::<u8>("-256"), None);
        assert_eq!(parse::<u32>("-0x10"), None);
        assert_eq!(parse::<u64>("-0"), None);
        assert_eq!(parse::<u64>("-0x0"), None);
        assert_eq!(parse::<u64>("--1"), None);
        assert_eq!(parse::<u64>("-+1"), None);
        assert_eq!(parse::<u64>(&"-".repeat(1000)), None);
    }

    #[test]
    fn unparsable_values_leave_options_untouched() {
        fn assert_untouched<T: OptionType + Clone + PartialEq + fmt::Debug>(
            option: T,
            value: &str,
        ) {
            let mut parsed = option.clone();
            let mut source = String::from(value);
            assert!(!parsed.parse(&mut source));
            assert_eq!(parsed, option);
            assert_eq!(source, value);
        }

        assert_untouched(123u64, "abc");
        assert_untouched(AutoOr::Some(123u32), "abc");
        assert_untouched(
            stdbind::Optional::Some(RamReservation {
                paddr: stdbind::Optional::Some(0x20000),
                size: 0x1000,
            }),
            "0x2000,address",
        );
        assert_untouched(SerialDebugSyscalls::OutputOnly, "output");
    }

    #[test]
    fn auto_or_parsing() {
        assert_eq!(parse::<AutoOr<u32>>("auto"), Some(AutoOr::None));
        assert_eq!(parse::<AutoOr<u32>>("0"), Some(AutoOr::Some(0)));
        assert_eq!(parse::<AutoOr<u32>>("0x7b"), Some(AutoOr::Some(123)));
        assert_eq!(parse::<AutoOr<u64>>("456"), Some(AutoOr::Some(456)));
        assert_eq!(parse::<AutoOr<u32>>("0x100000000"), None);
        assert_eq!(parse::<AutoOr<u64>>(""), None);
        assert_eq!(parse::<AutoOr<u64>>("Auto"), None);
    }

    #[test]
    fn ram_reservation_parsing() {
        type Reservation = stdbind::Optional<RamReservation>;

        assert_eq!(parse::<Reservation>(""), Some(Reservation::None));
        assert_eq!(
            parse::<Reservation>("0x1000"),
            Some(Reservation::Some(RamReservation {
                paddr: stdbind::Optional::None,
                size: 0x1000
            }))
        );
        assert_eq!(
            parse::<Reservation>("4096,0x20000"),
            Some(Reservation::Some(RamReservation {
                paddr: stdbind::Optional::Some(0x20000),
                size: 0x1000
            }))
        );
        assert_eq!(parse::<Reservation>("size"), None);
        assert_eq!(parse::<Reservation>("0x1000,"), None);
        assert_eq!(parse::<Reservation>(",0x20000"), None);
        assert_eq!(parse::<Reservation>("0x1000,address"), None);
        assert_eq!(parse::<Reservation>("0x1000,0x20000,0"), None);
        assert_eq!(parse::<Reservation>("0x1000;0x20000"), None);
    }

    #[test]
    fn small_string_parsing() {
        assert_eq!(parse::<SmallString>(""), Some(SmallString::new("")));
        assert_eq!(parse::<SmallString>("abc"), Some(SmallString::new("abc")));

        // The longest value that fits leaves only the last byte for the NUL
        // terminator, and anything longer is truncated to that.
        let longest = "x".repeat(159);
        assert_eq!(parse::<SmallString>(&longest), Some(SmallString::new(&longest)));
        let string = parse::<SmallString>(&"x".repeat(200)).unwrap();
        assert_eq!(string, SmallString::new(&longest));
        assert_eq!(string.0[159], 0);

        // Truncation does not split a character: the two-byte one that
        // straddles the limit is dropped whole.
        let straddling = format!("{}\u{e9}", "x".repeat(158));
        assert_eq!(straddling.len(), 160);
        let string = parse::<SmallString>(&straddling).unwrap();
        assert_eq!(string.to_str(), Ok("x".repeat(158).as_str()));

        // A shorter value leaves nothing of a longer one that it replaces.
        let mut string = SmallString::new("abcdef");
        assert!(string.parse(&mut String::from("xy")));
        assert_eq!(string.0, SmallString::new("xy").0);
    }

    #[test]
    fn redacted_hex_parsing() {
        assert_eq!(parse::<RedactedHex>(""), Some(RedactedHex::DEFAULT));

        // The digits are redacted from the source once parsed.
        let mut source = String::from("abc123DEF");
        let mut parsed = RedactedHex::DEFAULT;
        assert!(parsed.parse(&mut source));
        assert_eq!(source, "xxxxxxxxx");
        assert_eq!(parsed.len, 9);
        assert_eq!(&parsed.hex.0[..9], b"abc123DEF");
        assert_eq!(parsed.hex.0[9..], [0; 151]);

        // A shorter value leaves nothing of a longer one that it replaces.
        let mut source = String::from("ab");
        assert!(parsed.parse(&mut source));
        assert_eq!(source, "xx");
        assert_eq!(parsed.len, 2);
        assert_eq!(&parsed.hex.0[..2], b"ab");
        assert_eq!(parsed.hex.0[2..], [0; 158]);

        // A value may fill the buffer, and anything longer is truncated to
        // that - though redacted in its entirety.
        let full = RedactedHex { hex: SmallString([b'a'; 160]), len: 160 };
        assert_eq!(parse::<RedactedHex>(&"a".repeat(160)), Some(full.clone()));
        let mut source = "a".repeat(200);
        assert!(parsed.parse(&mut source));
        assert_eq!(source, "x".repeat(200));
        assert_eq!(parsed, full);
        assert_eq!(parsed.len, 160);

        // A value that is not hexadecimal is not redacted, and leaves the
        // option as it was.
        let mut source = String::from("abc123xyz");
        assert!(!parsed.parse(&mut source));
        assert_eq!(source, "abc123xyz");
        assert_eq!(parsed, full);
        assert_eq!(parse::<RedactedHex>("0x12"), None);
    }

    #[test]
    fn enum_parsing() {
        assert_eq!(parse::<SerialDebugSyscalls>("false"), Some(SerialDebugSyscalls::Disabled));
        assert_eq!(parse::<SerialDebugSyscalls>("true"), Some(SerialDebugSyscalls::Enabled));
        assert_eq!(
            parse::<SerialDebugSyscalls>("output-only"),
            Some(SerialDebugSyscalls::OutputOnly)
        );
        assert_eq!(parse::<SerialDebugSyscalls>(""), None);
        assert_eq!(parse::<SerialDebugSyscalls>("True"), None);
        assert_eq!(parse::<SerialDebugSyscalls>("output"), None);
    }

    #[test]
    fn uart_config_parsing() {
        assert_eq!(parse::<uart::all::Config>("none"), Some(uart::all::Config::NULL));
        assert_eq!(parse::<uart::all::Config>("not-a-uart"), None);
    }

    #[test]
    fn formatted_values_parse_back() {
        fn assert_round_trip<T: OptionType + PartialEq + fmt::Debug>(value: T) {
            assert_eq!(parse::<T>(&format_value(&value)), Some(value));
        }

        assert_round_trip(false);
        assert_round_trip(true);
        assert_round_trip(0u8);
        assert_round_trip(u8::MAX);
        assert_round_trip(0u32);
        assert_round_trip(u32::MAX);
        assert_round_trip(0u64);
        assert_round_trip(u64::MAX);
        assert_round_trip(AutoOr::<u32>::None);
        assert_round_trip(AutoOr::Some(123u32));
        assert_round_trip(stdbind::Optional::<RamReservation>::None);
        assert_round_trip(stdbind::Optional::Some(RamReservation {
            paddr: stdbind::Optional::None,
            size: 0x1000,
        }));
        assert_round_trip(stdbind::Optional::Some(RamReservation {
            paddr: stdbind::Optional::Some(0x20000),
            size: 0x1000,
        }));
        assert_round_trip(SmallString::new("abc"));
        assert_round_trip(SerialDebugSyscalls::OutputOnly);
        assert_round_trip(uart::all::Config::NULL);
    }

    #[test]
    fn small_string_new() {
        let empty = SmallString::new("");
        assert_eq!(empty.0, [0; 160]);
        assert_eq!(empty.to_str(), Ok(""));

        // The bytes after the contents are zero-filled.
        let abc = SmallString::new("abc");
        assert_eq!(&abc.0[..3], b"abc");
        assert_eq!(abc.0[3..], [0; 157]);
        assert_eq!(abc.to_str(), Ok("abc"));

        // The longest contents leave only the last byte for the NUL
        // terminator.
        let longest = "x".repeat(159);
        let string = SmallString::new(&longest);
        assert_eq!(string.0[..159], *longest.as_bytes());
        assert_eq!(string.0[159], 0);
        assert_eq!(string.to_str(), Ok(longest.as_str()));
    }

    #[test]
    #[should_panic]
    fn small_string_new_panics_without_room_for_nul() {
        let _ = SmallString::new(&"x".repeat(160));
    }

    #[test]
    fn small_string_new_ends_at_first_nul() {
        let string = SmallString::new("a\0b");
        assert_eq!(string.to_str(), Ok("a"));
        assert_eq!(string, SmallString::new("a"));
    }
}
