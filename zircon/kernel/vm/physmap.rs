// Copyright 2017 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The kernel physmap is a region of the kernel where all of useful physical memory is linearly
//! mapped for cheap, ready access: in particular, excluding non-RAM subranges, the physical range
//! `[0, physmap_size())` is mapped to the virtual `[physmap_base(), physmap_base() +
//! physmap_size())`, where `physmap_size()` is just large enough to capture all of physical RAM.
//! The mapping is set up in physboot and then the variables giving its dimensions are set in
//! `post_handoff_bootstrap()`.

use crate::kernel::types::{PAddr, VAddr};
pub use crate::top::handoff::{physmap_base, physmap_size};

/// Checks to see if an address is in the physmap virtually and physically.
#[inline]
pub fn is_physmap_addr(vaddr: VAddr) -> bool {
    vaddr.0.checked_sub(physmap_base()).is_some_and(|offset| offset < physmap_size())
}

/// Checks whether a physical address is within the kernel physmap.
#[inline]
pub fn is_physmap_phys_addr(paddr: PAddr) -> bool {
    paddr.0 < physmap_size()
}

/// Converts a physical address to a virtual address in the kernel physmap.
#[inline]
pub fn paddr_to_physmap(paddr: PAddr) -> VAddr {
    debug_assert!(is_physmap_phys_addr(paddr), "paddr {:#x}", paddr.0);
    VAddr(physmap_base().wrapping_add(paddr.0))
}

/// Converts a physical address to a const pointer in the kernel physmap with exposed provenance.
#[inline]
pub fn paddr_to_physmap_ptr<T>(paddr: PAddr) -> *const T {
    core::ptr::with_exposed_provenance(paddr_to_physmap(paddr).0)
}

/// Converts a physical address to a mutable pointer in the kernel physmap with exposed provenance.
#[inline]
pub fn paddr_to_physmap_mut<T>(paddr: PAddr) -> *mut T {
    core::ptr::with_exposed_provenance_mut(paddr_to_physmap(paddr).0)
}

/// Converts a virtual address in the kernel physmap to a physical address.
#[inline]
pub fn physmap_to_paddr(vaddr: VAddr) -> PAddr {
    debug_assert!(is_physmap_addr(vaddr), "vaddr {:#x}", vaddr.0);
    PAddr(vaddr.0.wrapping_sub(physmap_base()))
}

/// Unit tests for kernel physmap address range checks and conversions.
#[cfg(ktest)]
#[unittest::suite(name = "physmap")]
mod tests {
    use super::{
        is_physmap_addr, is_physmap_phys_addr, paddr_to_physmap, paddr_to_physmap_mut,
        paddr_to_physmap_ptr, physmap_base, physmap_size, physmap_to_paddr,
    };
    use crate::kernel::types::{PAddr, VAddr};
    use unittest::{assert_gt, expect_eq, expect_false, expect_true};

    /// Verifies `is_physmap_addr` at boundary and extreme virtual addresses.
    #[test]
    fn physmap_vaddr_bounds() {
        let base = physmap_base();
        let size = physmap_size();
        assert_gt!(base, 0);
        assert_gt!(size, 0);

        expect_false!(is_physmap_addr(VAddr(0)));
        expect_false!(is_physmap_addr(VAddr(base - 1)));
        expect_true!(is_physmap_addr(VAddr(base)));
        expect_true!(is_physmap_addr(VAddr(base + size / 2)));
        expect_true!(is_physmap_addr(VAddr(base + (size - 1))));
        if let Some(end) = base.checked_add(size) {
            expect_false!(is_physmap_addr(VAddr(end)));
            expect_false!(is_physmap_addr(VAddr(usize::MAX)));
        }
    }

    /// Verifies `is_physmap_phys_addr` at boundary and extreme physical addresses.
    #[test]
    fn physmap_paddr_bounds() {
        let size = physmap_size();
        assert_gt!(size, 0);

        expect_true!(is_physmap_phys_addr(PAddr(0)));
        expect_true!(is_physmap_phys_addr(PAddr(size / 2)));
        expect_true!(is_physmap_phys_addr(PAddr(size - 1)));
        expect_false!(is_physmap_phys_addr(PAddr(size)));
        expect_false!(is_physmap_phys_addr(PAddr(usize::MAX)));
    }

    /// Verifies `paddr_to_physmap`, `physmap_to_paddr`, and pointer conversion round-tripping.
    #[test]
    fn physmap_round_trip() {
        let base = physmap_base();
        let size = physmap_size();
        assert_gt!(base, 0);
        assert_gt!(size, 0);

        let sample_paddrs =
            [PAddr(0), PAddr(page::SIZE.min(size - 1)), PAddr(size / 2), PAddr(size - 1)];

        for pa in sample_paddrs {
            let va = paddr_to_physmap(pa);
            expect_eq!(va.0, base + pa.0);
            expect_true!(is_physmap_addr(va));
            expect_eq!(physmap_to_paddr(va).0, pa.0);

            let const_ptr: *const u8 = paddr_to_physmap_ptr(pa);
            expect_eq!(const_ptr.addr(), va.0);

            let mut_ptr: *mut u8 = paddr_to_physmap_mut(pa);
            expect_eq!(mut_ptr.addr(), va.0);
        }
    }
}
