// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! This module exposes the [`NormalizedInputRanges`] type, which represents the expected input of
//! memory ranges used to initialize a [`Pool`].  `NormalizedInputRanges` implements
//! [`NormalizedRangeIterator`].  And whereas the input of memory ranges to construct
//! `NormalizedInputRanges` need not be normalized, a key feature is that the iterator *will* yield
//! normalized ranges.  It does this by using an algorithm which scales linearly in the size of the
//! input, and only uses stack memory.

use core::iter::{Copied, Peekable};
use core::ops::{Index, IndexMut};
use core::slice;

use crate::{NormalizedRangeIterator, Range, Type};

/// A two-way merge of range iterators.
///
/// This struct stores two iterators of rangess and iterates over them as one stream, always
/// preferring to yield the lesser-valued range.
///
/// As a silent side-effect, the MergedRangeIterator will omit zero-sized ranges.
#[derive(Debug, Clone)]
pub(crate) struct MergedRangeIterator<Ranges>
where
    Ranges: Iterator<Item = Range>,
{
    first: Peekable<Ranges>,
    second: Peekable<Ranges>,
}

impl<Ranges> MergedRangeIterator<Ranges>
where
    Ranges: Iterator<Item = Range>,
{
    /// Construct a MergedRangeIterator.
    fn new(first: Ranges, second: Ranges) -> Self {
        Self { first: first.peekable(), second: second.peekable() }
    }
}

impl<Ranges> Iterator for MergedRangeIterator<Ranges>
where
    Ranges: Iterator<Item = Range>,
{
    type Item = Range;

    fn next(&mut self) -> Option<Range> {
        loop {
            let range = match (self.first.peek(), self.second.peek()) {
                (Some(first), Some(second)) if first <= second => self.first.next()?,
                (Some(_), None) => self.first.next()?,
                (_, Some(_)) => self.second.next()?,
                (None, None) => return None,
            };

            // Skip zero-sized ranges.
            if range.size() > 0 {
                return Some(range);
            }
        }
    }
}

/// An array wherein each slot corresponds to a range type.
///
/// This object abstracts over tracking some data per possible range type.
#[derive(Debug, Clone)]
struct TypeArray<T> {
    data: [T; Type::COUNT],
}

impl<T: Default + Copy> TypeArray<T> {
    /// Construct a type array.
    fn new() -> Self {
        Self { data: [T::default(); Type::COUNT] }
    }

    /// Get an iterator over the enumerated array contents.
    fn iter(&self) -> impl Iterator<Item = (Type, T)> {
        Type::ALL.iter().copied().zip(self.data.iter().copied())
    }

    /// Get an iterator over just the values of the array.
    fn values(&self) -> impl Iterator<Item = T> {
        self.data.iter().copied()
    }

    /// Get an iterator which yields a mutable reference to the values of the array.
    fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.data.iter_mut()
    }
}

impl<T> Index<Type> for TypeArray<T> {
    type Output = T;

    fn index(&self, ty: Type) -> &T {
        &self.data[ty.index()]
    }
}

impl<T> IndexMut<Type> for TypeArray<T> {
    fn index_mut(&mut self, ty: Type) -> &mut T {
        &mut self.data[ty.index()]
    }
}

/// A pending range.
///
/// In the algorithm, we need to represent an incomplete range that we are building up.  This type
/// represents exactly that state.  It contains just the type information and starting address, and
/// is considered complete when it is paired with an end address.
#[derive(Debug, Clone)]
struct PendingRange {
    addr: u64,
    ty: Type,
}

impl PendingRange {
    /// The constructor for a pending range.
    fn new(addr: u64, ty: Type) -> Self {
        Self { addr, ty }
    }

    /// Commit a pending range.
    ///
    /// When we have discovered which end address we want to associate with a range, we can
    /// promote it to a true range type with this "commit" operation.
    ///
    /// # Panics
    ///
    /// Panics if `end` is less than `self.addr`.
    fn commit(self, end: u64) -> Range {
        let size = end.checked_sub(self.addr).expect("end address precedes pending range start");
        Range::new(self.addr, size, self.ty)
    }
}

// Our stand-in for `SortedRanges`.
type MergedSortedSliceIter<'a> = MergedRangeIterator<Copied<slice::Iter<'a, Range>>>;

/// The normalized input ranges iterator.
///
/// This type wraps the messy overlapping ranges meant to represent the memory map that the [`Pool`]
/// can use when bootstrapping itself, and yields them as a stream of normalized ranges-- with no
/// extra time or space complexity cost.
///
/// Uncaptured by the type system is the added invariant that the `SortedRanges` type be an
/// iterator which yields lexicographically sorted ranges.
#[derive(Debug, Clone)]
pub(crate) struct NormalizedInputRanges<SortedRanges>
where
    SortedRanges: Iterator<Item = Range>,
{
    ranges: Peekable<SortedRanges>,
    ends: TypeArray<Option<u64>>,
    pending: Option<PendingRange>,
}

impl<'a> NormalizedInputRanges<MergedSortedSliceIter<'a>> {
    /// A constructor for [`NormalizedInputRanges`].
    ///
    /// The ranges used to represent the memory map come from two sources: 1) ZBI or 2) allocations
    /// which have already been made by earlier phys programs (like boot shims).  Hence we take
    /// those as two inputs, with the former belonging to `zbi_ranges` and the latter with
    /// `preallocated_ranges`.
    ///
    /// # Panics
    ///
    /// Panics if `preallocated_ranges` has non-allocated ranges.
    pub(crate) fn new(
        zbi_ranges: &'a mut [zbi::MemRange],
        preallocated_ranges: &'a mut [Range],
    ) -> Self {
        assert!(preallocated_ranges.iter().all(|range| range.ty().is_allocated()));

        let zbi_ranges = Range::slice_from_zbi_mem_ranges(zbi_ranges);
        zbi_ranges.sort_unstable();
        preallocated_ranges.sort_unstable();

        let ranges = MergedRangeIterator::new(
            zbi_ranges.iter().copied(),
            preallocated_ranges.iter().copied(),
        );
        Self { ranges: ranges.peekable(), ends: TypeArray::new(), pending: None }
    }
}

impl<SortedRanges> NormalizedInputRanges<SortedRanges>
where
    SortedRanges: Iterator<Item = Range>,
{
    /// Advance the sweep line to the next address.
    ///
    /// Scans the unique addresses delimited by the start and endpoints of `ranges` in its input.
    /// At each address, expires ranges ending at that address and activates all non-empty ranges
    /// starting at it, updating `ends` (a type-indexed array holding the endpoint of each active
    /// range, or `None` if no range of that type is active).  Returns `None` once all ranges have
    /// been swept.
    ///
    /// For example, suppose we had the following input ranges:
    ///
    /// [ FreeRam ]
    /// [   FreeRam  ]
    ///       [ Reserved ]
    ///
    /// Then we lower to the unique addresses[1] delimited by the ranges as so:
    ///
    /// |     |      |   |
    ///
    /// And then at each step we track the set of active range types.  Like so:
    ///
    /// Step 1)
    ///
    /// |     |      |   |
    /// ^
    /// Active: FreeRam
    ///
    /// Step 2)
    ///
    /// |     |      |   |
    ///       ^
    ///       Active: FreeRam, Reserved
    ///
    /// Step 3)
    ///
    /// |     |      |   |
    ///              ^
    ///              Active: Reserved
    ///
    /// Step 4)
    ///
    /// |     |      |   |
    ///                  ^
    ///                  Active: None
    ///
    /// [1] Not entirely all unique addresses-- only the largest valued end between active ranges
    /// of the same type is tracked.
    fn step(&mut self) -> Option<u64> {
        let next_end = self.ends.values().flatten().min();
        let next_start = self.ranges.peek().map(Range::addr);

        // Let `addr` be the smallest value between the next range's start, and the smallest
        // endpoint of all still active ranges.
        let addr = [next_end, next_start].into_iter().flatten().min()?;

        // If `addr` was an endpoint, we want to mark the range it corresponded to as inactive and
        // clear the endpoint from the list.
        for end in self.ends.values_mut() {
            if *end == Some(addr) {
                *end = None;
            }
        }

        // The next range has an endpoint, so update the list of endpoints-per-type
        // correspondingly.
        while let Some(range) = self.ranges.next_if(|range| range.addr() == addr) {
            debug_assert!(range.size() > 0);
            let ty = range.ty();
            self.ends[ty] = self.ends[ty].max(Some(range.end()));
        }

        Some(addr)
    }

    /// Given a range type, at the current address of the scanner, determine whether there is an
    /// active range of said type.
    fn is_active(&self, ty: Type) -> bool {
        self.ends[ty].is_some()
    }

    /// Yield an iterator over all currently active types.
    fn active_types(&self) -> impl Iterator<Item = Type> {
        self.ends.iter().filter_map(|(ty, end)| end.map(|_| ty))
    }

    /// At the current address, yield the active type which has the highest precedence, or None if
    /// no types are active.
    ///
    /// The hierarchy is so:
    ///
    /// Reserved > Peripheral > all allocated types > FreeRam.
    ///
    /// We want to build-up ranges which are the most dominant type since these clobber overlapping
    /// ranges of types lower on the hierarchy.
    ///
    /// # Panics
    ///
    /// Panics if two different allocated types overlap, or if an allocated type overlaps a
    /// reserved or peripheral range.
    fn dominant_type(&self) -> Option<Type> {
        let mut allocated = self.active_types().filter(Type::is_allocated);
        if let Some(ty) = allocated.next() {
            assert!(allocated.next().is_none(), "preallocated ranges of different types overlap");
            assert!(
                !self.is_active(Type::Reserved) && !self.is_active(Type::Peripheral),
                "preallocated range overlaps reserved or peripheral range",
            );
            return Some(ty);
        }

        [Type::Reserved, Type::Peripheral, Type::FreeRam].into_iter().find(|&ty| self.is_active(ty))
    }
}

impl<SortedRanges> Iterator for NormalizedInputRanges<SortedRanges>
where
    SortedRanges: Iterator<Item = Range>,
{
    type Item = Range;

    fn next(&mut self) -> Option<Range> {
        // The overall strategy here is to build up a range over multiple steps.  This in-progress
        // range is stored in `pending`.  Then as soon as the most dominant active type changes, we
        // yield `pending` as the range, and then build up a new one.
        loop {
            let addr = self.step()?;
            let next_ty = self.dominant_type();
            match (self.pending.take(), next_ty) {
                // The dominant type is unchanged, we can advance with the scanner.
                //
                // [ FreeRam | FreeRam ]
                //           ^
                (Some(pending), Some(next_ty)) if pending.ty == next_ty => {
                    self.pending = Some(pending);
                }
                // The dominant type has changed, yield a new range and start building up the next.
                //
                // [ FreeRam | Peripheral ]
                //           ^
                (Some(pending), Some(next_ty)) => {
                    self.pending = Some(PendingRange::new(addr, next_ty));
                    debug_assert!(pending.addr < addr);
                    return Some(pending.commit(addr));
                }
                // We are entering a gap where there are no active ranges, so yield the range we've
                // been building up and hold off on building up the next.
                //
                // [ FreeRam ]       [ FreeRam ]
                //           ^
                (Some(pending), None) => {
                    debug_assert!(pending.addr < addr);
                    return Some(pending.commit(addr));
                }
                // We are exiting a gap, start building up the next range.
                //
                // [ FreeRam ]       [ FreeRam ]
                //                   ^
                (None, Some(next_ty)) => {
                    self.pending = Some(PendingRange::new(addr, next_ty));
                }
                // We have no more ranges left to process.
                (None, None) => {}
            }
        }
    }
}

// SAFETY: `new` supplies sorted, non-empty input so `step` strictly advances; `next` flushes only
// on `dominant_type` changes.
unsafe impl<SortedRanges> NormalizedRangeIterator for NormalizedInputRanges<SortedRanges> where
    SortedRanges: Iterator<Item = Range>
{
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng as _;
    use rand::rngs::SmallRng;
    use rand::seq::SliceRandom as _;

    use super::*;

    // Range type abbreviations used in test diagrams:
    //
    //   FR - FreeRam
    //   P  - Peripheral
    //   R  - Reserved
    //   PK - PhysKernel
    //   DZ - DataZbi

    const SHUFFLE_SEED: u64 = 0xc0ffee;

    const fn new_zbi_range(paddr: u64, length: u64, ty: zbi::MemType) -> zbi::MemRange {
        zbi::MemRange { paddr, length, r#type: ty, reserved: 0 }
    }

    fn shuffle<T>(ranges: &mut [T]) {
        let mut rng = SmallRng::seed_from_u64(SHUFFLE_SEED);
        ranges.shuffle(&mut rng);
    }

    // Empty inputs produce an empty normalized map.
    #[test]
    fn no_ranges() {
        let mut iter = NormalizedInputRanges::new(&mut [], &mut []);
        assert_eq!(iter.next(), None);
    }

    // A single free RAM range is yielded unchanged.
    //
    // Input: [ FR  ]
    #[test]
    fn one_ram_range() {
        let mut zbi_ranges = [new_zbi_range(0, 10, zbi::MemType::RAM)];
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // A single non-RAM range is yielded unchanged.
    //
    // Input: [  R  ]
    #[test]
    fn one_non_ram_range() {
        let mut zbi_ranges = [new_zbi_range(0, 10, zbi::MemType::RESERVED)];
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::Reserved)));
        assert_eq!(iter.next(), None);
    }

    // Overlapping and adjacent non-RAM ranges of the same type coalesce; disjoint ranges stay
    // separate.
    //
    // Input:  [   R   ]           [ P ]
    //             [   R   | R ]
    //
    // Output: [       R       ]   [ P ]
    #[test]
    fn multiple_non_ram_ranges() {
        let mut zbi_ranges = [
            new_zbi_range(0, 10, zbi::MemType::RESERVED),
            new_zbi_range(5, 10, zbi::MemType::RESERVED),
            new_zbi_range(15, 5, zbi::MemType::RESERVED),
            new_zbi_range(25, 5, zbi::MemType::PERIPHERAL),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 20, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(25, 5, Type::Peripheral)));
        assert_eq!(iter.next(), None);
    }

    // Two overlapping free RAM ranges merge into one contiguous range.
    //
    // Input:          [  FR   ]
    //                     [     FR    ]
    //
    // Output:         [       FR      ]
    #[test]
    fn two_intersecting_ram_ranges() {
        let mut zbi_ranges =
            [new_zbi_range(10, 10, zbi::MemType::RAM), new_zbi_range(15, 15, zbi::MemType::RAM)];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(10, 20, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Two directly adjacent free RAM ranges merge into one contiguous range.
    //
    // Input:          [FR |     FR    ]
    // Output:         [       FR      ]
    #[test]
    fn two_adjacent_ram_ranges() {
        let mut zbi_ranges =
            [new_zbi_range(10, 5, zbi::MemType::RAM), new_zbi_range(15, 15, zbi::MemType::RAM)];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(10, 20, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Two disjoint free RAM ranges are preserved with the gap between them.
    //
    // Input: [  FR   ]   [     FR    ]
    #[test]
    fn two_fully_disjoint_ram_ranges() {
        let mut zbi_ranges =
            [new_zbi_range(0, 10, zbi::MemType::RAM), new_zbi_range(15, 15, zbi::MemType::RAM)];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(15, 15, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Disjoint ranges of mixed base types (including a range reaching `u64::MAX`) are yielded in
    // sorted order.
    //
    // Input: [FR ]   [ R ]   [  FR   ]       [ P ]   [ R ]   [     FR      ]
    #[test]
    fn mixed_fully_disjoint_ranges() {
        let mut zbi_ranges = [
            new_zbi_range(0, 5, zbi::MemType::RAM),
            new_zbi_range(10, 5, zbi::MemType::RESERVED),
            new_zbi_range(20, 10, zbi::MemType::RAM),
            new_zbi_range(40, 5, zbi::MemType::PERIPHERAL),
            new_zbi_range(50, 5, zbi::MemType::RESERVED),
            new_zbi_range(60, u64::MAX - 60, zbi::MemType::RAM),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 5, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(10, 5, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(20, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(40, 5, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(50, 5, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(60, u64::MAX - 60, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Many overlapping, duplicated, and zero-sized free RAM ranges collapse into a single range.
    //
    // Input:  [      FR      ]
    //         [             FR              ]
    //            [      FR      ]
    //            [            FR            ]
    //                       ...
    //                                 [ FR  ]
    //                                    [FR]
    //                                       []
    //
    // Output: [             FR              ]
    #[test]
    fn highly_intersecting_like_ranges() {
        let mut zbi_ranges = [
            new_zbi_range(0, 5, zbi::MemType::RAM),
            new_zbi_range(0, 10, zbi::MemType::RAM),
            new_zbi_range(1, 5, zbi::MemType::RAM),
            new_zbi_range(1, 9, zbi::MemType::RAM),
            new_zbi_range(2, 5, zbi::MemType::RAM),
            new_zbi_range(2, 8, zbi::MemType::RAM),
            new_zbi_range(3, 5, zbi::MemType::RAM),
            new_zbi_range(3, 7, zbi::MemType::RAM),
            new_zbi_range(4, 5, zbi::MemType::RAM),
            new_zbi_range(4, 6, zbi::MemType::RAM),
            new_zbi_range(5, 5, zbi::MemType::RAM),
            new_zbi_range(5, 5, zbi::MemType::RAM),
            new_zbi_range(6, 4, zbi::MemType::RAM),
            new_zbi_range(7, 3, zbi::MemType::RAM),
            new_zbi_range(8, 2, zbi::MemType::RAM),
            new_zbi_range(9, 1, zbi::MemType::RAM),
            new_zbi_range(10, 0, zbi::MemType::RAM),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Reserved ranges truncate overlapping RAM heads and punch merged holes out of RAM.
    //
    // Input:  [   R   ]       [              FR               |       P       ]
    //             [  FR   ]           [ R | R ]
    //
    // Output: [   R   |FR ]   [  FR   |   R   |      FR       |       P       ]
    #[test]
    fn mixed_ranges_1() {
        let mut zbi_ranges = [
            new_zbi_range(0, 10, zbi::MemType::RESERVED),
            new_zbi_range(5, 10, zbi::MemType::RAM),
            new_zbi_range(20, 40, zbi::MemType::RAM),
            new_zbi_range(30, 5, zbi::MemType::RESERVED),
            new_zbi_range(35, 5, zbi::MemType::RESERVED),
            new_zbi_range(60, 20, zbi::MemType::PERIPHERAL),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(10, 5, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(20, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(30, 10, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(40, 20, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(60, 20, Type::Peripheral)));
        assert_eq!(iter.next(), None);
    }

    // Reserved ranges clipping both ends of overlapping RAM ranges leave only the middle exposed.
    //
    // Input:  [           R           ]       [   R   ]
    //           [                FR               ]
    //             [     FR    ]
    //
    // Output: [           R           |  FR   |   R   ]
    #[test]
    fn mixed_ranges_2() {
        let mut zbi_ranges = [
            new_zbi_range(0, 60, zbi::MemType::RESERVED),
            new_zbi_range(5, 85, zbi::MemType::RAM),
            new_zbi_range(10, 30, zbi::MemType::RAM),
            new_zbi_range(80, 20, zbi::MemType::RESERVED),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 60, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(60, 20, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(80, 20, Type::Reserved)));
        assert_eq!(iter.next(), None);
    }

    // A reserved range hides fully-contained RAM ranges and splits surrounding RAM.
    //
    // Input:  [                 FR                ]
    //             [           R           ]
    //                 [FR ]   [FR ]   [  FR   ]
    //
    // Output: [FR |           R           |  FR   ]
    #[test]
    fn mixed_ranges_3() {
        let mut zbi_ranges = [
            new_zbi_range(0, 90, zbi::MemType::RAM),
            new_zbi_range(10, 60, zbi::MemType::RESERVED),
            new_zbi_range(20, 10, zbi::MemType::RAM),
            new_zbi_range(40, 10, zbi::MemType::RAM),
            new_zbi_range(60, 20, zbi::MemType::RAM),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(10, 60, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(70, 20, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Precedence across base and allocated types with equal start addresses, plus same-type
    // allocated coalescing across `zbi_ranges` and `preallocated_ranges`.
    //
    // Input:  [FR ]       [FR ]   [FR ]   [FR |PK ]
    //         [   P   ]   [   P   |  PK   ]   [  PK   ]
    //         [     R     ]
    //
    // Output: [     R     |   P   |  PK   |FR |  PK   ]
    #[test]
    fn overlap_precedence() {
        let mut zbi_ranges = [
            new_zbi_range(0, 10, zbi::MemType::RAM),
            new_zbi_range(0, 20, zbi::MemType::PERIPHERAL),
            new_zbi_range(0, 30, zbi::MemType::RESERVED),
            new_zbi_range(30, 10, zbi::MemType::RAM),
            new_zbi_range(30, 20, zbi::MemType::PERIPHERAL),
            new_zbi_range(50, 10, zbi::MemType::RAM),
            new_zbi_range(70, 10, zbi::MemType::RAM),
        ];
        let mut preallocated = [
            Range::new(50, 20, Type::PhysKernel),
            Range::new(80, 10, Type::PhysKernel),
            Range::new(80, 20, Type::PhysKernel),
        ];
        shuffle(&mut zbi_ranges);
        shuffle(&mut preallocated);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut preallocated);
        assert_eq!(iter.next(), Some(Range::new(0, 30, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(30, 20, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(50, 20, Type::PhysKernel)));
        assert_eq!(iter.next(), Some(Range::new(70, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(80, 20, Type::PhysKernel)));
        assert_eq!(iter.next(), None);
    }

    // Three-layer nested base types (`Reserved > Peripheral > FreeRam`) resurface buried layers as
    // inner ranges end.
    //
    // Input:  [             FR              ]
    //               [        P        ]
    //                     [  R  ]
    //
    // Output: [ FR  |  P  |  R  |  P  | FR  ]
    #[test]
    fn nested_base_type_precedence() {
        let mut zbi_ranges = [
            new_zbi_range(0, 50, zbi::MemType::RAM),
            new_zbi_range(10, 30, zbi::MemType::PERIPHERAL),
            new_zbi_range(20, 10, zbi::MemType::RESERVED),
        ];
        shuffle(&mut zbi_ranges);
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut []);
        assert_eq!(iter.next(), Some(Range::new(0, 10, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(10, 10, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(20, 10, Type::Reserved)));
        assert_eq!(iter.next(), Some(Range::new(30, 10, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(40, 10, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // A zero-sized `DataZbi` allocated range inside a peripheral range neither fails construction
    // nor splits the peripheral range.
    //
    // Input:  [     P     ]
    //               []
    //
    // Output: [     P     ]
    #[test]
    fn zero_sized_allocated_inside_peripheral() {
        let mut zbi_ranges = [new_zbi_range(0, 20, zbi::MemType::PERIPHERAL)];
        let mut preallocated = [Range::new(10, 0, Type::DataZbi)];
        let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut preallocated);
        assert_eq!(iter.next(), Some(Range::new(0, 20, Type::Peripheral)));
        assert_eq!(iter.next(), None);
    }

    // Illegal overlaps panic with the corresponding message during iteration.
    #[test]
    fn bad_overlaps() {
        // Allocated overlapping a different allocated type.
        //
        // Input:  [    PK     ]
        //               [ DZ  ]
        //
        // Output: panic
        {
            let err = std::panic::catch_unwind(|| {
                let mut preallocated =
                    [Range::new(0, 10, Type::PhysKernel), Range::new(5, 5, Type::DataZbi)];
                shuffle(&mut preallocated);
                let mut iter = NormalizedInputRanges::new(&mut [], &mut preallocated);
                let _ = iter.next();
            })
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<&str>(),
                Some(&"preallocated ranges of different types overlap"),
            );
        }

        // Allocated overlapping reserved.
        //
        // Input:  [     R     ]
        //         [ PK  ]
        //
        // Output: panic
        {
            let err = std::panic::catch_unwind(|| {
                let mut zbi_ranges = [new_zbi_range(0, 20, zbi::MemType::RESERVED)];
                let mut preallocated = [Range::new(0, 10, Type::PhysKernel)];
                let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut preallocated);
                let _ = iter.next();
            })
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<&str>(),
                Some(&"preallocated range overlaps reserved or peripheral range"),
            );
        }

        // Allocated overlapping peripheral.
        //
        // Input:  [     P     ]
        //         [ PK  ]
        //
        // Output: panic
        {
            let err = std::panic::catch_unwind(|| {
                let mut zbi_ranges = [new_zbi_range(0, 20, zbi::MemType::PERIPHERAL)];
                let mut preallocated = [Range::new(0, 10, Type::PhysKernel)];
                let mut iter = NormalizedInputRanges::new(&mut zbi_ranges, &mut preallocated);
                let _ = iter.next();
            })
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<&str>(),
                Some(&"preallocated range overlaps reserved or peripheral range"),
            );
        }
    }

    // Non-allocated entries (including zero-sized ones) in `preallocated_ranges` panic in
    // `NormalizedInputRanges::new`.
    #[test]
    fn non_allocated_preallocated_range() {
        for bad in [
            Range::new(0, 10, Type::FreeRam),
            Range::new(0, 10, Type::Peripheral),
            Range::new(0, 10, Type::Reserved),
            Range::new(0, 0, Type::FreeRam),
        ] {
            assert!(
                std::panic::catch_unwind(|| {
                    let mut preallocated = [bad];
                    let _ = NormalizedInputRanges::new(&mut [], &mut preallocated);
                })
                .is_err()
            );
        }
    }
}
