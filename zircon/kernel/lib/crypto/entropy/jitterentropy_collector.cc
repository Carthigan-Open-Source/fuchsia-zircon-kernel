// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/crypto/entropy/entropy_ffi.h>
#include <lib/crypto/entropy/jitterentropy_collector.h>
#include <lib/jitterentropy/jitterentropy.h>

// Must match JITTERENTROPY_RAND_DATA_{SIZE,ALIGN} in jitterentropy_collector.rs.
static_assert(sizeof(struct rand_data) == 80);
static_assert(alignof(struct rand_data) == 8);

namespace crypto {

namespace entropy {

zx_status_t JitterentropyCollector::GetInstance(Collector** ptr) {
  return rust_crypto_entropy_jitterentropy_collector_get_instance(ptr);
}

}  // namespace entropy

}  // namespace crypto
