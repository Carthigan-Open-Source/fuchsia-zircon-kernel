// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_

#include <lib/crypto/prng.h>
#include <stdint.h>

extern "C" {

uint64_t cpp_crypto_prng_rand_int(crypto::Prng* prng, uint64_t exclusive_upper_bound);
}

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_
