// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/cache.h>
#include <lib/arch/riscv64/paging-traits.h>

#include <phys/address-space/address-space.h>

void AddressSpace::ArchInstall() const {
  arch::RiscvSatp::Get()
      .FromValue(0)
      .set_mode(LowerPaging::kMode)
      .set_root_address(root_paddr())
      .set_asid(0)
      .Write();
  arch::InvalidateLocalTlbs();  // Acts as a barrier as well.
}
