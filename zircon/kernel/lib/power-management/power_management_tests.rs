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

use super::energy_model::{EnergyModel, PowerDomain, PowerDomainSet};
use super::power_level_controller::{
    ControlInterface, PowerLevelController, PowerLevelControllerBase, PowerLevelControllerHandle,
    PowerLevelUpdateRequest,
};
use crate::arch_rs;
use crate::kernel::deadline::{Deadline, DurationMono};
use crate::kernel::mp::{self, MpIpiTarget};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler::{self, DownHoldPreemptTimerAction, Scheduler};
use crate::kernel::thread::{self, ThreadPtr};
use crate::kernel::timer::{Timer, ZX_CLOCK_MONOTONIC};
use crate::kernel::types::cpu_num_to_mask;
use crate::ksync_kernel::TrackedSpinlock;
use crate::ktrace::{
    EventType, KTrace, TEST_KTRACE_GRP_POWER, TestArgumentHeader, TestArgumentType,
    TestEventRecordHeader, TestRecordHeader, TestRecordType,
};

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
    pub(super) fn create() -> Result<RefPtr<Self>, Status> {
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
    fn new() -> Result<Self, Status> {
        let scheduler = &PerCpu::get_current().scheduler;
        let energy_model = EnergyModel::create_for_test(IDLE_STATES, ACTIVE_LEVELS);
        let controller = FakePowerLevelController::create()?;
        let domain = PowerDomain::create(
            1,
            cpu_num_to_mask(scheduler.this_cpu()) as u64,
            energy_model,
            PowerLevelControllerHandle::from_fake(RefPtr::clone(&controller)),
        )?;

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
            let status = self.scheduler.update_active_power_level(level);
            debug_assert!(status.is_ok());
        }
        // Wait for all online CPUs to pass an interrupt-enabled quiescent point before dropping
        // `self.domain` and `self.controller`. `Scheduler::send_pending_power_level_request`
        // runs with interrupts disabled and an active `ChainLockTransaction`, temporarily dropping
        // `queue_lock_` around `post` and `drop(controller)`. Synchronizing via `mp::sync_exec`
        // after `exchange_power_domain_set` guarantees any in-flight `drop(controller)` has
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
    use kalloc::prelude::*;
    use unittest::{
        assert_eq, assert_ge, assert_ne, assert_ok, expect_eq, expect_err, expect_false, expect_ne,
        expect_true, unwrap_ok, unwrap_some,
    };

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
        let fixture = unwrap_ok!(TestDomainFixture::new());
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

        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));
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
            assert_ok!(fixture.scheduler.update_active_power_level(power_level));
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
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));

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
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));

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

        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));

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

    /// Verifies `scheduler::update_power_level` validation errors and active-level updates.
    #[test]
    fn scheduler_update_power_level_validation_and_success() {
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());

        // Pin the test thread to the fixture's CPU so `scheduler::update_power_level` queries the
        // scheduler that has the test domain installed.
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let target_mask = cpu_num_to_mask(fixture.scheduler.this_cpu());
        // SAFETY: `current` is the live current thread and no thread lock, scheduler queue lock,
        // or `ChainLockTransaction` is held.
        let previous_affinity = unsafe { current.set_cpu_affinity(target_mask) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });

        let domain_id = fixture.domain.id();
        let controller_id = fixture.domain.controller().id();
        let interface = ControlInterface::CpuDriver;

        // Unknown domain ID is rejected.
        expect_err!(
            scheduler::update_power_level(domain_id + 1, controller_id, interface, 0),
            Status::NOT_FOUND
        );

        // Mismatched controller ID is rejected.
        expect_err!(
            scheduler::update_power_level(domain_id, controller_id + 1, interface, 0),
            Status::NOT_FOUND
        );

        // Mismatched control interface is rejected.
        expect_err!(
            scheduler::update_power_level(domain_id, controller_id, ControlInterface::ArmWfi, 0),
            Status::NOT_FOUND
        );

        // Unknown control argument is rejected.
        expect_err!(
            scheduler::update_power_level(domain_id, controller_id, interface, 99),
            Status::NOT_FOUND
        );

        // Valid update sets the active power level on the domain's CPU and returns its mask.
        let reschedule_mask = unwrap_ok!(scheduler::update_power_level(
            domain_id,
            controller_id,
            interface,
            u64::from(HIGH_POWER_LEVEL),
        ));
        expect_eq!(reschedule_mask, target_mask);
        expect_eq!(unwrap_some!(fixture.scheduler.get_active_power_level()), HIGH_POWER_LEVEL);

        // A no-op update to the already-active power level returns an empty reschedule mask.
        let noop_mask = unwrap_ok!(scheduler::update_power_level(
            domain_id,
            controller_id,
            interface,
            u64::from(HIGH_POWER_LEVEL),
        ));
        expect_eq!(noop_mask, 0u32);
    }

    /// `scheduler::update_power_level` omits idle sibling CPUs from the reschedule mask.
    #[test]
    fn scheduler_update_power_level_omits_idle_sibling_cpu() {
        let local_cpu = arch_rs::curr_cpu_num();
        let active_others = scheduler::peek_active_mask() & !cpu_num_to_mask(local_cpu);
        if active_others == 0 {
            kprintln!("Skipping test that requires more than one active CPU.");
            return true;
        }
        let other_cpu = active_others.trailing_zeros();

        // Pin the test thread to `local_cpu` so `local_cpu` is guaranteed busy while `other_cpu`
        // can go idle.
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let local_mask = cpu_num_to_mask(local_cpu);
        let other_mask = cpu_num_to_mask(other_cpu);
        // SAFETY: `current` is the live current thread and no thread lock, scheduler queue lock,
        // or `ChainLockTransaction` is held.
        let previous_affinity = unsafe { current.set_cpu_affinity(local_mask) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });

        let energy_model = EnergyModel::create_for_test(IDLE_STATES, ACTIVE_LEVELS);
        let controller = unwrap_ok!(FakePowerLevelController::create());
        let domain = unwrap_ok!(PowerDomain::create(
            1,
            u64::from(local_mask | other_mask),
            energy_model,
            PowerLevelControllerHandle::from_fake(RefPtr::clone(&controller)),
        ));
        let domain_set = PowerDomainSet::create_for_test(Some(&domain));

        let local_sched = &PerCpu::get_current().scheduler;
        // SAFETY: `other_cpu` came from `peek_active_mask()` and is `< processor_count()`.
        let other_sched = unsafe { &PerCpu::get(other_cpu).scheduler };

        let prev_local_level = local_sched.get_active_power_level();
        let prev_other_level = other_sched.get_active_power_level();
        let prev_local_set = local_sched.exchange_power_domain_set(domain_set.clone());
        let prev_other_set = other_sched.exchange_power_domain_set(domain_set);
        let mut prev_sets = Some((prev_local_set, prev_other_set));
        let _restore_domains = zr::defer(|| {
            if let Some((local_set, other_set)) = prev_sets.take() {
                local_sched.exchange_power_domain_set(local_set);
                other_sched.exchange_power_domain_set(other_set);
                if let Some(level) = prev_local_level {
                    let _ = local_sched.update_active_power_level(level);
                }
                if let Some(level) = prev_other_level {
                    let _ = other_sched.update_active_power_level(level);
                }
                // SAFETY: `target` is `MpIpiTarget::All`, so interrupts may be enabled.
                unsafe {
                    mp::sync_exec(MpIpiTarget::All, 0, || {});
                }
            }
        });

        // Wait briefly for `other_cpu` to become idle, then verify an OPP change updates both
        // CPUs' active power levels without including the idle sibling in the reschedule mask.
        let mut verified_idle_omission = false;
        let mut posts = 0u32;
        for _attempt in 0..50u8 {
            if !scheduler::peek_is_idle(other_cpu) {
                let _ = thread::sleep_relative(DurationMono::from_millis(1));
                continue;
            }
            // Alternate the target level only when a post actually happens so every post
            // triggers a real level change (never a no-op returning an empty mask).
            let target_level = if posts % 2 == 0 { HIGH_POWER_LEVEL } else { MEDIUM_POWER_LEVEL };
            posts += 1;
            let mask = unwrap_ok!(scheduler::update_power_level(
                domain.id(),
                controller.id(),
                ControlInterface::CpuDriver,
                u64::from(target_level),
            ));
            expect_eq!(unwrap_some!(local_sched.get_active_power_level()), target_level);
            expect_eq!(unwrap_some!(other_sched.get_active_power_level()), target_level);
            expect_eq!(mask & local_mask, local_mask);
            if scheduler::peek_is_idle(other_cpu) && mask != 0 && (mask & other_mask) == 0 {
                let expected_rate =
                    domain.model().active_levels()[target_level as usize].processing_rate();
                expect_eq!(
                    other_sched.exported_processing_rate_for_testing().raw_value(),
                    expected_rate.raw_value()
                );
                verified_idle_omission = true;
                break;
            }
            let _ = thread::sleep_relative(DurationMono::from_millis(1));
        }
        if !verified_idle_omission {
            kprintln!("Skipping test: sibling CPU remained busy during sampling window.");
            return true;
        }
    }

    /// Down-scale hysteresis defers drops until expiration and is bypassed by rate limits.
    #[test]
    fn scheduler_downscale_hysteresis_and_limit_bypass() {
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());

        // Pin to the fixture CPU so its exported utilization reflects only this test thread
        // and rate limits apply cleanly to the single-CPU test domain.
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let cpu = fixture.scheduler.this_cpu();
        let target_mask = cpu_num_to_mask(cpu);
        // SAFETY: `current` is the live current thread and no thread lock, scheduler queue lock,
        // or `ChainLockTransaction` is held.
        let previous_affinity = unsafe { current.set_cpu_affinity(target_mask) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is the live current thread and no thread lock, scheduler queue
            // lock, or `ChainLockTransaction` is held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });

        let mut saved_limits = [zx_types::zx_cpu_perf_limit_t::default(); 64];
        let num_cpus = PerCpu::processor_count().min(saved_limits.len());
        // SAFETY: `num_cpus <= PerCpu::processor_count()` and no `queue_lock_` is held.
        unsafe {
            Scheduler::get_processing_limits(&mut saved_limits[..num_cpus]);
        }
        let original_cpu_limit = saved_limits[cpu as usize];
        let _restore_limits = zr::defer(move || {
            // SAFETY: Single valid CPU limit entry and no `queue_lock_` is held.
            unsafe {
                Scheduler::update_processing_limits(&[original_cpu_limit]);
            }
        });

        // Start at `MAX_POWER_LEVEL` with demand clamped to 0 so the domain wants to down-scale.
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));
        let cap_zero = zx_types::zx_cpu_perf_limit_t {
            logical_cpu_number: cpu,
            limit_type: zx_types::ZX_CPU_PERF_LIMIT_TYPE_RATE,
            min: 0,
            max: 0,
        };
        // Set `max = 0` via `update_processing_limits` while a down-hold is active, verifying
        // explicit rate limit updates clear the hold and flush immediately (bypassing hysteresis).
        let hysteresis_ns = 500_000i64;
        let t0 = 10_000_000i64;
        let expected_deadline = (t0 + hysteresis_ns + 63) & !63;
        let _ =
            fixture.domain.check_or_arm_down_hold(t0, hysteresis_ns, cpu, u64::from(target_mask));
        expect_eq!(
            unwrap_some!(fixture.domain.down_hold_deadline_ns_for_testing()),
            expected_deadline
        );
        // SAFETY: Single valid CPU entry and no `queue_lock_` is held.
        unsafe {
            Scheduler::update_processing_limits(&[cap_zero]);
        }
        let mut waited_ms = 0u32;
        while fixture.controller.count() == 0 && waited_ms < 500 {
            let _ = thread::sleep_relative(DurationMono::from_millis(1));
            waited_ms += 1;
        }
        assert_eq!(fixture.controller.count(), 1usize);
        expect_controller_request!(fixture, LOW_POWER_LEVEL);
        expect_true!(fixture.domain.down_hold_deadline_ns_for_testing().is_none());

        // Simulate the controller acking `LOW_POWER_LEVEL` so `active == desired`, then raise
        // active power level back to `MAX_POWER_LEVEL` while clamped demand remains 0.
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));

        // First re-evaluation arms the down-hold and defers the transition.
        let (deadline, pending) =
            fixture.scheduler.reevaluate_current_power_level_for_testing(t0, hysteresis_ns);
        expect_eq!(unwrap_some!(deadline), expected_deadline);
        expect_true!(pending.is_none());
        expect_eq!(
            unwrap_some!(fixture.domain.down_hold_deadline_ns_for_testing()),
            expected_deadline
        );

        // Before expiration, re-evaluation continues deferring to the same deadline.
        let (deadline, pending) = fixture
            .scheduler
            .reevaluate_current_power_level_for_testing(t0 + 250_000, hysteresis_ns);
        expect_eq!(unwrap_some!(deadline), expected_deadline);
        expect_true!(pending.is_none());

        // Once `now >= deadline`, re-evaluation consumes the hold and pends the down-scale.
        let (deadline, pending) = fixture
            .scheduler
            .reevaluate_current_power_level_for_testing(expected_deadline, hysteresis_ns);
        expect_true!(deadline.is_none());
        let req = unwrap_some!(pending);
        expect_eq!(req.control_argument, u64::from(LOW_POWER_LEVEL));
        expect_true!(fixture.domain.down_hold_deadline_ns_for_testing().is_none());

        // Arm a fresh down-hold owned by `cpu` and verify `flush_power_level_down_hold` clears
        // the hold and posts the down-scale request immediately (covering direct Offline/Suspend
        // transitions from the idle loop).
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));
        let (deadline, pending) =
            fixture.scheduler.reevaluate_current_power_level_for_testing(t0, hysteresis_ns);
        expect_eq!(unwrap_some!(deadline), expected_deadline);
        expect_true!(pending.is_none());
        expect_true!(fixture.domain.is_down_hold_owner(cpu));
        {
            let _irq_guard = arch_rs::InterruptDisableGuard::new();
            fixture.domain.set_scheduler_control_enabled(true);
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled and no
            // `queue_lock_` or power-controller lock held.
            unsafe {
                fixture.scheduler.flush_power_level_down_hold(DownHoldPreemptTimerAction::Keep);
            }
            fixture.domain.set_scheduler_control_enabled(false);
        }
        assert_eq!(fixture.controller.count(), 2usize);
        expect_controller_request!(fixture, LOW_POWER_LEVEL);
        expect_true!(fixture.domain.down_hold_deadline_ns_for_testing().is_none());

        // Verify `flush_power_level_down_hold` also sends an already-pended request when this CPU
        // is not the down-hold owner (for example, when another CPU ran `update_processing_limits`
        // and cleared the hold before this CPU serviced the reschedule IPI).
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));
        expect_true!(!fixture.domain.is_down_hold_owner(cpu));
        let (count_before_flush, count_after_flush) = {
            let _preempt_disabler = thread::AutoPreemptDisabler::new();
            let _irq_guard = arch_rs::InterruptDisableGuard::new();
            // SAFETY: `fixture.scheduler` is initialized and its `queue_lock_` is not held.
            let pended =
                unsafe { fixture.scheduler.request_power_level_for_testing(LOW_POWER_LEVEL) };
            debug_assert!(pended);
            let before = fixture.controller.count();
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled and no
            // `queue_lock_` or power-controller lock held.
            unsafe {
                fixture.scheduler.flush_power_level_down_hold(DownHoldPreemptTimerAction::Keep);
            }
            let after = fixture.controller.count();
            (before, after)
        };
        assert_eq!(count_before_flush, 2usize);
        assert_eq!(count_after_flush, 3usize);
        expect_controller_request!(fixture, LOW_POWER_LEVEL);

        // Verify `DownHoldPreemptTimerAction::Reset` flushes an owned hold and resets an armed
        // preemption timer off the down-hold deadline to a reservation deadline `>= now` (or
        // `ZX_TIME_INFINITE`).
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));
        assert_ok!(fixture.scheduler.update_active_power_level(MAX_POWER_LEVEL));
        let (deadline, pending) =
            fixture.scheduler.reevaluate_current_power_level_for_testing(t0, hysteresis_ns);
        expect_eq!(unwrap_some!(deadline), expected_deadline);
        expect_true!(pending.is_none());
        expect_true!(fixture.domain.is_down_hold_owner(cpu));
        let (now_before_reset, armed_deadline, deadline_after_reset) = {
            let _preempt_disabler = thread::AutoPreemptDisabler::new();
            let _irq_guard = arch_rs::InterruptDisableGuard::new();
            let timer_queue = &PerCpu::get_current().timer_queue;
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled.
            let saved_deadline = unsafe { timer_queue.preempt_timer_deadline_for_testing() };
            let now = crate::platform_rs::timer::current_mono_time();
            // Arm a distinct synthetic down-hold deadline in the near future.
            let armed = crate::platform_rs::timer::InstantMono(now.0 + 50_000_000);
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled.
            unsafe { timer_queue.preempt_reset(armed) };
            fixture.domain.set_scheduler_control_enabled(true);
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled and no
            // `queue_lock_` or power-controller lock held; the test thread's original preemption
            // deadline is saved above and restored immediately below before re-enabling
            // interrupts.
            unsafe {
                fixture.scheduler.flush_power_level_down_hold(DownHoldPreemptTimerAction::Reset);
            }
            fixture.domain.set_scheduler_control_enabled(false);
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled.
            let after = unsafe { timer_queue.preempt_timer_deadline_for_testing() };
            // SAFETY: Running on the pinned fixture CPU with interrupts disabled.
            unsafe { timer_queue.preempt_reset(saved_deadline) };
            (now.0, armed.0, after.0)
        };
        assert_eq!(fixture.controller.count(), 4usize);
        expect_controller_request!(fixture, LOW_POWER_LEVEL);
        expect_true!(fixture.domain.down_hold_deadline_ns_for_testing().is_none());
        expect_ne!(deadline_after_reset, armed_deadline);
        expect_true!(deadline_after_reset >= now_before_reset);

        // Verify upward OPP demand bypasses any active down-scale hold and clears it immediately.
        let floor_max = zx_types::zx_cpu_perf_limit_t {
            logical_cpu_number: cpu,
            limit_type: zx_types::ZX_CPU_PERF_LIMIT_TYPE_RATE,
            min: 1_000,
            max: 1_000,
        };
        // SAFETY: Single valid CPU entry and no `queue_lock_` is held.
        unsafe {
            Scheduler::update_processing_limits(&[floor_max]);
        }
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));
        let _ =
            fixture.domain.check_or_arm_down_hold(t0, hysteresis_ns, cpu, u64::from(target_mask));
        expect_eq!(
            unwrap_some!(fixture.domain.down_hold_deadline_ns_for_testing()),
            expected_deadline
        );
        let (deadline, pending) =
            fixture.scheduler.reevaluate_current_power_level_for_testing(t0 + 1_000, hysteresis_ns);
        expect_true!(deadline.is_none());
        let req = unwrap_some!(pending);
        expect_eq!(req.control_argument, u64::from(MAX_POWER_LEVEL));
        expect_true!(fixture.domain.down_hold_deadline_ns_for_testing().is_none());
    }

    /// Decoded `kernel:power` FXT event for kernel unit tests.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CapturedPowerEvent {
        CpuMask { cpus_mask: u64, rate: u64, freq_khz: u64, opp: u64 },
        Rate { cpu: u64, rate: u64 },
    }

    /// Decodes `kernel:power` `CpuMask` and `Rate` events from captured FXT words.
    fn visit_power_events(words: &[u64], mut visitor: impl FnMut(CapturedPowerEvent)) {
        let mut cursor = words;
        while let Some(&raw) = cursor.first() {
            let rec_hdr = TestRecordHeader::from(raw);
            let len = usize::from(rec_hdr.record_size());
            if len == 0 || len > cursor.len() {
                break;
            }
            let (rec, rest) = cursor.split_at(len);
            cursor = rest;
            if rec_hdr.record_type() != TestRecordType::Event || rec.len() < 4 {
                continue;
            }
            let ev_hdr = TestEventRecordHeader::from(raw);
            if KTrace::resolve_interned_string_for_test(ev_hdr.category_ref())
                != Some("kernel:power")
            {
                continue;
            }
            let Some(name) = KTrace::resolve_interned_string_for_test(ev_hdr.name_ref()) else {
                continue;
            };
            let mut arg_cursor = &rec[4..];
            let mut rate_arg = None;
            let mut freq_arg = None;
            let mut opp_arg = None;
            let mut cpu_rate_arg = None;
            for _ in 0..ev_hdr.arg_count() {
                let Some(&arg_raw) = arg_cursor.first() else {
                    break;
                };
                let arg_hdr = TestArgumentHeader::from(arg_raw);
                let arg_len = usize::from(arg_hdr.size_words());
                if arg_len == 0 || arg_len > arg_cursor.len() {
                    break;
                }
                let (arg_words, next_args) = arg_cursor.split_at(arg_len);
                arg_cursor = next_args;
                let value = match arg_hdr.arg_type() {
                    TestArgumentType::Uint32 => Some(u64::from(arg_hdr.value_bits())),
                    TestArgumentType::Uint64 if arg_words.len() >= 2 => Some(arg_words[1]),
                    _ => None,
                };
                if let (Some(arg_name), Some(val)) =
                    (KTrace::resolve_interned_string_for_test(arg_hdr.name_ref()), value)
                {
                    match arg_name {
                        "Rate" => rate_arg = Some(val),
                        "Freq" => freq_arg = Some(val),
                        "OPP" => opp_arg = Some(val),
                        "CPU" => cpu_rate_arg = Some(val),
                        _ => {}
                    }
                }
            }

            let decoded = match (ev_hdr.event_type(), name) {
                (EventType::Counter, "CpuMask") => {
                    if let (Some(&counter_id), Some(rate), Some(freq_khz), Some(opp)) =
                        (arg_cursor.first(), rate_arg, freq_arg, opp_arg)
                    {
                        Some(CapturedPowerEvent::CpuMask {
                            cpus_mask: counter_id,
                            rate,
                            freq_khz,
                            opp,
                        })
                    } else {
                        None
                    }
                }
                (EventType::Counter, "Rate") => {
                    if let (Some(&counter_id), Some(rate)) = (arg_cursor.first(), cpu_rate_arg) {
                        Some(CapturedPowerEvent::Rate { cpu: counter_id, rate })
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(ev) = decoded {
                visitor(ev);
            }
        }
    }

    /// Verifies per-domain `CpuMask` starting and transition trace events.
    #[test]
    fn scheduler_domain_power_tracing() {
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());

        // Pin to the fixture CPU so `update_power_level` and `report_starting_cpu_counters`
        // observe the fixture's `PowerDomainSet` on the current CPU.
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let cpu = fixture.scheduler.this_cpu();
        let target_mask = cpu_num_to_mask(cpu);
        // SAFETY: `current` is the live current thread and no locks are held.
        let previous_affinity = unsafe { current.set_cpu_affinity(target_mask) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is live and no locks are held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });

        // Start from `LOW_POWER_LEVEL` (rate=250, freq=100_000 kHz, opp=0).
        assert_ok!(fixture.scheduler.update_active_power_level(LOW_POWER_LEVEL));

        let mut words = unwrap_some!(kalloc::Box::<[u64]>::try_new_zeroed_init_slice(512).ok());
        let mut res_high = Err(Status::INTERNAL);
        let mut res_noop = Err(Status::INTERNAL);
        let mut res_max = Err(Status::INTERNAL);
        // SAFETY: Kernel unit tests run after SMP bringup in a live kernel thread with interrupts
        // enabled, blocking permitted, and no spinlocks held; the closure returns normally without
        // terminating the thread.
        let word_count = unwrap_ok!(unsafe {
            KTrace::capture_for_test(TEST_KTRACE_GRP_POWER, &mut words, || {
                scheduler::report_starting_cpu_counters();

                // Transition to `HIGH_POWER_LEVEL` (rate=750, freq=300_000 kHz, opp=2).
                res_high = scheduler::update_power_level(
                    fixture.domain.id(),
                    fixture.controller.id(),
                    ControlInterface::CpuDriver,
                    u64::from(HIGH_POWER_LEVEL),
                );
                // No-op transition to the same level must not emit a duplicate `CpuMask` event.
                res_noop = scheduler::update_power_level(
                    fixture.domain.id(),
                    fixture.controller.id(),
                    ControlInterface::CpuDriver,
                    u64::from(HIGH_POWER_LEVEL),
                );
                // Transition to `MAX_POWER_LEVEL` (rate=1000, freq=400_000 kHz, opp=3).
                res_max = scheduler::update_power_level(
                    fixture.domain.id(),
                    fixture.controller.id(),
                    ControlInterface::CpuDriver,
                    u64::from(MAX_POWER_LEVEL),
                );
            })
        });
        let _ = unwrap_ok!(res_high);
        expect_eq!(unwrap_ok!(res_noop), 0u32);
        let _ = unwrap_ok!(res_max);

        let mut cpu_mask_counters = [None; 4];
        let mut cpu_mask_counter_count = 0usize;
        visit_power_events(&words[..word_count], |ev| match ev {
            CapturedPowerEvent::CpuMask { .. } => {
                if cpu_mask_counter_count < cpu_mask_counters.len() {
                    cpu_mask_counters[cpu_mask_counter_count] = Some(ev);
                }
                cpu_mask_counter_count += 1;
            }
            CapturedPowerEvent::Rate { .. } => {}
        });

        // Expect starting level 0, transition to level 2, and transition to level 3 (no duplicate
        // for the no-op transition to level 2).
        assert_eq!(cpu_mask_counter_count, 3usize);
        expect_true!(
            cpu_mask_counters[0]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: fixture.domain.cpus(),
                    rate: 250,
                    freq_khz: 100_000,
                    opp: u64::from(LOW_POWER_LEVEL),
                })
        );
        expect_true!(
            cpu_mask_counters[1]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: fixture.domain.cpus(),
                    rate: 750,
                    freq_khz: 300_000,
                    opp: u64::from(HIGH_POWER_LEVEL),
                })
        );
        expect_true!(
            cpu_mask_counters[2]
                == Some(CapturedPowerEvent::CpuMask {
                    cpus_mask: fixture.domain.cpus(),
                    rate: 1000,
                    freq_khz: 400_000,
                    opp: u64::from(MAX_POWER_LEVEL),
                })
        );
    }

    /// Verifies update_processing_rate avoids duplicate Rate events and reconciles stale exports.
    #[test]
    fn scheduler_rate_trace_deduplication_and_reconciliation() {
        let fixture = unwrap_ok!(TestDomainFixture::new());
        assert_eq!(fixture.domain_ptr(), fixture.installed_domain_ptr());

        // Pin to the fixture CPU so scheduler reschedules do not race with our manual calls to
        // `update_processing_rate_for_testing`.
        // SAFETY: Kernel unit tests run in a live thread after `LK_INIT_LEVEL_THREADING`.
        let current = unsafe { ThreadPtr::current() };
        let cpu = fixture.scheduler.this_cpu();
        let target_mask = cpu_num_to_mask(cpu);
        // SAFETY: `current` is the live current thread and no locks are held.
        let previous_affinity = unsafe { current.set_cpu_affinity(target_mask) };
        let _restore_affinity = zr::defer(move || {
            // SAFETY: `current` is live and no locks are held when `_restore_affinity` drops.
            unsafe {
                current.set_cpu_affinity(previous_affinity);
            }
        });

        let rate_medium =
            fixture.domain.model().active_levels()[MEDIUM_POWER_LEVEL as usize].processing_rate();
        let rate_high =
            fixture.domain.model().active_levels()[HIGH_POWER_LEVEL as usize].processing_rate();

        // Synchronize `processing_rate`, `updated_processing_rate`, and `exported_processing_rate`
        // to `HIGH_POWER_LEVEL` (750).
        assert_ok!(fixture.scheduler.update_active_power_level(HIGH_POWER_LEVEL));
        let _ = fixture.scheduler.update_processing_rate_for_testing();
        expect_eq!(
            fixture.scheduler.exported_processing_rate_for_testing().raw_value(),
            rate_high.raw_value()
        );

        let mut words = unwrap_some!(kalloc::Box::<[u64]>::try_new_zeroed_init_slice(512).ok());
        let mut s1_set = Err(Status::INTERNAL);
        let mut s1_first = false;
        let mut s1_second = true;
        let mut s2_set = Err(Status::INTERNAL);
        let mut s2_updated = false;
        let mut s3_set_med = Err(Status::INTERNAL);
        let mut s3_set_high = Err(Status::INTERNAL);
        let mut s3_updated = true;
        // SAFETY: Kernel unit tests run after SMP bringup in a live kernel thread with interrupts
        // enabled, blocking permitted, and no spinlocks held; the closure returns normally without
        // terminating the thread (inner `InterruptDisableGuard`s drop before returning).
        let word_count = unwrap_ok!(unsafe {
            KTrace::capture_for_test(TEST_KTRACE_GRP_POWER, &mut words, || {
                // Disable interrupts across each manual state transition + `update_processing_rate`
                // pair so preemptions cannot latch `updated_processing_rate` behind our back.
                {
                    let _irqd = arch_rs::InterruptDisableGuard::new();

                    // Scenario 1 (busy transition): `HIGH` -> `MEDIUM` updates `exported` and
                    // emits exactly one `Rate` event (`500`).
                    s1_set = fixture.scheduler.update_active_power_level(MEDIUM_POWER_LEVEL);
                    s1_first = fixture.scheduler.update_processing_rate_for_testing();
                    s1_second = fixture.scheduler.update_processing_rate_for_testing();
                }

                {
                    let _irqd = arch_rs::InterruptDisableGuard::new();

                    // Scenario 2 (pre-exported idle wake): simulate `update_active_power_level_inner`
                    // having already published `exported = HIGH` while idle. `update_processing_rate`
                    // must latch `processing_rate = HIGH` without emitting a duplicate `Rate` event.
                    s2_set = fixture.scheduler.update_active_power_level(HIGH_POWER_LEVEL);
                    fixture.scheduler.set_exported_processing_rate_for_testing(rate_high);
                    s2_updated = fixture.scheduler.update_processing_rate_for_testing();
                }

                {
                    let _irqd = arch_rs::InterruptDisableGuard::new();

                    // Scenario 3 (idle `HIGH` -> `MEDIUM`, then busy wake `MEDIUM` -> `HIGH`):
                    // `processing_rate` is still `HIGH`, `exported` was left at `MEDIUM`, and
                    // `has_pending_power_coefficient_update` is true. `update_processing_rate`
                    // must return `false` (`processing_rate` unchanged) yet reconcile `exported`
                    // back to `HIGH` and emit one `Rate` event (`750`).
                    s3_set_med = fixture.scheduler.update_active_power_level(MEDIUM_POWER_LEVEL);
                    fixture.scheduler.set_exported_processing_rate_for_testing(rate_medium);
                    s3_set_high = fixture.scheduler.update_active_power_level(HIGH_POWER_LEVEL);
                    s3_updated = fixture.scheduler.update_processing_rate_for_testing();
                }
            })
        });
        assert_ok!(s1_set);
        expect_true!(s1_first);
        expect_false!(s1_second);
        assert_ok!(s2_set);
        expect_true!(s2_updated);
        assert_ok!(s3_set_med);
        assert_ok!(s3_set_high);
        expect_false!(s3_updated);

        expect_eq!(
            fixture.scheduler.exported_processing_rate_for_testing().raw_value(),
            rate_high.raw_value()
        );

        let mut rates = [None; 4];
        let mut rate_count = 0usize;
        visit_power_events(&words[..word_count], |ev| {
            if let CapturedPowerEvent::Rate { cpu: ev_cpu, .. } = ev
                && ev_cpu == u64::from(cpu)
            {
                if rate_count < rates.len() {
                    rates[rate_count] = Some(ev);
                }
                rate_count += 1;
            }
        });

        // Expect exactly 2 `Rate` events on `cpu`: 500 (Scenario 1) and 750 (Scenario 3), with
        // zero duplicate in Scenario 2.
        assert_eq!(rate_count, 2usize);
        expect_true!(rates[0] == Some(CapturedPowerEvent::Rate { cpu: u64::from(cpu), rate: 500 }));
        expect_true!(rates[1] == Some(CapturedPowerEvent::Rate { cpu: u64::from(cpu), rate: 750 }));
    }
}
