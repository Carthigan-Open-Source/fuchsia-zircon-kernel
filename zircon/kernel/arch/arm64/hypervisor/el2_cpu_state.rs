// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Per-CPU EL2 state and VMID allocation for the ARM64 hypervisor.

use core::pin::Pin;

use id_allocator::IdAllocator;
use ksync::{KCell, KMutex};
use lazy_init::LazyInit;
use libarch::arm64::{
    AsidSize, ID_AA64MMFR0_EL1, ID_AA64MMFR1_EL1, PhysicalAddressSize, VTCR_EL2,
    VirtualizationTranslationControlRegister, isb,
};
use pin_init::{pin_data, pin_init, pinned_drop};
use zx_status::Status;

use crate::arch_rs::arm64::{MMU_VTCR_EL2_FLAGS, arm64_get_boot_el, arm64_mmu_features_vhe};
use crate::dev_interrupt::{mask_interrupt, unmask_interrupt};
use crate::hypervisor::cpu::percpu_exec;
use crate::kernel::mp::{self, MpIpiTarget, cpu_mask_t, cpu_num_t, sync_exec};
use crate::ksync_kernel::TrackedMutex;

zr::static_assert!(
    (MMU_VTCR_EL2_FLAGS & VirtualizationTranslationControlRegister::RSVD1_MASK)
        == VirtualizationTranslationControlRegister::RSVD1_MASK
);

/// Maintenance interrupt vector (PPI). See CoreLink GIC-400, Section 2.3.2 PPIs.
const MAINTENANCE_VECTOR: u32 = 25;
zr::static_assert!((MAINTENANCE_VECTOR as usize) < hypervisor_bindings::kNumInterrupts as usize);

const MAX_VMID: usize = u16::MAX as usize;
const MIN_VMID: usize = 1;
const VMID_BITMAP_WORDS: usize = (MAX_VMID - 1) / (usize::BITS as usize) + 1;

type VmidAllocator = IdAllocator<u16, TrackedMutex, MAX_VMID, MIN_VMID, VMID_BITMAP_WORDS>;

struct SendEl2CpuState(Pin<kalloc::Box<El2CpuState>>);

// SAFETY: `El2CpuState` is `Send` (asserted below) and `kalloc::Box`'s kernel allocator may
// deallocate on any thread.
unsafe impl Send for SendEl2CpuState {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<El2CpuState>();
};

#[ksync::guarded]
struct GuestState {
    #[mutex]
    lock: KMutex<TrackedMutex>,
    #[guarded_by(lock)]
    num_guests: usize,
    #[guarded_by(lock)]
    el2_cpu_state: Option<SendEl2CpuState>,
}

static GUEST_STATE: LazyInit<GuestState> = LazyInit::uninit();

init::lk_init_hook!(
    arm64_el2_cpu_state,
    |_level| {
        // SAFETY: Init hooks run once, on the primary CPU, before any guest can be created and so
        // before any other access to `GUEST_STATE`. `LK_INIT_LEVEL_KERNEL` hooks run from
        // `lk_main` before secondary CPUs are started, ordering this initialization before any
        // access from them.
        unsafe {
            let Ok(()) = Pin::static_ref(&GUEST_STATE).init_pin(pin_init!(GuestState {
                lock <- KMutex::init(),
                num_guests: KCell::new(0),
                el2_cpu_state: KCell::new(None),
            }));
        }
    },
    init::LK_INIT_LEVEL_KERNEL
);

fn configure_vtcr(
    address_size: PhysicalAddressSize,
    vmid_16bits: bool,
) -> VirtualizationTranslationControlRegister {
    let mut vtcr = VirtualizationTranslationControlRegister::from(MMU_VTCR_EL2_FLAGS);
    vtcr.set_ps(address_size);
    if vmid_16bits {
        vtcr.set_vs(true);
    }
    vtcr
}

fn el2_off_task() {
    let _ = mask_interrupt(MAINTENANCE_VECTOR);
}

/// Maintains the EL2 state for each CPU.
#[pin_data(PinnedDrop)]
struct El2CpuState {
    vtcr: VirtualizationTranslationControlRegister,
    cpu_mask: cpu_mask_t,
    #[pin]
    vmid_allocator: VmidAllocator,
}

impl El2CpuState {
    fn on_task(&self, _cpu_num: cpu_num_t) -> Result<(), Status> {
        VTCR_EL2.write(self.vtcr);
        isb();
        unmask_interrupt(MAINTENANCE_VECTOR)
    }

    /// Creates and initializes the per-CPU EL2 state across all online CPUs.
    fn create() -> Result<Pin<kalloc::Box<Self>>, Status> {
        if arm64_get_boot_el() < 2 || !arm64_mmu_features_vhe() {
            return Err(Status::NOT_SUPPORTED);
        }

        // Set up VTCR_EL2.
        let address_size = ID_AA64MMFR0_EL1.read().pa_range();
        let vmid_16bits =
            matches!(ID_AA64MMFR1_EL1.read().try_vmid_bits(), Ok(AsidSize::Asid16Bits));
        let vtcr = configure_vtcr(address_size, vmid_16bits);

        let mut cpu_state = kalloc::Box::try_pin_init(pin_init!(Self {
            vtcr,
            cpu_mask: 0,
            vmid_allocator <- VmidAllocator::init(),
        } ? Status))?;

        if !vmid_16bits {
            cpu_state.vmid_allocator.reset(u16::from(u8::MAX))?;
        }

        // Set up EL2 for all online CPUs.
        let cpu_state_ref: &Self = &cpu_state;
        let cpu_mask = percpu_exec(|cpu_num| cpu_state_ref.on_task(cpu_num));
        *cpu_state.as_mut().project().cpu_mask = cpu_mask;
        if cpu_mask != mp::get_online_mask() {
            return Err(Status::NOT_SUPPORTED);
        }

        Ok(cpu_state)
    }

    /// Allocates a VMID.
    fn alloc_vmid(&self) -> Result<u16, Status> {
        self.vmid_allocator.try_alloc()
    }

    /// Frees a VMID.
    fn free_vmid(&self, id: u16) -> Result<(), Status> {
        self.vmid_allocator.free(id)
    }
}

#[pinned_drop]
impl PinnedDrop for El2CpuState {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
        unsafe { sync_exec(MpIpiTarget::Mask, self.cpu_mask, el2_off_task) };
    }
}

/// Allocates a virtual machine ID, initializing per-CPU EL2 state if this is the first guest.
///
/// # Safety-usable invariant
///
/// When this returns `Ok(vmid)`:
///
/// - Provided no CPU is hotplugged online (or cycled offline/online) while [`alloc_vmid`] runs or
///   while any VMID remains allocated, the kernel is executing at EL2 with `FEAT_VHE` enabled, and
///   `El2CpuState` is active (with `VTCR_EL2` - including `VTCR_EL2.VS` matching the returned
///   VMID's width - configured and `MAINTENANCE_VECTOR` unmasked on all online CPUs) until
///   [`free_vmid`] is called with `vmid`.
/// - `vmid` is non-zero and within the active hardware VMID width (`1..u16::from(u8::MAX)` for
///   8-bit, or `1..u16::MAX` for 16-bit).
/// - `vmid` will not be returned by another [`alloc_vmid`] call until it is passed to
///   [`free_vmid`].
// TODO(https://fxbug.dev/572853263): Coordinate EL2 setup/teardown with `HotplugLock` / CPU
// hotplug once guest lifetime is managed in Rust.
pub(super) fn alloc_vmid() -> Result<u16, Status> {
    ksync::lock!(let mut guard = GUEST_STATE.lock_lock());
    if *guard.num_guests() == 0 {
        let cpu_state = El2CpuState::create()?;
        *guard.as_mut().el2_cpu_state_mut() = Some(SendEl2CpuState(cpu_state));
    }
    let vmid = match guard.el2_cpu_state().as_ref().unwrap().0.alloc_vmid() {
        Ok(vmid) => vmid,
        Err(status) => {
            if *guard.num_guests() == 0 {
                *guard.as_mut().el2_cpu_state_mut() = None;
            }
            return Err(status);
        }
    };
    *guard.as_mut().num_guests_mut() += 1;
    Ok(vmid)
}

/// Frees a virtual machine ID, tearing down per-CPU EL2 state if this was the last guest.
///
/// # Safety
///
/// The caller must ensure that `id` is a currently allocated, unfreed VMID returned by
/// [`alloc_vmid`], that every `Vcpu` assigned `id` has already been destroyed and every
/// `ArchVmAspace` assigned `id` has detached/flushed `id` (or been destroyed), and that `id` is
/// not used during or after this call unless reallocated.
pub(super) unsafe fn free_vmid(id: u16) -> Result<(), Status> {
    ksync::lock!(let mut guard = GUEST_STATE.lock_lock());
    guard.el2_cpu_state().as_ref().unwrap().0.free_vmid(id)?;
    *guard.as_mut().num_guests_mut() -= 1;
    if *guard.num_guests() == 0 {
        *guard.as_mut().el2_cpu_state_mut() = None;
    }
    Ok(())
}

/// Unit tests for the ARM64 EL2 CPU state and VMID allocator.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_el2_cpu_state")]
mod tests {
    use super::{
        MMU_VTCR_EL2_FLAGS, PhysicalAddressSize, VirtualizationTranslationControlRegister,
        VmidAllocator, configure_vtcr,
    };
    use unittest::{assert_ok, expect_eq, expect_err, expect_false, expect_true, unwrap_ok};
    use zx_status::Status;

    /// Verifies that `configure_vtcr` preserves `MMU_VTCR_EL2_FLAGS` while setting `PS` and `VS`.
    #[test]
    fn configure_vtcr_sets_ps_and_vs() {
        let vtcr_8bit = configure_vtcr(PhysicalAddressSize::Pa40Bits, false);
        expect_eq!(vtcr_8bit.ps(), PhysicalAddressSize::Pa40Bits);
        expect_false!(vtcr_8bit.vs());
        let expected_8bit = MMU_VTCR_EL2_FLAGS
            | ((PhysicalAddressSize::Pa40Bits as u64)
                << VirtualizationTranslationControlRegister::PS_SHIFT);
        expect_eq!(vtcr_8bit.bits(), expected_8bit);

        let vtcr_16bit = configure_vtcr(PhysicalAddressSize::Pa48Bits, true);
        expect_eq!(vtcr_16bit.ps(), PhysicalAddressSize::Pa48Bits);
        expect_true!(vtcr_16bit.vs());
        let expected_16bit = MMU_VTCR_EL2_FLAGS
            | ((PhysicalAddressSize::Pa48Bits as u64)
                << VirtualizationTranslationControlRegister::PS_SHIFT)
            | (1u64 << VirtualizationTranslationControlRegister::VS_SHIFT);
        expect_eq!(vtcr_16bit.bits(), expected_16bit);
    }

    /// Verifies that `VmidAllocator` allocates starting at 1 and respects an 8-bit `reset` bound.
    #[test]
    fn vmid_allocator_8bit_reset() {
        let allocator = unwrap_ok!(kalloc::Box::try_pin_init(VmidAllocator::init()));
        expect_eq!(unwrap_ok!(allocator.try_alloc()), 1);
        assert_ok!(allocator.free(1));

        assert_ok!(allocator.reset(u16::from(u8::MAX)));
        for expected in 1..u16::from(u8::MAX) {
            expect_eq!(unwrap_ok!(allocator.try_alloc()), expected);
        }
        expect_err!(allocator.try_alloc(), Status::NO_RESOURCES);

        assert_ok!(allocator.free(42));
        expect_eq!(unwrap_ok!(allocator.try_alloc()), 42);
    }
}
