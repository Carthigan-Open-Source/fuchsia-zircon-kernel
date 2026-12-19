// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! SMMUv3 utility types: [`StreamIdSet`] (the set of StreamIDs named by a BTI ID) and
//! [`LogLimiter`] (token-bucket rate limiter for unowned-stream event logging).

use zx_status::Status;

pub(super) use crate::arm_smmu::common::utils::poll_until;
#[cfg(not(is_kernel))]
pub(super) use crate::arm_smmu::common::utils::{POLL_SPIN_NS, POLL_TIMEOUT_NS};

/// The largest number of StreamID bits this driver supports. StreamIDs at or above
/// `1 << MAX_STREAM_ID_BITS` are rejected when a BTI is created, and aborted by the hardware.
///
/// Raising this costs a larger physically contiguous level 1 stream table: with 4 KiB
/// second-level tables, the level 1 table needs `2^(bits - 6)` 8-byte descriptors.
pub const MAX_STREAM_ID_BITS: u32 = 16;

/// The largest number of bits which may be set in the mask of a [`StreamIdSet`].
pub const MAX_STREAM_MASK_BITS: u32 = 6;

/// The largest number of StreamIDs one BTI may own.
pub const MAX_STREAMS_PER_BTI: usize = 1 << MAX_STREAM_MASK_BITS;

/// The set of StreamIDs owned by one BTI, encoded as `(mask << 32) | id`.
///
/// This is the 32-bit analog of SMMUv2's `SmrValue`. A StreamID is in the set if it equals `id`
/// in every bit position where `mask` is zero. SMMUv3 has no masked matching in hardware (a
/// stream table is indexed by StreamID), so the driver gives each StreamID of the set its own
/// stream table entry; the mask is only a compact way for a caller to name them.
///
/// The `id` is stored with its masked bits cleared, so two sets are equal exactly when they hold
/// the same StreamIDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamIdSet {
    id: u32,
    mask: u32,
}

impl StreamIdSet {
    /// Constructs the set holding the single StreamID `id`.
    #[inline]
    pub const fn single(id: u32) -> Self {
        Self { id, mask: 0 }
    }

    /// Constructs a set from `id` and `mask` without checking them against any limit. Bits of
    /// `id` covered by `mask` are ignored.
    #[inline]
    pub const fn new(id: u32, mask: u32) -> Self {
        Self { id: id & !mask, mask }
    }

    /// Decodes a BTI ID (`(mask << 32) | id`) for an SMMU with `sid_bits` usable StreamID bits.
    ///
    /// Masked bits in `id` (`id & mask`) are cleared so the resulting set uses the canonical
    /// `(mask << 32) | (id & !mask)` encoding (unlike SMMUv2's `SmrValue`, which preserves masked
    /// `id` bits to round-trip the caller's `bti_id`).
    ///
    /// Fails with `INVALID_ARGS` if the ID or mask has a bit set at or above `sid_bits`, and
    /// with `NOT_SUPPORTED` if the mask selects more than [`MAX_STREAMS_PER_BTI`] StreamIDs.
    pub fn from_bti_id(bti_id: u64, sid_bits: u32) -> Result<Self, Status> {
        let id = bti_id as u32;
        let mask = (bti_id >> 32) as u32;
        let valid: u32 = if sid_bits >= 32 { u32::MAX } else { (1u32 << sid_bits) - 1 };
        if ((id | mask) & !valid) != 0 {
            return Err(Status::INVALID_ARGS);
        }
        if mask.count_ones() > MAX_STREAM_MASK_BITS {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(Self::new(id, mask))
    }

    /// Returns the canonical BTI ID encoding of this set, `(mask << 32) | (id & !mask)`.
    ///
    /// Masked bits in `id` are always zero, unlike SMMUv2's `SmrValue` which preserves them.
    #[inline]
    pub const fn value(&self) -> u64 {
        ((self.mask as u64) << 32) | (self.id as u64)
    }

    /// Returns the StreamID bits common to every member (masked bits are zero).
    #[inline]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Returns the mask of StreamID bits which are not compared.
    #[inline]
    pub const fn mask(&self) -> u32 {
        self.mask
    }

    /// Returns the number of StreamIDs in the set.
    #[inline]
    pub const fn num_streams(&self) -> usize {
        1usize << self.mask.count_ones()
    }

    /// Returns `true` if `stream_id` is in the set.
    #[inline]
    pub const fn contains(&self, stream_id: u32) -> bool {
        (stream_id & !self.mask) == self.id
    }

    /// Returns `true` if this set and `other` have a StreamID in common.
    #[inline]
    pub const fn intersects(&self, other: Self) -> bool {
        let compared = !(self.mask | other.mask);
        (self.id & compared) == (other.id & compared)
    }

    /// Returns an iterator over the StreamIDs in the set, in increasing order.
    #[inline]
    pub const fn iter(&self) -> StreamIdSetIter {
        StreamIdSetIter { set: *self, next_subset: Some(0) }
    }
}

/// Iterator over the StreamIDs of a [`StreamIdSet`].
#[derive(Clone, Copy, Debug)]
pub struct StreamIdSetIter {
    set: StreamIdSet,
    // The next combination of masked bits to yield, or `None` when exhausted.
    next_subset: Option<u32>,
}

impl Iterator for StreamIdSetIter {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let subset = self.next_subset?;
        let mask = self.set.mask;
        // Step to the next subset of `mask` in increasing numeric order: adding one with every
        // non-mask bit forced to 1 carries through the gaps between mask bits.
        let stepped = (subset | !mask).wrapping_add(1) & mask;
        self.next_subset = if stepped == 0 { None } else { Some(stepped) };
        Some(self.set.id | subset)
    }
}

impl IntoIterator for StreamIdSet {
    type Item = u32;
    type IntoIter = StreamIdSetIter;

    #[inline]
    fn into_iter(self) -> StreamIdSetIter {
        self.iter()
    }
}

/// A limit on how often something is logged: a burst of [`LogLimiter::BURST`] messages at any
/// rate, and one per [`LogLimiter::INTERVAL_NS`] after that. The allowance builds back up, one
/// message per interval, while it is not being used.
///
/// It is a token bucket worked out from the time of each call, so it needs no timer.
#[derive(Debug)]
pub struct LogLimiter {
    tokens: u32,
    // The time up to which `tokens` has been topped up, or `None` before the first call.
    filled_to_ns: Option<i64>,
    suppressed: u64,
}

impl Default for LogLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl LogLimiter {
    /// How many messages may be logged in quick succession.
    pub const BURST: u32 = 100;
    /// How long it takes to earn one more.
    pub const INTERVAL_NS: i64 = 1_000_000_000;

    /// Constructs a limiter with its whole burst available.
    pub const fn new() -> Self {
        Self { tokens: Self::BURST, filled_to_ns: None, suppressed: 0 }
    }

    /// Asks to log one message at time `now_ns`. Returns `None` if it must be dropped, and
    /// otherwise the number of messages dropped since the last one which was allowed.
    #[must_use]
    pub fn allow(&mut self, now_ns: i64) -> Option<u64> {
        let filled_to_ns = *self.filled_to_ns.get_or_insert(now_ns);
        let earned = now_ns.saturating_sub(filled_to_ns) / Self::INTERVAL_NS;
        if earned > 0 {
            let room = (Self::BURST - self.tokens) as i64;
            if earned >= room {
                // Full again. Time spent full earns nothing more.
                self.tokens = Self::BURST;
                self.filled_to_ns = Some(now_ns);
            } else {
                self.tokens += earned as u32;
                self.filled_to_ns = Some(filled_to_ns + earned * Self::INTERVAL_NS);
            }
        }
        if self.tokens == 0 {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.tokens -= 1;
        Some(core::mem::take(&mut self.suppressed))
    }
}
