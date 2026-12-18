// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust counterparts of the definitions in `<phys/handoff/ptr.h>`.

use core::cmp::Ordering;
use core::ffi::c_char;
use core::fmt;
use core::marker::PhantomData;
use core::ptr::null_mut;

use crate::{Handoff, bindings};

/// Storage marker for hand-off pointers into normal RAM handed off as
/// `memalloc::Type::TemporaryPhysHandoff`.
///
/// These are normal pages (mapped in the physmap as well as this virtual
/// mapping), but the kernel reclaims them in `end_handoff`, so they are
/// referenced only in [`Handoff`] and not in `BootConstants`.
pub enum Temporary {}

/// Storage marker for hand-off pointers into normal RAM handed off as
/// `memalloc::Type::PermanentPhysHandoff`.
///
/// These are normal pages (mapped in the physmap as well as this virtual
/// mapping), but wired forever in the kernel. These pointers can live anywhere.
pub enum Permanent {}

/// Storage marker for hand-off pointers into the kernel's own ELF load image.
///
/// This is not quite normal RAM: its pages are handed off as
/// `memalloc::Type::Kernel` and managed by the VM system (and wired forever),
/// but it is kept out of the physmap, so in the kernel proper it is only
/// directly accessible through protected mappings.
pub enum KernelImage {}

/// Storage marker for hand-off pointers to physical pages (whether normal or
/// MMIO) that are outside the VM system's management of physical pages (PMM).
///
/// These mappings stay wired forever in the kernel; the pointers can live
/// anywhere.
pub enum Physical {}

mod sealed {
    pub trait Sealed {}
}

/// Rust counterpart of the `PhysHandoffPtrLifetime` concept in
/// `<phys/handoff/ptr.h>`: the marker types that classify the backing storage
/// of a hand-off pointer.
pub trait Storage: sealed::Sealed {}

/// Kinds of [`Storage`] that stay mapped for the life of the kernel and that
/// the kernel only ever reads through its hand-off pointers: [`Permanent`] and
/// [`KernelImage`]. That leaves out [`Temporary`], whose memory is reclaimed
/// when the hand-off ends, and [`Physical`], whose mappings are writable and
/// may be of device memory.
pub trait StaticStorage: Storage {}

impl sealed::Sealed for Temporary {}
impl sealed::Sealed for Permanent {}
impl sealed::Sealed for KernelImage {}
impl sealed::Sealed for Physical {}

impl Storage for Temporary {}
impl Storage for Permanent {}
impl Storage for KernelImage {}
impl Storage for Physical {}

impl StaticStorage for Permanent {}
impl StaticStorage for KernelImage {}

pub type TemporaryPtr<T> = Ptr<T, Temporary>;
pub type TemporarySlice<T> = Slice<T, Temporary>;

pub type PermanentPtr<T> = Ptr<T, Permanent>;
pub type PermanentSlice<T> = Slice<T, Permanent>;

pub type KernelImagePtr<T> = Ptr<T, KernelImage>;
pub type KernelImageSlice<T> = Slice<T, KernelImage>;

pub type PhysicalPtr<T> = Ptr<T, Physical>;
pub type PhysicalSlice<T> = Slice<T, Physical>;

pub type TemporaryStr = Str<Temporary>;
pub type PermanentStr = Str<Permanent>;

/// Rust counterpart of `PhysHandoffPtr<T, Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// A `Ptr` is an address handed off between physboot and the kernel, tagged
/// with pointee type `T` and storage class `S`. It may be null for an absent
/// optional pointee.
///
/// Safety invariant: if non-null, the address is aligned for `T` and points to
/// a `T` in `S` storage initialized before the kernel proper is entered.
/// Enforced on construction by physboot or [`Ptr::new`].
#[repr(C)]
pub struct Ptr<T, S: Storage> {
    ptr: *mut T,
    _storage: PhantomData<S>,
}

impl<T, S: Storage> Copy for Ptr<T, S> {}

impl<T, S: Storage> Clone for Ptr<T, S> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, S: Storage> Default for Ptr<T, S> {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}

impl<T, S: Storage> PartialEq for Ptr<T, S> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }
}

impl<T, S: Storage> Eq for Ptr<T, S> {}

impl<T, S: Storage> PartialOrd for Ptr<T, S> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T, S: Storage> Ord for Ptr<T, S> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.ptr.cmp(&other.ptr)
    }
}

impl<T, S: Storage> fmt::Debug for Ptr<T, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Ptr").field(&self.ptr).finish()
    }
}

impl<T, S: Storage> Ptr<T, S> {
    /// Constructs a null hand-off pointer.
    #[inline]
    pub const fn null() -> Self {
        Self { ptr: null_mut(), _storage: PhantomData }
    }

    /// Returns whether this is a null pointer.
    #[inline]
    pub const fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    /// Returns the address pointed to.
    #[inline]
    pub fn addr(&self) -> usize {
        self.ptr.addr()
    }
}

impl<T> Ptr<T, Temporary> {
    /// Returns the underlying pointer, which is only valid until the hand-off
    /// ends.
    ///
    /// # Safety
    ///
    /// Must not race with a write to `gPhysHandoff`.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_ptr(&self) -> *const T {
        assert!(
            // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`
            // is in progress.
            !unsafe { Handoff::as_ptr() }.is_null(),
            "Pointer no longer valid; phys hand-off has already ended!"
        );
        self.ptr.cast_const()
    }

    /// Borrows the pointee, if this is non-null.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * this does not race with a write to `gPhysHandoff`;
    /// * while the returned reference is live, no overlapping `&mut` reference
    ///   exists and the pointee is not mutated;
    /// * the returned reference does not remain live after the hand-off ends.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_ref(&self) -> Option<&T> {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        let ptr = unsafe { self.as_ptr() };
        // SAFETY: By `Ptr`'s invariant, if non-null, `ptr` is aligned and
        // points to an initialized `T`. Caller guarantees no overlapping `&mut`
        // or mutation, and that the reference does not outlive hand-off.
        unsafe { ptr.as_ref() }
    }
}

impl<T, S: StaticStorage> Ptr<T, S> {
    /// Returns the underlying pointer, which stays valid for the life of the
    /// kernel.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.cast_const()
    }

    /// Borrows the pointee, if this is non-null.
    ///
    /// # Safety
    ///
    /// While the returned reference is live, no overlapping `&mut` reference
    /// may exist and the pointee must not be mutated.
    #[inline]
    pub unsafe fn as_ref(&self) -> Option<&'static T> {
        // SAFETY: By `Ptr`'s invariant, if non-null, the pointer is aligned and
        // points to an initialized `T`; `S: StaticStorage` keeps it mapped for
        // the life of the kernel. Caller guarantees no overlapping `&mut` or
        // mutation while live.
        unsafe { self.as_ptr().as_ref() }
    }
}

impl<T> Ptr<T, KernelImage> {
    /// Constructs a kernel-image hand-off pointer from a pointer into the
    /// kernel's own load image. In particular, this is used for populating
    /// `kZirconAbiSpec` in a `const` initializer.
    ///
    /// `Ptr<T, KernelImage>` only exposes read-only accessors. Any write to
    /// the target happens before the kernel starts, outside of the kernel's
    /// own mappings.
    ///
    /// # Safety
    ///
    /// The caller must uphold the safety invariant of [`Ptr`]: `ptr` must be
    /// non-null, properly aligned for `T`, and point to a `T` within the
    /// kernel's own load image that is initialized by the time the kernel
    /// proper is entered.
    pub const unsafe fn new(ptr: *const T) -> Self {
        Self { ptr: ptr.cast_mut(), _storage: PhantomData }
    }
}

impl<T> Ptr<T, Physical> {
    /// Returns the underlying pointer, which stays valid and writable for the
    /// life of the kernel. Accesses to device memory must be volatile.
    #[inline]
    pub const fn as_mut_ptr(&self) -> *mut T {
        self.ptr
    }
}

/// Rust counterpart of `PhysHandoffSpan<T, Lifetime>` in
/// `<phys/handoff/ptr.h>`.
///
/// A `Slice` is an address and an element count handed off by physboot, tagged
/// with element type `T` and storage class `S`.
///
/// Safety invariant: if the count is nonzero, the address is aligned for `T`
/// and points to that many consecutive `T`s in `S` storage, initialized before
/// the kernel proper is entered. Enforced on construction by physboot.
#[repr(C)]
pub struct Slice<T, S: Storage> {
    ptr: Ptr<T, S>,
    size: usize,
}

impl<T, S: Storage> Copy for Slice<T, S> {}

impl<T, S: Storage> Clone for Slice<T, S> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, S: Storage> Default for Slice<T, S> {
    #[inline]
    fn default() -> Self {
        Self { ptr: Ptr::null(), size: 0 }
    }
}

impl<T, S: Storage> PartialEq for Slice<T, S> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr && self.size == other.size
    }
}

impl<T, S: Storage> Eq for Slice<T, S> {}

impl<T, S: Storage> PartialOrd for Slice<T, S> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T, S: Storage> Ord for Slice<T, S> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.ptr.cmp(&other.ptr).then(self.size.cmp(&other.size))
    }
}

impl<T, S: Storage> fmt::Debug for Slice<T, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { ptr, size } = self;
        f.debug_struct("Slice").field("ptr", ptr).field("size", size).finish()
    }
}

impl<T, S: Storage> Slice<T, S> {
    /// Returns the number of elements.
    #[inline]
    pub const fn len(&self) -> usize {
        self.size
    }

    /// Returns whether there are no elements.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Returns the size in bytes of the memory that the elements occupy.
    #[inline]
    pub const fn size_bytes(&self) -> usize {
        self.size * size_of::<T>()
    }

    /// Returns the address of the first element.
    #[inline]
    pub fn addr(&self) -> usize {
        self.ptr.addr()
    }
}

impl<T> Slice<T, Temporary> {
    /// Returns the pointer to the first element, which is only valid until the
    /// hand-off ends.
    ///
    /// # Safety
    ///
    /// Must not race with a write to `gPhysHandoff`.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_ptr(&self) -> *const T {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        unsafe { self.ptr.as_ptr() }
    }

    /// Returns the pointer to the first element and the element count. The
    /// pointer is only valid until the hand-off ends.
    ///
    /// # Safety
    ///
    /// Must not race with a write to `gPhysHandoff`.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_raw_parts(&self) -> (*const T, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        (unsafe { self.as_ptr() }, self.size)
    }

    /// Borrows the elements as a `&[T]`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * this does not race with a write to `gPhysHandoff`;
    /// * while the returned slice is live, no overlapping `&mut` reference
    ///   exists and the elements are not mutated;
    /// * the returned slice does not remain live after the hand-off ends.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_ref(&self) -> &[T] {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        let (ptr, len) = unsafe { self.as_raw_parts() };
        // SAFETY: By `Slice`'s invariant, if `len` is nonzero, `ptr` is aligned
        // and points to `len` consecutive initialized `T`s; otherwise
        // `zr::slice_from_raw_parts` ignores `ptr`. Caller guarantees no
        // overlapping `&mut` or mutation, and that the slice does not outlive
        // hand-off.
        unsafe { zr::slice_from_raw_parts(ptr, len) }
    }
}

impl<T, S: StaticStorage> Slice<T, S> {
    /// Returns the pointer to the first element, which stays valid for the life
    /// of the kernel.
    #[inline]
    pub const fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Borrows the elements as a `'static` `&[T]`.
    ///
    /// # Safety
    ///
    /// While the returned slice is live, no overlapping `&mut` reference may
    /// exist and the elements must not be mutated.
    #[inline]
    pub unsafe fn as_ref(&self) -> &'static [T] {
        // SAFETY: By `Slice`'s invariant, if `self.size` is nonzero, the
        // pointer is aligned and points to `self.size` consecutive initialized
        // `T`s; otherwise `zr::slice_from_raw_parts` ignores it.
        // `S: StaticStorage` keeps it mapped for the life of the kernel. Caller
        // guarantees no overlapping `&mut` or mutation while live.
        unsafe { zr::slice_from_raw_parts(self.as_ptr(), self.size) }
    }
}

impl<T> Slice<T, Physical> {
    /// Returns the pointer to the first element, which stays valid and writable
    /// for the life of the kernel. Accesses to device memory must be volatile.
    #[inline]
    pub const fn as_mut_ptr(&self) -> *mut T {
        self.ptr.as_mut_ptr()
    }
}

/// Rust counterpart of `PhysHandoffString<Lifetime>` in `<phys/handoff/ptr.h>`.
///
/// A `Str` is a [`Slice`] of bytes, with the same safety invariant. The bytes
/// are not necessarily UTF-8.
#[repr(C)]
pub struct Str<S: Storage> {
    slice: Slice<c_char, S>,
}

impl<S: Storage> Copy for Str<S> {}

impl<S: Storage> Clone for Str<S> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Storage> Default for Str<S> {
    #[inline]
    fn default() -> Self {
        Self { slice: Slice::default() }
    }
}

impl<S: Storage> fmt::Debug for Str<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Str").field(&self.slice).finish()
    }
}

impl<S: Storage> Str<S> {
    /// Returns the length of the string in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.slice.len()
    }

    /// Returns whether the string is empty.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.slice.is_empty()
    }
}

impl<S: StaticStorage> Str<S> {
    /// Returns the string bytes as a `'static` slice.
    ///
    /// # Safety
    ///
    /// While the returned slice is live, no overlapping `&mut` reference may
    /// exist and the bytes must not be mutated.
    #[inline]
    pub unsafe fn as_bytes(&self) -> &'static [u8] {
        let (ptr, len) = (self.slice.as_ptr().cast::<u8>(), self.slice.len());
        // SAFETY: `c_char` and `u8` share size, alignment (1), and full bit
        // validity. By `Slice`'s invariant, if `len` is nonzero, `ptr` points
        // to `len` initialized bytes; otherwise `zr::slice_from_raw_parts`
        // ignores it. `S: StaticStorage` keeps it mapped for the life of the
        // kernel. Caller guarantees no overlapping `&mut` or mutation while
        // live.
        unsafe { zr::slice_from_raw_parts(ptr, len) }
    }
}

impl Str<Temporary> {
    /// Returns the pointer to the first byte and the length in bytes. The
    /// pointer is only valid until the hand-off ends.
    ///
    /// # Safety
    ///
    /// Must not race with a write to `gPhysHandoff`.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_raw_parts(&self) -> (*const u8, usize) {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        let (ptr, len) = unsafe { self.slice.as_raw_parts() };
        (ptr.cast::<u8>(), len)
    }

    /// Borrows the temporary hand-off string bytes.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// * this does not race with a write to `gPhysHandoff`;
    /// * while the returned slice is live, no overlapping `&mut` reference
    ///   exists and the bytes are not mutated;
    /// * the returned slice does not remain live after the hand-off ends.
    ///
    /// # Panics
    ///
    /// Panics if `gPhysHandoff` is null (before hand-off starts or after it
    /// ends).
    #[inline]
    pub unsafe fn as_bytes(&self) -> &[u8] {
        // SAFETY: Caller guarantees no concurrent write to `gPhysHandoff`.
        let (ptr, len) = unsafe { self.as_raw_parts() };
        // SAFETY: `c_char` and `u8` share size, alignment (1), and full bit
        // validity. By `Slice`'s invariant, if `len` is nonzero, `ptr` points
        // to `len` initialized bytes; otherwise `zr::slice_from_raw_parts`
        // ignores it. Caller guarantees no overlapping `&mut` or mutation, and
        // that the slice does not outlive hand-off.
        unsafe { zr::slice_from_raw_parts(ptr, len) }
    }
}

/// Rust counterpart of `MappedMmioRange` in `<phys/handoff/ptr.h>`: a mapped
/// MMIO region is a [`Physical`] slice that also carries its physical address.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MappedMmioRange {
    slice: PhysicalSlice<u8>,
    paddr: u64,
}

check_cpp_layout!(struct MappedMmioRange as bindings::MappedMmioRange {
    slice => span_,
    paddr => paddr_,
});

impl MappedMmioRange {
    /// Returns the size in bytes of this mapped MMIO range.
    #[inline]
    pub const fn size_bytes(&self) -> usize {
        self.slice.size_bytes()
    }

    /// Returns the base physical address of this mapped MMIO range.
    #[inline]
    pub const fn paddr(&self) -> u64 {
        self.paddr
    }

    /// Returns the physical address just past the end of this mapped MMIO
    /// range.
    #[inline]
    pub const fn paddr_end(&self) -> u64 {
        self.paddr + self.size_bytes() as u64
    }

    /// Returns the base virtual address of this mapped MMIO range, exposing its
    /// pointer provenance for downstream MMIO address translation.
    #[inline]
    pub fn vaddr(&self) -> usize {
        self.slice.as_mut_ptr().expose_provenance()
    }

    /// Returns the virtual address just past the end of this mapped MMIO range.
    #[inline]
    pub fn vaddr_end(&self) -> usize {
        self.vaddr() + self.size_bytes()
    }
}
