// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::recyclable::{BoxRecyclable, Recyclable, UninitRecyclable};
use crate::ref_counted::{HasRefCount, HasRefCountUpgradeable, RefCounted};
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::ptr::NonNull;
use kalloc::AllocError;

use pin_init::{Init, PinInit};

/// `RefPtr<T>` holds a reference to an intrusively-refcounted object of type
/// T that deletes the object when the refcount drops to 0.
///
/// T should be a struct that contains a `fbl::RefCounted` field and implements
/// `HasRefCount` and `Recyclable` traits.
///
/// T may also be unsized (e.g. `dyn Trait` where `Trait: HasRefCount`, with
/// `dyn Trait: Recyclable`). Such a `RefPtr` is obtained from a `RefPtr` to a concrete type with
/// the safe `unsize_ref_ptr!` macro, which requires both the concrete type and `dyn Trait` to
/// be `BoxRecyclable`, and can be converted back with `RefPtr::cast`.
///
/// `from_ref` remains limited to sized `T`. It is not extended to unsized `T` because a
/// `&dyn Trait` carries no proof that the allocation of the object is one that
/// `<dyn Trait as Recyclable>::recycle` can free.
#[repr(transparent)]
pub struct RefPtr<T>
where
    T: HasRefCount + Recyclable + ?Sized,
{
    ptr: NonNull<T>,
}

impl<T: HasRefCount + Recyclable + ?Sized> RefPtr<T> {
    /// Constructs a `RefPtr` from a raw pointer that has already been adopted.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `ptr` is non-null, properly aligned for `T`, and points to a valid, initialized `T` whose
    ///   `RefCounted` has been adopted, and the caller owns one reference to it, which the
    ///   returned `RefPtr` takes over.
    /// - No `&mut T` aliases `*ptr` for as long as the returned `RefPtr` or any clone of it
    ///   exists.
    /// - If `T` is not `Send`, this is called on the thread that owns/allocated the object. If
    ///   `T` is not `Sync`, no other thread accesses the object while the returned `RefPtr` or
    ///   any clone of it exists.
    /// - `ptr` was allocated in such a way that calling `T::recycle(ptr)` is a correct way to
    ///   deallocate it.
    /// - `ptr` has provenance to read, write and deallocate the whole allocation of the object,
    ///   as a pointer from `RefPtr::as_ptr`, `RefPtr::into_raw` or the allocation itself has. A
    ///   pointer derived from a `&T` does not.
    /// - If `T` is unsized (e.g. `dyn Trait`), the metadata of `ptr` describes the actual
    ///   object, i.e. `ptr` comes from an unsizing coercion of a pointer to the concrete object.
    ///
    /// Prefer the safe `unsize_ref_ptr!` macro to create an unsized `RefPtr` from a `RefPtr` to
    /// a concrete type: it transfers the reference already held, and its `BoxRecyclable` bounds
    /// guarantee that `T::recycle` can free the object.
    pub unsafe fn from_raw(ptr: *const T) -> Self {
        // SAFETY: The caller guarantees that `ptr` is non-null.
        unsafe { RefPtr { ptr: NonNull::new_unchecked(ptr.cast_mut()) } }
    }

    /// Constructs a `RefPtr` from a fresh object that has not been adopted yet.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `ptr` is non-null, properly aligned for `T`, and points to a valid, freshly initialized
    ///   `T` whose `RefCounted` has not been adopted yet: it is still in the state
    ///   `RefCounted::new` left it in.
    /// - Nothing else accesses the reference count of the object during this call, and no
    ///   `&mut T` aliases `*ptr` for as long as the returned `RefPtr` or any clone of it exists.
    /// - If `T` is not `Send`, this is called on the thread that owns/allocated the object. If
    ///   `T` is not `Sync`, no other thread accesses the object while the returned `RefPtr` or
    ///   any clone of it exists.
    /// - `ptr` was allocated in such a way that calling `T::recycle(ptr)` is a correct way to
    ///   deallocate it.
    /// - `ptr` has provenance to read, write and deallocate the whole allocation of the object,
    ///   as the pointer returned by the allocation has. A pointer derived from a `&T` does not.
    /// - If `T` is unsized (e.g. `dyn Trait`), the metadata of `ptr` describes the actual
    ///   object, i.e. `ptr` comes from an unsizing coercion of a pointer to the concrete object.
    pub unsafe fn adopt_raw(ptr: *mut T) -> Self {
        // SAFETY: The caller guarantees that `ptr` is non-null, properly aligned, and points to a
        // valid, initialized `T` (with valid metadata if `T` is unsized) with no conflicting
        // `&mut T`, making `(*ptr)` sound to dereference, and that its `RefCounted` has not been
        // adopted and is not accessed by anything else, as `RefCounted::adopt` requires. Adopting
        // gives the object a reference count of one, which the new `RefPtr` owns; together with
        // the caller's aliasing, thread-confinement, allocation, provenance, and metadata
        // guarantees, that meets all requirements of `Self::from_raw`.
        unsafe {
            (*ptr).ref_count().adopt();
            Self::from_raw(ptr)
        }
    }

    /// Constructs a `RefPtr` from a raw pointer that has already been adopted, unless the pointer
    /// is null.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `ptr` is either null or meets all of the requirements of
    /// `RefPtr::from_raw`.
    pub unsafe fn try_from_raw(ptr: *const T) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(|ptr| RefPtr { ptr })
    }

    /// Helper function that allocates a new instance of `T` using `T::allocate` and
    /// returns a `RefPtr` wrapping it.
    ///
    /// This is an internal helper function that should not be used directly.
    /// Use the `make_ref_counted!(...)` macro instead of this function to properly
    /// initialize the ref count.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `T` has a RefCounted field that is not
    /// already adopted.
    pub unsafe fn try_new(value: T) -> Result<RefPtr<T>, AllocError>
    where
        T: Sized,
    {
        let mut ptr = T::allocate(value)?;
        // SAFETY: The caller must ensure that T has a RefCounted field that is not
        // already adopted.
        unsafe { ptr.as_mut().ref_count().adopt() };
        Ok(RefPtr { ptr })
    }

    /// Returns the raw pointer to the object.
    pub fn as_ptr(this: &Self) -> *const T {
        this.ptr.as_ptr()
    }

    /// Returns `true` if the two `RefPtr`s point to the same object.
    ///
    /// Only the object addresses are compared; for unsized `T`, any pointer metadata (e.g. the
    /// vtable of a `dyn Trait`) is ignored.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        core::ptr::addr_eq(a.ptr.as_ptr(), b.ptr.as_ptr())
    }

    /// Consume the `RefPtr` and return the raw pointer without modifying the ref count.
    ///
    /// The caller is responsible for maintaining the reference count.
    pub fn into_raw(this: Self) -> *const T {
        let ptr = this.ptr;
        core::mem::forget(this);
        ptr.as_ptr()
    }

    /// Converts this `RefPtr<T>` into a `RefPtr<U>` to the same object without modifying the ref
    /// count, where `U` is an unsized form of `T` (e.g. `dyn Trait` for a `T: Trait`) or `T`
    /// itself.
    ///
    /// This is the implementation of the safe `unsize_ref_ptr!` macro and is hidden from the
    /// documentation: use the macro, which supplies a `coerce` that the compiler checks and so
    /// has no safety requirements.
    ///
    /// Both `T` and `U` must be `BoxRecyclable`. Dropping a `kalloc::Box<U>` runs the destructor
    /// of the concrete object and frees it with the concrete layout, so `U::recycle` frees the
    /// object exactly as `T::recycle` would have. For an unsized `U`, `BoxRecyclable` also
    /// guarantees that `U::ref_count` returns the same `RefCounted` as `T::ref_count` for the
    /// object; this function also checks that at runtime to cover sized subtyping coercions (such
    /// as instantiating a higher-ranked function pointer) that could select a different
    /// `HasRefCount` implementation.
    ///
    /// The unsizing coercion cannot be expressed generically in stable Rust, so the caller
    /// supplies it as `coerce`, which should be written as `|p| p`:
    ///
    /// ```ignore
    /// let ptr = unsafe { RefPtr::into_unsized::<dyn Trait>(ptr, |p| p) };
    /// ```
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - `coerce` returns its argument with nothing applied to it but a coercion of the whole
    ///   pointer to `NonNull<U>`, as `|p| p` does. Such a coercion leaves the pointer as it is
    ///   (`U` is `T`), adjusts lifetimes or higher-ranked binders by subtyping (e.g. shortening a
    ///   covariant lifetime, lengthening a contravariant one, or instantiating a `for<'a>`
    ///   binder), unsizes it (e.g. `NonNull<T>` to `NonNull<dyn Trait>` for a `T: Trait`), or
    ///   does several of these. The result has the same address, and metadata that describes the
    ///   whole object. In particular `coerce` must not return a pointer to a field of the object,
    ///   not even one at offset 0: its metadata would describe the field rather than the object.
    /// - `coerce` preserves the provenance of its argument. In particular it must not take the
    ///   pointer through a reference such as `&dyn Trait`: the result would have the same
    ///   address, and so pass the debug assertion in this function, but not the provenance
    ///   needed to write to and deallocate the object.
    #[doc(hidden)]
    pub unsafe fn into_unsized<U>(
        this: Self,
        coerce: impl FnOnce(NonNull<T>) -> NonNull<U>,
    ) -> RefPtr<U>
    where
        T: BoxRecyclable,
        U: HasRefCount + BoxRecyclable + ?Sized,
    {
        let ptr = coerce(this.ptr);
        debug_assert!(core::ptr::addr_eq(ptr.as_ptr(), this.ptr.as_ptr()));
        // Check that `U::ref_count` resolves to the same `RefCounted` as `T::ref_count` before
        // giving up `this`. For unsized `U` this is guaranteed by `U: BoxRecyclable`, and for
        // sized `U` it catches higher-ranked subtyping coercions (e.g. `for<'a> fn(&'a ())` to
        // `fn(&'static ())`) where Rust coherence permits distinct `HasRefCount` impls. If this
        // panics, `this` is still owned and drops cleanly via `T`.
        // SAFETY: `this` still holds a live reference to the object with no aliasing `&mut`, and
        // by the caller's guarantee `ptr` is `this.ptr` after a coercion of the whole pointer, so
        // `ptr` is properly aligned and points to a valid `U` (with valid metadata if unsized).
        assert!(
            core::ptr::eq(this.ref_count(), unsafe { ptr.as_ref() }.ref_count()),
            "RefPtr::into_unsized: U::ref_count returned a different RefCounted than T::ref_count",
        );
        core::mem::forget(this);
        // `ptr` takes over the reference that `this` held. By the caller's guarantee it is
        // `this.ptr` after a coercion: it has the same address and provenance, and metadata
        // describing the object. `T: BoxRecyclable` means the object is freed by dropping a
        // `kalloc::Box<T>`, so dropping a `kalloc::Box<U>`, which is what `U::recycle` does, is
        // equivalent. The assertion above ensures `U::ref_count` returns the same `RefCounted` as
        // `T::ref_count`.
        RefPtr { ptr }
    }

    /// Casts this `RefPtr` to point to a different type without modifying the ref count.
    ///
    /// # Safety
    ///
    /// The returned `RefPtr<U>` must meet the requirements of `RefPtr::from_raw` for `U`;
    /// `self` being a valid `RefPtr<T>` does not imply them. The caller must ensure that:
    /// - The object pointed to by this `RefPtr` is properly aligned for `U` (its address is a
    ///   multiple of `align_of::<U>()`) and is valid to treat as an instance of `U` for as long
    ///   as the returned `RefPtr<U>` or any clone of it exists, including while remaining
    ///   `RefPtr<T>` clones access the same object as a `T`.
    /// - The pointer held by this `RefPtr` has provenance to read, write, and deallocate the
    ///   whole allocation of the object, as `RefPtr::from_raw` requires, and that allocation
    ///   contains the whole `U`. Provenance over the `T` alone, as a pointer derived from a
    ///   `&T` has, is not enough.
    /// - No `&mut` reference aliases any byte of the `U`, and no byte of it outside of an
    ///   `UnsafeCell` is written to, for as long as the returned `RefPtr<U>` or any clone of it
    ///   exists. This includes the bytes of the `U` that lie beyond the end of the `T`, which
    ///   the existence of a `RefPtr<T>` says nothing about.
    /// - `U::ref_count` returns the same `RefCounted` as `T::ref_count` for the object.
    /// - `U::recycle` is a correct way to deallocate the object.
    /// - The object, not `T`, justifies what `U` says about threads; the returned `RefPtr<U>` is
    ///   `Send` and `Sync` exactly when `U` is both:
    ///   - If `U` is not `Send`, this is called on the thread that owns/allocated the object,
    ///     because the last `RefPtr<U>` calls `U::recycle` on this thread; see
    ///     `Recyclable::recycle`. That `self` could be sent here, as it can be if `T` is
    ///     `Send + Sync`, does not make this the owning thread.
    ///   - If `U` is not `Sync`, no other thread accesses the object while the returned
    ///     `RefPtr<U>` or any clone of it exists, not even as a `T` through a remaining
    ///     `RefPtr<T>`.
    ///   - If `U` is `Send + Sync` and `T` is not, the object is in fact sound to access by
    ///     shared reference from several threads at once, as a `U` and through remaining
    ///     `RefPtr<T>` clones as a `T`, and to destroy and free with `U::recycle` on any
    ///     thread: unlike `self`, the returned `RefPtr<U>` can be sent to and shared with
    ///     other threads.
    pub unsafe fn cast<U>(self) -> RefPtr<U>
    where
        U: HasRefCount + Recyclable,
    {
        let ptr = self.ptr.cast::<U>();
        core::mem::forget(self);
        RefPtr { ptr }
    }

    /// Use the given pin-initializer to pin-initialize a `T` inside of a new `RefPtr`.
    #[inline]
    pub fn try_pin_init<E>(init: impl PinInit<T, E>) -> Result<Self, E>
    where
        T: UninitRecyclable,
        E: From<AllocError>,
    {
        let ptr = T::allocate_uninit()?;
        let guard = UninitRefGuard { ptr };
        let slot = guard.ptr.as_ptr() as *mut T;
        // SAFETY: `slot` is valid and will not be moved.
        unsafe { init.__pinned_init(slot)? };
        // SAFETY: The object is now initialized, and no `RefPtr` to it exists.
        unsafe { (*slot).ref_count().adopt() };
        let initialized_ptr = guard.ptr.cast::<T>();
        core::mem::forget(guard);
        let initialized_ref = RefPtr { ptr: initialized_ptr };
        Ok(initialized_ref)
    }

    /// Use the given initializer to in-place initialize a `T` inside of a new `RefPtr`.
    #[inline]
    pub fn try_init<E>(init: impl Init<T, E>) -> Result<Self, E>
    where
        T: UninitRecyclable,
        E: From<AllocError>,
    {
        let ptr = T::allocate_uninit()?;
        let guard = UninitRefGuard { ptr };
        let slot = guard.ptr.as_ptr() as *mut T;
        // SAFETY: `slot` is valid.
        unsafe { init.__init(slot)? };
        // SAFETY: The object is now initialized, and no `RefPtr` to it exists.
        unsafe { (*slot).ref_count().adopt() };
        let initialized_ptr = guard.ptr.cast::<T>();
        core::mem::forget(guard);
        Ok(RefPtr { ptr: initialized_ptr })
    }

    /// Use the given pin-initializer to pin-initialize a `T` inside of a new `RefPtr`.
    #[inline]
    pub fn pin_init(init: impl PinInit<T, core::convert::Infallible>) -> Result<Self, AllocError>
    where
        T: UninitRecyclable,
    {
        let init = unsafe {
            ::pin_init::pin_init_from_closure(|slot| {
                init.__pinned_init(slot).map_err(|i| match i {})
            })
        };
        Self::try_pin_init(init)
    }

    /// Use the given initializer to in-place initialize a `T` inside of a new `RefPtr`.
    #[inline]
    pub fn init(init: impl Init<T, core::convert::Infallible>) -> Result<Self, AllocError>
    where
        T: UninitRecyclable,
    {
        let init = unsafe {
            ::pin_init::init_from_closure(|slot| init.__init(slot).map_err(|i| match i {}))
        };
        Self::try_init(init)
    }

    /// Manually increments the reference count of `target`.
    ///
    /// Every call to `add_ref` should be balanced by a subsequent drop of a
    /// `RefPtr` (e.g. constructed via `RefPtr::from_raw`), otherwise memory will
    /// be leaked. It is safe to leak memory in Rust.
    #[inline]
    pub fn add_ref(target: &T) {
        target.ref_count().add_ref();
    }

    /// Constructs a `RefPtr` from a reference by incrementing its ref count.
    ///
    /// Only available for sized `T`, see the type documentation.
    #[inline]
    pub fn from_ref(target: &T) -> Self
    where
        T: Sized,
    {
        target.ref_count().add_ref();
        RefPtr { ptr: NonNull::from(target) }
    }
}

impl<T: HasRefCount + Recyclable + HasRefCountUpgradeable> RefPtr<T> {
    /// Constructs a RefPtr from a raw T* which is being held alive by RefPtr
    /// with the caveat that the existing RefPtr might be in the process of
    /// destructing the T object. When the T object is in the destructor, the
    /// resulting RefPtr is null, otherwise the resulting RefPtr points to T*
    /// with the updated reference count.
    ///
    /// The only way for this to be a valid pattern is that the call is made
    /// while holding some lock and that the same lock also is used to protect the
    /// value of T* .
    ///
    /// This pattern is needed in collaborating objects which cannot hold a
    /// RefPtr to each other because it would cause a reference cycle. Instead
    /// there is a raw pointer from one to the other and a RefPtr in the
    /// other direction. When needed the raw pointer can be upgraded via
    /// make_ref_ptr_upgrade_from_raw and operated outside the lock.
    ///
    /// # Safety
    ///
    /// - The caller must ensure that `ptr` is valid.
    /// - `ptr` must have been allocated in such a way that calling `T::recycle(ptr)` is a
    ///   correct way to deallocate the pointer.
    /// - Caller must hold a lock or otherwise know that `ptr` lives for the duration of this
    ///   method.
    pub unsafe fn make_ref_ptr_upgrade_from_raw(ptr: *const T) -> Option<Self> {
        // SAFETY: The caller must ensure that ptr is valid.
        unsafe {
            if !ptr.as_ref_unchecked().ref_count().add_ref_maybe_in_destructor() {
                None
            } else {
                Some(Self::from_raw(ptr))
            }
        }
    }
}

impl<T: HasRefCount + Recyclable + ?Sized> Deref for RefPtr<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: By `RefPtr`'s invariant (see `from_raw`), `self.ptr` is non-null, properly
        // aligned, and points to a live, initialized `T` (with valid metadata if `T` is unsized)
        // for the lifetime of `self`, and no `&mut T` exists while a `RefPtr` holds a reference
        // to it.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: HasRefCount + Recyclable + ?Sized> Clone for RefPtr<T> {
    #[inline]
    fn clone(&self) -> Self {
        self.deref().ref_count().add_ref();
        RefPtr { ptr: self.ptr }
    }
}

impl<T: HasRefCount + Recyclable + ?Sized> Drop for RefPtr<T> {
    #[inline]
    fn drop(&mut self) {
        let ref_count = core::ptr::from_ref(self.deref().ref_count());
        // SAFETY: `self` owns one logical reference to the pointee and is being dropped.
        // `ref_count` is non-null, properly aligned, and points to a live, initialized
        // `RefCounted` until the atomic decrement completes, and `self` does not access the
        // pointee again unless `release_raw()` returns `true` (granting unique ownership to
        // recycle it below).
        if unsafe { RefCounted::release_raw(ref_count) } {
            core::hint::cold_path();
            // SAFETY: The preconditions of `Recyclable::recycle` hold:
            // - By the invariant of `RefPtr` (see `from_raw`), which `into_unsized` and `cast`
            //   maintain for the `RefPtr` they return, `self.ptr` is properly aligned and points
            //   to a valid, fully-initialized `T`. `release_raw` returned true, so this was the
            //   last reference to the object: no other `RefPtr` to it is left, of any type, as
            //   they all share one `RefCounted`. `release_raw` decrements the count with
            //   `Ordering::Release` and, when it reaches zero, issues an `Ordering::Acquire`
            //   fence, so every access to the object that another thread made before releasing
            //   its reference happens-before this point and cannot race with `T::recycle`.
            // - By the same invariant, the object was allocated compatibly with `T::recycle`,
            //   and the metadata of `self.ptr` describes it if `T` is unsized.
            // - By the same invariant, `self.ptr` has provenance to read, write, and deallocate
            //   the whole allocation.
            // - If `T` is `!Send`, `RefPtr<T>` is neither `Send` nor `Sync`, so `self` was made,
            //   or cloned from a `RefPtr<T>` that was made, on this thread. The allocating
            //   constructors run on the thread that allocates the object, and `from_raw`,
            //   `adopt_raw`, `try_from_raw` and `cast` require a `RefPtr` to a `!Send` type to
            //   be made on the thread that owns/allocated the object. `into_unsized`, and so
            //   `unsize_ref_ptr!`, does not: safe code can send a `RefPtr` to a `Send + Sync`
            //   object to another thread and unsize it there to a `dyn Trait` that is `!Send`.
            //   But `into_unsized` requires `T: BoxRecyclable`, and the `RefPtr` it converts
            //   either is to a `!Send` type, and so is covered by this same argument, or is to
            //   a `Send` type, which only a `Send` concrete object coerces to.
            //   `Recyclable::recycle` exempts exactly that case, a `BoxRecyclable` type with a
            //   `Send` concrete object, from this requirement.
            // - `self.ptr` is not used again.
            // Note: pre-existing `from_ref` and `make_ref_ptr_upgrade_from_raw` do not yet
            // establish the provenance and thread-confinement parts of this invariant on their
            // own.
            unsafe {
                T::recycle(self.ptr);
            }
        }
    }
}

impl<T: HasRefCount + Recyclable + ?Sized> PartialEq for RefPtr<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        RefPtr::ptr_eq(self, other)
    }
}

impl<T: HasRefCount + Recyclable + ?Sized> Eq for RefPtr<T> {}

// SAFETY: A `RefPtr<T>` is a shared owner of a `T`, like `Arc<T>`. Sending one to another thread
// lets that thread access the `T` by shared reference while clones remain elsewhere, which needs
// `T: Sync`, and drop the last reference, which drops the `T` there, needing `T: Send`, and
// calls `T::recycle` there, which `Recyclable` requires to be sound for a `Send` type. The
// reference count is atomic.
unsafe impl<T: HasRefCount + Recyclable + Send + Sync + ?Sized> Send for RefPtr<T> {}
// SAFETY: A `&RefPtr<T>` can be cloned into a `RefPtr<T>` on the thread it was shared with, so
// sharing one needs what sending one does; see the `Send` implementation above.
unsafe impl<T: HasRefCount + Recyclable + Send + Sync + ?Sized> Sync for RefPtr<T> {}

struct UninitRefGuard<T: UninitRecyclable> {
    ptr: NonNull<MaybeUninit<T>>,
}

impl<T: UninitRecyclable> Drop for UninitRefGuard<T> {
    fn drop(&mut self) {
        unsafe {
            T::recycle_uninit(self.ptr);
        }
    }
}

/// Macro to construct a RefPtr, automatically populating the ref_count field.
#[macro_export]
macro_rules! make_ref_counted {
    ($ty:ident { $($field:ident : $val:expr),* $(,)? }) => {
        // SAFETY: The macro creates a new object with a ref count of 1.
        unsafe {
            $crate::RefPtr::try_new($ty {
                ref_count: $crate::RefCounted::new(),
                __fbl_ref_counted_guard: (),
                $($field : $val),*
            })
        }
    };
}

/// Macro to construct a RefPtr with pin-initialization, automatically populating the ref_count
/// field.
///
/// The type is given as a path, e.g. `Self`, `Foo` or `module::Foo::<T>`. As with `pin_init!`,
/// generic arguments need a turbofish.
///
/// Like `pin_init!`, the initializer may be prefixed with `&this in` to bind `this` to a
/// `NonNull<Self>` pointing at the object being initialized, for use in the field
/// initializers.
///
/// The initializer runs before the reference count of the object is adopted, so while it runs
/// `this` may only be stored or used to compute addresses. Until this macro has returned the
/// `RefPtr`, `this` must not be used to reach the reference count (e.g. with `RefPtr::add_ref`
/// and `RefPtr::from_raw`), and it must not be published to anything that could do so, such as
/// another thread, a callback or a registry. This also applies to a trailing `_: { ... }`
/// block. Taking a reference early panics in debug builds; in release builds the adoption then
/// overwrites the count, which leads to a use-after-free or a double free.
///
/// Once this macro has returned the `RefPtr`, `this` may be dereferenced for as long as the
/// object is alive. To also dereference it, or a pointer derived from it, while the object is
/// being destroyed (in its `PinnedDrop::drop`, or in the `Drop` of one of its fields, e.g. to
/// read a sibling field), the type must be `!Unpin`. `#[pin_data]` implements `Unpin` for a
/// type unless one of its `#[pin]` fields is `!Unpin`, so a type without such a field needs
/// one, e.g. `#[pin] _pin: core::marker::PhantomPinned`. Destroying the object creates
/// `&mut Self` references to it: in its drop glue, as the receiver of `PinnedDrop::drop`, and
/// in `kalloc::Box::drop` if the type derives `Recyclable`. For an `Unpin` type these assert
/// unique access to the whole object, so reaching it through `this` while one of them is live
/// is undefined behavior; the compiler makes no such assumption for a `!Unpin` type. Either way,
/// `this` must not be used to access a field while a `&mut` to that field is live, such as the
/// `&mut self` of that field's own `Drop::drop`. A field whose `Drop` reads a sibling through
/// `this` must be declared before that sibling and initialized after it: destruction drops fields
/// in declaration order, and a failing or panicking initializer drops only the fields initialized
/// so far.
#[macro_export]
macro_rules! pin_make_ref_counted {
    ($(&$this:ident in)? $ty:path { $($field:tt)* }) => {
        $crate::RefPtr::pin_init($crate::pin_init::pin_init!($(&$this in)? $ty {
            ref_count: $crate::RefCounted::new(),
            __fbl_ref_counted_guard: (),
            $($field)*
        }))
    };
}

/// Macro to construct a RefPtr with fallible pin-initialization, automatically populating the
/// ref_count field.
///
/// Accepts the same syntax as `pin_make_ref_counted!`, including a path for the type and
/// `&this in`. The error type of the initializer defaults to `AllocError`; as with `pin_init!`,
/// append `? Error` after the closing brace to use another one, which must implement
/// `From<AllocError>`.
///
/// The warnings about `this` on `pin_make_ref_counted!` apply here as well, including that the
/// type must be `!Unpin` (e.g. through a `#[pin] _pin: core::marker::PhantomPinned` field) for
/// `this` to be dereferenced while the object is being destroyed. In addition, if the
/// initializer fails, the fields initialized so far are dropped and the allocation is freed
/// without running the `Drop` or `PinnedDrop` implementation of the object, so a `this` that
/// was published by then is left dangling.
#[macro_export]
macro_rules! try_pin_make_ref_counted {
    ($(&$this:ident in)? $ty:path { $($field:tt)* } $(? $err:ty)?) => {
        $crate::RefPtr::try_pin_init($crate::pin_init::pin_init!(
            #[default_error($crate::__AllocError)]
            $(&$this in)? $ty {
                ref_count: $crate::RefCounted::new(),
                __fbl_ref_counted_guard: (),
                $($field)*
            } $(? $err)?
        ))
    };
}

/// Converts a `RefPtr<T>` into a `RefPtr<U>` to the same object without modifying the ref count,
/// where `U` is an unsized form of `T`: typically `dyn Trait` for a `T: Trait`, or
/// `dyn Supertrait` for a `dyn Trait`.
///
/// This is the safe way, and the only supported one, to unsize a `RefPtr`. `T` must unsize to
/// `U` (or be `U`, which leaves the `RefPtr` as it is), both must be `BoxRecyclable` and `U`
/// must be `HasRefCount`; anything else fails to compile. The object is later freed by
/// `U::recycle`, which `BoxRecyclable` guarantees to be equivalent to `T::recycle`. The result
/// can be converted back with `RefPtr::cast`.
///
/// The target type is either inferred from how the result is used or given as a second
/// argument:
///
/// ```ignore
/// let ptr: RefPtr<dyn Trait> = fbl::unsize_ref_ptr!(ptr);
/// let ptr = fbl::unsize_ref_ptr!(ptr, dyn Trait);
/// ```
#[macro_export]
macro_rules! unsize_ref_ptr {
    ($ptr:expr $(,)?) => {{
        // Evaluate `$ptr` outside of the `unsafe` block below.
        let ptr = $ptr;
        // SAFETY: `NonNull` is not a primitive pointer type, so the only cast that `as` accepts
        // from `NonNull<T>` to `NonNull<U>` is a coercion, which leaves the pointer unchanged,
        // adjusts lifetimes or higher-ranked binders by subtyping, unsizes it, or does several of
        // these. Either way the compiler keeps the address and the provenance of the pointer and
        // gives it metadata that describes the object, as `RefPtr::into_unsized` requires. The
        // cast, unlike `|p| p`, lets `U` be inferred from the use of the result. `unused_unsafe`
        // is allowed for uses of this macro inside of an `unsafe` block.
        #[allow(trivial_casts, unused_unsafe)]
        unsafe {
            $crate::RefPtr::into_unsized(ptr, |p| p as _)
        }
    }};
    ($ptr:expr, $ty:ty $(,)?) => {{
        // `$ty` only annotates the result, so it stays outside of the `unsafe` block too.
        let ptr: $crate::RefPtr<$ty> = $crate::unsize_ref_ptr!($ptr);
        ptr
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use core::marker::PhantomPinned;
    use core::pin::Pin;
    use core::ptr::null;
    use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    extern crate alloc;
    extern crate std;
    use alloc::sync::Arc;
    use std::sync::{Barrier, Mutex};
    use std::thread;

    #[unsafe(no_mangle)]
    pub extern "C" fn rust_recycle_test_rust_ref_counted(ptr: *mut c_void) {
        unsafe { TestRustRefCounted::recycle_ffi(ptr) }
    }

    unsafe extern "C" {
        fn test_import_rust_ref_counted(ptr: *mut c_void);
    }

    #[fbl::ref_counted]
    #[pin_init::pin_data(PinnedDrop)]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    pub struct TestRustRefCounted {
        destroyed: Arc<AtomicBool>,
    }

    ::zr::static_assert!(core::mem::size_of::<RefPtr<TestRustRefCounted>>() == 8);
    ::zr::static_assert!(core::mem::align_of::<RefPtr<TestRustRefCounted>>() == 8);
    ::zr::static_assert!(core::mem::size_of::<Option<RefPtr<TestRustRefCounted>>>() == 8);
    ::zr::static_assert!(core::mem::align_of::<Option<RefPtr<TestRustRefCounted>>>() == 8);

    #[pin_init::pinned_drop]
    impl pin_init::PinnedDrop for TestRustRefCounted {
        fn drop(self: Pin<&mut Self>) {
            self.destroyed.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_rust_drops_reference() {
        let destroyed = Arc::new(AtomicBool::new(false));
        {
            let ref_ptr =
                make_ref_counted!(TestRustRefCounted { destroyed: destroyed.clone() }).unwrap();
            assert!(!destroyed.load(Ordering::Relaxed));
            let ref_ptr_clone = ref_ptr.clone();
            drop(ref_ptr_clone);
            assert!(!destroyed.load(Ordering::Relaxed));
        } // Drop ref_ptr -> count becomes 0 -> calls destroy -> triggers Drop trait!

        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    #[cfg_attr(miri, ignore = "miri does not support calling foreign functions")]
    fn test_cpp_drops_reference() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let ref_ptr =
            make_ref_counted!(TestRustRefCounted { destroyed: destroyed.clone() }).unwrap();
        let raw_ptr = RefPtr::into_raw(ref_ptr);

        unsafe {
            assert!(!destroyed.load(Ordering::Relaxed));
            // Pass to C++!
            test_import_rust_ref_counted(raw_ptr as *const TestRustRefCounted as *mut c_void);
            // C++ should have acquired reference and released it!
            // And since count was 1, it should have dropped it!
            assert!(destroyed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn test_ref_ptr_compare() {
        let destroyed1 = Arc::new(AtomicBool::new(false));
        let destroyed2 = Arc::new(AtomicBool::new(false));
        let ptr1 = make_ref_counted!(TestRustRefCounted { destroyed: destroyed1.clone() }).unwrap();
        let ptr2 = make_ref_counted!(TestRustRefCounted { destroyed: destroyed2.clone() }).unwrap();
        let ptr1_clone = ptr1.clone();

        assert!(ptr1 == ptr1);
        assert!(ptr1 != ptr2);
        assert!(ptr1 == ptr1_clone);
    }

    #[test]
    fn test_rust_pin_init() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let destroyed_clone = destroyed.clone();
        {
            let ref_ptr =
                pin_make_ref_counted!(TestRustRefCounted { destroyed: destroyed_clone }).unwrap();
            assert!(!destroyed.load(Ordering::Relaxed));
            let ref_ptr_clone = ref_ptr.clone();
            drop(ref_ptr_clone);
            assert!(!destroyed.load(Ordering::Relaxed));
        } // Drop ref_ptr
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[fbl::ref_counted]
    #[pin_init::pin_data]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct FallibleInit {
        value: i32,
    }

    #[test]
    fn test_rust_try_pin_init_fail() {
        let init = unsafe {
            ::pin_init::pin_init_from_closure(
                |_slot: *mut FallibleInit| -> Result<(), AllocError> { Err(AllocError) },
            )
        };
        let res = RefPtr::try_pin_init(init);
        assert!(res.is_err());
    }

    #[test]
    fn test_null_try_from() {
        let maybe_ref_ptr = unsafe { RefPtr::try_from_raw(null::<TestRustRefCounted>()) };
        assert!(maybe_ref_ptr.is_none());
    }

    #[test]
    fn test_add_ref() {
        let destroyed = Arc::new(AtomicBool::new(false));
        {
            let ref_ptr =
                make_ref_counted!(TestRustRefCounted { destroyed: destroyed.clone() }).unwrap();
            assert!(!destroyed.load(Ordering::Relaxed));
            RefPtr::add_ref(&*ref_ptr);
            let ref_ptr2 = unsafe { RefPtr::from_raw(RefPtr::as_ptr(&ref_ptr)) };
            drop(ref_ptr);
            assert!(!destroyed.load(Ordering::Relaxed));
            drop(ref_ptr2);
            assert!(destroyed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn test_from_ref() {
        let destroyed = Arc::new(AtomicBool::new(false));
        {
            let ref_ptr =
                make_ref_counted!(TestRustRefCounted { destroyed: destroyed.clone() }).unwrap();
            assert!(!destroyed.load(Ordering::Relaxed));
            let ref_ptr2 = RefPtr::from_ref(&*ref_ptr);
            assert!(ref_ptr == ref_ptr2);
            drop(ref_ptr);
            assert!(!destroyed.load(Ordering::Relaxed));
            drop(ref_ptr2);
            assert!(destroyed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn test_adopt_raw() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let ptr = TestRustRefCounted::allocate(TestRustRefCounted {
            ref_count: crate::RefCounted::new(),
            __fbl_ref_counted_guard: (),
            destroyed: destroyed.clone(),
        })
        .unwrap();

        {
            // SAFETY: `ptr` was freshly allocated by `TestRustRefCounted::allocate` and has not
            // been adopted yet.
            let ref_ptr = unsafe { RefPtr::adopt_raw(ptr.as_ptr()) };
            assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
            assert!(!destroyed.load(Ordering::Relaxed));
        }

        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[fbl::ref_counted]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct RawUpgradeTester {
        mutex: Arc<Mutex<()>>,
        destroying: Arc<AtomicBool>,
        destroying_barrier: Option<Arc<Barrier>>,
    }

    impl HasRefCountUpgradeable for RawUpgradeTester {}

    impl Drop for RawUpgradeTester {
        fn drop(&mut self) {
            self.destroying.store(true, Ordering::SeqCst);
            if let Some(barrier) = &self.destroying_barrier {
                barrier.wait();
            }
            let _guard = self.mutex.lock().unwrap();
        }
    }

    #[test]
    fn test_upgrade_fail() {
        let mutex = Arc::new(Mutex::new(()));
        let destroying = Arc::new(AtomicBool::new(false));
        let destroying_barrier = Arc::new(Barrier::new(2));

        let ref_ptr = make_ref_counted!(RawUpgradeTester {
            mutex: mutex.clone(),
            destroying: destroying.clone(),
            destroying_barrier: Some(destroying_barrier.clone()),
        })
        .unwrap();
        let raw = RefPtr::as_ptr(&ref_ptr);

        let handle = {
            let _guard = mutex.lock().unwrap();
            let handle = thread::spawn(move || {
                // Dropping `ref_ptr` will call the destructor, which we expect to
                // block because `test_upgrade_fail` is holding the mutex.
                drop(ref_ptr);
            });

            // Wait until the thread is in the destructor.
            destroying_barrier.wait();
            assert!(destroying.load(Ordering::SeqCst));

            // The RawUpgradeTester must be blocked in the destructor, the upgrade will fail.
            // SAFETY: `raw` is valid because the destructor is blocked on `mutex`.
            let upgrade1 = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(raw) };
            assert!(upgrade1.is_none());

            // Verify that the previous upgrade attempt did not change the refcount.
            // SAFETY: `raw` is valid because the destructor is blocked on `mutex`.
            let upgrade2 = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(raw) };
            assert!(upgrade2.is_none());

            handle
        };

        handle.join().unwrap();
    }

    trait TestDyn: HasRefCount + Send + Sync {
        fn value(&self) -> i32;
    }

    // SAFETY: `recycle` drops a `kalloc::Box<Self>`, which is sound on any thread; its caller
    // guarantees that the object was allocated as one.
    unsafe impl Recyclable for dyn TestDyn {
        unsafe fn recycle(ptr: NonNull<Self>) {
            // SAFETY: See above; the caller guarantees this is the last reference.
            let _ = unsafe { kalloc::Box::from_non_null(ptr) };
        }
    }

    // SAFETY: `recycle` above drops a `kalloc::Box<Self>` and does nothing else, so it only
    // accepts objects allocated as one. `HasRefCount` is a supertrait of `TestDyn`, so
    // `<dyn TestDyn>::ref_count` dispatches to the `ref_count` of the concrete type.
    unsafe impl BoxRecyclable for dyn TestDyn {}

    #[fbl::ref_counted]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct TestDynSmall {
        destroyed: Arc<AtomicBool>,
        value: i32,
    }

    impl TestDyn for TestDynSmall {
        fn value(&self) -> i32 {
            self.value
        }
    }

    impl Drop for TestDynSmall {
        fn drop(&mut self) {
            self.destroyed.store(true, Ordering::Relaxed);
        }
    }

    #[fbl::ref_counted]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct TestDynLarge {
        destroyed: Arc<AtomicBool>,
        pad: [u64; 16],
        value: i32,
    }

    impl TestDyn for TestDynLarge {
        fn value(&self) -> i32 {
            self.value + self.pad.iter().sum::<u64>() as i32
        }
    }

    impl Drop for TestDynLarge {
        fn drop(&mut self) {
            self.destroyed.store(true, Ordering::Relaxed);
        }
    }

    trait TestDynSub: TestDyn {
        fn sub_value(&self) -> i32;
    }

    // SAFETY: As for `dyn TestDyn` above.
    unsafe impl Recyclable for dyn TestDynSub {
        unsafe fn recycle(ptr: NonNull<Self>) {
            // SAFETY: As for `dyn TestDyn` above.
            let _ = unsafe { kalloc::Box::from_non_null(ptr) };
        }
    }

    // SAFETY: As for `dyn TestDyn` above; `HasRefCount` is a supertrait of `TestDynSub` through
    // `TestDyn`.
    unsafe impl BoxRecyclable for dyn TestDynSub {}

    impl TestDynSub for TestDynSmall {
        fn sub_value(&self) -> i32 {
            -self.value
        }
    }

    /// Like `TestDyn`, but without the `Send + Sync` supertraits: `dyn TestDynLocal` is `!Send`
    /// and `!Sync` whatever the concrete type is.
    trait TestDynLocal: HasRefCount {
        fn local_value(&self) -> i32;
    }

    // SAFETY: `recycle` drops a `kalloc::Box<Self>`; its caller guarantees that the object was
    // allocated as one. `dyn TestDynLocal` is not `Send`, so `Recyclable` asks nothing more.
    unsafe impl Recyclable for dyn TestDynLocal {
        unsafe fn recycle(ptr: NonNull<Self>) {
            // SAFETY: As for `dyn TestDyn` above.
            let _ = unsafe { kalloc::Box::from_non_null(ptr) };
        }
    }

    // SAFETY: As for `dyn TestDyn` above; `HasRefCount` is a supertrait of `TestDynLocal`.
    unsafe impl BoxRecyclable for dyn TestDynLocal {}

    impl TestDynLocal for TestDynSmall {
        fn local_value(&self) -> i32 {
            self.value
        }
    }

    ::zr::static_assert!(core::mem::size_of::<RefPtr<dyn TestDyn>>() == 16);
    ::zr::static_assert!(core::mem::size_of::<Option<RefPtr<dyn TestDyn>>>() == 16);

    fn make_small(destroyed: &Arc<AtomicBool>, value: i32) -> RefPtr<dyn TestDyn> {
        let ref_ptr =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: value }).unwrap();
        // The target type is inferred from the return type.
        unsize_ref_ptr!(ref_ptr)
    }

    fn make_large(destroyed: &Arc<AtomicBool>, value: i32) -> RefPtr<dyn TestDyn> {
        let ref_ptr = make_ref_counted!(TestDynLarge {
            destroyed: destroyed.clone(),
            pad: [1; 16],
            value: value
        })
        .unwrap();
        // The target type is given explicitly.
        unsize_ref_ptr!(ref_ptr, dyn TestDyn)
    }

    #[test]
    fn test_dyn_into_unsized_and_cast() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 9 }).unwrap();
        let addr = RefPtr::as_ptr(&small);

        // SAFETY: `|p| p` only applies the unsizing coercion.
        let dyn_ptr = unsafe { RefPtr::into_unsized::<dyn TestDyn>(small, |p| p) };
        assert!(core::ptr::addr_eq(RefPtr::as_ptr(&dyn_ptr), addr));
        assert_eq!(dyn_ptr.value(), 9);
        assert_eq!(dyn_ptr.ref_count().ref_count_debug(), 1);

        let dyn_clone = dyn_ptr.clone();
        // SAFETY: `dyn_ptr` was unsized from a `RefPtr<TestDynSmall>` above, so the object is a
        // `TestDynSmall`, with the alignment and provenance of that pointer, whose ref count and
        // allocation `TestDynSmall` handles. `dyn TestDyn` and `TestDynSmall` are both
        // `Send + Sync`.
        let small = unsafe { dyn_ptr.cast::<TestDynSmall>() };
        assert_eq!(RefPtr::as_ptr(&small), addr);
        assert_eq!(small.value, 9);
        assert_eq!(small.ref_count().ref_count_debug(), 2);

        drop(dyn_clone);
        assert!(!destroyed.load(Ordering::Relaxed));
        drop(small);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_unsize_ref_ptr() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 9 }).unwrap();
        let addr = RefPtr::as_ptr(&small);

        let inferred: RefPtr<dyn TestDyn> = unsize_ref_ptr!(small.clone());
        let explicit = unsize_ref_ptr!(small, dyn TestDyn);
        for dyn_ptr in [&inferred, &explicit] {
            assert!(core::ptr::addr_eq(RefPtr::as_ptr(dyn_ptr), addr));
            assert_eq!(dyn_ptr.value(), 9);
        }
        assert_eq!(inferred.ref_count().ref_count_debug(), 2);

        drop(inferred);
        assert!(!destroyed.load(Ordering::Relaxed));
        drop(explicit);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    #[deny(unused_unsafe)]
    fn test_unsize_ref_ptr_in_unsafe_block() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 2 }).unwrap();

        // The `unsafe` block inside of `unsize_ref_ptr!` must not trigger `unused_unsafe` when
        // the macro is used in an `unsafe` block. That block needs an unsafe operation of its
        // own: around the macro alone it would rightly be reported as unused itself.
        // SAFETY: `from_raw` takes back the reference that `into_raw` gave up, with its pointer.
        let dyn_ptr = unsafe {
            let small = RefPtr::from_raw(RefPtr::into_raw(small));
            unsize_ref_ptr!(small, dyn TestDyn)
        };
        assert_eq!(dyn_ptr.value(), 2);
        drop(dyn_ptr);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    #[deny(trivial_casts)]
    fn test_unsize_ref_ptr_identity() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 3 }).unwrap();
        let addr = RefPtr::as_ptr(&small);

        // With `U` the same type as `T`, sized or not, the cast in the macro is trivial. It must
        // not trigger `trivial_casts`, which is allowed by default and so denied here.
        let same: RefPtr<TestDynSmall> = unsize_ref_ptr!(small);
        assert_eq!(RefPtr::as_ptr(&same), addr);
        let dyn_ptr = unsize_ref_ptr!(same, dyn TestDyn);
        let same_dyn = unsize_ref_ptr!(dyn_ptr, dyn TestDyn);
        assert!(core::ptr::addr_eq(RefPtr::as_ptr(&same_dyn), addr));
        assert_eq!(same_dyn.value(), 3);
        assert_eq!(same_dyn.ref_count().ref_count_debug(), 1);

        drop(same_dyn);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_unsize_ref_ptr_not_send_on_other_thread() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 8 }).unwrap();

        // `TestDynSmall` is `Send + Sync`, so the `RefPtr` to it can move to another thread,
        // which unsizes it to a `RefPtr<dyn TestDynLocal>`. That one is `!Send`, although this
        // is not the thread that allocated the object, and its last clone recycles the object
        // here; `BoxRecyclable` makes that sound.
        thread::spawn(move || {
            let local: RefPtr<dyn TestDynLocal> = unsize_ref_ptr!(small);
            let clone = local.clone();
            drop(local);
            assert_eq!(clone.local_value(), 8);
        })
        .join()
        .unwrap();
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_dyn_upcast() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let small =
            make_ref_counted!(TestDynSmall { destroyed: destroyed.clone(), value: 6 }).unwrap();
        let addr = RefPtr::as_ptr(&small);
        let sub = unsize_ref_ptr!(small, dyn TestDynSub);
        assert_eq!(sub.sub_value(), -6);

        let inferred: RefPtr<dyn TestDyn> = unsize_ref_ptr!(sub.clone());
        let explicit = unsize_ref_ptr!(sub.clone(), dyn TestDyn);
        // SAFETY: `|p| p` only applies the unsizing coercion.
        let direct = unsafe { RefPtr::into_unsized::<dyn TestDyn>(sub, |p| p) };
        for upcast in [&inferred, &explicit, &direct] {
            assert!(core::ptr::addr_eq(RefPtr::as_ptr(upcast), addr));
            assert_eq!(upcast.value(), 6);
        }
        assert_eq!(direct.ref_count().ref_count_debug(), 3);

        drop(inferred);
        drop(explicit);
        assert!(!destroyed.load(Ordering::Relaxed));
        drop(direct);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_dyn_adopt_raw() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let ptr: NonNull<dyn TestDyn> = TestDynSmall::allocate(TestDynSmall {
            ref_count: crate::RefCounted::new(),
            __fbl_ref_counted_guard: (),
            destroyed: destroyed.clone(),
            value: 4,
        })
        .unwrap();

        // SAFETY: `ptr` is the pointer to a freshly allocated `TestDynSmall` that has not been
        // adopted and that nothing else can access, unsized. `TestDynSmall` is `BoxRecyclable`,
        // so `<dyn TestDyn>::recycle` can free it.
        let ref_ptr = unsafe { RefPtr::adopt_raw(ptr.as_ptr()) };
        assert_eq!(ref_ptr.value(), 4);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);

        let raw = RefPtr::into_raw(ref_ptr);
        assert!(!destroyed.load(Ordering::Relaxed));
        // SAFETY: `raw` carries the reference given up by `into_raw` above.
        let ref_ptr = unsafe { RefPtr::try_from_raw(raw) }.expect("pointer is not null");
        assert!(core::ptr::addr_eq(RefPtr::as_ptr(&ref_ptr), ptr.as_ptr()));
        assert_eq!(ref_ptr.value(), 4);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);

        drop(ref_ptr);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_dyn_drops_reference() {
        for (make, expected) in [
            (make_small as fn(&Arc<AtomicBool>, i32) -> RefPtr<dyn TestDyn>, 3),
            (make_large, 3 + 16),
        ] {
            let destroyed = Arc::new(AtomicBool::new(false));
            let ref_ptr = make(&destroyed, 3);
            assert_eq!(ref_ptr.value(), expected);
            let ref_ptr_clone = ref_ptr.clone();
            assert_eq!(ref_ptr.ref_count().ref_count_debug(), 2);
            drop(ref_ptr_clone);
            assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
            assert!(!destroyed.load(Ordering::Relaxed));
            drop(ref_ptr);
            assert!(destroyed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn test_dyn_ptr_eq() {
        let destroyed1 = Arc::new(AtomicBool::new(false));
        let destroyed2 = Arc::new(AtomicBool::new(false));
        {
            let a = make_small(&destroyed1, 1);
            let a_clone = a.clone();
            RefPtr::add_ref(&*a);
            // SAFETY: `add_ref` above acquired the reference that `a_from_raw` owns, and the
            // pointer is the one that `a` holds.
            let a_from_raw = unsafe { RefPtr::from_raw(RefPtr::as_ptr(&a)) };
            let b = make_large(&destroyed2, 1);

            assert!(a == a_clone);
            assert!(a == a_from_raw);
            assert!(RefPtr::ptr_eq(&a_clone, &a_from_raw));
            assert!(a != b);
            assert_eq!(a.ref_count().ref_count_debug(), 3);
            assert!(!destroyed1.load(Ordering::Relaxed));
            assert!(!destroyed2.load(Ordering::Relaxed));
        }
        assert!(destroyed1.load(Ordering::Relaxed));
        assert!(destroyed2.load(Ordering::Relaxed));
    }

    #[test]
    fn test_dyn_raw_round_trip() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let ref_ptr = make_small(&destroyed, 5);
        let raw = RefPtr::into_raw(ref_ptr);
        assert!(!destroyed.load(Ordering::Relaxed));
        // SAFETY: `raw` carries the reference given up by `into_raw` above.
        let ref_ptr = unsafe { RefPtr::from_raw(raw) };
        assert_eq!(ref_ptr.value(), 5);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
        drop(ref_ptr);
        assert!(destroyed.load(Ordering::Relaxed));

        // SAFETY: The pointer is null.
        let maybe_ref_ptr =
            unsafe { RefPtr::try_from_raw(null::<TestDynSmall>() as *const dyn TestDyn) };
        assert!(maybe_ref_ptr.is_none());
    }

    #[test]
    fn test_dyn_send_sync() {
        fn is_send_sync<T: Send + Sync>() {}
        is_send_sync::<RefPtr<dyn TestDyn>>();
    }

    const CLONE_DROP_THREADS: usize = 8;

    /// Spawns a thread that waits on `barrier`, repeatedly clones `ptr`, reads the payload of
    /// the object through the clone and drops the clone, and finally drops `ptr`.
    fn spawn_clone_drop<T>(
        ptr: RefPtr<T>,
        expected: i32,
        barrier: Arc<Barrier>,
    ) -> thread::JoinHandle<()>
    where
        T: TestDyn + Recyclable + ?Sized + 'static,
    {
        thread::spawn(move || {
            barrier.wait();
            for _ in 0..1000 {
                let clone = ptr.clone();
                // This thread holds the references of `ptr` and `clone`.
                assert!(clone.ref_count().ref_count_debug() >= 2);
                // This read races with the destructor if another thread recycles the object
                // while this thread still holds references.
                assert_eq!(clone.value(), expected);
            }
        })
    }

    /// Starts the threads made by `spawn_clone_drop` and waits for them to finish.
    fn start_and_join(barrier: &Barrier, handles: [thread::JoinHandle<()>; CLONE_DROP_THREADS]) {
        barrier.wait();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_dyn_concurrent_clone_drop() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let ptr = make_small(&destroyed, 1);
        let barrier = Arc::new(Barrier::new(CLONE_DROP_THREADS + 1));
        let handles = core::array::from_fn(|_| spawn_clone_drop(ptr.clone(), 1, barrier.clone()));
        // Drop this thread's reference before the others start, so that one of them drops the
        // last reference and recycles the object.
        drop(ptr);
        start_and_join(&barrier, handles);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    #[test]
    fn test_mixed_concurrent_clone_drop() {
        let destroyed = Arc::new(AtomicBool::new(false));
        let large = make_ref_counted!(TestDynLarge {
            destroyed: destroyed.clone(),
            pad: [1; 16],
            value: 1
        })
        .unwrap();
        let barrier = Arc::new(Barrier::new(CLONE_DROP_THREADS + 1));
        // Half of the threads reach the object through a `RefPtr<TestDynLarge>` and the other
        // half through a `RefPtr<dyn TestDyn>`.
        let handles = core::array::from_fn(|i| {
            if i % 2 == 0 {
                spawn_clone_drop(large.clone(), 17, barrier.clone())
            } else {
                spawn_clone_drop(unsize_ref_ptr!(large.clone(), dyn TestDyn), 17, barrier.clone())
            }
        });
        drop(large);
        start_and_join(&barrier, handles);
        assert!(destroyed.load(Ordering::Relaxed));
    }

    /// A field of `SelfPointer` whose `Drop` reads a sibling field through the `this` pointer.
    struct SiblingReader {
        owner: NonNull<SelfPointer>,
        saw: Arc<AtomicI32>,
    }

    impl Drop for SiblingReader {
        fn drop(&mut self) {
            // SAFETY: `owner` points to the `SelfPointer` that this is a field of, which is
            // being destroyed. Its `value` is still initialized, and `SelfPointer` is `!Unpin`,
            // so no live `&mut` asserts unique access to it. Only `value` is accessed, not
            // `*owner` as a whole, which contains `*self`.
            let value = unsafe { (*self.owner.as_ptr()).value };
            self.saw.store(value, Ordering::Relaxed);
        }
    }

    #[fbl::ref_counted]
    #[pin_init::pin_data(PinnedDrop)]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct SelfPointer {
        /// Declared, and so dropped, before `value`, which its `Drop` reads.
        sibling_reader: SiblingReader,
        this: NonNull<SelfPointer>,
        value: i32,
        pinned_drop_saw: Arc<AtomicI32>,
        /// Makes `SelfPointer` `!Unpin`, so that `this` may be dereferenced while it is
        /// destroyed; see `pin_make_ref_counted!`.
        #[pin]
        _pin: PhantomPinned,
    }

    #[pin_init::pinned_drop]
    impl pin_init::PinnedDrop for SelfPointer {
        fn drop(self: Pin<&mut Self>) {
            let this = self.this;
            // SAFETY: `this` points to `self`, all of whose fields are still initialized, and
            // `SelfPointer` is `!Unpin`, so `self` does not assert unique access to it.
            let value = unsafe { this.as_ref() }.value;
            self.pinned_drop_saw.store(value, Ordering::Relaxed);
        }
    }

    impl TestDynLocal for SelfPointer {
        fn local_value(&self) -> i32 {
            // SAFETY: `this` points to `self`, which no `&mut` aliases while a `RefPtr` to it
            // exists.
            unsafe { self.this.as_ref() }.value
        }
    }

    fn make_self_pointer(
        pinned_drop_saw: &Arc<AtomicI32>,
        field_drop_saw: &Arc<AtomicI32>,
    ) -> RefPtr<SelfPointer> {
        // The initializer is a `move` closure, so clone outside of it.
        let pinned_drop_saw = pinned_drop_saw.clone();
        let field_drop_saw = field_drop_saw.clone();
        // `value` is initialized before `sibling_reader`, whose `Drop` reads it. `sibling_reader`
        // uses `this` before the field `this` is initialized: from then on, `pin_init!` rebinds
        // the name `this` to a reference to that field.
        pin_make_ref_counted!(&this in SelfPointer {
            value: 7,
            sibling_reader: SiblingReader { owner: this, saw: field_drop_saw },
            this,
            pinned_drop_saw,
            _pin: PhantomPinned,
        })
        .unwrap()
    }

    #[test]
    fn test_pin_make_ref_counted_this() {
        let pinned_drop_saw = Arc::new(AtomicI32::new(0));
        let field_drop_saw = Arc::new(AtomicI32::new(0));
        let ref_ptr = make_self_pointer(&pinned_drop_saw, &field_drop_saw);
        assert_eq!(ref_ptr.this.as_ptr().cast_const(), RefPtr::as_ptr(&ref_ptr));
        assert_eq!(ref_ptr.value, 7);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
        // `this` may be dereferenced while the object is alive...
        assert_eq!(ref_ptr.local_value(), 7);
        assert_eq!(pinned_drop_saw.load(Ordering::Relaxed), 0);
        assert_eq!(field_drop_saw.load(Ordering::Relaxed), 0);

        // ...and, as `SelfPointer` is `!Unpin`, while it is destroyed: in `PinnedDrop::drop`
        // and in the `Drop` of a field.
        drop(ref_ptr);
        assert_eq!(pinned_drop_saw.load(Ordering::Relaxed), 7);
        assert_eq!(field_drop_saw.load(Ordering::Relaxed), 7);
    }

    #[test]
    fn test_pin_make_ref_counted_this_dyn() {
        let pinned_drop_saw = Arc::new(AtomicI32::new(0));
        let field_drop_saw = Arc::new(AtomicI32::new(0));
        let ref_ptr = make_self_pointer(&pinned_drop_saw, &field_drop_saw);
        let ref_ptr = unsize_ref_ptr!(ref_ptr, dyn TestDynLocal);
        assert_eq!(ref_ptr.local_value(), 7);

        // The object is now destroyed by `<dyn TestDynLocal>::recycle`.
        drop(ref_ptr);
        assert_eq!(pinned_drop_saw.load(Ordering::Relaxed), 7);
        assert_eq!(field_drop_saw.load(Ordering::Relaxed), 7);
    }

    #[fbl::ref_counted]
    #[pin_init::pin_data(PinnedDrop)]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct TryInitTester {
        /// `None` in the tests that do not use `&this in`.
        this: Option<NonNull<TryInitTester>>,
        pinned_dropped: Arc<AtomicBool>,
        value: i32,
        /// Makes `TryInitTester` `!Unpin`, so that `PinnedDrop::drop` may dereference `this`.
        #[pin]
        _pin: PhantomPinned,
    }

    #[pin_init::pinned_drop]
    impl pin_init::PinnedDrop for TryInitTester {
        fn drop(self: Pin<&mut Self>) {
            if let Some(this) = self.this {
                // SAFETY: As in `PinnedDrop for SelfPointer`.
                assert_eq!(unsafe { this.as_ref() }.value, self.value);
            }
            self.pinned_dropped.store(true, Ordering::Relaxed);
        }
    }

    #[derive(Debug, PartialEq)]
    enum TryInitError {
        Alloc,
        Value,
    }

    impl From<AllocError> for TryInitError {
        fn from(_: AllocError) -> Self {
            TryInitError::Alloc
        }
    }

    #[test]
    fn test_try_pin_make_ref_counted() {
        let pinned_dropped = Arc::new(AtomicBool::new(false));
        // The initializer is a `move` closure, so clone outside of it.
        let pinned_dropped_clone = pinned_dropped.clone();
        let res: Result<RefPtr<TryInitTester>, AllocError> =
            try_pin_make_ref_counted!(TryInitTester {
                this: None,
                pinned_dropped: pinned_dropped_clone,
                value: 7,
                _pin: PhantomPinned,
            });
        let ref_ptr = res.unwrap();
        assert_eq!(ref_ptr.value, 7);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
        assert_eq!(Arc::strong_count(&pinned_dropped), 2);
        assert!(!pinned_dropped.load(Ordering::Relaxed));
        drop(ref_ptr);
        assert_eq!(Arc::strong_count(&pinned_dropped), 1);
        assert!(pinned_dropped.load(Ordering::Relaxed));
    }

    #[test]
    fn test_try_pin_make_ref_counted_this() {
        let pinned_dropped = Arc::new(AtomicBool::new(false));
        let pinned_dropped_clone = pinned_dropped.clone();
        let res = try_pin_make_ref_counted!(
            &this in TryInitTester {
                this: Some(this),
                pinned_dropped: pinned_dropped_clone,
                value: 7,
                _pin: PhantomPinned,
            }? TryInitError
        );
        let ref_ptr = res.unwrap();
        let this = ref_ptr.this.unwrap();
        assert_eq!(this.as_ptr().cast_const(), RefPtr::as_ptr(&ref_ptr));
        // SAFETY: `this` points to the live `TryInitTester`, which no `&mut` aliases while
        // `ref_ptr` exists.
        assert_eq!(unsafe { this.as_ref() }.value, 7);
        assert_eq!(ref_ptr.value, 7);
        assert_eq!(ref_ptr.ref_count().ref_count_debug(), 1);
        assert_eq!(Arc::strong_count(&pinned_dropped), 2);
        assert!(!pinned_dropped.load(Ordering::Relaxed));
        drop(ref_ptr);
        assert_eq!(Arc::strong_count(&pinned_dropped), 1);
        assert!(pinned_dropped.load(Ordering::Relaxed));
    }

    #[test]
    fn test_try_pin_make_ref_counted_error() {
        let pinned_dropped = Arc::new(AtomicBool::new(false));
        let pinned_dropped_clone = pinned_dropped.clone();
        let res = try_pin_make_ref_counted!(TryInitTester {
            this: None,
            pinned_dropped: pinned_dropped_clone,
            value <- Err::<i32, TryInitError>(TryInitError::Value),
            _pin: PhantomPinned,
        }? TryInitError);
        assert_eq!(res.err(), Some(TryInitError::Value));
        // The fields initialized so far were dropped, but `PinnedDrop::drop` did not run.
        assert_eq!(Arc::strong_count(&pinned_dropped), 1);
        assert!(!pinned_dropped.load(Ordering::Relaxed));

        let pinned_dropped = Arc::new(AtomicBool::new(false));
        let pinned_dropped_clone = pinned_dropped.clone();
        let res = try_pin_make_ref_counted!(&this in TryInitTester {
            this: Some(this),
            pinned_dropped: pinned_dropped_clone,
            value <- Err::<i32, AllocError>(AllocError),
            _pin: PhantomPinned,
        });
        assert_eq!(res.err(), Some(AllocError));
        // The fields initialized so far were dropped, but `PinnedDrop::drop` did not run.
        assert_eq!(Arc::strong_count(&pinned_dropped), 1);
        assert!(!pinned_dropped.load(Ordering::Relaxed));
    }

    #[fbl::ref_counted]
    #[pin_init::pin_data]
    #[derive(crate::Recyclable)]
    #[repr(C)]
    struct GenericPin<T> {
        value: T,
    }

    #[test]
    fn test_pin_make_ref_counted_path() {
        // The type may be a module-qualified path with generic arguments, which need a
        // turbofish as in `pin_init!`.
        let a = pin_make_ref_counted!(self::GenericPin::<u32> { value: 5 }).unwrap();
        assert_eq!(a.value, 5);
        let b: Result<RefPtr<GenericPin<u64>>, AllocError> =
            try_pin_make_ref_counted!(crate::ref_ptr::tests::GenericPin::<u64> { value: 6 });
        assert_eq!(b.unwrap().value, 6);
    }

    #[test]
    fn test_upgrade_success() {
        let mutex = Arc::new(Mutex::new(()));
        let destroying = Arc::new(AtomicBool::new(false));

        let ref_ptr = make_ref_counted!(RawUpgradeTester {
            mutex: mutex.clone(),
            destroying: destroying.clone(),
            destroying_barrier: None,
        })
        .unwrap();
        let raw = RefPtr::as_ptr(&ref_ptr);

        {
            let _guard = mutex.lock().unwrap();
            // RawUpgradeTester is not in the destructor so the upgrade should
            // succeed.
            // SAFETY: `raw` is valid because `ref_ptr` is alive.
            let upgrade = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(raw) };
            assert!(upgrade.is_some());
        }

        drop(ref_ptr);
        assert!(destroying.load(Ordering::SeqCst));
    }
}
