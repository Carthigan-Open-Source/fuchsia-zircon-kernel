// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_HW_RNG_COLLECTOR_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_HW_RNG_COLLECTOR_H_

#include <lib/crypto/entropy/collector.h>
#include <zircon/types.h>

namespace crypto {

namespace entropy {

// An implementation of crypto::entropy::Collector that uses hw_rng_draw_entropy
// as its entropy source. Currently, this is only supported on x86.
class HwRngCollector {
 public:
  // Gets the current HwRngCollector instance. Returns ZX_ERR_NOT_SUPPORTED if
  // hw_rng_draw_entropy is not supported.
  //
  // This function is thread-safe, and the DrawEntropy() method of the global
  // HwRngCollector instance is also thread-safe.
  static zx_status_t GetInstance(Collector** ptr);

 private:
  HwRngCollector() = delete;
  ~HwRngCollector() = delete;
  DISALLOW_COPY_ASSIGN_AND_MOVE(HwRngCollector);
};

}  // namespace entropy

}  // namespace crypto

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_HW_RNG_COLLECTOR_H_
