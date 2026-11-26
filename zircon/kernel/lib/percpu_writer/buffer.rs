// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Per-CPU SPSC ring buffer wrapper with dropped-record tracking.

use core::cell::UnsafeCell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{align_of, size_of};

use fxt_layout::{
    ArgumentHeader, ArgumentType, EventRecordHeader, EventType, RecordHeader, RecordType,
};
use kstring::{declare_interned_category, declare_interned_string};
use spsc_buffer::{Buffer as SpscBuffer, Reservation as SpscReservation};
use zerocopy::IntoBytes;
use zx_status::Status;

pub use percpu_writer_bindings::{DroppedRecordDurationEvent, DroppedRecordStats};

use super::KernelAspaceAllocator;
use crate::arch_rs::{InterruptDisableGuard, ints_disabled};
use crate::platform_rs::timer::timer_current_boot_ticks;

declare_interned_category!(META_CAT, "kernel:meta", extern);
declare_interned_string!(DROP_STATS_REF, "drop_stats", extern);
declare_interned_string!(NUM_RECORDS_REF, "num_records", extern);
declare_interned_string!(NUM_BYTES_REF, "num_bytes", extern);

/// Serializes `stats` into a [`DroppedRecordDurationEvent`].
#[inline]
pub fn serialize_drop_stats(
    stats: &DroppedRecordStats,
    thread_ref: u8,
    process_koid: u64,
    thread_koid: u64,
) -> DroppedRecordDurationEvent {
    debug_assert!(stats.has_dropped());
    debug_assert!(stats.last_dropped != 0);

    let record_size_words = (size_of::<DroppedRecordDurationEvent>() / size_of::<u64>()) as u16;
    let mut header = EventRecordHeader::default();
    header
        .set_record_size(record_size_words)
        .set_event_type(EventType::DurationComplete)
        .set_arg_count(2)
        .set_thread_ref(thread_ref)
        .set_category_ref(META_CAT.label().id())
        .set_name_ref(DROP_STATS_REF.id());

    let mut num_dropped_arg =
        ArgumentHeader::for_argument(NUM_RECORDS_REF.id(), 1, ArgumentType::Uint32);
    num_dropped_arg.set_value_bits(stats.num_dropped);

    let mut bytes_dropped_arg =
        ArgumentHeader::for_argument(NUM_BYTES_REF.id(), 1, ArgumentType::Uint32);
    bytes_dropped_arg.set_value_bits(stats.bytes_dropped);

    DroppedRecordDurationEvent {
        header: header.bits(),
        start: stats.first_dropped,
        process_id: process_koid,
        thread_id: thread_koid,
        num_dropped_arg: num_dropped_arg.bits(),
        bytes_dropped_arg: bytes_dropped_arg.bits(),
        end: stats.last_dropped,
    }
}

/// Serializes `stats` into `res` as a [`DroppedRecordDurationEvent`] with an inline
/// `(process_id = 0, thread_id)` reference (`thread_ref == 0`) and resets `stats`.
#[cold]
#[inline(never)]
fn write_and_reset_drop_stats(
    stats: &mut DroppedRecordStats,
    thread_koid: u64,
    res: &mut SpscReservation<'_>,
) {
    let record = serialize_drop_stats(stats, 0, 0, thread_koid);
    let status = res.write(record.as_bytes());
    debug_assert!(status.is_ok());
    stats.reset();
}

/// `Reservation` encapsulates a pending write to the buffer.
///
/// [`Buffer::reserve`] unifies `'a` across `&'a Buffer` and `&'a InterruptDisableGuard`, and
/// `_irq_guard` inherits `!Send + !Sync` from [`InterruptDisableGuard`], statically ensuring at
/// zero size or runtime cost that this reservation cannot leave the current CPU and that
/// interrupts remain disabled for its entire lifetime.
#[repr(transparent)]
pub struct Reservation<'a> {
    reservation: SpscReservation<'a>,
    _irq_guard: PhantomData<&'a InterruptDisableGuard>,
}

impl fmt::Debug for Reservation<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation").finish_non_exhaustive()
    }
}

impl<'a> Reservation<'a> {
    /// Writes a 64-bit word into the reservation.
    #[inline]
    pub fn write_word(&mut self, word: u64) {
        let status = self.reservation.write(&word.to_ne_bytes());
        debug_assert!(status.is_ok());
    }

    /// Writes `bytes` into the reservation, padding with trailing zeroes to an 8-byte boundary.
    #[inline]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        let status = self.reservation.write(bytes);
        debug_assert!(status.is_ok());

        let pad_len = bytes.len().wrapping_neg() & 7;
        if pad_len != 0 {
            const ZERO: [u8; 8] = [0; 8];
            let pad_status = self.reservation.write(&ZERO[..pad_len]);
            debug_assert!(pad_status.is_ok());
        }
    }

    /// Commits the reservation, making the written record visible to readers.
    #[inline]
    pub fn commit(self) {
        let status = self.reservation.commit();
        debug_assert!(status.is_ok());
    }
}

/// `percpu_writer::Buffer` wraps an [`SpscBuffer`] and adds functionality to track dropped trace
/// records within a single 64-byte cache line.
#[repr(align(64))]
pub struct Buffer {
    buffer: SpscBuffer<KernelAspaceAllocator>,
    // Safety invariant: Mutated exclusively via `with_drop_stats` by the single producer
    // (`reserve`, `emit_drop_stats`, `reset_drop_stats`) with interrupts disabled, no producer
    // reentrancy, and no overlapping access; never accessed by consumer methods (`read`, `drain`).
    drop_stats: UnsafeCell<DroppedRecordStats>,
    thread_koid: u64,
}

zr::static_assert!(size_of::<Buffer>() == 64);
zr::static_assert!(align_of::<Buffer>() == 64);

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("size", &self.size())
            .field("thread_koid", &self.thread_koid)
            .finish_non_exhaustive()
    }
}

// SAFETY: `Buffer` owns its kernel address space backing storage (`self.buffer`) and has no
// thread-local handles, so transferring ownership across threads is sound.
unsafe impl Send for Buffer {}
// SAFETY: Concurrent shared access to `Buffer` is partitioned between:
// 1. Producer / drop-stats methods (`reserve`, `emit_drop_stats`, `reset_drop_stats`), which are
//    `unsafe` and require single-producer exclusivity with interrupts disabled, no NMI/exception
//    producer reentrancy, and no overlapping `Reservation`, serializing all accesses to
//    `self.drop_stats` (`UnsafeCell`) and producer ring-buffer slots
//    (`SpscBuffer::reserve_shared`).
// 2. Consumer methods (`read`, `drain`), which are `unsafe` and require single-consumer
//    exclusivity (no concurrent or reentrant `read` or `drain` calls on `self`), never touch
//    `self.drop_stats`, and synchronize with the producer through `SpscBuffer`'s atomic read/write
//    cursors.
unsafe impl Sync for Buffer {}

impl Buffer {
    /// Allocates and initializes a new `Buffer` with backing storage of `size` bytes.
    pub fn new(size: u32, thread_koid: u64) -> Result<Self, Status> {
        let buffer = SpscBuffer::try_new_in(size, KernelAspaceAllocator)?;
        Ok(Self { buffer, drop_stats: UnsafeCell::new(DroppedRecordStats::new()), thread_koid })
    }

    /// Returns the configured size of the buffer in bytes.
    #[inline]
    pub const fn size(&self) -> u32 {
        self.buffer.size()
    }

    /// Returns the inline thread KOID associated with this buffer's dropped-record events.
    #[inline]
    pub const fn thread_koid(&self) -> u64 {
        self.thread_koid
    }

    /// Grants scoped exclusive access to `self.drop_stats`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-producer exclusivity holds on `self` with interrupts disabled and no producer
    ///   reentrancy on `self` for the duration of `f`.
    /// - `f` does not reentrantly access `self.drop_stats`.
    #[inline]
    unsafe fn with_drop_stats<R>(&self, f: impl FnOnce(&mut DroppedRecordStats) -> R) -> R {
        // SAFETY:
        // - `self.drop_stats` is an `UnsafeCell<DroppedRecordStats>` initialized in `Buffer::new`
        //   and never accessed by consumer methods (`read`, `drain`).
        // - By `# Safety`, single-producer exclusivity holds on `self` with interrupts disabled
        //   and no producer or closure reentrancy, so `&mut *self.drop_stats.get()` is unique for
        //   the duration of `f`.
        f(unsafe { &mut *self.drop_stats.get() })
    }

    /// Records a dropped trace record of `size` bytes at the current boot timestamp.
    ///
    /// # Safety
    ///
    /// The caller must ensure that single-producer exclusivity holds on `self` with interrupts
    /// disabled and no producer reentrancy on `self`.
    #[cold]
    #[inline(never)]
    unsafe fn track_drop(&self, size: u32) {
        let now = timer_current_boot_ticks().0;
        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with interrupts
        // disabled and no producer reentrancy; the closure only updates `stats`.
        unsafe {
            self.with_drop_stats(|stats| stats.track(now, size));
        }
    }

    /// Cold path of [`Self::reserve`] when prior records were dropped: reserves space for both the
    /// pending [`DroppedRecordDurationEvent`] and the new `size`-byte record in one call so space
    /// recovery does not thrash emitting back-to-back drop events.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::reserve`] (with `'a` bounded by the caller's
    /// `&'a InterruptDisableGuard`), plus `size` must be a validated non-zero standard FXT record
    /// byte size (`<= 4095 * 8`) and `self.drop_stats` must have pending drops.
    #[cold]
    #[inline(never)]
    unsafe fn reserve_with_drop_stats<'a>(
        &'a self,
        header: u64,
        size: u32,
    ) -> Result<Reservation<'a>, Status> {
        let total_size = size.wrapping_add(size_of::<DroppedRecordDurationEvent>() as u32);
        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with no live
        // `Reservation`, interrupts remain disabled with no producer reentrancy for `'a`, and
        // `self.buffer` is private so any concurrent consumer enters via `read` / `drain`.
        let mut res = unsafe { self.buffer.reserve_shared(total_size) };
        match &mut res {
            Ok(res) => {
                let thread_koid = self.thread_koid;
                // SAFETY: Same single-producer exclusivity with interrupts disabled and no
                // reentrancy as above; `write_and_reset_drop_stats` only writes into `res` and
                // resets `stats`.
                unsafe {
                    self.with_drop_stats(|stats| {
                        write_and_reset_drop_stats(stats, thread_koid, res);
                    });
                }
                let status = res.write(&header.to_ne_bytes());
                debug_assert!(status.is_ok());
            }
            Err(_) => {
                // Track `size` (excluding any `DroppedRecordDurationEvent` overhead).
                //
                // SAFETY: Same single-producer exclusivity with interrupts disabled and no
                // producer reentrancy as above.
                unsafe { self.track_drop(size) };
            }
        }
        res.map(|reservation| Reservation { reservation, _irq_guard: PhantomData })
    }

    /// Drains the underlying `SpscBuffer`.
    ///
    /// # Safety
    ///
    /// The caller must ensure single-consumer exclusivity on `self`: no concurrent or reentrant
    /// [`Self::read`] or [`Self::drain`] call on `self` may overlap with this call.
    pub unsafe fn drain(&self) -> Result<(), Status> {
        self.buffer.drain()
    }

    /// Reads from the underlying `SpscBuffer`.
    ///
    /// # Safety
    ///
    /// The caller must ensure single-consumer exclusivity on `self`: no concurrent [`Self::read`]
    /// or [`Self::drain`] call on `self` may overlap with this call, and `copy_fn` must not
    /// reentrantly invoke [`Self::read`] or [`Self::drain`] on `self`.
    pub unsafe fn read<F>(&self, copy_fn: F, len: u32) -> Result<u32, Status>
    where
        F: FnMut(u32, &[u8]) -> Result<(), Status>,
    {
        self.buffer.read(copy_fn, len)
    }

    /// Reserves space for a standard FXT record whose 12-bit word size is encoded in `header`,
    /// prepending a [`DroppedRecordDurationEvent`] if prior records were dropped while the buffer
    /// was full.
    ///
    /// # Errors
    ///
    /// - [`Status::INVALID_ARGS`] if `header` specifies a zero `record_size` or a
    ///   [`RecordType::LargeBlob`] record (32-bit large records are not supported).
    /// - [`Status::NO_SPACE`] if the ring buffer does not have enough free space (tracking the
    ///   dropped record's byte size in `drop_stats`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-producer exclusivity holds on `self`: [`Self::reserve`], [`Self::emit_drop_stats`],
    ///   and [`Self::reset_drop_stats`] never execute concurrently on `self` across CPUs or
    ///   threads.
    /// - Interrupts are disabled on the current CPU on entry and remain disabled through `'a`
    ///   (`_irq_guard`), with no NMI or synchronous exception handler reentrantly invoking a
    ///   producer method on `self` during `'a`.
    /// - No uncommitted [`Reservation`] for `self` is live when this method is called.
    #[inline]
    pub unsafe fn reserve<'a>(
        &'a self,
        _irq_guard: &'a InterruptDisableGuard,
        header: u64,
    ) -> Result<Reservation<'a>, Status> {
        debug_assert!(ints_disabled());

        let rec_hdr = RecordHeader::from(header);
        // Standard FXT records encode `record_size` in 12 bits (`0..=4095`), so `num_words * 8`
        // (`<= 32760`) plus `size_of::<DroppedRecordDurationEvent>()` (`56`) cannot overflow `u32`.
        // Reject 32-bit `LargeBlob` headers rather than truncating their size to 12 bits, checking
        // the raw bitfield directly to avoid `TryFromBytes` stack spills and `ub_checks` stubs.
        let num_words = u32::from(rec_hdr.record_size());
        let record_type =
            (header & RecordHeader::RECORD_TYPE_MASK) >> RecordHeader::RECORD_TYPE_SHIFT;
        if num_words == 0 || record_type == u64::from(RecordType::LargeBlob as u8) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        let size = num_words * (size_of::<u64>() as u32);

        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with interrupts
        // disabled and no producer reentrancy, and the closure only reads `stats`.
        if unsafe { self.with_drop_stats(|stats| stats.has_dropped()) } {
            // SAFETY: Forwarded from `Self::reserve`'s `# Safety` contract (with `'a` bounded by
            // `_irq_guard`), `size` is a validated standard FXT record byte size (`<= 4095 * 8`),
            // and `has_dropped()` is true.
            return unsafe { self.reserve_with_drop_stats(header, size) };
        }

        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with no live
        // `Reservation`, interrupts remain disabled with no producer reentrancy for the entire
        // lifetime `'a` of the returned `Reservation`, and `self.buffer` is private so any
        // concurrent consumer must enter via `Buffer`'s `unsafe` `read` / `drain` methods.
        let mut res = unsafe { self.buffer.reserve_shared(size) };
        match &mut res {
            Ok(res) => {
                let status = res.write(&header.to_ne_bytes());
                debug_assert!(status.is_ok());
            }
            Err(_) => {
                // SAFETY: Same single-producer exclusivity with interrupts disabled and no
                // producer reentrancy as above.
                unsafe { self.track_drop(size) };
            }
        }
        res.map(|reservation| Reservation { reservation, _irq_guard: PhantomData })
    }

    /// Cold path of [`Self::emit_drop_stats`] when pending drops must be serialized to the buffer.
    ///
    /// # Safety
    ///
    /// Same preconditions as [`Self::emit_drop_stats`], plus `self.drop_stats` must have pending
    /// drops.
    #[cold]
    #[inline(never)]
    unsafe fn emit_drop_stats_slow(&self) -> Result<(), Status> {
        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with no live
        // `Reservation`, interrupts remain disabled with no producer reentrancy until `res` is
        // committed before returning, and `self.buffer` is private so any concurrent consumer must
        // enter via `Buffer`'s `unsafe` `read` / `drain` methods.
        let mut res =
            unsafe { self.buffer.reserve_shared(size_of::<DroppedRecordDurationEvent>() as u32) };
        if let Ok(res) = &mut res {
            let thread_koid = self.thread_koid;
            // SAFETY: Same single-producer exclusivity with interrupts disabled and no reentrancy
            // as above; `write_and_reset_drop_stats` only writes into `res` and resets `stats`.
            unsafe {
                self.with_drop_stats(|stats| {
                    write_and_reset_drop_stats(stats, thread_koid, res);
                });
            }
        }
        let commit_status = res?.commit();
        debug_assert!(commit_status.is_ok());
        Ok(())
    }

    /// Emits any pending dropped-record statistics to the trace buffer; no-op if none were dropped.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-producer exclusivity holds on `self`: [`Self::reserve`], [`Self::emit_drop_stats`],
    ///   and [`Self::reset_drop_stats`] never execute concurrently on `self` across CPUs or
    ///   threads.
    /// - Interrupts are disabled on the current CPU for the duration of this call (`_irq_guard`),
    ///   with no NMI or synchronous exception handler reentrantly invoking a producer method on
    ///   `self`.
    /// - No uncommitted [`Reservation`] for `self` is live when this method is called.
    #[inline]
    pub unsafe fn emit_drop_stats(&self, _irq_guard: &InterruptDisableGuard) -> Result<(), Status> {
        debug_assert!(ints_disabled());

        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with interrupts
        // disabled and no producer reentrancy, and the closure only reads `stats`.
        let has_dropped = unsafe {
            self.with_drop_stats(|stats| {
                let dropped = stats.has_dropped();
                debug_assert!(dropped || stats.last_dropped == 0);
                dropped
            })
        };
        if !has_dropped {
            return Ok(());
        }

        // SAFETY: Forwarded from `Self::emit_drop_stats`'s `# Safety` contract, and `has_dropped`
        // is true.
        unsafe { self.emit_drop_stats_slow() }
    }

    /// Resets the dropped-record statistics for this buffer without emitting an event.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-producer exclusivity holds on `self`: [`Self::reserve`], [`Self::emit_drop_stats`],
    ///   and [`Self::reset_drop_stats`] never execute concurrently on `self` across CPUs or
    ///   threads.
    /// - Interrupts are disabled on the current CPU for the duration of this call (`_irq_guard`),
    ///   with no NMI or synchronous exception handler reentrantly invoking a producer method on
    ///   `self`.
    /// - No uncommitted [`Reservation`] for `self` is live when this method is called.
    #[inline]
    pub unsafe fn reset_drop_stats(&self, _irq_guard: &InterruptDisableGuard) {
        debug_assert!(ints_disabled());

        // SAFETY: By `# Safety`, single-producer exclusivity holds on `self` with interrupts
        // disabled and no producer reentrancy, and the closure only resets `stats`.
        unsafe {
            self.with_drop_stats(DroppedRecordStats::reset);
        }
    }
}

/// Unit tests for `percpu_writer::Buffer`.
#[cfg(ktest)]
#[unittest::suite(name = "percpu_writer_rust")]
mod tests {
    use core::alloc::Layout;
    use core::mem::size_of;
    use core::ptr;

    use fxt_layout::{
        ArgumentHeader, ArgumentType, EventRecordHeader, EventType, LargeRecordHeader, MAGIC_VALUE,
        MetadataType, RecordHeader, RecordType, StringRecordHeader,
    };
    use kalloc::{AllocError, Allocator};
    use unittest::{
        assert_eq, assert_err, assert_null, assert_ok, assert_true, expect_ge, expect_le,
        unwrap_ok, unwrap_some,
    };
    use zerocopy::FromBytes;
    use zx_status::Status;

    use super::super::allocator_ffi::{
        rust_percpu_writer_kernel_aspace_allocator_allocate,
        rust_percpu_writer_kernel_aspace_allocator_free,
    };
    use super::{
        Buffer, DROP_STATS_REF, DroppedRecordDurationEvent, KernelAspaceAllocator, META_CAT,
        NUM_BYTES_REF, NUM_RECORDS_REF, Reservation, timer_current_boot_ticks,
    };
    use crate::arch_rs::InterruptDisableGuard;

    fn write_magic_number_record(
        buffer: &mut Buffer,
        irqd: &InterruptDisableGuard,
    ) -> Result<(), Status> {
        let mut hdr = RecordHeader::new();
        hdr.set_record_type(RecordType::Metadata).set_record_size(1);
        let header =
            hdr.bits() | ((MetadataType::TraceInfo as u64) << 16) | (u64::from(MAGIC_VALUE) << 24);
        // SAFETY: `&mut Buffer` statically proves exclusive access on the current thread with
        // `irqd` disabling interrupts for the reservation lifetime and no live `Reservation`.
        let res = unsafe { buffer.reserve(irqd, header) }?;
        res.commit();
        Ok(())
    }

    fn write_string_record(
        buffer: &mut Buffer,
        irqd: &InterruptDisableGuard,
        index: u16,
        string: &[u8],
    ) -> Result<(), Status> {
        let word_size = 1 + string.len().div_ceil(8) as u16;
        let mut hdr = StringRecordHeader::default();
        hdr.set_record_size(word_size).set_string_index(index).set_string_len(string.len() as u16);
        // SAFETY: `&mut Buffer` statically proves exclusive access on the current thread with
        // `irqd` disabling interrupts for the reservation lifetime and no live `Reservation`.
        let mut res = unsafe { buffer.reserve(irqd, hdr.bits()) }?;
        res.write_bytes(string);
        res.commit();
        Ok(())
    }

    fn fill_buffer(buffer: &mut Buffer) -> Result<(), Status> {
        let irqd = InterruptDisableGuard::new();
        for _ in 0..(buffer.size() as usize / size_of::<u64>()) {
            write_magic_number_record(buffer, &irqd)?;
        }
        Ok(())
    }

    fn read_into(buffer: &mut Buffer, dst: &mut [u8]) -> Result<usize, Status> {
        let max_len = u32::try_from(dst.len()).map_err(|_| Status::INVALID_ARGS)?;
        // SAFETY: `&mut Buffer` statically proves single-consumer exclusivity on `buffer`, and the
        // closure only copies into `dst` without reentrantly accessing `buffer`.
        let bytes_read = unsafe {
            buffer.read(
                |offset, src| {
                    let start = offset as usize;
                    let end = start.checked_add(src.len()).ok_or(Status::OUT_OF_RANGE)?;
                    let slot = dst.get_mut(start..end).ok_or(Status::BUFFER_TOO_SMALL)?;
                    slot.copy_from_slice(src);
                    Ok(())
                },
                max_len,
            )
        }?;
        Ok(bytes_read as usize)
    }

    /// Verifies dropped record tracking and `DroppedRecordDurationEvent` emission on `Buffer`.
    #[test]
    fn test_drop_stats() {
        let mut buffer = unwrap_ok!(Buffer::new(128, 0xBB));
        assert_eq!(buffer.thread_koid(), 0xBB);
        assert_ok!(fill_buffer(&mut buffer));

        const STRING_RECORD_SIZE: usize = 16;
        let drop_start_time = timer_current_boot_ticks().0;
        let (drop_res1, drop_res2, drop_res3) = {
            let irqd = InterruptDisableGuard::new();
            (
                write_string_record(&mut buffer, &irqd, 0, b"abcdefgh"),
                write_string_record(&mut buffer, &irqd, 0, b"abcdefgh"),
                write_string_record(&mut buffer, &irqd, 0, b"abcdefgh"),
            )
        };
        let drop_end_time = timer_current_boot_ticks().0;
        assert_err!(drop_res1, Status::NO_SPACE);
        assert_err!(drop_res2, Status::NO_SPACE);
        assert_err!(drop_res3, Status::NO_SPACE);

        // Clear out the buffer so we can write the dropped-records event plus the next record.
        // SAFETY: `buffer` is owned exclusively on the current test thread's stack with no
        // concurrent or reentrant `read` or `drain` calls.
        assert_ok!(unsafe { buffer.drain() });
        let post_drain_write = {
            let irqd = InterruptDisableGuard::new();
            write_string_record(&mut buffer, &irqd, 0, b"abcdefgh")
        };
        assert_ok!(post_drain_write);

        let mut buf = [0u8; 128];
        let bytes_read = unwrap_ok!(read_into(&mut buffer, &mut buf));
        let event_size = size_of::<DroppedRecordDurationEvent>();
        assert_eq!(STRING_RECORD_SIZE + event_size, bytes_read);

        let record =
            unwrap_some!(DroppedRecordDurationEvent::read_from_bytes(&buf[..event_size]).ok());
        let hdr = EventRecordHeader::from(record.header);
        assert_eq!(unwrap_some!(hdr.try_record_type().ok()), RecordType::Event);
        assert_eq!(hdr.record_size() as usize, event_size / size_of::<u64>());
        assert_eq!(unwrap_some!(hdr.try_event_type().ok()), EventType::DurationComplete);
        assert_eq!(hdr.arg_count(), 2);
        assert_eq!(hdr.thread_ref(), 0);
        assert_eq!(hdr.category_ref(), META_CAT.label().id());
        assert_eq!(hdr.name_ref(), DROP_STATS_REF.id());

        expect_ge!(record.start, drop_start_time);
        expect_le!(record.end, drop_end_time);

        let num_arg = ArgumentHeader::from(record.num_dropped_arg);
        assert_eq!(unwrap_some!(num_arg.try_arg_type().ok()), ArgumentType::Uint32);
        assert_eq!(num_arg.size_words(), 1);
        assert_eq!(num_arg.name_ref(), NUM_RECORDS_REF.id());
        assert_eq!(num_arg.value_bits(), 3u32);

        let bytes_arg = ArgumentHeader::from(record.bytes_dropped_arg);
        assert_eq!(unwrap_some!(bytes_arg.try_arg_type().ok()), ArgumentType::Uint32);
        assert_eq!(bytes_arg.size_words(), 1);
        assert_eq!(bytes_arg.name_ref(), NUM_BYTES_REF.id());
        assert_eq!(bytes_arg.value_bits(), (3 * STRING_RECORD_SIZE) as u32);

        assert_eq!(record.process_id, 0);
        assert_eq!(record.thread_id, 0xBBu64);

        let str_hdr = StringRecordHeader::from(unwrap_some!(
            u64::read_from_bytes(&buf[event_size..event_size + 8]).ok()
        ));
        assert_eq!(unwrap_some!(str_hdr.try_record_type().ok()), RecordType::String);
        assert_eq!(str_hdr.record_size(), 2);
        assert_eq!(str_hdr.string_index(), 0);
        assert_eq!(str_hdr.string_len(), 8);
        assert_true!(&buf[event_size + 8..bytes_read] == b"abcdefgh");
    }

    /// Verifies `Reservation::write_bytes` zeroes trailing padding bytes over non-zero storage.
    #[test]
    fn test_write_bytes_zero_padding() {
        let mut buffer = unwrap_ok!(Buffer::new(128, 0x11));

        // Fill the entire 128-byte ring buffer with 0xFF payload bytes so subsequent writes
        // overwrite previously non-zero ring storage.
        let fill_result: Result<(), Status> = {
            let irqd = InterruptDisableGuard::new();
            (0..(buffer.size() as usize / 16))
                .try_for_each(|_| write_string_record(&mut buffer, &irqd, 1, &[0xFF; 8]))
        };
        assert_ok!(fill_result);
        // SAFETY: `buffer` is owned exclusively on the current test thread's stack with no
        // concurrent or reentrant `read` or `drain` calls.
        assert_ok!(unsafe { buffer.drain() });

        let (res1, res2) = {
            let irqd = InterruptDisableGuard::new();
            (
                write_string_record(&mut buffer, &irqd, 2, b"hello"),
                write_string_record(&mut buffer, &irqd, 3, b"x"),
            )
        };
        assert_ok!(res1);
        assert_ok!(res2);

        let mut buf = [0xAAu8; 64];
        let bytes_read = unwrap_ok!(read_into(&mut buffer, &mut buf));
        assert_eq!(bytes_read, 32);

        let hdr1 = StringRecordHeader::from(unwrap_some!(u64::read_from_bytes(&buf[0..8]).ok()));
        assert_eq!(hdr1.record_size(), 2);
        assert_eq!(hdr1.string_len(), 5);
        assert_true!(&buf[8..16] == b"hello\0\0\0");

        let hdr2 = StringRecordHeader::from(unwrap_some!(u64::read_from_bytes(&buf[16..24]).ok()));
        assert_eq!(hdr2.record_size(), 2);
        assert_eq!(hdr2.string_len(), 1);
        assert_true!(&buf[24..32] == b"x\0\0\0\0\0\0\0");
    }

    /// Verifies `reset_drop_stats` clears pending drop stats so no duration event is emitted.
    #[test]
    fn test_reset_drop_stats() {
        let mut buffer = unwrap_ok!(Buffer::new(128, 0x22));
        assert_ok!(fill_buffer(&mut buffer));

        let drop_res = {
            let irqd = InterruptDisableGuard::new();
            write_string_record(&mut buffer, &irqd, 0, b"abcdefgh")
        };
        assert_err!(drop_res, Status::NO_SPACE);

        // SAFETY: `buffer` is owned exclusively on the current test thread's stack with no
        // concurrent or reentrant `read` or `drain` calls.
        assert_ok!(unsafe { buffer.drain() });
        let post_reset_write = {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live.
            unsafe { buffer.reset_drop_stats(&irqd) };
            write_string_record(&mut buffer, &irqd, 0, b"abcdefgh")
        };
        assert_ok!(post_reset_write);

        let mut buf = [0u8; 128];
        let bytes_read = unwrap_ok!(read_into(&mut buffer, &mut buf));
        // Only the 16-byte string record should be present (no 56-byte drop stats event).
        assert_eq!(bytes_read, 16);
    }

    /// Verifies `emit_drop_stats` no-op, `NO_SPACE` preservation, emission, and reset semantics.
    #[test]
    fn test_emit_drop_stats() {
        const STRING_RECORD_SIZE: usize = 16;
        let mut buffer = unwrap_ok!(Buffer::new(128, 0xCC));

        // Calling `emit_drop_stats` when no records have been dropped is a no-op.
        let noop_res = {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live.
            unsafe { buffer.emit_drop_stats(&irqd) }
        };
        assert_ok!(noop_res);
        let mut buf = [0u8; 128];
        assert_eq!(unwrap_ok!(read_into(&mut buffer, &mut buf)), 0);

        assert_ok!(fill_buffer(&mut buffer));
        let drop_start_time = timer_current_boot_ticks().0;
        let (drop_res1, drop_res2, full_emit_res) = {
            let irqd = InterruptDisableGuard::new();
            let r1 = write_string_record(&mut buffer, &irqd, 0, b"abcdefgh");
            let r2 = write_string_record(&mut buffer, &irqd, 0, b"abcdefgh");
            // While the buffer remains full, `emit_drop_stats` returns `NO_SPACE` without
            // resetting or inflating the pending drop statistics.
            //
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live.
            let emit = unsafe { buffer.emit_drop_stats(&irqd) };
            (r1, r2, emit)
        };
        let drop_end_time = timer_current_boot_ticks().0;
        assert_err!(drop_res1, Status::NO_SPACE);
        assert_err!(drop_res2, Status::NO_SPACE);
        assert_err!(full_emit_res, Status::NO_SPACE);

        // SAFETY: `buffer` is owned exclusively on the current test thread's stack with no
        // concurrent or reentrant `read` or `drain` calls.
        assert_ok!(unsafe { buffer.drain() });

        let emit_res = {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live.
            unsafe { buffer.emit_drop_stats(&irqd) }
        };
        assert_ok!(emit_res);

        let event_size = size_of::<DroppedRecordDurationEvent>();
        let bytes_read = unwrap_ok!(read_into(&mut buffer, &mut buf));
        assert_eq!(bytes_read, event_size);

        let record =
            unwrap_some!(DroppedRecordDurationEvent::read_from_bytes(&buf[..event_size]).ok());
        let hdr = EventRecordHeader::from(record.header);
        assert_eq!(unwrap_some!(hdr.try_record_type().ok()), RecordType::Event);
        assert_eq!(hdr.record_size() as usize, event_size / size_of::<u64>());
        assert_eq!(unwrap_some!(hdr.try_event_type().ok()), EventType::DurationComplete);
        assert_eq!(hdr.arg_count(), 2);
        assert_eq!(hdr.thread_ref(), 0);
        assert_eq!(hdr.category_ref(), META_CAT.label().id());
        assert_eq!(hdr.name_ref(), DROP_STATS_REF.id());
        expect_ge!(record.start, drop_start_time);
        expect_le!(record.end, drop_end_time);
        assert_eq!(record.process_id, 0);
        assert_eq!(record.thread_id, 0xCCu64);

        let num_arg = ArgumentHeader::from(record.num_dropped_arg);
        assert_eq!(num_arg.value_bits(), 2u32);
        let bytes_arg = ArgumentHeader::from(record.bytes_dropped_arg);
        assert_eq!(bytes_arg.value_bits(), (2 * STRING_RECORD_SIZE) as u32);

        // Subsequent `emit_drop_stats` and `reserve` calls must not emit duplicate drop events.
        let (second_emit_res, write_res) = {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live.
            let second_emit = unsafe { buffer.emit_drop_stats(&irqd) };
            let write = write_string_record(&mut buffer, &irqd, 0, b"abcdefgh");
            (second_emit, write)
        };
        assert_ok!(second_emit_res);
        assert_ok!(write_res);
        assert_eq!(unwrap_ok!(read_into(&mut buffer, &mut buf)), STRING_RECORD_SIZE);
    }

    /// Verifies `reserve` rejects zero-word and `LargeBlob` headers without tracking drops.
    #[test]
    fn test_reserve_rejects_invalid_headers() {
        let mut buffer = unwrap_ok!(Buffer::new(128, 0xDD));

        let mut zero_hdr = RecordHeader::new();
        zero_hdr.set_record_type(RecordType::Event).set_record_size(0);

        let mut large_small = LargeRecordHeader::default();
        large_small.set_record_size(4);

        let mut large_masked_zero = LargeRecordHeader::default();
        large_masked_zero.set_record_size(0x1000);

        let mut large_masked_nonzero = LargeRecordHeader::default();
        large_masked_nonzero.set_record_size(0x1002);

        let (r_zero, r_large_small, r_large_zero, r_large_nonzero, emit_res) = {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: The test thread exclusively owns stack-local `buffer` with `irqd` disabling
            // interrupts and no uncommitted `Reservation` live; mapping `Reservation::commit`
            // consumes any unexpected `Ok` cleanly before `irqd` drops.
            unsafe {
                (
                    buffer.reserve(&irqd, zero_hdr.bits()).map(Reservation::commit),
                    buffer.reserve(&irqd, large_small.bits()).map(Reservation::commit),
                    buffer.reserve(&irqd, large_masked_zero.bits()).map(Reservation::commit),
                    buffer.reserve(&irqd, large_masked_nonzero.bits()).map(Reservation::commit),
                    buffer.emit_drop_stats(&irqd),
                )
            }
        };
        assert_err!(r_zero, Status::INVALID_ARGS);
        assert_err!(r_large_small, Status::INVALID_ARGS);
        assert_err!(r_large_zero, Status::INVALID_ARGS);
        assert_err!(r_large_nonzero, Status::INVALID_ARGS);
        assert_ok!(emit_res);

        let mut buf = [0u8; 128];
        assert_eq!(unwrap_ok!(read_into(&mut buffer, &mut buf)), 0);
    }

    mod owned_alloc {
        use core::alloc::Layout;
        use core::ptr::NonNull;

        use kalloc::{AllocError, Allocator};

        use super::super::super::allocator_ffi::{
            rust_percpu_writer_kernel_aspace_allocator_allocate,
            rust_percpu_writer_kernel_aspace_allocator_free,
        };
        use super::super::KernelAspaceAllocator;

        /// Owning RAII guard for a `KernelAspaceAllocator` allocation.
        pub(super) struct DeallocateOnDrop {
            // Safety invariant: `block` is a live, uniquely owned, zero-initialized allocation
            // returned by `KernelAspaceAllocator::allocate(layout)` that has not yet been freed.
            block: NonNull<[u8]>,
            layout: Layout,
        }

        impl DeallocateOnDrop {
            pub(super) fn allocate(layout: Layout) -> Result<Self, AllocError> {
                let block = KernelAspaceAllocator.allocate(layout)?;
                Ok(Self { block, layout })
            }

            pub(super) fn base(&self) -> NonNull<u8> {
                self.block.cast::<u8>()
            }

            pub(super) fn len(&self) -> usize {
                self.block.len()
            }

            pub(super) fn as_slice(&self) -> &[u8] {
                // SAFETY: By `DeallocateOnDrop`'s safety invariant and `&self`, `self.block` is a
                // live, initialized `self.layout.size()`-byte allocation with no mutable aliases.
                unsafe { self.block.as_ref() }
            }

            pub(super) fn as_slice_mut(&mut self) -> &mut [u8] {
                // SAFETY: By `DeallocateOnDrop`'s safety invariant and `&mut self`, `self.block`
                // is a live, uniquely owned, initialized `self.layout.size()`-byte allocation.
                unsafe { self.block.as_mut() }
            }
        }

        impl Drop for DeallocateOnDrop {
            fn drop(&mut self) {
                // SAFETY: By `DeallocateOnDrop`'s safety invariant, `self.block` was allocated by
                // `KernelAspaceAllocator` with `self.layout`, and `&mut self` in `Drop` guarantees
                // no remaining accesses.
                unsafe {
                    KernelAspaceAllocator.deallocate(self.block.cast::<u8>(), self.layout);
                }
            }
        }

        /// Owning RAII guard for a non-null C FFI `KernelAspaceAllocator` allocation.
        pub(super) struct FfiFreeOnDrop {
            // Safety invariant: `ptr` is a live, uniquely owned, zero-initialized `len`-byte
            // mapping returned by `rust_percpu_writer_kernel_aspace_allocator_allocate(len)` that
            // has not yet been freed.
            ptr: NonNull<u8>,
            len: usize,
        }

        impl FfiFreeOnDrop {
            pub(super) fn allocate(len: u32) -> Option<Self> {
                let ptr = NonNull::new(rust_percpu_writer_kernel_aspace_allocator_allocate(len))?;
                Some(Self { ptr, len: len as usize })
            }

            pub(super) fn base(&self) -> NonNull<u8> {
                self.ptr
            }

            pub(super) fn as_slice_mut(&mut self) -> &mut [u8] {
                // SAFETY: By `FfiFreeOnDrop`'s safety invariant and `&mut self`, `self.ptr` points
                // to a live, uniquely owned, zero-initialized `self.len`-byte mapping.
                unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
            }
        }

        impl Drop for FfiFreeOnDrop {
            fn drop(&mut self) {
                // SAFETY: By `FfiFreeOnDrop`'s safety invariant, `self.ptr` was returned by the
                // C FFI allocator shim and `&mut self` in `Drop` guarantees no remaining accesses.
                unsafe {
                    rust_percpu_writer_kernel_aspace_allocator_free(self.ptr.as_ptr());
                }
            }
        }
    }

    use owned_alloc::{DeallocateOnDrop, FfiFreeOnDrop};

    /// Verifies `KernelAspaceAllocator`'s `kalloc::Allocator` contract across layout cases.
    #[test]
    fn test_kernel_aspace_allocator() {
        for align in [1, page::SIZE, page::SIZE * 2] {
            let zero_layout = unwrap_some!(Layout::from_size_align(0, align).ok());
            let block = unwrap_some!(KernelAspaceAllocator.allocate(zero_layout).ok());
            assert_eq!(block.len(), 0);
            assert_eq!(block.as_ptr().cast::<u8>().addr() % align, 0);
            // SAFETY: `block` was returned by `KernelAspaceAllocator::allocate` with `zero_layout`.
            unsafe {
                KernelAspaceAllocator.deallocate(block.cast::<u8>(), zero_layout);
            }

            let zeroed_block =
                unwrap_some!(KernelAspaceAllocator.allocate_zeroed(zero_layout).ok());
            assert_eq!(zeroed_block.len(), 0);
            assert_eq!(zeroed_block.as_ptr().cast::<u8>().addr() % align, 0);
            // SAFETY: `zeroed_block` was returned by `KernelAspaceAllocator::allocate_zeroed` with
            // `zero_layout`.
            unsafe {
                KernelAspaceAllocator.deallocate(zeroed_block.cast::<u8>(), zero_layout);
            }
        }

        let overaligned = unwrap_some!(Layout::from_size_align(64, page::SIZE * 2).ok());
        assert_true!(matches!(KernelAspaceAllocator.allocate(overaligned), Err(AllocError)));
        assert_true!(matches!(KernelAspaceAllocator.allocate_zeroed(overaligned), Err(AllocError)));

        const ALLOC_LEN: usize = 128;
        let layout = unwrap_some!(Layout::from_size_align(ALLOC_LEN, page::SIZE).ok());
        let mut alloc = unwrap_some!(DeallocateOnDrop::allocate(layout).ok());
        let base = alloc.base();

        assert_eq!(alloc.len(), ALLOC_LEN);
        assert_eq!(base.as_ptr().addr() % page::SIZE, 0);

        {
            let bytes = alloc.as_slice_mut();
            assert_true!(bytes.iter().all(|&b| b == 0));
            for (i, slot) in bytes.iter_mut().enumerate() {
                *slot = (i as u8) ^ 0x5A;
            }
        }

        let larger = unwrap_some!(Layout::from_size_align(ALLOC_LEN * 2, page::SIZE).ok());
        let smaller = unwrap_some!(Layout::from_size_align(ALLOC_LEN / 2, page::SIZE).ok());
        // SAFETY: `base` denotes a currently allocated block owned by `alloc` fitting `layout`,
        // with `larger.size() >= layout.size()` and `smaller.size() <= layout.size()`, and no
        // slice borrows of `alloc` are live.
        let (grow_res, shrink_res) = unsafe {
            (
                KernelAspaceAllocator.grow(base, layout, larger),
                KernelAspaceAllocator.shrink(base, layout, smaller),
            )
        };
        assert_true!(matches!(grow_res, Err(AllocError)));
        assert_true!(matches!(shrink_res, Err(AllocError)));

        for (i, &byte) in alloc.as_slice().iter().enumerate() {
            assert_eq!(byte, (i as u8) ^ 0x5A);
        }
    }

    /// Verifies C FFI allocator shims for zero-size, null-free, and non-zero allocations.
    #[test]
    fn test_kernel_aspace_allocator_ffi() {
        assert_null!(rust_percpu_writer_kernel_aspace_allocator_allocate(0));
        // SAFETY: Passing null is explicitly permitted as a no-op by
        // `rust_percpu_writer_kernel_aspace_allocator_free`'s `# Safety` contract.
        unsafe {
            rust_percpu_writer_kernel_aspace_allocator_free(ptr::null_mut());
        }

        const FFI_ALLOC_LEN: usize = 64;
        let mut alloc = unwrap_some!(FfiFreeOnDrop::allocate(FFI_ALLOC_LEN as u32));
        assert_eq!(alloc.base().as_ptr().addr() % page::SIZE, 0);

        let bytes = alloc.as_slice_mut();
        assert_true!(bytes.iter().all(|&b| b == 0));
        bytes[0] = 0xA5;
        bytes[FFI_ALLOC_LEN - 1] = 0x5A;
        assert_eq!(bytes[0], 0xA5);
        assert_eq!(bytes[FFI_ALLOC_LEN - 1], 0x5A);
    }
}
