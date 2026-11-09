// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_ENTROPY_FFI_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_ENTROPY_FFI_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

namespace crypto::entropy {
class Collector;
}  // namespace crypto::entropy

__BEGIN_CDECLS

void rust_crypto_entropy_collector_get_name(const crypto::entropy::Collector* collector, char* name,
                                            size_t len);
size_t rust_crypto_entropy_collector_draw_entropy(crypto::entropy::Collector* collector,
                                                  uint8_t* buf, size_t len);
size_t rust_crypto_entropy_collector_bytes_needed(const crypto::entropy::Collector* collector,
                                                  size_t bits);

zx_status_t rust_crypto_entropy_hw_rng_collector_get_instance(
    crypto::entropy::Collector** out_collector);
zx_status_t rust_crypto_entropy_jitterentropy_collector_get_instance(
    crypto::entropy::Collector** out_collector);
void rust_crypto_entropy_early_boot_test(void);

__END_CDECLS

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_ENTROPY_FFI_H_
