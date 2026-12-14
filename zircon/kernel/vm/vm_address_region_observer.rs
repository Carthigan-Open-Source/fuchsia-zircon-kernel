// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! # VmAddressRegion Augmented B-Tree Support
//!
//! VmAddressRegion maintains an ordered set of non-overlapping subregions in `subregions`,
//! which is implemented as a B-Tree. To efficiently find gaps for new allocations,
//! the tree is augmented with subtree metadata:
//!
//! 1. min_addr: The lowest address in the subtree.
//! 2. max_addr: The highest (inclusive) address in the subtree.
//! 3. max_gap: The largest unallocated gap between any two adjacent regions in the subtree.
//!
//! ## Calculation Logic
//!
//! The augmentation state is maintained such that each entry in the B-Tree represents the
//! aggregated state of the subtree rooted at that entry.
//!
//! ### Leaf Nodes
//! For a leaf node containing a sequence of regions [R0, R1, ..., Rn]:
//!
//! - min_addr = R0.base
//! - max_addr = Rn.end - 1
//! - max_gap  = max(R1.base - R0.end, R2.base - R1.end, ..., Rn.base - R(n-1).end)
//!
//! ### Intermediate Nodes
//! For an intermediate node with entries [E0, E1, ..., Em], where each entry represents a child
//! subtree:
//! ```text
//! - min_addr = E0.min_addr
//! - max_addr = Em.max_addr
//! - max_gap  = max(
//!     E0.max_gap, E1.max_gap, ..., Em.max_gap,         // Gaps within child subtrees
//!     E1.min_addr - E0.max_addr - 1,                   // Gaps between child subtrees
//!     E2.min_addr - E1.max_addr - 1,
//!     ...
//!   )
//! ```
//!
//! ## Example B-Tree Node Diagram
//!
//! The following diagram illustrates an augmented B-Tree node with four entries (E0, E1, E2, E3).
//! Each entry is a subtree with its own min_addr, max_addr, and max_gap values.
//!
//! ```text
//!                                Node State
//!           +-------------------------------------------------------+
//!           | min_addr: 0, max_addr: 59, max_gap: 15                |
//!           +-------------------------------------------------------+
//!                 |                  |                    |
//!    _____________|        __________|__________          |____________
//!    |                     |                   |                      |
//!    V                     V                    V                     V
//! +-------------+       +-------------+      +-------------+       +-------------+
//! | Subtree E0  | (Gap) | Subtree E1  | (Gap)| Subtree E2  | (Gap) | Subtree E3  |
//! | [0,  9]     |  10   | [20, 29]    |  5   | [35, 39]    |  15   | [55, 59]    |
//! | max_gap: 5  |       | max_gap: 2  |      | max_gap: 8  |       | max_gap: 3  |
//! +-------------+       +-------------+      +-------------+       +-------------+
//!
//! Calculation:
//! - min_addr = E0.min (0)
//! - max_addr = E3.max (59)
//! - max_gap  = max(E0.max_gap(5), Gap(E0,E1)(10), E1.max_gap(2), Gap(E1,E2)(5),
//!                  E2.max_gap(8), Gap(E2,E3)(15), E3.max_gap(3))
//!            = max(5, 10, 2, 5, 8, 15, 3) = 15
//! ```
//!

use super::vm_address_region::OwnedVmAddressRegionOrMapping;
use crate::btree::Observer;
use ::page as kernel_page;

pub(super) struct VmAddressRegionObserver;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct State {
    /// We store the min_addr, max_addr and max_gap in 16 bytes.
    /// Since addresses and sizes are always multiples of `kernel_page::SIZE` (and thus
    /// page-aligned), we can pack the max_gap (measured in pages) into the
    /// lower bits of `max_gap_pages_and_min_addr`, which otherwise stores the page-aligned
    /// min_addr.
    max_gap_pages_and_min_addr: usize,
    /// max_addr is the inclusive top byte of the range, and is therefore not page aligned.
    pub(super) max_addr: usize,
}

zr::static_assert!(size_of::<State>() == 2 * size_of::<usize>());
zr::static_assert!(State::MAX_GAP_PAGES == kernel_page::MASK);
zr::static_assert!(2 * kernel_page::SHIFT <= usize::BITS as usize);

impl State {
    /// Due to the limited bits from the page alignment there is a maximum size of gap we can store.
    /// The largest gap, `MAX_GAP_PAGES`, therefore becomes a sentinel value representing infinity.
    /// A consequence is that when performing a search a subtree with a gap of `MAX_GAP_PAGES` must
    /// always be descended into. Pragmatically the main optimization of tracking max gaps is for
    /// when entropy is at or near 0, and we are attempting to skip runs of adjacent mappings, i.e.
    /// where max_gap is zero.
    const MAX_GAP_PAGES: usize = (1 << kernel_page::SHIFT) - 1;

    #[inline]
    fn from_pages(min_addr: usize, max_addr: usize, max_gap_pages: usize) -> Self {
        debug_assert!(kernel_page::is_page_rounded(min_addr));
        let packed_gap = max_gap_pages.min(Self::MAX_GAP_PAGES);
        Self {
            max_gap_pages_and_min_addr: (min_addr & !Self::MAX_GAP_PAGES) | packed_gap,
            max_addr,
        }
    }

    #[inline]
    fn max_gap_pages(&self) -> usize {
        self.max_gap_pages_and_min_addr & Self::MAX_GAP_PAGES
    }

    #[inline]
    pub(super) fn min_addr(&self) -> usize {
        self.max_gap_pages_and_min_addr & !Self::MAX_GAP_PAGES
    }

    #[inline]
    pub(super) fn max_gap(&self) -> Option<usize> {
        if self.max_gap_pages() != Self::MAX_GAP_PAGES {
            return Some(self.max_gap_pages() << kernel_page::SHIFT);
        }
        None
    }
}

impl Observer<usize, OwnedVmAddressRegionOrMapping> for VmAddressRegionObserver {
    type State = State;

    /// Implementation of [`Observer::calculate`]. Find the min_addr, max_addr and max_gap for the
    /// items of the provided leaf node.
    #[inline]
    fn calculate<'a>(
        node: impl Iterator<Item = (usize, &'a OwnedVmAddressRegionOrMapping)> + Clone,
    ) -> State {
        let mut max_gap = 0;

        let mut it = node;
        let Some((_, mut prev)) = it.next() else {
            core::hint::cold_path();
            debug_assert!(false, "leaf is not empty");
            return State::default();
        };
        let min_addr = prev.base().0;

        for (_, region) in it {
            let prev_top = prev.base().0.wrapping_add(prev.size().wrapping_sub(1));
            // Regions can temporarily overlap, so only consider if there is actually a gap.
            if prev_top < region.base().0 {
                let gap = region.base().0.wrapping_sub(prev_top).wrapping_sub(1);
                max_gap = max_gap.max(gap);
            }
            prev = region;
        }

        let max_addr = prev.base().0.wrapping_add(prev.size().wrapping_sub(1));
        State::from_pages(min_addr, max_addr, max_gap >> kernel_page::SHIFT)
    }

    /// Implementation of [`Observer::fold`]. Determines the min_addr, max_addr and max_gap of two
    /// adjacent subtrees based on their provided State.
    #[inline]
    fn fold(left: State, right: State) -> State {
        assert!(left.min_addr() <= right.min_addr());
        assert!(left.max_addr <= right.max_addr);

        let mut max_gap_pages = left.max_gap_pages().max(right.max_gap_pages());
        // Regions can temporarily overlap, so only consider if there is actually a gap.
        if left.max_addr < right.min_addr() {
            // The guard makes both subtractions exact.
            let inter_gap = right.min_addr().wrapping_sub(left.max_addr).wrapping_sub(1);
            max_gap_pages = max_gap_pages.max(inter_gap >> kernel_page::SHIFT);
        }

        State::from_pages(left.min_addr(), right.max_addr, max_gap_pages)
    }
}
