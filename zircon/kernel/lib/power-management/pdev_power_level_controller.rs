// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Platform device power level controller.

use zx_status::Status;
use zx_types::ZX_KOID_INVALID;

use super::energy_model::PowerDomainSet;
use super::power_level_controller::{
    ControlInterface, PowerLevelController, PowerLevelUpdateRequest,
};
use crate::kernel::scheduler;
use crate::pdev_power::{power_opp_get, power_opp_get_domain_count, power_opp_set};

// Serializes posting a power level request to the pdev driver with updating the scheduler's
// power level bookkeeping for that request.
//
// `post` is reached from `Scheduler::send_pending_power_level_request` on any CPU in a domain,
// with no `queue_lock_` held. Without serialization, two CPUs in the same domain posting
// different levels can have their hardware writes land in one order and their bookkeeping
// updates land in the other, leaving the scheduler believing the domain is at a level the
// hardware is not. Because `PowerState::request_transition` suppresses requests for the level the
// scheduler already believes is active, that disagreement persists until demand moves to a third
// level. See b/576640818.
//
// Lock ordering: each per-domain post lock is acquired with no `queue_lock_` held and is held
// across `scheduler::update_power_level`, which acquires the `queue_lock_` of every CPU in that
// domain. These locks are therefore strictly outer to `queue_lock_` and to the pdev driver's own
// locks (which `power_opp_get` may take under `queue_lock_`), and must never be acquired with any
// of those held or nested with one another. Each lock is placed on its own exclusive cache line so
// independent domains post concurrently without lock or cache-line contention.
// Number of per-domain post spinlocks. `PowerDomainSet::MAX_POWER_DOMAINS` bounds the number of
// power domains in a set rather than numeric domain IDs; domain IDs `>= POST_LOCK_COUNT`
// deliberately alias modulo `POST_LOCK_COUNT`, which preserves correctness and only shares
// contention across aliased IDs.
const POST_LOCK_COUNT: usize = 4;
zr::static_assert!(POST_LOCK_COUNT >= PowerDomainSet::MAX_POWER_DOMAINS);

crate::ksync_kernel::declare_singleton_spinlock!(PostLock0, cpu_align_exclusive);
crate::ksync_kernel::declare_singleton_spinlock!(PostLock1, cpu_align_exclusive);
crate::ksync_kernel::declare_singleton_spinlock!(PostLock2, cpu_align_exclusive);
crate::ksync_kernel::declare_singleton_spinlock!(PostLock3, cpu_align_exclusive);

/// Acquires the per-domain post spinlock for `domain_id` and executes `f` with the selected
/// lock's address.
fn with_domain_post_lock_and_addr<R>(
    domain_id: u32,
    f: impl FnOnce(usize) -> Result<R, Status>,
) -> Result<R, Status> {
    // Callers have already validated `domain_id < domain_count` and posting must not fail on lock
    // selection; wrapping modulo `POST_LOCK_COUNT` is deliberate and safe because aliasing onto a
    // shared spinlock preserves serialization.
    match (domain_id as usize) % POST_LOCK_COUNT {
        0 => {
            ksync::lock!(PostLock0::lock());
            f(core::ptr::from_ref(PostLock0::get()) as usize)
        }
        1 => {
            ksync::lock!(PostLock1::lock());
            f(core::ptr::from_ref(PostLock1::get()) as usize)
        }
        2 => {
            ksync::lock!(PostLock2::lock());
            f(core::ptr::from_ref(PostLock2::get()) as usize)
        }
        _ => {
            ksync::lock!(PostLock3::lock());
            f(core::ptr::from_ref(PostLock3::get()) as usize)
        }
    }
}

/// Acquires the per-domain post spinlock for `domain_id` and executes `f`.
#[inline]
fn with_domain_post_lock<R>(
    domain_id: u32,
    f: impl FnOnce() -> Result<R, Status>,
) -> Result<R, Status> {
    with_domain_post_lock_and_addr(domain_id, |_| f())
}

/// Power level controller backed by the platform device (pdev) power driver.
#[derive(Clone, Copy, Debug)]
pub struct PDevPowerLevelController {
    domain_count: usize,
}

impl PDevPowerLevelController {
    /// Creates a `PDevPowerLevelController` after validating `domain_id` against
    /// `get_domain_count`.
    fn get_with(
        domain_id: u32,
        get_domain_count: impl FnOnce() -> Result<usize, Status>,
    ) -> Result<Self, Status> {
        let domain_count = get_domain_count()?;
        if (domain_id as usize) >= domain_count {
            return Err(Status::OUT_OF_RANGE);
        }
        Ok(Self { domain_count })
    }

    /// Returns a `PDevPowerLevelController` after validating `domain_id`.
    pub fn get(domain_id: u32) -> Result<Self, Status> {
        Self::get_with(domain_id, power_opp_get_domain_count)
    }

    /// Returns whether the pdev power level controller is supported according to
    /// `get_domain_count`.
    fn is_supported_with(get_domain_count: impl FnOnce() -> Result<usize, Status>) -> bool {
        get_domain_count().is_ok_and(|count| count > 0)
    }

    /// Returns whether the pdev power level controller is supported on this platform.
    pub fn is_supported() -> bool {
        Self::is_supported_with(power_opp_get_domain_count)
    }

    /// Returns the number of domains supported by this controller.
    #[inline]
    pub const fn domain_count(&self) -> usize {
        self.domain_count
    }

    /// Validates `pending`, acquires the per-domain post spinlock, applies `opp_set`, and
    /// notifies `update_level`.
    fn post_with(
        &self,
        pending: &PowerLevelUpdateRequest,
        opp_set: impl FnOnce(u32, u64) -> Result<(), Status>,
        update_level: impl FnOnce(u32, u64, ControlInterface, u64) -> Result<u32, Status>,
    ) -> Result<u32, Status> {
        // Validate the inputs as defense-in-depth in case the pdev driver does not
        // validate them.
        if pending.control != ControlInterface::CpuDriver {
            return Err(Status::NOT_SUPPORTED);
        }
        if (pending.domain_id as usize) >= self.domain_count() {
            return Err(Status::OUT_OF_RANGE);
        }

        // Hold the domain's post lock across both the hardware write and the bookkeeping update so
        // that the scheduler's active power level always reflects the most recent hardware write.
        // See the lock declarations above for the rationale and ordering.
        with_domain_post_lock(pending.domain_id, || {
            opp_set(pending.domain_id, pending.control_argument)?;
            update_level(
                pending.domain_id,
                self.id(),
                self.control_interface(),
                pending.control_argument,
            )
        })
    }

    /// Validates `domain_id` and queries the current OPP via `opp_get`.
    fn get_current_power_level_with(
        &self,
        domain_id: u32,
        opp_get: impl FnOnce(u32) -> Result<u64, Status>,
    ) -> Result<u64, Status> {
        // Validate the input as defense-in-depth in case the pdev driver does not
        // validate it.
        if (domain_id as usize) >= self.domain_count() {
            return Err(Status::OUT_OF_RANGE);
        }
        opp_get(domain_id)
    }
}

impl PowerLevelController for PDevPowerLevelController {
    fn post(&self, pending: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        self.post_with(pending, power_opp_set, scheduler::update_power_level)
    }

    fn get_current_power_level(&self, domain_id: u32) -> Result<u64, Status> {
        self.get_current_power_level_with(domain_id, power_opp_get)
    }

    /// Returns a koid that will never collide with a valid dispatcher koid.
    #[inline]
    fn id(&self) -> u64 {
        ZX_KOID_INVALID
    }

    #[inline]
    fn control_interface(&self) -> ControlInterface {
        ControlInterface::CpuDriver
    }
}

/// Unit tests for `PDevPowerLevelController`.
#[cfg(ktest)]
#[unittest::suite(name = "pdev_power_level_controller")]
mod tests {
    use unittest::{
        assert_eq, assert_true, expect_eq, expect_err, expect_false, expect_true, unwrap_ok,
    };

    use super::{
        ControlInterface, PDevPowerLevelController, PowerLevelController, PowerLevelUpdateRequest,
        Status,
    };

    /// Verifies `PDevPowerLevelController::is_supported_with`.
    #[test]
    fn pdev_power_level_controller_is_supported() {
        // The controller is not supported if retrieving the domain count fails.
        expect_false!(PDevPowerLevelController::is_supported_with(|| Err(Status::NOT_SUPPORTED)));

        // The controller is not supported if the domain count is 0.
        expect_false!(PDevPowerLevelController::is_supported_with(|| Ok(0)));

        // The controller is supported if the domain count is greater than 0.
        expect_true!(PDevPowerLevelController::is_supported_with(|| Ok(2)));
    }

    /// Verifies `PDevPowerLevelController::get_with` and `post_with` validation.
    #[test]
    fn pdev_power_level_controller_post_validation() {
        // Errors from retrieving the domain count are propagated on creation.
        expect_err!(
            PDevPowerLevelController::get_with(0, || Err(Status::BAD_STATE)),
            Status::BAD_STATE
        );

        // `domain_id` is checked against domain count during creation.
        expect_err!(PDevPowerLevelController::get_with(2, || Ok(2)), Status::OUT_OF_RANGE);

        let controller = unwrap_ok!(PDevPowerLevelController::get_with(0, || Ok(2)));
        expect_eq!(controller.domain_count(), 2usize);

        // Requests not matching `CpuDriver` are rejected without invoking `opp_set`.
        let request_wfi = PowerLevelUpdateRequest {
            domain_id: 0,
            target_id: 0,
            control: ControlInterface::ArmWfi,
            control_argument: 1,
            options: 0,
        };
        let mut opp_set_called = false;
        expect_err!(
            controller.post_with(
                &request_wfi,
                |_, _| {
                    opp_set_called = true;
                    Ok(())
                },
                |_, _, _, _| Ok(0),
            ),
            Status::NOT_SUPPORTED
        );
        expect_false!(opp_set_called);

        // Out-of-range `domain_id` (`2 >= 2`) is rejected without invoking `opp_set`.
        let request_oob = PowerLevelUpdateRequest {
            domain_id: 2,
            target_id: 2,
            control: ControlInterface::CpuDriver,
            control_argument: 1,
            options: 0,
        };
        expect_err!(
            controller.post_with(
                &request_oob,
                |_, _| {
                    opp_set_called = true;
                    Ok(())
                },
                |_, _, _, _| Ok(0),
            ),
            Status::OUT_OF_RANGE
        );
        expect_false!(opp_set_called);

        // Errors from `opp_set` abort before updating scheduler bookkeeping.
        let request_valid = PowerLevelUpdateRequest {
            domain_id: 0,
            target_id: 0,
            control: ControlInterface::CpuDriver,
            control_argument: 1,
            options: 0,
        };
        let mut update_called = false;
        expect_err!(
            controller.post_with(
                &request_valid,
                |_, _| Err(Status::IO),
                |_, _, _, _| {
                    update_called = true;
                    Ok(0)
                },
            ),
            Status::IO
        );
        expect_false!(update_called);

        // Valid request invokes `opp_set` and then forwards `(domain_id, id, interface, arg)`.
        let mut seen_opp: Option<(u32, u64)> = None;
        let mut seen_update: Option<(u32, u64, ControlInterface, u64)> = None;
        let res = controller.post_with(
            &request_valid,
            |domain_id, arg| {
                seen_opp = Some((domain_id, arg));
                Ok(())
            },
            |domain_id, id, interface, arg| {
                seen_update = Some((domain_id, id, interface, arg));
                Ok(0x5)
            },
        );
        expect_eq!(unwrap_ok!(res), 0x5u32);
        expect_true!(seen_opp == Some((0, 1)));
        expect_true!(seen_update == Some((0, controller.id(), ControlInterface::CpuDriver, 1)));
    }

    /// Verifies `PDevPowerLevelController::get_current_power_level_with` validation.
    #[test]
    fn pdev_power_level_controller_get_power_level_validation() {
        let controller = unwrap_ok!(PDevPowerLevelController::get_with(0, || Ok(2)));

        // Out-of-range `domain_id` (`2 >= 2`) is rejected without calling `opp_get`.
        let mut opp_get_called = false;
        expect_err!(
            controller.get_current_power_level_with(2, |_| {
                opp_get_called = true;
                Ok(42)
            }),
            Status::OUT_OF_RANGE
        );
        expect_false!(opp_get_called);

        // Valid domain query returns the value fetched from the pdev backend.
        let mut queried_domain = u32::MAX;
        let current_power_level_result = controller.get_current_power_level_with(0, |domain_id| {
            queried_domain = domain_id;
            Ok(42)
        });
        assert_eq!(unwrap_ok!(current_power_level_result), 42u64);
        expect_eq!(queried_domain, 0u32);
    }

    /// Verifies per-domain post spinlocks are isolated, distinct per domain, and wrap stably.
    #[test]
    fn pdev_power_level_controller_per_domain_post_locks() {
        use crate::kernel::align::is_in_cpu_align_exclusive;

        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(super::PostLock0::get())));
        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(super::PostLock1::get())));
        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(super::PostLock2::get())));
        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(super::PostLock3::get())));

        let mut lock_addrs = [0usize; super::POST_LOCK_COUNT];
        for (idx, slot) in lock_addrs.iter_mut().enumerate() {
            let domain_id = idx as u32;
            let addr = super::with_domain_post_lock_and_addr(domain_id, Ok);
            assert_true!(addr.is_ok());
            *slot = addr.unwrap();
        }
        for i in 0..super::POST_LOCK_COUNT {
            for j in (i + 1)..super::POST_LOCK_COUNT {
                expect_true!(lock_addrs[i] != lock_addrs[j]);
            }
            let wrapped_id = (i + super::POST_LOCK_COUNT) as u32;
            let wrapped_addr = super::with_domain_post_lock_and_addr(wrapped_id, Ok);
            assert_true!(wrapped_addr.is_ok());
            expect_eq!(wrapped_addr.unwrap(), lock_addrs[i]);
        }

        for domain_id in 0..8u32 {
            let result = super::with_domain_post_lock(domain_id, || Ok(domain_id));
            assert_true!(result.is_ok());
            expect_eq!(result.unwrap(), domain_id);
        }
    }
}
