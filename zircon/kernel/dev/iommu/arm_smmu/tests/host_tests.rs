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
use arm_smmu::v2::test_model::{MODEL_DETECTOR_SELF_TESTS, RustSmmuV2Harness, SimHardwareConfig};
use arm_smmu::v2::{test_interleavings, test_sequences};
use arm_smmu::v3::test_model::{RustSmmuV3Harness, SimV3Config};
use arm_smmu::v3::{test_interleavings as v3_interleavings, test_sequences as v3_sequences};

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
    device_aspace_three_level => test_device_aspace_three_level,
    non_mmio_bitfields => test_non_mmio_bitfields,
    smmu_mmio_bounds => test_smmu_mmio_bounds,
    escaped_name => test_escaped_name,
    poll_until => test_poll_until,
    irq_def_valid => test_irq_def_valid,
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
#[should_panic(expected = "mutex taken")]
fn mutex_panics_under_spinlock() {
    ksync::declare_singleton_lock!(TestSpinLockForMutex, arm_smmu::common::SmmuRawSpinLock);
    ksync::declare_singleton_lock!(TestMutexUnderSpinLock, arm_smmu::common::SmmuRawMutex);
    run(|| {
        ksync::lock!(let _spin = TestSpinLockForMutex::lock());
        ksync::lock!(let _mutex = TestMutexUnderSpinLock::lock());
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

#[test]
fn smr_readback_mismatch_clears_hardware_smr_then_panics() {
    run(arm_smmu::v2::unit_tests::smr_readback_mismatch_clears_hardware_smr_then_panics);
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

/// Every sequence is run by a test here. A sequence is a `pub fn run_...` in one of the
/// sequence files; one which nothing in this file names would compile, and never run
/// (`dead_code` is allowed on `arm_smmu`).
#[test]
fn every_sequence_is_a_test() {
    let this_file = include_str!("host_tests.rs");
    let sequence_files = [
        include_str!("../common/test_model/sequences.rs"),
        include_str!("../v2/test_interleavings.rs"),
        include_str!("../v2/test_sequences.rs"),
        include_str!("../v3/test_interleavings.rs"),
        include_str!("../v3/test_sequences.rs"),
    ];
    let mut count = 0;
    for file in sequence_files {
        for line in file.lines() {
            let Some(rest) = line.strip_prefix("pub fn run_") else {
                continue;
            };
            let end = rest.find(['(', '<']).expect("a function name ends somewhere");
            let name = format!("::run_{}", &rest[..end]);
            // Followed by something which is not part of a longer name.
            let named = this_file.match_indices(&name).any(|(at, _)| {
                !this_file[at + name.len()..]
                    .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            });
            assert!(named, "sequence {} is not run by any test", &name[2..]);
            count += 1;
        }
    }
    assert!(count >= 30, "found only {count} sequences: has their declaration style changed?");
}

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
fn designed_privilege_forced() {
    run_sequence(test_sequences::run_designed_privilege_forced);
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
fn designed_mmu500_cpre_errata() {
    run_sequence(test_sequences::run_designed_mmu500_cpre_errata);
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
fn designed_ubs_address_space() {
    run_sequence(test_sequences::run_designed_ubs_address_space);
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
    detector_cb_tlbiall_vmid_scope => "CbTlbiallVmidScope",
    detector_early_fault_plvl_is_zero => "EarlyFaultPlvlIsZero",
    detector_t0sz_zero_max_iova_and_va32_quiescence => "T0szZeroMaxIovaAndVa32Quiescence",
    harness_s1p_disabled_refused_and_large_num_cb => "S1pDisabledRefusedAndLargeNumCb",
    harness_orphaned_passthru_quarantine_and_slot_reuse => "OrphanedPassthruQuarantineAndSlotReuse",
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
    host_env_test_hooks => "test_hooks",
    host_env_concurrent_threads => "concurrent_threads",
}

// ------------------------------------------------------------------
// Chosen interleavings (SMMUv2)
// ------------------------------------------------------------------

macro_rules! v2_interleavings {
    ($($name:ident => $sequence:path),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run_sequence($sequence);
            }
        )*
    };
}

v2_interleavings! {
    interleaved_close_before_fault_worker =>
        test_interleavings::run_interleaved_close_before_fault_worker,
    interleaved_release_before_fault_worker =>
        test_interleavings::run_interleaved_release_before_fault_worker,
    interleaved_leak_before_fault_worker =>
        test_interleavings::run_interleaved_leak_before_fault_worker,
    interleaved_release_during_prepare_power_off =>
        test_interleavings::run_interleaved_release_during_prepare_power_off,
    interleaved_unpin_during_reinit => test_interleavings::run_interleaved_unpin_during_reinit,
    interleaved_second_fault_during_delivery =>
        test_interleavings::run_interleaved_second_fault_during_delivery,
    interleaved_release_as_delivery_ends =>
        test_interleavings::run_interleaved_release_as_delivery_ends,
    interleaved_release_during_close => test_interleavings::run_interleaved_release_during_close,
    interleaved_fault_during_pin => test_interleavings::run_interleaved_fault_during_pin,
    interleaved_fault_and_release_before_pin =>
        test_interleavings::run_interleaved_fault_and_release_before_pin,
    interleaved_fault_during_power_off_drain =>
        test_interleavings::run_interleaved_fault_during_power_off_drain,
    interleaved_concurrent_fault_lock_and_in_flight =>
        test_interleavings::run_interleaved_concurrent_fault_lock_and_in_flight,
}

// ------------------------------------------------------------------
// SMMUv3 model-based sequences
// ------------------------------------------------------------------

/// Runs a model-based sequence against a fresh SMMUv3 driver and hardware model.
fn run_v3_sequence(sequence: impl FnOnce(&mut RustSmmuV3Harness) -> bool) {
    with_driver(|| {
        let mut sut =
            RustSmmuV3Harness::new_default().expect("RustSmmuV3Harness::new_default failed");
        sequence(&mut sut)
    });
}

macro_rules! v3_sequences {
    ($($name:ident => $sequence:path),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run_v3_sequence($sequence);
            }
        )*
    };
}

// The sequences written for SMMUv2 which only use what the two drivers have in common.
v3_sequences! {
    v3_designed_boundary_straddling_and_reclamation =>
        sequences::run_designed_boundary_straddling_and_reclamation,
    v3_designed_permissions_enforcement => sequences::run_designed_permissions_enforcement,
    v3_designed_large_unmap_reclaims_tables => sequences::run_designed_large_unmap_reclaims_tables,
    v3_designed_oom_rollback_mid_map => sequences::run_designed_oom_rollback_mid_map,
    v3_designed_oom_in_create_bti => sequences::run_designed_oom_in_create_bti,
    v3_designed_bti_lifecycle_and_quarantine =>
        sequences::run_designed_bti_lifecycle_and_quarantine,
    v3_designed_split_pmt_lifecycle => sequences::run_designed_split_pmt_lifecycle,
    v3_designed_orphan_and_quarantine_end_of_life =>
        sequences::run_designed_orphan_and_quarantine_end_of_life,
    v3_designed_query_address_bounds => sequences::run_designed_query_address_bounds,
    v3_hardware_model_detects_ordering_and_coherency_hazards =>
        sequences::run_hardware_model_detects_ordering_and_coherency_hazards,
}

// The sequences only SMMUv3 needs.
// Chosen interleavings (SMMUv3).
v3_sequences! {
    v3_interleaved_fault_during_pin => v3_interleavings::run_v3_interleaved_fault_during_pin,
    v3_interleaved_fault_and_release_before_pin =>
        v3_interleavings::run_v3_interleaved_fault_and_release_before_pin,
    v3_interleaved_bti_operations_during_prepare_power_off =>
        v3_interleavings::run_v3_interleaved_bti_operations_during_prepare_power_off,
    v3_interleaved_bti_operations_during_reinit =>
        v3_interleavings::run_v3_interleaved_bti_operations_during_reinit,
    v3_interleaved_release_drains_pending_event =>
        v3_interleavings::run_v3_interleaved_release_drains_pending_event,
}

v3_sequences! {
    v3_designed_init_and_global_config => v3_sequences::run_v3_designed_init_and_global_config,
    v3_designed_unsupported_hardware => v3_sequences::run_v3_designed_unsupported_hardware,
    v3_designed_hardware_variants => v3_sequences::run_v3_designed_hardware_variants,
    v3_designed_bootloader_handoff => v3_sequences::run_v3_designed_bootloader_handoff,
    v3_designed_fault_handling => v3_sequences::run_v3_designed_fault_handling,
    v3_designed_stream_ids_and_limits => v3_sequences::run_v3_designed_stream_ids_and_limits,
    v3_designed_privilege_override => v3_sequences::run_v3_designed_privilege_override,
    v3_designed_event_burst => v3_sequences::run_v3_designed_event_burst,
    v3_designed_forbidden_transactions => v3_sequences::run_v3_designed_forbidden_transactions,
    v3_designed_power_off_and_reinit => v3_sequences::run_v3_designed_power_off_and_reinit,
    v3_designed_off_at_boot => v3_sequences::run_v3_designed_off_at_boot,
    v3_designed_power_cycling_under_load =>
        v3_sequences::run_v3_designed_power_cycling_under_load,
    v3_designed_bti_calls_after_end_of_life =>
        v3_sequences::run_v3_designed_bti_calls_after_end_of_life,
    v3_designed_msi_interrupts => v3_sequences::run_v3_designed_msi_interrupts,
}

#[test]
fn v3_randomized_mini_stress_enforced() {
    run_v3_sequence(|sut| {
        sequences::run_randomized_mini_stress(
            sut,
            ArmSmmuMode::Enforced,
            0x534d_4d55_7633_0001,
            200,
        )
    });
}

#[test]
fn v3_randomized_mini_stress_passthru() {
    run_v3_sequence(|sut| {
        sequences::run_randomized_mini_stress(
            sut,
            ArmSmmuMode::Passthru,
            0x534d_4d55_7633_0002,
            200,
        )
    });
}

/// As `randomized_mini_stress_fresh_seed`, for SMMUv3.
#[test]
#[ignore = "nondeterministic: run with --ignored or set ARM_SMMU_MODEL_SEED"]
fn v3_randomized_mini_stress_fresh_seed() {
    let seed = fresh_model_seed();
    println!("v3_randomized_mini_stress_fresh_seed: ARM_SMMU_MODEL_SEED={seed:#x}");
    host_env::flush_host_stdio();
    run_v3_sequence(|sut| {
        sequences::run_randomized_mini_stress(sut, ArmSmmuMode::Enforced, seed, 300)
    });
    run_v3_sequence(|sut| {
        sequences::run_randomized_mini_stress(sut, ArmSmmuMode::Passthru, seed.wrapping_add(1), 300)
    });
}

// ------------------------------------------------------------------
// Several threads at once
// ------------------------------------------------------------------

/// Fixed number of concurrent stress rounds per operating mode in the default mini-stress tests.
///
/// Using a fixed round count keeps default CQ runs fast (~2-4 s) and makes `ARM_SMMU_MODEL_SEED`
/// replay deterministic regardless of host speed or sanitizer overhead; wall-clock soaking lives
/// in `long_concurrent_stress`.
const CONCURRENT_MINI_ROUNDS: usize = 60;

/// Runs `rounds` rounds of concurrent requests against `sut` in each mode.
///
/// The seed is new every time, and printed: a seed chooses the requests and the order in which
/// the threads take turns, so set `ARM_SMMU_MODEL_SEED` to it to see a failure again. That
/// works on the build which failed. Change the driver, a model or a test and the same seed is
/// a different run.
fn concurrent_stress<S: arm_smmu::common::test_model::SmmuUnderTest>(
    what: &str,
    sut: &mut S,
    rounds: usize,
) -> bool {
    use arm_smmu::common::test_model::concurrent;
    let seed = fresh_model_seed();
    println!("concurrent_mini_stress ({what}): ARM_SMMU_MODEL_SEED={seed:#x}");
    host_env::flush_host_stdio();
    for (mode, seed) in
        [(ArmSmmuMode::Enforced, seed), (ArmSmmuMode::Passthru, seed.wrapping_add(1))]
    {
        let mut stats = concurrent::MtStressStats::default();
        let ok = concurrent::run_concurrent_mini_stress(
            sut,
            mode,
            seed,
            rounds,
            std::time::Duration::MAX,
            &mut stats,
        );
        println!("concurrent_mini_stress ({what}, {mode:?}): {stats:?}");
        if !ok {
            println!(
                "concurrent_mini_stress: FAILED on {what}, {mode:?}; replay with \
                 ARM_SMMU_MODEL_SEED={:#x}",
                if mode == ArmSmmuMode::Enforced { seed } else { seed.wrapping_sub(1) }
            );
            return false;
        }
    }
    true
}

/// The check of a round's results is itself checked: see `concurrent::test_explain`.
#[test]
fn concurrent_round_oracle() {
    run(arm_smmu::common::test_model::concurrent::test_explain);
}

#[test]
fn concurrent_mini_stress() {
    run_sequence(|sut| concurrent_stress("SMMUv2", sut, CONCURRENT_MINI_ROUNDS));
}

#[test]
fn v3_concurrent_mini_stress() {
    run_v3_sequence(|sut| concurrent_stress("SMMUv3", sut, CONCURRENT_MINI_ROUNDS));
}

/// A long run of the concurrent sequences: both drivers in both modes, over and over with a
/// new seed each time, until a time budget is spent. Not run by default:
///
/// ```text
/// ARM_SMMU_STRESS_SECONDS=600 arm_smmu_tests --ignored --nocapture long_concurrent_stress
/// ```
///
/// `ARM_SMMU_STRESS_SECONDS` defaults to 600. A failure prints the seed, the driver and the
/// mode; replay it by setting `ARM_SMMU_MODEL_SEED` to that seed, on the same build.
#[test]
#[ignore = "long: run it by name, with --ignored"]
fn long_concurrent_stress() {
    use arm_smmu::common::test_model::concurrent;
    const ROUNDS: usize = 50;
    let budget = std::time::Duration::from_secs(
        std::env::var("ARM_SMMU_STRESS_SECONDS")
            .ok()
            .map(|text| text.trim().parse().expect("ARM_SMMU_STRESS_SECONDS is a number"))
            .unwrap_or(600),
    );
    let first_seed = fresh_model_seed();
    let start = std::time::Instant::now();
    let mut total = concurrent::MtStressStats::default();
    let mut times_round = 0u64;
    let (mut v2_rounds, mut v3_rounds) = (0usize, 0usize);
    while start.elapsed() < budget {
        let seed = first_seed.wrapping_add(times_round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        println!("long_concurrent_stress: pass {times_round}, ARM_SMMU_MODEL_SEED={seed:#x}");
        host_env::flush_host_stdio();
        for (mode, mode_seed) in
            [(ArmSmmuMode::Enforced, seed), (ArmSmmuMode::Passthru, seed.wrapping_add(1))]
        {
            // (Each run counts its own rounds: the count is also where a run stops.)
            let mut v2_stats = concurrent::MtStressStats::default();
            let left = budget.saturating_sub(start.elapsed());
            run_sequence(|sut| {
                let ok = concurrent::run_concurrent_mini_stress(
                    sut,
                    mode,
                    mode_seed,
                    ROUNDS,
                    left / 2,
                    &mut v2_stats,
                );
                if !ok {
                    println!(
                        "long_concurrent_stress: FAILED on SMMUv2, {mode:?}, \
                         ARM_SMMU_MODEL_SEED={seed:#x}"
                    );
                }
                ok
            });
            let mut v3_stats = concurrent::MtStressStats::default();
            let left = budget.saturating_sub(start.elapsed());
            run_v3_sequence(|sut| {
                let ok = concurrent::run_concurrent_mini_stress(
                    sut,
                    mode,
                    mode_seed,
                    ROUNDS,
                    left,
                    &mut v3_stats,
                );
                if !ok {
                    println!(
                        "long_concurrent_stress: FAILED on SMMUv3, {mode:?}, \
                         ARM_SMMU_MODEL_SEED={seed:#x}"
                    );
                }
                ok
            });
            for stats in [v2_stats, v3_stats] {
                total.rounds += stats.rounds;
                total.requests += stats.requests;
                total.shared_bti_requests += stats.shared_bti_requests;
                total.power_rounds += stats.power_rounds;
            }
            v2_rounds += v2_stats.rounds;
            v3_rounds += v3_stats.rounds;
        }
        times_round += 1;
    }
    println!(
        "long_concurrent_stress: {total:?} ({v2_rounds} rounds on SMMUv2, {v3_rounds} on SMMUv3) \
         in {:?}",
        start.elapsed()
    );
    // A run which was given the time for both and did not reach one of them tested less than
    // it says.
    assert!(budget.as_secs() < 10 || (v2_rounds != 0 && v3_rounds != 0));
}

/// A long run of the randomized stress sequence: SMMUv2, and SMMUv3 on every simulated hardware
/// variant the shared sequences fit, in both modes, with a new seed each round, until a time
/// budget is spent.
///
/// The ordinary tests give the default hardware 200 and 300 steps and each variant 60. This is
/// for the occasions which deserve more, such as before and after rewriting history. It is not
/// run by default:
///
/// ```text
/// ARM_SMMU_STRESS_SECONDS=600 arm_smmu_tests --ignored --nocapture long_randomized_stress
/// ```
///
/// `ARM_SMMU_STRESS_SECONDS` defaults to 600. A failure prints the seed and the variant; replay
/// it by setting `ARM_SMMU_MODEL_SEED` to that seed and the budget to a few seconds.
#[test]
#[ignore = "long: run it by name, with --ignored"]
fn long_randomized_stress_all_hardware_variants() {
    const STEPS: usize = 300;
    let seed_from_env =
        std::env::var("ARM_SMMU_MODEL_SEED").ok().is_some_and(|s| !s.trim().is_empty());
    let budget = std::time::Duration::from_secs(
        std::env::var("ARM_SMMU_STRESS_SECONDS")
            .ok()
            .map(|text| text.trim().parse().expect("ARM_SMMU_STRESS_SECONDS is a number"))
            .unwrap_or(if seed_from_env { 0 } else { 600 }),
    );
    let first_seed = fresh_model_seed();
    let start = std::time::Instant::now();
    let mut rounds = 0u64;
    let mut runs = 0u64;
    while (rounds == 0 && seed_from_env) || start.elapsed() < budget {
        let seed = if rounds == 0 {
            first_seed
        } else {
            let mut z = first_seed.wrapping_add(rounds.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let period = 1 + (seed % 4) as u32;
        println!("long_randomized_stress: round {rounds}, ARM_SMMU_MODEL_SEED={seed:#x}");
        host_env::flush_host_stdio();
        run_sequence(|sut| {
            let mut ok = true;
            'v2: for (power, period, powered_at_boot) in
                [("", 0, true), (", power cycling", period, true), (", off at boot", period, false)]
            {
                sut.set_default_config(SimHardwareConfig {
                    powered_at_boot,
                    ..SimHardwareConfig::default()
                });
                sut.set_power_cycling(period);
                for mode in [ArmSmmuMode::Enforced, ArmSmmuMode::Passthru] {
                    if !sequences::run_randomized_mini_stress(sut, mode, seed, STEPS) {
                        println!(
                            "long_randomized_stress: FAILED on SMMUv2{power} (period {period}), {mode:?}, ARM_SMMU_MODEL_SEED={seed:#x}"
                        );
                        ok = false;
                        break 'v2;
                    }
                    runs += 1;
                }
            }
            sut.set_power_cycling(0);
            sut.set_default_config(Default::default());
            ok
        });
        run_v3_sequence(|sut| {
            let ok = v3_sequences::for_each_hardware_variant(|what, cfg, shared| {
                if !shared || (!(rounds == 0 && seed_from_env) && start.elapsed() >= budget) {
                    return true;
                }
                // Each variant as it is; then with the SMMU prepared for power-off (and, every
                // other time, without power) around every `period`th operation; then the same
                // starting from an SMMU which is off at boot.
                for (power, period, powered_at_boot) in [
                    ("", 0, true),
                    (", power cycling", period, true),
                    (", off at boot", period, false),
                ] {
                    sut.set_default_config(SimV3Config { powered_at_boot, ..cfg });
                    sut.set_power_cycling(period);
                    for mode in [ArmSmmuMode::Enforced, ArmSmmuMode::Passthru] {
                        if !sequences::run_randomized_mini_stress(sut, mode, seed, STEPS) {
                            println!(
                                "long_randomized_stress: FAILED on SMMUv3 \
                                 variant \"{what}\"{power} (period {period}), {mode:?}, \
                                 ARM_SMMU_MODEL_SEED={seed:#x}"
                            );
                            sut.set_power_cycling(0);
                            return false;
                        }
                        runs += 1;
                    }
                }
                true
            });
            sut.set_power_cycling(0);
            sut.set_default_config(Default::default());
            ok
        });
        rounds += 1;
    }
    println!(
        "long_randomized_stress: {runs} runs of {STEPS} steps in {rounds} round(s), {:?}",
        start.elapsed()
    );
}

// ------------------------------------------------------------------
// Detector self-tests of the SMMUv3 hardware model
// ------------------------------------------------------------------

table_tests! {
    v3_sequences::V3_DETECTOR_SELF_TESTS, run,
    every_v3_detector_self_test_is_a_test:
    v3_detector_correct_setup_is_clean => "CorrectSetupIsClean",
    v3_detector_two_doublewords_of_reachable_ste => "TwoDoublewordsOfReachableSte",
    v3_detector_transient_ste_value => "TransientSteValue",
    v3_detector_ste_stored_before_cd => "SteStoredBeforeCd",
    v3_detector_store_never_cleaned => "StoreNeverCleaned",
    v3_detector_bypass_in_enforced_mode => "BypassInEnforcedMode",
    v3_detector_disabled_with_bypass => "DisabledWithBypass",
    v3_detector_ste_change_not_invalidated => "SteChangeNotInvalidated",
    v3_detector_cfgi_without_sync => "CfgiWithoutSync",
    v3_detector_ste_store_not_cleaned => "SteStoreNotCleaned",
    v3_detector_ste_points_at_invalid_cd => "StePointsAtInvalidCd",
    v3_detector_cd_torn_down_while_reachable => "CdTornDownWhileReachable",
    v3_detector_cd_change_not_invalidated => "CdChangeNotInvalidated",
    v3_detector_asid_not_flushed_after_retirement => "AsidNotFlushedAfterRetirement",
    v3_detector_new_leaf_not_invalidated => "NewLeafNotInvalidated",
    v3_detector_leaf_freed_while_reachable => "LeafFreedWhileReachable",
    v3_detector_global_leaf_descriptor => "GlobalLeafDescriptor",
    v3_detector_pinned_page_released_while_mapped => "PinnedPageReleasedWhileMapped",
    v3_detector_table_cache_ordering => "TableCacheOrdering",
    v3_poll_until_spins_yields_and_times_out => "PollUntilSpinsYieldsAndTimesOut",
    v3_log_limiter_allows_a_burst_then_one_a_second => "LogLimiterAllowsABurstThenOneASecond",
    v3_detector_uninitialized_ste => "UninitializedSte",
    v3_detector_ste_attr_types_without_ovr => "SteAttrTypesWithoutOvr",
    v3_detector_ats_without_atschk => "AtsWithoutAtschk",
    v3_detector_enabled_with_unknown_caches => "EnabledWithUnknownCaches",
    v3_detector_msi_address_left_set => "MsiAddressLeftSet",
    v3_detector_msi_cfg_guarded_and_validated => "MsiCfgGuardedAndValidated",
    v3_detector_msi_delivery_and_abort_error => "MsiDeliveryAndAbortError",
    v3_detector_invalidation_issued_before_store => "InvalidationIssuedBeforeStore",
    v3_detector_register_access_without_power => "RegisterAccessWithoutPower",
    v3_detector_bypass_after_power_cycle => "BypassAfterPowerCycle",
    v3_detector_stale_caches_after_disable => "StaleCachesAfterDisable",
    v3_expected_capability_comparisons => "ExpectedCapabilityComparisons",
    v3_detector_command_not_cleaned => "CommandNotCleaned",
    v3_detector_published_without_barrier => "PublishedWithoutBarrier",
    v3_detector_guarded_register_written_while_enabled => "GuardedRegisterWrittenWhileEnabled",
    v3_detector_enable_used_before_acknowledged => "EnableUsedBeforeAcknowledged",
    v3_detector_illegal_command => "IllegalCommand",
    v3_detector_command_queue_wrap_and_full => "CommandQueueWrapAndFull",
    v3_detector_event_queue_coherent => "EventQueueCoherent",
    v3_detector_event_queue_non_coherent => "EventQueueNonCoherent",
}
