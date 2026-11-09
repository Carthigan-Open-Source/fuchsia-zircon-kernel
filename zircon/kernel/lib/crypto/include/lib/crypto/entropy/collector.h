// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_COLLECTOR_H_
#define ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_COLLECTOR_H_

#include <stddef.h>
#include <stdint.h>

#include <fbl/macros.h>

namespace crypto {

namespace entropy {

class Collector {
 public:
  // Returns a null-terminated name, in the buffer of size |len| at |name|.
  void get_name(char* name, size_t len) const;

  // Fills |len| bytes of memory at |buf| with random data from this entropy
  // collector's entropy source. The bytes that are returned may not be
  // perfectly random, i.e. they may be statistically dependent or biased. Use
  // the BytesNeeded() method to determine how may random bytes are needed to
  // collect a certain amount of entropy.
  size_t DrawEntropy(uint8_t* buf, size_t len);

  // Returns the number of bytes of random data that should be drawn via
  // DrawEntropy() to get approximately |bits| bits of entropy. Note: |bits|
  // must be no larger than 2^20 (= 1048576).
  size_t BytesNeeded(size_t bits) const;

 private:
  Collector() = delete;
  ~Collector() = delete;
  DISALLOW_COPY_ASSIGN_AND_MOVE(Collector);
};

}  // namespace entropy

}  // namespace crypto

#endif  // ZIRCON_KERNEL_LIB_CRYPTO_INCLUDE_LIB_CRYPTO_ENTROPY_COLLECTOR_H_
