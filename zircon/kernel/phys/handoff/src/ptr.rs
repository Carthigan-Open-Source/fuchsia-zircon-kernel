// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/ptr.h>`.

use core::ffi::c_char;
use core::fmt;
use core::marker::PhantomData;
use core::ptr::null_mut;

use crate::sys::{Handoff, KernelImage, MappedMmioRange, Permanent, Physical, Temporary};

/// Rust counterpart of `PhysHandoffPtr<T, Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// Safety invariant: `ptr` is either null or a properly aligned pointer valid for lifetime `L`.
#[repr(C)]
pub struct Ptr<T, L> {
    ptr: *mut T,
    _lifetime: PhantomData<L>,
}

impl<T, L> Copy for Ptr<T, L> {}

impl<T, L> Clone for Ptr<T, L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, L> fmt::Debug for Ptr<T, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Ptr").field(&self.ptr).finish()
    }
}

impl<T, L> Ptr<T, L> {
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

impl<T> Ptr<T, Temporary> {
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
            !unsafe { Handoff::as_ptr() }.is_null(),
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

impl<T> Ptr<T, Permanent> {
    /// Returns the underlying permanent handoff pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.cast_const()
    }
}

impl<T> Ptr<T, KernelImage> {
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
pub struct Slice<T, L> {
    ptr: Ptr<T, L>,
    size: usize,
}

impl<T, L> Copy for Slice<T, L> {}

impl<T, L> Clone for Slice<T, L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, L> fmt::Debug for Slice<T, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slice").field("ptr", &self.ptr).field("size", &self.size).finish()
    }
}

impl<T, L> Slice<T, L> {
    /// Returns the number of elements in the slice.
    #[inline]
    pub const fn len(&self) -> usize {
        self.size
    }

    /// Returns whether the slice has zero elements.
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

impl<T> Slice<T, Temporary> {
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

    /// Borrows the temporary handoff slice as a `&[T]`.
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
        // `zr::slice_from_raw_parts` handles empty null slices.
        unsafe { zr::slice_from_raw_parts(ptr, len) }
    }
}

impl<T> Slice<T, Permanent> {
    /// Returns the underlying permanent handoff pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Borrows the permanent handoff slice as a `'static` `&[T]`.
    ///
    /// # Safety
    ///
    /// The slice must have been initialized by physboot with `self.len()` valid `T` elements in
    /// permanent hand-off memory that is never mutated afterward.
    #[inline]
    pub unsafe fn as_slice(&self) -> &'static [T] {
        // SAFETY: Caller guarantees physboot populated `self.size` valid `T` elements in permanent
        // hand-off memory; `zr::slice_from_raw_parts` handles empty null slices.
        unsafe { zr::slice_from_raw_parts(self.ptr.as_ptr(), self.size) }
    }
}

impl<T> Slice<T, KernelImage> {
    /// Returns the underlying kernel-image pointer.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Borrows the kernel-image slice as a `'static` `&[T]`.
    ///
    /// # Safety
    ///
    /// The slice must have been initialized by physboot with `self.len()` valid `T` elements inside
    /// immutable kernel RODATA/RELRO.
    #[inline]
    pub unsafe fn as_slice(&self) -> &'static [T] {
        // SAFETY: Caller guarantees physboot populated `self.size` valid `T` elements in immutable
        // kernel image memory; `zr::slice_from_raw_parts` handles empty null slices.
        unsafe { zr::slice_from_raw_parts(self.ptr.as_ptr(), self.size) }
    }
}

impl<T> Slice<T, Physical> {
    /// Borrows the physical slice as a mutable `'static` `&mut [T]`.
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
        // empty null slices.
        unsafe { zr::slice_from_raw_parts_mut(self.ptr.as_raw_mut(), self.size) }
    }
}

/// Rust counterpart of `PhysHandoffString<Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// Safety invariant: instances are constructed only by physboot/FFI with byte slices valid for
/// lifetime `L`.
#[repr(C)]
pub struct Str<L> {
    slice: Slice<c_char, L>,
}

impl<L> Copy for Str<L> {}

impl<L> Clone for Str<L> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<L> fmt::Debug for Str<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Str").field(&self.slice).finish()
    }
}

impl Str<Permanent> {
    /// Returns the permanent handoff string bytes as a `'static` slice.
    ///
    /// # Safety
    ///
    /// The string must have been populated by physboot in permanent immutable hand-off memory.
    #[inline]
    pub unsafe fn as_bytes(&self) -> &'static [u8] {
        // SAFETY: `c_char` and `u8` have identical size and alignment (1), and caller guarantees
        // physboot populated `self.slice.len()` initialized bytes in permanent hand-off memory.
        unsafe { zr::slice_from_raw_parts(self.slice.as_ptr().cast::<u8>(), self.slice.len()) }
    }
}

impl Str<Temporary> {
    /// Returns the raw byte pointer and length after verifying handoff is still active.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is not called concurrently with `post_handoff_bootstrap` or
    /// `end_handoff` mutating `gPhysHandoff`.
    #[inline]
    pub unsafe fn as_raw_parts(&self) -> (*const u8, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff` is in progress.
        let (ptr, len) = unsafe { self.slice.as_raw_parts() };
        (ptr.cast::<u8>(), len)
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
