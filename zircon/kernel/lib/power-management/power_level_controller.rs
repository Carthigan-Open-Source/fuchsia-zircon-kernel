// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Base trait and shared state for CPU power domain power level controllers.

use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicBool, Ordering};

use fbl::RefPtr;
use zx_status::Status;

#[cfg(not(feature = "userspace"))]
use super::pdev_power_level_controller::PDevPowerLevelController;
#[cfg(all(ktest, not(feature = "userspace")))]
use super::power_management_tests::FakePowerLevelController;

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

/// Base state shared by all [`PowerLevelController`] implementations.
#[derive(Debug)]
pub struct PowerLevelControllerBase {
    /// Implementations will determine when to switch this flag. The flag must always
    /// be initialized as true.
    serving: AtomicBool,
    /// Control interface this power level controller implements.
    control_interface: ControlInterface,
}

impl PowerLevelControllerBase {
    /// Creates a new `PowerLevelControllerBase` for `control_interface` with `serving` initialized
    /// to `true`.
    #[inline]
    pub const fn new(control_interface: ControlInterface) -> Self {
        Self { serving: AtomicBool::new(true), control_interface }
    }

    /// Determines whether the controller is serving requests or not.
    ///
    /// Allows scheduler instances to interrogate whether they should consider any active power
    /// levels or not.
    #[inline]
    pub fn is_serving(&self) -> bool {
        // Relaxed suffices: `serving` is an independent status flag that does not synchronize
        // other memory accesses.
        self.serving.load(Ordering::Relaxed)
    }

    /// Returns the control interface this power level controller implements.
    #[inline]
    pub const fn control_interface(&self) -> ControlInterface {
        self.control_interface
    }
}

/// Trait for power level controllers that can control the active power levels of CPU power
/// domains.
pub trait PowerLevelController {
    /// Returns a reference to the embedded [`PowerLevelControllerBase`] member.
    fn base(&self) -> &PowerLevelControllerBase;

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

    /// Determines whether the controller is serving requests or not.
    ///
    /// Allows scheduler instances to interrogate whether they should consider any active power
    /// levels or not.
    #[inline]
    fn is_serving(&self) -> bool {
        self.base().is_serving()
    }

    /// Returns the control interface this power level controller implements.
    #[inline]
    fn control_interface(&self) -> ControlInterface {
        self.base().control_interface()
    }
}

/// Test [`PowerLevelController`] with an optional configurable current power level.
#[cfg(all(test, feature = "userspace"))]
#[fbl::ref_counted]
#[derive(Debug, fbl::Recyclable)]
#[repr(C)]
pub(super) struct TestPowerLevelController {
    /// Base state shared by all [`PowerLevelController`] implementations.
    base: PowerLevelControllerBase,
    /// Configured current power level returned by [`Self::get_current_power_level`].
    current_power_level: std::sync::Mutex<Option<u64>>,
}

#[cfg(all(test, feature = "userspace"))]
impl TestPowerLevelController {
    /// Allocates and initializes a new [`TestPowerLevelController`] with no current power level
    /// set.
    pub(super) fn create() -> Result<RefPtr<Self>, Status> {
        fbl::make_ref_counted!(Self {
            base: PowerLevelControllerBase::new(ControlInterface::CpuDriver),
            current_power_level: std::sync::Mutex::new(None),
        })
        .map_err(|_| Status::NO_MEMORY)
    }

    /// Sets or clears the current power level returned by [`Self::get_current_power_level`].
    pub(super) fn set_current_power_level(&self, level: Option<u64>) {
        *self.current_power_level.lock().unwrap() = level;
    }
}

#[cfg(all(test, feature = "userspace"))]
impl PowerLevelController for TestPowerLevelController {
    #[inline]
    fn base(&self) -> &PowerLevelControllerBase {
        &self.base
    }

    #[inline]
    fn post(&self, _pending: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        Ok(0)
    }

    #[inline]
    fn get_current_power_level(&self, _domain_id: u32) -> Result<u64, Status> {
        self.current_power_level.lock().unwrap().ok_or(Status::NOT_SUPPORTED)
    }

    #[inline]
    fn id(&self) -> u64 {
        0
    }
}

/// Closed handle wrapping a reference-counted concrete [`PowerLevelController`] implementation.
#[derive(Clone)]
pub struct PowerLevelControllerHandle(PowerLevelControllerInner);

#[derive(Clone)]
enum PowerLevelControllerInner {
    /// Platform device (pdev) power level controller.
    #[cfg(not(feature = "userspace"))]
    PDev(RefPtr<PDevPowerLevelController>),
    /// Kernel unit test fake power level controller.
    #[cfg(all(ktest, not(feature = "userspace")))]
    Fake(RefPtr<FakePowerLevelController>),
    /// Userspace unit test power level controller.
    #[cfg(all(test, feature = "userspace"))]
    Test(RefPtr<TestPowerLevelController>),
}

impl PowerLevelControllerHandle {
    /// Wraps a [`PDevPowerLevelController`] in a [`PowerLevelControllerHandle`].
    #[cfg(not(feature = "userspace"))]
    #[inline]
    pub const fn from_pdev(controller: RefPtr<PDevPowerLevelController>) -> Self {
        Self(PowerLevelControllerInner::PDev(controller))
    }

    /// Wraps a [`FakePowerLevelController`] in a [`PowerLevelControllerHandle`].
    #[cfg(all(ktest, not(feature = "userspace")))]
    #[inline]
    pub(super) const fn from_fake(controller: RefPtr<FakePowerLevelController>) -> Self {
        Self(PowerLevelControllerInner::Fake(controller))
    }

    /// Wraps a [`TestPowerLevelController`] in a [`PowerLevelControllerHandle`].
    #[cfg(all(test, feature = "userspace"))]
    #[inline]
    pub(super) const fn from_test(controller: RefPtr<TestPowerLevelController>) -> Self {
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

    /// Returns a reference to the embedded [`PowerLevelControllerBase`] member.
    #[inline]
    fn base(&self) -> &PowerLevelControllerBase {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => controller.base(),
            #[cfg(all(ktest, not(feature = "userspace")))]
            PowerLevelControllerInner::Fake(controller) => controller.base(),
            #[cfg(all(test, feature = "userspace"))]
            PowerLevelControllerInner::Test(controller) => controller.base(),
        }
    }

    /// Posts a pending request making it available for the entity in charge of executing the
    /// transition. This method must be complemented by an acknowledgment of a transition.
    #[inline]
    pub fn post(&self, pending: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        match &self.0 {
            #[cfg(not(feature = "userspace"))]
            PowerLevelControllerInner::PDev(controller) => controller.post(pending),
            #[cfg(all(ktest, not(feature = "userspace")))]
            PowerLevelControllerInner::Fake(controller) => controller.post(pending),
            #[cfg(all(test, feature = "userspace"))]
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
            #[cfg(all(ktest, not(feature = "userspace")))]
            PowerLevelControllerInner::Fake(controller) => {
                controller.get_current_power_level(domain_id)
            }
            #[cfg(all(test, feature = "userspace"))]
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
            #[cfg(all(ktest, not(feature = "userspace")))]
            PowerLevelControllerInner::Fake(controller) => controller.id(),
            #[cfg(all(test, feature = "userspace"))]
            PowerLevelControllerInner::Test(controller) => controller.id(),
        }
    }

    /// Determines whether the controller is serving requests or not.
    ///
    /// Allows scheduler instances to interrogate whether they should consider any active power
    /// levels or not.
    #[inline]
    pub fn is_serving(&self) -> bool {
        self.base().is_serving()
    }

    /// Returns the control interface this power level controller implements.
    #[inline]
    pub fn control_interface(&self) -> ControlInterface {
        self.base().control_interface()
    }
}
