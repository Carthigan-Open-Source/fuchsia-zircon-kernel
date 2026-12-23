// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Trait and concrete handle for CPU power domain power level controllers.

use core::mem::{align_of, size_of};
#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
use core::sync::atomic::{AtomicU64, Ordering};

use zx_status::Status;

#[cfg(not(feature = "userspace"))]
use super::pdev_power_level_controller::PDevPowerLevelController;

/// Supported power level control interfaces.
#[repr(u64)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum ControlInterface {
    /// In-kernel CPU driver control interface.
    #[default]
    CpuDriver = 0,
    /// ARM Power State Coordination Interface (PSCI).
    ArmPsci = 1,
    /// ARM Wait For Interrupt (WFI).
    ArmWfi = 2,
    /// RISC-V Supervisor Binary Interface (SBI).
    RiscvSbi = 3,
    /// RISC-V Wait For Interrupt (WFI).
    RiscvWfi = 4,
}

/// Returns the string representation of `control_interface`.
#[cfg(not(feature = "userspace"))]
#[inline]
pub const fn to_string(control_interface: ControlInterface) -> &'static str {
    match control_interface {
        ControlInterface::CpuDriver => "CPU_DRIVER",
        ControlInterface::ArmPsci => "ARM_PSCI",
        ControlInterface::ArmWfi => "ARM_WFI",
        ControlInterface::RiscvSbi => "RISCV_SBI",
        ControlInterface::RiscvWfi => "RISCV_WFI",
    }
}

/// Represents a requested power level update to be executed at a later stage.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PowerLevelUpdateRequest {
    /// Domain ID where the request is originating from.
    pub domain_id: u32,

    /// Target ID of the device or domain that should be transitioned.
    pub target_id: u32,

    /// Interface this request should be routed to.
    pub control: ControlInterface,

    /// Argument used for transitioning through the control interface.
    pub control_argument: u64,

    /// Options that determine what `target_id` is. This is determined by the
    /// power level being transitioned to.
    pub options: u32,
}

zr::static_assert!(size_of::<ControlInterface>() == 8);
zr::static_assert!(align_of::<ControlInterface>() == 8);
zr::static_assert!(size_of::<PowerLevelUpdateRequest>() == 32);
zr::static_assert!(align_of::<PowerLevelUpdateRequest>() == 8);

/// Trait for power level controllers that can control the active power levels of CPU power
/// domains.
pub trait PowerLevelController {
    /// Posts a pending request making it available for the entity in charge of executing the
    /// transition. This method must be complemented by an acknowledgment of a transition.
    fn post(&self, pending: &PowerLevelUpdateRequest) -> Result<u32, Status>;

    /// Returns the current device-specific power level (i.e. the value passed as a control
    /// argument) for the given `domain_id`, if supported by the controller.
    ///
    /// May be implemented by in-kernel CPU drivers that are capable of querying the current
    /// hardware state.
    #[inline]
    fn get_current_power_level(&self, _domain_id: u32) -> Result<u64, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Unique id of the `PowerLevelController`, used for validation.
    fn id(&self) -> u64;

    /// Returns the control interface this power level controller implements.
    fn control_interface(&self) -> ControlInterface;
}

/// Sentinel stored in [`TestPowerLevelController::current_power_level`] indicating no current
/// power level is configured.
#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
const TEST_POWER_LEVEL_NONE: u64 = u64::MAX;

/// Test [`PowerLevelController`] with an optional configurable current power level.
#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
#[derive(Debug)]
pub struct TestPowerLevelController {
    /// Configured current power level returned by [`Self::get_current_power_level`], or
    /// [`TEST_POWER_LEVEL_NONE`] when unset.
    current_power_level: AtomicU64,
}

#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
impl TestPowerLevelController {
    /// Creates a new [`TestPowerLevelController`] with no current power level set.
    #[inline]
    pub const fn new() -> Self {
        Self { current_power_level: AtomicU64::new(TEST_POWER_LEVEL_NONE) }
    }

    /// Sets or clears the current power level returned by [`Self::get_current_power_level`].
    #[cfg(all(test, feature = "userspace"))]
    #[inline]
    pub(super) fn set_current_power_level(&self, level: Option<u64>) {
        assert!(level != Some(TEST_POWER_LEVEL_NONE));
        let encoded = level.unwrap_or(TEST_POWER_LEVEL_NONE);
        self.current_power_level.store(encoded, Ordering::Relaxed);
    }
}

#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
impl Default for TestPowerLevelController {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
impl PowerLevelController for TestPowerLevelController {
    #[inline]
    fn post(&self, _pending: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        Ok(0)
    }

    #[inline]
    fn get_current_power_level(&self, _domain_id: u32) -> Result<u64, Status> {
        let encoded = self.current_power_level.load(Ordering::Relaxed);
        if encoded == TEST_POWER_LEVEL_NONE { Err(Status::NOT_SUPPORTED) } else { Ok(encoded) }
    }

    #[inline]
    fn id(&self) -> u64 {
        0
    }

    #[inline]
    fn control_interface(&self) -> ControlInterface {
        ControlInterface::CpuDriver
    }
}

/// Closed handle wrapping a concrete [`PowerLevelController`] implementation.
pub struct PowerLevelControllerHandle(PowerLevelControllerInner);

enum PowerLevelControllerInner {
    /// Platform device (pdev) power level controller.
    #[cfg(not(feature = "userspace"))]
    PDev(PDevPowerLevelController),
    /// Unit test power level controller (host and kernel unit tests).
    #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
    Test(TestPowerLevelController),
}

impl PowerLevelControllerHandle {
    /// Wraps a [`PDevPowerLevelController`] in a [`PowerLevelControllerHandle`].
    #[cfg(not(feature = "userspace"))]
    #[inline]
    pub const fn from_pdev(controller: PDevPowerLevelController) -> Self {
        Self(PowerLevelControllerInner::PDev(controller))
    }

    /// Wraps a [`TestPowerLevelController`] in a [`PowerLevelControllerHandle`].
    #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
    #[inline]
    pub(super) const fn from_test(controller: TestPowerLevelController) -> Self {
        Self(PowerLevelControllerInner::Test(controller))
    }

    /// Returns a reference to the wrapped [`TestPowerLevelController`].
    #[cfg(all(test, feature = "userspace"))]
    #[inline]
    pub(super) fn as_test(&self) -> &TestPowerLevelController {
        match &self.0 {
            PowerLevelControllerInner::Test(controller) => controller,
        }
    }

    /// Posts a pending request making it available for the entity in charge of executing the
    /// transition. This method must be complemented by an acknowledgment of a transition.
    #[inline]
    pub fn post(&self, pending: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => controller.post(pending),
            #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
            PowerLevelControllerInner::Test(controller) => controller.post(pending),
        }
    }

    /// Returns the current device-specific power level (i.e. the value passed as a control
    /// argument) for the given `domain_id`, if supported by the controller.
    #[inline]
    pub fn get_current_power_level(&self, domain_id: u32) -> Result<u64, Status> {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => {
                controller.get_current_power_level(domain_id)
            }
            #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
            PowerLevelControllerInner::Test(controller) => {
                controller.get_current_power_level(domain_id)
            }
        }
    }

    /// Unique id of the `PowerLevelController`, used for validation.
    #[inline]
    pub fn id(&self) -> u64 {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => controller.id(),
            #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
            PowerLevelControllerInner::Test(controller) => controller.id(),
        }
    }

    /// Returns the control interface this power level controller implements.
    #[inline]
    pub fn control_interface(&self) -> ControlInterface {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => controller.control_interface(),
            #[cfg(any(all(test, feature = "userspace"), all(ktest, not(feature = "userspace"))))]
            PowerLevelControllerInner::Test(controller) => controller.control_interface(),
        }
    }
}
