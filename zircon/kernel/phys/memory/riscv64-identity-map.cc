// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <phys/address-space/address-space.h>

#include "identity-map.h"

#include <ktl/enforce.h>

void ArchSetUpIdentityMap(AddressSpace& aspace) {
  aspace.Init();
  IdentityMapRam(aspace);
  IdentityMapUart(aspace);
  aspace.Install();
}
