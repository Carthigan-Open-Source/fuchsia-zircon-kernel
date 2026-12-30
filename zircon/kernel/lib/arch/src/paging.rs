// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Architecture-agnostic paging abstractions.
//!
//! The central abstraction is [`PageTableEntry`], which abstracts away the
//! finicky, architecture-specific business logic of page table entry formats
//! behind a uniform API, enabling generic approaches to address translation
//! and page mapping.

use core::iter::FusedIterator;
use core::marker::PhantomData;
use core::{fmt, hint};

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

/// Read-only access to page table entries addressed by table physical address
/// and entry index.
///
/// Reads are infallible, and each returns a snapshot: hardware and other CPUs
/// may update a live entry concurrently (e.g., its accessed and dirty bits).
/// An implementation backed by live tables must accordingly read an entry
/// with an atomic load of its full width; a plain load would race with those
/// updates.
///
/// A relaxed atomic load suffices only if hardware updates of that kind are
/// all that can race with a read. Nothing here synchronizes reads with
/// software that concurrently modifies the tables (e.g., that links in a
/// newly initialized next-level table): where that is to be supported, it
/// falls to the implementation and its users to order each such modification
/// before the reads that observe it (e.g., with `Release` stores paired with
/// `Acquire` loads).
pub trait PageTableReader<E: PageTableEntry> {
    /// Reads the entry at `index` in the page table at `table_paddr`.
    ///
    /// # Safety
    ///
    /// `table_paddr` must be the physical address of a page table that is
    /// valid for this reader to read for the duration of the call, and `index`
    /// must be within that table. What makes a table valid to read is defined
    /// by the implementation (e.g., that it is live and covered by the mapping
    /// through which the reader accesses physical memory).
    unsafe fn read_entry(&self, table_paddr: u64, index: usize) -> E;
}

impl<E: PageTableEntry, T: PageTableReader<E> + ?Sized> PageTableReader<E> for &T {
    unsafe fn read_entry(&self, table_paddr: u64, index: usize) -> E {
        // SAFETY: The caller upholds the contract of `T::read_entry`.
        unsafe { (**self).read_entry(table_paddr, index) }
    }
}

impl<E: PageTableEntry, T: PageTableReader<E> + ?Sized> PageTableReader<E> for &mut T {
    unsafe fn read_entry(&self, table_paddr: u64, index: usize) -> E {
        // SAFETY: The caller upholds the contract of `T::read_entry`.
        unsafe { (**self).read_entry(table_paddr, index) }
    }
}

/// How a walk proceeds from a visited entry; see [`WalkStep::kind`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalkStepKind {
    /// The entry is not present: the walk ends without a translation.
    NotPresent,
    /// The entry is terminal: the walk ends at the mapped page (or block).
    Terminal,
    /// The entry is above the last level, present, and not terminal: the walk
    /// continues at the table that the entry addresses. No check is made that
    /// the entry does encode a pointer to a table; see the safety contract of
    /// [`Paging::new`].
    NonTerminal,
    /// The entry is present and non-terminal, but is at the last level and so
    /// has no next table to point to: the walk ends without a translation.
    Malformed,
}

/// A single step yielded by [`PageTableWalk`].
pub struct WalkStep<S: PagingScheme> {
    /// The paging level of the visited entry.
    pub level: <S::Entry as PageTableEntry>::Level,
    /// The physical address of the page table containing the visited entry.
    pub table_paddr: u64,
    /// The index of the visited entry within the page table.
    pub entry_index: usize,
    /// The page table entry read at `(table_paddr, entry_index)`.
    pub entry: S::Entry,
}

impl<S: PagingScheme> WalkStep<S> {
    /// The physical address of this entry within its page table.
    pub const fn entry_paddr(&self) -> u64 {
        self.table_paddr + S::ENTRY_SIZE * self.entry_index as u64
    }

    /// How the walk proceeds from this entry. Every kind but
    /// [`WalkStepKind::NonTerminal`] marks the last step of a walk.
    pub fn kind(&self) -> WalkStepKind {
        if !self.entry.present() {
            WalkStepKind::NotPresent
        } else if self.entry.terminal(self.level) {
            WalkStepKind::Terminal
        } else if S::LEVELS.last() == Some(&self.level) {
            hint::cold_path();
            WalkStepKind::Malformed
        } else {
            WalkStepKind::NonTerminal
        }
    }
}

// Implemented by hand so as not to impose the derived bounds on `S`.
impl<S: PagingScheme> Clone for WalkStep<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: PagingScheme> Copy for WalkStep<S> {}

impl<S: PagingScheme> PartialEq for WalkStep<S>
where
    S::Entry: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.level == other.level
            && self.table_paddr == other.table_paddr
            && self.entry_index == other.entry_index
            && self.entry == other.entry
    }
}

impl<S: PagingScheme> Eq for WalkStep<S> where S::Entry: Eq {}

impl<S: PagingScheme> fmt::Debug for WalkStep<S>
where
    S::Entry: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalkStep")
            .field("level", &self.level)
            .field("table_paddr", &self.table_paddr)
            .field("entry_index", &self.entry_index)
            .field("entry", &self.entry)
            .finish()
    }
}

/// An iterator over the page table entries encountered while translating a
/// virtual address under scheme `S`.
///
/// Yields one [`WalkStep`] per level starting at the root, stopping after the
/// first non-present entry, terminal entry, or last level. The
/// [kind](WalkStep::kind) of the last step yielded tells these apart.
///
/// The walk is read-only and does not revisit an entry: one that is not
/// present ends the walk even if it is populated afterward.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct PageTableWalk<S, R> {
    /// The reader through which the tables are read.
    // Safety invariant: This is a borrow of the `io` of the `Paging` handle
    // that created this walk (see `Paging::walk`), so that handle - and with
    // it the guarantees of `Paging::new` - outlives the walk.
    reader: R,
    /// The virtual address being translated.
    vaddr: u64,
    /// The index into `S::LEVELS` of the level to visit next, or
    /// `S::LEVELS.len()` once the walk has ended.
    next_level_index: usize,
    /// The physical address of the table to read from next.
    // Safety invariant: While `next_level_index < S::LEVELS.len()`, this is
    // the address of a table at `S::LEVELS[next_level_index]` that the
    // contract of `Paging::new` makes valid for `reader` to read: either the
    // root (at index 0), or the address of an entry that this walk read at
    // the level before and found to be above the last level, present, and
    // not terminal. The two fields are only updated together to that end.
    next_table_paddr: u64,
    _scheme: PhantomData<fn() -> S>,
}

impl<S: PagingScheme, R: PageTableReader<S::Entry>> Iterator for PageTableWalk<S, R> {
    type Item = WalkStep<S>;

    fn next(&mut self) -> Option<Self::Item> {
        let &level = S::LEVELS.get(self.next_level_index)?;
        let table_paddr = self.next_table_paddr;
        Paging::<S, R>::debug_assert_valid_table_paddr(table_paddr);

        let entry_index = Paging::<S, R>::entry_index(self.vaddr, self.next_level_index);
        // SAFETY: A walk is only created by `Paging::walk`, so by the safety
        // invariant of `next_table_paddr`, `table_paddr` is either the root
        // given to `Paging::new` or the address of an entry that this walk
        // followed: one above the last level that was present and not
        // terminal. The contract of `Paging::new` makes both valid to read
        // until this walk ends, at any index below `S::NUM_TABLE_ENTRIES`,
        // which bounds the result of `entry_index()` by its safety-usable
        // invariant.
        let entry = unsafe { self.reader.read_entry(table_paddr, entry_index) };

        let step = WalkStep { level, table_paddr, entry_index, entry };
        match step.kind() {
            WalkStepKind::NonTerminal => {
                // The address is decoded first: were `address()` to panic and
                // the walk be resumed after an unwind, the two fields must
                // still agree.
                self.next_table_paddr = entry.address(level);
                self.next_level_index += 1;
            }
            WalkStepKind::NotPresent | WalkStepKind::Terminal | WalkStepKind::Malformed => {
                self.next_level_index = S::LEVELS.len();
            }
        }
        Some(step)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let max = S::LEVELS.len().saturating_sub(self.next_level_index);
        (usize::from(max > 0), Some(max))
    }
}

impl<S: PagingScheme, R: PageTableReader<S::Entry>> FusedIterator for PageTableWalk<S, R> {}

impl<S, R: fmt::Debug> fmt::Debug for PageTableWalk<S, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageTableWalk")
            .field("reader", &self.reader)
            .field("vaddr", &self.vaddr)
            .field("next_level_index", &self.next_level_index)
            .field("next_table_paddr", &self.next_table_paddr)
            .finish()
    }
}

/// The physical extent of a mapped page returned as part of [`QueryResult`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MappedPage {
    /// The base physical address of the mapped page.
    pub paddr: u64,
    /// The size in bytes of the mapped page.
    pub size: u64,
}

/// The page information associated with a mapped virtual address, returned by
/// [`Paging::query`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueryResult {
    /// The physical address to which the queried virtual address is mapped.
    pub paddr: u64,
    /// The page in which the queried virtual address is mapped.
    pub page: MappedPage,
    /// The access permissions of the associated page: the intersection of
    /// [`PageTableEntry::access`] across the entries visited in translating
    /// the address, which models permissions that narrow hierarchically.
    ///
    /// These are effective only insofar as the system state given to
    /// [`Paging::new`] captures how the hardware combines permissions. A
    /// control that it does not capture (e.g., one that has the hardware
    /// disregard the permissions of non-terminal entries) is not accounted
    /// for.
    pub access: AccessPermissions,
}

/// Operations over a page table hierarchy using scheme `S` and I/O backend
/// `Io`.
pub struct Paging<S: PagingScheme, Io> {
    // Safety invariant: `root_paddr` and `io` are those given to `Self::new`
    // and are never modified, so the contract of `Self::new` holds of them
    // for as long as the handle exists.
    root_paddr: u64,
    io: Io,
    state: <S::Entry as PageTableEntry>::SystemState,
    _scheme: PhantomData<fn() -> S>,
}

impl<S: PagingScheme, Io> Paging<S, Io> {
    /// The maximum supported physical address.
    pub const MAX_PHYSICAL_ADDRESS: u64 = {
        assert!(S::MAX_PHYSICAL_ADDRESS_SIZE > 0 && S::MAX_PHYSICAL_ADDRESS_SIZE <= 64);
        u64::MAX >> (64 - S::MAX_PHYSICAL_ADDRESS_SIZE)
    };

    /// The exclusive end of the lower virtual address range, if the scheme
    /// describes one.
    pub const LOWER_VIRTUAL_ADDRESS_RANGE_END: Option<u64> = match S::VIRTUAL_ADDRESS_EXTENSION {
        VirtualAddressExtension::One => None,
        VirtualAddressExtension::Zero => {
            assert!(S::VIRTUAL_ADDRESS_SIZE < 64);
            Some(1 << S::VIRTUAL_ADDRESS_SIZE)
        }
        VirtualAddressExtension::Canonical => Some(1 << (S::VIRTUAL_ADDRESS_SIZE - 1)),
    };

    /// The start of the upper virtual address range, if the scheme describes
    /// one.
    pub const UPPER_VIRTUAL_ADDRESS_RANGE_START: Option<u64> = match S::VIRTUAL_ADDRESS_EXTENSION {
        VirtualAddressExtension::Zero => None,
        VirtualAddressExtension::One => {
            assert!(S::VIRTUAL_ADDRESS_SIZE < 64);
            Some((1u64 << S::VIRTUAL_ADDRESS_SIZE).wrapping_neg())
        }
        VirtualAddressExtension::Canonical => {
            Some((1u64 << (S::VIRTUAL_ADDRESS_SIZE - 1)).wrapping_neg())
        }
    };

    /// Masks the table entry index out of a virtual address shifted down to
    /// it.
    ///
    /// # Safety-usable invariant
    ///
    /// This is `S::NUM_TABLE_ENTRIES - 1`, where `S::NUM_TABLE_ENTRIES` is a
    /// power of two greater than one that fits in a `usize`. [`PagingScheme`]
    /// being safe to implement, its constants are checked here rather than
    /// trusted: a scheme that defines them otherwise does not compile.
    const ENTRY_INDEX_MASK: u64 = {
        assert!(S::NUM_TABLE_ENTRIES_LOG2 > 0 && S::NUM_TABLE_ENTRIES_LOG2 < 64);
        assert!(S::NUM_TABLE_ENTRIES == 1 << S::NUM_TABLE_ENTRIES_LOG2);
        assert!(S::NUM_TABLE_ENTRIES <= usize::MAX as u64);
        S::NUM_TABLE_ENTRIES - 1
    };

    /// Creates a new `Paging` handle over the page table hierarchy rooted at
    /// `root_paddr`.
    ///
    /// `state` is not consulted by [`Self::walk`]; it is held for operations
    /// that interpret or populate entries.
    ///
    /// # Safety
    ///
    /// A walk follows every entry above the last level that is
    /// [present](PageTableEntry::present) and not
    /// [terminal](PageTableEntry::terminal), reading next from the table at
    /// the entry's [address](PageTableEntry::address). For as long as the
    /// handle exists, the root table and every table so addressed must meet
    /// the contract of [`PageTableReader::read_entry`] for `io`, at any index
    /// below `S::NUM_TABLE_ENTRIES`. In particular:
    ///
    ///   * each such table must have the geometry of scheme `S`;
    ///
    ///   * the tables must hold no entry above the last level that is present
    ///     and not terminal without addressing a next-level table (e.g., an
    ///     encoding that the architecture reserves at that level), since a
    ///     walk follows such an entry all the same;
    ///
    ///   * a table must stay valid to read - and stay a page table of its
    ///     level that meets these requirements - until every walk that has
    ///     read its address has ended, which can be after the entry that
    ///     addressed it is cleared. Until then, such a detached table must
    ///     not be freed, overwritten other than by atomic updates of its
    ///     entries, or repurposed, whether as data or as a table at another
    ///     level.
    ///
    /// # Panics
    ///
    /// Panics if `root_paddr` is not a valid page table address for the
    /// scheme: misaligned or beyond the maximum physical address.
    pub unsafe fn new(
        root_paddr: u64,
        io: Io,
        state: <S::Entry as PageTableEntry>::SystemState,
    ) -> Self {
        Self::assert_valid_table_paddr(root_paddr);
        Self { root_paddr, io, state, _scheme: PhantomData }
    }

    /// The physical address of the root page table.
    pub const fn root_paddr(&self) -> u64 {
        self.root_paddr
    }

    /// The system state governing translation and mapping.
    pub const fn state(&self) -> &<S::Entry as PageTableEntry>::SystemState {
        &self.state
    }

    /// Whether `vaddr` is valid under `S::VIRTUAL_ADDRESS_EXTENSION`: within
    /// [`Self::LOWER_VIRTUAL_ADDRESS_RANGE_END`] or
    /// [`Self::UPPER_VIRTUAL_ADDRESS_RANGE_START`]. [`Self::walk`] panics on
    /// an address that is not.
    pub const fn is_valid_virtual_address(vaddr: u64) -> bool {
        let in_lower = match Self::LOWER_VIRTUAL_ADDRESS_RANGE_END {
            Some(end) => vaddr < end,
            None => false,
        };
        let in_upper = match Self::UPPER_VIRTUAL_ADDRESS_RANGE_START {
            Some(start) => vaddr >= start,
            None => false,
        };
        in_lower || in_upper
    }

    fn assert_valid_virtual_address(vaddr: u64) {
        assert!(
            Self::is_valid_virtual_address(vaddr),
            "virtual address {vaddr:#x} is outside the valid range for this paging scheme \
             (lower end: {:#x?}, upper start: {:#x?})",
            Self::LOWER_VIRTUAL_ADDRESS_RANGE_END,
            Self::UPPER_VIRTUAL_ADDRESS_RANGE_START,
        );
    }

    fn assert_valid_table_paddr(table_paddr: u64) {
        assert!(
            table_paddr <= Self::MAX_PHYSICAL_ADDRESS,
            "table physical address {table_paddr:#x} exceeds maximum {:#x}",
            Self::MAX_PHYSICAL_ADDRESS,
        );
        assert!(
            table_paddr.is_multiple_of(S::TABLE_ALIGNMENT),
            "table physical address {table_paddr:#x} is not {:#x}-aligned",
            S::TABLE_ALIGNMENT,
        );
    }

    /// As [`Self::assert_valid_table_paddr`], but only in debug builds: for
    /// addresses whose validity is an internal invariant rather than
    /// something supplied through the public API.
    fn debug_assert_valid_table_paddr(table_paddr: u64) {
        if cfg!(debug_assertions) {
            Self::assert_valid_table_paddr(table_paddr);
        }
    }

    /// The low bit of the virtual address index for `S::LEVELS[level_index]`.
    const fn level_shift(level_index: usize) -> u32 {
        let levels_below = (S::LEVELS.len() - 1 - level_index) as u32;
        S::TABLE_ALIGNMENT_LOG2 + S::NUM_TABLE_ENTRIES_LOG2 * levels_below
    }

    /// The table entry index for `vaddr` at `S::LEVELS[level_index]`.
    ///
    /// # Safety-usable invariant
    ///
    /// The result is less than `S::NUM_TABLE_ENTRIES`, by the safety-usable
    /// invariant of [`Self::ENTRY_INDEX_MASK`]. [`PageTableWalk`] relies on
    /// this for the safety of its reads.
    const fn entry_index(vaddr: u64, level_index: usize) -> usize {
        let low = Self::level_shift(level_index);
        ((vaddr >> low) & Self::ENTRY_INDEX_MASK) as usize
    }

    /// The size of a page mapped at `S::LEVELS[level_index]`.
    const fn map_size(level_index: usize) -> u64 {
        1 << Self::level_shift(level_index)
    }
}

impl<S: PagingScheme, Io: PageTableReader<S::Entry>> Paging<S, Io> {
    /// Walks the page tables from the root for `vaddr`, yielding one
    /// [`WalkStep`] per visited level.
    ///
    /// The walk stops after the first non-present entry, terminal entry, or
    /// last level; see [`WalkStep::kind`].
    ///
    /// # Panics
    ///
    /// Panics if `vaddr` is outside the scheme's valid virtual address range.
    pub fn walk(&self, vaddr: u64) -> PageTableWalk<S, &Io> {
        Self::assert_valid_virtual_address(vaddr);
        PageTableWalk {
            reader: &self.io,
            vaddr,
            next_level_index: 0,
            next_table_paddr: self.root_paddr,
            _scheme: PhantomData,
        }
    }

    /// A diagnostic utility that returns the page information associated with
    /// a mapped virtual address `vaddr`, or `None` if `vaddr` is not mapped:
    /// that is, if its walk ends at an entry that is not present or is
    /// [malformed](WalkStepKind::Malformed).
    ///
    /// The result is derived from the entries as encoded. Beyond presence and
    /// terminality, no check is made that the hardware would accept the
    /// terminal entry: one that the hardware would fault on for another reason
    /// (e.g., a superpage entry whose address is misaligned for its level, or
    /// a large page entry at a level where the system does not support them)
    /// is reported as a mapping all the same. In the case of a misaligned
    /// address, the bits below the page size are disregarded, so that the
    /// result is that of the aligned page containing it.
    ///
    /// # Panics
    ///
    /// Panics if `vaddr` is outside the scheme's valid virtual address range.
    pub fn query(&self, vaddr: u64) -> Option<QueryResult> {
        let mut access = AccessPermissions::all();
        for (level_index, step) in self.walk(vaddr).enumerate() {
            match step.kind() {
                WalkStepKind::NotPresent | WalkStepKind::Malformed => return None,
                WalkStepKind::NonTerminal => {
                    access &= step.entry.access(step.level, &self.state);
                }
                WalkStepKind::Terminal => {
                    access &= step.entry.access(step.level, &self.state);
                    let page_size = Self::map_size(level_index);
                    // An entry's address need not be aligned for its level
                    // (e.g., RISC-V encodes addresses with 4KiB granularity
                    // at every level), so the bits that overlap the offset
                    // are masked off rather than merged with it.
                    let page_paddr = step.entry.address(step.level) & !(page_size - 1);
                    let offset = vaddr & (page_size - 1);
                    return Some(QueryResult {
                        paddr: page_paddr | offset,
                        page: MappedPage { paddr: page_paddr, size: page_size },
                        access,
                    });
                }
            }
        }
        // Not reached: a walk always ends on a step of one of the kinds
        // handled above.
        None
    }
}

impl<S: PagingScheme, Io: fmt::Debug> fmt::Debug for Paging<S, Io>
where
    <S::Entry as PageTableEntry>::SystemState: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paging")
            .field("root_paddr", &self.root_paddr)
            .field("io", &self.io)
            .field("state", &self.state)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use std::boxed::Box;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    use super::*;
    use crate::arm64::paging::{
        Lower4K48Bit, SystemPagingState as ArmSystemState, TranslationRegime, Upper4K48Bit,
    };
    use crate::arm64::{
        CacheabilityAttribute, MairAttribute, MairNormalAttribute, MemoryAttrIndirectionRegister,
        ShareabilityAttribute,
    };
    use crate::riscv64::paging::{MemoryType as RiscvMemoryType, Sv39, Sv48, Sv57};
    use crate::x86::paging::{
        FiveLevelPaging, FourLevelPaging, SystemPagingState as X86SystemState,
    };

    /// In-memory page table store for schemes with 512-entry, 4KiB-aligned
    /// tables.
    ///
    /// Table physical addresses are synthetic, 4KiB-aligned addresses allocated
    /// monotonically rather than host pointers, so they stay well within every
    /// scheme's physical address limit regardless of host virtual address
    /// layout.
    struct FakePageTables {
        next_paddr: Cell<u64>,
        tables: RefCell<BTreeMap<u64, Box<[u64; 512]>>>,
    }

    impl FakePageTables {
        const TABLE_ALIGN: u64 = 0x1000;

        fn new() -> Self {
            Self { next_paddr: Cell::new(Self::TABLE_ALIGN), tables: RefCell::new(BTreeMap::new()) }
        }

        fn new_table(&self) -> u64 {
            let paddr = self.next_paddr.get();
            self.next_paddr.set(paddr + Self::TABLE_ALIGN);
            let prev = self.tables.borrow_mut().insert(paddr, Box::new([0u64; 512]));
            assert!(prev.is_none());
            paddr
        }

        fn set_entry<E: PageTableEntry>(&self, table_paddr: u64, index: usize, entry: E) {
            self.tables
                .borrow_mut()
                .get_mut(&table_paddr)
                .unwrap_or_else(|| panic!("unknown table physical address {table_paddr:#x}"))
                [index] = entry.into();
        }
    }

    impl<E: PageTableEntry> PageTableReader<E> for FakePageTables {
        // This reads only from the map of fake tables, panicking on an unknown
        // address or an out-of-range index, and so is valid to call with any
        // arguments.
        unsafe fn read_entry(&self, table_paddr: u64, index: usize) -> E {
            let tables = self.tables.borrow();
            let table = tables
                .get(&table_paddr)
                .unwrap_or_else(|| panic!("unknown table physical address {table_paddr:#x}"));
            E::from(table[index])
        }
    }

    fn arm_memory() -> MairAttribute {
        MairNormalAttribute {
            inner: CacheabilityAttribute::WriteBackReadWriteAllocate,
            outer: CacheabilityAttribute::WriteBackReadWriteAllocate,
        }
        .into()
    }

    fn arm_state(regime: TranslationRegime) -> ArmSystemState {
        let mut mair = MemoryAttrIndirectionRegister::new();
        mair.set_attribute(0, arm_memory());
        ArmSystemState { mair, shareability: ShareabilityAttribute::Inner, regime }
    }

    /// Creates a `Paging` handle over fake page tables.
    fn new_paging<S: PagingScheme>(
        root_paddr: u64,
        tables: &FakePageTables,
        state: <S::Entry as PageTableEntry>::SystemState,
    ) -> Paging<S, &FakePageTables> {
        // SAFETY: `FakePageTables::read_entry()` is valid to call with any
        // arguments.
        unsafe { Paging::new(root_paddr, tables, state) }
    }

    /// Extends the addressable bits of `vaddr` into a valid virtual address
    /// for `S`.
    fn extend_vaddr<S: PagingScheme>(vaddr: u64) -> u64 {
        let size = S::VIRTUAL_ADDRESS_SIZE;
        assert!(size < 64);
        let unaddressable = u64::MAX << size;
        let low = vaddr & !unaddressable;
        match S::VIRTUAL_ADDRESS_EXTENSION {
            VirtualAddressExtension::Zero => low,
            VirtualAddressExtension::One => unaddressable | low,
            VirtualAddressExtension::Canonical => {
                if low & (1u64 << (size - 1)) != 0 {
                    unaddressable | low
                } else {
                    low
                }
            }
        }
    }

    /// The table indices, from the root down, of the virtual addresses walked
    /// below.
    const INDICES: [usize; 5] = [0b111111111, 0b101010101, 0b010101010, 0b100100100, 0b001001001];

    /// The physical address mapped by terminal entries below, aligned for a
    /// page of up to 1GiB, the largest mapped below.
    const PAGE_PADDR: u64 = 0xff_4000_0000;

    /// Gives a valid virtual address for `S` whose table indices at the first
    /// `depth` levels are the leading `INDICES` and whose remaining bits are
    /// zero.
    fn test_vaddr<S: PagingScheme>(depth: usize) -> u64 {
        let mut vaddr = 0;
        for (i, &index) in INDICES.iter().enumerate().take(depth) {
            let levels_below = (S::LEVELS.len() - 1 - i) as u32;
            vaddr |= (index as u64) << (12 + 9 * levels_below);
        }
        extend_vaddr::<S>(vaddr)
    }

    struct TestConfig<S: PagingScheme> {
        state: <S::Entry as PageTableEntry>::SystemState,
        memory: <S::Entry as PageTableEntry>::MemoryType,
        one_gib_allowed: bool,
        user_access_allowed: bool,
    }

    impl<S: PagingScheme> TestConfig<S> {
        fn max_terminal_access(&self) -> AccessPermissions {
            let mut access = AccessPermissions::READABLE
                | AccessPermissions::WRITABLE
                | AccessPermissions::EXECUTABLE;
            if self.user_access_allowed {
                access |= AccessPermissions::USER_ACCESSIBLE;
            }
            access
        }

        fn make_non_terminal(
            &self,
            level: <S::Entry as PageTableEntry>::Level,
            next_paddr: u64,
        ) -> S::Entry {
            let mut entry = S::Entry::default();
            entry.set(
                level,
                &self.state,
                &PagingSettings::NonTerminal {
                    address: next_paddr,
                    access: AccessPermissions::all(),
                },
            );
            entry
        }

        fn make_terminal(
            &self,
            level: <S::Entry as PageTableEntry>::Level,
            page_paddr: u64,
        ) -> S::Entry {
            let mut entry = S::Entry::default();
            entry.set(
                level,
                &self.state,
                &PagingSettings::Terminal {
                    address: page_paddr,
                    access: self.max_terminal_access(),
                    memory: self.memory,
                    global: false,
                },
            );
            entry
        }
    }

    macro_rules! test_for_all_schemes {
        ($test:ident) => {
            mod $test {
                use super::*;

                #[test]
                fn arm_lower() {
                    super::$test::<Lower4K48Bit>(TestConfig {
                        state: arm_state(TranslationRegime::DualEl),
                        memory: arm_memory(),
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn arm_lower_single_el() {
                    super::$test::<Lower4K48Bit>(TestConfig {
                        state: arm_state(TranslationRegime::SingleEl),
                        memory: arm_memory(),
                        one_gib_allowed: true,
                        user_access_allowed: false,
                    });
                }

                #[test]
                fn arm_upper() {
                    super::$test::<Upper4K48Bit>(TestConfig {
                        state: arm_state(TranslationRegime::DualEl),
                        memory: arm_memory(),
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn riscv_sv48() {
                    super::$test::<Sv48>(TestConfig {
                        state: (),
                        memory: RiscvMemoryType::Pma,
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn x86_no_gib_pages() {
                    super::$test::<FourLevelPaging>(TestConfig {
                        state: X86SystemState { page1gb: false },
                        memory: (),
                        one_gib_allowed: false,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn riscv_sv39() {
                    super::$test::<Sv39>(TestConfig {
                        state: (),
                        memory: RiscvMemoryType::Pma,
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn riscv_sv57() {
                    super::$test::<Sv57>(TestConfig {
                        state: (),
                        memory: RiscvMemoryType::Pma,
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn x86_gib_pages() {
                    super::$test::<FourLevelPaging>(TestConfig {
                        state: X86SystemState { page1gb: true },
                        memory: (),
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }

                #[test]
                fn x86_five_level() {
                    super::$test::<FiveLevelPaging>(TestConfig {
                        state: X86SystemState { page1gb: true },
                        memory: (),
                        one_gib_allowed: true,
                        user_access_allowed: true,
                    });
                }
            }
        };
    }

    #[test]
    fn valid_virtual_address() {
        // Zero-extended (ARM lower, 48-bit).
        assert!(Paging::<Lower4K48Bit, ()>::is_valid_virtual_address(0));
        assert!(Paging::<Lower4K48Bit, ()>::is_valid_virtual_address(0x0000_ffff_ffff_ffff));
        assert!(!Paging::<Lower4K48Bit, ()>::is_valid_virtual_address(0x0001_0000_0000_0000));
        assert!(!Paging::<Lower4K48Bit, ()>::is_valid_virtual_address(u64::MAX));

        // One-extended (ARM upper, 48-bit).
        assert!(!Paging::<Upper4K48Bit, ()>::is_valid_virtual_address(0));
        assert!(!Paging::<Upper4K48Bit, ()>::is_valid_virtual_address(0xfffe_ffff_ffff_ffff));
        assert!(Paging::<Upper4K48Bit, ()>::is_valid_virtual_address(0xffff_0000_0000_0000));
        assert!(Paging::<Upper4K48Bit, ()>::is_valid_virtual_address(u64::MAX));

        // Canonical (48-bit: Sv48 and x86 4-level).
        for check in [
            Paging::<Sv48, ()>::is_valid_virtual_address,
            Paging::<FourLevelPaging, ()>::is_valid_virtual_address,
        ] {
            assert!(check(0));
            assert!(check(0x0000_7fff_ffff_ffff));
            assert!(!check(0x0000_8000_0000_0000));
            assert!(!check(0xffff_7fff_ffff_ffff));
            assert!(check(0xffff_8000_0000_0000));
            assert!(check(u64::MAX));
        }

        // Canonical (39-bit: Sv39).
        assert!(Paging::<Sv39, ()>::is_valid_virtual_address(0x0000_003f_ffff_ffff));
        assert!(!Paging::<Sv39, ()>::is_valid_virtual_address(0x0000_0040_0000_0000));
        assert!(!Paging::<Sv39, ()>::is_valid_virtual_address(0xffff_ffbf_ffff_ffff));
        assert!(Paging::<Sv39, ()>::is_valid_virtual_address(0xffff_ffc0_0000_0000));

        // Canonical (57-bit: Sv57 and x86 5-level).
        for check in [
            Paging::<Sv57, ()>::is_valid_virtual_address,
            Paging::<FiveLevelPaging, ()>::is_valid_virtual_address,
        ] {
            assert!(check(0x00ff_ffff_ffff_ffff));
            assert!(!check(0x0100_0000_0000_0000));
            assert!(!check(0xfeff_ffff_ffff_ffff));
            assert!(check(0xff00_0000_0000_0000));
        }
    }

    #[test]
    fn accessors() {
        let helper = FakePageTables::new();
        let root = helper.new_table();
        let state = X86SystemState { page1gb: true };
        let paging = new_paging::<FourLevelPaging>(root, &helper, state);
        assert_eq!(paging.root_paddr(), root);
        assert_eq!(paging.state(), &state);
    }

    /// Maps a page through a terminal entry `levels_above_last` levels above
    /// the last and checks that the walk of an address within that page yields
    /// exactly the entries leading to it.
    fn check_walk_to_terminal<S: PagingScheme>(config: &TestConfig<S>, levels_above_last: usize)
    where
        S::Entry: fmt::Debug + Eq,
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let depth = S::LEVELS.len() - levels_above_last;

        let mut helper = FakePageTables::new();
        let tables: Vec<u64> = (0..depth).map(|_| helper.new_table()).collect();
        let mut expected = Vec::new();
        for i in 0..depth {
            let level = S::LEVELS[i];
            let entry = if i + 1 < depth {
                config.make_non_terminal(level, tables[i + 1])
            } else {
                config.make_terminal(level, PAGE_PADDR)
            };
            helper.set_entry(tables[i], INDICES[i], entry);
            expected.push(WalkStep::<S> {
                level,
                table_paddr: tables[i],
                entry_index: INDICES[i],
                entry,
            });
        }

        // An offset into the page with bits set throughout, so that the bits
        // below a larger page's alignment are seen not to bear on the walk.
        let offset = 0x2abc_defa & ((1u64 << (12 + 9 * levels_above_last)) - 1);

        // The tables are read here through an exclusive reference, which is a
        // reader as well.
        //
        // SAFETY: `FakePageTables::read_entry()` is valid to call with any
        // arguments.
        let paging = unsafe { Paging::<S, _>::new(tables[0], &mut helper, config.state) };
        let mut walk = paging.walk(test_vaddr::<S>(depth) | offset);
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(walk.size_hint(), (1, Some(S::LEVELS.len() - i)));
            let step = walk.next().unwrap();
            assert_eq!(step, *exp);
            assert_eq!(step.entry_paddr(), exp.table_paddr + 8 * exp.entry_index as u64);
            let kind =
                if i + 1 < depth { WalkStepKind::NonTerminal } else { WalkStepKind::Terminal };
            assert_eq!(step.kind(), kind);
        }
        assert_eq!(walk.size_hint(), (0, Some(0)));
        assert_eq!(walk.next(), None);
        assert_eq!(walk.next(), None);
    }

    fn walk_4kib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        S::Entry: fmt::Debug + Eq,
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        check_walk_to_terminal(&config, 0);
    }
    test_for_all_schemes!(walk_4kib_page);

    fn walk_2mib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        S::Entry: fmt::Debug + Eq,
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        check_walk_to_terminal(&config, 1);
    }
    test_for_all_schemes!(walk_2mib_page);

    fn walk_1gib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        S::Entry: fmt::Debug + Eq,
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        if !config.one_gib_allowed {
            return;
        }
        check_walk_to_terminal(&config, 2);
    }
    test_for_all_schemes!(walk_1gib_page);

    fn walk_stops_on_non_present<S: PagingScheme>(config: TestConfig<S>)
    where
        S::Entry: fmt::Debug + Eq,
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let vaddr = test_vaddr::<S>(S::LEVELS.len());

        let helper = FakePageTables::new();
        let tables: Vec<u64> = S::LEVELS.iter().map(|_| helper.new_table()).collect();
        let paging = new_paging::<S>(tables[0], &helper, config.state);

        // Each pass finds the walk cut short one level deeper, and then extends
        // the hierarchy by a level for the next.
        for (i, &level) in S::LEVELS.iter().enumerate() {
            let steps: Vec<_> = paging.walk(vaddr).collect();
            assert_eq!(steps.len(), i + 1);
            assert_eq!(steps[i].level, level);
            assert_eq!(steps[i].table_paddr, tables[i]);
            assert_eq!(steps[i].entry_index, INDICES[i]);
            assert_eq!(steps[i].kind(), WalkStepKind::NotPresent);

            if let Some(&next) = tables.get(i + 1) {
                helper.set_entry(tables[i], INDICES[i], config.make_non_terminal(level, next));
            }
        }
    }
    test_for_all_schemes!(walk_stops_on_non_present);

    /// Checks that a walk that reaches `malformed`, a present and non-terminal
    /// entry, at the last level ends there as [`WalkStepKind::Malformed`].
    fn check_walk_to_malformed<S: PagingScheme>(config: &TestConfig<S>, malformed: S::Entry)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let last = S::LEVELS.len() - 1;

        let helper = FakePageTables::new();
        let tables: Vec<u64> = S::LEVELS.iter().map(|_| helper.new_table()).collect();
        for i in 0..last {
            let entry = config.make_non_terminal(S::LEVELS[i], tables[i + 1]);
            helper.set_entry(tables[i], INDICES[i], entry);
        }
        helper.set_entry(tables[last], INDICES[last], malformed);

        let paging = new_paging::<S>(tables[0], &helper, config.state);
        let vaddr = test_vaddr::<S>(S::LEVELS.len());
        let kinds: Vec<_> = paging.walk(vaddr).map(|step| step.kind()).collect();
        assert_eq!(kinds.len(), S::LEVELS.len());
        assert!(kinds[..last].iter().all(|&kind| kind == WalkStepKind::NonTerminal));
        assert_eq!(kinds[last], WalkStepKind::Malformed);
    }

    // There is no x86 case: its entries at the last level are always terminal.
    #[test]
    fn walk_stops_on_malformed_last_level() {
        // RISC-V: V = 1 with R = W = X = 0, which encodes a pointer to a
        // next-level table.
        check_walk_to_malformed::<Sv39>(
            &TestConfig {
                state: (),
                memory: RiscvMemoryType::Pma,
                one_gib_allowed: true,
                user_access_allowed: true,
            },
            1.into(),
        );

        // ARM: the valid bit set with the table/page bit clear, which encodes
        // a block and is reserved at the last level.
        check_walk_to_malformed::<Lower4K48Bit>(
            &TestConfig {
                state: arm_state(TranslationRegime::DualEl),
                memory: arm_memory(),
                one_gib_allowed: true,
                user_access_allowed: true,
            },
            1.into(),
        );
    }

    #[test]
    #[should_panic(expected = "outside the valid range")]
    fn walk_rejects_non_canonical_vaddr() {
        let helper = FakePageTables::new();
        let root = helper.new_table();
        let paging = new_paging::<Sv48>(root, &helper, ());
        let _ = paging.walk(0x0000_8000_0000_0000);
    }

    #[test]
    #[should_panic(expected = "is not 0x1000-aligned")]
    fn new_rejects_misaligned_root() {
        let helper = FakePageTables::new();
        let _ = new_paging::<Sv48>(0x1001, &helper, ());
    }

    #[test]
    #[should_panic(expected = "exceeds maximum")]
    fn new_rejects_out_of_range_root() {
        let helper = FakePageTables::new();
        let _ = new_paging::<Sv48>(1 << 56, &helper, ());
    }

    /// Maps a page at `page_paddr` through a terminal entry
    /// `levels_above_last` levels above the last and checks the queries of
    /// addresses within that page.
    fn check_query_of_page<S: PagingScheme>(
        config: &TestConfig<S>,
        levels_above_last: usize,
        page_paddr: u64,
    ) where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let depth = S::LEVELS.len() - levels_above_last;
        let page_size = 1u64 << (12 + 9 * levels_above_last);
        let page_vaddr = test_vaddr::<S>(depth);

        let helper = FakePageTables::new();
        let tables: Vec<u64> = (0..depth).map(|_| helper.new_table()).collect();
        for i in 0..depth {
            let level = S::LEVELS[i];
            let entry = if i + 1 < depth {
                config.make_non_terminal(level, tables[i + 1])
            } else {
                config.make_terminal(level, page_paddr)
            };
            helper.set_entry(tables[i], INDICES[i], entry);
        }

        let paging = new_paging::<S>(tables[0], &helper, config.state);
        for offset in [0, 0x2abc_defa & (page_size - 1), page_size - 1] {
            let result = paging.query(page_vaddr | offset).unwrap();
            assert_eq!(result.paddr, page_paddr | offset);
            assert_eq!(result.page, MappedPage { paddr: page_paddr, size: page_size });
            assert_eq!(result.access, config.max_terminal_access());
        }
    }

    fn query_4kib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        check_query_of_page(&config, 0, PAGE_PADDR);
    }
    test_for_all_schemes!(query_4kib_page);

    fn query_2mib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        check_query_of_page(&config, 1, PAGE_PADDR);
    }
    test_for_all_schemes!(query_2mib_page);

    fn query_1gib_page<S: PagingScheme>(config: TestConfig<S>)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        if !config.one_gib_allowed {
            return;
        }
        check_query_of_page(&config, 2, PAGE_PADDR);
    }
    test_for_all_schemes!(query_1gib_page);

    // Only the RISC-V schemes here permit pages larger than 1GiB.
    #[test]
    fn query_largest_pages() {
        // Aligned for a page of up to 256TiB.
        const PADDR: u64 = 1 << 48;

        let sv48 = TestConfig::<Sv48> {
            state: (),
            memory: RiscvMemoryType::Pma,
            one_gib_allowed: true,
            user_access_allowed: true,
        };
        let sv57 = TestConfig::<Sv57> {
            state: (),
            memory: RiscvMemoryType::Pma,
            one_gib_allowed: true,
            user_access_allowed: true,
        };

        // 512GiB pages.
        check_query_of_page(&sv48, 3, PADDR);
        check_query_of_page(&sv57, 3, PADDR);

        // 256TiB pages.
        check_query_of_page(&sv57, 4, PADDR);
    }

    fn query_translation_fault<S: PagingScheme>(config: TestConfig<S>)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let vaddr = test_vaddr::<S>(S::LEVELS.len());

        let helper = FakePageTables::new();
        let tables: Vec<u64> = S::LEVELS.iter().map(|_| helper.new_table()).collect();
        let paging = new_paging::<S>(tables[0], &helper, config.state);

        // Each pass finds the translation cut short one level deeper, and then
        // extends the hierarchy by a level for the next.
        for (i, &level) in S::LEVELS.iter().enumerate() {
            assert_eq!(paging.query(vaddr), None);

            let entry = match tables.get(i + 1) {
                Some(&next) => config.make_non_terminal(level, next),
                None => config.make_terminal(level, PAGE_PADDR),
            };
            helper.set_entry(tables[i], INDICES[i], entry);
        }

        let result = paging.query(vaddr).unwrap();
        assert_eq!(result.paddr, PAGE_PADDR);
        assert_eq!(result.page, MappedPage { paddr: PAGE_PADDR, size: 0x1000 });
        assert_eq!(result.access, config.max_terminal_access());
    }
    test_for_all_schemes!(query_translation_fault);

    fn query_reports_terminal_permissions<S: PagingScheme>(config: TestConfig<S>)
    where
        <S::Entry as PageTableEntry>::SystemState: Copy,
    {
        let last = S::LEVELS.len() - 1;
        let vaddr = test_vaddr::<S>(S::LEVELS.len());

        // The tables above the page are maximally permissive, so the result
        // should be the access of the terminal entry alone.
        let helper = FakePageTables::new();
        let tables: Vec<u64> = S::LEVELS.iter().map(|_| helper.new_table()).collect();
        for i in 0..last {
            let entry = config.make_non_terminal(S::LEVELS[i], tables[i + 1]);
            helper.set_entry(tables[i], INDICES[i], entry);
        }
        let mut terminal = S::Entry::default();
        terminal.set(
            S::LEVELS[last],
            &config.state,
            &PagingSettings::Terminal {
                address: PAGE_PADDR,
                access: AccessPermissions::READABLE,
                memory: config.memory,
                global: false,
            },
        );
        helper.set_entry(tables[last], INDICES[last], terminal);

        let paging = new_paging::<S>(tables[0], &helper, config.state);
        let result = paging.query(vaddr).unwrap();
        assert_eq!(result.access, AccessPermissions::READABLE);
    }
    test_for_all_schemes!(query_reports_terminal_permissions);

    #[test]
    #[should_panic(expected = "outside the valid range")]
    fn query_rejects_non_canonical_vaddr() {
        let helper = FakePageTables::new();
        let root = helper.new_table();
        let paging = new_paging::<Sv48>(root, &helper, ());
        let _ = paging.query(0x0000_8000_0000_0000);
    }

    #[test]
    fn query_intersects_non_terminal_permissions() {
        /// Checks the access reported for a page of access `terminal_access`
        /// mapped through a table that narrows access to `table_access`.
        fn check<S: PagingScheme>(
            state: <S::Entry as PageTableEntry>::SystemState,
            memory: <S::Entry as PageTableEntry>::MemoryType,
            table_access: AccessPermissions,
            terminal_access: AccessPermissions,
            expected: AccessPermissions,
        ) where
            <S::Entry as PageTableEntry>::SystemState: Copy,
        {
            let config =
                TestConfig::<S> { state, memory, one_gib_allowed: true, user_access_allowed: true };
            let vaddr = extend_vaddr::<S>(0x20_1000);
            let paddr = 0x10_1000;

            let helper = FakePageTables::new();
            let first = helper.new_table();
            let second = helper.new_table();
            let third = helper.new_table();
            let fourth = helper.new_table();

            let mut restricted = S::Entry::default();
            restricted.set(
                S::LEVELS[1],
                &state,
                &PagingSettings::NonTerminal { address: third, access: table_access },
            );

            let mut terminal = S::Entry::default();
            terminal.set(
                S::LEVELS[3],
                &state,
                &PagingSettings::Terminal {
                    address: paddr,
                    access: terminal_access,
                    memory,
                    global: false,
                },
            );

            helper.set_entry(first, 0, config.make_non_terminal(S::LEVELS[0], second));
            helper.set_entry(second, 0, restricted);
            helper.set_entry(third, 1, config.make_non_terminal(S::LEVELS[2], fourth));
            helper.set_entry(fourth, 1, terminal);

            let paging = new_paging::<S>(first, &helper, state);
            let result = paging.query(vaddr).unwrap();
            assert_eq!(result.paddr, paddr);
            assert_eq!(result.access, expected);
        }

        let all = AccessPermissions::all();
        let rx = AccessPermissions::READABLE | AccessPermissions::EXECUTABLE;
        let rwu = all - AccessPermissions::EXECUTABLE;
        for (table_access, terminal_access, expected) in [
            // A table narrows the access of a maximally permissive page.
            (rx, all, rx),
            // A table and the page each withhold what the other grants.
            (rx, rwu, AccessPermissions::READABLE),
            // A table withholds executability alone.
            (rwu, all, rwu),
        ] {
            check::<Lower4K48Bit>(
                arm_state(TranslationRegime::DualEl),
                arm_memory(),
                table_access,
                terminal_access,
                expected,
            );
            check::<FourLevelPaging>(
                X86SystemState { page1gb: true },
                (),
                table_access,
                terminal_access,
                expected,
            );
        }
    }

    #[test]
    fn query_non_terminal_last_level_returns_none() {
        fn check<S: PagingScheme>(
            state: <S::Entry as PageTableEntry>::SystemState,
            memory: <S::Entry as PageTableEntry>::MemoryType,
            invalid_leaf: S::Entry,
        ) where
            <S::Entry as PageTableEntry>::SystemState: Copy,
        {
            let config =
                TestConfig::<S> { state, memory, one_gib_allowed: true, user_access_allowed: true };
            assert!(invalid_leaf.present());
            assert!(!invalid_leaf.terminal(S::LEVELS[3]));

            let vaddr = extend_vaddr::<S>(0x1000);
            let helper = FakePageTables::new();
            let first = helper.new_table();
            let second = helper.new_table();
            let third = helper.new_table();
            let fourth = helper.new_table();

            helper.set_entry(first, 0, config.make_non_terminal(S::LEVELS[0], second));
            helper.set_entry(second, 0, config.make_non_terminal(S::LEVELS[1], third));
            helper.set_entry(third, 0, config.make_non_terminal(S::LEVELS[2], fourth));
            helper.set_entry(fourth, 1, invalid_leaf);

            let paging = new_paging::<S>(first, &helper, state);
            assert_eq!(paging.walk(vaddr).count(), 4);
            assert_eq!(paging.query(vaddr), None);
        }

        // The valid bit (bit 0) set on its own. On ARM, this encodes a block,
        // which is reserved at the last level; on RISC-V, a pointer to a
        // next-level table, of which there is none.
        check::<Lower4K48Bit>(
            arm_state(TranslationRegime::DualEl),
            arm_memory(),
            <Lower4K48Bit as PagingScheme>::Entry::from(1u64),
        );
        check::<Sv48>((), RiscvMemoryType::Pma, <Sv48 as PagingScheme>::Entry::from(1u64));
    }

    #[test]
    fn query_misaligned_superpage() {
        const PAGE_SIZE: u64 = 0x20_0000;
        const PAGE_PADDR: u64 = 0x4020_0000;
        const OFFSET: u64 = 0x12_3456;

        let config = TestConfig::<Sv48> {
            state: (),
            memory: RiscvMemoryType::Pma,
            one_gib_allowed: true,
            user_access_allowed: true,
        };

        let helper = FakePageTables::new();
        let first = helper.new_table();
        let second = helper.new_table();
        let third = helper.new_table();

        // A RISC-V entry encodes its address with 4KiB granularity at every
        // level, the PPN beginning at bit 10. Setting the lowest PPN bit of a
        // 2MiB page entry leaves its address misaligned by 4KiB.
        let aligned: u64 = config.make_terminal(Sv48::LEVELS[2], PAGE_PADDR).into();
        let misaligned = <Sv48 as PagingScheme>::Entry::from(aligned | (1 << 10));
        assert_eq!(misaligned.address(Sv48::LEVELS[2]), PAGE_PADDR | 0x1000);

        helper.set_entry(first, 0, config.make_non_terminal(Sv48::LEVELS[0], second));
        helper.set_entry(second, 0, config.make_non_terminal(Sv48::LEVELS[1], third));
        helper.set_entry(third, 0, misaligned);

        let paging = new_paging::<Sv48>(first, &helper, ());
        let result = paging.query(OFFSET).unwrap();
        assert_eq!(result.paddr, PAGE_PADDR | OFFSET);
        assert_eq!(result.page, MappedPage { paddr: PAGE_PADDR, size: PAGE_SIZE });
    }
}
