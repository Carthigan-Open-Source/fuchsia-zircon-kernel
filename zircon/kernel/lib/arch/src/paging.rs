// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Architecture-agnostic paging abstractions.
//!
//! The central abstraction is [`PageTableEntry`], which abstracts away the
//! finicky, architecture-specific business logic of page table entry formats
//! behind a uniform API, enabling generic approaches to address translation
//! and page mapping.

use core::fmt;

use bitflags::bitflags;

bitflags! {
    /// The access permissions of a page or pages that map through an entry.
    #[repr(transparent)]
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct AccessPermissions: u8 {
        const READABLE = 1 << 0;
        const WRITABLE = 1 << 1;
        const EXECUTABLE = 1 << 2;
        const USER_ACCESSIBLE = 1 << 3;
    }
}

impl AccessPermissions {
    pub const fn readable(self) -> bool {
        self.contains(Self::READABLE)
    }

    pub const fn writable(self) -> bool {
        self.contains(Self::WRITABLE)
    }

    pub const fn executable(self) -> bool {
        self.contains(Self::EXECUTABLE)
    }

    pub const fn user_accessible(self) -> bool {
        self.contains(Self::USER_ACCESSIBLE)
    }
}

/// The settings with which to (re)populate a page table entry; see
/// [`PageTableEntry::set`]. Each variant field corresponds to a
/// [`PageTableEntry`] accessor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PagingSettings<MemoryType> {
    /// The entry is not present; see [`PageTableEntry::present`].
    NotPresent,
    /// The entry is present and points to the table at the next level; see
    /// [`PageTableEntry::terminal`].
    NonTerminal {
        /// See [`PageTableEntry::address`].
        address: u64,
        /// See [`PageTableEntry::access`].
        access: AccessPermissions,
    },
    /// The entry is present and points to the ultimate, physical page (or
    /// block); see [`PageTableEntry::terminal`].
    Terminal {
        /// See [`PageTableEntry::address`].
        address: u64,
        /// See [`PageTableEntry::access`].
        access: AccessPermissions,
        /// See [`PageTableEntry::memory`].
        memory: MemoryType,
        /// See [`PageTableEntry::global`].
        global: bool,
    },
}

/// A page table entry of some paging scheme.
///
/// A single entry layout may be valid at several levels of a scheme, with
/// certain bits changing meaning by level. Rather than parameterize the
/// implementing type by level, the level is passed to each accessor that may
/// depend on it.
///
/// The zero value is assumed to be in the 'not present' state.
pub trait PageTableEntry: Copy + Default + From<u64> + Into<u64> {
    /// Describes the levels of paging. Rather than mandate that this be an
    /// integral type, room is left for implementations to use
    /// context-specific names for each level, since
    ///
    ///   * some architectures do not label their paging levels with numbers
    ///     (e.g., x86's "page directory pointer table"), so recognizable
    ///     names aid in cross-referencing with the manual;
    ///
    ///   * architectures that do label levels with numbers have inconsistent
    ///     conventions: ARM paging levels range from -1 up to 3, while
    ///     RISC-V's range from 4 down to 0.
    type Level: Copy + Eq + fmt::Debug + 'static;

    /// Describes 'memory' configuration (both RAM and MMIO). This might
    /// encode cache coherence policy or similar architecture-specific
    /// details.
    type MemoryType: Copy + Eq;

    /// Captures runtime system information that feeds into translation or
    /// mapping considerations. The construction of this information is
    /// context-dependent and so is left to the user of the API.
    type SystemState;

    /// Whether the entry is present to the hardware.
    ///
    /// The reading of an entry's settings while in the 'not present' state is
    /// permitted, 'presence (to the hardware)' being regarded as orthogonal
    /// in this case.
    fn present(&self) -> bool;

    /// Whether the entry is terminal and points to the ultimate, physical
    /// page (or block).
    fn terminal(&self, level: Self::Level) -> bool;

    /// Gives the physical address of the table at the next level or that of
    /// the ultimate, physical page (or block) if the entry is terminal.
    fn address(&self, level: Self::Level) -> u64;

    /// If the entry is terminal, this gives the access permissions of the
    /// associated page (or block); if non-terminal, a missing permission flag
    /// here means that the flag is ignored in the entries at later levels. In
    /// particular, if the scheme does not support non-terminal access
    /// permissions, this is expected to return all permissions for
    /// non-terminal entries.
    ///
    /// In the case of readability, writability, and executability, these
    /// permissions constrain how the *supervisor* may access associated
    /// pages. These permissions do not a priori indicate how usermode may
    /// access them when [`AccessPermissions::USER_ACCESSIBLE`] is set; rather,
    /// the latter only indicates that usermode may access them in some
    /// fashion. Determining executability or user accessibility may require
    /// access to system state.
    fn access(&self, level: Self::Level, state: &Self::SystemState) -> AccessPermissions;

    /// If terminal, whether the associated page was read from, written to, or
    /// executed. If non-terminal, this *may* for certain implementations
    /// indicate whether a page that maps through this entry was similarly
    /// accessed; otherwise, this is expected to return false.
    ///
    /// Hardware may often be configured so as to manage this bit
    /// automatically - but otherwise software must do so and contend with
    /// access faults when unset.
    fn accessed(&self, level: Self::Level) -> bool;

    /// If terminal, whether the associated page is 'global'. A page being
    /// designated as such prevents its TLB entries from being affected by
    /// normal TLB invalidations. This is useful in the case of mappings that
    /// are expected to exist within different page table trees being switched
    /// between. If non-terminal, this is expected to return false. Determining
    /// whether an entry is global may require access to system state.
    fn global(&self, level: Self::Level, state: &Self::SystemState) -> bool;

    /// Returns the memory type of the associated page, which may require
    /// access to system state to decode.
    ///
    /// # Panics
    ///
    /// May panic if the entry is not terminal, or if it encodes a reserved or
    /// unsupported memory type.
    fn memory(&self, level: Self::Level, state: &Self::SystemState) -> Self::MemoryType;

    /// (Re)populates an entry as new. This is done in one go as there can be
    /// interdependencies among the different aspects of entry state: these
    /// could not otherwise be captured by individual setters with an
    /// unconstrained relative call order. (For example, the setting of
    /// address could be sensitive to whether the entry is terminal.)
    ///
    /// If `settings` is [`PagingSettings::NotPresent`], then only the entry's
    /// presence is cleared, in place: all other prior bits are preserved (see
    /// [`Self::present`] on the orthogonality of presence). Otherwise, the
    /// entry is populated from a clean slate: all prior bits - including any
    /// that are reserved for software or not otherwise represented by
    /// `settings` - are cleared before the new settings are applied.
    ///
    /// Once a setting is applied, the corresponding accessor reflects it
    /// identically, except where `state` fixes or disallows a setting (e.g.,
    /// non-global mappings or user accessibility in single-EL regimes), in
    /// which case the accessor reflects the effective architectural behavior.
    ///
    /// If `settings` is [`PagingSettings::Terminal`], then it is the
    /// responsibility of the caller to check that the provided access
    /// permissions are valid for the scheme (e.g., whether execute-only
    /// mappings are permitted) before making this call; otherwise, if the
    /// scheme does not support non-terminal access permissions, the provided
    /// access permissions are expected to be maximally permissive.
    ///
    /// Where the qualifiers make sense (which is implementation-specific), a
    /// call to `set()` results in a present entry being updated as accessed.
    /// There is no case in which one would want to create a new entry but
    /// not mark it as such: if hardware is managing these bits, then there is
    /// no penalty to doing so; if software-managed, then an unnecessary trap
    /// is avoided. Similarly, if an entry is set as writable, then it is
    /// reflected as 'dirty' when that makes sense.
    ///
    /// # Panics
    ///
    /// Panics if `settings` is invalid for `level` under the entry's scheme
    /// (e.g., a misaligned address, or a terminal entry at a level that
    /// cannot be terminal).
    fn set(
        &mut self,
        level: Self::Level,
        state: &Self::SystemState,
        settings: &PagingSettings<Self::MemoryType>,
    ) -> &mut Self;
}

/// Parameterizes the unaddressable bits of a virtual address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VirtualAddressExtension {
    /// Sign-extended (commonly referred to as "canonical"): each unaddressable
    /// bit must match the highest addressable bit.
    ///
    /// Conventionally used in paging schemes that configure the upper and
    /// lower spaces together: the subspace that is sign-extended as 0
    /// represents the lower, while the subspace that is sign-extended as 1
    /// represents the upper.
    Canonical,

    /// All unaddressable bits are 0.
    ///
    /// Conventionally used for describing the lower address space in paging
    /// schemes that configure the upper and lower spaces separately.
    Zero,

    /// All unaddressable bits are 1.
    ///
    /// Conventionally used for describing the upper address space in paging
    /// schemes that configure the upper and lower spaces separately.
    One,
}

/// A paging scheme: a particular configuration of a CPU architecture's (or
/// IOMMU's) address translation, parameterizing the creation of virtual
/// memory spaces. Each is expected to be a zero-sized marker type.
///
/// The required items describe the scheme; the provided constants derive basic
/// quantities from them.
pub trait PagingScheme {
    /// The page table entry.
    type Entry: PageTableEntry;

    /// The ordered sequence of paging levels walked by a translation, from
    /// the root down. It is a suffix of the levels that [`Self::Entry`]
    /// knows of.
    const LEVELS: &'static [<Self::Entry as PageTableEntry>::Level];

    /// The maximum number of addressable physical address bits permitted by
    /// the hardware.
    const MAX_PHYSICAL_ADDRESS_SIZE: u32;

    /// The required log2 alignment of each page table's physical address.
    const TABLE_ALIGNMENT_LOG2: u32;

    /// The log2 number of page table entries for a given level, currently
    /// assumed to be the same across all levels.
    const NUM_TABLE_ENTRIES_LOG2: u32;

    /// Whether the hardware permits execute-only mappings.
    const EXECUTE_ONLY_ALLOWED: bool;

    /// Whether access permissions may be set on non-terminal entries so as to
    /// narrow access for later levels. If false, then access permissions are
    /// only applicable to terminal entries, and those provided to
    /// [`PageTableEntry::set`] for non-terminal entries must be maximally
    /// permissive.
    const NON_TERMINAL_ACCESS_PERMISSIONS: bool;

    /// Parameterizes the unaddressable virtual address space bits.
    const VIRTUAL_ADDRESS_EXTENSION: VirtualAddressExtension;

    /// Whether the given level can generally feature terminal entries.
    fn level_can_be_terminal(
        level: <Self::Entry as PageTableEntry>::Level,
        state: &<Self::Entry as PageTableEntry>::SystemState,
    ) -> bool;

    //
    // Derived constants.
    //

    /// A page table's physical alignment at any level.
    const TABLE_ALIGNMENT: u64 = {
        assert!(Self::TABLE_ALIGNMENT_LOG2 < 64);
        1 << Self::TABLE_ALIGNMENT_LOG2
    };

    /// The number of page table entries at a given level.
    const NUM_TABLE_ENTRIES: u64 = {
        assert!(Self::NUM_TABLE_ENTRIES_LOG2 > 0 && Self::NUM_TABLE_ENTRIES_LOG2 < 64);
        1 << Self::NUM_TABLE_ENTRIES_LOG2
    };

    /// The size in bytes of an entry.
    const ENTRY_SIZE: u64 = size_of::<Self::Entry>() as u64;

    /// The size in bytes of a page table at any level.
    const TABLE_SIZE: u64 = Self::ENTRY_SIZE * Self::NUM_TABLE_ENTRIES;

    /// The size of a page mapped at the last level; the smallest page size.
    const PAGE_SIZE: u64 = Self::TABLE_ALIGNMENT;

    /// The number of addressable bits in a virtual address (i.e., its
    /// "size"), currently the maximum possible.
    const VIRTUAL_ADDRESS_SIZE: u32 = {
        assert!(!Self::LEVELS.is_empty());
        assert!(Self::NUM_TABLE_ENTRIES_LOG2 > 0);
        let size =
            Self::TABLE_ALIGNMENT_LOG2 + Self::NUM_TABLE_ENTRIES_LOG2 * Self::LEVELS.len() as u32;
        assert!(size <= 64);
        size
    };
}
