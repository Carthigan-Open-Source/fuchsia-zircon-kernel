// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::{bitfield_repr, layout};
use regio::riscv64::{Csr, encoding};

use crate::paging::{
    AccessPermissions, PageTableEntry, PagingScheme, PagingSettings, VirtualAddressExtension,
};

/// The width of the page offset of an address; a PPN is an address with this
/// many low bits dropped.
const PAGE_OFFSET_BITS: u32 = 12;

/// The width of each VPN[i] field of a virtual address, which is the number
/// of bits of address translated by each level.
const VPN_FIELD_BITS: u32 = 9;

/// [riscv/priv]: 4.1.11  Supervisor Address Translation and Protection Register (satp)
pub const SATP: Csr<encoding::satp, SupervisorAddressTranslationAndProtection> = Csr::new();

#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum TranslationMode {
    Bare = 0, // No translation or protection.
    // 1-7 are reserved for standard use.
    Sv39 = 8,
    Sv48 = 9,
    Sv57 = 10,
    Sv64 = 11,
    // 12-13 are reserved for standard use.
    // 14-15 are reserved for custom use.
}

/// The levels of Sv39, Sv48, and Sv57 paging, from the root down. The
/// numeric value gives the conventional level number, which is also the
/// number of levels beneath it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PagingLevel {
    L4 = 4,
    L3 = 3,
    L2 = 2,
    L1 = 1,
    L0 = 0,
}

const ALL_LEVELS: [PagingLevel; 5] =
    [PagingLevel::L4, PagingLevel::L3, PagingLevel::L2, PagingLevel::L1, PagingLevel::L0];

/// Implements [`PagingScheme`] for a scheme differing from the others only in
/// the levels it walks.
macro_rules! impl_paging_scheme {
    ($scheme:ty, $levels:expr) => {
        impl PagingScheme for $scheme {
            type Entry = Pte;

            const LEVELS: &'static [PagingLevel] = $levels;
            const MAX_PHYSICAL_ADDRESS_SIZE: u32 = MAX_PHYSICAL_ADDRESS_SIZE;
            const TABLE_ALIGNMENT_LOG2: u32 = PAGE_OFFSET_BITS;
            const NUM_TABLE_ENTRIES_LOG2: u32 = VPN_FIELD_BITS;
            const EXECUTE_ONLY_ALLOWED: bool = true;
            const NON_TERMINAL_ACCESS_PERMISSIONS: bool = false;
            const VIRTUAL_ADDRESS_EXTENSION: VirtualAddressExtension =
                VirtualAddressExtension::Canonical;

            fn level_can_be_terminal(_level: PagingLevel, _state: &()) -> bool {
                true
            }
        }
    };
}

/// Sv39: 3 levels of paging with 39-bit virtual addresses.
pub struct Sv39;
impl_paging_scheme!(Sv39, ALL_LEVELS.split_at(2).1);

/// Sv48: 4 levels of paging with 48-bit virtual addresses.
pub struct Sv48;
impl_paging_scheme!(Sv48, ALL_LEVELS.split_at(1).1);

/// Sv57: 5 levels of paging with 57-bit virtual addresses.
pub struct Sv57;
impl_paging_scheme!(Sv57, &ALL_LEVELS);

/// The widest physical address a PTE can reference: its PPN plus the page
/// offset.
const MAX_PHYSICAL_ADDRESS_SIZE: u32 =
    PAGE_OFFSET_BITS + (Pte::PPN_MASK >> Pte::PPN_SHIFT).count_ones();

layout!({
    /// The layout of [`SATP`].
    pub struct SupervisorAddressTranslationAndProtection(u64);
    {
        let mode @ 63..60: TranslationMode;
        let asid @ 59..44;
        let ppn @ 43..0;
    }
});

impl SupervisorAddressTranslationAndProtection {
    /// Returns the root page table physical address.
    #[inline]
    pub fn root_address(&self) -> u64 {
        self.ppn() << PAGE_OFFSET_BITS
    }

    /// Sets the root page table physical address, which must be page-aligned.
    #[inline]
    pub fn set_root_address(&mut self, addr: u64) -> &mut Self {
        assert!(
            addr.is_multiple_of(1u64 << PAGE_OFFSET_BITS),
            "root address {addr:#x} is not page-aligned"
        );
        self.set_ppn(addr >> PAGE_OFFSET_BITS)
    }
}

/// The physical memory type of a leaf page table entry, as encoded by its
/// PBMT field when the Svpbmt extension is available. Without that extension,
/// the field must be zero, which is also the PMA encoding (meaning the memory
/// type is governed by the Physical Memory Attributes instead).
///
/// [riscv/priv]: 4.8  "Svpbmt" Standard Extension for Page-Based Memory Types
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum MemoryType {
    /// None: governed by the Physical Memory Attributes.
    Pma = 0,
    /// Non-cacheable, idempotent, weakly-ordered (RVWMO) main memory.
    Nc = 1,
    /// Non-cacheable, non-idempotent, strongly-ordered (I/O ordering) I/O.
    Io = 2,
}

layout!({
    /// A page table entry. The format is shared across all levels and across
    /// the Sv39, Sv48, and Sv57 schemes.
    ///
    /// [riscv/priv]: 4.4.1  Addressing and Memory Protection (Sv39)
    pub struct Pte(u64);
    {
        /// When the Svnapot extension is available, indicates that this entry
        /// is part of a larger Naturally Aligned Power-of-2 (NAPOT) range;
        /// RES0 otherwise.
        let n @ 63;
        /// Memory type; RES0 in non-leaf entries and without Svpbmt.
        let pbmt @ 62..61: MemoryType;
        let __ @ 60..54;
        /// Physical page number. In a leaf entry, the low bits below the
        /// level's page alignment must be zero.
        let ppn @ 53..10;
        /// Reserved for supervisor software; ignored by hardware.
        let rsw @ 9..8;
        /// Dirty.
        let d @ 7;
        /// Accessed.
        let a @ 6;
        /// Global.
        let g @ 5;
        /// U-mode accessible (and S-mode accessible iff sstatus.SUM).
        let u @ 4;
        /// Executable. XWR all clear means the PPN references a next-level
        /// table; -W- and XW- are reserved.
        let x @ 3;
        /// Writable.
        let w @ 2;
        /// Readable.
        let r @ 1;
        /// Valid. If clear, all other bits are ignored by hardware.
        let v @ 0;
    }
});

impl PageTableEntry for Pte {
    type Level = PagingLevel;
    type MemoryType = MemoryType;
    type SystemState = ();

    #[inline]
    fn present(&self) -> bool {
        self.v()
    }

    #[inline]
    fn terminal(&self, _level: PagingLevel) -> bool {
        self.r() || self.x()
    }

    #[inline]
    fn address(&self, _level: PagingLevel) -> u64 {
        self.ppn() << PAGE_OFFSET_BITS
    }

    #[inline]
    fn access(&self, level: PagingLevel, _state: &()) -> AccessPermissions {
        if !self.terminal(level) {
            return AccessPermissions::all();
        }
        let mut access = AccessPermissions::empty();
        access.set(AccessPermissions::READABLE, self.r());
        access.set(AccessPermissions::WRITABLE, self.w());
        access.set(AccessPermissions::EXECUTABLE, self.x());
        access.set(AccessPermissions::USER_ACCESSIBLE, self.u());
        access
    }

    #[inline]
    fn accessed(&self, level: PagingLevel) -> bool {
        self.terminal(level) && self.a()
    }

    #[inline]
    fn global(&self, level: PagingLevel, _state: &()) -> bool {
        self.terminal(level) && self.g()
    }

    #[inline]
    fn memory(&self, _level: PagingLevel, _state: &()) -> MemoryType {
        self.pbmt()
    }

    fn set(
        &mut self,
        level: PagingLevel,
        _state: &(),
        settings: &PagingSettings<MemoryType>,
    ) -> &mut Self {
        let (addr, alignment_bits) = match *settings {
            PagingSettings::NotPresent => {
                self.set_v(false);
                return self;
            }
            PagingSettings::NonTerminal { address, access } => {
                assert!(level != PagingLevel::L0, "L0 entries must be terminal");
                // Since access permissions cannot be applied to non-terminal
                // levels to constrain later ones, the provided permissions here
                // are expected to be maximally permissive.
                assert!(
                    access == AccessPermissions::all(),
                    "non-terminal access permissions must be maximally permissive"
                );
                // Intermediate levels leave RWXU (and PBMT/A/D/G) cleared.
                *self = Self::new();

                // A page table is page-aligned.
                (address, PAGE_OFFSET_BITS)
            }
            PagingSettings::Terminal { address, access, memory, global } => {
                assert!(
                    access.readable() || access.executable(),
                    "terminal entries must be readable or executable"
                );
                assert!(access.readable() || !access.writable(), "writable pages must be readable");
                *self = Self::new();
                self.set_r(access.readable())
                    .set_w(access.writable())
                    .set_x(access.executable())
                    .set_u(access.user_accessible())
                    .set_pbmt(memory)
                    .set_a(true)
                    .set_d(access.writable())
                    .set_g(global);

                // A page mapped at a level must have the alignment of the
                // virtual addresses translated there.
                (address, PAGE_OFFSET_BITS + VPN_FIELD_BITS * (level as u32))
            }
        };
        self.set_v(true);

        assert!(
            addr.is_multiple_of(1u64 << alignment_bits),
            "{level:?} address {addr:#x} expected to have an alignment of {:#x}",
            1u64 << alignment_bits
        );
        let ppn = addr >> PAGE_OFFSET_BITS;
        assert!(
            ppn <= Self::PPN_MASK >> Self::PPN_SHIFT,
            "address {addr:#x} exceeds the PPN field"
        );
        self.set_ppn(ppn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_scheme() {
        assert_eq!(Sv57::LEVELS, &ALL_LEVELS);
        assert_eq!(Sv48::LEVELS, &ALL_LEVELS[1..]);
        assert_eq!(Sv39::LEVELS, &ALL_LEVELS[2..]);
        assert_eq!(Sv39::PAGE_SIZE, 0x1000);
        assert_eq!(Sv39::TABLE_SIZE, 0x1000);
        assert_eq!(Sv39::NUM_TABLE_ENTRIES, 512);
        assert_eq!(Sv39::VIRTUAL_ADDRESS_SIZE, 39);
        assert_eq!(Sv48::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(Sv57::VIRTUAL_ADDRESS_SIZE, 57);
        assert_eq!(Sv39::MAX_PHYSICAL_ADDRESS_SIZE, 56);
        assert!(Sv39::EXECUTE_ONLY_ALLOWED);
        assert!(!Sv39::NON_TERMINAL_ACCESS_PERMISSIONS);
        assert_eq!(Sv39::VIRTUAL_ADDRESS_EXTENSION, VirtualAddressExtension::Canonical);

        for level in ALL_LEVELS {
            assert!(Sv57::level_can_be_terminal(level, &()));
        }
    }

    #[test]
    fn satp() {
        let mut satp = SupervisorAddressTranslationAndProtection::new();
        satp.set_mode(TranslationMode::Sv39).set_asid(0x12).set_root_address(0x8000_0000);
        assert_eq!(satp.mode(), TranslationMode::Sv39);
        assert_eq!(satp.asid(), 0x12);
        assert_eq!(satp.root_address(), 0x8000_0000);
        assert_eq!(satp.ppn(), 0x8_0000);
    }

    #[test]
    fn set_not_present() {
        // A zeroed entry stays zeroed.
        let mut entry = Pte::new();
        entry.set(PagingLevel::L2, &(), &PagingSettings::NotPresent);
        assert!(!entry.present());
        assert_eq!(entry.bits(), 0);

        // Only the presence of an already-present entry is cleared; all other
        // bits are preserved.
        let level = PagingLevel::L1;
        let mut entry = Pte::new();
        entry.set(
            level,
            &(),
            &PagingSettings::Terminal {
                address: 0x4020_0000,
                access: AccessPermissions::READABLE | AccessPermissions::WRITABLE,
                memory: MemoryType::Io,
                global: true,
            },
        );
        assert!(entry.present());
        let mut expected = entry;
        expected.set_v(false);

        entry.set(level, &(), &PagingSettings::NotPresent);
        assert!(!entry.present());
        assert_eq!(entry, expected);
        assert_ne!(entry.bits(), 0);
    }

    #[test]
    fn set_non_terminal() {
        const ADDRESS: u64 = 0x8000_1000;

        for level in [PagingLevel::L4, PagingLevel::L3, PagingLevel::L2, PagingLevel::L1] {
            let mut entry = Pte::new();
            entry.set(
                level,
                &(),
                &PagingSettings::NonTerminal { address: ADDRESS, access: AccessPermissions::all() },
            );
            assert!(entry.present(), "{level:?}");
            assert!(!entry.terminal(level), "{level:?}");
            assert_eq!(entry.address(level), ADDRESS, "{level:?}");

            // RWXU (and PBMT/A/D/G) are cleared in the entry itself, but a
            // non-terminal entry reports as maximally permissive.
            assert!(!entry.r() && !entry.w() && !entry.x() && !entry.u(), "{level:?}");
            assert!(!entry.a() && !entry.d() && !entry.g(), "{level:?}");
            assert_eq!(entry.pbmt(), MemoryType::Pma, "{level:?}");
            assert_eq!(entry.access(level, &()), AccessPermissions::all(), "{level:?}");
            assert!(!entry.accessed(level), "{level:?}");
            assert!(!entry.global(level, &()), "{level:?}");
        }
    }

    #[test]
    fn set_terminal() {
        let r = AccessPermissions::READABLE;
        let w = AccessPermissions::WRITABLE;
        let x = AccessPermissions::EXECUTABLE;
        let u = AccessPermissions::USER_ACCESSIBLE;

        for level in
            [PagingLevel::L4, PagingLevel::L3, PagingLevel::L2, PagingLevel::L1, PagingLevel::L0]
        {
            // A page mapped at a level must have the alignment of the virtual
            // addresses translated there.
            let address = 1u64 << (PAGE_OFFSET_BITS + VPN_FIELD_BITS * (level as u32));

            // -W- and XW- are reserved.
            for supervisor in [r, r | w, r | x, r | w | x, x] {
                for access in [supervisor, supervisor | u] {
                    for memory in [MemoryType::Pma, MemoryType::Nc, MemoryType::Io] {
                        for global in [false, true] {
                            let context =
                                format!("{level:?}, {access:?}, {memory:?}, global={global}");

                            let mut entry = Pte::new();
                            entry.set(
                                level,
                                &(),
                                &PagingSettings::Terminal { address, access, memory, global },
                            );
                            assert!(entry.present(), "{context}");
                            assert!(entry.terminal(level), "{context}");
                            assert_eq!(entry.address(level), address, "{context}");
                            assert_eq!(entry.access(level, &()), access, "{context}");
                            assert!(entry.accessed(level), "{context}");
                            assert_eq!(entry.global(level, &()), global, "{context}");
                            assert_eq!(entry.memory(level, &()), memory, "{context}");
                            assert_eq!(
                                entry.d(),
                                access.writable(),
                                "dirty should follow writability: {context}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn set_repopulates_across_formats() {
        let level = PagingLevel::L1;
        let non_terminal =
            PagingSettings::NonTerminal { address: 0x1000, access: AccessPermissions::all() };
        let mut fresh_non_terminal = Pte::new();
        fresh_non_terminal.set(level, &(), &non_terminal);

        let mut entry = Pte::new();
        entry.set(
            level,
            &(),
            &PagingSettings::Terminal {
                address: 0x4020_0000,
                access: AccessPermissions::READABLE | AccessPermissions::WRITABLE,
                memory: MemoryType::Io,
                global: true,
            },
        );
        assert!(entry.terminal(level));

        // Repopulating a terminal entry as non-terminal clears PBMT/A/D/G/RWXU,
        // as well as any bits not represented by the settings.
        entry.set_rsw(0b11).set_n(true);
        entry.set(level, &(), &non_terminal);
        assert_eq!(entry, fresh_non_terminal);
    }
}
