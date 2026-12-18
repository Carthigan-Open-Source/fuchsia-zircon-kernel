// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Overview:
//!
//! A "RAM" crashlog is a data structure meant to hold details about a
//! kernel-level crash across reboots.  It is meant to exist in contiguously
//! mapped RAM storage.  Ideally, it would use on-die static RAM, but it can also
//! use dynamic RAM if there are no other options.  In the case of DRAM, systems
//! need to take care to enable RAM refresh as early as possible in order to
//! avoid degradation and corruption of the crashlog during a reboot.
//!
//! Logically, a crashlog consists of a header and a user supplied payload.  The
//! header contains a small amount of common information meant to be updated
//! periodically in the case of a spontaneous reboot (such as those caused by
//! hardware watchdog timers, brownout detectors, or reboots triggered by higher
//! execution levels).  In the case that a reboot is triggered by the system
//! itself (out-of-memory condition, kernel panic, etc.) the crashlog can also
//! hold some amount of additional user supplied data.
//!
//! In RAM, the crashlog actually holds two copies of the header in order to
//! allow for a transactional update of the log.  During updates of the header,
//! the new header is written and flushed first, and then the magic number is
//! flipped in order to indicate a change in the active header.  In addition,
//! separate CRC32s are stored for the header and payload sections of the
//! crashlog.  This allows the system to detect and be aware of corruption in the
//! payload section of the crashlog, but still deliver some data (along with the
//! knowledge that some of the bits in the payload may have been flipped).
//!
//! CRC integrity checks use CRC32 (ISO 3309).

use core::cmp::min;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::slice;

use crc::Crc;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};
use zx_status::Status;
use zx_types::{zx_instant_boot_t, zx_instant_mono_t};

use crate::arch_rs::ops::clean_cache_range;
use crate::platform_rs::power::ZirconCrashReason;

/// Magic value indicating V0 headers with `hdr[0]` active.
pub const RAM_CRASHLOG_MAGIC_0: u64 = 0x6f8962d66b28504f;
/// Magic value indicating V0 headers with `hdr[1]` active.
pub const RAM_CRASHLOG_MAGIC_1: u64 = !RAM_CRASHLOG_MAGIC_0;
/// Magic value indicating V1 headers with `hdr[0]` active.
pub const RAM_CRASHLOG_MAGIC_2: u64 = 0x4915dfded4f3336c;
/// Magic value indicating V1 headers with `hdr[1]` active.
pub const RAM_CRASHLOG_MAGIC_3: u64 = !RAM_CRASHLOG_MAGIC_2;

/// Precomputed CRC32 (ISO 3309 / HDLC) lookup table stored in `.rodata` to avoid
/// kernel stack allocation.
static CRC32: Crc<u32> = Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

/// Version 0 crashlog header stored in RAM.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RamCrashlogHeaderV0 {
    /// Best estimate of system uptime.
    pub uptime: zx_instant_boot_t,
    /// The system's best guess as to the reason for crash/reboot.
    pub reason: u32,
    /// Length in bytes of the payload section of the crashlog.
    pub payload_len: u32,
    /// A CRC32 of just the payload section of the crashlog.
    pub payload_crc32: u32,
    /// A CRC32 of just this header, excluding `header_crc32`.
    pub header_crc32: u32,
}

zr::static_assert!(size_of::<RamCrashlogHeaderV0>() == 24);
zr::static_assert!(align_of::<RamCrashlogHeaderV0>() == 8);
zr::static_assert!(offset_of!(RamCrashlogHeaderV0, uptime) == 0);
zr::static_assert!(offset_of!(RamCrashlogHeaderV0, reason) == 8);
zr::static_assert!(offset_of!(RamCrashlogHeaderV0, payload_len) == 12);
zr::static_assert!(offset_of!(RamCrashlogHeaderV0, payload_crc32) == 16);
zr::static_assert!(offset_of!(RamCrashlogHeaderV0, header_crc32) == 20);

/// Version 1 crashlog header stored in RAM.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RamCrashlogHeaderV1 {
    /// Uptime: The amount of time elapsed since the system first booted including any time spent
    /// suspended. In other words, this is the last known valid boot time.
    pub uptime: zx_instant_boot_t,
    /// Runtime: The amount of time elapsed since the system first booted _not_ including any time
    /// spent suspended. In other words, this is the last known valid monotonic time.
    pub runtime: zx_instant_mono_t,
    /// The system's best guess as to the reason for crash/reboot.
    pub reason: u32,
    /// Length in bytes of the payload section of the crashlog.
    pub payload_len: u32,
    /// A CRC32 of just the payload section of the crashlog.
    pub payload_crc32: u32,
    /// A CRC32 of just this header, excluding `header_crc32`.
    pub header_crc32: u32,
}

zr::static_assert!(size_of::<RamCrashlogHeaderV1>() == 32);
zr::static_assert!(align_of::<RamCrashlogHeaderV1>() == 8);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, uptime) == 0);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, runtime) == 8);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, reason) == 16);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, payload_len) == 20);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, payload_crc32) == 24);
zr::static_assert!(offset_of!(RamCrashlogHeaderV1, header_crc32) == 28);

/// Version 0 top-level crashlog header stored in RAM.
///
/// Payload comes immediately after the top level header structure.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RamCrashlogV0 {
    /// Magic number validity check.  Also indicates which of the following two
    /// headers is considered active.  A value of `RAM_CRASHLOG_MAGIC_0` indicates
    /// that `hdr[0]` is active, while `RAM_CRASHLOG_MAGIC_1` indicates that
    /// `hdr[1]` is active.
    pub magic: u64,
    /// The two copies of the headers.  Check `magic` to see which (if any) is valid.
    pub hdr: [RamCrashlogHeaderV0; 2],
}

zr::static_assert!(size_of::<RamCrashlogV0>() == 56);
zr::static_assert!(align_of::<RamCrashlogV0>() == 8);
zr::static_assert!(offset_of!(RamCrashlogV0, magic) == 0);
zr::static_assert!(offset_of!(RamCrashlogV0, hdr) == 8);

/// Version 1 top-level crashlog header stored in RAM.
///
/// Payload comes immediately after the top level header structure.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RamCrashlogV1 {
    /// Magic number validity check. This also functions as a version number for the
    /// headers. If magic is equal to:
    /// * `RAM_CRASHLOG_MAGIC_0` - `RAM_CRASHLOG_MAGIC_1`: We are using V0 headers,
    ///   so code should use [`RamCrashlogV0`].
    /// * `RAM_CRASHLOG_MAGIC_2` - `RAM_CRASHLOG_MAGIC_3`: We are using V1 headers
    ///   and either `hdr[0]` or `hdr[1]` are valid respectively.
    pub magic: u64,
    /// The two copies of the v1 headers. Check `magic` to see which (if any) is valid.
    pub hdr: [RamCrashlogHeaderV1; 2],
}

zr::static_assert!(size_of::<RamCrashlogV1>() == 72);
zr::static_assert!(align_of::<RamCrashlogV1>() == 8);
zr::static_assert!(offset_of!(RamCrashlogV1, magic) == 0);
zr::static_assert!(offset_of!(RamCrashlogV1, hdr) == 8);

/// A structure used to provide details about a recovered crashlog.  When a
/// crashlog is recovered successfully, this structure will convey:
/// 1) The crash reason.
/// 2) The uptime estimate.
/// 3) The runtime estimate.
/// 4) An indication of the payload's integrity.
/// 5) A pointer to and length of the memory mapped payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveredRamCrashlog {
    /// Best estimate of system uptime (boot timeline).
    pub uptime: zx_instant_boot_t,
    /// Best estimate of system runtime (monotonic timeline).
    pub runtime: zx_instant_mono_t,
    /// Raw software crash/reboot reason from the recovered header.
    pub reason: u32,
    /// Whether the recovered payload passed length and CRC32 checks.
    pub payload_valid: bool,
    /// Non-owning pointer to the memory-mapped payload, or `None` if empty.
    pub payload: Option<NonNull<u8>>,
    /// Length in bytes of the memory-mapped payload.
    pub payload_len: u32,
}

/// Cleans the data cache covering `bytes` at specific transactional points in a
/// crashlog update sequence so that updates are flushed to RAM before reboot.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Architectural CPU and cache feature initialization has completed before calling this
///   function.
/// - If `!bytes.is_empty()`, the outward range aligned to the architectural data cache line size
///   covering `[bytes.as_ptr(), bytes.as_ptr() + bytes.len())` does not wrap around `usize` and
///   remains a valid mapped kernel address range for the duration of the call.
#[inline]
unsafe fn clean_cache_bytes(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `bytes` is non-empty, and the caller guarantees both that architectural CPU and
    // cache feature initialization has completed and that the outward data-cache-line-aligned
    // range covering `[bytes.as_ptr(), bytes.as_ptr() + bytes.len())` does not wrap around
    // `usize` and remains a valid mapped kernel address range for the duration of the call.
    unsafe {
        clean_cache_range(bytes.as_ptr(), bytes.len());
    }
}

/// Internal trait abstracting common fields across v0 and v1 crashlog headers.
trait CrashlogHeader: IntoBytes + Immutable {
    /// Byte offset of `header_crc32` within the header.
    const HEADER_CRC32_OFFSET: usize;

    /// Returns the uptime stored in the header.
    fn uptime(&self) -> zx_instant_boot_t;

    /// Returns the runtime stored in (or derived from) the header.
    fn runtime(&self) -> zx_instant_mono_t;

    /// Returns the raw software crash reason stored in the header.
    fn reason(&self) -> u32;

    /// Returns the payload length stored in the header.
    fn payload_len(&self) -> u32;

    /// Returns the payload CRC32 stored in the header.
    fn payload_crc32(&self) -> u32;

    /// Returns the header CRC32 stored in the header.
    fn header_crc32(&self) -> u32;
}

impl CrashlogHeader for RamCrashlogHeaderV0 {
    const HEADER_CRC32_OFFSET: usize = offset_of!(Self, header_crc32);

    fn uptime(&self) -> zx_instant_boot_t {
        self.uptime
    }

    fn runtime(&self) -> zx_instant_mono_t {
        self.uptime
    }

    fn reason(&self) -> u32 {
        self.reason
    }

    fn payload_len(&self) -> u32 {
        self.payload_len
    }

    fn payload_crc32(&self) -> u32 {
        self.payload_crc32
    }

    fn header_crc32(&self) -> u32 {
        self.header_crc32
    }
}

impl CrashlogHeader for RamCrashlogHeaderV1 {
    const HEADER_CRC32_OFFSET: usize = offset_of!(Self, header_crc32);

    fn uptime(&self) -> zx_instant_boot_t {
        self.uptime
    }

    fn runtime(&self) -> zx_instant_mono_t {
        self.runtime
    }

    fn reason(&self) -> u32 {
        self.reason
    }

    fn payload_len(&self) -> u32 {
        self.payload_len
    }

    fn payload_crc32(&self) -> u32 {
        self.payload_crc32
    }

    fn header_crc32(&self) -> u32 {
        self.header_crc32
    }
}

fn recover_crashlog<H: CrashlogHeader>(
    hdr: &H,
    payload: &[u8],
    payload_base: NonNull<u8>,
) -> Result<RecoveredRamCrashlog, Status> {
    // Validate the header CRC. If this does not check out, then we cannot recover the log.
    let expected_hdr_crc32 = CRC32.checksum(&hdr.as_bytes()[..H::HEADER_CRC32_OFFSET]);
    if expected_hdr_crc32 != hdr.header_crc32() {
        return Err(Status::IO_DATA_INTEGRITY);
    }

    // Figure out the runtime. If `H` is `RamCrashlogHeaderV0`, then it does not contain a
    // runtime field, so we just set runtime to uptime. This is valid because the monotonic and
    // boot timelines will not diverge in a system using v0 headers.
    let runtime = hdr.runtime();

    // Validate the payload CRC32. We do not return an error if the CRC fails to match, we just
    // make a note that the payload is not valid.
    let payload_length = min(payload.len(), hdr.payload_len() as usize);
    let payload_ptr = if payload_length > 0 { Some(payload_base) } else { None };
    let expected_payload_crc32 = CRC32.checksum(&payload[..payload_length]);
    let payload_valid = (payload_length == hdr.payload_len() as usize)
        && (expected_payload_crc32 == hdr.payload_crc32());

    Ok(RecoveredRamCrashlog {
        uptime: hdr.uptime(),
        runtime,
        reason: hdr.reason(),
        payload_valid,
        payload: payload_ptr,
        payload_len: payload_length as u32,
    })
}

/// Stash as much crashlog as we can at the location pointed to by `buf`.  The
/// number of bytes stored will never exceed `buf_len`.  This operation will
/// overwrite any existing crashlog located at `buf`.
///
/// A successfully stashed crashlog will hold the user supplied uptime and
/// software reboot reason, in addition to any extra user supplied log.  This
/// allows users to periodically stash an uptime and "unknown" reboot reason in
/// the event that the system is spontaneously rebooted by hardware (typically
/// because of a watchdog timer), in addition to recording a more complete
/// crashlog in the case of a software induced crash (typically due to either
/// kernel panic, or a system-wide OOM condition).
///
/// User supplied payload data may exist entirely outside of the user supplied
/// buffer (in which case it will be copied into the proper position during the
/// stow operation), or it may have been pre-rendered into the buffer by the user
/// before calling stow.  In the latter case, the payload pointer supplied must
/// be equal to `buf + size_of::<RamCrashlogV1>()`.  Any other value supplied for
/// `payload` which exists in the buffer region will be rejected as invalid.
///
/// Params:
/// - `buf`         : A pointer to the location to actually stow the log.
/// - `buf_len`     : The max number of bytes which may be stored at `buf`.
/// - `payload`     : The optional pointer to the payload to be stored.  May be `None`.
/// - `payload_len` : The length of the payload buffer.  Must be 0 if `payload` is `None`.
/// - `sw_reason`   : The reason that the system crashed, according to software.
/// - `uptime`      : Our best guess as to the uptime (boot) of the system before reboot/crash.
/// - `runtime`     : Our best guess as to the runtime (monotonic) of the system before
///   reboot/crash.
///
/// Return Values:
/// - `Err(Status::INVALID_ARGS)` : Something is wrong with `buf`, `payload`, `payload_len`,
///   or `sw_reason`.
/// - `Err(Status::BUFFER_TOO_SMALL)` : `buf_len` is too small to hold a crashlog, even if the
///   payload is 0 bytes long.
/// - `Ok(())` : Log was successfully stowed.
///
/// # Safety
///
/// Access to the crashlog buffer is not internally synchronized; the caller must ensure no
/// concurrent reads or writes to `buf` occur for the duration of this call.
///
/// `buf` and `payload` are not accessed, and cache cleaning is not performed, if argument
/// validation fails (i.e., if `buf` is `None`, `payload` is `None` while `payload_len != 0`,
/// `payload` lies in `[ptr, ptr + buf_len)` at an offset other than `size_of::<RamCrashlogV1>()`,
/// `buf_len < size_of::<RamCrashlogV1>()`, or `sw_reason == ZirconCrashReason::Invalid`).
///
/// Otherwise (when `buf` is `Some(ptr)`, `buf_len >= size_of::<RamCrashlogV1>()`,
/// `payload.is_some() || payload_len == 0`, `payload` does not lie in `[ptr, ptr + buf_len)` at an
/// offset other than `size_of::<RamCrashlogV1>()`, and
/// `sw_reason != ZirconCrashReason::Invalid`), the caller must ensure that:
///
/// - Architectural CPU and cache feature initialization has completed before calling this
///   function.
/// - `ptr` is aligned to `align_of::<RamCrashlogV1>()` (8 bytes).
/// - `buf_len` does not exceed `isize::MAX as usize`, and the outward range aligned to the
///   architectural data cache line size covering `[ptr, ptr + buf_len)` does not wrap around
///   `usize` and remains a valid mapped kernel address range for the duration of this call.
/// - `[ptr, ptr + buf_len)` lies within a single allocated object, is valid for reads and writes
///   of `buf_len` initialized bytes for the duration of this call, and is unaliased (except by
///   `payload` when pre-rendered at `ptr + size_of::<RamCrashlogV1>()`).
/// - If `payload` is `Some(p)` outside `[ptr, ptr + buf_len)` and
///   `effective_len = min(payload_len as usize, buf_len - size_of::<RamCrashlogV1>())` satisfies
///   `effective_len > 0`, then `effective_len` does not exceed `isize::MAX as usize`, and
///   `[p, p + effective_len)` lies within a single allocated object without address-space
///   wraparound, is valid for reads of `effective_len` initialized bytes, is disjoint from
///   `[ptr, ptr + buf_len)`, and remains unmodified for the duration of this call.
pub unsafe fn ram_crashlog_stow(
    buf: Option<NonNull<u8>>,
    buf_len: usize,
    payload: Option<NonNull<u8>>,
    mut payload_len: u32,
    sw_reason: ZirconCrashReason,
    uptime: zx_instant_boot_t,
    runtime: zx_instant_mono_t,
) -> Result<(), Status> {
    // The user needs to provide a valid buffer to stow the log, but they do not
    // have to provide a payload.  That said, they may not provide a null payload
    // pointer and a non-zero payload length.
    let Some(buf) = buf else {
        return Err(Status::INVALID_ARGS);
    };
    if payload.is_none() && payload_len != 0 {
        return Err(Status::INVALID_ARGS);
    }

    // Is the payload pointer located within the crashlog buffer?  If so, it
    // *must* be located immediately after the header, or we will consider it to
    // be an error.
    let buf_addr = buf.addr().get();
    let payload_addr = payload.map_or(0, |p| p.addr().get());
    let payload_offset = payload_addr.wrapping_sub(buf_addr);
    let payload_located_in_buffer = payload_addr >= buf_addr && payload_offset < buf_len;
    if payload_located_in_buffer && payload_offset != size_of::<RamCrashlogV1>() {
        return Err(Status::INVALID_ARGS);
    }

    // We cannot stow a crashlog if the buffer provided to us is too small.  It
    // has to be large enough to hold the common payload structure, at a minimum.
    if buf_len < size_of::<RamCrashlogV1>() {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    // Check the reboot reason to make sure it is valid.  Invalid reasons must be rejected.
    match sw_reason {
        ZirconCrashReason::Unknown
        | ZirconCrashReason::NoCrash
        | ZirconCrashReason::Oom
        | ZirconCrashReason::Panic
        | ZirconCrashReason::SoftwareWatchdog
        | ZirconCrashReason::UserspaceRootJobTermination => {}
        ZirconCrashReason::Invalid => return Err(Status::INVALID_ARGS),
    }

    // Figure out how much space we have for payload.  It is not an error for the
    // user to attempt to store more payload than we have room for, but we have to
    // truncate the payload in this situation.
    let max_payload = buf_len - size_of::<RamCrashlogV1>();
    if (payload_len as usize) > max_payload {
        payload_len = max_payload as u32;
    }

    // Great!  Time to get to work.  Start by figuring out which instance of the
    // header we should eventually occupy.
    // SAFETY: `buf` is non-null and `buf_len >= size_of::<RamCrashlogV1>()`, so the caller
    // guarantees `buf` is 8-byte aligned and points to a single allocated object of `buf_len`
    // initialized bytes (`<= isize::MAX`), valid for exclusive reads and writes for the duration
    // of this call (any in-place pre-rendered payload is accessed only through `tgt_payload`).
    let buf_slice = unsafe { slice::from_raw_parts_mut(buf.as_ptr(), buf_len) };
    let (log, tgt_payload) = RamCrashlogV1::mut_from_prefix(buf_slice)
        .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV1>() bytes");

    let (next_magic, hdr) = if log.magic == RAM_CRASHLOG_MAGIC_2 {
        (RAM_CRASHLOG_MAGIC_3, &mut log.hdr[1])
    } else {
        (RAM_CRASHLOG_MAGIC_2, &mut log.hdr[0])
    };

    let external_payload: Option<&[u8]> = if let Some(payload_ptr) = payload
        && payload_len > 0
        && !payload_located_in_buffer
    {
        // SAFETY: `payload` is `Some(payload_ptr)`, `payload_len > 0`, and
        // `!payload_located_in_buffer`, so the caller guarantees `payload_ptr` is non-null and
        // points to a single allocated object of at least `payload_len` initialized bytes
        // (`<= isize::MAX`), disjoint from `buf` and unmodified for the duration of this call.
        Some(unsafe {
            slice::from_raw_parts(payload_ptr.as_ptr().cast_const(), payload_len as usize)
        })
    } else {
        None
    };

    // Now fill out the header we chose to overwrite, computing the payload
    // CRC in the process.
    hdr.uptime = uptime;
    hdr.runtime = runtime;
    hdr.reason = sw_reason as u32;
    hdr.payload_len = payload_len;
    hdr.payload_crc32 =
        CRC32.checksum(external_payload.unwrap_or_else(|| &tgt_payload[..payload_len as usize]));

    // Compute the header CRC, then make sure it has been flushed all of the way
    // to RAM.
    hdr.header_crc32 =
        CRC32.checksum(&hdr.as_bytes()[..offset_of!(RamCrashlogHeaderV1, header_crc32)]);
    // SAFETY: All argument validation passed, so the caller guarantees architectural CPU and
    // cache feature initialization has completed and the outward data-cache-line-aligned range
    // covering `[buf, buf + buf_len)` does not wrap around `usize` and remains a valid mapped
    // kernel address range for the duration of this call. `hdr.as_bytes()` is a subslice of
    // `buf_slice`, so its outward data-cache-line-aligned range is contained within that range.
    unsafe {
        clean_cache_bytes(hdr.as_bytes());
    }

    // If we have a payload, and it has not already been directly rendered into
    // the crashlog buffer by the caller, copy the payload into place.  Then make
    // sure that it has been written all of the way out to physical RAM.  The old
    // header is active at this point.  If we had a non-empty payload previously
    // to this, we are almost certainly going to fail to recover the payload if we
    // were to spontaneously reboot right at this instant.  That said, we will
    // still attempt to recover whatever the old header said was there, so
    // hopefully we will end up getting something out of this.
    if payload_len > 0 {
        let payload_len = payload_len as usize;
        if let Some(ext) = external_payload {
            tgt_payload[..payload_len].copy_from_slice(ext);
        }
        // SAFETY: `&tgt_payload[..payload_len]` is a subslice of `buf_slice`, so by the caller's
        // `# Safety` contract architectural CPU/cache feature initialization has completed and the
        // outward data-cache-line-aligned range covering this subslice does not wrap around
        // `usize` and remains a valid mapped kernel address range for the duration of this call.
        unsafe {
            clean_cache_bytes(&tgt_payload[..payload_len]);
        }
    }

    // Finally, toggle the magic number value in order to activate our new header.
    log.magic = next_magic;
    // SAFETY: `log.magic.as_bytes()` is a subslice of `buf_slice`, so by the caller's `# Safety`
    // contract architectural CPU/cache feature initialization has completed and the outward
    // data-cache-line-aligned range covering this subslice does not wrap around `usize` and
    // remains a valid mapped kernel address range for the duration of this call.
    unsafe {
        clean_cache_bytes(log.magic.as_bytes());
    }

    Ok(())
}

/// Attempt to recover the crashlog located at `buf`, returning details about the
/// recovered log in a [`RecoveredRamCrashlog`] structure.  Provided that valid
/// arguments are supplied, crashlog recovery will only ever completely fail
/// because of either a bad internal magic number or a corrupt header.  Payloads
/// with invalid lengths or invalid CRC will not result in the call to recover
/// failing.  Instead as much of the payload as possible will be supplied to the
/// user, and the `payload_valid` flag in the [`RecoveredRamCrashlog`] will be
/// set to `false` to indicate that the bits cannot be completely trusted.
///
/// Params:
/// - `buf`     : A pointer to the location to recover the log from.
/// - `buf_len` : The max number of bytes which may be read from `buf`.
///
/// Return Values:
/// - `Err(Status::INVALID_ARGS)` : `buf` is `None`.
/// - `Err(Status::BUFFER_TOO_SMALL)` : `buf_len` is too small to hold a crashlog, even if the
///   payload is 0 bytes long.
/// - `Err(Status::IO_DATA_INTEGRITY)` : The log failed fundamental validity checks and cannot be
///   recovered.
/// - `Ok(RecoveredRamCrashlog)` : Log was successfully recovered.
///
/// # Safety
///
/// If `buf` is `Some(ptr)` and `buf_len >= size_of::<RamCrashlogV0>()`:
/// - `ptr` must be aligned to `align_of::<RamCrashlogV1>()` (8 bytes).
/// - `buf_len` must not exceed `isize::MAX as usize`, and `[ptr, ptr + buf_len)` must not wrap
///   around the address space.
/// - `[ptr, ptr + buf_len)` must lie within a single allocated object / mapped kernel address
///   range, valid for reads of `buf_len` initialized bytes, and unmodified for the duration of
///   this call.
///
/// # Safety-usable invariant
///
/// On `Ok(log)`:
/// - If `log.payload_len == 0`, `log.payload` is `None`.
/// - If `log.payload` is `Some(payload_ptr)`, then `log.payload_len > 0`, `payload_ptr` is
///   derived from `buf` at offset `size_of::<RamCrashlogV0>()` (v0) or
///   `size_of::<RamCrashlogV1>()` (v1), and `[payload_ptr, payload_ptr + log.payload_len)` lies
///   strictly within `[buf, buf + buf_len)` (with `log.payload_len as usize <= isize::MAX`).
pub unsafe fn ram_crashlog_recover(
    buf: Option<NonNull<u8>>,
    buf_len: usize,
) -> Result<RecoveredRamCrashlog, Status> {
    // We cannot recover a crashlog if there is no place to get the crashlog from.
    let Some(buf) = buf else {
        return Err(Status::INVALID_ARGS);
    };

    // We cannot recover a crashlog if the buffer in which the crashlog is supposed to exist is too
    // small. Note that we may pass this check and still have a buffer that's too small if we are
    // recovering a v1 crashlog, so we have another check for that below.
    if buf_len < size_of::<RamCrashlogV0>() {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    // SAFETY: `buf` is non-null and `buf_len >= size_of::<RamCrashlogV0>()`, so the caller
    // guarantees `buf` is 8-byte aligned and points to a single allocated object of `buf_len`
    // initialized bytes (`<= isize::MAX`) that is unmodified for the duration of this call.
    let buf_slice = unsafe { slice::from_raw_parts(buf.as_ptr().cast_const(), buf_len) };

    // Check the magic number at the start of the buffer to figure out which header version we
    // should use.
    let (&magic, _) = u64::ref_from_prefix(buf_slice)
        .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV0>() bytes");
    match magic {
        RAM_CRASHLOG_MAGIC_0 => {
            let (log, payload) = RamCrashlogV0::ref_from_prefix(buf_slice)
                .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV0>() bytes");
            // SAFETY: `buf_len >= size_of::<RamCrashlogV0>()`, so advancing by
            // `size_of::<RamCrashlogV0>()` stays within (or one-past-the-end of) the single
            // allocated object without address-space wraparound.
            let payload_base = unsafe { buf.add(size_of::<RamCrashlogV0>()) };
            recover_crashlog(&log.hdr[0], payload, payload_base)
        }
        RAM_CRASHLOG_MAGIC_1 => {
            let (log, payload) = RamCrashlogV0::ref_from_prefix(buf_slice)
                .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV0>() bytes");
            // SAFETY: `buf_len >= size_of::<RamCrashlogV0>()`, so advancing by
            // `size_of::<RamCrashlogV0>()` stays within (or one-past-the-end of) the single
            // allocated object without address-space wraparound.
            let payload_base = unsafe { buf.add(size_of::<RamCrashlogV0>()) };
            recover_crashlog(&log.hdr[1], payload, payload_base)
        }
        RAM_CRASHLOG_MAGIC_2 => {
            if buf_len < size_of::<RamCrashlogV1>() {
                return Err(Status::BUFFER_TOO_SMALL);
            }
            let (log, payload) = RamCrashlogV1::ref_from_prefix(buf_slice)
                .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV1>() bytes");
            // SAFETY: `buf_len >= size_of::<RamCrashlogV1>()`, so advancing by
            // `size_of::<RamCrashlogV1>()` stays within (or one-past-the-end of) the single
            // allocated object without address-space wraparound.
            let payload_base = unsafe { buf.add(size_of::<RamCrashlogV1>()) };
            recover_crashlog(&log.hdr[0], payload, payload_base)
        }
        RAM_CRASHLOG_MAGIC_3 => {
            if buf_len < size_of::<RamCrashlogV1>() {
                return Err(Status::BUFFER_TOO_SMALL);
            }
            let (log, payload) = RamCrashlogV1::ref_from_prefix(buf_slice)
                .expect("buf is 8-byte aligned and at least size_of::<RamCrashlogV1>() bytes");
            // SAFETY: `buf_len >= size_of::<RamCrashlogV1>()`, so advancing by
            // `size_of::<RamCrashlogV1>()` stays within (or one-past-the-end of) the single
            // allocated object without address-space wraparound.
            let payload_base = unsafe { buf.add(size_of::<RamCrashlogV1>()) };
            recover_crashlog(&log.hdr[1], payload, payload_base)
        }
        _ => Err(Status::IO_DATA_INTEGRITY),
    }
}

/// RAM crashlog unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "ram_crashlog")]
mod tests {
    use kalloc::Box;
    use kalloc::prelude::*;
    use unittest::{
        assert_err, assert_ok, expect_eq, expect_err, expect_false, expect_ok, expect_true,
        unwrap_ok, unwrap_some,
    };

    /// Size of the heap-allocated target buffer used for serializing the crashlog during testing.
    const CRASHLOG_BUFFER_SIZE: usize = 256;
    /// Maximum payload length for a V1 crashlog in the test buffer.
    const TEST_PAYLOAD_MAX: u32 = (CRASHLOG_BUFFER_SIZE - size_of::<RamCrashlogV1>()) as u32;
    /// Fill byte used for payload test patterns.
    const TEST_PAYLOAD_FILL: u8 = 0xA5;

    zr::static_assert!(CRASHLOG_BUFFER_SIZE.is_multiple_of(size_of::<u64>()));
    zr::static_assert!(
        CRASHLOG_BUFFER_SIZE > size_of::<RamCrashlogV1>(),
        "Test buffer must be able to hold _some_ payload"
    );
    zr::static_assert!(
        TEST_PAYLOAD_MAX >= 2,
        "Test buffer must be able to hold a payload of at least 2 bytes"
    );

    /// Long payload string used to exercise truncation and in-place stowing.
    const LONG_PAYLOAD: &[u8] = "\
Four score and seven years ago our fathers brought forth on this continent, a new nation, \
conceived in Liberty, and dedicated to the proposition that all men are created equal.  Now \
we are engaged in a great civil war, testing whether that nation, or any nation so conceived \
and so dedicated, can long endure. We are met on a great battle-field of that war. We have \
come to dedicate a portion of that field, as a final resting place for those who here gave \
their lives that that nation might live. It is altogether fitting and proper that we should \
do this.  But, in a larger sense, we can not dedicate\u{2014}we can not consecrate\u{2014}we can \
not hallow\u{2014}this ground. The brave men, living and dead, who struggled here, have \
consecrated it, far above our poor power to add or detract. The world will little note, nor long \
remember what we say here, but it can never forget what they did here. It is for us the living, \
rather, to be dedicated here to the unfinished work which they who fought here have thus far \
so nobly advanced. It is rather for us to be here dedicated to the great task remaining \
before us\u{2014}that from these honored dead we take increased devotion to that cause for which \
they gave the last full measure of devotion\u{2014}that we here highly resolve that these dead \
shall not have died in vain\u{2014}that this nation, under God, shall have a new birth of \
freedom\u{2014}and that government of the people, by the people, for the people, shall not perish \
from the earth."
        .as_bytes();
    /// Byte length of [`LONG_PAYLOAD`].
    const LONG_PAYLOAD_LEN: u32 = LONG_PAYLOAD.len() as u32;

    zr::static_assert!(
        LONG_PAYLOAD_LEN > TEST_PAYLOAD_MAX,
        "Long payload must be longer than the max test payload"
    );

    /// A constant test vector we use in several tests.  This "crashlog" image
    /// contains two valid headers, and indicates `hdr[0]` as being the active header.
    /// Starting from this template, many types of tests can be constructed.
    const TEST_LOG: RamCrashlogV1 = RamCrashlogV1 {
        magic: RAM_CRASHLOG_MAGIC_2,
        hdr: [
            RamCrashlogHeaderV1 {
                uptime: 0xabcde,
                runtime: 0xf0123,
                reason: ZirconCrashReason::Panic as u32,
                payload_len: TEST_PAYLOAD_MAX,
                payload_crc32: 0xc33770b4, // CRC for a payload of all 0xA5s
                header_crc32: 0x7de0b2e8,
            },
            RamCrashlogHeaderV1 {
                uptime: 0x12345,
                runtime: 0x67890,
                reason: ZirconCrashReason::Unknown as u32,
                payload_len: 0,
                payload_crc32: 0x0,
                header_crc32: 0x6d8c436e,
            },
        ],
    };

    /// Allocates an 8-byte-aligned, zeroed crashlog test buffer on the heap.
    fn alloc_test_buffer() -> Option<Box<[u64]>> {
        Box::<[u64]>::try_new_zeroed_init_slice(CRASHLOG_BUFFER_SIZE / size_of::<u64>()).ok()
    }

    /// Verifies that stowing rejects a null buffer or a null payload with non-zero length.
    #[test]
    fn valid_buffer_required() {
        let mut storage = unwrap_some!(alloc_test_buffer());
        let buf = storage.as_mut_bytes();

        // SAFETY: By `ram_crashlog_stow`'s `# Safety` contract, `buf` is `None`, so argument
        // validation fails without accessing memory.
        let res = unsafe { ram_crashlog_stow(None, 0, None, 0, ZirconCrashReason::Unknown, 0, 0) };
        expect_err!(res, Status::INVALID_ARGS);

        // SAFETY: By `ram_crashlog_stow`'s `# Safety` contract, `payload` is `None` while
        // `payload_len != 0`, so argument validation fails without accessing `buf`.
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(buf.as_mut_ptr()),
                buf.len(),
                None,
                25,
                ZirconCrashReason::Unknown,
                0,
                0,
            )
        };
        expect_err!(res, Status::INVALID_ARGS);
    }

    /// Verifies that stowing and recovering reject buffers smaller than a crashlog header.
    #[test]
    fn buffer_too_small() {
        // Attempt to stash a crashlog into a location which cannot possibly fit the
        // internal header and verify that it informs us that our buffer is too small.
        let mut tiny_buf = [0u8; 1];
        // SAFETY: By `ram_crashlog_stow`'s `# Safety` contract,
        // `tiny_buf.len() < size_of::<RamCrashlogV1>()`, so argument validation fails without
        // accessing `tiny_buf`.
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(tiny_buf.as_mut_ptr()),
                tiny_buf.len(),
                None,
                0,
                ZirconCrashReason::Unknown,
                0,
                0,
            )
        };
        expect_err!(res, Status::BUFFER_TOO_SMALL);

        // Likewise, we cannot recover a crashlog from a user supplied buffer which is too small to
        // possibly hold a crashlog.
        // SAFETY: `tiny_buf.len() < size_of::<RamCrashlogV0>()`, so `ram_crashlog_recover` returns
        // `BUFFER_TOO_SMALL` without dereferencing `tiny_buf`.
        let res =
            unsafe { ram_crashlog_recover(NonNull::new(tiny_buf.as_mut_ptr()), tiny_buf.len()) };
        expect_err!(res, Status::BUFFER_TOO_SMALL);
    }

    /// Verifies that stowing accepts only valid software crash reasons.
    #[test]
    fn valid_reason_required() {
        // When stowing a crashlog, require that the crash reason given is a valid one
        // (even if the reason is unknown).
        struct Reason {
            reason: ZirconCrashReason,
            is_valid: bool,
        }

        const REASONS: &[Reason] = &[
            Reason { reason: ZirconCrashReason::Unknown, is_valid: true },
            Reason { reason: ZirconCrashReason::NoCrash, is_valid: true },
            Reason { reason: ZirconCrashReason::Oom, is_valid: true },
            Reason { reason: ZirconCrashReason::Panic, is_valid: true },
            Reason { reason: ZirconCrashReason::SoftwareWatchdog, is_valid: true },
            Reason { reason: ZirconCrashReason::UserspaceRootJobTermination, is_valid: true },
            Reason { reason: ZirconCrashReason::Invalid, is_valid: false },
        ];

        let mut storage = unwrap_some!(alloc_test_buffer());
        let buf = storage.as_mut_bytes();

        for r in REASONS {
            // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization
            // has completed. `buf` is an exclusively owned, 8-byte-aligned kernel heap allocation
            // of 256 initialized bytes (`<= isize::MAX`), whose outward data-cache-line-aligned
            // range lies within mapped kernel heap pages and does not wrap around `usize`.
            let res = unsafe {
                ram_crashlog_stow(
                    NonNull::new(buf.as_mut_ptr()),
                    buf.len(),
                    None,
                    0,
                    r.reason,
                    0,
                    0,
                )
            };
            if r.is_valid {
                expect_ok!(res);
            } else {
                expect_err!(res, Status::INVALID_ARGS);
            }
        }

        // Arbitrary invalid discriminants cannot be represented as `ZirconCrashReason`.
        expect_true!(ZirconCrashReason::try_from(0xbaadf00d).is_err());
    }

    /// Verifies header CRC, payload CRC, payload length, and magic number integrity checks.
    #[test]
    fn integrity_checks() {
        // Start by using our test header template to simulate a crashlog stowed in
        // RAM, and make sure that it passes the default integrity checks.
        let mut storage = unwrap_some!(alloc_test_buffer());
        let buf = storage.as_mut_bytes();
        buf.fill(TEST_PAYLOAD_FILL);
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            *log = TEST_LOG;
        }
        let payload_addr = buf.as_ptr().addr() + size_of::<RamCrashlogV1>();

        // Recover the log, and make sure that the recovered data matches what we
        // expect.  Right now, the magic number indicates that the active header is
        // `hdr[0]`.
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG.hdr[0].uptime, rlog.uptime);
        expect_eq!(TEST_LOG.hdr[0].runtime, rlog.runtime);
        expect_eq!(TEST_LOG.hdr[0].reason, rlog.reason);
        expect_eq!(TEST_LOG.hdr[0].payload_len, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        expect_eq!(payload_addr, unwrap_some!(rlog.payload).addr().get());

        // Corrupt the payload and verify that the log is still recoverable, but that
        // it clearly indicates that the payload portion of the log may have been
        // damaged.
        buf[size_of::<RamCrashlogV1>()] = !buf[size_of::<RamCrashlogV1>()];
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG.hdr[0].uptime, rlog.uptime);
        expect_eq!(TEST_LOG.hdr[0].runtime, rlog.runtime);
        expect_eq!(TEST_LOG.hdr[0].reason, rlog.reason);
        expect_eq!(TEST_LOG.hdr[0].payload_len, rlog.payload_len);
        expect_false!(rlog.payload_valid);
        expect_eq!(payload_addr, unwrap_some!(rlog.payload).addr().get());

        // Fix the damage we just did to the payload, then update the payload length
        // in `hdr[0]` to be impossibly long (longer than the buffer we provide,
        // once the fixed overhead is accounted for).  Make sure to update the header
        // CRC.  Finally, attempt to recover the log.  Again, this should succeed, but
        // indicate that the payload may be damaged.  Additionally, it should report a
        // length which is equal to the space we have remaining in the crashlog buffer
        // after the log headers.
        buf[size_of::<RamCrashlogV1>()] = TEST_PAYLOAD_FILL;
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            log.hdr[0].payload_len = CRASHLOG_BUFFER_SIZE as u32;
            log.hdr[0].header_crc32 = CRC32
                .checksum(&log.hdr[0].as_bytes()[..offset_of!(RamCrashlogHeaderV1, header_crc32)]);
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG.hdr[0].uptime, rlog.uptime);
        expect_eq!(TEST_LOG.hdr[0].runtime, rlog.runtime);
        expect_eq!(TEST_LOG.hdr[0].reason, rlog.reason);
        expect_eq!(TEST_PAYLOAD_MAX, rlog.payload_len);
        expect_false!(rlog.payload_valid);
        expect_eq!(payload_addr, unwrap_some!(rlog.payload).addr().get());

        // Corrupt the header by restoring the old payload length, but not updating
        // the header CRC, then attempt to recover the log.  This should simply fail.
        // We cannot currently recover the log if the active header is damaged.
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            log.hdr[0].payload_len = TEST_LOG.hdr[0].payload_len;
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let res = unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) };
        expect_err!(res, Status::IO_DATA_INTEGRITY);

        // Flip the magic number to indicate that the other header is active, and
        // re-verify.  This should succeed, even though we have corrupted `hdr[0]`.
        // This header should indicate a valid but zero-length payload.
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            log.magic = RAM_CRASHLOG_MAGIC_3;
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG.hdr[1].uptime, rlog.uptime);
        expect_eq!(TEST_LOG.hdr[1].runtime, rlog.runtime);
        expect_eq!(TEST_LOG.hdr[1].reason, rlog.reason);
        expect_eq!(TEST_LOG.hdr[1].payload_len, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        expect_true!(rlog.payload.is_none());

        // Corrupt the contents of `hdr[1]` and make sure that it fails to recover.
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            log.hdr[1].payload_len = 1;
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let res = unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) };
        expect_err!(res, Status::IO_DATA_INTEGRITY);

        // Finally, fix all of the headers by going back to the template image, but
        // corrupt the magic number so that we don't know which header (if any) is
        // active.  This should also produce a `IO_DATA_INTEGRITY` error.
        {
            let (log, _) = unwrap_some!(RamCrashlogV1::mut_from_prefix(buf).ok());
            *log = TEST_LOG;
            log.magic = 0x0123456789ABCDEF;
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let res = unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) };
        expect_err!(res, Status::IO_DATA_INTEGRITY);
    }

    /// Verifies stowing empty, partial, truncated, pre-rendered, and misaligned payloads.
    #[test]
    fn stow() {
        // Start with an invalid crashlog state (we just use a buffer full of 0s).
        // Verify that this fails to recover.
        let mut storage = unwrap_some!(alloc_test_buffer());
        let buf = storage.as_mut_bytes();
        buf.fill(0);

        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let res = unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) };
        expect_err!(res, Status::IO_DATA_INTEGRITY);

        // Now stow a new log with no payload and verify that it holds the values we
        // told it to.
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed. `buf` is an exclusively owned, 8-byte-aligned kernel heap allocation of 256
        // initialized bytes (`<= isize::MAX`), whose outward data-cache-line-aligned range lies
        // within mapped kernel heap pages and does not wrap around `usize`.
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(buf.as_mut_ptr()),
                buf.len(),
                None,
                0,
                ZirconCrashReason::Unknown,
                4599,
                4234,
            )
        };
        assert_ok!(res);

        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(4599, rlog.uptime);
        expect_eq!(4234, rlog.runtime);
        expect_eq!(ZirconCrashReason::Unknown as u32, rlog.reason);
        expect_eq!(0, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        expect_true!(rlog.payload.is_none());

        // While we do not specify which header the implementation will use when
        // replacing an invalid log with a valid log, we _do_ specify that the log
        // headers should be double buffered.  Now that the implementation has chosen
        // a header, we expect the choice of header to toggle each time we stow a new
        // log.
        let read_magic = |b: &[u8]| -> u64 {
            let (log, _) = RamCrashlogV1::ref_from_prefix(b).expect("aligned 256-byte buffer");
            log.magic
        };
        let mut expected_magic = if read_magic(buf) == RAM_CRASHLOG_MAGIC_2 {
            RAM_CRASHLOG_MAGIC_3
        } else {
            RAM_CRASHLOG_MAGIC_2
        };

        // Stow a new crashlog, but this time stash a payload which fits in our space, but
        // does not fill it entirely.
        const TO_STOW: u32 = TEST_PAYLOAD_MAX / 2;
        buf[size_of::<RamCrashlogV1>()..].fill(0);
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed. `buf` is an exclusively owned, 8-byte-aligned kernel heap allocation of 256
        // initialized bytes (`<= isize::MAX`) whose outward data-cache-line-aligned range lies
        // within mapped kernel heap pages without wrapping `usize`, and `LONG_PAYLOAD` is a
        // disjoint slice of at least `TO_STOW` initialized bytes (`<= isize::MAX`).
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(buf.as_mut_ptr()),
                buf.len(),
                Some(NonNull::from_ref(LONG_PAYLOAD).cast::<u8>()),
                TO_STOW,
                ZirconCrashReason::Oom,
                9945,
                8374,
            )
        };
        assert_ok!(res);

        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(9945, rlog.uptime);
        expect_eq!(8374, rlog.runtime);
        expect_eq!(ZirconCrashReason::Oom as u32, rlog.reason);
        expect_eq!(TO_STOW, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        // SAFETY: By `ram_crashlog_recover`'s safety-usable invariant, `rlog.payload` points to
        // `rlog.payload_len` initialized bytes within `buf`, which is not mutated while `recovered`
        // is alive.
        let recovered = unsafe {
            slice::from_raw_parts(
                unwrap_some!(rlog.payload).as_ptr().cast_const(),
                rlog.payload_len as usize,
            )
        };
        expect_true!(recovered == &LONG_PAYLOAD[..rlog.payload_len as usize]);
        // Peek under the hood and validate this implementation detail.
        expect_eq!(expected_magic, read_magic(buf));

        // Attempt to stash a log with a payload which does _not_ fit into our
        // available space.  This should succeed, but the payload (once recovered)
        // should be truncated.
        expected_magic = if read_magic(buf) == RAM_CRASHLOG_MAGIC_2 {
            RAM_CRASHLOG_MAGIC_3
        } else {
            RAM_CRASHLOG_MAGIC_2
        };

        buf[size_of::<RamCrashlogV1>()..].fill(0xFF);
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed. `buf` is an exclusively owned, 8-byte-aligned kernel heap allocation of 256
        // initialized bytes (`<= isize::MAX`) whose outward data-cache-line-aligned range lies
        // within mapped kernel heap pages without wrapping `usize`, and `LONG_PAYLOAD` is a
        // disjoint slice of `LONG_PAYLOAD_LEN` initialized bytes (`<= isize::MAX`).
        let res = unsafe {
            ram_crashlog_stow(
                NonNull::new(buf.as_mut_ptr()),
                buf.len(),
                Some(NonNull::from_ref(LONG_PAYLOAD).cast::<u8>()),
                LONG_PAYLOAD_LEN,
                ZirconCrashReason::Panic,
                314159,
                294996,
            )
        };
        assert_ok!(res);

        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(314159, rlog.uptime);
        expect_eq!(294996, rlog.runtime);
        expect_eq!(ZirconCrashReason::Panic as u32, rlog.reason);
        expect_eq!(TEST_PAYLOAD_MAX, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        // SAFETY: By `ram_crashlog_recover`'s safety-usable invariant, `rlog.payload` points to
        // `rlog.payload_len` initialized bytes within `buf`, which is not mutated while `recovered`
        // is alive.
        let recovered = unsafe {
            slice::from_raw_parts(
                unwrap_some!(rlog.payload).as_ptr().cast_const(),
                rlog.payload_len as usize,
            )
        };
        expect_true!(recovered == &LONG_PAYLOAD[..rlog.payload_len as usize]);
        // Peek under the hood and validate this implementation detail.
        expect_eq!(expected_magic, read_magic(buf));

        // Attempt to stash a log with a payload which has been pre-rendered by the
        // user to the location immediately following the crashlog headers.
        expected_magic = if read_magic(buf) == RAM_CRASHLOG_MAGIC_2 {
            RAM_CRASHLOG_MAGIC_3
        } else {
            RAM_CRASHLOG_MAGIC_2
        };

        let copy_len = min(TEST_PAYLOAD_MAX, LONG_PAYLOAD_LEN) as usize;
        buf[size_of::<RamCrashlogV1>()..].fill(0xFF);
        buf[size_of::<RamCrashlogV1>()..size_of::<RamCrashlogV1>() + copy_len]
            .copy_from_slice(&LONG_PAYLOAD[..copy_len]);

        let buf_ptr = unwrap_some!(NonNull::new(buf.as_mut_ptr()));
        // SAFETY: `size_of::<RamCrashlogV1>() < CRASHLOG_BUFFER_SIZE`, so advancing by
        // `size_of::<RamCrashlogV1>()` stays within the single allocated `buf` object.
        let payload_ptr = unsafe { buf_ptr.add(size_of::<RamCrashlogV1>()) };
        // SAFETY: Kernel unit tests run after architectural CPU/cache feature initialization has
        // completed. `buf_ptr` points to an exclusively owned, 8-byte-aligned kernel heap
        // allocation of `buf.len()` initialized bytes (`<= isize::MAX`) whose outward
        // data-cache-line-aligned range lies within mapped kernel heap pages without wrapping
        // `usize`, and `payload_ptr` is pre-rendered at `buf_ptr + size_of::<RamCrashlogV1>()`.
        let res = unsafe {
            ram_crashlog_stow(
                Some(buf_ptr),
                buf.len(),
                Some(payload_ptr),
                LONG_PAYLOAD_LEN,
                ZirconCrashReason::SoftwareWatchdog,
                877265,
                877100,
            )
        };
        assert_ok!(res);

        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(877265, rlog.uptime);
        expect_eq!(877100, rlog.runtime);
        expect_eq!(ZirconCrashReason::SoftwareWatchdog as u32, rlog.reason);
        expect_eq!(TEST_PAYLOAD_MAX, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        // SAFETY: By `ram_crashlog_recover`'s safety-usable invariant, `rlog.payload` points to
        // `rlog.payload_len` initialized bytes within `buf`, which is not mutated while `recovered`
        // is alive.
        let recovered = unsafe {
            slice::from_raw_parts(
                unwrap_some!(rlog.payload).as_ptr().cast_const(),
                rlog.payload_len as usize,
            )
        };
        expect_true!(recovered == &LONG_PAYLOAD[..rlog.payload_len as usize]);
        // Peek under the hood and validate this implementation detail.
        expect_eq!(expected_magic, read_magic(buf));

        // Attempt to stow the crashlog, indicating that the payload is located at any
        // of the other positions inside of the crashlog buffer.  This should always
        // fail with `Status::INVALID_ARGS`.  When we are finished, the contents of a recovered
        // crashlog buffer should remain unchanged from the last successful attempt to
        // stow it.
        let buf_ptr = unwrap_some!(NonNull::new(buf.as_mut_ptr()));
        for offset in 0..CRASHLOG_BUFFER_SIZE {
            if offset == size_of::<RamCrashlogV1>() {
                continue;
            }
            // SAFETY: `offset < CRASHLOG_BUFFER_SIZE`, so `buf_ptr.add(offset)` stays within the
            // single allocated `buf` object.
            let ptr = unsafe { buf_ptr.add(offset) };
            // SAFETY: By `ram_crashlog_stow`'s `# Safety` contract, `ptr` lies in
            // `[buf_ptr, buf_ptr + buf.len())` at an offset other than
            // `size_of::<RamCrashlogV1>()`, so argument validation fails without accessing `buf`
            // or `ptr`.
            let res = unsafe {
                ram_crashlog_stow(
                    Some(buf_ptr),
                    buf.len(),
                    Some(ptr),
                    LONG_PAYLOAD_LEN,
                    ZirconCrashReason::SoftwareWatchdog,
                    877265,
                    877100,
                )
            };
            assert_err!(res, Status::INVALID_ARGS);
        }
    }

    /// Verifies that v0 RAM crashlogs can still be recovered accurately.
    #[test]
    fn recover_v0() {
        // Ensure that we can still recover a v0 RAM crashlog.
        const V0_PAYLOAD_MAX_LEN: u32 = (CRASHLOG_BUFFER_SIZE - size_of::<RamCrashlogV0>()) as u32;
        const TEST_LOG_V0: RamCrashlogV0 = RamCrashlogV0 {
            magic: RAM_CRASHLOG_MAGIC_0,
            hdr: [
                RamCrashlogHeaderV0 {
                    uptime: 0xabcde,
                    reason: ZirconCrashReason::Panic as u32,
                    payload_len: V0_PAYLOAD_MAX_LEN,
                    payload_crc32: 0xaa0b6321, // CRC for a payload of all 0xA5s
                    header_crc32: 0xd8d492b1,
                },
                RamCrashlogHeaderV0 {
                    uptime: 0x12345,
                    reason: ZirconCrashReason::Unknown as u32,
                    payload_len: 0,
                    payload_crc32: 0x0,
                    header_crc32: 0xe082e1b7,
                },
            ],
        };

        let mut storage = unwrap_some!(alloc_test_buffer());
        let buf = storage.as_mut_bytes();
        buf.fill(TEST_PAYLOAD_FILL);
        {
            let (log, _) = unwrap_some!(RamCrashlogV0::mut_from_prefix(buf).ok());
            *log = TEST_LOG_V0;
        }
        let payload_addr = buf.as_ptr().addr() + size_of::<RamCrashlogV0>();

        // Test the first header.
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG_V0.hdr[0].uptime, rlog.uptime);
        expect_eq!(TEST_LOG_V0.hdr[0].uptime, rlog.runtime);
        expect_eq!(TEST_LOG_V0.hdr[0].reason, rlog.reason);
        expect_eq!(TEST_LOG_V0.hdr[0].payload_len, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        expect_eq!(payload_addr, unwrap_some!(rlog.payload).addr().get());

        // Test the second header.
        {
            let (log, _) = unwrap_some!(RamCrashlogV0::mut_from_prefix(buf).ok());
            log.magic = RAM_CRASHLOG_MAGIC_1;
        }
        // SAFETY: `buf` is 8-byte aligned and valid for reads of 256 initialized bytes.
        let rlog =
            unwrap_ok!(unsafe { ram_crashlog_recover(NonNull::new(buf.as_mut_ptr()), buf.len()) });
        expect_eq!(TEST_LOG_V0.hdr[1].uptime, rlog.uptime);
        expect_eq!(TEST_LOG_V0.hdr[1].uptime, rlog.runtime);
        expect_eq!(TEST_LOG_V0.hdr[1].reason, rlog.reason);
        expect_eq!(TEST_LOG_V0.hdr[1].payload_len, rlog.payload_len);
        expect_true!(rlog.payload_valid);
        expect_true!(rlog.payload.is_none());
    }
}
