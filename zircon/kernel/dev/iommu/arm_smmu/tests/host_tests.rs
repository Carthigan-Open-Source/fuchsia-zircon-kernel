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
//! - **Unit tests** (`unit_tests.rs`, `v2/unit_tests.rs`, `v3/unit_tests.rs`), which the kernel
//!   also runs (`k ut arm_smmu`, `k ut arm_smmu_v2`, `k ut arm_smmu_v3`).
//! - **Self-tests of the host environment** (`common/host_env.rs`).
//!
//! The test functions themselves return `bool` and log what failed, because the same functions
//! run in the kernel, where a test must not panic. Each `#[test]` here asserts one of them.
//!
//! Every test runs on its own thread, and the host environment is per-thread, so tests do not
//! share an environment.

// The driver crate has kernel-only entry points and helpers which nothing uses in this build.
#[allow(dead_code)]
#[path = "../mod.rs"]
mod arm_smmu;

use arm_smmu::common::host_env;
use arm_smmu::unit_tests;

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
