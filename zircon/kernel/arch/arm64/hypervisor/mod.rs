// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM64 hypervisor support.

mod el2_cpu_state;
pub mod el2_state;
pub mod gic;
pub mod guest;
pub mod vcpu;
pub mod vmexit;

use zx_types::zx_status_t;

/// Virtual timer interrupt vector (PPI). See CoreLink GIC-400, Section 2.3.2 PPIs.
pub const TIMER_VECTOR: u32 = 27;
/// Number of virtual interrupt vectors tracked per VCPU.
pub const NUM_INTERRUPTS: usize = 256;
zr::static_assert!((TIMER_VECTOR as usize) < NUM_INTERRUPTS);

// Implemented in assembly (`el2.S`).
unsafe extern "C" {
    /// Invalidates Stage-2 (and matching Stage-1 EL1) TLB entries for guest IPA `addr` in `vttbr`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - The calling CPU is executing in the normal Zircon EL2h kernel environment with `FEAT_VHE`
    ///   enabled, `HCR_EL2` expected to be restored to `HCR_EL2_RW | HCR_EL2_E2H | HCR_EL2_TGE`,
    ///   and no active guest `VTTBR_EL2` (`el2.S` masks/restores `DAIF`, unconditionally writes
    ///   that host `HCR_EL2`, and zeroes `VTTBR_EL2` on exit).
    /// - `vttbr` is a valid `VTTBR_EL2` value whose VMID fits the active hardware width in
    ///   `VTCR_EL2.VS` and whose BADDR references the guest's root Stage-2 table.
    /// - `addr < (1 << 52)` (bits `[63:52]` must be zero so `lsr x1, x1, 12` does not populate
    ///   `TTL` or RES0 bits `[51:40]` of the `TLBI IPAS2*` operand).
    pub(super) fn arm64_el2_tlbi_ipa(vttbr: u64, addr: usize, terminal: bool) -> zx_status_t;

    /// Invalidates all Stage-1 and Stage-2 TLB entries for the VMID encoded in `vttbr`.
    ///
    /// # Safety
    ///
    /// The caller must ensure the same EL2h/`FEAT_VHE`, `HCR_EL2`/`VTTBR_EL2`, and `vttbr`
    /// preconditions as [`arm64_el2_tlbi_ipa`].
    pub(super) fn arm64_el2_tlbi_vmid(vttbr: u64) -> zx_status_t;
}
