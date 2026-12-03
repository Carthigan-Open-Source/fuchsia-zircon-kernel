// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The types of architecture-agnostic boot options, in alphabetical order.

use core::fmt;
use core::str::Utf8Error;

use boot_options_macro::check_cpp_layout;

/// A thin wrapper around [`stdbind::Optional`] for which "auto" parses as
/// the empty value, indicating some context-defined default value.
pub type AutoOr<T> = stdbind::Optional<T>;

/// See `kernel.pmm-checker.action` and `kernel.ubsan.action`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckFailAction {
    Oops,
    Panic,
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

/// See `kernel.compression.storage-strategy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStorageStrategy {
    None,
    Slot,
}

/// See `kernel.compression.strategy`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionStrategy {
    None,
    Lz4,
}

/// See `kernel.entropy-test.src`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntropyTestSource {
    HwRng,
    JitterEntropy,
}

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

/// See `kernel.oom.behavior`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OomBehavior {
    Reboot,
    JobKill,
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

/// See `kernel.test.ram.reserve`.
#[check_cpp_layout]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RamReservation {
    pub paddr: stdbind::Optional<u64>,
    pub size: u64,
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

/// See `kernel.enable-serial-syscalls`.
#[check_cpp_layout]
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialDebugSyscalls {
    Disabled,
    Enabled,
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

impl SmallString {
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

impl PartialEq for SmallString {
    fn eq(&self, other: &Self) -> bool {
        self.bytes_until_nul() == other.bytes_until_nul()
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

/// See `test.option.struct`.
#[check_cpp_layout]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TestStruct {
    pub present: bool,
}
