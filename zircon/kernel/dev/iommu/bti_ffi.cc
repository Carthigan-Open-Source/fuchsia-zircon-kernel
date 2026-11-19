// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <assert.h>
#include <zircon/types.h>

#include <dev/iommu/bti.h>

// LINT.IfChange(BtiPageLeakReason)
static_assert(sizeof(iommu::Bti::BtiPageLeakReason) == sizeof(uint32_t));
static_assert(alignof(iommu::Bti::BtiPageLeakReason) == alignof(uint32_t));
static_assert(
    static_cast<uint32_t>(iommu::Bti::BtiPageLeakReason::BtiOrphanedWithQuarantinedPmts) == 0);
static_assert(static_cast<uint32_t>(iommu::Bti::BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned) ==
              1);
static_assert(static_cast<uint32_t>(iommu::Bti::BtiPageLeakReason::PmtQuarantined) == 2);
// LINT.ThenChange(
//   //zircon/kernel/dev/iommu/bti.rs:BtiPageLeakReason,
//   //zircon/kernel/dev/iommu/include/dev/iommu/bti.h:BtiPageLeakReason,
// )

extern "C" {

void rust_bti_print_quarantine_warning(uint64_t bti_id, const char (*bti_name)[ZX_MAX_NAME_LEN],
                                       iommu::Bti::BtiPageLeakReason reason,
                                       uint64_t total_leaked_pages, size_t total_leaked_vmos);

}  // extern "C"

namespace iommu {

void Bti::PrintQuarantineWarning(BtiPageLeakReason reason, uint64_t total_leaked_pages,
                                 size_t total_leaked_vmos) const {
  char bti_name[ZX_MAX_NAME_LEN]{};
  [[maybe_unused]] zx_status_t status = this->get_name(bti_name);
  DEBUG_ASSERT(status == ZX_OK);
  rust_bti_print_quarantine_warning(bti_id(), &bti_name, reason, total_leaked_pages,
                                    total_leaked_vmos);
}

}  // namespace iommu
