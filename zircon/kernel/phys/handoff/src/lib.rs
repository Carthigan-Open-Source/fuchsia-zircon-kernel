// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust bindings and safe/unsafe accessors for physboot handoff structures.

#![no_std]

#[expect(non_camel_case_types, non_upper_case_globals)]
mod sys {
    include!(rustenv_path::envpath!("HANDOFF_BINDINGS_RS"));
}

cfg_select! {
    target_arch = "aarch64" => {
        mod arm64;
        use arm64 as arch;
    }
    target_arch = "x86_64" => {
        mod x86;
        use x86 as arch;
    }
    target_arch = "riscv64" => {
        mod riscv64;
        use riscv64 as arch;
    }
}

mod boot_constants;
mod ptr;
mod zircon_abi_spec;

pub use arch::*;
pub use libarch::EarlyTicks;
pub use ptr::*;
pub use stdbind::Optional;
pub use sys::*;

use core::ffi::CStr;

use entropy_pool::EntropyPool;
use fbl::NameArray;
use kprint::kprintln;
use region_alloc::RegionSpan;

unsafe extern "C" {
    // Matches `gPhysHandoff` defined in `zircon/kernel/top/handoff.rs`.
    #[link_name = "gPhysHandoff"]
    static mut PHYS_HANDOFF: *mut Handoff;
}

impl BootTimes {
    /// Returns the early boot timestamp sampled at `i`.
    pub const fn get(&self, i: BootTimesIndex) -> EarlyTicks {
        self.timestamps_[i as usize]
    }
}

impl VmObject {
    /// Returns the NUL-terminated name of this hand-off VM object.
    #[inline]
    pub fn name(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.name).expect("VmObject::name is NUL-terminated")
    }

    /// Returns the name of this hand-off VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self.name` has `0` in its last byte and in every byte
    /// after its first NUL (e.g., as initialized by `physboot`), and that `self.name` is not
    /// modified for the returned borrow's lifetime.
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<VmObjectName>() }> {
        // SAFETY: The caller upholds the byte-tail and immutability preconditions on `self.name`.
        unsafe { NameArray::from_array_ref(&self.name) }
    }

    /// Returns the raw name bytes up to the first NUL byte (or all bytes if none).
    #[inline]
    fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
}

impl Vmo {
    /// Maximum number of extra VMOs expected in the hand-off beyond the
    /// explicitly enumerated ones.
    pub const MAX_EXTRA_HANDOFF_PHYS_VMOS: usize = Vmo_kMaxExtraHandoffPhysVmos;

    /// Returns the page-aligned size of the VMO's physical memory range.
    pub const fn size_bytes<const PAGE_SIZE: usize>(&self) -> usize {
        (self.stream_size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
    }

    /// Returns the VMO name up to the first NUL byte, or `""` if it is not UTF-8.
    pub fn name(&self) -> &str {
        self._base.name().to_str().unwrap_or("")
    }

    /// Returns the name of this VMO.
    ///
    /// # Safety
    ///
    /// `self._base` must satisfy [`VmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<VmObjectName>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `VmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs this VMO's physical range and name with `prefix`.
    pub fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<VmObjectName>() - 3 == 29);
        }
        kprintln!(
            "{:s}: | [0x{:016x}, 0x{:016x}) | VMO  | {:<29s}|",
            prefix,
            self.addr,
            self.addr.wrapping_add(self.stream_size),
            self._base.name_bytes(),
        );
    }
}

impl ElfImage {
    /// Sentinel value in `vmar.mappings[n].paddr` indicating zero-fill pages
    /// rather than pages backed by `Vmo`.
    pub const ZERO_FILL: usize = ElfImage_kZeroFill;
}

impl Mapping {
    /// Returns the name of this mapping.
    ///
    /// # Safety
    ///
    /// `self._base` must satisfy [`VmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<VmObjectName>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `VmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs this mapping's physical range, permissions, name, and virtual range with `prefix`.
    pub fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<VmObjectName>() - 3 == 29);
        }
        // Aligns columns with `Vmo::log` and `Vmar::log` (40-char physical range,
        // 4-char type/perms, 29-char name, virtual range).
        let desc = self.perms.desc();
        kprintln!(
            "{:s}: | [0x{:016x}, 0x{:016x}) | {:>4s} | {:<29s}| [0x{:016x}, 0x{:016x})",
            prefix,
            self.paddr,
            self.paddr.wrapping_add(self.size),
            desc.as_slice(),
            self._base.name_bytes(),
            self.vaddr,
            self.vaddr.wrapping_add(self.size),
        );
    }
}

impl MappingPermissions {
    pub const READABLE: u8 = MappingPermissions_kReadable;
    pub const WRITABLE: u8 = MappingPermissions_kWritable;
    pub const EXECUTABLE: u8 = MappingPermissions_kExecutable;

    #[inline]
    pub const fn readable(self) -> bool {
        (self.perms_ & Self::READABLE) != 0
    }

    #[inline]
    pub const fn writable(self) -> bool {
        (self.perms_ & Self::WRITABLE) != 0
    }

    #[inline]
    pub const fn executable(self) -> bool {
        (self.perms_ & Self::EXECUTABLE) != 0
    }

    /// Returns the 3-character `rwx` permission summary (e.g. `b"rw-"`).
    #[inline]
    pub const fn desc(self) -> [u8; 3] {
        [
            if self.readable() { b'r' } else { b'-' },
            if self.writable() { b'w' } else { b'-' },
            if self.executable() { b'x' } else { b'-' },
        ]
    }
}

impl Vmar {
    /// Returns the name of this VMAR.
    ///
    /// # Safety
    ///
    /// `self._base` must satisfy [`VmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<VmObjectName>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `VmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs the VMAR and its mappings.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Vmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the duration of this call.
    #[inline]
    pub unsafe fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<VmObjectName>() - 3 == 29);
        }
        // Aligns columns with `Vmo::log` and `Mapping::log` (empty 40-char physical
        // range column, 4-char "VMAR" tag, 29-char name, virtual range).
        kprintln!(
            "{:s}: | {:>40s} | VMAR | {:<29s}| [0x{:016x}, 0x{:016x})",
            prefix,
            "",
            self._base.name_bytes(),
            self.base,
            self.base.wrapping_add(self.size),
        );
        // SAFETY: Caller guarantees `self` is a valid `Vmar` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mappings` remains mapped and unmodified for the duration of this call.
        for mapping in unsafe { self.mappings() } {
            mapping.log(prefix);
        }
    }

    /// Returns the union of all mapping permissions in this VMAR.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Vmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the duration of this call.
    #[inline]
    pub unsafe fn permissions(&self) -> MappingPermissions {
        let mut perms = MappingPermissions { perms_: 0 };
        // SAFETY: Caller guarantees `self` is a valid `Vmar` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mappings` remains mapped and unmodified for the duration of this call.
        for mapping in unsafe { self.mappings() } {
            perms.perms_ |= mapping.perms.perms_;
        }
        perms
    }

    /// Returns the mappings within this VMAR.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Vmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn mappings(&self) -> &[Mapping] {
        // SAFETY: Caller guarantees `self` is a valid `Vmar` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mappings` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.mappings.as_ref() }
    }
}

/// Compile-time check that `slice`'s element type (`elfldltl::Elf<>::Addr`) matches
/// `unsafe extern "C" fn()` in size and alignment.
fn assert_init_array_elem<T, S: Storage>(_: &Slice<T, S>) {
    const {
        assert!(size_of::<T>() == size_of::<unsafe extern "C" fn()>());
        assert!(align_of::<T>() == align_of::<unsafe extern "C" fn()>());
    }
}

impl Handoff {
    /// The expected value of `magic`.
    pub const MAGIC: u64 = Handoff_kMagic;

    /// Returns the raw `gPhysHandoff` pointer (null before `post_handoff_bootstrap` or after
    /// `end_handoff`).
    ///
    /// # Safety
    ///
    /// Must not be called concurrently with `post_handoff_bootstrap` or `end_handoff` mutating
    /// `gPhysHandoff`.
    pub unsafe fn as_ptr() -> *const Self {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        unsafe { PHYS_HANDOFF.cast_const() }
    }

    /// Returns a shared reference to the global `Handoff` structure.
    ///
    /// # Safety
    ///
    /// Must only be called after `post_handoff_bootstrap` sets `gPhysHandoff` and before
    /// `end_handoff` unmaps and frees temporary handoff memory. The returned reference must
    /// not be held across `end_handoff`.
    #[inline]
    pub unsafe fn get<'a>() -> &'a Self {
        // SAFETY: Caller guarantees `gPhysHandoff` has been initialized and temporary handoff
        // memory has not yet been freed by `end_handoff`.
        unsafe { Self::as_ptr().as_ref() }.expect("Handoff::get() called with null pointer")
    }

    /// Invokes the ELF `DT_INIT_ARRAY` constructors handed off from physboot.
    ///
    /// # Safety
    ///
    /// Must be called at most once on the boot CPU during early boot after early thread and
    /// debuglog initialization.
    pub unsafe fn call_init_array(&self) {
        assert_init_array_elem(&self.init_array);
        let ptr = self.init_array.as_ptr().cast::<unsafe extern "C" fn()>();
        let len = self.init_array.len();
        // SAFETY: `self.init_array` is a kernel-image slice of `len` non-null relocated
        // `DT_INIT_ARRAY` constructor function pointers (`elfldltl::Elf<>::Addr`, whose size and
        // alignment match `unsafe extern "C" fn()` as verified at compile time above) residing in
        // immutable kernel RELRO/RODATA.
        let init_fns = unsafe { zr::slice_from_raw_parts(ptr, len) };
        for &init_fn in init_fns {
            // TODO(https://fxbug.dev/528405969): Revisit once KCFI covers indirect calls to
            // `DT_INIT_ARRAY` constructors (C++ uses `[[clang::cfi_unchecked_callee]]`).
            // SAFETY: Each `DT_INIT_ARRAY` entry is a valid relocated `extern "C" fn()`
            // constructor; caller guarantees at-most-once single-threaded early-boot execution.
            unsafe { init_fn() };
        }
    }

    /// Returns the temporary handoff slice of extra `Vmo`s.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.extra_vmos` remains mapped and
    /// unmodified for the lifetime of the returned slice (in particular, the slice must not be
    /// used after `end_handoff()`).
    #[inline]
    pub unsafe fn extra_vmos(&self) -> &[Vmo] {
        // SAFETY: Caller guarantees `self` is a valid `Handoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.extra_vmos` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.extra_vmos.as_ref() }
    }

    /// Borrows the handed-off entropy pool in place for the duration of `f`, then clears the slot,
    /// shredding the pool in place without copying its bytes. Returns `None` if no pool was handed
    /// off or it was already consumed.
    ///
    /// The slot is not cleared if `f` unwinds (the kernel builds with `panic = "abort"`).
    ///
    /// # Safety
    ///
    /// For the duration of this call (including while `f` executes, and even when returning
    /// `None`), the hand-off must not end, no other overlapping `&` or `&mut` reference to the
    /// handed-off entropy pool may exist, and no concurrent or re-entrant access to it may occur.
    #[inline]
    pub unsafe fn consume_entropy_pool<R>(&self, f: impl FnOnce(&EntropyPool) -> R) -> Option<R> {
        // SAFETY: Caller guarantees no other overlapping `&` or `&mut` reference and no concurrent
        // or re-entrant access to `self.entropy_pool` for the duration of this call (including when
        // returning `None`).
        let slot = unsafe { &mut *self.entropy_pool.get() };
        let Optional::Some(pool) = &*slot else {
            return None;
        };
        let result = f(pool);
        *slot = Optional::None;
        Some(result)
    }

    /// Returns the kernel's virtual heap VMAR description, if any.
    ///
    /// # Safety
    ///
    /// The caller must ensure `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
    /// `self.heap_vmar` remains mapped and unmodified for the lifetime of the returned reference.
    #[inline]
    pub unsafe fn heap_vmar(&self) -> Option<&Vmar> {
        // SAFETY: Caller guarantees `self` is valid, no concurrent write to `gPhysHandoff` occurs,
        // and temporary hand-off memory remains mapped and unmodified.
        unsafe { self.heap_vmar.as_ref() }
    }

    /// Returns the permanent VMARs to construct.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.vmars` remains mapped and unmodified
    /// for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn vmars(&self) -> &[Vmar] {
        // SAFETY: Caller guarantees `self` is a valid `Handoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.vmars` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.vmars.as_ref() }
    }

    /// Returns the VMAR comprising all temporary hand-off mappings.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.temporary_vmar` remains mapped and
    /// unmodified for the lifetime of the returned reference.
    #[inline]
    pub unsafe fn temporary_vmar(&self) -> &Vmar {
        // SAFETY: Caller guarantees `self` is a valid `Handoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.temporary_vmar` remains mapped and unmodified for the lifetime of the returned
        // reference.
        unsafe { self.temporary_vmar.as_ref() }.expect("Handoff::temporary_vmar is non-null")
    }

    /// Returns the normalized accounting of RAM and peripheral ranges.
    ///
    /// It consists of ranges that are maximally contiguous and in sorted order, and features
    /// allocations that are of interest to the kernel.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and the temporary hand-off memory backing `self.memory` remains mapped and
    /// unmodified for the lifetime of the returned slice.
    ///
    /// If these preconditions hold, the returned slice is guaranteed to be normalized
    /// (lexicographically sorted on endpoint, mutually disjoint, and maximally contiguous; see
    /// [`memalloc::NormalizedRangeIterator`]).
    #[inline]
    pub unsafe fn memory(&self) -> &[memalloc::Range] {
        // SAFETY: Caller guarantees `self` is a valid `Handoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.memory` remains mapped and unmodified for the lifetime of the returned slice.
        // `memalloc::Range` is `#[repr(C)]` and layout-verified against C++ `memalloc::Range`, and
        // `physboot` (`HandoffMemoryType`) populates every element with an initialized valid Rust
        // `memalloc::Type` discriminant.
        unsafe { self.memory.as_ref() }
    }

    /// Returns special physical memory ranges (not normal RAM known to the PMM) reserved for
    /// kernel use and not available for user-level drivers to map.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `Handoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and the temporary hand-off memory backing `self.mmio_deny` remains mapped and
    /// unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn mmio_deny(&self) -> &[RegionSpan] {
        // SAFETY: Caller guarantees `self` is a valid `Handoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mmio_deny` remains mapped and unmodified for the lifetime of the returned slice.
        // `RegionSpan` is `#[repr(C)]` and layout-verified against `ralloc_region_t`.
        unsafe { self.mmio_deny.as_ref() }
    }

    /// Returns the raw pointer and node count of the handed-off CPU topology slice without
    /// validating node discriminants.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn cpu_topology_raw(&self) -> (*const zbi::TopologyNode, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        unsafe { self.cpu_topology.as_raw_parts() }
    }

    /// Returns the raw pointer and byte length of the handed-off crashlog payload.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn crashlog_raw(&self) -> (*const u8, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        unsafe { self.crashlog.as_raw_parts() }
    }

    /// Returns the handed-off persistent NVRAM region as a mutable `'static` byte slice.
    ///
    /// # Safety
    ///
    /// Must be called at most once during early boot. While the returned slice is live, no other
    /// `&` or `&mut` reference overlapping the NVRAM range may exist, and it must not be accessed
    /// through any pointer not derived from the returned slice.
    #[inline]
    pub unsafe fn nvram(&self) -> &'static mut [u8] {
        // SAFETY: By `Slice`'s invariant, if `len` is nonzero, the pointer is aligned and points
        // to `len` initialized bytes (otherwise `zr::slice_from_raw_parts_mut` ignores it);
        // physboot maps NVRAM as writable RAM for the life of the kernel. Caller guarantees no
        // other overlapping `&` or `&mut` reference or access through another pointer while live.
        unsafe { zr::slice_from_raw_parts_mut(self.nvram.as_mut_ptr(), self.nvram.len()) }
    }

    /// Returns the handed-off EFI memory attributes table bytes.
    ///
    /// # Safety
    ///
    /// The caller must ensure no concurrent write to `gPhysHandoff` occurs and that temporary
    /// hand-off memory backing `self.efi_memory_attributes` remains mapped and unmodified for the
    /// lifetime of the returned slice.
    #[inline]
    pub unsafe fn efi_memory_attributes(&self) -> &[u8] {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` and that temporary
        // hand-off memory backing `self.efi_memory_attributes` remains mapped and unmodified.
        unsafe { self.efi_memory_attributes.as_ref() }
    }

    /// Returns the permanent slice of mapped peripheral MMIO ranges.
    #[inline]
    pub fn periph_ranges(&self) -> &'static [MappedMmioRange] {
        // SAFETY: `periph_ranges` points to permanent immutable hand-off memory initialized by
        // physboot before kernel entry.
        unsafe { self.periph_ranges.as_ref() }
    }
}
