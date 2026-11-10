// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![no_std]

// TODO(https://fxbug.dev/534566390): Port <lib/arch/paging.h> and <lib/arch/paging-traits.h> to
// Rust so these constants are defined natively in Rust rather than via bindgen.

/// The selected page size.
pub const SIZE: usize = page_size_bindings::kPageSize;

/// The shift of the first level of virtual address mask used for page table walking.
pub const SHIFT: usize = page_size_bindings::kPageShift;

/// Mask that will extract the offset into a page of an address.
pub const MASK: usize = page_size_bindings::kPageMask;

/// The size in bytes of a page table.
pub const TABLE_SIZE: usize = page_size_bindings::kPageTableSize;

/// The number of page table levels.
pub const NUM_TABLE_LEVELS: usize = page_size_bindings::kNumPageTableLevels;

/// The number of entries within a page table.
pub const NUM_TABLE_ENTRIES: usize = page_size_bindings::kNumPageTableEntries;

/// The additional bit shift of the virtual address mask used for page table walking.
pub const TABLE_LEVEL_SHIFT: usize = page_size_bindings::kPageTableLevelShift;

/// The number of addressable bits in a virtual address.
pub const VIRTUAL_ADDRESS_SIZE: usize = page_size_bindings::kVirtualAddressSize;

/// A mask for the addressable bits of a virtual address.
pub const VIRTUAL_ADDRESS_MASK: usize = page_size_bindings::kVirtualAddressMask;

const _: () = {
    assert!(SIZE.is_power_of_two());
    assert!(SIZE == 1usize << SHIFT);
    assert!(MASK == SIZE - 1);
    assert!(NUM_TABLE_LEVELS > 0);
    assert!(NUM_TABLE_ENTRIES == 1usize << TABLE_LEVEL_SHIFT);
    assert!(TABLE_SIZE == core::mem::size_of::<u64>() * NUM_TABLE_ENTRIES);
    assert!(VIRTUAL_ADDRESS_SIZE == SHIFT + NUM_TABLE_LEVELS * TABLE_LEVEL_SHIFT);
    assert!(VIRTUAL_ADDRESS_MASK == (1usize << VIRTUAL_ADDRESS_SIZE) - 1);
};

/// Returns true if `val` is aligned to a page boundary.
#[inline]
pub const fn is_aligned(val: usize) -> bool {
    (val & MASK) == 0
}

/// Rounds `val` down to the nearest page boundary.
#[inline]
pub const fn round_down(val: usize) -> usize {
    val & !MASK
}

/// Rounds `val` up to the nearest page boundary, wrapping to `0` on overflow.
#[inline]
pub const fn round_up(val: usize) -> usize {
    val.wrapping_add(MASK) & !MASK
}

/// Returns true if `val` is aligned to a page boundary.
#[inline]
pub const fn is_page_rounded(val: usize) -> bool {
    is_aligned(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_page_rounding_helpers() {
        const {
            assert!(is_aligned(SIZE));
            assert!(is_page_rounded(SIZE));
            assert!(round_down(SIZE + 1) == SIZE);
            assert!(round_up(1) == SIZE);
        }

        let max_aligned = usize::MAX - MASK;

        assert!(is_aligned(0));
        assert!(is_page_rounded(0));
        assert!(!is_aligned(1));
        assert!(!is_page_rounded(1));
        assert!(!is_aligned(SIZE - 1));
        assert!(!is_page_rounded(SIZE - 1));
        assert!(is_aligned(SIZE));
        assert!(is_page_rounded(SIZE));
        assert!(is_aligned(max_aligned));
        assert!(is_page_rounded(max_aligned));
        assert!(!is_aligned(usize::MAX));
        assert!(!is_page_rounded(usize::MAX));

        assert_eq!(round_down(0), 0);
        assert_eq!(round_down(1), 0);
        assert_eq!(round_down(SIZE - 1), 0);
        assert_eq!(round_down(SIZE), SIZE);
        assert_eq!(round_down(SIZE + 1), SIZE);
        assert_eq!(round_down(max_aligned), max_aligned);
        assert_eq!(round_down(usize::MAX), max_aligned);

        assert_eq!(round_up(0), 0);
        assert_eq!(round_up(1), SIZE);
        assert_eq!(round_up(SIZE - 1), SIZE);
        assert_eq!(round_up(SIZE), SIZE);
        assert_eq!(round_up(SIZE + 1), 2 * SIZE);
        assert_eq!(round_up(max_aligned), max_aligned);
        assert_eq!(round_up(max_aligned + 1), 0);
        assert_eq!(round_up(usize::MAX), 0);
    }
}
