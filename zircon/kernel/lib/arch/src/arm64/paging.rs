// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stage 1, VMSAv8-64 translation table descriptors with 48-bit output
//! addresses.
//!
//! The descriptor formats are the same across translation granules save for
//! the position of their address fields and which formats are valid at which
//! level; see [`Granule`].

use core::fmt;
use core::marker::PhantomData;

use bitrs::{bitfield_repr, layout, multilayout};
use regio::traits::ReadReg;

use super::{
    CurrentEl, HypervisorConfigurationRegister, MairAttribute, MemoryAttrIndirectionRegister,
    ShareabilityAttribute,
};
use crate::paging::{
    AccessPermissions, PageTableEntry, PagingScheme, PagingSettings, VirtualAddressExtension,
};

/// [arm/v8]: D5.2  The VMSAv8-64 address translation system
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressTranslationLevel {
    Minus1,
    L0,
    L1,
    L2,
    L3,
}

/// Classifies a stage 1 translation regime by whether it applies to two
/// Exception levels (EL0 and a higher EL) or a single Exception level.
///
/// [arm/v8]: D5.1  About the VMSAv8-64 address translation system
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranslationRegime {
    /// Applies to EL0 and a higher Exception level (EL1&0, or EL2&0 when
    /// HCR_EL2.E2H == 1).
    DualEl,
    /// Applies to a single Exception level (EL2 when HCR_EL2.E2H == 0, or EL3).
    SingleEl,
}

impl TranslationRegime {
    /// Determines the active stage 1 translation regime from `CurrentEL` and
    /// (at EL2) `HCR_EL2.E2H`.
    #[cfg(target_arch = "aarch64")]
    pub fn read() -> Self {
        Self::from_regs(super::CURRENT_EL.read(), super::HCR_EL2)
    }

    /// Determines the active stage 1 translation regime from `current_el`,
    /// reading `hcr_el2` only when executing at EL2.
    pub fn from_regs(
        current_el: CurrentEl,
        hcr_el2: impl ReadReg<HypervisorConfigurationRegister>,
    ) -> Self {
        match current_el.el() {
            1 => Self::DualEl,
            2 => {
                if hcr_el2.read().e2h() {
                    Self::DualEl
                } else {
                    Self::SingleEl
                }
            }
            3 => Self::SingleEl,
            el => panic!("unsupported exception level: {el}"),
        }
    }
}

/// The system state influencing stage 1 translation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SystemPagingState {
    /// The MAIR_ELx value of the regime, against which the memory attribute
    /// indices of terminal descriptors are resolved.
    pub mair: MemoryAttrIndirectionRegister,
    /// The shareability attribute applied to terminal descriptors.
    pub shareability: ShareabilityAttribute,
    /// The active stage 1 translation regime, which determines the meaning of
    /// the access permission, execute-never, and nG descriptor fields.
    pub regime: TranslationRegime,
}

/// Data access permissions for terminal entries. Single-EL regimes have no
/// EL0; the `Supervisor*` encodings are reserved in single-EL regimes, where
/// `ReadWrite` and `ReadOnly` encode supervisor read/write and read-only.
///
/// [arm/v8]: Table D5-28  Data access permissions for stage 1 translations
/// [arm/v8]: Table D5-29  Data access permissions for stage 1 translations
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum DataAccessPermissions {
    /// Dual-EL regimes: supervisor read/write, EL0 no access.
    /// Single-EL regimes: reserved.
    SupervisorReadWrite = 0b00,
    /// Dual-EL regimes: supervisor and EL0 read/write.
    /// Single-EL regimes: read/write.
    ReadWrite = 0b01,
    /// Dual-EL regimes: supervisor read-only, EL0 no access.
    /// Single-EL regimes: reserved.
    SupervisorReadOnly = 0b10,
    /// Dual-EL regimes: supervisor and EL0 read-only.
    /// Single-EL regimes: read-only.
    ReadOnly = 0b11,
}

impl DataAccessPermissions {
    const fn from_access(regime: TranslationRegime, access: AccessPermissions) -> Self {
        match regime {
            TranslationRegime::DualEl => match (access.writable(), access.user_accessible()) {
                (true, true) => Self::ReadWrite,
                (true, false) => Self::SupervisorReadWrite,
                (false, true) => Self::ReadOnly,
                (false, false) => Self::SupervisorReadOnly,
            },
            TranslationRegime::SingleEl => {
                // Single-EL regimes have no EL0; Supervisor* encodings are
                // reserved, so ReadWrite and ReadOnly are used instead.
                assert!(!access.user_accessible(), "single-EL regimes have no EL0");
                if access.writable() { Self::ReadWrite } else { Self::ReadOnly }
            }
        }
    }

    const fn writable(self) -> bool {
        matches!(self, Self::SupervisorReadWrite | Self::ReadWrite)
    }

    const fn user_accessible(self, regime: TranslationRegime) -> bool {
        match regime {
            TranslationRegime::DualEl => matches!(self, Self::ReadWrite | Self::ReadOnly),
            TranslationRegime::SingleEl => {
                // Single-EL regimes have no EL0.
                false
            }
        }
    }
}

/// Hierarchical data access restrictions for table entries. Single-EL regimes
/// have no EL0, so only `NoEffect` and `NoWriteAccess` are valid; the
/// `*El0Access` encodings are reserved.
///
/// [arm/v8]: D5.4.5  Hierarchical control of data access permissions
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum TableAccessPermissions {
    NoEffect = 0b00,
    NoEl0Access = 0b01,
    NoWriteAccess = 0b10,
    NoWriteOrEl0Access = 0b11,
}

impl TableAccessPermissions {
    const fn from_access(regime: TranslationRegime, access: AccessPermissions) -> Self {
        match regime {
            TranslationRegime::DualEl => match (access.writable(), access.user_accessible()) {
                (true, true) => Self::NoEffect,
                (true, false) => Self::NoEl0Access,
                (false, true) => Self::NoWriteAccess,
                (false, false) => Self::NoWriteOrEl0Access,
            },
            TranslationRegime::SingleEl => {
                // Single-EL regimes have no EL0; *El0Access encodings are reserved.
                if access.writable() { Self::NoEffect } else { Self::NoWriteAccess }
            }
        }
    }

    const fn writable(self) -> bool {
        matches!(self, Self::NoEffect | Self::NoEl0Access)
    }

    const fn user_accessible(self, regime: TranslationRegime) -> bool {
        match regime {
            TranslationRegime::DualEl => matches!(self, Self::NoEffect | Self::NoWriteAccess),
            TranslationRegime::SingleEl => {
                // Single-EL regimes have no EL0.
                false
            }
        }
    }
}

multilayout!({
    /// Unresolved descriptor layout backing [`Descriptor`]: only
    /// the bits common to all formats are exposed.
    #[bitrs(raw)]
    #[repr(transparent)]
    struct RawDescriptor(u64);

    /// A descriptor referencing the table at the next level. The table
    /// address is granule-dependent; see [`TableDescriptor::address`].
    ///
    /// [arm/v8]: D5.3.1  VMSAv8-64 translation table level 0, level 1, and
    /// level 2 descriptor formats
    #[bitrs(table)]
    pub struct TableDescriptor(u64);

    /// A descriptor mapping a block of memory. The output address is
    /// granule-dependent; see [`BlockDescriptor::address`].
    ///
    /// [arm/v8]: D5.3.1  VMSAv8-64 translation table level 0, level 1, and
    /// level 2 descriptor formats
    /// [arm/v8]: D5.3.3  Memory attribute fields in the VMSAv8-64 Translation
    /// Table format descriptors
    #[bitrs(block)]
    pub struct BlockDescriptor(u64);

    /// A descriptor mapping a page. The output address is granule-dependent;
    /// see [`PageDescriptor::address`].
    ///
    /// [arm/v8]: D5.3.2  Armv8 translation table level 3 descriptor formats
    /// [arm/v8]: D5.3.3  Memory attribute fields in the VMSAv8-64 Translation
    /// Table format descriptors
    #[bitrs(page)]
    pub struct PageDescriptor(u64);

    {
        let __ @ 49..48;
        let valid @ 0;
    }

    #[raw]
    {
        /// Set for table and page descriptors; clear for block descriptors.
        /// Disambiguating table from page requires the level.
        let table_or_page @ 1;
    }

    #[any(table, page)]
    {
        let __ @ 1 = 1;
    }

    #[table]
    {
        /// Non-Secure, for tables.
        let ns_table @ 63;
        /// Access permissions, for tables.
        let ap_table @ 62..61: TableAccessPermissions;
        /// Unprivileged eXecute Never (or XNTable in single-EL regimes), for
        /// tables.
        let uxn_table @ 60;
        /// Privileged eXecute Never (or RES0 in single-EL regimes), for tables.
        let pxn_table @ 59;
        let __ @ 58..50;
        // The table address and RES0 bits, whose split depends on the
        // granule; see [`TableDescriptor::address`].
        let __ @ 47..2;
    }

    #[any(block, page)]
    {
        let __ @ 63;
        /// Page-Based Hardware Attributes.
        let pbha @ 62..59;
        let __ @ 58..55;
        /// Unprivileged eXecute Never (or XN in single-EL regimes).
        let uxn @ 54;
        /// Privileged eXecute Never (or RES0 in single-EL regimes).
        let pxn @ 53;
        let contiguous @ 52;
        /// Dirty Bit Modifier.
        let dbm @ 51;
        /// Guarded Page (FEAT_BTI).
        let gp @ 50;
        /// Not Global (RES0 in single-EL regimes).
        let ng @ 11;
        /// Access Flag.
        let af @ 10;
        /// SHareability.
        let sh @ 9..8: ShareabilityAttribute;
        /// Access Permissions.
        let ap @ 7..6: DataAccessPermissions;
        /// Non-Secure.
        let ns @ 5;
        /// Index into MAIR_ELx.
        let attr_index @ 4..2;
    }

    #[block]
    {
        // The output address and RES0 bits, whose split depends on the
        // granule and level; see [`BlockDescriptor::address`].
        let __ @ 47..17;
        /// Block translation entry (FEAT_BBM).
        let nt @ 16;
        let __ @ 15..12;
        let __ @ 1 = 0;
    }

    #[page]
    {
        // The output address and RES0 bits, whose split depends on the
        // granule; see [`PageDescriptor::address`].
        let __ @ 47..12;
    }
});

impl TableDescriptor {
    /// The physical address of the next-level translation table.
    pub fn address<G: Granule>(&self) -> u64 {
        G::table_address(*self)
    }

    /// Sets the physical address of the next-level translation table.
    pub fn set_address<G: Granule>(&mut self, addr: u64) -> &mut Self {
        G::set_table_address(self, addr);
        self
    }
}

impl BlockDescriptor {
    /// The output physical address of the mapped block at `level`.
    pub fn address<G: Granule>(&self, level: AddressTranslationLevel) -> u64 {
        G::block_address(*self, level)
    }

    /// Sets the output physical address of the mapped block at `level`.
    pub fn set_address<G: Granule>(
        &mut self,
        level: AddressTranslationLevel,
        addr: u64,
    ) -> &mut Self {
        G::set_block_address(self, level, addr);
        self
    }
}

impl PageDescriptor {
    /// The output physical address of the mapped page.
    pub fn address<G: Granule>(&self) -> u64 {
        G::page_address(*self)
    }

    /// Sets the output physical address of the mapped page.
    pub fn set_address<G: Granule>(&mut self, addr: u64) -> &mut Self {
        G::set_page_address(self, addr);
        self
    }
}

/// A translation descriptor resolved to its format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolvedDescriptor {
    Table(TableDescriptor),
    Block(BlockDescriptor),
    Page(PageDescriptor),
}

/// The settable fields shared by the two terminal formats, block and page;
/// see [`set_terminal`].
trait TerminalDescriptor {
    fn set_ap(&mut self, ap: DataAccessPermissions);
    fn set_uxn(&mut self, uxn: bool);
    fn set_pxn(&mut self, pxn: bool);
    fn set_af(&mut self, af: bool);
    fn set_ng(&mut self, ng: bool);
    fn set_sh(&mut self, sh: ShareabilityAttribute);
    fn set_attr_index(&mut self, index: u8);
}

impl TerminalDescriptor for BlockDescriptor {
    fn set_ap(&mut self, ap: DataAccessPermissions) {
        BlockDescriptor::set_ap(self, ap);
    }
    fn set_uxn(&mut self, uxn: bool) {
        BlockDescriptor::set_uxn(self, uxn);
    }
    fn set_pxn(&mut self, pxn: bool) {
        BlockDescriptor::set_pxn(self, pxn);
    }
    fn set_af(&mut self, af: bool) {
        BlockDescriptor::set_af(self, af);
    }
    fn set_ng(&mut self, ng: bool) {
        BlockDescriptor::set_ng(self, ng);
    }
    fn set_sh(&mut self, sh: ShareabilityAttribute) {
        BlockDescriptor::set_sh(self, sh);
    }
    fn set_attr_index(&mut self, index: u8) {
        BlockDescriptor::set_attr_index(self, index);
    }
}

impl TerminalDescriptor for PageDescriptor {
    fn set_ap(&mut self, ap: DataAccessPermissions) {
        PageDescriptor::set_ap(self, ap);
    }
    fn set_uxn(&mut self, uxn: bool) {
        PageDescriptor::set_uxn(self, uxn);
    }
    fn set_pxn(&mut self, pxn: bool) {
        PageDescriptor::set_pxn(self, pxn);
    }
    fn set_af(&mut self, af: bool) {
        PageDescriptor::set_af(self, af);
    }
    fn set_ng(&mut self, ng: bool) {
        PageDescriptor::set_ng(self, ng);
    }
    fn set_sh(&mut self, sh: ShareabilityAttribute) {
        PageDescriptor::set_sh(self, sh);
    }
    fn set_attr_index(&mut self, index: u8) {
        PageDescriptor::set_attr_index(self, index);
    }
}

/// Applies the settings shared by block and page descriptors.
fn set_terminal<Desc: TerminalDescriptor>(
    desc: &mut Desc,
    state: &SystemPagingState,
    access: AccessPermissions,
    memory: MairAttribute,
    global: bool,
) {
    assert!(access.readable(), "terminal descriptors are always readable");
    let attr_index = state.mair.index_of(memory).unwrap_or_else(|| {
        panic!("memory attribute {:?} not configured in MAIR ({:#x})", memory, state.mair.bits())
    });
    let ng = match state.regime {
        TranslationRegime::DualEl => !global,
        // [arm/v8]: D5.3.3  Memory attribute fields in the VMSAv8-64
        // Translation Table format descriptors
        // In single-EL regimes, nG is RES0 (there are no ASIDs).
        TranslationRegime::SingleEl => false,
    };
    desc.set_af(true);
    desc.set_ng(ng);
    desc.set_sh(state.shareability);
    desc.set_attr_index(attr_index as u8);
    desc.set_ap(DataAccessPermissions::from_access(state.regime, access));
    // [arm/v8]: Table D5-33  Stage 1 access permissions for instruction
    // execution for a translation regime that applies to a single Exception
    // level
    // [arm/v8]: Table D5-34  Stage 1 access permissions for instruction
    // execution for a translation regime that applies to EL0 and a higher
    // Exception level
    match state.regime {
        TranslationRegime::DualEl => {
            // Set UXN to disallow EL0 execution; user-executable pages are not
            // supported.
            desc.set_uxn(true);
            desc.set_pxn(!access.executable());
        }
        TranslationRegime::SingleEl => {
            // In single-EL regimes, UXN is XN and PXN is RES0.
            desc.set_uxn(!access.executable());
            desc.set_pxn(false);
        }
    }
}

mod sealed {
    /// Seals [`Granule`](super::Granule) against outside implementations.
    pub trait Sealed {}
}

/// What a translation granule determines about descriptors: where their
/// address fields lie and which formats are valid at which level.
///
/// This trait is sealed: it cannot be implemented outside of this crate.
///
/// [arm/v8]: D5.2.4  Memory translation granule size
pub trait Granule: sealed::Sealed {
    /// The log2 size of the granule, which is the size and alignment of a
    /// translation table and the smallest page.
    const SIZE_LOG2: u32;

    /// The log2 number of descriptors in a translation table.
    const NUM_TABLE_ENTRIES_LOG2: u32 =
        Self::SIZE_LOG2 - (size_of::<RawDescriptor>() as u32).ilog2();

    /// Whether a table descriptor is valid at `level`.
    fn table_valid(level: AddressTranslationLevel) -> bool;

    /// Whether a block descriptor is valid at `level`.
    fn block_valid(level: AddressTranslationLevel) -> bool;

    /// Whether a page descriptor is valid at `level`.
    fn page_valid(level: AddressTranslationLevel) -> bool;

    /// The physical address of the next-level translation table referenced by
    /// `desc`; see [`TableDescriptor::address`].
    fn table_address(desc: TableDescriptor) -> u64;

    /// Sets the physical address of the next-level translation table
    /// referenced by `desc`; see [`TableDescriptor::set_address`].
    ///
    /// # Panics
    ///
    /// Panics if `addr` is not granule-aligned or exceeds the width of the
    /// address field.
    fn set_table_address(desc: &mut TableDescriptor, addr: u64);

    /// The output physical address of the block mapped by `desc` at `level`;
    /// see [`BlockDescriptor::address`].
    ///
    /// # Panics
    ///
    /// Panics if [`Self::block_valid`] is false for `level`.
    fn block_address(desc: BlockDescriptor, level: AddressTranslationLevel) -> u64;

    /// Sets the output physical address of the block mapped by `desc` at
    /// `level`; see [`BlockDescriptor::set_address`].
    ///
    /// # Panics
    ///
    /// Panics if [`Self::block_valid`] is false for `level`, or if `addr` is
    /// not aligned to the size of a block at `level` or exceeds the width of
    /// the address field.
    fn set_block_address(desc: &mut BlockDescriptor, level: AddressTranslationLevel, addr: u64);

    /// The output physical address of the page mapped by `desc`; see
    /// [`PageDescriptor::address`].
    fn page_address(desc: PageDescriptor) -> u64;

    /// Sets the output physical address of the page mapped by `desc`; see
    /// [`PageDescriptor::set_address`].
    ///
    /// # Panics
    ///
    /// Panics if `addr` is not granule-aligned or exceeds the width of the
    /// address field.
    fn set_page_address(desc: &mut PageDescriptor, addr: u64);
}

layout!({
    /// The table address of a table descriptor with a 4KiB granule.
    struct TableAddress4K(u64);
    {
        #[unshifted]
        let address @ 47..12;
    }
});

layout!({
    /// The output address of a level 1 (1GiB) block descriptor with a 4KiB
    /// granule.
    struct BlockAddress4KL1(u64);
    {
        #[unshifted]
        let address @ 47..30;
    }
});

layout!({
    /// The output address of a level 2 (2MiB) block descriptor with a 4KiB
    /// granule.
    struct BlockAddress4KL2(u64);
    {
        #[unshifted]
        let address @ 47..21;
    }
});

layout!({
    /// The output address of a page descriptor with a 4KiB granule.
    struct PageAddress4K(u64);
    {
        #[unshifted]
        let address @ 47..12;
    }
});

/// The 4KiB translation granule.
pub struct Granule4K;

impl sealed::Sealed for Granule4K {}

impl Granule for Granule4K {
    const SIZE_LOG2: u32 = 12;

    fn table_valid(level: AddressTranslationLevel) -> bool {
        use AddressTranslationLevel::{L0, L1, L2};
        matches!(level, L0 | L1 | L2)
    }

    fn block_valid(level: AddressTranslationLevel) -> bool {
        use AddressTranslationLevel::{L1, L2};
        matches!(level, L1 | L2)
    }

    fn page_valid(level: AddressTranslationLevel) -> bool {
        matches!(level, AddressTranslationLevel::L3)
    }

    fn table_address(desc: TableDescriptor) -> u64 {
        TableAddress4K(desc.bits()).address()
    }

    fn set_table_address(desc: &mut TableDescriptor, addr: u64) {
        assert!(
            addr & !TableAddress4K::ADDRESS_MASK == 0,
            "table address {addr:#x} is misaligned or too wide"
        );
        *desc = TableDescriptor::from(TableAddress4K(desc.bits()).set_address(addr).bits());
    }

    fn block_address(desc: BlockDescriptor, level: AddressTranslationLevel) -> u64 {
        match level {
            AddressTranslationLevel::L1 => BlockAddress4KL1(desc.bits()).address(),
            AddressTranslationLevel::L2 => BlockAddress4KL2(desc.bits()).address(),
            _ => panic!("{level:?} cannot have a block descriptor"),
        }
    }

    fn set_block_address(desc: &mut BlockDescriptor, level: AddressTranslationLevel, addr: u64) {
        let bits = match level {
            AddressTranslationLevel::L1 => {
                assert!(
                    addr & !BlockAddress4KL1::ADDRESS_MASK == 0,
                    "block address {addr:#x} is misaligned or too wide for {level:?}"
                );
                // Write through the wider L2 field so that bits 29:21, which are
                // RES0 at L1, are cleared as well.
                BlockAddress4KL2(desc.bits()).set_address(addr).bits()
            }
            AddressTranslationLevel::L2 => {
                assert!(
                    addr & !BlockAddress4KL2::ADDRESS_MASK == 0,
                    "block address {addr:#x} is misaligned or too wide for {level:?}"
                );
                BlockAddress4KL2(desc.bits()).set_address(addr).bits()
            }
            _ => panic!("{level:?} cannot have a block descriptor"),
        };
        *desc = BlockDescriptor::from(bits);
    }

    fn page_address(desc: PageDescriptor) -> u64 {
        PageAddress4K(desc.bits()).address()
    }

    fn set_page_address(desc: &mut PageDescriptor, addr: u64) {
        assert!(
            addr & !PageAddress4K::ADDRESS_MASK == 0,
            "page address {addr:#x} is misaligned or too wide"
        );
        *desc = PageDescriptor::from(PageAddress4K(desc.bits()).set_address(addr).bits());
    }
}

/// A translation table descriptor of as-yet-unresolved format, interpreted
/// under granule `G`; see [`Descriptor::resolve`].
///
/// [arm/v8]: D5.3  VMSAv8-64 Translation Table format descriptors
#[repr(transparent)]
pub struct Descriptor<G: Granule>(RawDescriptor, PhantomData<G>);

impl<G: Granule> Descriptor<G> {
    /// Returns a zeroed (invalid) descriptor.
    pub const fn new() -> Self {
        Self(RawDescriptor::new(), PhantomData)
    }

    /// Returns the raw underlying descriptor bits.
    pub const fn bits(self) -> u64 {
        self.0.bits()
    }

    /// Resolves the descriptor's format at `level`, or returns `None` if
    /// `table_or_page` encodes a format that is not valid at `level` for `G`
    /// (for example, a zeroed descriptor at L0 or L3 with a 4KiB granule).
    pub fn resolve(self, level: AddressTranslationLevel) -> Option<ResolvedDescriptor> {
        if !self.0.table_or_page() {
            G::block_valid(level).then_some(ResolvedDescriptor::Block(BlockDescriptor(self.bits())))
        } else if G::page_valid(level) {
            Some(ResolvedDescriptor::Page(PageDescriptor(self.bits())))
        } else if G::table_valid(level) {
            Some(ResolvedDescriptor::Table(TableDescriptor(self.bits())))
        } else {
            None
        }
    }
}

// Implemented by hand so as not to impose the derived bounds on `G`.
impl<G: Granule> Clone for Descriptor<G> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<G: Granule> Copy for Descriptor<G> {}
impl<G: Granule> PartialEq for Descriptor<G> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<G: Granule> Eq for Descriptor<G> {}
impl<G: Granule> Default for Descriptor<G> {
    fn default() -> Self {
        Self(RawDescriptor::default(), PhantomData)
    }
}
impl<G: Granule> fmt::Debug for Descriptor<G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Descriptor")
            .field("table_or_page", &self.0.table_or_page())
            .field("valid", &self.0.valid())
            .field("bits", &format_args!("{:#018x}", self.bits()))
            .finish()
    }
}

impl<G: Granule> From<u64> for Descriptor<G> {
    fn from(bits: u64) -> Self {
        Self(RawDescriptor::from(bits), PhantomData)
    }
}

impl<G: Granule> From<Descriptor<G>> for u64 {
    fn from(desc: Descriptor<G>) -> Self {
        desc.bits()
    }
}

impl<G: Granule> From<ResolvedDescriptor> for Descriptor<G> {
    fn from(descriptor: ResolvedDescriptor) -> Self {
        match descriptor {
            ResolvedDescriptor::Table(table) => table.into(),
            ResolvedDescriptor::Block(block) => block.into(),
            ResolvedDescriptor::Page(page) => page.into(),
        }
    }
}

impl<G: Granule> From<TableDescriptor> for Descriptor<G> {
    fn from(table: TableDescriptor) -> Self {
        Self(RawDescriptor(table.0), PhantomData)
    }
}

impl<G: Granule> From<BlockDescriptor> for Descriptor<G> {
    fn from(block: BlockDescriptor) -> Self {
        Self(RawDescriptor(block.0), PhantomData)
    }
}

impl<G: Granule> From<PageDescriptor> for Descriptor<G> {
    fn from(page: PageDescriptor) -> Self {
        Self(RawDescriptor(page.0), PhantomData)
    }
}

impl<G: Granule> PageTableEntry for Descriptor<G> {
    type Level = AddressTranslationLevel;
    type MemoryType = MairAttribute;
    type SystemState = SystemPagingState;

    fn present(&self) -> bool {
        self.0.valid()
    }

    fn terminal(&self, level: AddressTranslationLevel) -> bool {
        matches!(
            self.resolve(level),
            Some(ResolvedDescriptor::Block(_) | ResolvedDescriptor::Page(_))
        )
    }

    fn address(&self, level: AddressTranslationLevel) -> u64 {
        match self.resolve(level) {
            Some(ResolvedDescriptor::Table(table)) => table.address::<G>(),
            Some(ResolvedDescriptor::Block(block)) => block.address::<G>(level),
            Some(ResolvedDescriptor::Page(page)) => page.address::<G>(),
            // An encoding that is reserved at `level` is treated by hardware
            // as invalid (a translation fault) even with the valid bit set,
            // so it reads here as unmapped.
            None => 0,
        }
    }

    fn access(
        &self,
        level: AddressTranslationLevel,
        state: &SystemPagingState,
    ) -> AccessPermissions {
        // [arm/v8]: Table D5-28  Data access permissions for stage 1 translations
        // [arm/v8]: Table D5-29  Data access permissions for stage 1 translations
        // [arm/v8]: D5.4.5  Hierarchical control of data access permissions
        let (writable, user_accessible, uxn, pxn) = match self.resolve(level) {
            Some(ResolvedDescriptor::Table(table)) => {
                let ap_table = table.ap_table();
                (
                    ap_table.writable(),
                    ap_table.user_accessible(state.regime),
                    table.uxn_table(),
                    table.pxn_table(),
                )
            }
            Some(ResolvedDescriptor::Block(block)) => {
                let ap = block.ap();
                (ap.writable(), ap.user_accessible(state.regime), block.uxn(), block.pxn())
            }
            Some(ResolvedDescriptor::Page(page)) => {
                let ap = page.ap();
                (ap.writable(), ap.user_accessible(state.regime), page.uxn(), page.pxn())
            }
            // An encoding that is reserved at `level` is treated by hardware
            // as invalid (a translation fault) even with the valid bit set,
            // so it reads here as unmapped.
            None => return AccessPermissions::READABLE,
        };

        // [arm/v8]: Table D5-33  Stage 1 access permissions for instruction
        // execution for a translation regime that applies to a single Exception
        // level
        // [arm/v8]: Table D5-34  Stage 1 access permissions for instruction
        // execution for a translation regime that applies to EL0 and a higher
        // Exception level
        let executable = match state.regime {
            // PXN(Table) governs supervisor execution; UXN(Table) governs EL0.
            TranslationRegime::DualEl => !pxn,
            // UXN(Table) is XN(Table); PXN(Table) is RES0.
            TranslationRegime::SingleEl => !uxn,
        };

        let mut access = AccessPermissions::READABLE;
        access.set(AccessPermissions::WRITABLE, writable);
        access.set(AccessPermissions::EXECUTABLE, executable);
        access.set(AccessPermissions::USER_ACCESSIBLE, user_accessible);
        access
    }

    fn accessed(&self, level: AddressTranslationLevel) -> bool {
        match self.resolve(level) {
            Some(ResolvedDescriptor::Block(block)) => block.af(),
            Some(ResolvedDescriptor::Page(page)) => page.af(),
            Some(ResolvedDescriptor::Table(_)) | None => false,
        }
    }

    fn global(&self, level: AddressTranslationLevel, state: &SystemPagingState) -> bool {
        // [arm/v8]: D5.3.3  Memory attribute fields in the VMSAv8-64
        // Translation Table format descriptors
        match (self.resolve(level), state.regime) {
            (Some(ResolvedDescriptor::Block(block)), TranslationRegime::DualEl) => !block.ng(),
            (Some(ResolvedDescriptor::Page(page)), TranslationRegime::DualEl) => !page.ng(),
            (
                Some(ResolvedDescriptor::Block(_) | ResolvedDescriptor::Page(_)),
                TranslationRegime::SingleEl,
            ) => {
                // Single-EL regimes have no ASIDs; nG is RES0 and all
                // translations are global.
                true
            }
            (Some(ResolvedDescriptor::Table(_)) | None, _) => false,
        }
    }

    fn memory(&self, level: AddressTranslationLevel, state: &SystemPagingState) -> MairAttribute {
        let attr_index = match self.resolve(level) {
            Some(ResolvedDescriptor::Block(block)) => block.attr_index(),
            Some(ResolvedDescriptor::Page(page)) => page.attr_index(),
            Some(ResolvedDescriptor::Table(_)) | None => {
                panic!("memory() cannot be called on a non-terminal entry")
            }
        };
        state
            .mair
            .attribute(attr_index.into())
            .expect("MAIR attribute has no structured representation")
    }

    /// A present descriptor is built from a clean slate, per the trait's
    /// contract: no prior bits are preserved, including those that `settings`
    /// does not represent (contiguous, PBHA, DBM, GP, nT, NS, and any stale
    /// address or RES0 bits).
    fn set(
        &mut self,
        level: AddressTranslationLevel,
        state: &SystemPagingState,
        settings: &PagingSettings<MairAttribute>,
    ) -> &mut Self {
        let desc = match *settings {
            PagingSettings::NotPresent => {
                self.0.set_valid(false);
                return self;
            }
            PagingSettings::NonTerminal { address, access } => {
                assert!(G::table_valid(level), "{level:?} must be terminal");
                let mut table = *TableDescriptor::new().set_valid(true);
                table.set_ap_table(TableAccessPermissions::from_access(state.regime, access));
                // [arm/v8]: Table D5-33  Stage 1 access permissions for
                // instruction execution for a translation regime that applies
                // to a single Exception level
                // [arm/v8]: Table D5-34  Stage 1 access permissions for
                // instruction execution for a translation regime that applies
                // to EL0 and a higher Exception level
                match state.regime {
                    TranslationRegime::DualEl => {
                        // Set UXNTable to disallow EL0 execution;
                        // user-executable pages are not supported.
                        table.set_uxn_table(true).set_pxn_table(!access.executable());
                    }
                    TranslationRegime::SingleEl => {
                        // In single-EL regimes, UXNTable is XNTable and
                        // PXNTable is RES0.
                        table.set_uxn_table(!access.executable()).set_pxn_table(false);
                    }
                }
                table.set_address::<G>(address);
                ResolvedDescriptor::Table(table)
            }
            PagingSettings::Terminal { address, access, memory, global } => {
                if G::page_valid(level) {
                    let mut page = *PageDescriptor::new().set_valid(true);
                    set_terminal(&mut page, state, access, memory, global);
                    page.set_address::<G>(address);
                    ResolvedDescriptor::Page(page)
                } else {
                    assert!(G::block_valid(level), "{level:?} cannot be terminal");
                    let mut block = *BlockDescriptor::new().set_valid(true);
                    set_terminal(&mut block, state, access, memory, global);
                    block.set_address::<G>(level, address);
                    ResolvedDescriptor::Block(block)
                }
            }
        };

        *self = desc.into();
        self
    }
}

/// Translation levels valid with a 48-bit maximum virtual address width, from
/// the root down.
const LEVELS_48BIT: [AddressTranslationLevel; 4] = [
    AddressTranslationLevel::L0,
    AddressTranslationLevel::L1,
    AddressTranslationLevel::L2,
    AddressTranslationLevel::L3,
];

/// One of the two virtual address ranges, which are configured separately:
/// the lower (0-extended) range by TCR_ELx.T0SZ and the upper (1-extended)
/// range by TCR_EL1.T1SZ (or TCR_EL2.T1SZ when HCR_EL2.E2H == 1). Single-EL
/// regimes (EL2 when HCR_EL2.E2H == 0, or EL3) have only the lower range and
/// no T1SZ field.
pub trait VirtualAddressRange {
    /// How unaddressable virtual address bits are extended in this range.
    const EXTENSION: VirtualAddressExtension;
}

/// The lower virtual address range; see [`VirtualAddressRange`]. This is the
/// only range that exists in single-EL regimes (e.g., EL2 when
/// HCR_EL2.E2H == 0).
pub struct Lower;

impl VirtualAddressRange for Lower {
    const EXTENSION: VirtualAddressExtension = VirtualAddressExtension::Zero;
}

/// The upper virtual address range; see [`VirtualAddressRange`]. This range
/// exists only in dual-EL regimes.
pub struct Upper;

impl VirtualAddressRange for Upper {
    const EXTENSION: VirtualAddressExtension = VirtualAddressExtension::One;
}

/// A stage 1 paging scheme with a 48-bit maximum virtual address width, given
/// by a granule, a number of levels, and a virtual address range. The named
/// configurations are given by the type aliases below.
pub struct ArmPaging<G: Granule, const NUM_LEVELS: usize, R: VirtualAddressRange>(
    PhantomData<(G, R)>,
);

impl<G: Granule, const NUM_LEVELS: usize, R: VirtualAddressRange> PagingScheme
    for ArmPaging<G, NUM_LEVELS, R>
{
    type Entry = Descriptor<G>;

    const LEVELS: &'static [AddressTranslationLevel] = {
        assert!(
            1 <= NUM_LEVELS && NUM_LEVELS <= LEVELS_48BIT.len(),
            "NUM_LEVELS must be in 1..=4 for a 48-bit maximum virtual address width"
        );
        // Absent FEAT_TTST and FEAT_LPA2, TnSZ ranges over 16..=39, giving
        // virtual address widths of 25 through 48 bits.
        let virtual_address_size = G::SIZE_LOG2 + G::NUM_TABLE_ENTRIES_LOG2 * NUM_LEVELS as u32;
        assert!(
            25 <= virtual_address_size && virtual_address_size <= 48,
            "granule and NUM_LEVELS must give a virtual address width in 25..=48"
        );
        LEVELS_48BIT.split_at(LEVELS_48BIT.len() - NUM_LEVELS).1
    };
    const MAX_PHYSICAL_ADDRESS_SIZE: u32 = 48;
    const TABLE_ALIGNMENT_LOG2: u32 = G::SIZE_LOG2;
    const NUM_TABLE_ENTRIES_LOG2: u32 = G::NUM_TABLE_ENTRIES_LOG2;
    const EXECUTE_ONLY_ALLOWED: bool = false;
    const NON_TERMINAL_ACCESS_PERMISSIONS: bool = true;
    const VIRTUAL_ADDRESS_EXTENSION: VirtualAddressExtension = R::EXTENSION;

    fn level_can_be_terminal(level: AddressTranslationLevel, _state: &SystemPagingState) -> bool {
        G::block_valid(level) || G::page_valid(level)
    }
}

/// Lower range, 4KiB pages, 2 levels of paging: 30-bit virtual addresses.
pub type Lower4K30Bit = ArmPaging<Granule4K, 2, Lower>;
/// Lower range, 4KiB pages, 3 levels of paging: 39-bit virtual addresses.
pub type Lower4K39Bit = ArmPaging<Granule4K, 3, Lower>;
/// Lower range, 4KiB pages, 4 levels of paging: 48-bit virtual addresses.
pub type Lower4K48Bit = ArmPaging<Granule4K, 4, Lower>;
/// Upper range, 4KiB pages, 2 levels of paging: 30-bit virtual addresses.
pub type Upper4K30Bit = ArmPaging<Granule4K, 2, Upper>;
/// Upper range, 4KiB pages, 3 levels of paging: 39-bit virtual addresses.
pub type Upper4K39Bit = ArmPaging<Granule4K, 3, Upper>;
/// Upper range, 4KiB pages, 4 levels of paging: 48-bit virtual addresses.
pub type Upper4K48Bit = ArmPaging<Granule4K, 4, Upper>;

#[cfg(test)]
mod tests {
    use regio::testing::ExpectationReg;

    use super::*;
    use crate::arm64::{CacheabilityAttribute, DeviceMemory, MairNormalAttribute};

    const ALL_LEVELS: [AddressTranslationLevel; 5] = [
        AddressTranslationLevel::Minus1,
        AddressTranslationLevel::L0,
        AddressTranslationLevel::L1,
        AddressTranslationLevel::L2,
        AddressTranslationLevel::L3,
    ];

    #[test]
    fn paging_scheme() {
        use AddressTranslationLevel::{L0, L1, L2, L3};

        assert_eq!(Lower4K48Bit::LEVELS, &LEVELS_48BIT);
        assert_eq!(Lower4K39Bit::LEVELS, &[L1, L2, L3]);
        assert_eq!(Lower4K30Bit::LEVELS, &[L2, L3]);
        assert_eq!(Lower4K48Bit::PAGE_SIZE, 0x1000);
        assert_eq!(Lower4K48Bit::TABLE_SIZE, 0x1000);
        assert_eq!(Lower4K48Bit::NUM_TABLE_ENTRIES, 512);
        assert_eq!(Lower4K48Bit::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(Lower4K39Bit::VIRTUAL_ADDRESS_SIZE, 39);
        assert_eq!(Lower4K30Bit::VIRTUAL_ADDRESS_SIZE, 30);

        assert_eq!(Upper4K48Bit::LEVELS, &LEVELS_48BIT);
        assert_eq!(Upper4K39Bit::LEVELS, &[L1, L2, L3]);
        assert_eq!(Upper4K30Bit::LEVELS, &[L2, L3]);
        assert_eq!(Upper4K48Bit::VIRTUAL_ADDRESS_SIZE, 48);
        assert_eq!(Upper4K39Bit::VIRTUAL_ADDRESS_SIZE, 39);
        assert_eq!(Upper4K30Bit::VIRTUAL_ADDRESS_SIZE, 30);

        assert_eq!(Lower4K48Bit::VIRTUAL_ADDRESS_EXTENSION, VirtualAddressExtension::Zero);
        assert_eq!(Upper4K48Bit::VIRTUAL_ADDRESS_EXTENSION, VirtualAddressExtension::One);
        assert_eq!(Lower4K48Bit::MAX_PHYSICAL_ADDRESS_SIZE, 48);
        assert!(!Lower4K48Bit::EXECUTE_ONLY_ALLOWED);
        assert!(Lower4K48Bit::NON_TERMINAL_ACCESS_PERMISSIONS);

        let state = SystemPagingState {
            mair: MemoryAttrIndirectionRegister::new(),
            shareability: ShareabilityAttribute::None,
            regime: TranslationRegime::DualEl,
        };
        assert!(!Lower4K48Bit::level_can_be_terminal(L0, &state));
        assert!(Lower4K48Bit::level_can_be_terminal(L1, &state));
        assert!(Lower4K48Bit::level_can_be_terminal(L2, &state));
        assert!(Lower4K48Bit::level_can_be_terminal(L3, &state));
        assert!(Lower4K39Bit::level_can_be_terminal(L1, &state));
        assert!(Lower4K30Bit::level_can_be_terminal(L2, &state));
    }

    #[test]
    fn resolve() {
        use AddressTranslationLevel::{L0, L1, L2, L3, Minus1};

        let raw =
            Descriptor::<Granule4K>::from(RawDescriptor::new().set_table_or_page(false).bits());
        for level in ALL_LEVELS {
            match raw.resolve(level) {
                Some(ResolvedDescriptor::Block(_)) => {
                    assert!(matches!(level, L1 | L2), "{level:?}")
                }
                None => assert!(matches!(level, Minus1 | L0 | L3), "{level:?}"),
                other => panic!("{level:?}: {other:?}"),
            }
        }

        let raw =
            Descriptor::<Granule4K>::from(RawDescriptor::new().set_table_or_page(true).bits());
        for level in ALL_LEVELS {
            match raw.resolve(level) {
                Some(ResolvedDescriptor::Page(_)) => assert_eq!(level, L3),
                Some(ResolvedDescriptor::Table(_)) => {
                    assert!(matches!(level, L0 | L1 | L2), "{level:?}")
                }
                None => assert_eq!(level, Minus1),
                other => panic!("{level:?}: {other:?}"),
            }
        }

        assert_eq!(
            Descriptor::<Granule4K>::from(TableDescriptor::new()).resolve(L1),
            Some(ResolvedDescriptor::Table(TableDescriptor::new()))
        );
        assert_eq!(
            Descriptor::<Granule4K>::from(BlockDescriptor::new()).resolve(L1),
            Some(ResolvedDescriptor::Block(BlockDescriptor::new()))
        );
        assert_eq!(
            Descriptor::<Granule4K>::from(PageDescriptor::new()).resolve(L3),
            Some(ResolvedDescriptor::Page(PageDescriptor::new()))
        );
    }

    #[test]
    fn translation_regime_from_regs() {
        let el = |n| *CurrentEl::new().set_el(n);
        let hcr = |e2h| *HypervisorConfigurationRegister::new().set_e2h(e2h);

        assert_eq!(
            TranslationRegime::from_regs(el(1), ExpectationReg::new()),
            TranslationRegime::DualEl
        );

        let mut hcr_e2h1 = ExpectationReg::new();
        hcr_e2h1.expect_read(hcr(true));
        assert_eq!(TranslationRegime::from_regs(el(2), hcr_e2h1), TranslationRegime::DualEl);

        let mut hcr_e2h0 = ExpectationReg::new();
        hcr_e2h0.expect_read(hcr(false));
        assert_eq!(TranslationRegime::from_regs(el(2), hcr_e2h0), TranslationRegime::SingleEl);

        assert_eq!(
            TranslationRegime::from_regs(el(3), ExpectationReg::new()),
            TranslationRegime::SingleEl
        );
    }

    const DEVICE: MairAttribute =
        MairAttribute::Device(DeviceMemory::NonGatheringNonReorderingNoEarlyAck);
    const NORMAL: MairAttribute = MairAttribute::Normal(MairNormalAttribute {
        inner: CacheabilityAttribute::WriteBackReadWriteAllocate,
        outer: CacheabilityAttribute::WriteBackReadWriteAllocate,
    });

    fn test_state(regime: TranslationRegime) -> SystemPagingState {
        let mair =
            *MemoryAttrIndirectionRegister::new().set_attribute(0, DEVICE).set_attribute(1, NORMAL);
        SystemPagingState { mair, shareability: ShareabilityAttribute::Inner, regime }
    }

    #[test]
    fn set_not_present() {
        let dual_el = test_state(TranslationRegime::DualEl);
        let single_el = test_state(TranslationRegime::SingleEl);

        // Zeroed entry.
        let mut entry = Descriptor::<Granule4K>::new();
        entry.set(AddressTranslationLevel::L0, &dual_el, &PagingSettings::NotPresent);
        assert_eq!(entry.bits(), 0);
        for level in [AddressTranslationLevel::L0, AddressTranslationLevel::L3] {
            assert!(!entry.present());
            assert!(!entry.terminal(level));
            assert_eq!(entry.access(level, &dual_el), AccessPermissions::READABLE);
            assert!(!entry.accessed(level));
            assert_eq!(entry.address(level), 0);
            assert!(!entry.global(level, &single_el));
        }

        // Already-valid entry: clearing present clears only `valid`.
        let level = AddressTranslationLevel::L2;
        entry.set(
            level,
            &dual_el,
            &PagingSettings::Terminal {
                address: 0x4020_0000,
                access: AccessPermissions::READABLE | AccessPermissions::WRITABLE,
                memory: NORMAL,
                global: true,
            },
        );
        let Some(ResolvedDescriptor::Block(mut expected)) = entry.resolve(level) else {
            panic!("expected block descriptor");
        };
        expected.set_valid(false);

        entry.set(level, &dual_el, &PagingSettings::NotPresent);
        assert!(!entry.present());
        assert_eq!(entry, expected.into());
        assert_eq!(entry.address(level), 0x4020_0000);
    }

    #[test]
    fn set_table() {
        let level = AddressTranslationLevel::L1;
        let addr = 0xffff_ffff_f000;

        for regime in [TranslationRegime::DualEl, TranslationRegime::SingleEl] {
            let state = test_state(regime);
            let cases: &[(bool, bool, bool, TableAccessPermissions)] = match regime {
                TranslationRegime::DualEl => &[
                    (false, false, false, TableAccessPermissions::NoWriteOrEl0Access),
                    (false, true, true, TableAccessPermissions::NoWriteAccess),
                    (true, false, false, TableAccessPermissions::NoEl0Access),
                    (true, true, true, TableAccessPermissions::NoEffect),
                ],
                TranslationRegime::SingleEl => &[
                    (false, false, false, TableAccessPermissions::NoWriteAccess),
                    (false, true, true, TableAccessPermissions::NoWriteAccess),
                    (true, false, false, TableAccessPermissions::NoEffect),
                    (true, true, true, TableAccessPermissions::NoEffect),
                ],
            };
            for &(writable, executable, user_accessible, expected_ap_table) in cases {
                let mut access = AccessPermissions::READABLE;
                if writable {
                    access |= AccessPermissions::WRITABLE;
                }
                if executable {
                    access |= AccessPermissions::EXECUTABLE;
                }
                if user_accessible {
                    access |= AccessPermissions::USER_ACCESSIBLE;
                }

                let mut entry = Descriptor::<Granule4K>::new();
                entry.set(level, &state, &PagingSettings::NonTerminal { address: addr, access });

                let Some(ResolvedDescriptor::Table(table)) = entry.resolve(level) else {
                    panic!("expected table descriptor");
                };
                assert!(table.valid());
                assert_eq!(table.address::<Granule4K>(), addr);
                assert_eq!(table.ap_table(), expected_ap_table);
                match regime {
                    TranslationRegime::DualEl => {
                        assert!(table.uxn_table());
                        assert_eq!(table.pxn_table(), !executable);
                    }
                    TranslationRegime::SingleEl => {
                        assert_eq!(table.uxn_table(), !executable);
                        assert!(!table.pxn_table());
                    }
                }

                assert!(entry.present());
                assert!(!entry.terminal(level));
                assert!(!entry.accessed(level));
                assert_eq!(entry.address(level), addr);
                let effective = entry.access(level, &state);
                assert!(effective.readable());
                assert_eq!(effective.writable(), writable);
                assert_eq!(effective.executable(), executable);
                assert_eq!(
                    effective.user_accessible(),
                    regime == TranslationRegime::DualEl && user_accessible
                );
                assert!(!entry.global(level, &state));
            }
        }
    }

    #[test]
    fn set_terminal() {
        for (level, addr, memory, expected_attr_index) in [
            (AddressTranslationLevel::L1, 0xffff_c000_0000u64, NORMAL, 1),
            (AddressTranslationLevel::L2, 0xffff_ffe0_0000u64, NORMAL, 1),
            (AddressTranslationLevel::L3, 0xffff_ffff_f000u64, DEVICE, 0),
        ] {
            for regime in [TranslationRegime::DualEl, TranslationRegime::SingleEl] {
                let state = test_state(regime);
                let cases: &[(bool, bool, bool, bool, DataAccessPermissions)] = match regime {
                    TranslationRegime::DualEl => &[
                        (false, false, false, false, DataAccessPermissions::SupervisorReadOnly),
                        (false, true, true, true, DataAccessPermissions::ReadOnly),
                        (true, false, false, true, DataAccessPermissions::SupervisorReadWrite),
                        (true, true, true, false, DataAccessPermissions::ReadWrite),
                    ],
                    TranslationRegime::SingleEl => &[
                        (false, false, false, false, DataAccessPermissions::ReadOnly),
                        (false, true, false, true, DataAccessPermissions::ReadOnly),
                        (true, false, false, true, DataAccessPermissions::ReadWrite),
                        (true, true, false, false, DataAccessPermissions::ReadWrite),
                    ],
                };
                for &(writable, executable, user_accessible, global, expected_ap) in cases {
                    let mut access = AccessPermissions::READABLE;
                    if writable {
                        access |= AccessPermissions::WRITABLE;
                    }
                    if executable {
                        access |= AccessPermissions::EXECUTABLE;
                    }
                    if user_accessible {
                        access |= AccessPermissions::USER_ACCESSIBLE;
                    }

                    let mut entry = Descriptor::<Granule4K>::new();
                    entry.set(
                        level,
                        &state,
                        &PagingSettings::Terminal { address: addr, access, memory, global },
                    );

                    let (valid, af, sh, attr_index, uxn, pxn, ng, ap, raw_addr) =
                        match entry.resolve(level) {
                            Some(ResolvedDescriptor::Block(block)) => {
                                assert!(matches!(
                                    level,
                                    AddressTranslationLevel::L1 | AddressTranslationLevel::L2
                                ));
                                (
                                    block.valid(),
                                    block.af(),
                                    block.sh(),
                                    block.attr_index(),
                                    block.uxn(),
                                    block.pxn(),
                                    block.ng(),
                                    block.ap(),
                                    block.address::<Granule4K>(level),
                                )
                            }
                            Some(ResolvedDescriptor::Page(page)) => {
                                assert_eq!(level, AddressTranslationLevel::L3);
                                (
                                    page.valid(),
                                    page.af(),
                                    page.sh(),
                                    page.attr_index(),
                                    page.uxn(),
                                    page.pxn(),
                                    page.ng(),
                                    page.ap(),
                                    page.address::<Granule4K>(),
                                )
                            }
                            other => panic!("expected terminal descriptor, got {other:?}"),
                        };
                    assert!(valid);
                    assert!(af);
                    assert_eq!(sh, ShareabilityAttribute::Inner);
                    assert_eq!(attr_index, expected_attr_index);
                    assert_eq!(raw_addr, addr);
                    assert_eq!(ap, expected_ap);
                    match regime {
                        TranslationRegime::DualEl => {
                            assert!(uxn);
                            assert_eq!(pxn, !executable);
                            assert_eq!(ng, !global);
                        }
                        TranslationRegime::SingleEl => {
                            assert_eq!(uxn, !executable);
                            assert!(!pxn);
                            assert!(!ng);
                        }
                    }

                    assert!(entry.present());
                    assert!(entry.terminal(level));
                    assert!(entry.accessed(level));
                    assert_eq!(entry.address(level), addr);
                    let effective = entry.access(level, &state);
                    assert!(effective.readable());
                    assert_eq!(effective.writable(), writable);
                    assert_eq!(effective.executable(), executable);
                    assert_eq!(
                        effective.user_accessible(),
                        regime == TranslationRegime::DualEl && user_accessible
                    );
                    assert_eq!(
                        entry.global(level, &state),
                        regime == TranslationRegime::SingleEl || global
                    );
                    assert_eq!(entry.memory(level, &state), memory);
                }
            }
        }
    }

    #[test]
    fn set_repopulates_across_formats() {
        let state = test_state(TranslationRegime::DualEl);
        let level = AddressTranslationLevel::L1;
        let table_settings = PagingSettings::NonTerminal {
            address: 0x20_1000,
            access: AccessPermissions::READABLE | AccessPermissions::WRITABLE,
        };
        let block_settings = PagingSettings::Terminal {
            address: 0x4000_0000,
            access: AccessPermissions::READABLE | AccessPermissions::EXECUTABLE,
            memory: NORMAL,
            global: true,
        };

        let mut fresh_table = Descriptor::<Granule4K>::new();
        fresh_table.set(level, &state, &table_settings);
        let mut fresh_block = Descriptor::<Granule4K>::new();
        fresh_block.set(level, &state, &block_settings);

        let mut reused = fresh_table;
        reused.set(level, &state, &block_settings);
        assert_eq!(reused, fresh_block);

        reused.set(level, &state, &table_settings);
        assert_eq!(reused, fresh_table);
    }

    #[test]
    fn accessors_decode_raw_descriptors() {
        use AddressTranslationLevel::{L1, L2, L3};

        type Entry = Descriptor<Granule4K>;

        fn table(uxn: bool, pxn: bool) -> Entry {
            (*TableDescriptor::new().set_valid(true).set_uxn_table(uxn).set_pxn_table(pxn)).into()
        }
        fn block(uxn: bool, pxn: bool, af: bool, ng: bool) -> Entry {
            (*BlockDescriptor::new()
                .set_valid(true)
                .set_uxn(uxn)
                .set_pxn(pxn)
                .set_af(af)
                .set_ng(ng))
            .into()
        }
        fn page(uxn: bool, pxn: bool, af: bool, ng: bool) -> Entry {
            (*PageDescriptor::new().set_valid(true).set_uxn(uxn).set_pxn(pxn).set_af(af).set_ng(ng))
                .into()
        }

        let dual_el = test_state(TranslationRegime::DualEl);
        let single_el = test_state(TranslationRegime::SingleEl);

        for af in [false, true] {
            assert_eq!(block(false, false, af, false).accessed(L2), af);
            assert_eq!(page(false, false, af, false).accessed(L3), af);
        }

        for xn in [false, true] {
            for other in [false, true] {
                // In dual-EL regimes, PXN(Table) alone governs supervisor
                // execution; UXN(Table) is ignored.
                assert_eq!(table(other, xn).access(L1, &dual_el).executable(), !xn);
                assert_eq!(block(other, xn, true, false).access(L2, &dual_el).executable(), !xn);
                assert_eq!(page(other, xn, true, false).access(L3, &dual_el).executable(), !xn);

                // In single-EL regimes, UXN(Table) is XN(Table); PXN(Table) is
                // RES0 and ignored.
                assert_eq!(table(xn, other).access(L1, &single_el).executable(), !xn);
                assert_eq!(block(xn, other, true, false).access(L2, &single_el).executable(), !xn);
                assert_eq!(page(xn, other, true, false).access(L3, &single_el).executable(), !xn);
            }
        }

        for ng in [false, true] {
            // In dual-EL regimes, nG governs; in single-EL regimes, nG is RES0
            // and all translations are global.
            assert_eq!(block(false, false, true, ng).global(L2, &dual_el), !ng);
            assert_eq!(page(false, false, true, ng).global(L3, &dual_el), !ng);
            assert!(block(false, false, true, ng).global(L2, &single_el));
            assert!(page(false, false, true, ng).global(L3, &single_el));
        }
    }

    #[test]
    fn set_address_clears_res0_l1_block_bits() {
        // Bits 29:21 are part of the output address at L2 but RES0 at L1.
        let mut block = BlockDescriptor::from(0x3fe0_0000);
        block.set_address::<Granule4K>(AddressTranslationLevel::L1, 0x4000_0000);
        assert_eq!(block.bits(), 0x4000_0000);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide")]
    fn set_address_rejects_misaligned_l1_block() {
        BlockDescriptor::new().set_address::<Granule4K>(AddressTranslationLevel::L1, 0x20_0000);
    }

    #[test]
    #[should_panic(expected = "misaligned or too wide")]
    fn set_address_rejects_out_of_range_page() {
        PageDescriptor::new().set_address::<Granule4K>(1 << 48);
    }

    #[test]
    #[should_panic(expected = "cannot be terminal")]
    fn set_rejects_terminal_l0() {
        let state = test_state(TranslationRegime::DualEl);
        Descriptor::<Granule4K>::new().set(
            AddressTranslationLevel::L0,
            &state,
            &PagingSettings::Terminal {
                address: 0,
                access: AccessPermissions::READABLE,
                memory: DEVICE,
                global: false,
            },
        );
    }

    #[test]
    #[should_panic(expected = "must be terminal")]
    fn set_rejects_non_terminal_l3() {
        let state = test_state(TranslationRegime::DualEl);
        Descriptor::<Granule4K>::new().set(
            AddressTranslationLevel::L3,
            &state,
            &PagingSettings::NonTerminal { address: 0, access: AccessPermissions::READABLE },
        );
    }

    #[test]
    fn reserved_encoding_reads_as_unmapped() {
        let state = test_state(TranslationRegime::DualEl);
        // Block descriptors are not valid at L0: the encoding is reserved and
        // hardware treats it as invalid, even with the valid bit set.
        let level = AddressTranslationLevel::L0;
        let entry = Descriptor::<Granule4K>::from(*BlockDescriptor::new().set_valid(true));
        assert!(entry.present());
        assert_eq!(entry.resolve(level), None);
        assert!(!entry.terminal(level));
        assert_eq!(entry.address(level), 0);
        assert_eq!(entry.access(level, &state), AccessPermissions::READABLE);
    }

    #[test]
    #[should_panic(expected = "non-terminal")]
    fn memory_rejects_non_terminal() {
        let state = test_state(TranslationRegime::DualEl);
        let mut entry = Descriptor::<Granule4K>::new();
        entry.set(
            AddressTranslationLevel::L1,
            &state,
            &PagingSettings::NonTerminal { address: 0, access: AccessPermissions::READABLE },
        );
        let _ = entry.memory(AddressTranslationLevel::L1, &state);
    }

    #[test]
    #[should_panic(expected = "not configured in MAIR")]
    fn set_rejects_unconfigured_memory() {
        let state = test_state(TranslationRegime::DualEl);
        Descriptor::<Granule4K>::new().set(
            AddressTranslationLevel::L3,
            &state,
            &PagingSettings::Terminal {
                address: 0,
                access: AccessPermissions::READABLE,
                memory: DeviceMemory::GatheringReorderingEarlyAck.into(),
                global: false,
            },
        );
    }
}
