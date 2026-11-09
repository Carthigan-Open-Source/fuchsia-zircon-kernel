// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/crypto/entropy/entropy_ffi.h>
#include <lib/crypto/entropy/quality_test.h>

namespace crypto {

namespace entropy {

#if ENABLE_ENTROPY_COLLECTOR_TEST
static_assert(sizeof(fbl::RefPtr<VmObjectPaged>) == sizeof(void*));
#endif

void EarlyBootTest() { rust_crypto_entropy_early_boot_test(); }

}  // namespace entropy

}  // namespace crypto
