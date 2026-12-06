// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Para-virtualized (KVM) clock support for guests.
//!
//! # Concurrent accesses to guest memory
//!
//! The structures written here live in guest memory at guest-chosen addresses. The guest may
//! access them concurrently, host VMO paths (such as `GuestPhysicalAspace::read` and
//! `VmObjectPaged::read`/`write`/`zero_range`) may concurrently access the same underlying
//! physical pages through the physmap via relaxed `AtomicU8`/`AtomicU64` operations, and a guest
//! that does not follow the KVM ABI may point several VCPUs' structures at the same or overlapping
//! memory.
//!
//! To avoid formal Rust data races and mixed-size atomic UB with those concurrent accesses
//! (satisfying `VmObjectPaged::read_write_internal`'s contract that VMO pages are accessed
//! concurrently only atomically or from outside Rust), all writes to guest memory in this module
//! execute through inline `asm!` store helpers (without `nomem`, `readonly`, or `pure`) outside
//! the Rust abstract machine, and neither this module nor concurrent host VMO physmap paths create
//! `&mut` or shared non-`UnsafeCell` references or issue non-atomic Rust accesses to guest memory
//! (host VMO physmap paths use only shared `&[AtomicU8]`/`&[AtomicU64]` over `UnsafeCell`, and
//! `GuestPtr` callers follow `GuestPhysicalAspace::create_guest_ptr`'s concurrency contract). Such
//! races can therefore only corrupt the values the guest (or a racy host reader) observes, never
//! trigger Rust UB.

use core::arch::asm;
use core::arch::x86_64::_rdtsc;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{Ordering, fence};
use zr::static_assert;
use zx_status::Status;
use zx_types::zx_vaddr_t;

use crate::arch_rs::x86::feature::{
    X86_FEATURE_INVAR_TSC, x86_feature_test, x86_hypervisor_has_pv_clock,
};
use crate::arch_rs::x86::pv::{
    KVM_SYSTEM_TIME_STABLE, pv_clock_boot_time, pv_clock_is_stable, pv_clock_system_time,
};
use crate::hypervisor::aspace::{GuestPhysicalAspace, GuestPtr};
use crate::platform_rs::timer::{current_boot_time, current_mono_time, ticks_per_second, zx_sec};

/// Stores the para-virtualized clock for a virtual CPU.
///
/// System time is time since boot time, and boot time is some fixed point in the
/// past.
#[derive(Default)]
pub(in super::super) struct PvClockState {
    is_stable: bool,
    version: u32,
    // Safety invariant: `system_time` is either `None` or `Some(ptr)` where `ptr` was obtained
    // from `self.guest_ptr.as_ptr::<pv_clock_system_time>()` (non-null), so `ptr` satisfies
    // `GuestPtr::as_ptr`'s `# Safety-usable invariant` (`[ptr.addr().get(),
    // ptr.addr().get() + size_of::<pv_clock_system_time>())` lies within a single writable,
    // pinned, non-wrapping guest VMO mapping) for as long as `self.guest_ptr` is not reset or
    // dropped.
    system_time: Option<NonNull<pv_clock_system_time>>,
    guest_ptr: GuestPtr,
}

impl PvClockState {
    /// Creates a `PvClockState` with clock stability initialized from host hypervisor/TSC
    /// capabilities.
    pub(in super::super) fn new() -> Self {
        let is_stable = if x86_hypervisor_has_pv_clock() {
            pv_clock_is_stable()
        } else {
            x86_feature_test(X86_FEATURE_INVAR_TSC)
        };
        Self { is_stable, ..Self::default() }
    }
}

/// This structure contains mapping between TSC and host wall time at some point
/// in time. KVM has a hypercall that asks the VMM to populate this structure and
/// it's actually used, which is rather puzzling considering that PV clock
/// provides an API to get wall time at the time of boot and offset from that time
/// which seem to be enough.
///
/// More detailed description of KVM API is available here:
///  https://www.kernel.org/doc/Documentation/virtual/kvm/hypercalls.txt
#[repr(C, packed)]
struct PvClockOffset {
    sec: u64,
    nsec: u64,
    tsc: u64,
    flags: u32,
    unused: [u32; 9],
}

static_assert!(size_of::<PvClockOffset>() == 64);
static_assert!(align_of::<PvClockOffset>() == 1);

fn calculate_scale_factor(tsc_freq: u64) -> (u32, i8) {
    // Guests convert TSC ticks to nanoseconds using this formula:
    //   ns = #TSCticks * mul * 2^(shift - 32).
    // mul * 2^(shift - 32) is a fractional number used as a scale factor in conversion.
    // It's very similar to how floating point numbers are usually represented in memory.
    const TARGET_FREQ: u64 = 1_000_000_000;

    debug_assert!(tsc_freq != 0);

    // We maintain the following invariant: 2^(exponent - 32) * x/y ~ TARGET_FREQ / tsc_freq,
    let mut exponent: i8 = 32;
    let mut x: u64 = TARGET_FREQ;
    let mut y: u64 = tsc_freq;

    // First make y small enough so that (y << 31) doesn't overflow in the next step. Adjust
    // exponent along the way to maintain invariant.
    while y >= (1u64 << 31) {
        y >>= 1;
        exponent -= 1;
    }

    // We scale x/y multiplying x by 2 until it gets big enough or we run out of bits.
    while x < (y << 31) && (x & (1u64 << 63)) == 0 {
        x <<= 1;
        exponent -= 1;
    }

    // Though it's very unlikely let's also consider a situation when x/y is still too small.
    while x < y {
        y >>= 1;
        exponent += 1;
    }

    // Finally make sure that x/y fits within 32 bits.
    while x >= (y << 32) {
        x >>= 1;
        exponent += 1;
    }

    let shift = exponent;
    let mul = (x / y) as u32;
    (mul, shift)
}

/// Updates guest boot time.
pub(super) fn pv_clock_update_boot_time(
    gpa: &GuestPhysicalAspace,
    guest_paddr: zx_vaddr_t,
) -> Result<(), Status> {
    // Zircon does not maintain a UTC or local time to set a meaningful boot time
    // hence the value is fixed at zero.
    let guest_ptr = gpa.create_guest_ptr(guest_paddr, size_of::<pv_clock_boot_time>())?;
    let boot_time = guest_ptr.as_ptr::<pv_clock_boot_time>();
    if boot_time.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: `boot_time` is non-null, so per `GuestPtr::as_ptr`'s `# Safety-usable invariant`,
    // `guest_ptr` keeps `[boot_time.addr(), boot_time.addr() + size_of::<pv_clock_boot_time>())`
    // mapped writable with pinned backing pages (without wrapping the address space) until
    // `guest_ptr` is dropped. The mapping targets guest VMO memory (not a Rust allocation), and
    // no live `&mut` reference, shared non-`UnsafeCell` reference, or concurrent non-atomic Rust
    // access aliases it (see the module documentation).
    unsafe { guest_zero_bytes(boot_time.cast::<u8>(), size_of::<pv_clock_boot_time>()) };
    Ok(())
}

/// Remembers guest physical address for KVM clock system time structure and enables updates
/// to guest system time.
pub(super) fn pv_clock_reset_clock(
    pv_clock: &mut PvClockState,
    gpa: &GuestPhysicalAspace,
    guest_paddr: zx_vaddr_t,
) -> Result<(), Status> {
    let guest_ptr = gpa.create_guest_ptr(guest_paddr, size_of::<pv_clock_system_time>())?;
    let Some(system_time) = NonNull::new(guest_ptr.as_ptr::<pv_clock_system_time>()) else {
        pv_clock.system_time = None;
        return Err(Status::INVALID_ARGS);
    };
    // SAFETY: `system_time` is non-null, so per `GuestPtr::as_ptr`'s `# Safety-usable invariant`,
    // `guest_ptr` keeps
    // `[system_time.addr().get(), system_time.addr().get() + size_of::<pv_clock_system_time>())`
    // mapped writable with pinned backing pages (without wrapping the address space) until
    // `guest_ptr` is dropped. The mapping targets guest VMO memory (not a Rust allocation), and
    // no live `&mut` reference, shared non-`UnsafeCell` reference, or concurrent non-atomic Rust
    // access aliases it (see the module documentation).
    unsafe {
        guest_zero_bytes(system_time.as_ptr().cast::<u8>(), size_of::<pv_clock_system_time>());
    }
    // Clear any previous `system_time` pointer before replacing `guest_ptr` (which drops the old
    // mapping), then publish the new `system_time`, so the `PvClockState::system_time` invariant
    // holds throughout.
    pv_clock.system_time = None;
    pv_clock.guest_ptr = guest_ptr;
    pv_clock.system_time = Some(system_time);
    Ok(())
}

/// Updates guest system time. If updates disabled does nothing.
pub(in super::super) fn pv_clock_update_system_time(pv_clock: &mut PvClockState) {
    let Some(system_time) = pv_clock.system_time else {
        return;
    };

    let (tsc_mul, tsc_shift) = calculate_scale_factor(ticks_per_second() as u64);

    // See the comment for the `pv_clock_boot_time` structure in arch/x86/src/pv.rs.
    let system_time = system_time.as_ptr().cast::<u8>();
    // The sequentially consistent fences below order the version stores with respect to the stores
    // of the other fields, as in a seqlock writer. Atomicity of the version store towards the
    // guest holds when `version` is 4-byte aligned; see `guest_write_u32`.
    // SAFETY: By `PvClockState::system_time`'s safety invariant (linking to `GuestPtr::as_ptr`'s
    // `# Safety-usable invariant`), `[system_time.addr(), system_time.addr() +
    // size_of::<pv_clock_system_time>())` lies within `pv_clock.guest_ptr`'s mapped, writable,
    // pinned, non-wrapping guest VMO mapping (not a Rust allocation) for the duration of the call,
    // so the 4-byte `version` field at `offset_of!(pv_clock_system_time, version)` is in bounds,
    // and no live `&mut` reference, shared non-`UnsafeCell` reference, or concurrent non-atomic
    // Rust access aliases guest memory (see the module documentation).
    unsafe {
        guest_write_u32::<{ offset_of!(pv_clock_system_time, version) }>(
            system_time,
            pv_clock.version.wrapping_add(1),
        );
    }
    fence(Ordering::SeqCst);
    let now = current_mono_time().0 as u64;
    // SAFETY: `_rdtsc` is always safe to execute in ring 0 on x86_64.
    let tsc = unsafe { _rdtsc() };
    let flags = if pv_clock.is_stable { KVM_SYSTEM_TIME_STABLE } else { 0 };
    // SAFETY: By `PvClockState::system_time`'s safety invariant, every written field of
    // `pv_clock_system_time` (`tsc_mul`: 4 bytes, `tsc_shift`: 1 byte, `system_time`: 8 bytes,
    // `tsc_timestamp`: 8 bytes, `flags`: 1 byte) at its `offset_of!` displacement from
    // `system_time` lies within the mapped, writable, pinned, non-wrapping guest VMO mapping (not
    // a Rust allocation) kept alive by `pv_clock.guest_ptr` for the duration of the call, and no
    // live `&mut` reference, shared non-`UnsafeCell` reference, or concurrent non-atomic Rust
    // access aliases guest memory (see the module documentation).
    unsafe {
        guest_write_u32::<{ offset_of!(pv_clock_system_time, tsc_mul) }>(system_time, tsc_mul);
        guest_write_u8::<{ offset_of!(pv_clock_system_time, tsc_shift) }>(
            system_time,
            tsc_shift as u8,
        );
        guest_write_u64::<{ offset_of!(pv_clock_system_time, system_time) }>(system_time, now);
        guest_write_u64::<{ offset_of!(pv_clock_system_time, tsc_timestamp) }>(system_time, tsc);
        guest_write_u8::<{ offset_of!(pv_clock_system_time, flags) }>(system_time, flags);
    }
    fence(Ordering::SeqCst);
    // SAFETY: As above, by `PvClockState::system_time`'s safety invariant, the 4-byte `version`
    // field at `offset_of!(pv_clock_system_time, version)` from `system_time` lies within
    // `pv_clock.guest_ptr`'s mapped, writable, pinned, non-wrapping guest VMO mapping (not a Rust
    // allocation) for the duration of the call, and no live `&mut` reference, shared
    // non-`UnsafeCell` reference, or concurrent non-atomic Rust access aliases guest memory (see
    // the module documentation).
    unsafe {
        guest_write_u32::<{ offset_of!(pv_clock_system_time, version) }>(
            system_time,
            pv_clock.version.wrapping_add(2),
        );
    }
    pv_clock.version = pv_clock.version.wrapping_add(2);
}

/// Zeroes `len` bytes starting at `ptr` in guest memory via `rep stosb` outside the Rust abstract
/// machine.
///
/// # Safety
///
/// The caller must ensure that for the duration of the call:
///
/// - The `len`-byte range `[ptr.addr(), ptr.addr() + len)` is mapped writable in the kernel
///   address space with pinned backing pages (and does not wrap the address space).
/// - If `ptr` targets a Rust allocation, `ptr` carries write provenance for
///   `[ptr.addr(), ptr.addr() + len)`.
/// - No live `&mut` reference (including `&mut UnsafeCell<_>` or `&mut Atomic*`), no live shared
///   non-`UnsafeCell` reference, and no concurrent non-atomic Rust accesses alias
///   `[ptr.addr(), ptr.addr() + len)`.
#[inline]
unsafe fn guest_zero_bytes(ptr: *mut u8, len: usize) {
    // SAFETY: The caller guarantees `[ptr.addr(), ptr.addr() + len)` is mapped writable and pinned
    // without address wraparound, carries write provenance if targeting a Rust allocation, and has
    // no aliasing live `&mut` or shared non-`UnsafeCell` Rust reference and no concurrent
    // non-atomic Rust accesses. `RFLAGS.DF == 0` holds on entry to inline `asm!` per the x86-64
    // System V ABI and Rust's inline assembly rules. `rep stosb` writes `len` zero bytes (from
    // `al`, zeroed via `eax = 0`) starting at `ptr` at arbitrary alignment (a no-op if `len == 0`)
    // without touching the stack or `EFLAGS`. Omitting `nomem`, `readonly`, and `pure` marks the
    // block as having arbitrary memory side effects outside the Rust abstract machine.
    unsafe {
        asm!(
            "rep stosb",
            inout("rdi") ptr => _,
            inout("rcx") len => _,
            in("eax") 0u32,
            options(nostack, preserves_flags),
        );
    }
}

/// Writes `value` to guest memory at `base + OFFSET` via a single byte `mov` outside the Rust
/// abstract machine.
///
/// # Safety
///
/// The caller must ensure that for the duration of the call:
///
/// - The 1-byte range `[base.addr() + OFFSET, base.addr() + OFFSET + 1)` is mapped writable in the
///   kernel address space with pinned backing pages (and does not wrap the address space).
/// - If `base` targets a Rust allocation, `base` carries write provenance for
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 1)`.
/// - No live `&mut` reference (including `&mut UnsafeCell<_>` or `&mut Atomic*`), no live shared
///   non-`UnsafeCell` reference, and no concurrent non-atomic Rust accesses alias
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 1)`.
#[inline]
unsafe fn guest_write_u8<const OFFSET: usize>(base: *mut u8, value: u8) {
    const { assert!(OFFSET <= i32::MAX as usize) };
    // SAFETY: The caller guarantees `[base.addr() + OFFSET, base.addr() + OFFSET + 1)` is mapped
    // writable and pinned without address wraparound, carries write provenance if targeting a Rust
    // allocation, and has no aliasing live `&mut` or shared non-`UnsafeCell` Rust reference and no
    // concurrent non-atomic Rust accesses. `OFFSET` fits in an x86-64 signed 32-bit displacement
    // (checked at compile time above). `mov byte ptr [base + off], val` writes 1 byte without
    // touching the stack or `EFLAGS`, and omitting `nomem`, `readonly`, and `pure` marks the store
    // as having memory side effects outside the Rust abstract machine.
    unsafe {
        asm!(
            "mov byte ptr [{base} + {off}], {val}",
            base = in(reg) base,
            off = const OFFSET,
            val = in(reg_byte) value,
            options(nostack, preserves_flags),
        );
    }
}

/// Writes `value` to guest memory at `base + OFFSET` (arbitrary alignment) via a single 32-bit
/// `mov` outside the Rust abstract machine.
///
/// On x86-64, a 32-bit `mov` store to a naturally 4-byte aligned address in write-back memory is
/// guaranteed single-copy atomic (Intel SDM Vol. 3A 9.1.1 / AMD APM Vol. 2 7.3.1). When
/// `base + OFFSET` is unaligned, the instruction performs an unaligned 32-bit store without
/// trapping at CPL 0 and without atomicity guarantees towards the guest.
///
/// # Safety
///
/// The caller must ensure that for the duration of the call:
///
/// - The 4-byte range `[base.addr() + OFFSET, base.addr() + OFFSET + 4)` is mapped writable in the
///   kernel address space with pinned backing pages (and does not wrap the address space).
/// - If `base` targets a Rust allocation, `base` carries write provenance for
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 4)`.
/// - No live `&mut` reference (including `&mut UnsafeCell<_>` or `&mut Atomic*`), no live shared
///   non-`UnsafeCell` reference, and no concurrent non-atomic Rust accesses alias
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 4)`.
#[inline]
unsafe fn guest_write_u32<const OFFSET: usize>(base: *mut u8, value: u32) {
    const { assert!(OFFSET <= i32::MAX as usize) };
    // SAFETY: The caller guarantees `[base.addr() + OFFSET, base.addr() + OFFSET + 4)` is mapped
    // writable and pinned without address wraparound, carries write provenance if targeting a Rust
    // allocation, and has no aliasing live `&mut` or shared non-`UnsafeCell` Rust reference and no
    // concurrent non-atomic Rust accesses. `OFFSET` fits in an x86-64 signed 32-bit displacement
    // (checked at compile time above). `mov dword ptr [base + off], val` writes 4 bytes at
    // arbitrary alignment at CPL 0 without touching the stack or `EFLAGS`, and omitting `nomem`,
    // `readonly`, and `pure` marks the store as having memory side effects outside the Rust
    // abstract machine.
    unsafe {
        asm!(
            "mov dword ptr [{base} + {off}], {val:e}",
            base = in(reg) base,
            off = const OFFSET,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// Writes `value` to guest memory at `base + OFFSET` (arbitrary alignment) via a single 64-bit
/// `mov` outside the Rust abstract machine.
///
/// # Safety
///
/// The caller must ensure that for the duration of the call:
///
/// - The 8-byte range `[base.addr() + OFFSET, base.addr() + OFFSET + 8)` is mapped writable in the
///   kernel address space with pinned backing pages (and does not wrap the address space).
/// - If `base` targets a Rust allocation, `base` carries write provenance for
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 8)`.
/// - No live `&mut` reference (including `&mut UnsafeCell<_>` or `&mut Atomic*`), no live shared
///   non-`UnsafeCell` reference, and no concurrent non-atomic Rust accesses alias
///   `[base.addr() + OFFSET, base.addr() + OFFSET + 8)`.
#[inline]
unsafe fn guest_write_u64<const OFFSET: usize>(base: *mut u8, value: u64) {
    const { assert!(OFFSET <= i32::MAX as usize) };
    // SAFETY: The caller guarantees `[base.addr() + OFFSET, base.addr() + OFFSET + 8)` is mapped
    // writable and pinned without address wraparound, carries write provenance if targeting a Rust
    // allocation, and has no aliasing live `&mut` or shared non-`UnsafeCell` Rust reference and no
    // concurrent non-atomic Rust accesses. `OFFSET` fits in an x86-64 signed 32-bit displacement
    // (checked at compile time above). `mov qword ptr [base + off], val` writes 8 bytes at
    // arbitrary alignment at CPL 0 without touching the stack or `EFLAGS`, and omitting `nomem`,
    // `readonly`, and `pure` marks the store as having memory side effects outside the Rust
    // abstract machine.
    unsafe {
        asm!(
            "mov qword ptr [{base} + {off}], {val}",
            base = in(reg) base,
            off = const OFFSET,
            val = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// Disables updates to guest system time.
pub(super) fn pv_clock_stop_clock(pv_clock: &mut PvClockState) {
    // Clear `system_time` before resetting `guest_ptr` to preserve its safety invariant.
    pv_clock.system_time = None;
    pv_clock.guest_ptr.reset();
}

/// Populates mapping between TSC and wall time per guest request. `guest_paddr` contains
/// physical address of `PvClockOffset` structure where the result should be stored.
pub(super) fn pv_clock_populate_offset(
    gpa: &GuestPhysicalAspace,
    guest_paddr: zx_vaddr_t,
) -> Result<(), Status> {
    let guest_ptr = gpa.create_guest_ptr(guest_paddr, size_of::<PvClockOffset>())?;
    let offset = guest_ptr.as_ptr::<PvClockOffset>();
    if offset.is_null() {
        return Err(Status::INVALID_ARGS);
    }
    let offset = offset.cast::<u8>();
    // SAFETY: `offset` is non-null, so per `GuestPtr::as_ptr`'s `# Safety-usable invariant`,
    // `guest_ptr` keeps `[offset.addr(), offset.addr() + size_of::<PvClockOffset>())` mapped
    // writable with pinned backing pages (without wrapping the address space) until `guest_ptr`
    // is dropped. The mapping targets guest VMO memory (not a Rust allocation), and no live
    // `&mut` reference, shared non-`UnsafeCell` reference, or concurrent non-atomic Rust access
    // aliases it (see the module documentation).
    unsafe { guest_zero_bytes(offset, size_of::<PvClockOffset>()) };
    // Zircon does not maintain a UTC or local time. We populate offset using the
    // only time available - time since the device was powered on.
    let time = current_boot_time().0;
    // SAFETY: `_rdtsc` is always safe to execute in ring 0 on x86_64.
    let tsc = unsafe { _rdtsc() };
    // SAFETY: As above, each 8-byte field of `PvClockOffset` (`sec`, `nsec`, `tsc`) at its
    // `offset_of!` displacement from `offset` lies within the mapped, writable, pinned,
    // non-wrapping guest VMO mapping (not a Rust allocation) kept alive by `guest_ptr` for the
    // duration of the call, and no live `&mut` reference, shared non-`UnsafeCell` reference, or
    // concurrent non-atomic Rust access aliases guest memory (see the module documentation).
    unsafe {
        guest_write_u64::<{ offset_of!(PvClockOffset, sec) }>(offset, (time / zx_sec(1)) as u64);
        guest_write_u64::<{ offset_of!(PvClockOffset, nsec) }>(offset, (time % zx_sec(1)) as u64);
        guest_write_u64::<{ offset_of!(PvClockOffset, tsc) }>(offset, tsc);
    }
    Ok(())
}

/// Unit tests for the para-virtualized clock helpers.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_pv")]
mod tests {
    use unittest::{expect_eq, expect_le, expect_ne};

    /// Converts `ticks` to nanoseconds the way a guest does: `ticks * mul * 2^(shift - 32)`.
    fn ticks_to_ns(ticks: u64, mul: u32, shift: i8) -> u128 {
        let product = ticks as u128 * mul as u128;
        if shift >= 32 { product << (shift - 32) } else { product >> (32 - shift) }
    }

    /// Verifies `calculate_scale_factor` for frequencies with exactly known scale factors.
    #[test]
    fn calculate_scale_factor_known_values() {
        // (tsc_freq, mul, shift)
        const CASES: [(u64, u32, i8); 6] = [
            (1, 4_000_000_000, 30),
            (19_200_000, 3_495_253_333, 6),
            (1_000_000_000, 2_147_483_648, 1),
            (2_000_000_000, 2_147_483_648, 0),
            (3_000_000_000, 2_863_311_530, -1),
            (1 << 63, 4_000_000_000, -33),
        ];
        for (tsc_freq, expected_mul, expected_shift) in CASES {
            let (mul, shift) = calculate_scale_factor(tsc_freq);
            expect_eq!(expected_mul, mul);
            expect_eq!(expected_shift, shift);
        }
    }

    /// Verifies that one second of ticks converts to one second of nanoseconds.
    #[test]
    fn calculate_scale_factor_converts_one_second() {
        // `mul` is also expected to be normalized to use all 32 bits.
        const FREQS: [u64; 12] = [
            1,
            1_000,
            32_768,
            1_000_000,
            19_200_000,
            1_000_000_000,
            2_100_000_000,
            2_899_999_000,
            4_000_000_000,
            5_000_000_000,
            1 << 32,
            1 << 40,
        ];
        for tsc_freq in FREQS {
            let (mul, shift) = calculate_scale_factor(tsc_freq);
            expect_ne!(0, mul & (1 << 31));
            let ns = ticks_to_ns(tsc_freq, mul, shift);
            expect_le!(999_999_999, ns);
            expect_le!(ns, 1_000_000_000);
        }
    }

    /// Verifies `guest_write_u8`/`u32`/`u64` and `guest_zero_bytes` at any byte alignment.
    #[test]
    fn guest_asm_write_helpers_any_alignment() {
        // A guest may place PV clock structures at any byte address.
        #[repr(C, align(8))]
        struct Buffer([u8; 16]);

        const VAL32: u32 = 0x1234_5678;
        const VAL64: u64 = 0x0123_4567_89ab_cdef;
        for offset in 0..8 {
            let mut buffer = Buffer([0xaa; 16]);
            let mut expected = [0xaa; 16];

            let ptr32 = buffer.0.as_mut_ptr().wrapping_add(offset);
            // SAFETY: `ptr32` is derived from `buffer.0.as_mut_ptr()` (write provenance over the
            // pinned 16-byte kernel stack buffer `buffer`), the 4-byte range
            // `[ptr32.addr(), ptr32.addr() + 4)` stays in bounds without wraparound
            // (`offset <= 7`), and no live `&` or `&mut` reference or concurrent non-atomic Rust
            // access aliases `buffer` during the call (`buffer` is a thread-local stack variable).
            unsafe { guest_write_u32::<0>(ptr32, VAL32) };
            expected[offset..offset + size_of::<u32>()].copy_from_slice(&VAL32.to_ne_bytes());
            expect_eq!(u128::from_ne_bytes(expected), u128::from_ne_bytes(buffer.0));

            let ptr64 = buffer.0.as_mut_ptr().wrapping_add(offset);
            // SAFETY: `ptr64` is derived from `buffer.0.as_mut_ptr()` (write provenance over the
            // pinned 16-byte kernel stack buffer `buffer`), the 8-byte range
            // `[ptr64.addr(), ptr64.addr() + 8)` stays in bounds without wraparound
            // (`offset <= 7`), and no live `&` or `&mut` reference or concurrent non-atomic Rust
            // access aliases `buffer` during the call (`buffer` is a thread-local stack variable).
            unsafe { guest_write_u64::<0>(ptr64, VAL64) };
            expected[offset..offset + size_of::<u64>()].copy_from_slice(&VAL64.to_ne_bytes());
            expect_eq!(u128::from_ne_bytes(expected), u128::from_ne_bytes(buffer.0));

            let byte_base = buffer.0.as_mut_ptr().wrapping_add(offset);
            // SAFETY: `byte_base` is derived from `buffer.0.as_mut_ptr()` (write provenance over
            // the pinned kernel stack buffer `buffer`), the 1-byte range
            // `[byte_base.addr() + 8, byte_base.addr() + 9)` stays in bounds without wraparound
            // (`offset + 8 < 16`), and no live `&` or `&mut` reference or concurrent non-atomic
            // Rust access aliases `buffer` during the call (`buffer` is a thread-local stack
            // variable).
            unsafe { guest_write_u8::<8>(byte_base, 0x5c) };
            expected[offset + 8] = 0x5c;
            expect_eq!(u128::from_ne_bytes(expected), u128::from_ne_bytes(buffer.0));

            let zero_ptr = buffer.0.as_mut_ptr().wrapping_add(offset);
            // SAFETY: `zero_ptr` is derived from `buffer.0.as_mut_ptr()` (write provenance over
            // the pinned 16-byte kernel stack buffer `buffer`),
            // `[zero_ptr.addr(), zero_ptr.addr() + 5)` stays in bounds without wraparound
            // (`offset + 5 <= 12 < 16`), and no live `&` or `&mut` reference or concurrent
            // non-atomic Rust access aliases `buffer` during the call (`buffer` is a thread-local
            // stack variable).
            unsafe { guest_zero_bytes(zero_ptr, 5) };
            expected[offset..offset + 5].fill(0);
            expect_eq!(u128::from_ne_bytes(expected), u128::from_ne_bytes(buffer.0));
        }

        // Zero-length `guest_zero_bytes` must be a no-op.
        let mut sentinel = Buffer([0x77; 16]);
        let ptr = sentinel.0.as_mut_ptr();
        // SAFETY: `ptr` is derived from `sentinel.0.as_mut_ptr()` (write provenance over the
        // pinned kernel stack buffer `sentinel`), `[ptr.addr(), ptr.addr() + 0)` is an empty
        // in-bounds range without wraparound, and no live `&` or `&mut` reference or concurrent
        // non-atomic Rust access aliases `sentinel` during the call (`sentinel` is a thread-local
        // stack variable).
        unsafe { guest_zero_bytes(ptr, 0) };
        expect_eq!(u128::from_ne_bytes([0x77; 16]), u128::from_ne_bytes(sentinel.0));
    }
}
