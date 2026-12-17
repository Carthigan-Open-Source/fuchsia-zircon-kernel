// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust definitions of the physboot hand-off structures.
//!
//! These are spelled out by hand and must be kept in sync with the C++ definitions under
//! `include/phys/handoff/`. The layout of each is statically asserted to be that of the
//! bindgen-generated definition of its C++ counterpart (see `check_cpp_layout!`).

#![no_std]

#[macro_use]
mod layout;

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
pub use boot_constants::*;
pub use ptr::*;
pub use zircon_abi_spec::*;

use core::cell::UnsafeCell;
use core::ffi::CStr;

use bitflags::bitflags;
use entropy_pool::EntropyPool;
use handoff_bindings as bindings;
use kprint::kprintln;
use libarch::EarlyTicks;
use region_alloc::RegionSpan;
use stdbind::Optional;
use zr::static_assert;

unsafe extern "C" {
    // Matches `gPhysHandoff` defined in `zircon/kernel/top/handoff.rs`.
    #[link_name = "gPhysHandoff"]
    static mut PHYS_HANDOFF: *mut Handoff;
}

/// Rust counterpart of `PhysBootTimes::Index` in `<phys/handoff/handoff.h>`.
///
/// These are various time points sampled during physboot's work. `top/handoff.rs` has a kcounter
/// corresponding to each of these. When a new time point is added here, a new kcounter must be
/// added there to make that sample visible anywhere.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootTimesIndex {
    /// ZBI entry from boot loader.
    ZbiEntry,
    /// Earliest/arch-specific phys setup (e.g. paging).
    PhysSetup,
    /// Begin decompression.
    DecompressStart,
    /// `STORAGE_KERNEL` decompressed.
    DecompressEnd,
    /// ZBI items have been ingested.
    ZbiDone,
    /// The number of time points; not one itself.
    Count,
}

check_cpp_layout!(enum BootTimesIndex as bindings::PhysBootTimes_Index {
    ZbiEntry,
    PhysSetup,
    DecompressStart,
    DecompressEnd,
    ZbiDone,
    Count,
});

/// Rust counterpart of `PhysBootTimes` in `<phys/handoff/handoff.h>`.
///
/// This holds [`EarlyTicks`] timestamps collected by physboot before the kernel proper is
/// cognizant. Once the platform timer hardware is set up for real,
/// `platform_convert_early_ticks` translates these values into `zx_instant_mono_ticks_t` values
/// that can be published as kcounters and then converted to actual time units in userland via
/// `zx_ticks_per_second()`.
#[repr(C)]
pub struct BootTimes {
    timestamps: [EarlyTicks; BootTimesIndex::Count as usize],
}

check_cpp_layout!(struct BootTimes as bindings::PhysBootTimes {
    timestamps => timestamps_,
});

impl BootTimes {
    /// Returns the early boot timestamp sampled at `i`.
    pub const fn get(&self, i: BootTimesIndex) -> EarlyTicks {
        self.timestamps[i as usize]
    }
}

/// Rust counterpart of `PhysVmObject::Name` in `<phys/handoff/handoff.h>`: a NUL-terminated name
/// of at most `ZX_MAX_NAME_LEN` bytes.
pub type VmObjectName = [u8; 32];

/// Rust counterpart of `PhysVmObject` in `<phys/handoff/handoff.h>`: the base of the VM object
/// descriptions.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VmObject {
    pub name: VmObjectName,
}

check_cpp_layout!(struct VmObject as bindings::PhysVmObject {
    name,
});

impl VmObject {
    /// Returns the NUL-terminated name of this hand-off VM object.
    #[inline]
    pub fn name(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.name).expect("VmObject::name is NUL-terminated")
    }

    /// Returns the raw name bytes up to the first NUL byte (or all bytes if none).
    #[inline]
    fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
}

/// Rust counterpart of `PhysVmo` in `<phys/handoff/handoff.h>`: a VMO to publish as is.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vmo {
    /// The C++ `PhysVmObject` base.
    pub vm_object: VmObject,

    /// The physical address of the memory.
    pub addr: usize,
    pub stream_size: usize,
}

check_cpp_layout!(struct Vmo as bindings::PhysVmo {
    vm_object => _base,
    addr,
    stream_size,
});

static_assert!(Vmo::MAX_EXTRA_HANDOFF_PHYS_VMOS == bindings::PhysVmo_kMaxExtraHandoffPhysVmos);

impl Vmo {
    /// Maximum number of extra VMOs expected in the hand-off beyond the
    /// explicitly enumerated ones.
    pub const MAX_EXTRA_HANDOFF_PHYS_VMOS: usize = 3;

    /// Returns the page-aligned size of the VMO's physical memory range.
    pub const fn size_bytes<const PAGE_SIZE: usize>(&self) -> usize {
        (self.stream_size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
    }

    /// Returns the VMO name up to the first NUL byte, or `""` if it is not UTF-8.
    pub fn name(&self) -> &str {
        self.vm_object.name().to_str().unwrap_or("")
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
            self.vm_object.name_bytes(),
        );
    }
}

/// Rust counterpart of `PhysMapping::Type` in `<phys/handoff/handoff.h>`: the type of memory
/// being mapped.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingType {
    Normal,
    Mmio,
}

check_cpp_layout!(enum MappingType as bindings::PhysMapping_Type {
    Normal,
    Mmio,
});

bitflags! {
    /// Rust counterpart of `PhysMapping::Permissions` in `<phys/handoff/handoff.h>`.
    #[repr(transparent)]
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct MappingPermissions: u8 {
        const READABLE = 1 << 0;
        const WRITABLE = 1 << 1;
        const EXECUTABLE = 1 << 2;
    }
}

check_cpp_layout!(type MappingPermissions as bindings::PhysMapping_Permissions);

static_assert!(MappingPermissions::READABLE.bits() == bindings::PhysMapping_Permissions_kReadable);
static_assert!(MappingPermissions::WRITABLE.bits() == bindings::PhysMapping_Permissions_kWritable);
static_assert!(
    MappingPermissions::EXECUTABLE.bits() == bindings::PhysMapping_Permissions_kExecutable
);

impl MappingPermissions {
    #[inline]
    pub const fn readable(self) -> bool {
        self.contains(Self::READABLE)
    }

    #[inline]
    pub const fn writable(self) -> bool {
        self.contains(Self::WRITABLE)
    }

    #[inline]
    pub const fn executable(self) -> bool {
        self.contains(Self::EXECUTABLE)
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

/// Rust counterpart of `PhysMapping` in `<phys/handoff/handoff.h>`.
///
/// Describes a virtual mapping present at the time of hand-off, the virtual address range of
/// which should be reserved during VM initialization.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Mapping {
    /// The C++ `PhysVmObject` base.
    pub vm_object: VmObject,

    pub ty: MappingType,
    pub vaddr: usize,
    pub size: usize,
    pub paddr: usize,
    pub perms: MappingPermissions,

    // TODO(https://fxbug.dev/379891035): Revisit handing this information off once there is
    // first-class kASan support in physboot.
    pub kasan_shadow: bool,
}

check_cpp_layout!(struct Mapping as bindings::PhysMapping {
    vm_object => _base,
    ty => type_,
    vaddr,
    size,
    paddr,
    perms,
    kasan_shadow,
});

impl Mapping {
    /// Returns the NUL-terminated name of this mapping.
    #[inline]
    pub fn name(&self) -> &CStr {
        self.vm_object.name()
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
            self.vm_object.name_bytes(),
            self.vaddr,
            self.vaddr.wrapping_add(self.size),
        );
    }
}

/// Rust counterpart of `PhysVmar` in `<phys/handoff/handoff.h>`.
///
/// The virtual address range intended to be occupied only by an associated, logical grouping of
/// mappings, to be realized as a proper VMAR during VM initialization.
#[repr(C)]
pub struct Vmar {
    /// The C++ `PhysVmObject` base.
    pub vm_object: VmObject,

    pub base: usize,
    pub size: usize,
    pub mappings: TemporarySlice<Mapping>,
}

check_cpp_layout!(struct Vmar as bindings::PhysVmar {
    vm_object => _base,
    base,
    size,
    mappings,
});

impl Vmar {
    /// Returns the NUL-terminated name of this VMAR.
    #[inline]
    pub fn name(&self) -> &CStr {
        self.vm_object.name()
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
            self.vm_object.name_bytes(),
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
        let mut perms = MappingPermissions::empty();
        // SAFETY: Caller guarantees `self` is a valid `Vmar` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mappings` remains mapped and unmodified for the duration of this call.
        for mapping in unsafe { self.mappings() } {
            perms |= mapping.perms;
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

/// Rust counterpart of `PhysElfImage::Info` in `<phys/handoff/handoff.h>`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ElfImageInfo {
    /// Add to the VMAR base address.
    pub relative_entry_point: usize,
    pub stack_size: Optional<usize>,
}

check_cpp_layout!(struct ElfImageInfo as bindings::PhysElfImage_Info {
    relative_entry_point,
    stack_size,
});

/// Rust counterpart of `PhysElfImage` in `<phys/handoff/handoff.h>`.
///
/// This combines a [`Vmo`] containing an ELF image with information on how to perform ELF
/// loading for it. The [`Vmar`] is repurposed to describe a VMAR that should be created at an
/// arbitrary address (its `base` is always 0). The mappings within use `vaddr` relative to that
/// base, and each [`Mapping::paddr`] is in fact an offset into the VMO rather than a physical
/// address.
#[repr(C)]
pub struct ElfImage {
    pub vmo: Vmo,
    pub vmar: Vmar,
    pub info: ElfImageInfo,
}

check_cpp_layout!(struct ElfImage as bindings::PhysElfImage {
    vmo,
    vmar,
    info,
});

static_assert!(ElfImage::ZERO_FILL == bindings::PhysElfImage_kZeroFill);

impl ElfImage {
    /// Sentinel value in `vmar.mappings[n].paddr` indicating zero-fill pages
    /// rather than pages backed by `Vmo`.
    pub const ZERO_FILL: usize = usize::MAX;
}

/// Opaque stand-in for the C++ `uart::all::Driver` of `<lib/uart/all.h>`, which has no Rust
/// definition.
#[repr(transparent)]
pub struct UartDriver(zr::Opaque<bindings::uart_all_Driver>);

check_cpp_layout!(type UartDriver as bindings::uart_all_Driver);

/// Rust counterpart of `PhysHandoff` in `<phys/handoff/handoff.h>`.
///
/// This holds (or points to) everything that is handed off from physboot to the kernel proper at
/// boot time for active initialization use. This is best used for things that are only used
/// temporarily to initialize other subsystems in the kernel proper. For things where the kernel
/// proper would be just copying from a `Handoff` member directly into a global variable that
/// never changes after boot, it's better to use [`BootConstants`].
#[repr(C)]
pub struct Handoff {
    /// See [`Handoff::MAGIC`].
    pub magic: u64,

    pub times: BootTimes,

    /// `DT_INIT_ARRAY` functions to be called. This points inside the kernel's load image at its
    /// virtual address, not into allocated hand-off memory.
    ///
    /// The C++ element type is `elfldltl::Elf<>::Addr`: the (relocated, non-null) address of each
    /// function.
    pub init_array: KernelImageSlice<unsafe extern "C" fn()>,

    /// Permanent VMARs to construct along with mapped regions within. The VMARs will be sorted by
    /// base address, and the mappings within each VMAR will similarly be sorted by virtual
    /// address.
    pub vmars: TemporarySlice<Vmar>,

    /// A VMAR comprising all temporary hand-off mappings, including that of the `Handoff` itself.
    pub temporary_vmar: TemporaryPtr<Vmar>,

    /// The base virtual address of the physmap.
    pub physmap_base: usize,

    /// The size of the physmap, calculated as just large enough to cover all physical RAM.
    pub physmap_size: usize,

    /// The data ZBI.
    pub zbi: Vmo,

    /// The vDSO.
    pub vdso: ElfImage,

    /// Userboot.
    pub userboot: ElfImage,

    /// Additional VMOs to be published to userland as-is and not otherwise used by the kernel
    /// proper.
    pub extra_vmos: TemporarySlice<Vmo>,

    /// Entropy gleaned from ZBI Items such as `ZBI_TYPE_SECURE_ENTROPY` and/or command line.
    ///
    /// Kept private behind [`Handoff::consume_entropy_pool`], which borrows and shreds the pool in
    /// place.
    entropy_pool: UnsafeCell<Optional<EntropyPool>>,

    /// Architecture-specific content.
    pub arch_handoff: ArchHandoff,

    /// A normalized accounting of RAM (and peripheral ranges). It consists of ranges that are
    /// maximally contiguous and in sorted order, and features allocations that are of interest to
    /// the kernel.
    pub memory: TemporarySlice<memalloc::Range>,

    /// `ZBI_TYPE_CPU_TOPOLOGY` payload (or translated legacy equivalents).
    pub cpu_topology: TemporarySlice<zbi::TopologyNode>,

    /// `ZBI_TYPE_CRASHLOG` payload.
    pub crashlog: TemporaryStr,

    /// The mapped region described by a `ZBI_TYPE_NVRAM` payload, if not empty: a physical memory
    /// region that will persist across warm boots.
    pub nvram: PhysicalSlice<u8>,

    /// `ZBI_TYPE_PLATFORM_ID` payload.
    pub platform_id: Optional<zbi::PlatformId>,

    /// `ZBI_TYPE_ACPI_RSDP` payload: the physical address of the ACPI RSDP (Root System Descriptor
    /// Pointer).
    pub acpi_rsdp: Optional<u64>,

    /// `ZBI_TYPE_SMBIOS` payload: the physical address of the SMBIOS tables.
    pub smbios_phys: Optional<u64>,

    /// `ZBI_TYPE_EFI_MEMORY_ATTRIBUTES_TABLE` payload: the EFI memory attributes table.
    pub efi_memory_attributes: TemporarySlice<u8>,

    /// `ZBI_TYPE_EFI_SYSTEM_TABLE` payload: the physical address of the EFI system table.
    pub efi_system_table: Optional<u64>,

    /// Initialized UART to be used by the kernel, if any.
    pub uart: UartDriver,

    /// The UART's mapped MMIO range, if present and MMIO-based.
    pub uart_mmio: MappedMmioRange,

    /// Special physical memory ranges (not normal RAM known to the PMM) to be reserved for kernel
    /// use, not available for user-level drivers to map.
    pub mmio_deny: TemporarySlice<RegionSpan>,

    /// Mapped peripheral ranges.
    pub periph_ranges: PermanentSlice<MappedMmioRange>,

    /// The kernel's virtual heap, if any. Otherwise, the heap is managed directly out of the
    /// physmap.
    pub heap_vmar: TemporaryPtr<Vmar>,
}

check_cpp_layout!(struct Handoff as bindings::PhysHandoff {
    magic,
    times,
    init_array,
    vmars,
    temporary_vmar,
    physmap_base,
    physmap_size,
    zbi,
    vdso,
    userboot,
    extra_vmos,
    entropy_pool,
    arch_handoff,
    memory,
    cpu_topology,
    crashlog,
    nvram,
    platform_id,
    acpi_rsdp,
    smbios_phys,
    efi_memory_attributes,
    efi_system_table,
    uart,
    uart_mmio,
    mmio_deny,
    periph_ranges,
    heap_vmar,
});

static_assert!(Handoff::MAGIC == bindings::PhysHandoff_kMagic);

impl Handoff {
    /// The expected value of `magic`.
    pub const MAGIC: u64 = 0xfeed_face_b002_da2a;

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
        // SAFETY: `self.init_array` is a kernel-image slice of non-null relocated `DT_INIT_ARRAY`
        // constructor function pointers residing in immutable kernel RELRO/RODATA.
        let init_fns = unsafe { self.init_array.as_ref() };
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
