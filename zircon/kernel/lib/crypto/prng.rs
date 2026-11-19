// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crypto_bindings as bindings;
use pin_init::{PinInit, pin_data};
use zr::{Opaque, pin_init_ffi, static_assert, unsafe_pinned_drop_ffi};

/// This exposes a thread-safe cryptographically secure PRNG.
/// This PRNG must be seeded with at least 256 bits of "real" entropy before
/// being used for cryptographic applications.
#[pin_data(PinnedDrop)]
#[repr(transparent)]
pub struct Prng {
    // Safety invariant: always contains a live, initialized, thread-safe `crypto::Prng`.
    #[pin]
    opaque: Opaque<bindings::crypto_Prng>,
}

// SAFETY: `cpp_crypto_prng_destruct` runs `~Prng()` in place without moving the object.
unsafe_pinned_drop_ffi!(Prng, bindings::cpp_crypto_prng_destruct);

static_assert!(size_of::<Prng>() == bindings::kCryptoPrngSize);
static_assert!(align_of::<Prng>() == bindings::kCryptoPrngAlign);
static_assert!(Prng::MIN_ENTROPY == bindings::kCryptoPrngMinEntropy);
static_assert!(Prng::MAX_ENTROPY == bindings::kCryptoPrngMaxEntropy);
static_assert!(Prng::MAX_DRAW_LEN == bindings::kCryptoPrngMaxDrawLen);

// SAFETY: A `crypto::Prng` is not tied to the thread that created it.
unsafe impl Send for Prng {}
// SAFETY: Every `Prng` is a thread-safe `crypto::Prng`.
unsafe impl Sync for Prng {}

impl Prng {
    /// The minimum amount of entropy (in bytes) the generator requires before
    /// `draw()` will return data.
    pub const MIN_ENTROPY: usize = 32;

    /// The maximum amount of entropy (in bytes) that can be submitted to
    /// `add_entropy()`.  Anything above this will panic.
    pub const MAX_ENTROPY: usize = 1 << 30;

    /// The maximum amount of pseudorandom data (in bytes) that can be drawn in one call to
    /// `draw()`. This is the limit imposed by the maximum number of bytes that can be generated
    /// with a single key/nonce pair: ChaCha20 with a 12-byte nonce (`kNonceOverflow` in prng.cc)
    /// has a 32-bit block counter (RFC 8439, section 2.3), so it generates at most 2^32 64-byte
    /// blocks. Each request to `draw()` uses a different key/nonce pair. Anything above this will
    /// panic.
    pub const MAX_DRAW_LEN: usize = 1 << 38;

    /// Constructs a thread-safe instance of the PRNG with the byte array at `data` as the initial
    /// seed. Draws block until at least [`Self::MIN_ENTROPY`] bytes of entropy have been added to
    /// this PRNG.
    ///
    /// # Panics
    ///
    /// Panics if `data.len()` is greater than [`Self::MAX_ENTROPY`].
    #[inline]
    pub fn new(data: &[u8]) -> impl PinInit<Self> {
        // SAFETY: `cpp_crypto_prng_construct` constructs the `Prng` in place in the slot, and
        // `data` is valid for reads of `data.len()` bytes until the initializer has run.
        pin_init_ffi!(bindings::cpp_crypto_prng_construct, data.as_ptr().cast(), data.len())
    }

    #[inline]
    fn as_ffi_ptr(&self) -> *mut bindings::crypto_Prng {
        self.opaque.get()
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

    /// Reseed the PRNG by mixing in new entropy. If `data` is empty, only the hash of the current
    /// key is used to reseed.
    ///
    /// # Panics
    ///
    /// Panics if `data.len()` is greater than [`Self::MAX_ENTROPY`].
    #[inline]
    pub fn add_entropy(&self, data: &[u8]) {
        // SAFETY: `self.as_ffi_ptr()` points to a live, thread-safe `crypto::Prng`, and `data` is
        // valid for reads of `data.len()` bytes.
        unsafe {
            bindings::cpp_crypto_prng_add_entropy(
                self.as_ffi_ptr(),
                data.as_ptr().cast(),
                data.len(),
            )
        }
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
