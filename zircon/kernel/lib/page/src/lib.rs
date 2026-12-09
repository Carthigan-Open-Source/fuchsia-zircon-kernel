// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![no_std]
#![forbid(unsafe_code)]

use libarch::paging::PagingScheme;

// The paging scheme of the upper virtual address range, as selected by the
// build's `paging_configuration` cfg.
// LINT.IfChange
cfg_select! {
    all(target_arch = "x86_64", paging_configuration = "4level") => {
        type SelectedPaging = libarch::x86::paging::FourLevelPaging;
    }
    all(target_arch = "aarch64", paging_configuration = "4k-48bit") => {
        type SelectedPaging = libarch::arm64::paging::Upper4K48Bit;
    }
    all(target_arch = "riscv64", paging_configuration = "sv39") => {
        type SelectedPaging = libarch::riscv64::paging::Sv39;
    }
    _ => {
        compile_error!("`paging_configuration` is unset or unrecognized for the target CPU");
    }
}
// LINT.ThenChange(//zircon/kernel/lib/page/BUILD.gn)

/// The constants this crate exports, as derived from any paging scheme. The
/// exported constants are those of the selected scheme.
trait Constants {
    const SIZE: usize;
    const SHIFT: usize;
    const MASK: usize;
    const TABLE_SIZE: usize;
    const NUM_TABLE_LEVELS: usize;
    const NUM_TABLE_ENTRIES: usize;
    const TABLE_LEVEL_SHIFT: usize;
    const VIRTUAL_ADDRESS_SIZE: usize;
    const VIRTUAL_ADDRESS_MASK: usize;
    const MAX_PHYSICAL_ADDRESS_SIZE: usize;
}

impl<Paging: PagingScheme> Constants for Paging {
    const SIZE: usize = Paging::PAGE_SIZE as usize;
    const SHIFT: usize = Paging::TABLE_ALIGNMENT_LOG2 as usize;
    const MASK: usize = <Paging as Constants>::SIZE - 1;
    const TABLE_SIZE: usize = <Paging as PagingScheme>::TABLE_SIZE as usize;
    const NUM_TABLE_LEVELS: usize = Paging::LEVELS.len();
    const NUM_TABLE_ENTRIES: usize = <Paging as PagingScheme>::NUM_TABLE_ENTRIES as usize;
    const TABLE_LEVEL_SHIFT: usize = Paging::NUM_TABLE_ENTRIES_LOG2 as usize;
    const VIRTUAL_ADDRESS_SIZE: usize = <Paging as PagingScheme>::VIRTUAL_ADDRESS_SIZE as usize;
    const VIRTUAL_ADDRESS_MASK: usize = (1usize << <Paging as Constants>::VIRTUAL_ADDRESS_SIZE) - 1;
    const MAX_PHYSICAL_ADDRESS_SIZE: usize =
        <Paging as PagingScheme>::MAX_PHYSICAL_ADDRESS_SIZE as usize;
}

/// The selected page size.
pub const SIZE: usize = <SelectedPaging as Constants>::SIZE;

/// The shift of the first level of virtual address mask used for page table walking.
pub const SHIFT: usize = <SelectedPaging as Constants>::SHIFT;

/// Mask that will extract the offset into a page of an address.
pub const MASK: usize = <SelectedPaging as Constants>::MASK;

/// The size in bytes of a page table.
pub const TABLE_SIZE: usize = <SelectedPaging as Constants>::TABLE_SIZE;

/// The number of page table levels.
pub const NUM_TABLE_LEVELS: usize = <SelectedPaging as Constants>::NUM_TABLE_LEVELS;

/// The number of entries within a page table.
pub const NUM_TABLE_ENTRIES: usize = <SelectedPaging as Constants>::NUM_TABLE_ENTRIES;

/// The additional bit shift of the virtual address mask used for page table walking.
pub const TABLE_LEVEL_SHIFT: usize = <SelectedPaging as Constants>::TABLE_LEVEL_SHIFT;

/// The number of addressable bits in a virtual address.
pub const VIRTUAL_ADDRESS_SIZE: usize = <SelectedPaging as Constants>::VIRTUAL_ADDRESS_SIZE;

/// A mask for the addressable bits of a virtual address.
pub const VIRTUAL_ADDRESS_MASK: usize = <SelectedPaging as Constants>::VIRTUAL_ADDRESS_MASK;

/// The maximum number of addressable bits in a physical address that a page table entry can
/// encode. The hardware may implement fewer.
pub const MAX_PHYSICAL_ADDRESS_SIZE: usize =
    <SelectedPaging as Constants>::MAX_PHYSICAL_ADDRESS_SIZE;

const _: () = {
    assert!(SIZE.is_power_of_two());
    assert!(SIZE == 1usize << SHIFT);
    assert!(MASK == SIZE - 1);
    assert!(NUM_TABLE_LEVELS > 0);
    assert!(NUM_TABLE_ENTRIES == 1usize << TABLE_LEVEL_SHIFT);
    assert!(TABLE_SIZE == size_of::<u64>() * NUM_TABLE_ENTRIES);
    assert!(VIRTUAL_ADDRESS_SIZE <= usize::BITS as usize);
    assert!(VIRTUAL_ADDRESS_SIZE == SHIFT + NUM_TABLE_LEVELS * TABLE_LEVEL_SHIFT);
    assert!(VIRTUAL_ADDRESS_MASK == (1usize << VIRTUAL_ADDRESS_SIZE) - 1);
    assert!(MAX_PHYSICAL_ADDRESS_SIZE > SHIFT);
    assert!(MAX_PHYSICAL_ADDRESS_SIZE < u64::BITS as usize);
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
    fn test_constants() {
        type X86 = libarch::x86::paging::FourLevelPaging;
        assert_eq!(<X86 as Constants>::SIZE, 4096);
        assert_eq!(<X86 as Constants>::SHIFT, 12);
        assert_eq!(<X86 as Constants>::MASK, 0xfff);
        assert_eq!(<X86 as Constants>::TABLE_SIZE, 4096);
        assert_eq!(<X86 as Constants>::NUM_TABLE_LEVELS, 4);
        assert_eq!(<X86 as Constants>::NUM_TABLE_ENTRIES, 512);
        assert_eq!(<X86 as Constants>::TABLE_LEVEL_SHIFT, 9);
        assert_eq!(<X86 as Constants>::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(<X86 as Constants>::VIRTUAL_ADDRESS_MASK, (1usize << 48) - 1);
        assert_eq!(<X86 as Constants>::MAX_PHYSICAL_ADDRESS_SIZE, 52);

        type Arm64 = libarch::arm64::paging::Upper4K48Bit;
        assert_eq!(<Arm64 as Constants>::SIZE, 4096);
        assert_eq!(<Arm64 as Constants>::SHIFT, 12);
        assert_eq!(<Arm64 as Constants>::MASK, 0xfff);
        assert_eq!(<Arm64 as Constants>::TABLE_SIZE, 4096);
        assert_eq!(<Arm64 as Constants>::NUM_TABLE_LEVELS, 4);
        assert_eq!(<Arm64 as Constants>::NUM_TABLE_ENTRIES, 512);
        assert_eq!(<Arm64 as Constants>::TABLE_LEVEL_SHIFT, 9);
        assert_eq!(<Arm64 as Constants>::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(<Arm64 as Constants>::VIRTUAL_ADDRESS_MASK, (1usize << 48) - 1);
        assert_eq!(<Arm64 as Constants>::MAX_PHYSICAL_ADDRESS_SIZE, 48);

        type Riscv64 = libarch::riscv64::paging::Sv39;
        assert_eq!(<Riscv64 as Constants>::SIZE, 4096);
        assert_eq!(<Riscv64 as Constants>::SHIFT, 12);
        assert_eq!(<Riscv64 as Constants>::MASK, 0xfff);
        assert_eq!(<Riscv64 as Constants>::TABLE_SIZE, 4096);
        assert_eq!(<Riscv64 as Constants>::NUM_TABLE_LEVELS, 3);
        assert_eq!(<Riscv64 as Constants>::NUM_TABLE_ENTRIES, 512);
        assert_eq!(<Riscv64 as Constants>::TABLE_LEVEL_SHIFT, 9);
        assert_eq!(<Riscv64 as Constants>::VIRTUAL_ADDRESS_SIZE, 39);
        assert_eq!(<Riscv64 as Constants>::VIRTUAL_ADDRESS_MASK, (1usize << 39) - 1);
        assert_eq!(<Riscv64 as Constants>::MAX_PHYSICAL_ADDRESS_SIZE, 56);
    }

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
