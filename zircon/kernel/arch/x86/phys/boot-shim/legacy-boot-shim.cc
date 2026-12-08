// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "legacy-boot-shim.h"

#include <phys/address-space/address-space.h>
#include <phys/boot-zbi/boot-zbi.h>

#include <ktl/enforce.h>

bool LegacyBootShim::Load(BootZbi& boot) {
  return Check("Not a bootable ZBI", boot.Init(input_zbi(), AddressSpace::PageSize())) &&
         Check("Failed to load ZBI", boot.Load(static_cast<uint32_t>(size_bytes()))) &&
         Check("Failed to append boot loader items to data ZBI", AppendItems(boot.DataZbi()));
}
