// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_

#include <lib/crypto/prng.h>
#include <stddef.h>
#include <stdint.h>

#include <kernel/ffi.h>

// Values of crypto::Prng's constants, for Rust (crypto::Prng is opaque to bindgen). Rust asserts
// every value.
constexpr size_t kCryptoPrngMinEntropy = crypto::Prng::kMinEntropy;
constexpr size_t kCryptoPrngMaxEntropy = crypto::Prng::kMaxEntropy;
constexpr size_t kCryptoPrngMaxDrawLen = crypto::Prng::kMaxDrawLen;
constexpr size_t kCryptoPrngSize = sizeof(crypto::Prng);
constexpr size_t kCryptoPrngAlign = alignof(crypto::Prng);

extern "C" {

void cpp_crypto_prng_construct(ffi::Uninitialized<crypto::Prng>* prng, const void* data,
                               size_t size);
void cpp_crypto_prng_destruct(crypto::Prng* prng);

void cpp_crypto_prng_add_entropy(crypto::Prng* prng, const void* data, size_t size);

uint64_t cpp_crypto_prng_rand_int(crypto::Prng* prng, uint64_t exclusive_upper_bound);
}

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_PRNG_FFI_H_
