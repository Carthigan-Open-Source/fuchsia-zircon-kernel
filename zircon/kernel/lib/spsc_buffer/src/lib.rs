// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![no_std]

use core::cell::UnsafeCell;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicU64, Ordering};
use core::{cmp, fmt, slice};
use kalloc::prelude::*;
use kalloc::{Allocator, Box, DefaultAllocator};
use zx_status::Status;

/// A simple convenience type used to hold the read and write pointers as separate values.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct RingPointers {
    read: u32,
    write: u32,
}

impl RingPointers {
    /// Constructs a new `RingPointers` with the given read and write offsets.
    const fn new(read: u32, write: u32) -> Self {
        Self { read, write }
    }

    /// Splits combined 64-bit pointers into individual read and write pointers.
    const fn from_combined(combined: u64) -> Self {
        Self::new((combined >> 32) as u32, combined as u32)
    }

    /// Combines read and write pointers into a single 64-bit value.
    const fn as_combined(&self) -> u64 {
        ((self.read as u64) << 32) | (self.write as u64)
    }

    /// Returns the amount of data available to read in the buffer.
    const fn available_data(&self) -> u32 {
        self.write.wrapping_sub(self.read)
    }
}

/// A wrapper around a slot of memory in the ring buffer.
///
/// A `Reservation` has a predetermined size determined by the size passed into `reserve`. Any
/// attempt to write more than this amount of data into the slot returns an error, and dropping an
/// uncommitted reservation triggers a debug assertion. This type provides a way for writers to
/// serialize data in place in the ring buffer without a temporary serialization buffer.
#[derive(Debug)]
pub struct Reservation<'a> {
    combined_pointers: &'a AtomicU64,
    storage_len: u32,
    initial_ring_pointers: RingPointers,
    region1: &'a mut [u8],
    region2: &'a mut [u8],
    write_offset: u32,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        debug_assert!(false, "Reservation dropped without being committed");
    }
}

impl Reservation<'_> {
    /// Writes the given data into this reservation.
    pub fn write(&mut self, data: &[u8]) -> Result<(), Status> {
        let mut bytes_to_copy = data.len();
        let mut region1_copy_amount = 0;
        let mut write_offset = self.write_offset as usize;

        let region1_len = self.region1.len();
        if write_offset < region1_len {
            let space_left_in_region1 = region1_len - write_offset;
            region1_copy_amount = cmp::min(bytes_to_copy, space_left_in_region1);

            self.region1[write_offset..write_offset + region1_copy_amount]
                .copy_from_slice(&data[..region1_copy_amount]);

            write_offset += region1_copy_amount;
            bytes_to_copy -= region1_copy_amount;
        }

        if bytes_to_copy > 0 {
            if write_offset < region1_len {
                return Err(Status::BAD_STATE);
            }
            let region2_len = self.region2.len();
            let region2_offset = write_offset - region1_len;
            if region2_len < region2_offset {
                return Err(Status::BAD_STATE);
            }
            if region2_len - region2_offset < bytes_to_copy {
                return Err(Status::BUFFER_TOO_SMALL);
            }

            self.region2[region2_offset..region2_offset + bytes_to_copy]
                .copy_from_slice(&data[region1_copy_amount..region1_copy_amount + bytes_to_copy]);

            write_offset += bytes_to_copy;
        }

        self.write_offset = write_offset as u32;
        Ok(())
    }

    /// Advances the write pointer of the associated SPSC buffer.
    ///
    /// This makes the written data visible to the reader, and thus can only be called once all
    /// writes have been completed and the reservation is fully written (preventing readers from
    /// exfiltrating stale data from any unwritten portion of the reserved range).
    pub fn commit(self) -> Result<(), Status> {
        let me = ManuallyDrop::new(self);
        let total_len =
            me.region1.len().checked_add(me.region2.len()).ok_or(Status::BAD_STATE)? as u32;
        if me.write_offset != total_len {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }

        advance_write_pointer(
            me.combined_pointers,
            me.storage_len,
            me.initial_ring_pointers,
            total_len,
        )
    }
}

/// A transactional, single-producer, single-consumer ring buffer.
///
/// The caller is responsible for ensuring that there is at most one reader and one writer; no
/// internal synchronization is provided to enforce single-producer or single-consumer exclusivity.
/// `Buffer<A>` is `Send` when `A: Send` and `Sync` when `A: Sync`; shared (`Sync`) access is
/// sound only because every ring-access method taking `&self` ([`Self::reserve_shared`],
/// [`Self::read`], [`Self::drain`]) is `unsafe` and requires callers to uphold single-producer /
/// single-consumer exclusivity.
///
/// Backing storage is allocated dynamically during construction. The requested size must be a
/// non-zero power of two not exceeding `MAX_STORAGE_SIZE` (2 GiB).
pub struct Buffer<A: Allocator = DefaultAllocator> {
    // Safety invariant: The upper 32 bits store `read` and the lower 32 bits store `write`. Both
    // 32-bit cursors increase monotonically and wrap at `u32::MAX` rather than at `size()` (so
    // `offset = ptr & (size() - 1)` relies on `size()` being a power of two <= `MAX_STORAGE_SIZE`,
    // i.e. 2^31). Under the single-producer / single-consumer contracts, `write.wrapping_sub(read)
    // <= size()`, and every byte in `[read .. write)` has been initialized and published with
    // `Ordering::Release`.
    combined_pointers: AtomicU64,
    // Safety invariant:
    // - `storage` has a power-of-two byte length in `1..=Self::MAX_STORAGE_SIZE as usize`,
    //   zero-initialized in `try_new_in` and never replaced or resized until `Buffer` is dropped.
    // - `self.storage` must not be dereferenced (`self.storage.len()` or `&*self.storage`) while a
    //   producer or consumer may be active, because `Box::deref` materializes `&[UnsafeCell<u8>]`
    //   over the entire `[0..size)` ring while a concurrent producer may hold `&mut [u8]` over a
    //   disjoint writable sub-range, violating Stacked/Tree Borrows. Always project via
    //   `Box::as_ptr(&self.storage)`, which does not materialize a reference. Its contract
    //   forbids writing through the pointer except inside an `UnsafeCell`, and the ring is
    //   `UnsafeCell` bytes, so writes through it are allowed.
    storage: Box<[UnsafeCell<u8>], A>,
}

// SAFETY: `combined_pointers` is an `AtomicU64`, `A: Sync`, and every `&self` method that reads
// or writes `storage` (`reserve_shared`, `read`, `drain`) is `unsafe` and requires callers to
// enforce single-producer / single-consumer exclusivity over disjoint sub-ranges via
// `Box::as_ptr(&self.storage)`.
unsafe impl<A: Allocator + Sync> Sync for Buffer<A> {}

impl<A: Allocator> fmt::Debug for Buffer<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer").field("size", &self.size()).finish_non_exhaustive()
    }
}

impl<A: Allocator> Buffer<A> {
    /// Maximum size of backing storage buffer (2 GiB).
    const MAX_STORAGE_SIZE: u32 = 1 << 31;

    /// Constructs a new `Buffer` with dynamically allocated backing storage of `size` bytes using
    /// `allocator`.
    pub fn try_new_in(size: u32, allocator: A) -> Result<Self, Status> {
        if size > Self::MAX_STORAGE_SIZE || !size.is_power_of_two() {
            return Err(Status::INVALID_ARGS);
        }

        let storage =
            Box::<[UnsafeCell<u8>], A>::try_new_zeroed_init_slice_in(size as usize, allocator)
                .map_err(|_| Status::NO_MEMORY)?;

        Ok(Self { combined_pointers: AtomicU64::new(0), storage })
    }

    /// Returns the size of the backing storage in bytes.
    #[inline]
    pub fn size(&self) -> u32 {
        Box::as_ptr(&self.storage).len() as u32
    }

    /// Returns an advisory snapshot of the number of committed unread bytes currently in the
    /// buffer.
    ///
    /// Because concurrent producers or consumers may advance the ring pointers immediately after
    /// this call, the returned count is only a point-in-time estimate (for example, to size a bulk
    /// pre-fault before reading).
    #[inline]
    pub fn available_bytes(&self) -> u32 {
        // `Relaxed` suffices because this returns only a point-in-time byte count without
        // dereferencing buffer storage.
        RingPointers::from_combined(self.combined_pointers.load(Ordering::Relaxed)).available_data()
    }

    /// Reserves a block of the given size in the buffer.
    ///
    /// Any data written into this block will not be visible to readers until
    /// [`Reservation::commit`] is called on the returned [`Reservation`].
    #[inline]
    pub fn reserve(&mut self, size: u32) -> Result<Reservation<'_>, Status> {
        // SAFETY: `&mut self` guarantees exclusive access to `self` for the entire lifetime of the
        // returned `Reservation`, so no concurrent producer or consumer can overlap with it.
        unsafe { self.reserve_shared(size) }
    }

    /// Reserves a block of the given size in the buffer via a shared reference.
    ///
    /// Any data written into this block will not be visible to readers until
    /// [`Reservation::commit`] is called on the returned [`Reservation`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-producer exclusivity holds on `self` from entry until the returned
    ///   [`Reservation`] is committed or dropped: no concurrent or reentrant call to
    ///   [`Self::reserve`] or [`Self::reserve_shared`] may overlap with this call or with the
    ///   lifetime of the returned [`Reservation`], and no previously returned [`Reservation`] for
    ///   `self` is live.
    /// - Any concurrent consumer on `self` upholds the single-consumer safety contract of
    ///   [`Self::read`] and [`Self::drain`] (at most one non-reentrant consumer operation at a
    ///   time).
    pub unsafe fn reserve_shared(&self, size: u32) -> Result<Reservation<'_>, Status> {
        if size == 0 || size > Self::MAX_STORAGE_SIZE {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        let raw = Box::as_ptr(&self.storage);
        let storage_len = raw.len() as u32;
        if size > storage_len {
            core::hint::cold_path();
            return Err(Status::NO_SPACE);
        }

        let initial_state = self.load_pointers();
        let available_space = self.available_space(initial_state);
        if available_space < size {
            return Err(Status::NO_SPACE);
        }

        let storage_ptr = raw.cast::<u8>().cast_mut();
        let write_offset = self.pointer_to_offset(initial_state.write);
        let ring_break_distance = storage_len - write_offset;
        let bytes_before_break = cmp::min(size, ring_break_distance);

        // SAFETY:
        // - `raw` was projected via `Box::as_ptr(&self.storage)`, which does not materialize a
        //   reference over `[0..raw.len())`, and points to a live, initialized allocation of
        //   `storage_len` bytes. `UnsafeCell<u8>` is `#[repr(transparent)]` over `u8`, and
        //   `Box::as_ptr` permits writes inside an `UnsafeCell`.
        // - `write_offset < storage_len` and `write_offset + bytes_before_break <= storage_len`,
        //   so the sub-slice lies within the single `storage` allocation.
        // - By `# Safety`, single-producer exclusivity prevents overlapping producer reservations,
        //   and any concurrent consumer obeys single-consumer exclusivity; `available_space >=
        //   size` (loaded with `Ordering::Acquire`, synchronizing with `advance_read_pointer`'s
        //   `Ordering::Release`) ensures `[write_offset..write_offset + bytes_before_break)` is
        //   disjoint from all unread consumer bytes until `commit` publishes the write.
        let region1 = unsafe {
            slice::from_raw_parts_mut(
                storage_ptr.add(write_offset as usize),
                bytes_before_break as usize,
            )
        };

        let region2 = if bytes_before_break < size {
            let region2_len = size - bytes_before_break;
            // SAFETY: As above; `bytes_before_break == ring_break_distance` and
            // `size <= available_space <= storage_len`, so `region2_len <= write_offset`, keeping
            // `[0..region2_len)` in-bounds and disjoint from both `region1` and unread consumer
            // bytes.
            unsafe { slice::from_raw_parts_mut(storage_ptr, region2_len as usize) }
        } else {
            &mut []
        };

        Ok(Reservation {
            combined_pointers: &self.combined_pointers,
            storage_len,
            initial_ring_pointers: initial_state,
            region1,
            region2,
            write_offset: 0,
        })
    }

    /// Copies up to `len` bytes out of the buffer using the provided `copy_fn`.
    ///
    /// The copy function has the signature `copy_fn(offset: u32, src: &[u8]) -> Result<(), Status>`
    /// and may be invoked up to twice (when unread data wraps around the end of the ring).
    ///
    /// Returns the number of bytes read on success. If `copy_fn` returns an error, that error is
    /// propagated without advancing the read pointer, leaving all bytes available for subsequent
    /// reads; note that `copy_fn` may already have processed a prefix (the first region) before
    /// returning an error on the second invocation, and those bytes remain unread.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-consumer exclusivity holds on `self`: no concurrent [`Self::read`] or
    ///   [`Self::drain`] call on `self` may overlap with this call, and `copy_fn` must not
    ///   reentrantly invoke [`Self::read`] or [`Self::drain`] on `self`.
    /// - Any concurrent producer on `self` upholds the single-producer safety contract of
    ///   [`Self::reserve_shared`].
    pub unsafe fn read<F>(&self, mut copy_fn: F, len: u32) -> Result<u32, Status>
    where
        F: FnMut(u32, &[u8]) -> Result<(), Status>,
    {
        if len > Self::MAX_STORAGE_SIZE {
            return Err(Status::INVALID_ARGS);
        }
        if len == 0 {
            return Ok(0);
        }

        let initial_state = self.load_pointers();
        let available_data = initial_state.available_data();
        if available_data == 0 {
            return Ok(0);
        }

        let raw = Box::as_ptr(&self.storage);
        let storage_size = raw.len();
        let storage_ptr = raw.cast::<u8>();
        let amount_to_copy = cmp::min(available_data, len) as usize;
        let read_offset = self.pointer_to_offset(initial_state.read) as usize;
        let ring_break_distance = storage_size - read_offset;
        let bytes_before_break = cmp::min(amount_to_copy, ring_break_distance);

        // SAFETY:
        // - `raw` was projected via `Box::as_ptr(&self.storage)`, which does not materialize a
        //   reference over `[0..storage_size)`, and points to a live, initialized allocation of
        //   `storage_size` bytes. `UnsafeCell<u8>` is `#[repr(transparent)]` over `u8`, so
        //   casting `raw` to `*const u8` preserves element layout for read-only slicing.
        // - `read_offset < storage_size` and `read_offset + bytes_before_break <= storage_size`.
        // - By `# Safety`, single-consumer exclusivity holds (including across `copy_fn`) and any
        //   concurrent producer obeys `reserve_shared`; `amount_to_copy <= available_data` (loaded
        //   with `Ordering::Acquire`, synchronizing with `advance_write_pointer`'s
        //   `Ordering::Release`) ensures `[read_offset..read_offset + bytes_before_break)` has
        //   been committed by the producer and remains disjoint from any concurrent producer
        //   `&mut [u8]` until `advance_read_pointer` releases it below.
        let slice1 =
            unsafe { slice::from_raw_parts(storage_ptr.add(read_offset), bytes_before_break) };
        copy_fn(0, slice1)?;

        if bytes_before_break < amount_to_copy {
            let bytes_after_break = amount_to_copy - bytes_before_break;
            // SAFETY: As above; `amount_to_copy <= available_data <= storage_size` and
            // `bytes_before_break == ring_break_distance`, so `bytes_after_break <= read_offset <
            // storage_size`, and `[0..bytes_after_break)` is committed and disjoint from any
            // concurrent producer reservation until `advance_read_pointer` runs below.
            let slice2 = unsafe { slice::from_raw_parts(storage_ptr, bytes_after_break) };
            copy_fn(bytes_before_break as u32, slice2)?;
        }

        self.advance_read_pointer(initial_state, amount_to_copy as u32)?;
        Ok(amount_to_copy as u32)
    }

    /// Empties the contents of the buffer by advancing the read pointer past all currently
    /// committed bytes.
    ///
    /// If a write is concurrently in progress, the result is non-deterministic (the buffer may be
    /// emptied only up to the start of the in-flight write); callers requiring a deterministically
    /// empty buffer must also synchronize with the producer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Single-consumer exclusivity holds on `self`: no concurrent or reentrant [`Self::read`] or
    ///   [`Self::drain`] call on `self` may overlap with this call (otherwise advancing the read
    ///   pointer could release bytes still borrowed by an in-progress `read` back to a concurrent
    ///   producer).
    /// - Any concurrent producer on `self` upholds the single-producer safety contract of
    ///   [`Self::reserve_shared`].
    pub unsafe fn drain(&self) -> Result<(), Status> {
        let initial_state = self.load_pointers();
        let available_data = initial_state.available_data();
        if available_data == 0 {
            return Ok(());
        }
        self.advance_read_pointer(initial_state, available_data)
    }

    /// Converts a 32-bit read or write cursor into a ring buffer byte offset.
    ///
    /// Because `size()` is guaranteed to be a power of two, `pointer % size()` is equivalent to
    /// `pointer & (size() - 1)`.
    #[inline]
    fn pointer_to_offset(&self, pointer: u32) -> u32 {
        let storage_len = self.size();
        pointer & (storage_len - 1)
    }

    /// Returns the remaining available space in the buffer.
    #[inline]
    fn available_space(&self, pointers: RingPointers) -> u32 {
        self.size().wrapping_sub(pointers.available_data())
    }

    /// Loads the current values of the read and write pointers.
    fn load_pointers(&self) -> RingPointers {
        let combined = self.combined_pointers.load(Ordering::Acquire);
        RingPointers::from_combined(combined)
    }

    /// Adds `delta` to the read half of `combined_pointers`.
    ///
    /// Because both pointers live in a single 64-bit atomic, we use a compare-and-exchange loop to
    /// preserve concurrent updates to the write half while verifying that no concurrent read
    /// occurred. `Ordering::Release` synchronizes with the `Ordering::Acquire` load in
    /// `load_pointers`, ensuring all consumer reads complete before space is reused by a producer.
    fn advance_read_pointer(&self, initial: RingPointers, delta: u32) -> Result<(), Status> {
        if delta > initial.available_data() {
            return Err(Status::INVALID_ARGS);
        }

        let target_read = initial.read.wrapping_add(delta);
        let mut starting_pointers = initial.as_combined();
        let mut target_pointers = RingPointers::new(target_read, initial.write).as_combined();

        loop {
            match self.combined_pointers.compare_exchange_weak(
                starting_pointers,
                target_pointers,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed_combined) => {
                    starting_pointers = observed_combined;
                    let observed = RingPointers::from_combined(observed_combined);
                    debug_assert_eq!(
                        observed.read, initial.read,
                        "potential concurrent read detected; expected read pointer {}, got {}",
                        initial.read, observed.read
                    );
                    target_pointers = RingPointers::new(target_read, observed.write).as_combined();
                }
            }
        }
        Ok(())
    }
}

/// Adds `delta` to the write half of `combined_pointers`.
///
/// Because both pointers live in a single 64-bit atomic, we use a compare-and-exchange loop to
/// preserve concurrent updates to the read half while verifying that no concurrent write occurred.
/// `Ordering::Release` synchronizes with the `Ordering::Acquire` load in `load_pointers`, ensuring
/// all written payload bytes are visible before a consumer observes the updated write pointer.
fn advance_write_pointer(
    combined_pointers: &AtomicU64,
    storage_len: u32,
    initial: RingPointers,
    delta: u32,
) -> Result<(), Status> {
    let available_data = initial.available_data();
    if delta > storage_len.checked_sub(available_data).ok_or(Status::INVALID_ARGS)? {
        return Err(Status::INVALID_ARGS);
    }

    let target_write = initial.write.wrapping_add(delta);
    let mut starting_pointers = initial.as_combined();
    let mut target_pointers = RingPointers::new(initial.read, target_write).as_combined();

    loop {
        match combined_pointers.compare_exchange_weak(
            starting_pointers,
            target_pointers,
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed_combined) => {
                starting_pointers = observed_combined;
                let observed = RingPointers::from_combined(observed_combined);
                debug_assert_eq!(
                    observed.write, initial.write,
                    "potential concurrent write detected; expected write pointer {}, got {}",
                    initial.write, observed.write
                );
                target_pointers = RingPointers::new(observed.read, target_write).as_combined();
            }
        }
    }
    Ok(())
}

impl Buffer<DefaultAllocator> {
    /// Constructs a new `Buffer` with dynamically allocated backing storage of `size` bytes using
    /// the default allocator.
    pub fn try_new(size: u32) -> Result<Self, Status> {
        Self::try_new_in(size, DefaultAllocator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalloc::NoOpAllocator;

    #[test]
    fn test_buffer_sync_when_allocator_sync() {
        fn assert_sync<T: Sync>() {}
        assert_sync::<Buffer<NoOpAllocator>>();
    }

    #[test]
    fn test_ring_pointers_from_combined() {
        struct TestCase {
            combined_pointers: u64,
            expected: RingPointers,
        }
        let test_cases = [
            TestCase {
                combined_pointers: 0x01320087_01005382,
                expected: RingPointers::new(0x1320087, 0x1005382),
            },
            TestCase { combined_pointers: 0, expected: RingPointers::new(0, 0) },
            TestCase {
                combined_pointers: 0xFFFFFFFF_00004587,
                expected: RingPointers::new(0xFFFFFFFF, 0x4587),
            },
            TestCase {
                combined_pointers: 0x00004587_FFFFFFFF,
                expected: RingPointers::new(0x4587, 0xFFFFFFFF),
            },
        ];

        for tc in &test_cases {
            let actual = RingPointers::from_combined(tc.combined_pointers);
            assert_eq!(tc.expected, actual);
        }
    }

    #[test]
    fn test_ring_pointers_as_combined() {
        struct TestCase {
            pointers: RingPointers,
            combined: u64,
        }
        let test_cases = [
            TestCase {
                pointers: RingPointers::new(0x1320087, 0x1005382),
                combined: 0x01320087_01005382,
            },
            TestCase { pointers: RingPointers::new(0, 0), combined: 0 },
            TestCase {
                pointers: RingPointers::new(0xFFFFFFFF, 0x123),
                combined: 0xFFFFFFFF_00000123,
            },
            TestCase {
                pointers: RingPointers::new(0x123, 0xFFFFFFFF),
                combined: 0x00000123_FFFFFFFF,
            },
        ];

        for tc in &test_cases {
            let actual = tc.pointers.as_combined();
            assert_eq!(tc.combined, actual);
        }
    }

    #[test]
    fn test_available_space() {
        struct TestCase {
            pointers: RingPointers,
            buffer_size: u32,
            expected: u32,
        }
        let test_cases = [
            TestCase { pointers: RingPointers::new(0, 0), buffer_size: 16, expected: 16 },
            TestCase { pointers: RingPointers::new(3, 3), buffer_size: 16, expected: 16 },
            TestCase { pointers: RingPointers::new(3, 7), buffer_size: 16, expected: 12 },
            TestCase { pointers: RingPointers::new(0xFFFFFFFC, 3), buffer_size: 16, expected: 9 },
            TestCase { pointers: RingPointers::new(0, 16), buffer_size: 16, expected: 0 },
        ];

        for tc in &test_cases {
            let buffer = Buffer::try_new(tc.buffer_size).unwrap();
            let actual = buffer.available_space(tc.pointers);
            assert_eq!(tc.expected, actual);
        }
    }

    #[test]
    fn test_ring_pointers_available_data() {
        struct TestCase {
            pointers: RingPointers,
            expected: u32,
        }
        let test_cases = [
            TestCase { pointers: RingPointers::new(0, 0), expected: 0 },
            TestCase { pointers: RingPointers::new(3, 3), expected: 0 },
            TestCase { pointers: RingPointers::new(3, 7), expected: 4 },
            TestCase { pointers: RingPointers::new(0, 16), expected: 16 },
            TestCase { pointers: RingPointers::new(0xFFFFFFFC, 3), expected: 7 },
        ];

        for tc in &test_cases {
            let actual = tc.pointers.available_data();
            assert_eq!(tc.expected, actual);
        }
    }

    #[test]
    fn test_advance_read_pointer() {
        struct TestCase {
            initial_pointers: RingPointers,
            buffer_size: u32,
            delta: u32,
            expected: u64,
        }
        let test_cases = [
            TestCase {
                initial_pointers: RingPointers::new(1, 6),
                buffer_size: 16,
                delta: 4,
                expected: 0x5_00000006,
            },
            TestCase {
                initial_pointers: RingPointers::new(0, 16),
                buffer_size: 16,
                delta: 16,
                expected: 0x10_00000010,
            },
            TestCase {
                initial_pointers: RingPointers::new(0xFFFFFFFC, 12),
                buffer_size: 16,
                delta: 5,
                expected: 0x1_0000000C,
            },
        ];

        for tc in &test_cases {
            let buffer = Buffer::try_new(tc.buffer_size).unwrap();

            let initial = tc.initial_pointers.as_combined();
            buffer.combined_pointers.store(initial, Ordering::Release);

            buffer.advance_read_pointer(tc.initial_pointers, tc.delta).unwrap();
            let actual = buffer.combined_pointers.load(Ordering::Acquire);
            assert_eq!(tc.expected, actual);
        }
    }

    #[test]
    fn test_advance_write_pointer() {
        struct TestCase {
            initial_pointers: RingPointers,
            buffer_size: u32,
            delta: u32,
            expected: u64,
        }
        let test_cases = [
            TestCase {
                initial_pointers: RingPointers::new(7, 9),
                buffer_size: 16,
                delta: 4,
                expected: 0x7_0000000D,
            },
            TestCase {
                initial_pointers: RingPointers::new(0, 0),
                buffer_size: 16,
                delta: 16,
                expected: 0x10,
            },
            TestCase {
                initial_pointers: RingPointers::new(0xFFFFFFF1, 0xFFFFFFFC),
                buffer_size: 16,
                delta: 5,
                expected: 0xFFFFFFF100000001,
            },
        ];

        for tc in &test_cases {
            let buffer = Buffer::try_new(tc.buffer_size).unwrap();

            let initial = tc.initial_pointers.as_combined();
            buffer.combined_pointers.store(initial, Ordering::Release);

            advance_write_pointer(
                &buffer.combined_pointers,
                buffer.size(),
                tc.initial_pointers,
                tc.delta,
            )
            .unwrap();
            let actual = buffer.combined_pointers.load(Ordering::Acquire);
            assert_eq!(tc.expected, actual);
        }
    }

    #[test]
    fn test_try_new() {
        assert_eq!(Buffer::try_new(256).unwrap().size(), 256);
        assert_eq!(Buffer::try_new(0).err(), Some(Status::INVALID_ARGS));
        assert_eq!(Buffer::try_new(u32::MAX).err(), Some(Status::INVALID_ARGS));
        assert_eq!(Buffer::try_new(100).err(), Some(Status::INVALID_ARGS));
        assert_eq!(Buffer::try_new_in(256, NoOpAllocator).err(), Some(Status::NO_MEMORY));
    }

    #[test]
    fn test_read_write_single_threaded() {
        const STORAGE_SIZE: usize = 256;
        let mut src = [0u8; STORAGE_SIZE];
        for (i, byte) in src.iter_mut().enumerate() {
            *byte = (i * 17 + 5) as u8;
        }

        struct TestCase {
            write_size: u32,
            read_size: u32,
            expected_read_size: u32,
            expected_reserve_status: Result<(), Status>,
            expected_read_status: Result<(), Status>,
            initial_pointers: RingPointers,
            use_copy_out_err_fn: bool,
        }

        let test_cases = [
            TestCase {
                write_size: (STORAGE_SIZE / 2) as u32,
                read_size: (STORAGE_SIZE / 2) as u32,
                expected_read_size: (STORAGE_SIZE / 2) as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0, 0),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: (STORAGE_SIZE / 2) as u32,
                read_size: (STORAGE_SIZE / 4) as u32,
                expected_read_size: (STORAGE_SIZE / 4) as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0, 0),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: STORAGE_SIZE as u32,
                read_size: STORAGE_SIZE as u32,
                expected_read_size: STORAGE_SIZE as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0, 0),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: (STORAGE_SIZE / 4) as u32,
                read_size: (STORAGE_SIZE / 2) as u32,
                expected_read_size: (STORAGE_SIZE / 4) as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0, 0),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: STORAGE_SIZE as u32,
                read_size: STORAGE_SIZE as u32,
                expected_read_size: STORAGE_SIZE as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(
                    (STORAGE_SIZE / 2) as u32,
                    (STORAGE_SIZE / 2) as u32,
                ),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: STORAGE_SIZE as u32,
                read_size: STORAGE_SIZE as u32,
                expected_read_size: STORAGE_SIZE as u32,
                expected_reserve_status: Ok(()),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0xFFFFFFFA, 0xFFFFFFFA),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: 64,
                read_size: 0,
                expected_read_size: 0,
                expected_reserve_status: Err(Status::NO_SPACE),
                expected_read_status: Ok(()),
                initial_pointers: RingPointers::new(0, (STORAGE_SIZE - 48) as u32),
                use_copy_out_err_fn: false,
            },
            TestCase {
                write_size: STORAGE_SIZE as u32,
                read_size: (STORAGE_SIZE / 2) as u32,
                expected_read_size: 0,
                expected_reserve_status: Ok(()),
                expected_read_status: Err(Status::BAD_STATE),
                initial_pointers: RingPointers::new(0, 0),
                use_copy_out_err_fn: true,
            },
        ];

        for tc in &test_cases {
            let mut dst = [0u8; STORAGE_SIZE];
            let mut spsc = Buffer::try_new(STORAGE_SIZE as u32).unwrap();

            let starting_pointers = tc.initial_pointers.as_combined();
            spsc.combined_pointers.store(starting_pointers, Ordering::Release);

            let reservation = spsc.reserve(tc.write_size);
            if let Err(e) = &tc.expected_reserve_status {
                match reservation {
                    Err(actual_err) => assert_eq!(actual_err, *e),
                    Ok(_) => panic!("expected reserve to fail with {:?}, but it succeeded", e),
                }
                continue;
            }
            let mut reservation = reservation.unwrap();

            reservation.write(&src[..tc.write_size as usize]).unwrap();
            reservation.commit().unwrap();

            let copy_out_fn = |offset: u32, src_slice: &[u8]| -> Result<(), Status> {
                let offset = offset as usize;
                assert!(offset + src_slice.len() <= dst.len());
                dst[offset..offset + src_slice.len()].copy_from_slice(src_slice);
                Ok(())
            };

            let copy_out_err_fn =
                |_offset: u32, _src_slice: &[u8]| -> Result<(), Status> { Err(Status::BAD_STATE) };

            let read_result = if tc.use_copy_out_err_fn {
                // SAFETY: `spsc` is owned exclusively on the current thread with no active
                // producer reservation, and `copy_out_err_fn` does not reenter `spsc`.
                unsafe { spsc.read(copy_out_err_fn, tc.read_size) }
            } else {
                // SAFETY: `spsc` is owned exclusively on the current thread with no active
                // producer reservation, and `copy_out_fn` only copies into `dst`.
                unsafe { spsc.read(copy_out_fn, tc.read_size) }
            };

            if let Err(e) = &tc.expected_read_status {
                assert_eq!(read_result.unwrap_err(), *e);
                assert_eq!(spsc.load_pointers().available_data(), tc.write_size);
                continue;
            }

            let read_bytes = read_result.unwrap();
            assert_eq!(read_bytes, tc.expected_read_size);
            assert_eq!(
                &dst[..tc.expected_read_size as usize],
                &src[..tc.expected_read_size as usize]
            );
        }
    }

    /// Test that reading zero bytes from a non-empty buffer returns zero without invoking `copy_fn`
    /// or advancing the read pointer.
    #[test]
    fn test_read_zero_length() {
        const STORAGE_SIZE: u32 = 64;
        const WRITE_SIZE: u32 = STORAGE_SIZE / 2;
        let mut src = [0u8; WRITE_SIZE as usize];
        for (i, byte) in src.iter_mut().enumerate() {
            *byte = i as u8;
        }

        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();
        let mut reservation = spsc.reserve(WRITE_SIZE).unwrap();
        reservation.write(&src).unwrap();
        reservation.commit().unwrap();
        assert_eq!(spsc.load_pointers().available_data(), WRITE_SIZE);

        let mut copy_fn_called = false;
        let copy_fn = |_: u32, _: &[u8]| -> Result<(), Status> {
            copy_fn_called = true;
            Err(Status::BAD_STATE)
        };

        // SAFETY: `spsc` is owned exclusively on the current thread with no active reservation,
        // and `copy_fn` does not reenter `spsc`.
        let zero_read = unsafe { spsc.read(copy_fn, 0) };
        assert_eq!(zero_read, Ok(0));
        assert!(!copy_fn_called);
        assert_eq!(spsc.load_pointers().available_data(), WRITE_SIZE);

        // Verify all written data remains intact for a subsequent non-zero read.
        let mut dst = [0u8; WRITE_SIZE as usize];
        let read_out_fn = |offset: u32, data: &[u8]| -> Result<(), Status> {
            let start = offset as usize;
            assert!(start + data.len() <= dst.len());
            dst[start..start + data.len()].copy_from_slice(data);
            Ok(())
        };
        // SAFETY: `spsc` is owned exclusively on the current thread with no active reservation,
        // and `read_out_fn` only copies into stack-local `dst`.
        let full_read = unsafe { spsc.read(read_out_fn, WRITE_SIZE) };
        assert_eq!(full_read, Ok(WRITE_SIZE));
        assert_eq!(spsc.load_pointers().available_data(), 0);
        assert_eq!(dst, src);
    }

    #[test]
    fn test_drain() {
        const STORAGE_SIZE: u32 = 256;
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();

        let mut reservation = spsc.reserve(STORAGE_SIZE / 2).unwrap();
        let write_data = [b'f'; (STORAGE_SIZE / 2) as usize];
        reservation.write(&write_data).unwrap();
        reservation.commit().unwrap();

        assert_eq!(spsc.load_pointers().available_data(), STORAGE_SIZE / 2);

        // SAFETY: `spsc` is owned exclusively on the current thread with no concurrent reader or
        // active reservation.
        unsafe { spsc.drain().unwrap() };
        assert_eq!(spsc.load_pointers().available_data(), 0);
    }

    #[test]
    fn test_commit_error() {
        const STORAGE_SIZE: u32 = 256;
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();

        let mut reservation = spsc.reserve(STORAGE_SIZE / 2).unwrap();
        // Write fewer bytes than reserved.
        let write_data = [b'f'; (STORAGE_SIZE / 2) as usize - 1];
        reservation.write(&write_data).unwrap();
        assert_eq!(reservation.commit(), Err(Status::BAD_STATE));
    }

    #[test]
    fn test_write_error() {
        const STORAGE_SIZE: u32 = 256;
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();

        let mut reservation = spsc.reserve(STORAGE_SIZE / 2).unwrap();
        // Write more bytes than reserved.
        let write_data = [b'f'; (STORAGE_SIZE / 2) as usize + 1];
        assert_eq!(reservation.write(&write_data), Err(Status::BUFFER_TOO_SMALL));
        assert_eq!(reservation.commit(), Err(Status::BAD_STATE));
    }

    #[test]
    fn test_reserve_zero() {
        const STORAGE_SIZE: u32 = 256;
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();
        match spsc.reserve(0) {
            Err(e) => assert_eq!(e, Status::INVALID_ARGS),
            Ok(_) => panic!("reserve(0) should fail with INVALID_ARGS"),
        }
    }

    #[test]
    fn test_reserve_too_large() {
        const STORAGE_SIZE: u32 = 256;
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();
        match spsc.reserve(u32::MAX) {
            Err(e) => assert_eq!(e, Status::INVALID_ARGS),
            Ok(_) => panic!("reserve(u32::MAX) should fail with INVALID_ARGS"),
        }
    }

    #[test]
    fn test_reserve_at_break() {
        const STORAGE_SIZE: u32 = 16;
        // read raw = 3, write raw = 15
        // write_offset = 15 & 15 = 15 (distance to end is 1 byte)
        // available data = 15 - 3 = 12 bytes
        // available space = 16 - 12 = 4 bytes
        let mut spsc = Buffer::try_new(STORAGE_SIZE).unwrap();
        spsc.combined_pointers.store((3u64 << 32) | 15u64, Ordering::Release);

        let mut reservation = spsc.reserve(4).unwrap();
        assert_eq!(reservation.region1.len(), 1);
        assert_eq!(reservation.region2.len(), 3);

        let data = [1, 2, 3, 4];
        reservation.write(&data).unwrap();
        reservation.commit().unwrap();

        let ring = &mut *spsc.storage;
        assert_eq!(*ring[15].get_mut(), 1);
        assert_eq!(*ring[0].get_mut(), 2);
        assert_eq!(*ring[1].get_mut(), 3);
        assert_eq!(*ring[2].get_mut(), 4);
    }

    #[test]
    fn test_available_bytes() {
        const STORAGE_SIZE: u32 = 64;
        let spsc = Buffer::try_new(STORAGE_SIZE).unwrap();
        assert_eq!(spsc.available_bytes(), 0);

        // SAFETY: `spsc` is owned exclusively on the current thread with no prior or overlapping
        // `Reservation` until `res` is committed below, and no overlapping `read` or `drain`.
        let mut res = unsafe { spsc.reserve_shared(24) }.unwrap();
        res.write(&[0xAB; 24]).unwrap();
        // Uncommitted reservations are not yet visible to readers.
        assert_eq!(spsc.available_bytes(), 0);
        res.commit().unwrap();
        assert_eq!(spsc.available_bytes(), 24);

        // SAFETY: `spsc` is owned exclusively on the current thread with no active `Reservation`,
        // no concurrent `read` or `drain`, and the callback does not reenter `spsc`.
        assert_eq!(unsafe { spsc.read(|_, _| Ok(()), 8) }, Ok(8));
        assert_eq!(spsc.available_bytes(), 16);

        // Filling the remaining capacity wraps across the ring break so `read_offset == write_offset`
        // while the buffer is completely full (`STORAGE_SIZE`).
        let remaining = STORAGE_SIZE - 16;
        // SAFETY: `spsc` is owned exclusively on the current thread with no prior or overlapping
        // `Reservation` until `res` is committed below, and no overlapping `read` or `drain`.
        let mut res = unsafe { spsc.reserve_shared(remaining) }.unwrap();
        res.write(&[0xCD; (STORAGE_SIZE - 16) as usize]).unwrap();
        assert_eq!(spsc.available_bytes(), 16);
        res.commit().unwrap();
        assert_eq!(spsc.available_bytes(), STORAGE_SIZE);

        // Wrapped 32-bit cursors across `u32::MAX` still report the exact byte count.
        spsc.combined_pointers
            .store(RingPointers::new(0xFFFF_FFF4, 0x0000_0008).as_combined(), Ordering::Release);
        assert_eq!(spsc.available_bytes(), 20);

        // SAFETY: `spsc` is owned exclusively on the current thread with no active `Reservation`
        // and no concurrent or reentrant `read` or `drain`.
        unsafe { spsc.drain() }.unwrap();
        assert_eq!(spsc.available_bytes(), 0);
    }
}
