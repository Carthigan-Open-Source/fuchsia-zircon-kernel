// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_JITTERENTROPY_COLLECTOR_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_JITTERENTROPY_COLLECTOR_H_

#include <lib/crypto/entropy/collector.h>
#include <zircon/types.h>

namespace crypto {

namespace entropy {

// An implementation of crypto::entropy::Collector that uses jitterentropy as
// its entropy source. Ultimately, the entropy is derived from variations in
// CPU timing, when various code blocks are exercised.
//
// TODO(andrewkrieger): Document jitterentropy better for Zircon, then link to
// that documentation here.
class JitterentropyCollector {
 public:
  // Gets the global JitterentropyCollector instance. Returns
  // ZX_ERR_NOT_SUPPORTED if jitterentropy is not supported (usually because
  // the system clock is not available or not suitable).
  //
  // This function is thread-safe: the first caller performs the one-time
  // initialization of the JitterentropyCollector instance (typically during
  // boot) while any concurrent callers wait for its outcome, which is then
  // latched for every later call. The JitterentropyCollector::DrawEntropy
  // method is internally guarded by a mutex, so it's safe to call from multiple
  // threads but it may block.
  static zx_status_t GetInstance(Collector** ptr);

 private:
  JitterentropyCollector() = delete;
  ~JitterentropyCollector() = delete;
  DISALLOW_COPY_ASSIGN_AND_MOVE(JitterentropyCollector);
};

}  // namespace entropy

}  // namespace crypto

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_JITTERENTROPY_COLLECTOR_H_
