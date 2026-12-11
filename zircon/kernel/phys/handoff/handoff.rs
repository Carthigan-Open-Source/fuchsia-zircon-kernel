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

pub use libarch::EarlyTicks;
pub use stdbind::Optional;
pub use sys::*;

use core::ffi::{CStr, c_char};
use core::fmt;
use core::marker::PhantomData;
use core::ptr::null_mut;
use fbl::NameArray;
use kprint::kprintln;
use region_alloc::RegionSpan;

/// Rust counterpart of `PhysHandoffPtr<T, Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// Safety invariant: `ptr` is either null or a properly aligned pointer valid for lifetime `L`.
#[repr(C)]
pub struct PhysHandoffPtr<T, L> {
    ptr: *mut T,
    _lifetime: PhantomData<L>,
}

impl<T, L> Copy for PhysHandoffPtr<T, L> {}

impl<T, L> Clone for PhysHandoffPtr<T, L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, L> fmt::Debug for PhysHandoffPtr<T, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PhysHandoffPtr").field(&self.ptr).finish()
    }
}

impl<T, L> PhysHandoffPtr<T, L> {
    /// Constructs a null handoff pointer.
    #[inline]
    pub const fn null() -> Self {
        Self { ptr: null_mut(), _lifetime: PhantomData }
    }

    /// Returns the raw pointer as `*const T` without dereferencing it.
    #[inline]
    const fn as_raw(&self) -> *const T {
        self.ptr.cast_const()
    }

    /// Returns the raw pointer as `*mut T` without dereferencing it.
    #[inline]
    const fn as_raw_mut(&self) -> *mut T {
        self.ptr
    }
}

impl<T> PhysHandoffPtr<T, PhysHandoffTemporaryLifetime> {
    /// Returns the underlying pointer after asserting that temporary handoff memory has not ended.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn as_ptr(&self) -> *const T {
        assert!(
            // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
            !unsafe { PhysHandoff::as_ptr() }.is_null(),
            "Pointer no longer valid; phys hand-off has already ended!"
        );
        self.ptr.cast_const()
    }

    /// Borrows the pointee if non-null.
    ///
    /// # Safety
    ///
    /// The caller must ensure no concurrent write to `gPhysHandoff` occurs, and that if non-null,
    /// `self` was initialized by physboot to point to a properly aligned, initialized `T` in
    /// temporary hand-off memory that remains mapped and unmodified for the returned lifetime.
    #[inline]
    pub unsafe fn as_ref(&self) -> Option<&T> {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        let ptr = unsafe { self.as_ptr() };
        // SAFETY: Caller guarantees that if `ptr` is non-null it is properly aligned and points to
        // an initialized `T` that remains mapped and unmodified for the returned lifetime.
        unsafe { ptr.as_ref() }
    }
}

impl<T> PhysHandoffPtr<T, PhysHandoffPermanentLifetime> {
    /// Returns the underlying permanent handoff pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.cast_const()
    }
}

impl<T> PhysHandoffPtr<T, PhysHandoffKernelImageLifetime> {
    /// Constructs a kernel-image handoff pointer from a pointer into the kernel's own load image.
    ///
    /// # Safety
    ///
    /// The caller must ensure `ptr` is non-null, properly aligned for `T`, and points inside the
    /// kernel's own load image (RODATA, RELRO, text, or BSS) that physboot relocates before
    /// kernel entry.
    #[inline]
    pub const unsafe fn new_kernel_image(ptr: *const T) -> Self {
        Self { ptr: ptr.cast_mut(), _lifetime: PhantomData }
    }

    /// Returns the underlying kernel-image pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.cast_const()
    }
}

/// Rust counterpart of `PhysHandoffSpan<T, Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// Safety invariant: instances are constructed only by physboot/FFI with `(ptr, size)` pairs
/// valid for lifetime `L` (or empty with `size == 0`).
#[repr(C)]
pub struct PhysHandoffSpan<T, L> {
    ptr: PhysHandoffPtr<T, L>,
    size: usize,
}

impl<T, L> Copy for PhysHandoffSpan<T, L> {}

impl<T, L> Clone for PhysHandoffSpan<T, L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, L> fmt::Debug for PhysHandoffSpan<T, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhysHandoffSpan").field("ptr", &self.ptr).field("size", &self.size).finish()
    }
}

impl<T, L> PhysHandoffSpan<T, L> {
    /// Returns the number of elements in the span.
    #[inline]
    pub const fn len(&self) -> usize {
        self.size
    }

    /// Returns whether the span has zero elements.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Returns the raw base pointer without checking handoff lifetime.
    #[inline]
    const fn as_raw_ptr(&self) -> *const T {
        self.ptr.as_raw()
    }
}

impl<T> PhysHandoffSpan<T, PhysHandoffTemporaryLifetime> {
    /// Returns the raw pointer and element count after verifying handoff is still active.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn as_raw_parts(&self) -> (*const T, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        (unsafe { self.ptr.as_ptr() }, self.size)
    }

    /// Borrows the temporary handoff span as a slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure no concurrent write to `gPhysHandoff` occurs, and that if non-empty,
    /// `self` was initialized by physboot with `self.len()` contiguous, properly aligned, valid
    /// `T` elements in temporary hand-off memory that remains mapped and unmodified for the
    /// lifetime of the returned slice.
    #[inline]
    pub unsafe fn as_slice(&self) -> &[T] {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        let (ptr, len) = unsafe { self.as_raw_parts() };
        // SAFETY: Caller guarantees `ptr` points to `len` contiguous, aligned, initialized `T`
        // elements that remain mapped and unmodified for the returned lifetime;
        // `zr::slice_from_raw_parts` handles empty null spans.
        unsafe { zr::slice_from_raw_parts(ptr, len) }
    }
}

impl<T> PhysHandoffSpan<T, PhysHandoffPermanentLifetime> {
    /// Returns the underlying permanent handoff pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Borrows the permanent handoff span as a `'static` slice.
    ///
    /// # Safety
    ///
    /// The span must have been initialized by physboot with `self.len()` valid `T` elements in
    /// permanent hand-off memory that is never mutated afterward.
    #[inline]
    pub unsafe fn as_slice(&self) -> &'static [T] {
        // SAFETY: Caller guarantees physboot populated `self.size` valid `T` elements in permanent
        // hand-off memory; `zr::slice_from_raw_parts` handles empty null spans.
        unsafe { zr::slice_from_raw_parts(self.ptr.as_ptr(), self.size) }
    }
}

impl<T> PhysHandoffSpan<T, PhysHandoffKernelImageLifetime> {
    /// Returns the underlying kernel-image pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Borrows the kernel-image span as a `'static` slice.
    ///
    /// # Safety
    ///
    /// The span must have been initialized by physboot with `self.len()` valid `T` elements inside
    /// immutable kernel RODATA/RELRO.
    #[inline]
    pub unsafe fn as_slice(&self) -> &'static [T] {
        // SAFETY: Caller guarantees physboot populated `self.size` valid `T` elements in immutable
        // kernel image memory; `zr::slice_from_raw_parts` handles empty null spans.
        unsafe { zr::slice_from_raw_parts(self.ptr.as_ptr(), self.size) }
    }
}

impl<T> PhysHandoffSpan<T, PhysHandoffPhysicalLifetime> {
    /// Borrows the physical span as a mutable `'static` slice.
    ///
    /// # Safety
    ///
    /// The caller must guarantee exclusive access to the physical range for `'static` (called at
    /// most once, with no aliasing references), that the range backs normal mapped writable RAM
    /// (not device MMIO), and that every element is properly aligned, initialized, and valid for
    /// `T`.
    #[inline]
    pub unsafe fn as_mut_slice(&self) -> &'static mut [T] {
        // SAFETY: Caller guarantees exclusive `'static` access to `self.size` contiguous, aligned,
        // initialized `T` elements in mapped writable RAM; `zr::slice_from_raw_parts_mut` handles
        // empty null spans.
        unsafe { zr::slice_from_raw_parts_mut(self.ptr.as_raw_mut(), self.size) }
    }
}

/// Rust counterpart of `PhysHandoffString<Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// Safety invariant: instances are constructed only by physboot/FFI with byte spans valid for
/// lifetime `L`.
#[repr(C)]
pub struct PhysHandoffString<L> {
    span: PhysHandoffSpan<c_char, L>,
}

impl<L> Copy for PhysHandoffString<L> {}

impl<L> Clone for PhysHandoffString<L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<L> fmt::Debug for PhysHandoffString<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PhysHandoffString").field(&self.span).finish()
    }
}

impl PhysHandoffString<PhysHandoffPermanentLifetime> {
    /// Returns the permanent handoff string bytes as a `'static` slice.
    ///
    /// # Safety
    ///
    /// The string must have been populated by physboot in permanent immutable hand-off memory.
    #[inline]
    pub unsafe fn as_bytes(&self) -> &'static [u8] {
        // SAFETY: `c_char` and `u8` have identical size and alignment (1), and caller guarantees
        // physboot populated `self.span.len()` initialized bytes in permanent hand-off memory.
        unsafe { zr::slice_from_raw_parts(self.span.as_ptr().cast::<u8>(), self.span.len()) }
    }
}

impl PhysHandoffString<PhysHandoffTemporaryLifetime> {
    /// Returns the raw byte pointer and length after verifying handoff is still active.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn as_raw_parts(&self) -> (*const u8, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        let (ptr, len) = unsafe { self.span.as_raw_parts() };
        (ptr.cast::<u8>(), len)
    }
}

unsafe extern "C" {
    // Matches the `kBootConstants` label defined in `.rodata.kBootConstants`
    // in `zircon/kernel/top/handoff.rs`.
    #[link_name = "kBootConstants"]
    static BOOT_CONSTANTS: BootConstants;

    // Matches `gPhysHandoff` defined in `zircon/kernel/top/handoff.rs`.
    #[link_name = "gPhysHandoff"]
    static mut PHYS_HANDOFF: *mut PhysHandoff;
}

impl BootConstants {
    /// Returns a shared reference to the global `BootConstants` populated by physboot.
    #[inline]
    pub fn get() -> &'static Self {
        // SAFETY: `BOOT_CONSTANTS` is populated in `.rodata` by physboot before kernel entry
        // and is never mutated afterward.
        unsafe { &BOOT_CONSTANTS }
    }

    /// Returns `kernel_version_ident`: the human-readable prefix of the debug ident.
    #[inline]
    pub fn kernel_version_ident(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `kernel_version_ident` points to permanent immutable hand-off memory.
        unsafe { self.kernel_version_ident.as_bytes() }
    }

    /// Returns `kernel_debug_ident`: the version ident followed by symbolizer markup context.
    #[inline]
    pub fn kernel_debug_ident(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `kernel_debug_ident` points to permanent immutable hand-off memory.
        unsafe { self.kernel_debug_ident.as_bytes() }
    }

    /// Returns `system_version_string`: the version string for `zx_system_get_version_string()`.
    #[inline]
    pub fn system_version_string(&'static self) -> &'static [u8] {
        // SAFETY: `BootConstants` lives in immutable `.rodata` populated by physboot before kernel
        // entry, and `system_version_string` points to permanent immutable hand-off memory.
        unsafe { self.system_version_string.as_bytes() }
    }

    /// Returns `elf_build_id`: the kernel's ELF build ID bytes in kernel RODATA.
    #[inline]
    pub fn elf_build_id(&'static self) -> &'static [u8] {
        // SAFETY: `elf_build_id` points directly into the ELF build ID note in immutable kernel
        // RODATA.
        unsafe { self.elf_build_id.as_slice() }
    }
}

impl MappedMmioRange {
    /// Returns the base physical address of this mapped MMIO range.
    #[inline]
    pub const fn paddr(&self) -> u64 {
        self.paddr_
    }

    /// Returns the base virtual address of this mapped MMIO range, exposing its pointer
    /// provenance for downstream MMIO address translation.
    #[inline]
    pub fn vaddr(&self) -> usize {
        self.span_.as_raw_ptr().expose_provenance()
    }

    /// Returns the size in bytes of this mapped MMIO range.
    #[inline]
    pub const fn size_bytes(&self) -> usize {
        self.span_.len()
    }
}

impl PhysBootTimes {
    /// Returns the early boot timestamp sampled at `i`.
    pub const fn get(&self, i: PhysBootTimes_Index) -> EarlyTicks {
        self.timestamps_[i as usize]
    }
}

impl PhysVmObject {
    /// Returns the NUL-terminated name of this hand-off VM object.
    #[inline]
    pub fn name(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.name).expect("PhysVmObject::name is NUL-terminated")
    }

    /// Returns the name of this hand-off VM object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self.name` has `0` in its last byte and in every byte
    /// after its first NUL (e.g., as initialized by `physboot`), and that `self.name` is not
    /// modified for the returned borrow's lifetime.
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<PhysVmObject_Name>() }> {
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

impl PhysVmo {
    /// Maximum number of extra VMOs expected in the hand-off beyond the
    /// explicitly enumerated ones.
    pub const MAX_EXTRA_HANDOFF_PHYS_VMOS: usize = PhysVmo_kMaxExtraHandoffPhysVmos;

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
    /// `self._base` must satisfy [`PhysVmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<PhysVmObject_Name>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `PhysVmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs this VMO's physical range and name with `prefix`.
    pub fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<PhysVmObject_Name>() - 3 == 29);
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

impl PhysElfImage {
    /// Sentinel value in `vmar.mappings[n].paddr` indicating zero-fill pages
    /// rather than pages backed by `PhysVmo`.
    pub const ZERO_FILL: usize = PhysElfImage_kZeroFill;
}

impl PhysMapping {
    /// Returns the name of this mapping.
    ///
    /// # Safety
    ///
    /// `self._base` must satisfy [`PhysVmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<PhysVmObject_Name>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `PhysVmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs this mapping's physical range, permissions, name, and virtual range with `prefix`.
    pub fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<PhysVmObject_Name>() - 3 == 29);
        }
        // Aligns columns with `PhysVmo::log` and `PhysVmar::log` (40-char physical range,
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

impl PhysMapping_Permissions {
    #[inline]
    pub const fn readable(self) -> bool {
        (self.perms_ & PhysMapping_Permissions_kReadable) != 0
    }

    #[inline]
    pub const fn writable(self) -> bool {
        (self.perms_ & PhysMapping_Permissions_kWritable) != 0
    }

    #[inline]
    pub const fn executable(self) -> bool {
        (self.perms_ & PhysMapping_Permissions_kExecutable) != 0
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

impl PhysVmar {
    /// Returns the name of this VMAR.
    ///
    /// # Safety
    ///
    /// `self._base` must satisfy [`PhysVmObject::name_array`] (for example, initialized by
    /// `physboot` and not concurrently modified).
    #[inline]
    pub unsafe fn name_array(&self) -> &NameArray<{ size_of::<PhysVmObject_Name>() }> {
        // SAFETY: The caller guarantees `self._base` satisfies `PhysVmObject::name_array`.
        unsafe { self._base.name_array() }
    }

    /// Logs the VMAR and its mappings.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysVmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the duration of this call.
    #[inline]
    pub unsafe fn log(&self, prefix: &CStr) {
        const {
            assert!(size_of::<PhysVmObject_Name>() - 3 == 29);
        }
        // Aligns columns with `PhysVmo::log` and `PhysMapping::log` (empty 40-char physical
        // range column, 4-char "VMAR" tag, 29-char name, virtual range).
        kprintln!(
            "{:s}: | {:>40s} | VMAR | {:<29s}| [0x{:016x}, 0x{:016x})",
            prefix,
            "",
            self._base.name_bytes(),
            self.base,
            self.base.wrapping_add(self.size),
        );
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` initialized by `physboot`, no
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
    /// The caller must ensure that `self` is a valid `PhysVmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the duration of this call.
    #[inline]
    pub unsafe fn permissions(&self) -> PhysMapping_Permissions {
        let mut perms = PhysMapping_Permissions { perms_: 0 };
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` initialized by `physboot`, no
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
    /// The caller must ensure that `self` is a valid `PhysVmar` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.mappings` remains mapped and unmodified
    /// for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn mappings(&self) -> &[PhysMapping] {
        // SAFETY: Caller guarantees `self` is a valid `PhysVmar` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mappings` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.mappings.as_slice() }
    }
}

/// Compile-time check that `span`'s element type (`elfldltl::Elf<>::Addr`) matches
/// `unsafe extern "C" fn()` in size and alignment.
fn assert_init_array_elem<T, L>(_: &PhysHandoffSpan<T, L>) {
    const {
        assert!(size_of::<T>() == size_of::<unsafe extern "C" fn()>());
        assert!(align_of::<T>() == align_of::<unsafe extern "C" fn()>());
    }
}

impl PhysHandoff {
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

    /// Returns a shared reference to the global `PhysHandoff` structure.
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
        unsafe { Self::as_ptr().as_ref() }.expect("PhysHandoff::get() called with null pointer")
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
        // SAFETY: `self.init_array` is a kernel-image span of `len` non-null relocated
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

    /// Returns the temporary handoff slice of extra `PhysVmo`s.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.extra_vmos` remains mapped and
    /// unmodified for the lifetime of the returned slice (in particular, the slice must not be
    /// used after `end_handoff()`).
    #[inline]
    pub unsafe fn extra_vmos(&self) -> &[PhysVmo] {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.extra_vmos` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.extra_vmos.as_slice() }
    }

    /// Returns the kernel's virtual heap VMAR description, if any.
    ///
    /// # Safety
    ///
    /// The caller must ensure `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
    /// `self.heap_vmar` remains mapped and unmodified for the lifetime of the returned reference.
    #[inline]
    pub unsafe fn heap_vmar(&self) -> Option<&PhysVmar> {
        // SAFETY: Caller guarantees `self` is valid, no concurrent write to `gPhysHandoff` occurs,
        // and temporary hand-off memory remains mapped and unmodified.
        unsafe { self.heap_vmar.as_ref() }
    }

    /// Returns the permanent VMARs to construct.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.vmars` remains mapped and unmodified
    /// for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn vmars(&self) -> &[PhysVmar] {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.vmars` remains mapped and unmodified for the lifetime of the returned slice.
        unsafe { self.vmars.as_slice() }
    }

    /// Returns the VMAR comprising all temporary hand-off mappings.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and temporary hand-off memory backing `self.temporary_vmar` remains mapped and
    /// unmodified for the lifetime of the returned reference.
    #[inline]
    pub unsafe fn temporary_vmar(&self) -> &PhysVmar {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.temporary_vmar` remains mapped and unmodified for the lifetime of the returned
        // reference.
        unsafe { self.temporary_vmar.as_ref() }.expect("PhysHandoff::temporary_vmar is non-null")
    }

    /// Returns the normalized accounting of RAM and peripheral ranges.
    ///
    /// It consists of ranges that are maximally contiguous and in sorted order, and features
    /// allocations that are of interest to the kernel.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and the temporary hand-off memory backing `self.memory` remains mapped and
    /// unmodified for the lifetime of the returned slice.
    ///
    /// If these preconditions hold, the returned slice is guaranteed to be normalized
    /// (lexicographically sorted on endpoint, mutually disjoint, and maximally contiguous; see
    /// [`memalloc::NormalizedRangeIterator`]).
    #[inline]
    pub unsafe fn memory(&self) -> &[memalloc::Range] {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.memory` remains mapped and unmodified for the lifetime of the returned slice.
        // `memalloc::Range` is `#[repr(C)]` and layout-verified against C++ `memalloc::Range`, and
        // `physboot` (`HandoffMemoryType`) populates every element with an initialized valid Rust
        // `memalloc::Type` discriminant.
        unsafe { self.memory.as_slice() }
    }

    /// Returns special physical memory ranges (not normal RAM known to the PMM) reserved for
    /// kernel use and not available for user-level drivers to map.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `PhysHandoff` initialized by `physboot`, no
    /// concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or `end_handoff`)
    /// occurs, and the temporary hand-off memory backing `self.mmio_deny` remains mapped and
    /// unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn mmio_deny(&self) -> &[RegionSpan] {
        // SAFETY: Caller guarantees `self` is a valid `PhysHandoff` initialized by `physboot`, no
        // concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.mmio_deny` remains mapped and unmodified for the lifetime of the returned slice.
        // `RegionSpan` is `#[repr(C)]` and layout-verified against `ralloc_region_t`.
        unsafe { self.mmio_deny.as_slice() }
    }

    /// Returns the raw pointer and node count of the handed-off CPU topology span without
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
    /// Must be called at most once during early boot so no aliasing references to the NVRAM range
    /// are created.
    #[inline]
    pub unsafe fn nvram(&self) -> &'static mut [u8] {
        // SAFETY: Physboot maps NVRAM as a permanent writable RAM range for the life of the
        // kernel, and caller guarantees exclusive access.
        unsafe { self.nvram.as_mut_slice() }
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
        unsafe { self.efi_memory_attributes.as_slice() }
    }

    /// Returns the permanent slice of mapped peripheral MMIO ranges.
    #[inline]
    pub fn periph_ranges(&self) -> &'static [MappedMmioRange] {
        // SAFETY: `periph_ranges` points to permanent immutable hand-off memory initialized by
        // physboot before kernel entry.
        unsafe { self.periph_ranges.as_slice() }
    }
}

/// The ARM GIC driver configuration handed off from physboot, if any.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy, Debug)]
pub enum ArmGicDriver<'a> {
    /// GICv2 driver configuration (`ZBI_KERNEL_DRIVER_ARM_GIC_V2`).
    V2(&'a zbi::DcfgArmGicV2Driver),
    /// GICv3 driver configuration (`ZBI_KERNEL_DRIVER_ARM_GIC_V3`).
    V3(&'a zbi::DcfgArmGicV3Driver),
}

#[cfg(target_arch = "aarch64")]
impl ArchPhysHandoff {
    /// Returns the handed-off ARM GIC driver configuration, if any.
    #[inline]
    pub fn gic_driver(&self) -> Option<ArmGicDriver<'_>> {
        match (&self.gic_v3_driver, &self.gic_v2_driver) {
            (Optional::Some(v3), v2) => {
                debug_assert!(matches!(v2, Optional::None));
                Some(ArmGicDriver::V3(v3))
            }
            (Optional::None, Optional::Some(v2)) => Some(ArmGicDriver::V2(v2)),
            (Optional::None, Optional::None) => None,
        }
    }

    /// Returns the handed-off PSCI CPU suspend state configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.psci_cpu_suspend_driver`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn psci_cpu_suspend_driver(&self) -> &[zbi::DcfgArmPsciCpuSuspendState] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.psci_cpu_suspend_driver` remains mapped and unmodified for the lifetime of the
        // returned slice.
        unsafe { self.psci_cpu_suspend_driver.as_slice() }
    }

    /// Returns the handed-off ARM SMMUv2 driver configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.arm_smmu_drivers`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn arm_smmu_drivers(&self) -> &[zbi::DcfgArmSmmuV2Driver] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.arm_smmu_drivers` remains mapped and unmodified for the lifetime of the returned
        // slice.
        unsafe { self.arm_smmu_drivers.as_slice() }
    }

    /// Returns the handed-off ARM SMMUv3 driver configurations.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.arm_smmu_v3_drivers`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn arm_smmu_v3_drivers(&self) -> &[zbi::DcfgArmSmmuV3Driver] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.arm_smmu_v3_drivers` remains mapped and unmodified for the lifetime of the
        // returned slice.
        unsafe { self.arm_smmu_v3_drivers.as_slice() }
    }

    /// Returns the handed-off Iris power CPU energy model domains.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
    /// no concurrent write to `gPhysHandoff` (such as from `post_handoff_bootstrap` or
    /// `end_handoff`) occurs, and temporary hand-off memory backing `self.iris_power_driver`
    /// remains mapped and unmodified for the lifetime of the returned slice.
    #[inline]
    pub unsafe fn iris_power_driver(&self) -> &[zbi::CpuEnergyModelDomain] {
        // SAFETY: Caller guarantees `self` is a valid `ArchPhysHandoff` initialized by `physboot`,
        // no concurrent write to `gPhysHandoff` occurs, and temporary hand-off memory backing
        // `self.iris_power_driver` remains mapped and unmodified for the lifetime of the returned
        // slice.
        unsafe { self.iris_power_driver.as_slice() }
    }
}
