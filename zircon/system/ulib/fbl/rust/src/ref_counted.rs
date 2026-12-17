// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::sync::atomic::{AtomicI32, Ordering};

/// Support for intrusive atomic reference counting.
///
/// This supports intrusive atomic reference counting with adoption. This means
/// that a new object starts life at a reference count of 1 and has to be adopted
/// by a type (such as a `fbl::RefPtr`) that begins manipulation of the reference
/// count. If the reference count ever reaches zero, the object's lifetime is
/// over and it should be destroyed (`Release()` returns true if this is the case).
#[repr(C)]
#[derive(Debug)]
pub struct RefCounted {
    ref_count: AtomicI32,
}

#[cfg(debug_assertions)]
const PRE_ADOPT_SENTINEL: i32 = 0xC0000000u32 as i32;

impl RefCounted {
    /// Create a new RefCounted.
    ///
    /// In debug builds, the initial count is set to a sentinel value to detect
    /// use before adoption. In release builds, it starts at 1.
    pub const fn new() -> Self {
        #[cfg(debug_assertions)]
        let initial_count = PRE_ADOPT_SENTINEL;
        #[cfg(not(debug_assertions))]
        let initial_count = 1;

        RefCounted { ref_count: AtomicI32::new(initial_count) }
    }

    /// Transition the object from unadopted to adopted state.
    ///
    /// # Safety
    ///
    /// The object has not been adopted: its reference count is still in the state
    /// `RefCounted::new` left it in. Nothing else accesses the reference count during the call.
    pub unsafe fn adopt(&self) {
        #[cfg(debug_assertions)]
        {
            let expected = PRE_ADOPT_SENTINEL;
            let res =
                self.ref_count.compare_exchange(expected, 1, Ordering::AcqRel, Ordering::Acquire);
            assert!(res.is_ok(), "Double adopt or adopt on invalid object");
        }
        #[cfg(not(debug_assertions))]
        {
            self.ref_count.store(1, Ordering::Release);
        }
    }

    /// Increment the reference count.
    pub(crate) fn add_ref(&self) {
        let rc = self.ref_count.fetch_add(1, Ordering::Relaxed);
        assert!(rc >= 1, "AddRef on un-adopted or destroyed object");
    }

    /// Decrements the reference count through a raw pointer. Returns `true` if the count reached
    /// zero and the caller now has unique ownership to recycle or destroy the object.
    ///
    /// Takes a raw pointer rather than `&self` so no `&RefCounted` function-entry protector
    /// survives past the atomic decrement if another thread concurrently drops the final reference
    /// and frees the enclosing object before this function returns.
    ///
    /// # Safety
    ///
    /// - `this` must be non-null, properly aligned, and point to a live, initialized
    ///   [`RefCounted`] whose backing allocation remains live until the atomic decrement completes.
    /// - The caller must own one logical reference to the enclosing object (transferring that
    ///   reference into this call) and must not access the object through that reference
    ///   afterwards. If this call returns `true`, the caller now has unique ownership and is
    ///   responsible for recycling or destroying the object.
    #[must_use = "Release must be checked to determine if the object should be deleted"]
    #[inline]
    pub unsafe fn release_raw(this: *const Self) -> bool {
        // Form a short-lived `&AtomicI32` solely for `fetch_sub`, with no `&Self` parameter on
        // `release_raw` itself, so no function-entry protector over `this` outlives the atomic
        // decrement if another thread concurrently drops the final reference and frees the object.
        // SAFETY: Caller guarantees `this` is non-null, properly aligned, and points to a live,
        // initialized `RefCounted` until this atomic decrement completes.
        let rc = unsafe {
            let ref_count = &raw const (*this).ref_count;
            // Release pairs with the Acquire fence below (on the 1 -> 0 release) so all prior
            // accesses to the enclosing object happen-before recycling/destruction.
            (*ref_count).fetch_sub(1, Ordering::Release)
        };
        assert!(rc >= 1, "Release on un-adopted or destroyed object");
        if rc == 1 {
            core::sync::atomic::fence(Ordering::Acquire);
            return true;
        }
        false
    }

    /// This method must only be called from make_ref_ptr_upgrade_from_raw.  See its
    /// comments for details in the proper use of this method. The actual job of
    /// this function is to atomically increment the refcount if the refcount is
    /// greater than zero.
    ///
    /// This method returns false if the object was found with an invalid
    /// refcount (refcount was <= 0), and true if the refcount was not zero and
    /// it was incremented.
    ///
    /// The procedure used is the while-CAS loop with the advantage that
    /// compare_exchange on failure updates |old| on failure (to exchange) so the
    /// loop does not have to do a separate load.
    #[must_use = "Result must be checked to determine if the object was adopted"]
    pub(crate) fn add_ref_maybe_in_destructor(&self) -> bool {
        let mut old = self.ref_count.load(Ordering::Acquire);
        loop {
            if old <= 0 {
                return false;
            }
            match self.ref_count.compare_exchange_weak(
                old,
                old + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return true;
                }
                Err(actual) => old = actual,
            }
        }
    }

    /// Current ref count. Only to be used for debugging purposes.
    pub fn ref_count_debug(&self) -> i32 {
        self.ref_count.load(Ordering::Relaxed)
    }
}

impl Default for RefCounted {
    fn default() -> Self {
        Self::new()
    }
}

/// Trait to be implemented by types that contain a `RefCounted` field.
///
/// Used to locate the `RefCounted` field within a type.
pub trait HasRefCount {
    /// Returns a reference to the contained `RefCounted` field.
    fn ref_count(&self) -> &RefCounted;
}

/// Trait for an object to mark itself as allowing the `make_ref_ptr_upgrade_from_raw` operation,
/// which can be used to give weak-pointer like behavior for very specific use cases.
///
/// Although an object does not need to do anything additional to support this trait, it requires an
/// explicit implementation as this is only intended to resolve certain specific circular
/// dependencies.
pub trait HasRefCountUpgradeable: HasRefCount {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new() {
        let rc = RefCounted::new();
        #[cfg(debug_assertions)]
        assert_eq!(rc.ref_count_debug(), PRE_ADOPT_SENTINEL);
        #[cfg(not(debug_assertions))]
        assert_eq!(rc.ref_count_debug(), 1);
    }

    #[test]
    fn test_add_ref() {
        let rc = RefCounted::new();
        // SAFETY: No `RefPtr` to `rc` exists.
        unsafe { rc.adopt() };
        rc.add_ref();
        assert_eq!(rc.ref_count_debug(), 2);
    }

    #[test]
    fn test_release() {
        let rc = RefCounted::new();
        // SAFETY: No `RefPtr` to `rc` exists.
        unsafe { rc.adopt() };
        rc.add_ref();
        // SAFETY: `rc` is live on this stack frame and this test owns two logical references from
        // `adopt()` and `add_ref()`.
        assert!(!unsafe { RefCounted::release_raw(core::ptr::from_ref(&rc)) }); // count becomes 1
        assert_eq!(rc.ref_count_debug(), 1);
        // SAFETY: `rc` is live on this stack frame and this test owns the remaining reference.
        assert!(unsafe { RefCounted::release_raw(core::ptr::from_ref(&rc)) }); // count becomes 0
        assert_eq!(rc.ref_count_debug(), 0);
    }

    #[test]
    #[should_panic(expected = "AddRef on un-adopted or destroyed object")]
    fn test_add_ref_panic() {
        let rc = RefCounted::new();
        // SAFETY: No `RefPtr` to `rc` exists.
        unsafe { rc.adopt() };
        // SAFETY: `rc` is live on this stack frame and this test owns the sole logical reference
        // from `adopt()` above.
        assert!(unsafe { RefCounted::release_raw(core::ptr::from_ref(&rc)) }); // count becomes 0
        rc.add_ref(); // Should panic!
    }

    #[test]
    #[should_panic(expected = "Release on un-adopted or destroyed object")]
    fn test_release_panic() {
        let rc = RefCounted::new();
        // SAFETY: No `RefPtr` to `rc` exists.
        unsafe { rc.adopt() };
        // SAFETY: `rc` is live on this stack frame and this test owns the sole logical reference
        // from `adopt()` above.
        assert!(unsafe { RefCounted::release_raw(core::ptr::from_ref(&rc)) }); // count becomes 0
        // SAFETY: Intentionally testing the double-release assertion panic on a live stack
        // `RefCounted`.
        let _ = unsafe { RefCounted::release_raw(core::ptr::from_ref(&rc)) }; // Should panic!
    }
}
