// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/crypto/entropy/collector.h>
#include <lib/crypto/entropy/entropy_ffi.h>

namespace crypto {

namespace entropy {

void Collector::get_name(char* name, size_t len) const {
  rust_crypto_entropy_collector_get_name(this, name, len);
}

size_t Collector::DrawEntropy(uint8_t* buf, size_t len) {
  return rust_crypto_entropy_collector_draw_entropy(this, buf, len);
}

size_t Collector::BytesNeeded(size_t bits) const {
  return rust_crypto_entropy_collector_bytes_needed(this, bits);
}

}  // namespace entropy

}  // namespace crypto
