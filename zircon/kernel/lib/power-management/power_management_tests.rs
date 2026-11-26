// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel unit tests for CPU power level control in the scheduler.

use core::ffi::c_void;

use fbl::{Recyclable, RefPtr, pin_make_ref_counted, ref_counted};
use kprint::kprintln;
use ksync::{KCell, KMutex};
use pin_init::stack_pin_init;
use zx_status::Status;

use super::energy_model::{CppPowerLevelController, EnergyModel, PowerDomain, PowerDomainSet};
use super::power_level_controller::{
    ControlInterface, PowerLevelController, PowerLevelControllerBase, PowerLevelUpdateRequest,
};
use super::power_management_tests_ffi::cpp_power_level_controller_create_fake_for_test;
use crate::arch_rs;
use crate::kernel::deadline::{Deadline, DurationMono};
use crate::kernel::mp::{self, MpIpiTarget};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler::{self, Scheduler};
use crate::kernel::thread::{self, ThreadPtr};
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::kernel::types::cpu_num_to_mask;
use crate::ksync_kernel::TrackedSpinlock;

const IDLE_STATES: usize = 1;
const ACTIVE_LEVELS: usize = 4;
const LOW_POWER_LEVEL: u8 = 0;
const MEDIUM_POWER_LEVEL: u8 = 1;
const HIGH_POWER_LEVEL: u8 = 2;
const MAX_POWER_LEVEL: u8 = 3;

/// Fake [`PowerLevelController`] recording posted power level update requests for tests.
#[ksync::guarded]
#[ref_counted]
#[derive(Recyclable)]
#[repr(C)]
pub(super) struct FakePowerLevelController {
    base: PowerLevelControllerBase,
    #[mutex]
    lock: KMutex<TrackedSpinlock>,
    #[guarded_by(lock)]
    count: usize,
    #[guarded_by(lock)]
    request: Option<PowerLevelUpdateRequest>,
}

impl FakePowerLevelController {
    /// Allocates and initializes a new [`FakePowerLevelController`].
    fn create() -> Result<RefPtr<Self>, Status> {
        pin_make_ref_counted!(Self {
            base: PowerLevelControllerBase::new(ControlInterface::CpuDriver),
            lock <- KMutex::init(),
            count: KCell::new(0),
            request: KCell::new(None),
        })
        .map_err(|_| Status::NO_MEMORY)
    }

    fn request(&self) -> Option<PowerLevelUpdateRequest> {
        ksync::lock!(let guard = self.lock_lock());
        *guard.request()
    }

    fn reset_request(&self) {
        ksync::lock!(let mut guard = self.lock_lock());
        *guard.as_mut().request_mut() = None;
    }

    fn count(&self) -> usize {
        ksync::lock!(let guard = self.lock_lock());
        *guard.count()
    }

    /// Wraps a strong reference to `controller` in a C++ `power_management::PowerLevelController`
    /// and returns the exported raw pointer for [`PowerDomain::create`].
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(ptr)`, `ptr` is a non-null pointer to a live C++
    /// `power_management::PowerLevelController` exported via `fbl::ExportToRawPtr`, transferring
    /// ownership of one strong reference to the caller.
    fn create_cpp_controller(
        controller: &RefPtr<Self>,
    ) -> Result<*mut CppPowerLevelController, Status> {
        let raw_inner = RefPtr::into_raw(RefPtr::clone(controller));
        // SAFETY:
        // - `RefPtr::into_raw` produces a non-null pointer transferring ownership of one strong
        //   reference to `FakePowerLevelController`, and `raw_inner` is not used after this call.
        // - By `cpp_power_level_controller_create_fake_for_test`'s `# Safety` postconditions, it
        //   unconditionally consumes `raw_inner` (releasing it on null/OOM) and on non-null
        //   returns an owned reference exported via `fbl::ExportToRawPtr`.
        let cpp_ptr = unsafe { cpp_power_level_controller_create_fake_for_test(raw_inner) };
        if cpp_ptr.is_null() { Err(Status::NO_MEMORY) } else { Ok(cpp_ptr) }
    }
}

impl PowerLevelController for FakePowerLevelController {
    #[inline]
    fn base(&self) -> &PowerLevelControllerBase {
        &self.base
    }

    fn post(&self, request: &PowerLevelUpdateRequest) -> Result<u32, Status> {
        ksync::lock!(let mut guard = self.lock_lock());
        let fields = guard.as_mut().fields_mut();
        *fields.request = Some(*request);
        *fields.count += 1;
        Ok(0)
    }

    #[inline]
    fn id(&self) -> u64 {
        0
    }
}

/// RAII test fixture that installs a single-CPU [`PowerDomain`] backed by a
/// [`FakePowerLevelController`] on the calling CPU's [`Scheduler`] and restores the previous
/// domain set and active power level on drop.
struct TestDomainFixture {
    scheduler: &'static Scheduler,
    controller: RefPtr<FakePowerLevelController>,
    domain: RefPtr<PowerDomain>,
    previous_domain_set: PowerDomainSet,
    restore_power_level: Option<u8>,
}

impl TestDomainFixture {
    /// Creates a new [`TestDomainFixture`] bound to the current CPU's [`Scheduler`].
    ///
    /// It doesn't matter if the test thread subsequently migrates to another CPU, since power
    /// level requests can be initiated from a different CPU than the target CPU.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the returned [`TestDomainFixture`] is dropped only when the
    /// bound [`Scheduler`]'s `queue_lock_` is not held by the current CPU.
    unsafe fn new() -> Result<Self, Status> {
        let scheduler = &PerCpu::get_current().scheduler;
        let mut energy_model = EnergyModel::create_for_test(IDLE_STATES, ACTIVE_LEVELS);
        let controller = FakePowerLevelController::create()?;
        let cpp_controller = FakePowerLevelController::create_cpp_controller(&controller)?;
        // SAFETY:
        // - `energy_model` is a valid initialized `EnergyModel`.
        // - By the safety-usable invariant of `FakePowerLevelController::create_cpp_controller`,
        //   `cpp_controller` is a non-null pointer exported via `fbl::ExportToRawPtr`, and
        //   ownership of its strong reference count is transferred to `PowerDomain::create`.
        let domain = unsafe {
            PowerDomain::create(
                1,
                cpu_num_to_mask(scheduler.this_cpu()) as u64,
                &mut energy_model,
                cpp_controller,
            )
        }?;

        let restore_power_level = scheduler.get_active_power_level();
        let previous_domain_set =
            scheduler.exchange_power_domain_set(PowerDomainSet::create_for_test(Some(&domain)));

        Ok(Self { scheduler, controller, domain, previous_domain_set, restore_power_level })
    }

    fn domain_ptr(&self) -> *const PowerDomain {
        RefPtr::as_ptr(&self.domain)
    }

    fn installed_domain_ptr(&self) -> *const PowerDomain {
        self.scheduler
            .get_power_domain_for_testing()
            .as_ref()
            .map_or(core::ptr::null(), RefPtr::as_ptr)
    }
}

impl Drop for TestDomainFixture {
    fn drop(&mut self) {
        self.scheduler.exchange_power_domain_set(core::mem::take(&mut self.previous_domain_set));
        if let Some(level) = self.restore_power_level {
            // SAFETY: `self.scheduler` is a live initialized `'static` `Scheduler`, and by
            // `TestDomainFixture::new`'s `# Safety` contract its `queue_lock_` is not held by the
            // current CPU when `self` drops.
            let status = Status::ok(unsafe { self.scheduler.update_active_power_level(level) });
            debug_assert!(status.is_ok());
        }
        // Wait for all online CPUs to pass an interrupt-enabled quiescent point before dropping
        // `self.domain` and `self.controller`. `cpp_scheduler_power_state_post_update_request`
        // runs with interrupts disabled and an active `ChainLockTransaction`, temporarily dropping
        // `queue_lock_` around `Post` and `controller.reset()`. Synchronizing via `mp::sync_exec`
        // after `exchange_power_domain_set` guarantees any in-flight `controller.reset()` has
        // completed while `self.domain` still holds a reference, preventing the final refcount
        // drop (and heap deallocation under `TheHeapLock`) from running with interrupts disabled.
        //
        // SAFETY: `target` is `MpIpiTarget::All` (not `MpIpiTarget::AllButLocal`), so
        // `mp::sync_exec` does not require interrupts to be disabled on the calling CPU.
        unsafe {
            mp::sync_exec(MpIpiTarget::All, 0, || {});
        }
    }
}

/// Kernel CPU power level controller tests.
#[unittest::suite(name = "pm_controller")]
mod tests {
    use unittest::{assert_eq, assert_ge, assert_ne, assert_ok, expect_eq, unwrap_ok, unwrap_some};

    macro_rules! expect_controller_request {
        ($fixture:expr, $level:expr) => {{
            let request = unwrap_some!($fixture.controller.request());
            expect_eq!(request.control, ControlInterface::CpuDriver);
            expect_eq!(request.control_argument, u64::from($level));
            expect_eq!(request.domain_id, $fixture.domain.id());
            expect_eq!(request.options, 0u32);
            expect_eq!(request.target_id, $fixture.domain.id());
        }};
    }

    /// Scheduler flushes pending requests to the controller.
    #[test]
    fn scheduler_flushes_pending_control_requests() {
        // SAFETY: `fixture` drops at scope exit in normal thread context with `queue_lock_` unheld.
        let fixture = unwrap_ok!(unsafe { TestDomainFixture::new() });
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        expect_eq!(fixture.scheduler.get_idle_power_nw_for_testing(), 0u64);

        let reschedule_target_cpu = || {
            // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
            let current = unsafe { ThreadPtr::current() };
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held.
            let previous_affinity =
                unsafe { current.set_cpu_affinity(cpu_num_to_mask(fixture.scheduler.this_cpu())) };
            thread::r#yield();
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        };

        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        assert_ok!(Status::ok(unsafe {
            fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL)
        }));
        reschedule_target_cpu();
        expect_eq!(
            fixture.scheduler.get_idle_power_nw_for_testing(),
            u64::from(MAX_POWER_LEVEL + 1) * 10
        );

        // Request a transition to each active power level.
        for (index, power_level) in
            [LOW_POWER_LEVEL, MEDIUM_POWER_LEVEL, HIGH_POWER_LEVEL, MAX_POWER_LEVEL]
                .into_iter()
                .enumerate()
        {
            // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_`
            // is not held.
            unsafe {
                fixture.scheduler.request_power_level_for_testing(power_level);
            }

            let count = index + 1;
            while fixture.controller.count() < count {
                let _ = thread::sleep_relative(DurationMono::from_millis(1));
            }
            assert_eq!(fixture.controller.count(), count);
            expect_controller_request!(fixture, power_level);

            // Simulate the controller acking the transition. Failing to ack the transition will
            // cause this loop to get stuck waiting on `controller.count()` if the requested
            // transition matches the current power level (i.e. `MAX_POWER_LEVEL` set above), since
            // redundant requests are dropped.
            // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_`
            // is not held.
            assert_ok!(Status::ok(unsafe {
                fixture.scheduler.update_active_power_level(power_level)
            }));
            reschedule_target_cpu();
            expect_eq!(
                fixture.scheduler.get_idle_power_nw_for_testing(),
                u64::from(power_level + 1) * 10
            );

            fixture.controller.reset_request();
        }

        // Requesting the same power level as the current power level should be ignored.
        let count_before = fixture.controller.count();
        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        unsafe {
            fixture.scheduler.request_power_level_for_testing(MAX_POWER_LEVEL);
        }
        let _ = thread::sleep_relative(DurationMono::from_millis(100));
        expect_eq!(fixture.controller.count(), count_before);
    }

    /// Scheduler elides multiple pending requests to the controller.
    #[test]
    fn scheduler_elides_pending_control_requests() {
        // SAFETY: `fixture` drops at scope exit in normal thread context with `queue_lock_` unheld.
        let fixture = unwrap_ok!(unsafe { TestDomainFixture::new() });
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        assert_ok!(Status::ok(unsafe {
            fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL)
        }));

        for _ in 0..150 {
            // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_`
            // is not held.
            unsafe {
                fixture.scheduler.request_power_level_for_testing(HIGH_POWER_LEVEL);
            }
        }

        while fixture.controller.count() == 0 {
            let _ = thread::sleep_relative(DurationMono::from_millis(1));
        }
        assert_ge!(fixture.controller.count(), 1usize);
        expect_controller_request!(fixture, HIGH_POWER_LEVEL);
    }

    /// Scheduler control requests may occur in IRQ context.
    #[test]
    fn scheduler_can_pend_control_requests_in_irq_context() {
        // SAFETY: `fixture` drops at scope exit (after `_cancel_timer`) in normal thread context
        // with `queue_lock_` unheld.
        let fixture = unwrap_ok!(unsafe { TestDomainFixture::new() });
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        assert_ok!(Status::ok(unsafe {
            fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL)
        }));

        /// Timer callback that pends a power level request from IRQ context.
        ///
        /// # Safety
        ///
        /// `arg` must be a non-null pointer to a live initialized [`Scheduler`] whose
        /// `queue_lock_` is not held by the current CPU.
        unsafe extern "C" fn timer_handler(_timer: *mut Timer, _now: i64, arg: *mut c_void) {
            // SAFETY: `arg` was created from `&'static Scheduler` in `set_deadline` below and is
            // used read-only to obtain a shared `&Scheduler`.
            let scheduler = unsafe { &*arg.cast_const().cast::<Scheduler>() };
            // SAFETY: `scheduler` is a live initialized `Scheduler`, and timer callbacks run with
            // no scheduler `queue_lock_` held.
            unsafe {
                scheduler.request_power_level_for_testing(HIGH_POWER_LEVEL);
            }
        }

        stack_pin_init!(let timer = Timer::init(ZX_CLOCK_MONOTONIC));
        let timer = timer.into_ref();
        let _cancel_timer = zr::defer(|| {
            timer.cancel();
        });

        // SAFETY:
        // - `timer` is pinned via `stack_pin_init!` and converted via `Pin::into_ref`, so no
        //   `&mut Timer` or `Pin<&mut Timer>` exists while scheduled, and `_cancel_timer` cancels
        //   `timer` before `timer` or `fixture` drops even on early assertion failure.
        // - `timer_handler` is a valid FFI callback expecting a `*const Scheduler` pointer in
        //   `arg`.
        // - `fixture.scheduler` is `&'static Scheduler` and `timer_handler` only dereferences it
        //   as `&Scheduler`.
        // - No concurrent `set_deadline`, `set_oneshot`, or `cancel` calls occur on `timer`.
        unsafe {
            timer.set_deadline(
                &Deadline::infinite_past(),
                timer_handler,
                core::ptr::from_ref(fixture.scheduler).cast_mut().cast(),
            );
        }

        while fixture.controller.count() == 0 {
            let _ = thread::sleep_relative(DurationMono::from_millis(1));
        }
        assert_eq!(fixture.controller.count(), 1usize);
        expect_controller_request!(fixture, HIGH_POWER_LEVEL);
    }

    /// Scheduler control requests may pend from a different CPU.
    #[test]
    fn scheduler_can_pend_control_requests_across_cpus() {
        if arch_rs::max_num_cpus() < 2 {
            kprintln!("Skipping test that requires more than one CPU.");
            return true;
        }

        // SAFETY: `fixture` drops at scope exit (after `_restore_affinity`) in normal thread
        // context with `queue_lock_` unheld.
        let fixture = unwrap_ok!(unsafe { TestDomainFixture::new() });
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        assert_ok!(Status::ok(unsafe {
            fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL)
        }));

        // Move the test thread to a different CPU than the target scheduler serves.
        let temporary_affinity =
            scheduler::peek_active_mask() & !cpu_num_to_mask(fixture.scheduler.this_cpu());
        if temporary_affinity == 0 {
            kprintln!("Skipping test that requires more than one active CPU.");
            return true;
        }
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        // SAFETY: `current` is the live current thread and no thread lock, scheduler queue lock,
        // or `ChainLockTransaction` is held.
        let previous_affinity = unsafe { current.set_cpu_affinity(temporary_affinity) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });
        assert_ne!(fixture.scheduler.this_cpu(), arch_rs::curr_cpu_num());

        // SAFETY: `fixture.scheduler` is a live initialized `Scheduler` and its `queue_lock_` is
        // not held.
        unsafe {
            fixture.scheduler.request_power_level_for_testing(HIGH_POWER_LEVEL);
        }

        while fixture.controller.count() == 0 {
            let _ = thread::sleep_relative(DurationMono::from_millis(1));
        }
        assert_eq!(fixture.controller.count(), 1usize);
        expect_controller_request!(fixture, HIGH_POWER_LEVEL);
    }
}
