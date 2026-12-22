// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::relaxed_atomic::RelaxedAtomicI64;

/// Defines the state of a VM page (`VmPage`).
#[expect(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum VmPageState {
    FREE = 0,
    ALLOC = 1,
    OBJECT = 2,
    WIRED = 3,
    HEAP = 4,
    /// Allocated to serve arch-specific MMU purposes.
    MMU = 5,
    /// Allocated for platform-specific IOMMU structures.
    IOMMU = 6,
    IPC = 7,
    CACHE = 8,
    SLAB = 9,
    ZRAM = 10,
    FREE_LOANED = 11,
}

impl VmPageState {
    pub const COUNT: usize = Self::FREE_LOANED as usize + 1;

    pub const ALL: [Self; Self::COUNT] = [
        Self::FREE,
        Self::ALLOC,
        Self::OBJECT,
        Self::WIRED,
        Self::HEAP,
        Self::MMU,
        Self::IOMMU,
        Self::IPC,
        Self::CACHE,
        Self::SLAB,
        Self::ZRAM,
        Self::FREE_LOANED,
    ];

    /// Converts a raw `u8` discriminant into a [`VmPageState`] without bounds checking.
    ///
    /// # Safety
    ///
    /// `raw` must be a valid [`VmPageState`] discriminant (`< Self::COUNT as u8`).
    #[inline]
    pub(super) const unsafe fn from_raw_unchecked(raw: u8) -> Self {
        debug_assert!((raw as usize) < Self::COUNT);
        // SAFETY: `VmPageState` is `#[repr(u8)]` with contiguous discriminants `0..Self::COUNT`,
        // and the caller guarantees `raw` is in range.
        unsafe { core::mem::transmute::<u8, Self>(raw) }
    }

    /// Returns the index of `self` as a `usize`.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn as_raw(self) -> u8 {
        self as u8
    }
}

/// Counts of VM pages by state.
#[derive(Debug, Default)]
pub struct VmPageCounts {
    /// See comment in `PerCpu::vm_page_counts` for why we used a `RelaxedAtomic`.
    pub by_state: [RelaxedAtomicI64; VmPageState::COUNT],
}

/// Returns a string description of `state`.
#[inline]
pub const fn page_state_to_string(state: VmPageState) -> &'static str {
    match state {
        VmPageState::FREE => "free",
        VmPageState::ALLOC => "alloc",
        VmPageState::OBJECT => "object",
        VmPageState::WIRED => "wired",
        VmPageState::HEAP => "heap",
        VmPageState::MMU => "mmu",
        VmPageState::IOMMU => "iommu",
        VmPageState::IPC => "ipc",
        VmPageState::CACHE => "cache",
        VmPageState::SLAB => "slab",
        VmPageState::ZRAM => "zram",
        VmPageState::FREE_LOANED => "free_loaned",
    }
}

impl core::fmt::Display for VmPageState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(page_state_to_string(*self))
    }
}

zr::static_assert!(core::mem::size_of::<VmPageState>() == 1);
zr::static_assert!(core::mem::align_of::<VmPageState>() == 1);
zr::static_assert!({
    let mut i = 0;
    while i < VmPageState::COUNT {
        assert!(VmPageState::ALL[i].index() == i);
        i += 1;
    }
    true
});
