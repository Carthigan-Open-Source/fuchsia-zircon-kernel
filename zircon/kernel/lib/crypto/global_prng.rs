// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crypto_bindings as bindings;

/// Get pseudo-random output of `buf.len()` bytes from the global PRNG singleton. Blocks until at
/// least [`Prng::MIN_ENTROPY`](super::Prng::MIN_ENTROPY) bytes of entropy have been added to this
/// PRNG.
///
/// # Panics
///
/// Panics if called before the global PRNG is initialized in early boot, or if `buf.len()` is
/// greater than [`Prng::MAX_DRAW_LEN`](super::Prng::MAX_DRAW_LEN).
#[inline]
pub fn draw(buf: &mut [u8]) {
    // SAFETY: `buf` is valid for reads and writes of `buf.len()` bytes. `GetInstance` asserts that
    // the global PRNG is initialized, `Draw` accesses its key and nonce under `pool_lock_`, and its
    // thread-safe mode only changes in `BecomeThreadSafe` during single-threaded early boot.
    unsafe { bindings::cpp_global_prng_draw(buf.as_mut_ptr(), buf.len()) }
}
