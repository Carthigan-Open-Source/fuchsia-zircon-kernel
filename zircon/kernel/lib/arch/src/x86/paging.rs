// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::layout;

use crate::paging::{
    AccessPermissions, PageTableEntry, PagingScheme, PagingSettings, VirtualAddressExtension,
};

/// The levels of 4- and 5-level long mode paging, from the root down.
///
/// [intel/vol3]: Table 4-2.  Paging Structures in the Different Paging Modes
/// [amd/vol2]: Figure 5-1.  Virtual to Physical Address Translation - Long Mode
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PagingLevel {
    /// Page Map Level 5 Table.
    Pml5Table,
    /// Page Map Level 4 Table.
    Pml4Table,
    PageDirectoryPointerTable,
    PageDirectory,
    PageTable,
}

const ALL_LEVELS: [PagingLevel; 5] = [
    PagingLevel::Pml5Table,
    PagingLevel::Pml4Table,
    PagingLevel::PageDirectoryPointerTable,
    PagingLevel::PageDirectory,
    PagingLevel::PageTable,
];

/// The system state influencing x86 paging.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SystemPagingState {
    /// Whether 1GiB pages may be mapped.
    pub page1gb: bool,
}

/// Implements [`PagingScheme`] for a scheme differing from the others only in
/// the levels it walks.
macro_rules! impl_paging_scheme {
    ($scheme:ty, $levels:expr) => {
        impl PagingScheme for $scheme {
            type Entry = PagingStructureEntry;

            const LEVELS: &'static [PagingLevel] = $levels;
            const MAX_PHYSICAL_ADDRESS_SIZE: u32 = 52;
            const TABLE_ALIGNMENT_LOG2: u32 = 12;
            const NUM_TABLE_ENTRIES_LOG2: u32 = 9;
            const EXECUTE_ONLY_ALLOWED: bool = false;
            const NON_TERMINAL_ACCESS_PERMISSIONS: bool = true;
            const VIRTUAL_ADDRESS_EXTENSION: VirtualAddressExtension =
                VirtualAddressExtension::Canonical;

            fn level_can_be_terminal(level: PagingLevel, state: &SystemPagingState) -> bool {
                match level {
                    PagingLevel::Pml5Table | PagingLevel::Pml4Table => false,
                    PagingLevel::PageDirectoryPointerTable => state.page1gb,
                    PagingLevel::PageDirectory | PagingLevel::PageTable => true,
                }
            }
        }
    };
}

/// 4-level long mode paging, with 48-bit virtual addresses.
pub struct FourLevelPaging;
impl_paging_scheme!(FourLevelPaging, ALL_LEVELS.split_at(1).1);

/// 5-level long mode paging, with 57-bit virtual addresses.
pub struct FiveLevelPaging;
impl_paging_scheme!(FiveLevelPaging, &ALL_LEVELS);

layout!({
    /// A paging structure entry at any level.
    ///
    /// Several bits change meaning by level and by whether the entry maps a
    /// page ("terminal") rather than referencing the next structure: bit 7
    /// (PS or PAT), bit 12 (address or PAT), bits [62:59] (PKE or ignored),
    /// and the extent of the address field. These are declared below by bit
    /// position and interpreted by the level-aware accessors in the `impl`.
    ///
    /// [intel/vol3]: Figure 4-11.  Formats of CR3 and Paging-Structure Entries
    /// with 4-Level Paging and 5-Level Paging
    /// [amd/vol2]: 5.3  Long-Mode Page Translation
    pub struct PagingStructureEntry(u64);
    {
        /// eXecute Disable (or NX - No eXecute - on AMD).
        let xd @ 63;
        /// Protection KEy (or MPK - Memory Protection Key - on AMD) for
        /// terminal entries; ignored otherwise. See [`Self::pke`].
        let pke_62_59 @ 62..59;
        // Ignored by hardware and available to software.
        let __ @ 58..52;
        // Base address bits [51:13]; see [`Self::address`].
        let __ @ 51..13;
        /// Base address bit 12, or PAT for terminal PDPTEs and PDEs. See
        /// [`Self::address`] and [`Self::pat`].
        let address_or_pat_12 @ 12;
        /// AVaiLable to software.
        let avl @ 11..9;
        /// Global; only meaningful in terminal entries.
        let g @ 8;
        /// PS (Page Size) for PDPTEs and PDEs, PAT for PTEs; reserved
        /// otherwise. See [`Self::ps`] and [`Self::pat`].
        let ps_or_pat_7 @ 7;
        /// Dirty.
        let d @ 6;
        /// Accessed.
        let a @ 5;
        /// Page-level Cache Disable.
        let pcd @ 4;
        /// Page-level Write-Through.
        let pwt @ 3;
        /// User/Supervisor.
        let u_s @ 2;
        /// Read/Write.
        let r_w @ 1;
        /// Present.
        let p @ 0;
    }
});

impl PagingStructureEntry {
    const fn ps_applicable(level: PagingLevel) -> bool {
        matches!(level, PagingLevel::PageDirectoryPointerTable | PagingLevel::PageDirectory)
    }

    /// Whether the entry maps a page (as opposed to referencing the paging
    /// structure at the next level) at the given level.
    pub const fn terminal(&self, level: PagingLevel) -> bool {
        match level {
            PagingLevel::PageTable => true,
            PagingLevel::PageDirectoryPointerTable | PagingLevel::PageDirectory => {
                self.ps_or_pat_7()
            }
            PagingLevel::Pml5Table | PagingLevel::Pml4Table => false,
        }
    }

    /// "Page Size", available only at the PDPTE and PDE levels, indicates a
    /// terminal entry.
    pub const fn ps(&self, level: PagingLevel) -> Option<bool> {
        if Self::ps_applicable(level) { Some(self.ps_or_pat_7()) } else { None }
    }

    /// Sets PS, which is only valid at the PDPTE and PDE levels.
    pub const fn set_ps(&mut self, level: PagingLevel, ps: bool) -> &mut Self {
        assert!(Self::ps_applicable(level), "PS is only valid at the PDPTE and PDE levels");
        self.set_ps_or_pat_7(ps)
    }

    /// "Page Attribute Table", available only in terminal entries, indirectly
    /// indicates the memory type used to reference the associated page.
    pub const fn pat(&self, level: PagingLevel) -> Option<bool> {
        if !self.terminal(level) {
            return None;
        }
        Some(match level {
            PagingLevel::PageTable => self.ps_or_pat_7(),
            _ => self.address_or_pat_12(),
        })
    }

    /// Sets PAT, which is only valid in terminal entries.
    pub const fn set_pat(&mut self, level: PagingLevel, pat: bool) -> &mut Self {
        assert!(self.terminal(level), "PAT is only valid in terminal entries");
        match level {
            PagingLevel::PageTable => self.set_ps_or_pat_7(pat),
            _ => self.set_address_or_pat_12(pat),
        }
    }

    /// "Protection KEy", available in terminal entries, may be used to control
    /// access rights (when supported).
    pub const fn pke(&self, level: PagingLevel) -> Option<u8> {
        if self.terminal(level) { Some(self.pke_62_59()) } else { None }
    }

    /// Sets PKE, which is only valid in terminal entries.
    pub const fn set_pke(&mut self, level: PagingLevel, pke: u8) -> &mut Self {
        assert!(self.terminal(level), "PKE is only valid in terminal entries");
        self.set_pke_62_59(pke)
    }

    /// The physical address of the paging structure at the next level, or
    /// that of the mapped page if the entry is terminal.
    pub const fn address(&self, level: PagingLevel) -> u64 {
        match self.page_size(level) {
            PageSize::Size4K => Address4K(self.0).address(),
            PageSize::Size2M => Address2M(self.0).address(),
            PageSize::Size1G => Address1G(self.0).address(),
        }
    }

    /// Sets the physical address, which must be aligned to the size of what
    /// it references: a paging structure, or the page mapped at the level.
    ///
    /// If the entry is intended to be terminal, that must be set first.
    ///
    /// # Panics
    ///
    /// Panics if `addr` is not so aligned or exceeds the width of the address
    /// field.
    pub const fn set_address(&mut self, level: PagingLevel, addr: u64) -> &mut Self {
        self.0 = match self.page_size(level) {
            PageSize::Size4K => {
                assert!(
                    addr & !Address4K::ADDRESS_MASK == 0,
                    "address is misaligned or too wide for a paging structure or 4KiB page"
                );
                Address4K(self.0).set_address(addr).bits()
            }
            PageSize::Size2M => {
                assert!(
                    addr & !Address2M::ADDRESS_MASK == 0,
                    "address is misaligned or too wide for a 2MiB page"
                );
                Address2M(self.0 & !Address2M::RSVD0_MASK).set_address(addr).bits()
            }
            PageSize::Size1G => {
                assert!(
                    addr & !Address1G::ADDRESS_MASK == 0,
                    "address is misaligned or too wide for a 1GiB page"
                );
                Address1G(self.0 & !Address1G::RSVD0_MASK).set_address(addr).bits()
            }
        };
        self
    }

    /// The size of what the entry's address references at the given level: a
    /// paging structure (which is page-sized) or a page.
    const fn page_size(&self, level: PagingLevel) -> PageSize {
        match level {
            PagingLevel::PageDirectoryPointerTable if self.terminal(level) => PageSize::Size1G,
            PagingLevel::PageDirectory if self.terminal(level) => PageSize::Size2M,
            _ => PageSize::Size4K,
        }
    }
}

impl PageTableEntry for PagingStructureEntry {
    type Level = PagingLevel;

    /// Memory configuration is not page-based for x86. Rather, it is managed
    /// through the MTRR MSRs.
    type MemoryType = ();

    type SystemState = SystemPagingState;

    fn present(&self) -> bool {
        self.p()
    }

    fn terminal(&self, level: PagingLevel) -> bool {
        PagingStructureEntry::terminal(self, level)
    }

    fn address(&self, level: PagingLevel) -> u64 {
        PagingStructureEntry::address(self, level)
    }

    fn access(&self, _level: PagingLevel, _state: &SystemPagingState) -> AccessPermissions {
        let mut access = AccessPermissions::READABLE;
        access.set(AccessPermissions::WRITABLE, self.r_w());
        access.set(AccessPermissions::EXECUTABLE, !self.xd());
        access.set(AccessPermissions::USER_ACCESSIBLE, self.u_s());
        access
    }

    fn accessed(&self, _level: PagingLevel) -> bool {
        self.a()
    }

    fn global(&self, level: PagingLevel, _state: &SystemPagingState) -> bool {
        self.terminal(level) && self.g()
    }

    fn memory(&self, _level: PagingLevel, _state: &SystemPagingState) {}

    fn set(
        &mut self,
        level: PagingLevel,
        state: &SystemPagingState,
        settings: &PagingSettings<()>,
    ) -> &mut Self {
        let (terminal, address, access, global) = match *settings {
            PagingSettings::NotPresent => {
                self.set_p(false);
                return self;
            }
            PagingSettings::NonTerminal { address, access } => (false, address, access, false),
            PagingSettings::Terminal { address, access, memory: (), global } => {
                (true, address, access, global)
            }
        };
        *self = Self::new();
        self.set_p(true);

        match level {
            PagingLevel::PageTable => {
                assert!(terminal, "page table entries are always terminal");
            }
            PagingLevel::PageDirectoryPointerTable => {
                assert!(!terminal || state.page1gb, "1GiB pages are not supported");
                self.set_ps_or_pat_7(terminal);
            }
            PagingLevel::PageDirectory => {
                self.set_ps_or_pat_7(terminal);
            }
            PagingLevel::Pml5Table | PagingLevel::Pml4Table => {
                assert!(!terminal, "PML4 and PML5 entries cannot be terminal");
            }
        }

        assert!(access.readable(), "x86 pages are always readable");
        self.set_r_w(access.writable())
            .set_xd(!access.executable())
            .set_u_s(access.user_accessible())
            .set_a(true);

        if terminal {
            self.set_d(access.writable()).set_g(global);
        }
        self.set_address(level, address)
    }
}

/// The sizes of pages (and paging structures) referenced by entries.
enum PageSize {
    Size4K,
    Size2M,
    Size1G,
}

// The address field of an entry depends on what it references. These views
// over an entry give each; bits below the field are PAT (for terminal PDPTEs
// and PDEs) or reserved.
layout!({
    /// The address of a paging structure or a 4KiB page.
    struct Address4K(u64);
    {
        #[unshifted]
        let address @ 51..12;
    }
});

layout!({
    /// The address of a 2MiB page, as mapped by a terminal PDE.
    struct Address2M(u64);
    {
        #[unshifted]
        let address @ 51..21;
        let __ @ 20..13 = 0;
    }
});

layout!({
    /// The address of a 1GiB page, as mapped by a terminal PDPTE.
    struct Address1G(u64);
    {
        #[unshifted]
        let address @ 51..30;
        let __ @ 29..13 = 0;
    }
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_scheme() {
        use PagingLevel::{
            PageDirectory, PageDirectoryPointerTable, PageTable, Pml4Table, Pml5Table,
        };

        assert_eq!(FiveLevelPaging::LEVELS, &ALL_LEVELS);
        assert_eq!(FourLevelPaging::LEVELS, &ALL_LEVELS[1..]);
        assert_eq!(FourLevelPaging::PAGE_SIZE, 0x1000);
        assert_eq!(FourLevelPaging::TABLE_SIZE, 0x1000);
        assert_eq!(FourLevelPaging::NUM_TABLE_ENTRIES, 512);
        assert_eq!(FourLevelPaging::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(FiveLevelPaging::VIRTUAL_ADDRESS_SIZE, 57);

        assert_eq!(FourLevelPaging::MAX_PHYSICAL_ADDRESS_SIZE, 52);
        assert_eq!(FiveLevelPaging::MAX_PHYSICAL_ADDRESS_SIZE, 52);
        assert!(!FourLevelPaging::EXECUTE_ONLY_ALLOWED);
        assert!(!FiveLevelPaging::EXECUTE_ONLY_ALLOWED);
        assert!(FourLevelPaging::NON_TERMINAL_ACCESS_PERMISSIONS);
        assert!(FiveLevelPaging::NON_TERMINAL_ACCESS_PERMISSIONS);
        assert_eq!(FourLevelPaging::VIRTUAL_ADDRESS_EXTENSION, VirtualAddressExtension::Canonical);
        assert_eq!(FiveLevelPaging::VIRTUAL_ADDRESS_EXTENSION, VirtualAddressExtension::Canonical);

        let state = SystemPagingState { page1gb: false };
        assert!(!FiveLevelPaging::level_can_be_terminal(Pml5Table, &state));
        assert!(!FourLevelPaging::level_can_be_terminal(Pml4Table, &state));
        assert!(!FourLevelPaging::level_can_be_terminal(PageDirectoryPointerTable, &state));
        assert!(FourLevelPaging::level_can_be_terminal(
            PageDirectoryPointerTable,
            &SystemPagingState { page1gb: true }
        ));
        assert!(FourLevelPaging::level_can_be_terminal(PageDirectory, &state));
        assert!(FourLevelPaging::level_can_be_terminal(PageTable, &state));
    }

    #[test]
    fn ignored_bits_are_decodable() {
        // Bits [58:52] are ignored by hardware and may carry software metadata.
        let entry = PagingStructureEntry::from(0x7fu64 << 52);
        assert_eq!(entry.bits(), 0x7f << 52);
    }

    #[test]
    fn terminality_by_level() {
        // Bit 7 set everywhere; only PDPTEs and PDEs read it as PS.
        let entry = PagingStructureEntry::from(1u64 << 7);
        assert!(!entry.terminal(PagingLevel::Pml5Table));
        assert!(!entry.terminal(PagingLevel::Pml4Table));
        assert!(entry.terminal(PagingLevel::PageDirectoryPointerTable));
        assert!(entry.terminal(PagingLevel::PageDirectory));
        assert!(entry.terminal(PagingLevel::PageTable));

        let entry = PagingStructureEntry::from(0u64);
        assert!(!entry.terminal(PagingLevel::PageDirectoryPointerTable));
        assert!(!entry.terminal(PagingLevel::PageDirectory));
        assert!(entry.terminal(PagingLevel::PageTable));
    }

    #[test]
    fn bit7_is_ps_or_pat() {
        let entry = PagingStructureEntry::from(1u64 << 7);
        for level in [PagingLevel::Pml5Table, PagingLevel::Pml4Table] {
            assert_eq!(entry.ps(level), None);
            assert_eq!(entry.pat(level), None);
        }
        for level in [PagingLevel::PageDirectoryPointerTable, PagingLevel::PageDirectory] {
            assert_eq!(entry.ps(level), Some(true));
            // Terminal, so PAT is bit 12 here, which is clear.
            assert_eq!(entry.pat(level), Some(false));
        }
        assert_eq!(entry.ps(PagingLevel::PageTable), None);
        assert_eq!(entry.pat(PagingLevel::PageTable), Some(true));

        // Setting PAT in a PTE writes bit 7.
        let mut entry = PagingStructureEntry::new();
        entry.set_pat(PagingLevel::PageTable, true);
        assert_eq!(entry.bits(), 1 << 7);
        assert_eq!(entry.pat(PagingLevel::PageTable), Some(true));
        entry.set_pat(PagingLevel::PageTable, false);
        assert_eq!(entry.bits(), 0);
        assert_eq!(entry.pat(PagingLevel::PageTable), Some(false));
    }

    #[test]
    fn bit12_is_address_or_pat() {
        let level = PagingLevel::PageDirectory;
        let mut entry = PagingStructureEntry::from(1u64 << 12);

        // Non-terminal: bit 12 is part of the address.
        assert_eq!(entry.pat(level), None);
        assert_eq!(entry.address(level), 1 << 12);

        // Terminal: bit 12 is PAT and excluded from the address.
        entry.set_ps(level, true);
        assert_eq!(entry.pat(level), Some(true));
        assert_eq!(entry.address(level), 0);

        // PTEs are always terminal, but their PAT lives in bit 7.
        let entry = PagingStructureEntry::from(1u64 << 12);
        assert_eq!(entry.pat(PagingLevel::PageTable), Some(false));
        assert_eq!(entry.address(PagingLevel::PageTable), 1 << 12);
    }

    #[test]
    fn pke_only_when_terminal() {
        let mut entry = PagingStructureEntry::from(0xau64 << 59);
        let level = PagingLevel::PageDirectory;
        assert_eq!(entry.pke(level), None);
        entry.set_ps(level, true);
        assert_eq!(entry.pke(level), Some(0xa));
        assert_eq!(entry.pke(PagingLevel::PageTable), Some(0xa));
        assert_eq!(entry.pke(PagingLevel::Pml4Table), None);
    }

    #[test]
    fn set_address_by_level() {
        for level in ALL_LEVELS {
            let mut entry = PagingStructureEntry::new();
            entry.set_address(level, 0xf_ffff_ffff_f000);
            assert_eq!(entry.address(level), 0xf_ffff_ffff_f000);
        }

        // Repurposing a non-terminal entry in-place into a large page clears
        // the newly reserved lower address bits while preserving PAT.
        for (level, old_addr, new_addr) in [
            (PagingLevel::PageDirectory, 0x001f_f000, 0x4020_0000),
            (PagingLevel::PageDirectoryPointerTable, 0x3fff_f000, 0x8000_0000),
        ] {
            let mut fresh = PagingStructureEntry::new();
            fresh.set_ps(level, true).set_pat(level, true).set_address(level, new_addr);

            let mut repurposed = PagingStructureEntry::new();
            repurposed.set_address(level, old_addr);
            repurposed.set_ps(level, true).set_pat(level, true).set_address(level, new_addr);

            assert_eq!(repurposed, fresh);
            assert_eq!(repurposed.address(level), new_addr);
            assert_eq!(repurposed.pat(level), Some(true));
        }
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide for a 2MiB page")]
    fn set_address_rejects_misaligned_2mib_page() {
        let level = PagingLevel::PageDirectory;
        PagingStructureEntry::new().set_ps(level, true).set_address(level, 0x1000);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide for a 1GiB page")]
    fn set_address_rejects_misaligned_1gib_page() {
        let level = PagingLevel::PageDirectoryPointerTable;
        PagingStructureEntry::new().set_ps(level, true).set_address(level, 0x20_0000);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide for a paging structure or 4KiB page")]
    fn set_address_rejects_misaligned_4kib_page() {
        PagingStructureEntry::new().set_address(PagingLevel::PageTable, 0x800);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide for a paging structure or 4KiB page")]
    fn set_address_rejects_out_of_range_address() {
        PagingStructureEntry::new().set_address(PagingLevel::PageTable, 1 << 52);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide for a 2MiB page")]
    fn set_rejects_misaligned_terminal_address() {
        let state = SystemPagingState { page1gb: true };
        PagingStructureEntry::new().set(
            PagingLevel::PageDirectory,
            &state,
            &PagingSettings::Terminal {
                address: 0x1000,
                access: AccessPermissions::READABLE,
                memory: (),
                global: false,
            },
        );
    }

    #[test]
    #[should_panic(expected = "PKE is only valid in terminal entries")]
    fn set_pke_rejects_non_terminal() {
        PagingStructureEntry::new().set_pke(PagingLevel::PageDirectory, 0xa);
    }

    #[test]
    fn set_not_present() {
        let state = SystemPagingState { page1gb: true };

        // Zeroed entry.
        let mut entry = PagingStructureEntry::new();
        entry.set(PagingLevel::Pml4Table, &state, &PagingSettings::NotPresent);
        assert_eq!(entry.bits(), 0);
        assert!(!entry.p());
        assert!(!entry.present());

        // Already-present entry: clearing present clears only the P bit.
        let level = PagingLevel::PageDirectory;
        entry.set(
            level,
            &state,
            &PagingSettings::Terminal {
                address: 0x4020_0000,
                access: AccessPermissions::READABLE | AccessPermissions::WRITABLE,
                memory: (),
                global: true,
            },
        );
        let mut expected = entry;
        expected.set_p(false);
        entry.set(level, &state, &PagingSettings::NotPresent);
        assert!(!entry.present());
        assert_eq!(entry, expected);
    }

    #[test]
    fn set_non_terminal() {
        let state = SystemPagingState { page1gb: true };

        for level in [
            PagingLevel::Pml5Table,
            PagingLevel::Pml4Table,
            PagingLevel::PageDirectoryPointerTable,
            PagingLevel::PageDirectory,
        ] {
            for access in [
                AccessPermissions::all(),
                AccessPermissions::READABLE,
                AccessPermissions::READABLE | AccessPermissions::WRITABLE,
                AccessPermissions::READABLE | AccessPermissions::EXECUTABLE,
                AccessPermissions::READABLE | AccessPermissions::USER_ACCESSIBLE,
            ] {
                let mut entry = PagingStructureEntry::new();
                entry.set(
                    level,
                    &state,
                    &PagingSettings::NonTerminal { address: 0x10_1000, access },
                );

                assert!(entry.p());
                assert_eq!(entry.r_w(), access.writable());
                assert_eq!(entry.xd(), !access.executable());
                assert_eq!(entry.u_s(), access.user_accessible());
                assert!(entry.a());
                assert!(!entry.d());
                assert!(!entry.g());

                assert!(entry.present());
                assert!(!PageTableEntry::terminal(&entry, level));
                assert_eq!(PageTableEntry::address(&entry, level), 0x10_1000);
                assert_eq!(entry.access(level, &state), access);
                assert!(entry.accessed(level));
                assert!(!entry.global(level, &state));

                // Even if G is set directly, non-terminal entries are not global.
                entry.set_g(true);
                assert!(!entry.global(level, &state));
            }
        }
    }

    #[test]
    fn set_non_terminal_pdpte_without_page1gb() {
        let state = SystemPagingState { page1gb: false };
        let level = PagingLevel::PageDirectoryPointerTable;

        let mut entry = PagingStructureEntry::new();
        entry.set(
            level,
            &state,
            &PagingSettings::NonTerminal { address: 0x10_1000, access: AccessPermissions::all() },
        );
        assert!(entry.present());
        assert!(!PageTableEntry::terminal(&entry, level));
        assert_eq!(PageTableEntry::address(&entry, level), 0x10_1000);
    }

    #[test]
    #[should_panic(expected = "1GiB pages are not supported")]
    fn set_rejects_terminal_pdpte_without_page1gb() {
        let state = SystemPagingState { page1gb: false };
        PagingStructureEntry::new().set(
            PagingLevel::PageDirectoryPointerTable,
            &state,
            &PagingSettings::Terminal {
                address: 0x8000_0000,
                access: AccessPermissions::READABLE,
                memory: (),
                global: false,
            },
        );
    }

    #[test]
    fn set_terminal() {
        let state = SystemPagingState { page1gb: true };

        // The highest aligned address at each level.
        for (level, addr) in [
            (PagingLevel::PageTable, 0xf_ffff_ffff_f000),
            (PagingLevel::PageDirectory, 0xf_ffff_ffe0_0000),
            (PagingLevel::PageDirectoryPointerTable, 0xf_ffff_c000_0000),
        ] {
            for (access, global) in [
                (AccessPermissions::READABLE, false),
                (AccessPermissions::READABLE | AccessPermissions::USER_ACCESSIBLE, true),
                (
                    AccessPermissions::READABLE
                        | AccessPermissions::WRITABLE
                        | AccessPermissions::EXECUTABLE,
                    true,
                ),
            ] {
                let mut entry = PagingStructureEntry::new();
                entry.set(
                    level,
                    &state,
                    &PagingSettings::Terminal { address: addr, access, memory: (), global },
                );

                assert!(entry.p());
                assert_eq!(entry.r_w(), access.writable());
                assert_eq!(entry.xd(), !access.executable());
                assert_eq!(entry.u_s(), access.user_accessible());
                assert!(entry.a());
                assert_eq!(entry.d(), access.writable());
                assert_eq!(entry.g(), global);
                if level == PagingLevel::PageTable {
                    assert_eq!(entry.pat(level), Some(false));
                }

                assert!(entry.present());
                assert!(PageTableEntry::terminal(&entry, level));
                assert_eq!(PageTableEntry::address(&entry, level), addr);
                assert_eq!(entry.access(level, &state), access);
                assert!(entry.accessed(level));
                assert_eq!(entry.global(level, &state), global);
            }
        }
    }

    #[test]
    fn set_repopulates_across_formats() {
        let state = SystemPagingState { page1gb: true };
        let level = PagingLevel::PageDirectory;
        let non_terminal =
            PagingSettings::NonTerminal { address: 0x10_1000, access: AccessPermissions::all() };
        let terminal = PagingSettings::Terminal {
            address: 0x4020_0000,
            access: AccessPermissions::READABLE,
            memory: (),
            global: true,
        };

        let mut fresh_non_terminal = PagingStructureEntry::new();
        fresh_non_terminal.set(level, &state, &non_terminal);
        let mut fresh_terminal = PagingStructureEntry::new();
        fresh_terminal.set(level, &state, &terminal);

        // Repopulating clears stale address, PAT, G, D, and PKE bits.
        let mut reused = fresh_non_terminal;
        reused.set(level, &state, &terminal);
        assert_eq!(reused, fresh_terminal);

        reused.set_pke(level, 0xa).set_pat(level, true);
        reused.set(level, &state, &non_terminal);
        assert_eq!(reused, fresh_non_terminal);
    }
}
