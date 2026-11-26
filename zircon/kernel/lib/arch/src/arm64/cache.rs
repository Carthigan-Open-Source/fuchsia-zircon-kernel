// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::{bitfield_repr, layout, multilayout};
use regio::arm64::{SysReg, spec};

/// [arm/v8]: D13.2.33  CTR_EL0, Cache Type Register.
pub const CTR_EL0: SysReg<spec::CTR_EL0, CacheTypeRegister> = SysReg::new();

/// L1 instruction cache policy.
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum L1ICachePolicy {
    Vpipt = 0b00,
    Aivivt = 0b01,
    Vipt = 0b10,
    Pipt = 0b11,
}

layout!({
    /// The layout of [`CTR_EL0`].
    pub struct CacheTypeRegister(u64);
    {
        let __ @ 63..38;
        let tmin_line @ 37..32;
        let __ @ 31 = 1;
        let __ @ 30;
        let dic @ 29;
        let idc @ 28;
        let cwg @ 27..24;
        let erg @ 23..20;

        /// log2 of the number of words in the smallest data cache line.
        let dmin_line @ 19..16;

        let l1_ip @ 15..14: L1ICachePolicy;
        let __ @ 13..4;

        /// log2 of the number of words in the smallest instruction cache line.
        let imin_line @ 3..0;
    }
});

impl CacheTypeRegister {
    /// Returns the smallest data cache line size in bytes.
    pub const fn dcache_line_size(&self) -> usize {
        (1 << self.dmin_line()) * size_of::<u32>()
    }

    /// Returns the smallest instruction cache line size in bytes.
    pub const fn icache_line_size(&self) -> usize {
        (1 << self.imin_line()) * size_of::<u32>()
    }
}

/// [arm/v8]: D13.2.36  DCZID_EL0, Data Cache Zero ID register
pub const DCZID_EL0: SysReg<spec::DCZID_EL0, DataCacheZeroIdRegister> = SysReg::new();

layout!({
    /// The layout of [`DCZID_EL0`].
    pub struct DataCacheZeroIdRegister(u64);
    {
        let __ @ 63..5;
        let dzp @ 4;
        let bz @ 3..0;
    }
});

impl DataCacheZeroIdRegister {
    /// Returns the block size for DC ZVA in bytes.
    pub fn zva_line_size(&self) -> usize {
        (1 << self.bz()) * size_of::<u32>()
    }
}

/// [arm/sysreg]/clidr_el1: CLIDR_EL1, Cache Level ID Register
pub const CLIDR_EL1: SysReg<spec::CLIDR_EL1, CacheLevelIdRegister> = SysReg::new();

/// The type of cache implemented at a given level, per the `ctype<n>` fields
/// of [`CacheLevelIdRegister`].
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum CacheType {
    /// No cache at this level; no caches exist at higher levels either.
    None = 0b000,
    Instruction = 0b001,
    Data = 0b010,
    /// Separate instruction and data caches.
    Separate = 0b011,
    Unified = 0b100,
}

impl CacheType {
    pub const fn has_instruction_cache(self) -> bool {
        matches!(self, Self::Instruction | Self::Separate)
    }

    pub const fn has_data_cache(self) -> bool {
        matches!(self, Self::Data | Self::Separate)
    }
}

/// The type of allocation tag cache implemented at a given level, per the
/// `ttype<n>` fields of [`CacheLevelIdRegister`] (FEAT_MTE2).
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum TagCacheType {
    None = 0b00,
    /// Separate allocation tag cache.
    Separate = 0b01,
    /// Unified allocation tag and data cache, with tags and data in unified
    /// lines.
    UnifiedLines = 0b10,
    /// Unified allocation tag and data cache, with tags and data in separate
    /// lines.
    SeparateLines = 0b11,
}

layout!({
    /// The layout of [`CLIDR_EL1`].
    pub struct CacheLevelIdRegister(u64);
    {
        let __ @ 63..47;
        let ttype7 @ 46..45: TagCacheType; // Tag cache type at L7
        let ttype6 @ 44..43: TagCacheType;
        let ttype5 @ 42..41: TagCacheType;
        let ttype4 @ 40..39: TagCacheType;
        let ttype3 @ 38..37: TagCacheType;
        let ttype2 @ 36..35: TagCacheType;
        let ttype1 @ 34..33: TagCacheType;
        let icb @ 32..30; // Inner cache boundary
        let lou_u @ 29..27; // Level of Unification Uniprocessor
        let loc @ 26..24; // Level of Coherence
        let lou_is @ 23..21; // Level of Unification Inner Shareable
        let ctype7 @ 20..18: CacheType; // Cache type at L7
        let ctype6 @ 17..15: CacheType;
        let ctype5 @ 14..12: CacheType;
        let ctype4 @ 11..9: CacheType;
        let ctype3 @ 8..6: CacheType;
        let ctype2 @ 5..3: CacheType;
        let ctype1 @ 2..0: CacheType;
    }
});

impl CacheLevelIdRegister {
    /// The number of cache levels described by the register.
    pub const MAX_LEVELS: usize = 7;

    /// Returns the type of cache at `level`, which is zero-based (L1 is level
    /// 0) to match the `level` field of [`CacheSizeSelectionRegister`].
    ///
    /// Panics if `level` is not below [`Self::MAX_LEVELS`] or the field holds
    /// a reserved value.
    pub fn cache_type(&self, level: usize) -> CacheType {
        match level {
            0 => self.ctype1(),
            1 => self.ctype2(),
            2 => self.ctype3(),
            3 => self.ctype4(),
            4 => self.ctype5(),
            5 => self.ctype6(),
            6 => self.ctype7(),
            _ => panic!("cache level {level} out of range"),
        }
    }

    /// Returns the type of allocation tag cache at `level`, which is
    /// zero-based (L1 is level 0).
    ///
    /// Panics if `level` is not below [`Self::MAX_LEVELS`].
    pub fn tag_cache_type(&self, level: usize) -> TagCacheType {
        match level {
            0 => self.ttype1(),
            1 => self.ttype2(),
            2 => self.ttype3(),
            3 => self.ttype4(),
            4 => self.ttype5(),
            5 => self.ttype6(),
            6 => self.ttype7(),
            _ => panic!("cache level {level} out of range"),
        }
    }
}

/// [arm/sysreg]/ccsidr_el1: CCSIDR_EL1, Current Cache Size ID Register
///
/// Layout without FEAT_CCIDX; use [`CCSIDR_EL1_CCIDX`] when
/// `ID_AA64MMFR2_EL1.ccidx` reports the revised format.
pub const CCSIDR_EL1: SysReg<spec::CCSIDR_EL1, CacheSizeIdRegister> = SysReg::new();

/// [arm/sysreg]/ccsidr_el1: CCSIDR_EL1, Current Cache Size ID Register
///
/// Layout with FEAT_CCIDX.
pub const CCSIDR_EL1_CCIDX: SysReg<spec::CCSIDR_EL1, CacheSizeIdRegisterCcidx> = SysReg::new();

multilayout!({
    /// The layout of [`CCSIDR_EL1`].
    #[bitrs(legacy)]
    pub struct CacheSizeIdRegister(u64);

    /// The layout of [`CCSIDR_EL1_CCIDX`].
    #[bitrs(ccidx)]
    pub struct CacheSizeIdRegisterCcidx(u64);

    #[legacy]
    {
        let __ @ 63..28;
        let num_sets @ 27..13; // Number of sets, minus 1
        let associativity @ 12..3; // Associativity, minus 1
    }

    #[ccidx]
    {
        let __ @ 63..56;
        let num_sets @ 55..32; // Number of sets, minus 1
        let __ @ 31..24;
        let associativity @ 23..3; // Associativity, minus 1
    }

    {
        /// log2 of the number of words in a cache line, minus 2.
        let line_size @ 2..0;
    }
});

macro_rules! impl_cache_size_id {
    ($($layout:ty),*) => {
        $(
            impl $layout {
                /// Returns the number of sets.
                pub const fn sets(&self) -> u32 {
                    self.num_sets() as u32 + 1
                }

                /// Returns the associativity (number of ways).
                pub const fn ways(&self) -> u32 {
                    self.associativity() as u32 + 1
                }

                /// Returns the cache line size in bytes.
                pub const fn line_size_bytes(&self) -> usize {
                    1 << (self.line_size() as usize + 4)
                }
            }
        )*
    };
}

impl_cache_size_id!(CacheSizeIdRegister, CacheSizeIdRegisterCcidx);

/// [arm/sysreg]/csselr_el1: CSSELR_EL1, Cache Size Selection Register
pub const CSSELR_EL1: SysReg<spec::CSSELR_EL1, CacheSizeSelectionRegister> = SysReg::new();

layout!({
    /// The layout of [`CSSELR_EL1`].
    pub struct CacheSizeSelectionRegister(u64);
    {
        let __ @ 63..5;
        let tnd @ 4; // Allocation tag not data (FEAT_MTE2)
        let level @ 3..1; // Cache level, zero-based (L1 is 0)
        let ind @ 0; // Instruction not data
    }
});

impl CacheSizeSelectionRegister {
    /// Returns a value selecting the instruction or data cache at `level`,
    /// which is zero-based (L1 is level 0).
    pub fn select(level: u8, instruction: bool) -> Self {
        *Self::new().set_level(level).set_ind(instruction)
    }
}

/// Calls `op` once for each `line_size`-aligned address covering `[vaddr, vaddr + size)`.
///
/// Does nothing when `size == 0`. Panics if `vaddr + (size - 1)` overflows `usize`.
#[cfg(any(target_arch = "aarch64", test))]
#[inline]
fn for_each_cache_line(vaddr: usize, size: usize, line_size: usize, mut op: impl FnMut(usize)) {
    debug_assert!(line_size.is_power_of_two());
    if size == 0 {
        return;
    }
    let last_byte = vaddr.checked_add(size - 1).expect("cache sync range overflow");
    // Ensure alignment with the cache line size (a power of two).
    let line_mask = !(line_size - 1);
    let mut line = vaddr & line_mask;
    let last_line = last_byte & line_mask;
    loop {
        op(line);
        if line == last_line {
            break;
        }
        line = line.wrapping_add(line_size);
    }
}

/// Ensures that the instruction and data caches are in coherence after the
/// modification of provided address ranges. The caches are regarded as coherent
/// (with respect to the ranges passed to [`Self::sync_range`]) only after the
/// associated object is destroyed.
///
/// Note: when `!CTR_EL0.DIC` and `possible_aliasing` is `true`, dropping this
/// context executes `ic ialluis`, which requires EL1 or higher and raises
/// `UNDEFINED` at EL0.
#[cfg(target_arch = "aarch64")]
#[must_use]
#[derive(Debug)]
pub struct GlobalCacheConsistencyContext {
    possible_aliasing: bool,
}

#[cfg(target_arch = "aarch64")]
impl GlobalCacheConsistencyContext {
    /// Constructs a `GlobalCacheConsistencyContext` with an expectation around
    /// whether virtual address aliasing is possible among the address ranges to
    /// be recorded.
    #[inline]
    pub const fn with_possible_aliasing(possible_aliasing: bool) -> Self {
        Self { possible_aliasing }
    }

    /// Defaults to the general assumption that aliasing among the address
    /// ranges to be recorded is possible if the instruction cache is VIPT.
    #[inline]
    pub fn new() -> Self {
        Self { possible_aliasing: CTR_EL0.read().l1_ip() == L1ICachePolicy::Vipt }
    }

    /// Records a virtual address range that should factor into consistency.
    ///
    /// # Safety
    ///
    /// When `size > 0`:
    /// - `vaddr + (size - 1)` must not overflow `usize`, and the inclusive virtual address range
    ///   `[vaddr, vaddr + (size - 1)]` must remain mapped and readable for the duration of this
    ///   call (`Drop` does not re-access recorded ranges).
    /// - If the range overlaps a Rust-managed allocation, its provenance must have been exposed
    ///   (e.g., via `pointer::expose_provenance`) before calling this method.
    pub unsafe fn sync_range(&mut self, vaddr: usize, size: usize) {
        let ctr = CTR_EL0.read();

        // If CTR_EL0.IDC is unset, cleaning the data cache to the PoU is required
        // for instruction-to-data cache coherence.
        if !ctr.idc() {
            for_each_cache_line(vaddr, size, ctr.dcache_line_size(), |line| {
                // SAFETY: Caller guarantees `[vaddr, vaddr + (size - 1)]` does not overflow
                // `usize`, remains mapped and readable for the duration of this call, and has
                // exposed provenance if it overlaps a Rust-managed allocation. `dc cvau` cleans
                // the line to PoU without touching the stack or flags (`nostack,
                // preserves_flags`), and omitting `nomem` orders prior stores before cache
                // maintenance.
                unsafe {
                    core::arch::asm!(
                        "dc cvau, {0}",
                        in(reg) line,
                        options(nostack, preserves_flags),
                    );
                }
            });
        }

        // Regardless of if we had flushed or not we need to at least make sure all of
        // the pending writes to this range have entered the cache system for any pending
        // icache flushes.
        super::dsb(super::BarrierOption::Ish);

        // A continuation of the comment on a similar block in the destructor. If
        // CTR_EL0.DIC is unset, then we must invalidate - and if there is not
        // aliasing, then we can rely on invalidation by virtual address.
        if !ctr.dic() && !self.possible_aliasing {
            for_each_cache_line(vaddr, size, ctr.icache_line_size(), |line| {
                // SAFETY: Caller guarantees `[vaddr, vaddr + (size - 1)]` does not overflow
                // `usize`, remains mapped and readable for the duration of this call, and has
                // exposed provenance if it overlaps a Rust-managed allocation. `ic ivau`
                // invalidates the line to PoU without touching the stack or flags (`nostack,
                // preserves_flags`), and omitting `nomem` orders cache maintenance relative to
                // surrounding memory operations.
                unsafe {
                    core::arch::asm!(
                        "ic ivau, {0}",
                        in(reg) line,
                        options(nostack, preserves_flags),
                    );
                }
            });
            super::dsb(super::BarrierOption::Ish);
            super::isb();
        } else if ctr.dic() {
            // If CTR_EL0.DIC is set then we do not need to flush any icache, however we still
            // need to add an instruction barrier to keep the cpu from prefetching any invalid
            // instructions before the DSB is issued above.
            // The ideal code sequence for a cpu with IDC & DIC == 1 is DSB ISH + ISB.
            super::isb();
        }
    }

    /// Records a byte slice that should factor into consistency.
    #[inline]
    pub fn sync_slice(&mut self, bytes: &[u8]) {
        // SAFETY: When `bytes` is non-empty, `bytes` is a valid mapped readable slice for the
        // duration of this call (`vaddr + (size - 1)` cannot overflow `usize`), and
        // `expose_provenance()` exposes its provenance so LLVM does not eliminate prior stores
        // before the `dc cvau`/`ic ivau` inline assembly. When `bytes` is empty, `bytes.as_ptr()`
        // is a non-null pointer (such as `NonNull::dangling()` for `&[]`), which is safe to pass
        // to `expose_provenance()` and vacuously satisfies `sync_range` because `size == 0` skips
        // both `asm!` loops.
        unsafe { self.sync_range(bytes.as_ptr().expose_provenance(), bytes.len()) };
    }
}

#[cfg(target_arch = "aarch64")]
impl Default for GlobalCacheConsistencyContext {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_arch = "aarch64")]
impl Drop for GlobalCacheConsistencyContext {
    /// Ensures consistency on destruction.
    #[inline]
    fn drop(&mut self) {
        // If CTR_EL0.DIC is unset, invalidating the instruction cache to the PoU
        // is required for data-to-instruction cache coherence. Furthermore, if there
        // is possible aliasing then we cannot rely on invalidation by virtual
        // address and must resort to invalidating the entirety of the instruction
        // cache.
        if !CTR_EL0.read().dic() && self.possible_aliasing {
            invalidate_global_instruction_cache();
        }
    }
}

/// Invalidate the entire instruction cache.
///
/// Executes `ic ialluis`, which requires EL1 or higher and raises `UNDEFINED`
/// at EL0.
#[cfg(target_arch = "aarch64")]
#[inline]
pub fn invalidate_global_instruction_cache() {
    // Instruction cache: invalidate all ("iall") inner-shareable ("is") caches
    // to point of unification ("u").
    // SAFETY: `ic ialluis` invalidates instruction caches to PoU without touching the stack or
    // `PSTATE.NZCV` (`nostack, preserves_flags`); omitting `nomem` orders cache maintenance
    // relative to surrounding memory operations.
    unsafe {
        core::arch::asm!("ic ialluis", options(nostack, preserves_flags));
    }
    super::dsb(super::BarrierOption::Ish);
    super::isb();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_type_el0() {
        let ctr = *CacheTypeRegister::new().set_dmin_line(4).set_imin_line(4);
        assert_eq!(ctr.dcache_line_size(), 64);
        assert_eq!(ctr.icache_line_size(), 64);
    }

    #[test]
    fn data_cache_zero_id_el0() {
        let dczid = *DataCacheZeroIdRegister::new().set_bz(4);
        assert_eq!(dczid.zva_line_size(), 64);
    }

    #[test]
    fn cache_level_id_el1() {
        let clidr = *CacheLevelIdRegister::new()
            .set_ctype1(CacheType::Separate)
            .set_ctype2(CacheType::Unified)
            .set_ttype2(TagCacheType::UnifiedLines)
            .set_loc(2)
            .set_lou_is(1);
        assert_eq!(clidr.cache_type(0), CacheType::Separate);
        assert_eq!(clidr.cache_type(1), CacheType::Unified);
        assert_eq!(clidr.cache_type(2), CacheType::None);
        assert_eq!(clidr.tag_cache_type(0), TagCacheType::None);
        assert_eq!(clidr.tag_cache_type(1), TagCacheType::UnifiedLines);
        assert_eq!(clidr.loc(), 2);
        assert_eq!(clidr.lou_is(), 1);
        assert!(CacheType::Separate.has_instruction_cache());
        assert!(CacheType::Separate.has_data_cache());
        assert!(!CacheType::Instruction.has_data_cache());
        assert!(!CacheType::Unified.has_data_cache());
    }

    #[test]
    fn cache_size_id_el1() {
        let ccsidr =
            *CacheSizeIdRegister::new().set_num_sets(63).set_associativity(3).set_line_size(2);
        assert_eq!(ccsidr.sets(), 64);
        assert_eq!(ccsidr.ways(), 4);
        assert_eq!(ccsidr.line_size_bytes(), 64);

        let ccsidr = *CacheSizeIdRegisterCcidx::new()
            .set_num_sets(2047)
            .set_associativity(15)
            .set_line_size(3);
        assert_eq!(ccsidr.sets(), 2048);
        assert_eq!(ccsidr.ways(), 16);
        assert_eq!(ccsidr.line_size_bytes(), 128);
    }

    #[test]
    fn cache_size_selection_el1() {
        let csselr = CacheSizeSelectionRegister::select(2, true);
        assert_eq!(csselr.bits(), 0b101);
        assert_eq!(csselr.level(), 2);
        assert!(csselr.ind());
    }

    #[test]
    fn for_each_cache_line_empty() {
        for vaddr in [0usize, 1, 63, 64, usize::MAX] {
            let mut visited = Vec::new();
            for_each_cache_line(vaddr, 0, 64, |line| visited.push(line));
            assert!(visited.is_empty(), "vaddr={vaddr:#x}");
        }
    }

    #[test]
    fn for_each_cache_line_straddling() {
        let mut visited = Vec::new();
        for_each_cache_line(1, 1, 64, |line| visited.push(line));
        assert_eq!(visited, vec![0]);

        visited.clear();
        for_each_cache_line(64, 128, 64, |line| visited.push(line));
        assert_eq!(visited, vec![64, 128]);

        visited.clear();
        for_each_cache_line(63, 2, 64, |line| visited.push(line));
        assert_eq!(visited, vec![0, 64]);

        visited.clear();
        for_each_cache_line(63, 66, 64, |line| visited.push(line));
        assert_eq!(visited, vec![0, 64, 128]);
    }

    #[test]
    fn for_each_cache_line_top_of_address_space() {
        let mut visited = Vec::new();
        for_each_cache_line(usize::MAX - 0xfff, 0x1000, 64, |line| visited.push(line));
        assert_eq!(visited.len(), 0x1000 / 64);
        assert_eq!(visited.first(), Some(&(usize::MAX - 0xfff)));
        assert_eq!(visited.last(), Some(&(usize::MAX - 63)));
        for pair in visited.windows(2) {
            assert_eq!(pair[1], pair[0] + 64);
        }

        visited.clear();
        for_each_cache_line(usize::MAX, 1, 64, |line| visited.push(line));
        assert_eq!(visited, vec![usize::MAX - 63]);
    }

    #[test]
    #[should_panic(expected = "cache sync range overflow")]
    fn for_each_cache_line_overflow() {
        for_each_cache_line(usize::MAX - 0xfff, 0x1001, 64, |_| {});
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn global_cache_consistency_context_sync_slice() {
        let mut ctx = GlobalCacheConsistencyContext::with_possible_aliasing(false);
        ctx.sync_slice(&[]);
        let buf = [0u8; 128];
        ctx.sync_slice(&buf);
    }
}
