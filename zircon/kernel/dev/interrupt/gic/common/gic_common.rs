// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2012-2015 Travis Geiselbrecht
// Copyright (c) 2013, Google Inc. All rights reserved.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Definitions and hypervisor hardware interface dispatch shared between ARM GICv2 and GICv3.

use crate::arch_rs::arm64::hypervisor::gic::IchState;
use crate::kernel::types::PAddr;
use crate::pdev_interrupt::{InterruptHandler, InterruptVector};
use lazy_init::LazyInit;
use zx_status::Status;

/// Virtual interrupt state in a GIC list register.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptState {
    /// Interrupt is inactive (neither pending nor active).
    Inactive = 0,
    /// Interrupt is pending.
    Pending = 1,
    /// Interrupt is active.
    Active = 2,
    /// Interrupt is both pending and active.
    PendingAndActive = 3,
}

impl InterruptState {
    /// Decodes the 2-bit list-register state field (`bits & 0b11`) into an [`InterruptState`].
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0 => Self::Inactive,
            1 => Self::Pending,
            2 => Self::Active,
            3 => Self::PendingAndActive,
            _ => unreachable!(),
        }
    }
}

/// First Private Peripheral Interrupt (PPI) INTID.
pub const GIC_BASE_PPI: u32 = 16;
/// First Shared Peripheral Interrupt (SPI) INTID.
pub const GIC_BASE_SPI: u32 = 32;

//
// GIC Revision.
//

pub const GICV2: u32 = 2;
pub const GICV3: u32 = 3;
pub const GICV4: u32 = 4;

//
// Flags for `arm_gic_sgi`.
//

pub const ARM_GIC_SGI_FLAG_TARGET_FILTER_MASK: u32 = 0x3;
/// Only forward the interrupt to CPUs that have the interrupt configured as group 1 (non-secure).
pub const ARM_GIC_SGI_FLAG_NS: u32 = 0x4;

/// Registers a software generated interrupt handler.
///
/// # Safety
///
/// The interrupt controller must be registered with the pdev interrupt layer.
pub unsafe fn register_sgi_handler(vector: u32, handler: InterruptHandler) -> Result<(), Status> {
    debug_assert!(vector < GIC_BASE_PPI);
    // SAFETY: This function's contract requires the interrupt controller to be registered with
    // the pdev interrupt layer, which is all `register_permanent_int_handler` requires.
    unsafe {
        crate::pdev_interrupt::register_permanent_int_handler(InterruptVector(vector), handler)
    }
}

/// Hypervisor hardware interface operations implemented by the active GIC driver (GICv2 or GICv3).
pub trait ArmGicHwInterfaceOps: Sync + 'static {
    /// Returns the physical address of the GICV aperture (`Status::NOT_FOUND` on GICv3, which uses
    /// system registers; `Status::NOT_SUPPORTED` if GICv2 virtualization extensions are absent).
    fn get_gicv(&self) -> Result<PAddr, Status>;

    /// Reads the calling CPU's virtual interface control registers into `state`.
    ///
    /// # Panics
    ///
    /// - For GICv2: panics if `GICH` is not initialized, `state.num_aprs != 1`, or
    ///   `state.num_lrs > 64`.
    /// - For GICv3: panics if `state.num_aprs > 4` or `state.num_lrs > 16`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - Interrupts and preemption are disabled on the calling CPU.
    /// - For GICv3: the calling CPU is executing at EL2 with GICv3/v4 virtual interface system
    ///   registers implemented, `ICC_SRE_EL2.SRE == 1` (established at boot in
    ///   `zircon/kernel/lib/arch/arm64/drop-el.S`), and `state.num_aprs` and `state.num_lrs` do
    ///   not exceed the hardware-implemented counts reported by `ICH_VTR_EL2`
    ///   (`1 << ((ICH_VTR_EL2.PREbits + 1) - 5)`, i.e. `1 << (get_num_pres() - 5)`, and
    ///   `ICH_VTR_EL2.ListRegs + 1`).
    unsafe fn read_gich_state(&self, state: &mut IchState);

    /// Writes `state` and `hcr` into the calling CPU's virtual interface control registers.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`Self::read_gich_state`].
    ///
    /// # Safety
    ///
    /// The caller must ensure the same preconditions as [`Self::read_gich_state`].
    unsafe fn write_gich_state(&self, state: &IchState, hcr: u32);

    /// Returns the default `GICH_VMCR` / `ICH_VMCR_EL2` value.
    fn default_gich_vmcr(&self) -> u32;

    /// Encodes `prio`, `state`, and `vector` into a hardware list register value.
    fn get_lr_from_vector(&self, prio: u8, state: InterruptState, vector: u32) -> u64;

    /// Decodes the virtual interrupt vector and [`InterruptState`] from a list register value.
    fn get_vector_from_lr(&self, lr: u64) -> (u32, InterruptState);

    /// Returns the number of preemption bits supported by the virtual interface.
    ///
    /// # Panics
    ///
    /// For GICv2, panics if `GICH` is not initialized.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - For GICv3: the calling CPU is executing at EL2, implements `ICH_VTR_EL2`, and has
    ///   `ICC_SRE_EL2.SRE == 1` (established at boot in
    ///   `zircon/kernel/lib/arch/arm64/drop-el.S`).
    unsafe fn get_num_pres(&self) -> u8;

    /// Returns the number of list registers supported by the virtual interface.
    ///
    /// # Panics
    ///
    /// For GICv2, panics if `GICH` is not initialized.
    ///
    /// # Safety
    ///
    /// The caller must ensure the same preconditions as [`Self::get_num_pres`].
    unsafe fn get_num_lrs(&self) -> u8;
}

// Safety invariant: Initialized at most once during single-threaded post-VM boot initialization
// via `arm_gic_hw_interface_register` before secondary CPUs are brought up and before any
// `gic_*` hardware interface calls run; immutable thereafter.
static GIC_OPS: LazyInit<&'static dyn ArmGicHwInterfaceOps> = LazyInit::uninit();

/// Registers the ops of the GIC driver initialized with the HW interface layer.
///
/// # Panics
///
/// Panics if `GIC_OPS` has already been initialized.
///
/// # Safety
///
/// The caller must ensure this is called at most once across all GIC drivers during single-threaded
/// post-VM boot initialization, with no concurrent `GIC_OPS` initialization or `gic_*` hardware
/// interface calls, before secondary CPUs are brought up.
///
/// When `ops.get_gicv` returns `Ok(paddr)`, `[paddr, paddr + 0x2000)` must be the GICv2 virtual CPU
/// interface registers, and the kernel must map them only as uncached device memory.
pub unsafe fn arm_gic_hw_interface_register(ops: &'static dyn ArmGicHwInterfaceOps) {
    // SAFETY: Caller guarantees single-threaded post-VM boot initialization before secondary CPUs
    // are brought up and before any readers run, so no concurrent access to `GIC_OPS` can occur;
    // `BasicCheck` enforces at-most-once initialization.
    unsafe {
        GIC_OPS.init(ops);
    }
}

/// Gets the GICV physical address.
///
/// # Safety-usable invariant
///
/// When `Ok(paddr)` is returned, `[paddr, paddr + 0x2000)` is the GICv2 virtual CPU interface
/// registers, which the kernel maps only as uncached device memory.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
pub fn gic_get_gicv() -> Result<PAddr, Status> {
    GIC_OPS.get().get_gicv()
}

/// Reads the GICH state into `state`.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`, or under the panic
/// conditions of [`ArmGicHwInterfaceOps::read_gich_state`] for the registered GIC driver.
///
/// # Safety
///
/// The caller must ensure interrupts and preemption are disabled on the calling CPU, and on GICv3
/// that the calling CPU is executing at EL2 with GICv3/v4 virtual interface system registers
/// implemented, `ICC_SRE_EL2.SRE == 1`, and `state.num_aprs` / `state.num_lrs` do not exceed the
/// hardware-implemented counts reported by `ICH_VTR_EL2` (`1 << ((ICH_VTR_EL2.PREbits + 1) - 5)`,
/// i.e. `1 << (gic_get_num_pres() - 5)`, and `ICH_VTR_EL2.ListRegs + 1`).
pub unsafe fn gic_read_gich_state(state: &mut IchState) {
    let ops = *GIC_OPS.get();
    // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, and on
    // GICv3 that the CPU is at EL2 with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE ==
    // 1`, and `state.num_aprs` / `state.num_lrs` within `ICH_VTR_EL2` hardware limits.
    unsafe { ops.read_gich_state(state) };
}

/// Writes `state` and `hcr` to the GICH hardware state.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`, or under the panic
/// conditions of [`ArmGicHwInterfaceOps::write_gich_state`] for the registered GIC driver.
///
/// # Safety
///
/// The caller must ensure the same preconditions as [`gic_read_gich_state`].
pub unsafe fn gic_write_gich_state(state: &IchState, hcr: u32) {
    let ops = *GIC_OPS.get();
    // SAFETY: Caller guarantees interrupts and preemption are disabled on the calling CPU, and on
    // GICv3 that the CPU is at EL2 with GICv3/v4 system registers implemented, `ICC_SRE_EL2.SRE ==
    // 1`, and `state.num_aprs` / `state.num_lrs` within `ICH_VTR_EL2` hardware limits.
    unsafe { ops.write_gich_state(state, hcr) };
}

/// Returns the default `GICH_VMCR` value. Used to initialize `GICH_VMCR`.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
pub fn gic_default_gich_vmcr() -> u32 {
    GIC_OPS.get().default_gich_vmcr()
}

/// Returns a list register value based on the given interrupt priority, state, and vector.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
pub fn gic_get_lr_from_vector(prio: u8, state: InterruptState, vector: u32) -> u64 {
    GIC_OPS.get().get_lr_from_vector(prio, state, vector)
}

/// Returns the interrupt vector and [`InterruptState`] decoded from the given list register value.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`.
pub fn gic_get_vector_from_lr(lr: u64) -> (u32, InterruptState) {
    GIC_OPS.get().get_vector_from_lr(lr)
}

/// Returns the number of preemption bits.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`, or on GICv2 if
/// `GICH` is uninitialized.
///
/// # Safety
///
/// The caller must ensure that on GICv3 the calling CPU is executing at EL2, implements
/// `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1` (established at boot in
/// `zircon/kernel/lib/arch/arm64/drop-el.S`).
pub unsafe fn gic_get_num_pres() -> u8 {
    let ops = *GIC_OPS.get();
    // SAFETY: Caller guarantees that on GICv3 the calling CPU is executing at EL2, implements
    // `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
    unsafe { ops.get_num_pres() }
}

/// Returns the number of list registers.
///
/// # Panics
///
/// Panics if [`arm_gic_hw_interface_register`] has not initialized `GIC_OPS`, or on GICv2 if
/// `GICH` is uninitialized.
///
/// # Safety
///
/// The caller must ensure the same preconditions as [`gic_get_num_pres`].
pub unsafe fn gic_get_num_lrs() -> u8 {
    let ops = *GIC_OPS.get();
    // SAFETY: Caller guarantees that on GICv3 the calling CPU is executing at EL2, implements
    // `ICH_VTR_EL2`, and has `ICC_SRE_EL2.SRE == 1`.
    unsafe { ops.get_num_lrs() }
}
