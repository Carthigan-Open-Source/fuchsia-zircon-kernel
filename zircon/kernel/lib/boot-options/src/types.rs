// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of architecture-agnostic boot options, in alphabetical order,
//! preceded by the `OptionType` trait that all option types implement.

use core::fmt;
use core::str::Utf8Error;

use boot_options_macro::check_cpp_layout;

/// The type of a boot option.
pub(crate) trait OptionType: Sized {
    /// The default value of an option of this type, unless the option
    /// specifies otherwise.
    const DEFAULT: Self;
}

impl OptionType for bool {
    const DEFAULT: Self = false;
}

impl OptionType for u8 {
    const DEFAULT: Self = 0;
}

impl OptionType for u32 {
    const DEFAULT: Self = 0;
}

impl OptionType for u64 {
    const DEFAULT: Self = 0;
}

/// A thin wrapper around [`stdbind::Optional`] for which "auto" parses as
/// the empty value, indicating some context-defined default value.
pub type AutoOr<T> = stdbind::Optional<T>;

impl<T: OptionType> OptionType for AutoOr<T> {
    const DEFAULT: Self = Self::None;
}

/// See `kernel.pmm-checker.action` and `kernel.ubsan.action`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckFailAction {
    Oops,
    Panic,
}

impl OptionType for CheckFailAction {
    const DEFAULT: Self = Self::Oops;
}

/// See `kernel.pmm-checker.enable`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckerEnable {
    True,
    False,
    Auto,
}

impl OptionType for CheckerEnable {
    const DEFAULT: Self = Self::False;
}

/// See `kernel.compression.storage-strategy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStorageStrategy {
    None,
    Slot,
}

impl OptionType for CompressionStorageStrategy {
    const DEFAULT: Self = Self::None;
}

/// See `kernel.compression.strategy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStrategy {
    None,
    Lz4,
}

impl OptionType for CompressionStrategy {
    const DEFAULT: Self = Self::None;
}

/// See `kernel.entropy-test.src`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntropyTestSource {
    HwRng,
    JitterEntropy,
}

impl OptionType for EntropyTestSource {
    const DEFAULT: Self = Self::HwRng;
}

/// See `kernel.entropy-test.len`.
pub const MAX_ENTROPY_LENGTH: u64 = 1 << 20;

/// See `kernel.scheduler.fair-placement-affinity`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FairPlacementAffinity {
    Cluster,
    Idle,
    Headroom,
    QueueTime,
}

impl OptionType for FairPlacementAffinity {
    const DEFAULT: Self = Self::Idle;
}

/// See `kernel.oom.behavior`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OomBehavior {
    Reboot,
    JobKill,
}

impl OptionType for OomBehavior {
    const DEFAULT: Self = Self::Reboot;
}

/// See `kernel.page-scanner.page-table-eviction-policy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageTableEvictionPolicy {
    OnRequest,
    Never,
    Always,
}

impl OptionType for PageTableEvictionPolicy {
    const DEFAULT: Self = Self::Always;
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
}

/// See `kernel.root-job.behavior`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootJobBehavior {
    Halt,
    Reboot,
    Bootloader,
    Recovery,
    Shutdown,
}

impl OptionType for RootJobBehavior {
    const DEFAULT: Self = Self::Reboot;
}

/// See `kernel.page-scanner.lru-action`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScannerLruAction {
    None,
    EvictOnly,
    CompressOnly,
    EvictAndCompress,
}

impl OptionType for ScannerLruAction {
    const DEFAULT: Self = Self::None;
}

/// See `kernel.enable-serial-syscalls`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialDebugSyscalls {
    Disabled,
    Enabled,
    OutputOnly,
}

impl OptionType for SerialDebugSyscalls {
    const DEFAULT: Self = Self::Disabled;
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

/// See `test.option.enum`.
#[check_cpp_layout]
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TestEnum {
    Default,
    Value1,
    Value2,
}

impl OptionType for TestEnum {
    const DEFAULT: Self = Self::Default;
}

/// See `test.option.struct`.
#[check_cpp_layout]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TestStruct {
    pub present: bool,
}

impl OptionType for TestStruct {
    const DEFAULT: Self = Self { present: false };
}

impl OptionType for uart::all::Config {
    const DEFAULT: Self = Self::NULL;
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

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
