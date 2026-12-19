// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Host tests of the ARM SMMU driver.
//!
//! This crate compiles the driver (`../mod.rs`) for the host, where it runs against
//! `common/host_env.rs` instead of the kernel, and runs its tests under the standard test
//! harness:
//!
//! - **Unit tests** (`unit_tests.rs`, `v2/unit_tests.rs`), which the kernel also runs
//!   (`k ut arm_smmu`, `k ut arm_smmu_v2`).
//! - **Model-based sequences** (`common/test_model/sequences.rs`, `v2/test_sequences.rs`): the
//!   driver is driven through whole scenarios against a model of the hardware
//!   (`v2/test_model.rs`) which reports anything the hardware could have observed going wrong.
//! - **Detector self-tests**: the model (or test harness) is driven directly, with one deliberate
//!   mistake each, to show that it reports the mistake. A check with no self-test is not known to
//!   work.
//! - **Self-tests of the host environment** the above all stand on.
//!
//! The test functions themselves return `bool` and log what failed, because the same functions
//! run in the kernel, where a test must not panic. Each `#[test]` here asserts one of them.
//!
//! Every test runs on its own thread, and the host environment is per-thread, so tests do not
//! share an environment. They do share the driver's own process-wide state (its list of
//! instances, its fault report buffer), as SMMUs in one kernel would, so the tests which create
//! a driver instance take turns: see [`with_driver`].

// The driver crate has kernel-only entry points and helpers which nothing uses in this build.
#[allow(dead_code)]
#[path = "../mod.rs"]
mod arm_smmu;

use arm_smmu::common::test_model::sequences;
use arm_smmu::common::{ArmSmmuMode, host_env};
use arm_smmu::unit_tests;
use arm_smmu::v2::test_model::{MODEL_DETECTOR_SELF_TESTS, RustSmmuV2Harness};
use arm_smmu::v2::test_sequences;

/// Asserts that `test` passes and that it gave back every page and spinlock it took.
fn run(test: impl FnOnce() -> bool) {
    struct ResetOnExit;
    impl Drop for ResetOnExit {
        fn drop(&mut self) {
            host_env::reset();
        }
    }

    assert_eq!(host_env::pmm_allocated_page_count(), 0, "environment not empty at start");
    let _reset = ResetOnExit;
    assert!(test(), "test reported failure; see the log above");
    assert_eq!(host_env::spinlocks_held(), 0, "test leaked spinlock");
    assert_eq!(host_env::pmm_allocated_page_count(), 0, "test leaked pages");
}

/// Runs `test` while no other test has a driver instance.
///
/// The driver keeps process-wide state: every instance is on one list, looked up by the address
/// of its registers, and tests use the same addresses. A test which creates an instance must
/// therefore not overlap with another which does.
fn with_driver(test: impl FnOnce() -> bool) {
    static DRIVER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test which failed while holding the lock has already been reported; carry on.
    let _guard = DRIVER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    run(test);
}

/// Runs a model-based sequence against a fresh driver and hardware model.
fn run_sequence(sequence: impl FnOnce(&mut RustSmmuV2Harness) -> bool) {
    with_driver(|| {
        let mut sut =
            RustSmmuV2Harness::new_default().expect("RustSmmuV2Harness::new_default failed");
        sequence(&mut sut)
    });
}

fn find_in_table(table: &[(&str, fn() -> bool)], name: &str) -> fn() -> bool {
    table.iter().find(|(n, _)| *n == name).expect("test is in the table").1
}

/// Declares one `#[test]` per named entry of a `(name, test)` table, each run through `$runner`,
/// and a test which fails if the table has an entry which is not named here.
macro_rules! table_tests {
    ($table:expr, $runner:ident, $coverage_test:ident:
     $($test_name:ident => $name:literal),* $(,)?) => {
        $(
            #[test]
            fn $test_name() {
                $runner(find_in_table($table, $name));
            }
        )*

        #[test]
        fn $coverage_test() {
            let table = $table;
            let declared: &[&str] = &[$($name),*];
            for (i, (name, _)) in table.iter().enumerate() {
                assert!(
                    !table[..i].iter().any(|(prev, _)| prev == name),
                    "duplicate test name {name:?}"
                );
                assert!(declared.contains(name), "{name} has no #[test]");
            }
            assert_eq!(declared.len(), table.len());
        }
    };
}

// ------------------------------------------------------------------
// Unit tests
// ------------------------------------------------------------------

macro_rules! unit_tests {
    ($module:path: $($name:ident => $test:ident),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                use $module as module;
                run(module::$test);
            }
        )*
    };
}

unit_tests! {
    unit_tests:
    smmu_mode_defaults => test_smmu_mode_defaults,
    smmu_mode_advanced => test_smmu_mode_advanced,
    smmu_mode_case_insensitive => test_smmu_mode_case_insensitive,
    smmu_mode_whitespace => test_smmu_mode_whitespace,
    smmu_mode_validation => test_smmu_mode_validation,
    vmsav8_64_descriptors => test_vmsav8_64_descriptors,
    bitmask128 => test_bitmask128,
    page_cache_add_and_get => test_page_cache_add_and_get,
    page_cache_trim => test_page_cache_trim,
    page_cache_oom => test_page_cache_oom,
    translation_table_helper_walk_and_reclaim => test_translation_table_helper_walk_and_reclaim,
    device_aspace_map_and_unmap => test_device_aspace_map_and_unmap,
    device_aspace_map_at_specific_location => test_device_aspace_map_at_specific_location,
    device_aspace_map_straddling_table_levels => test_device_aspace_map_straddling_table_levels,
    device_aspace_map_failure_injection => test_device_aspace_map_failure_injection,
    device_aspace_shared_table_levels => test_device_aspace_shared_table_levels,
    device_aspace_map_at_location_edge_cases => test_device_aspace_map_at_location_edge_cases,
    non_mmio_bitfields => test_non_mmio_bitfields,
    smmu_mmio_bounds => test_smmu_mmio_bounds,
    escaped_name => test_escaped_name,
    poll_until => test_poll_until,
}

#[test]
#[should_panic(expected = "poll_until")]
fn poll_until_panics_under_spinlock() {
    ksync::declare_singleton_lock!(TestSpinLock, arm_smmu::common::SmmuRawSpinLock);
    run(|| {
        ksync::lock!(let _guard = TestSpinLock::lock());
        // Even when `done` returns `true` on the very first poll, `poll_until` asserts upfront that
        // the caller may block.
        let _ = arm_smmu::common::utils::poll_until(|| true);
        true
    });
}

#[test]
fn host_smmu_worker_dedupes_per_worker_id_not_shared_arg() {
    run(|| {
        use core::ffi::c_void;
        use core::sync::atomic::{AtomicU32, Ordering};

        unsafe extern "C" fn bump(arg: *const c_void) {
            // SAFETY: `arg` points to `counter` on this stack frame.
            unsafe { &*arg.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
        }

        let counter = AtomicU32::new(0);
        let shared_arg = (&raw const counter).cast::<c_void>();
        pin_init::stack_pin_init!(let w1 = arm_smmu::common::env::SmmuWorker::init());
        pin_init::stack_pin_init!(let w2 = arm_smmu::common::env::SmmuWorker::init());
        // SAFETY: Both workers are stopped before `counter` and the pinned workers leave scope.
        unsafe {
            w1.start(bump, shared_arg);
            w2.start(bump, shared_arg);
        }
        // Two distinct workers sharing the same `arg` must each run once; stopping `w1` must not
        // cancel `w2`'s queued turn.
        w1.schedule();
        w1.schedule();
        w2.schedule();
        w1.stop();
        arm_smmu::common::SmmuEnv::host_run_deferred_work();
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        w2.stop();
        true
    });
}

#[test]
#[should_panic(expected = "SmmuMmio region overflows address space")]
fn smmu_mmio_rejects_address_space_wraparound() {
    unit_tests::smmu_mmio_panic_wraparound();
}

#[test]
#[should_panic(expected = "SmmuMmio base must be 8-byte aligned")]
fn smmu_mmio_rejects_unaligned_base() {
    unit_tests::smmu_mmio_panic_unaligned_base();
}

#[test]
#[should_panic(expected = "SmmuMmio::sub_bank out of bounds")]
fn smmu_mmio_rejects_out_of_bounds_zero_size_sub_bank() {
    unit_tests::smmu_mmio_panic_sub_bank_out_of_bounds();
}

#[test]
#[should_panic(expected = "size_of::<u64>() <= self.size")]
fn smmu_mmio_rejects_undersized_read64() {
    unit_tests::smmu_mmio_panic_undersized_read64();
}

// SMMUv2 (`v2/unit_tests.rs`), which the kernel runs as `k ut arm_smmu_v2`.
unit_tests! {
    arm_smmu::v2::unit_tests:
    smr_value_and_iter => test_smr_value_and_iter,
    stream_match_reg_group => test_stream_match_reg_group,
    context_bank => test_context_bank,
    registers_and_bitfields => test_registers_and_bitfields,
    reg_shadow => test_reg_shadow,
    promised_id_registers => test_promised_id_registers,
    console_order_args => test_console_order_args,
}

// SMMUv3 (`v3/unit_tests.rs`), which the kernel runs as `k ut arm_smmu_v3`.
unit_tests! {
    arm_smmu::v3::unit_tests:
    v3_registers => test_v3_registers,
    v3_config_structures => test_v3_config_structures,
    v3_commands => test_v3_commands,
    v3_event_records => test_v3_event_records,
    v3_stream_id_set => test_v3_stream_id_set,
}

// ------------------------------------------------------------------
// Model-based sequences
// ------------------------------------------------------------------

#[test]
fn designed_init_and_global_config() {
    run_sequence(test_sequences::run_designed_init_and_global_config);
}

#[test]
fn designed_boundary_straddling_and_reclamation() {
    run_sequence(sequences::run_designed_boundary_straddling_and_reclamation);
}

#[test]
fn designed_permissions_enforcement() {
    run_sequence(sequences::run_designed_permissions_enforcement);
}

#[test]
fn designed_oom_rollback_mid_map() {
    run_sequence(sequences::run_designed_oom_rollback_mid_map);
}

#[test]
fn designed_oom_in_create_bti() {
    run_sequence(sequences::run_designed_oom_in_create_bti);
}

#[test]
fn designed_bti_lifecycle_and_quarantine() {
    run_sequence(sequences::run_designed_bti_lifecycle_and_quarantine);
}

#[test]
fn designed_bootloader_adoption() {
    run_sequence(test_sequences::run_designed_bootloader_adoption);
}

#[test]
fn designed_fault_irq_handling() {
    run_sequence(test_sequences::run_designed_fault_irq_handling);
}

#[test]
fn designed_fault_irq_after_quarantine() {
    run_sequence(test_sequences::run_designed_fault_irq_after_quarantine);
}

#[test]
fn designed_context_interrupt_without_fault() {
    run_sequence(test_sequences::run_designed_context_interrupt_without_fault);
}

#[test]
fn designed_adopted_context_interrupt_without_fault() {
    run_sequence(test_sequences::run_designed_adopted_context_interrupt_without_fault);
}

#[test]
fn designed_unowned_pending_irq_cleared_on_reuse() {
    run_sequence(test_sequences::run_designed_unowned_pending_irq_cleared_on_reuse);
}

#[test]
fn designed_fault_worker_bounded_fairness() {
    run_sequence(test_sequences::run_designed_fault_worker_bounded_fairness);
}

#[test]
fn designed_power_off_and_reinit() {
    run_sequence(test_sequences::run_designed_power_off_and_reinit);
}

#[test]
fn designed_off_at_boot() {
    run_sequence(test_sequences::run_designed_off_at_boot);
}

#[test]
fn designed_refused_interrupt_configuration() {
    run_sequence(test_sequences::run_designed_refused_interrupt_configuration);
}

#[test]
fn designed_bank_reuse_after_fault() {
    run_sequence(test_sequences::run_designed_bank_reuse_after_fault);
}

#[test]
fn designed_downstream_memory_type() {
    run_sequence(test_sequences::run_designed_downstream_memory_type);
}

#[test]
fn designed_console_lock() {
    run_sequence(test_sequences::run_designed_console_lock);
}

#[test]
fn promised_id_register_checks() {
    run_sequence(test_sequences::run_promised_id_register_checks);
}

#[test]
fn designed_power_cycling_under_load() {
    run_sequence(test_sequences::run_designed_power_cycling_under_load);
}

#[test]
fn designed_bti_calls_after_end_of_life() {
    run_sequence(test_sequences::run_designed_bti_calls_after_end_of_life);
}

#[test]
fn designed_console_invalidated_sids() {
    run_sequence(test_sequences::run_designed_console_invalidated_sids);
}

#[test]
fn designed_console_number_arguments() {
    run_sequence(test_sequences::run_designed_console_number_arguments);
}

#[test]
fn designed_fetch_follows_instance_mode() {
    run_sequence(test_sequences::run_designed_fetch_follows_instance_mode);
}

#[test]
fn designed_large_unmap_reclaims_tables() {
    run_sequence(sequences::run_designed_large_unmap_reclaims_tables);
}

#[test]
fn designed_split_pmt_lifecycle() {
    run_sequence(sequences::run_designed_split_pmt_lifecycle);
}

#[test]
fn designed_orphan_and_quarantine_end_of_life() {
    run_sequence(sequences::run_designed_orphan_and_quarantine_end_of_life);
}

#[test]
fn designed_query_address_bounds() {
    run_sequence(sequences::run_designed_query_address_bounds);
}

#[test]
fn hardware_model_detects_ordering_and_coherency_hazards() {
    run_sequence(sequences::run_hardware_model_detects_ordering_and_coherency_hazards);
}

#[test]
fn randomized_mini_stress_enforced() {
    run_sequence(|sut| {
        sequences::run_randomized_mini_stress(
            sut,
            ArmSmmuMode::Enforced,
            0x534d_4d55_7632_0001,
            200,
        )
    });
}

#[test]
fn randomized_mini_stress_passthru() {
    run_sequence(|sut| {
        sequences::run_randomized_mini_stress(
            sut,
            ArmSmmuMode::Passthru,
            0x534d_4d55_7632_0002,
            200,
        )
    });
}

/// Returns a seed which differs from run to run: the value of the `ARM_SMMU_MODEL_SEED`
/// environment variable if it is set (to replay a run), otherwise a fresh value.
fn fresh_model_seed() -> u64 {
    if let Ok(text) = std::env::var("ARM_SMMU_MODEL_SEED") {
        let text = text.trim();
        if !text.is_empty() {
            let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => text.parse(),
            };
            return parsed.expect("ARM_SMMU_MODEL_SEED is a decimal or 0x-prefixed number");
        }
    }
    // `RandomState` is seeded from the operating system's entropy source.
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_nanos()),
    );
    hasher.finish()
}

/// Runs the randomized sequences with a seed which changes on every run, so that repeated runs
/// explore different sequences. The seed is printed; set `ARM_SMMU_MODEL_SEED` to replay a run.
#[test]
#[ignore = "nondeterministic: run with --ignored or set ARM_SMMU_MODEL_SEED"]
fn randomized_mini_stress_fresh_seed() {
    let seed = fresh_model_seed();
    println!("randomized_mini_stress_fresh_seed: ARM_SMMU_MODEL_SEED={seed:#x}");
    host_env::flush_host_stdio();
    run_sequence(|sut| {
        sequences::run_randomized_mini_stress(sut, ArmSmmuMode::Enforced, seed, 300)
    });
    run_sequence(|sut| {
        sequences::run_randomized_mini_stress(sut, ArmSmmuMode::Passthru, seed.wrapping_add(1), 300)
    });
}

// ------------------------------------------------------------------
// Detector self-tests of the hardware model
// ------------------------------------------------------------------

table_tests! {
    // Some of these drive a driver instance as well as the model.
    MODEL_DETECTOR_SELF_TESTS, with_driver, every_model_detector_self_test_is_a_test:
    detector_bulk_zero_is_observed => "BulkZeroIsObserved",
    detector_tlbiallh_and_stlbiall_do_not_flush_nsnh => "TlbiallhAndStlbiallDoNotFlushNsnh",
    detector_free_of_active_root => "FreeOfActiveRoot",
    detector_stream_enabled_with_unsynced_tlbi => "StreamEnabledWithUnsyncedTlbi",
    detector_malformed_descriptors => "MalformedDescriptors",
    detector_out_of_range_mmio => "OutOfRangeMmio",
    detector_power_and_reset_state => "PowerAndResetState",
    detector_interrupt_delivery => "InterruptDelivery",
    harness_detects_spec_mismatch => "HarnessDetectsSpecMismatch",
    detector_unmodelled_register_access => "UnmodelledRegisterAccess",
    detector_leaf_only_invalidation_keeps_walk_cache => "LeafOnlyInvalidationKeepsWalkCache",
    detector_transient_misrouting => "TransientMisrouting",
    detector_asid_selected_from_ttbr1 => "AsidSelectedFromTtbr1",
    detector_asid_width => "AsidWidth",
    detector_privilege_override_is_modelled => "PrivilegeOverrideIsModelled",
    detector_context_not_stage1 => "ContextNotStage1",
    detector_unsupported_context_config => "UnsupportedContextConfig",
    detector_output_address_size => "OutputAddressSize",
    detector_wrong_level_claimed => "WrongLevelClaimed",
    detector_sync_on_wrong_context_bank => "SyncOnWrongContextBank",
    detector_sync_not_awaited => "SyncNotAwaited",
    detector_stale_entry_at_quiescence => "StaleEntryAtQuiescence",
    detector_written_then_cleared_without_tlbi => "WrittenThenClearedWithoutTlbi",
    detector_table_freed_while_in_walk_cache => "TableFreedWhileInWalkCache",
    detector_table_cache_ordering => "TableCacheOrdering",
    detector_pinned_page_released_while_mapped => "PinnedPageReleasedWhileMapped",
    detector_walk_reaches_unallocated_table => "WalkReachesUnallocatedTable",
    detector_table_replaced_without_tlbi => "TableReplacedWithoutTlbi",
    detector_stale_leaf_hit => "StaleLeafHit",
    detector_missing_clean_before_sync => "MissingCleanBeforeSync",
    detector_uncleaned_store_sweep => "UncleanedStoreSweep",
}

// ------------------------------------------------------------------
// Self-tests of the host environment
// ------------------------------------------------------------------

table_tests! {
    host_env::SELF_TESTS, run, every_host_env_self_test_is_a_test:
    host_env_fresh_page_is_filled_in_both_views => "fresh_page_is_filled_in_both_views",
    host_env_store_reaches_memory_only_when_cleaned => "store_reaches_memory_only_when_cleaned",
    host_env_free_requires_zero_in_both_views => "free_requires_zero_in_both_views",
    host_env_allocation_limit => "allocation_limit",
    host_env_write_observer_sees_stores_first => "write_observer_sees_stores_first",
    host_env_page_observers => "page_observers",
    host_env_reads_outside_allocated_pages => "reads_outside_allocated_pages",
    host_env_register_frames => "register_frames",
    host_env_interrupts => "interrupts",
    host_env_pinned_vmos => "pinned_vmos",
    host_env_boot_option_mode => "boot_option_mode",
    host_env_environments_are_per_thread => "environments_are_per_thread",
    host_env_no_page_allocation_under_spinlock => "no_page_allocation_under_spinlock",
    host_env_device_writes_and_cache_invalidate => "device_writes_and_cache_invalidate",
    host_env_contiguous_runs => "contiguous_runs",
}
