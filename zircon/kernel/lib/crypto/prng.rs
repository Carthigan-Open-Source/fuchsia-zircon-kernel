// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crypto_bindings as bindings;
use zr::Opaque;

/// This exposes a (optionally-)thread-safe cryptographically secure PRNG.
/// This PRNG must be seeded with at least 256 bits of "real" entropy before
/// being used for cryptographic applications.
#[repr(transparent)]
pub struct Prng(Opaque<bindings::crypto_Prng>);

impl Prng {
    #[inline]
    fn as_ffi_ptr(&self) -> *mut bindings::crypto_Prng {
        self.0.get()
    }

    /// Constructs a `&Prng` from a raw bindings pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid, non-null, properly aligned pointer to a live, initialized,
    /// thread-safe `crypto::Prng` that remains valid for the duration of `'a`.
    #[inline]
    pub unsafe fn from_raw_ref<'a>(ptr: *mut bindings::crypto_Prng) -> &'a Self {
        let ptr: *mut Self = ptr.cast();
        // SAFETY: `Prng` is `#[repr(transparent)]` over `Opaque<bindings::crypto_Prng>`, and the
        // caller guarantees `ptr` points to a live, initialized `crypto::Prng` valid for `'a`.
        unsafe { &*ptr }
    }

    /// Return an integer in the range `[0, exclusive_upper_bound)` chosen
    /// uniformly at random. This is a wrapper for `draw()`, and so has the same
    /// caveats.
    #[inline]
    pub fn rand_int(&self, exclusive_upper_bound: u64) -> u64 {
        // SAFETY: `self.as_ffi_ptr()` points to a live, thread-safe `crypto::Prng`.
        unsafe { bindings::cpp_crypto_prng_rand_int(self.as_ffi_ptr(), exclusive_upper_bound) }
    }
}
