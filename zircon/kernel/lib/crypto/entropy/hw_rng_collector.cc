// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/crypto/entropy/entropy_ffi.h>
#include <lib/crypto/entropy/hw_rng_collector.h>

namespace crypto {

namespace entropy {

zx_status_t HwRngCollector::GetInstance(Collector** ptr) {
  return rust_crypto_entropy_hw_rng_collector_get_instance(ptr);
}

}  // namespace entropy

}  // namespace crypto
