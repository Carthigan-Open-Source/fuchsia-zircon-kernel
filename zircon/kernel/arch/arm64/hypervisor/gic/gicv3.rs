// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM GICv3 virtual interface control (`ICH_*_EL2`) hardware operations for the hypervisor.

use zr::static_assert;
use zx_status::Status;

use super::{
    IchState, el2_gicv3_read_gich_state, el2_gicv3_read_gich_vtr, el2_gicv3_write_gich_state,
};
use crate::gic_common::{ArmGicHwInterfaceOps, InterruptState, arm_gic_hw_interface_register};
use crate::kernel::bits::bits_shift;
use crate::kernel::types::PAddr;

/// Bit offset of the pending state bit in `ICH_LR<n>_EL2`.
const ICH_LR_PENDING_BIT: usize = 62;
/// Bit offset of the active state bit in `ICH_LR<n>_EL2`.
const ICH_LR_ACTIVE_BIT: usize = 63;
/// Group 1 virtual interrupt bit in `ICH_LR<n>_EL2`.
const ICH_LR_GROUP1: u64 = 1 << 60;
/// Virtual Group 1 enable bit in `ICH_VMCR_EL2`.
const ICH_VMCR_VENG1: u32 = 1 << 1;
/// Virtual FIQ enable bit in `ICH_VMCR_EL2`.
const ICH_VMCR_VFIQEN: u32 = 1 << 3;
/// Default virtual priority mask field in `ICH_VMCR_EL2`.
const ICH_VMCR_VPMR: u32 = 0xff << 24;

/// Masks `id` into the `ICH_LR<n>_EL2` vINTID field (`bits[31:0]`).
#[inline]
const fn ich_lr_virtual_id(id: u64) -> u64 {
    id & (u32::MAX as u64)
}

/// Encodes `prio` into the `ICH_LR<n>_EL2` Priority field (`bits[55:48]`).
#[inline]
const fn ich_lr_priority(prio: u8) -> u64 {
    ((prio as u64) & 0xff) << 48
}

/// Extracts the number of preemption bits from `ICH_VTR_EL2` (`bits[28:26] + 1`).
#[inline]
const fn ich_vtr_pres(vtr: u32) -> u8 {
    (((vtr & (0x7 << 26)) >> 26) + 1) as u8
}

/// Extracts the number of implemented list registers from `ICH_VTR_EL2` (`bits[4:0] + 1`).
#[inline]
const fn ich_vtr_lrs(vtr: u32) -> u8 {
    ((vtr & 0x1f) + 1) as u8
}

// Check that InterruptState corresponds exactly to the LR state bits.
static_assert!(
    bits_shift(0, ICH_LR_ACTIVE_BIT, ICH_LR_PENDING_BIT) == InterruptState::Inactive as u64
);
static_assert!(
    bits_shift(1u64 << ICH_LR_PENDING_BIT, ICH_LR_ACTIVE_BIT, ICH_LR_PENDING_BIT)
        == InterruptState::Pending as u64
);
static_assert!(
    bits_shift(1u64 << ICH_LR_ACTIVE_BIT, ICH_LR_ACTIVE_BIT, ICH_LR_PENDING_BIT)
        == InterruptState::Active as u64
);
static_assert!(
    bits_shift(
        (1u64 << ICH_LR_PENDING_BIT) | (1u64 << ICH_LR_ACTIVE_BIT),
        ICH_LR_ACTIVE_BIT,
        ICH_LR_PENDING_BIT,
    ) == InterruptState::PendingAndActive as u64
);

struct Gicv3HwInterface;

impl ArmGicHwInterfaceOps for Gicv3HwInterface {
    fn get_gicv(&self) -> Result<PAddr, Status> {
        // Check for presence of GICv3 virtualization extensions.
        // We return Status::NOT_FOUND since this API is used to get
        // address of GICV base to map it to guest
        // On GICv3 we do not need to map this region, since we use system registers
        Err(Status::NOT_FOUND)
    }

    unsafe fn read_gich_state(&self, state: &mut IchState) {
        // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, the
        // CPU is executing at EL2 with GICv3/v4 virtual interface system registers implemented and
        // `ICC_SRE_EL2.SRE == 1`, and `state.num_aprs` / `state.num_lrs` do not exceed
        // `ICH_VTR_EL2` hardware limits.
        unsafe { el2_gicv3_read_gich_state(state) };
    }

    unsafe fn write_gich_state(&self, state: &IchState, hcr: u32) {
        // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, the
        // CPU is executing at EL2 with GICv3/v4 virtual interface system registers implemented and
        // `ICC_SRE_EL2.SRE == 1`, and `state.num_aprs` / `state.num_lrs` do not exceed
        // `ICH_VTR_EL2` hardware limits.
        unsafe { el2_gicv3_write_gich_state(state, hcr) };
    }

    fn default_gich_vmcr(&self) -> u32 {
        // From ARM GIC v3/v4, Section 8.4.8: VFIQEn - In implementations where the
        // Non-secure copy of ICC_SRE_EL1.SRE is always 1, this bit is RES 1.
        ICH_VMCR_VPMR | ICH_VMCR_VFIQEN | ICH_VMCR_VENG1
    }

    fn get_lr_from_vector(&self, prio: u8, state: InterruptState, vector: u32) -> u64 {
        ((state as u64) << ICH_LR_PENDING_BIT)
            | ICH_LR_GROUP1
            | ich_lr_priority(prio)
            | ich_lr_virtual_id(vector as u64)
    }

    fn get_vector_from_lr(&self, lr: u64) -> (u32, InterruptState) {
        let state =
            InterruptState::from_bits(bits_shift(lr, ICH_LR_ACTIVE_BIT, ICH_LR_PENDING_BIT) as u8);
        let vector = (lr & ich_lr_virtual_id(u64::MAX)) as u32;
        (vector, state)
    }

    unsafe fn get_num_pres(&self) -> u8 {
        // SAFETY: Caller guarantees EL2 execution with `ICH_VTR_EL2` implemented and
        // `ICC_SRE_EL2.SRE == 1`.
        ich_vtr_pres(unsafe { el2_gicv3_read_gich_vtr() })
    }

    unsafe fn get_num_lrs(&self) -> u8 {
        // SAFETY: Caller guarantees EL2 execution with `ICH_VTR_EL2` implemented and
        // `ICC_SRE_EL2.SRE == 1`.
        ich_vtr_lrs(unsafe { el2_gicv3_read_gich_vtr() })
    }
}

static GICV3_HW_INTERFACE: Gicv3HwInterface = Gicv3HwInterface;

/// Registers the GICv3 hypervisor hardware interface operations with the common GIC layer.
///
/// # Panics
///
/// Panics if `GIC_OPS` has already been initialized.
///
/// # Safety
///
/// The caller must ensure:
///
/// - This is called at most once across all GIC drivers (no prior or concurrent GICv2 or GICv3
///   registration via [`arm_gic_hw_interface_register`]) during single-threaded post-VM boot
///   initialization on a platform with an initialized GICv3/v4 interrupt controller.
/// - Secondary CPUs have not yet been brought up, and no `gic_*` hardware interface calls run
///   before or concurrently with this call.
pub unsafe fn gicv3_hw_interface_register() {
    // SAFETY: Caller guarantees this is called at most once across all GIC drivers (neither GICv2
    // nor GICv3 has previously registered) during single-threaded post-VM boot before secondary
    // CPUs are brought up and before any `gic_*` hardware interface calls run. `get_gicv` never
    // returns `Ok`.
    unsafe {
        arm_gic_hw_interface_register(&GICV3_HW_INTERFACE);
    }
}

/// Unit tests for the GICv3 hypervisor hardware interface helpers.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_hypervisor_gicv3")]
mod tests {
    use unittest::{expect_eq, expect_err};

    /// Verifies `Gicv3HwInterface::get_gicv` returns `Status::NOT_FOUND`.
    #[test]
    fn get_gicv_not_found() {
        expect_err!(GICV3_HW_INTERFACE.get_gicv(), Status::NOT_FOUND);
    }

    /// Verifies `Gicv3HwInterface::default_gich_vmcr` sets `VPMR`, `VFIQEN`, and `VENG1`.
    #[test]
    fn default_gich_vmcr() {
        expect_eq!(0xff00_000au32, GICV3_HW_INTERFACE.default_gich_vmcr());
    }

    /// Verifies list-register encoding and decoding across states, priorities, and vectors.
    #[test]
    fn lr_encode_decode() {
        const ICH_LR_HW_AND_PHYS_ID_TEST: u64 = (1 << 61) | (0x3ff << 32);
        const STATES: [InterruptState; 4] = [
            InterruptState::Inactive,
            InterruptState::Pending,
            InterruptState::Active,
            InterruptState::PendingAndActive,
        ];
        const PRIOS: [u8; 4] = [0x00, 0x10, 0xa0, 0xff];
        const VECTORS: [u32; 5] = [0, 27, 32, 8192, u32::MAX];

        for state in STATES {
            for prio in PRIOS {
                for vector in VECTORS {
                    let lr = GICV3_HW_INTERFACE.get_lr_from_vector(prio, state, vector);
                    expect_eq!(0u64, lr & ICH_LR_HW_AND_PHYS_ID_TEST);
                    expect_eq!(ICH_LR_GROUP1, lr & ICH_LR_GROUP1);
                    expect_eq!((prio as u64) << 48, lr & (0xff << 48));
                    let (decoded_vec, decoded_state) = GICV3_HW_INTERFACE.get_vector_from_lr(lr);
                    expect_eq!(vector, decoded_vec);
                    expect_eq!(state, decoded_state);

                    // Hardware bit and physical INTID field must not perturb vector/state decoding.
                    let decorated = lr | ICH_LR_HW_AND_PHYS_ID_TEST;
                    let (decoded_vec2, decoded_state2) =
                        GICV3_HW_INTERFACE.get_vector_from_lr(decorated);
                    expect_eq!(vector, decoded_vec2);
                    expect_eq!(state, decoded_state2);
                }
            }
        }
    }

    /// Verifies `ICH_VTR_EL2` preemption-bit and list-register count extraction.
    #[test]
    fn vtr_extraction() {
        expect_eq!(1u8, ich_vtr_pres(0));
        expect_eq!(5u8, ich_vtr_pres(4 << 26));
        expect_eq!(1u8, ich_vtr_pres(!(0x7 << 26)));
        expect_eq!(8u8, ich_vtr_pres(0xffff_ffff));

        expect_eq!(1u8, ich_vtr_lrs(0));
        expect_eq!(16u8, ich_vtr_lrs(15));
        expect_eq!(32u8, ich_vtr_lrs(31));
        // Bit 5 (`0x20`) is outside the 5-bit `ICH_VTR_EL2.ListRegs` field.
        expect_eq!(1u8, ich_vtr_lrs(0x20));
        expect_eq!(32u8, ich_vtr_lrs(0xffff_ffff));
    }
}
