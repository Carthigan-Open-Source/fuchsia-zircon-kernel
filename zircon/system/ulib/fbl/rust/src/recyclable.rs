// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::c_void;
use core::ptr::NonNull;
use kalloc::AllocError;

/// Trait for types that can be recycled (deallocated).
///
/// # Safety
///
/// Implementing this trait is unsafe because the implementer must ensure that:
/// - `allocate`, if overridden, returns a valid pointer that can be safely deallocated by
///   `recycle`.
/// - `recycle` correctly deallocates the pointer and does not cause double-free or use-after-free.
/// - If `Self` is `Send`, `recycle` is sound to call from any thread, not only from the thread
///   that allocated the object. `UniquePtr<Self>` is then `Send`, as is `RefPtr<Self>` if `Self`
///   is also `Sync`, so the owner that ends up calling `recycle` may be on any thread.
///
/// `Self` may be unsized (e.g. `dyn Trait`), in which case only `recycle` is available; see
/// `BoxRecyclable`.
pub unsafe trait Recyclable {
    /// Allocates a new instance of `Self`.
    ///
    /// The default implementation returns `Err(AllocError)`, which is appropriate for types
    /// that cannot be allocated from Rust (e.g., C++ ref-counted objects).
    fn allocate(_value: Self) -> Result<NonNull<Self>, AllocError>
    where
        Self: Sized,
    {
        Err(AllocError)
    }

    /// Recycles the object.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `ptr` is properly aligned for `Self` and points to a valid, fully-initialized instance
    ///   of `Self` that has no other references.
    /// - `ptr` was allocated in a way that `Self::recycle` can free. If `Self` is unsized
    ///   (e.g. `dyn Trait`), the metadata of `ptr` must describe the actual object.
    /// - `ptr` has provenance to read, write, and deallocate the whole allocation of the object.
    /// - If `Self` is not `Send`, this is called on the thread that owns/allocated the object.
    ///   A `Self: BoxRecyclable` is exempt from this if the concrete type of the object is
    ///   `Send`: its `recycle` only drops a `kalloc::Box<Self>`, which runs the destructor of
    ///   the concrete object and frees it with the thread-safe `kalloc::DefaultAllocator`, and
    ///   that is sound on any thread for a `Send` object. This matters for an unsized `Self`
    ///   such as a `dyn Trait` without a `Send` bound, which is `!Send` even if the object is
    ///   `Send`.
    /// - Neither `ptr` nor any pointer or reference derived from it is used after this call.
    unsafe fn recycle(ptr: NonNull<Self>);

    /// Helper for FFI functions to call `recycle`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `ptr` is non-null, properly aligned for `Self`, and points to a valid, fully-initialized
    ///   instance of `Self` that has no other references.
    /// - `ptr` was allocated in a way that `Self::recycle` can free.
    /// - `ptr` has provenance to read, write, and deallocate the whole allocation of the object.
    /// - If `Self` is not `Send`, this is called on the thread that owns/allocated the object.
    /// - Neither `ptr` nor any pointer or reference derived from it is used after this call.
    unsafe fn recycle_ffi(ptr: *mut c_void)
    where
        Self: Sized,
    {
        // SAFETY: The caller guarantees that `ptr` is non-null, as `NonNull::new_unchecked`
        // requires. The caller also guarantees that it is properly aligned and points to a valid,
        // fully-initialized `Self` with no other references, that it was allocated in a way that
        // `Self::recycle` can free, that it has provenance to read, write, and deallocate the
        // whole allocation, that this is called on the owning/allocating thread if `Self` is not
        // `Send`, and that it is not used afterwards, discharging all preconditions of
        // `Self::recycle`.
        unsafe {
            Self::recycle(NonNull::new_unchecked(ptr.cast::<Self>()));
        }
    }
}

/// Trait for types that can be allocated in an uninitialized state.
///
/// # Safety
///
/// Implementing this trait is unsafe because the implementer must ensure that:
/// - `allocate_uninit` returns a valid pointer to uninitialized memory that can
///   be safely deallocated by `recycle_uninit`.
/// - `recycle_uninit` correctly deallocates the pointer without dropping the content
///   (as it is uninitialized) and does not cause double-free or use-after-free.
pub unsafe trait UninitRecyclable: Recyclable + Sized {
    /// Allocates a new uninitialized instance of `Self`.
    fn allocate_uninit() -> Result<NonNull<core::mem::MaybeUninit<Self>>, AllocError>;

    /// Recycles an uninitialized object.
    ///
    /// # Safety
    ///
    /// - The caller must ensure that `ptr` points to a valid (but possibly uninitialized)
    ///   instance of `Self` that has no other references.
    /// - The caller must not use the pointer or any references derived from it
    ///   after this call.
    unsafe fn recycle_uninit(ptr: NonNull<core::mem::MaybeUninit<Self>>);
}

/// Marker trait for types whose `Recyclable::recycle` is exactly dropping a `kalloc::Box<Self>`.
///
/// `#[derive(Recyclable)]` implements this trait. It can also be implemented for an unsized
/// type such as `dyn Trait`, next to a `Recyclable` impl that drops a `kalloc::Box<dyn Trait>`:
/// the `Box` drop glue then runs the destructor of the concrete object and frees its
/// allocation with the concrete layout, both through the vtable.
///
/// `unsize_ref_ptr!` relies on this to convert a `RefPtr<T>` into a `RefPtr<dyn Trait>` when
/// both `T` and `dyn Trait` are `BoxRecyclable`: the object, which `T::recycle` would have freed
/// by dropping a `kalloc::Box<T>`, is then freed by `<dyn Trait>::recycle` dropping a
/// `kalloc::Box<dyn Trait>`, and its reference count is reached through
/// `<dyn Trait>::ref_count` instead of `T::ref_count`.
///
/// # Safety
///
/// Implementers must ensure that:
/// - `Self::recycle(ptr)` drops `kalloc::Box::<Self>::from_non_null(ptr)`, a `kalloc::Box`
///   using `kalloc::DefaultAllocator`, and does nothing else. It therefore only runs the
///   destructor of the concrete object and frees its allocation with the thread-safe
///   `kalloc::DefaultAllocator`, which makes it sound to call on any thread whenever the
///   concrete type of the object is `Send`, even if `Self` is not: an unsized `Self` such as
///   a `dyn Trait` without a `Send` bound is `!Send` whatever the object is.
///   `Recyclable::recycle` and `RefPtr` rely on this, because `unsize_ref_ptr!` lets safe code
///   send a `RefPtr` to a `Send + Sync` object to another thread, unsize it there to a
///   `RefPtr<Self>`, and drop the last reference on that thread.
/// - `Self::recycle` only accepts objects that are valid to free that way. It must not also
///   accept objects allocated differently (e.g. from a slab or in static storage), and
///   `allocate` and `UninitRecyclable::allocate_uninit`, if implemented, must allocate with
///   `kalloc::Box` and `kalloc::DefaultAllocator`.
/// - If `Self` is unsized, any implementation of `HasRefCount` for `Self`, whether it exists
///   when `BoxRecyclable` is implemented or is added later, returns from `ref_count` the same
///   `RefCounted` for an object as `<T as HasRefCount>::ref_count` does, for every type
///   `T: HasRefCount + BoxRecyclable + ?Sized` whose pointers can be coerced (by unsizing or
///   subtyping) to pointers to `Self` (e.g. every such `T: Trait` or `dyn Subtrait` if `Self`
///   is `dyn Trait`). `HasRefCount` is a safe trait that `BoxRecyclable` does not require, so
///   this is not discharged by `Self` not implementing `HasRefCount` yet: implementing
///   `BoxRecyclable` for an unsized `Self` promises that it is never paired with a conflicting
///   `impl HasRefCount for Self`. The promise is kept automatically if `Self` is a `dyn Trait`
///   with `HasRefCount` as a supertrait: its `ref_count` then dispatches to that of the
///   concrete type, and the compiler rejects any other `impl HasRefCount for dyn Trait`.
pub unsafe trait BoxRecyclable: Recyclable {}
