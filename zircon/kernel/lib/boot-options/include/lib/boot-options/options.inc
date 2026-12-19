// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/576429247): Delete once the Rust `BootOptions` struct
// (//zircon/kernel/lib/boot-options/src/lib.rs) is the source of truth.
//
// This file is #include'd multiple times with the DEFINE_OPTION macro defined.
//
// #define DEFINE_OPTION(name, type, member, {init}) ...
// #include "options.inc"
// #undef DEFINE_OPTION
//
// See boot-options.h for admonitions about what kinds of types can be used.
//
// Each option is documented by the doc comment of its field in the Rust
// `BootOptions` struct (//zircon/kernel/lib/boot-options/src/lib.rs), from
// which //docs/gen/boot-options.md is generated.
//
// Options must be listed in alphabetical order by name, here and in each of
// the machine-specific files.

DEFINE_OPTION("aslr.disable", bool, aslr_disabled, {false})

DEFINE_OPTION("aslr.entropy_bits", uint8_t, aslr_entropy_bits, {30})

DEFINE_OPTION("kernel.bufferchain.reserve-pages", uint64_t, bufferchain_reserve_pages, {32})

DEFINE_OPTION("kernel.bypass-debuglog", bool, bypass_debuglog, {false})

DEFINE_OPTION("kernel.compression.at_memory_pressure", bool, compression_at_memory_pressure,
              {false})

DEFINE_OPTION("kernel.compression.lz4.acceleration", uint32_t, compression_lz4_acceleration, {11})

DEFINE_OPTION("kernel.compression.random-debug-compress", bool, random_debug_compress, {false})

DEFINE_OPTION("kernel.compression.reclaim_anonymous", bool, compression_reclaim_anonymous, {false})

DEFINE_OPTION("kernel.compression.reclaim_zero_forks", bool, compression_reclaim_zero_forks,
              {false})

DEFINE_OPTION("kernel.compression.storage-strategy", CompressionStorageStrategy,
              compression_storage_strategy, {CompressionStorageStrategy::kNone})

DEFINE_OPTION("kernel.compression.strategy", CompressionStrategy, compression_strategy,
              {CompressionStrategy::kNone})

DEFINE_OPTION("kernel.compression.threshold", uint32_t, compression_threshold, {70})

DEFINE_OPTION("kernel.cprng-disable.hw-rng", bool, cprng_disable_hw_rng, {false})

DEFINE_OPTION("kernel.cprng-disable.jitterentropy", bool, cprng_disable_jitterentropy, {false})

DEFINE_OPTION("kernel.cprng-reseed-require.hw-rng", bool, cprng_reseed_require_hw_rng, {false})

DEFINE_OPTION("kernel.cprng-reseed-require.jitterentropy", bool, cprng_reseed_require_jitterentropy,
              {false})

DEFINE_OPTION("kernel.cprng-seed-require.cmdline", bool, cprng_seed_require_cmdline, {false})

DEFINE_OPTION("kernel.cprng-seed-require.hw-rng", bool, cprng_seed_require_hw_rng, {false})

DEFINE_OPTION("kernel.cprng-seed-require.jitterentropy", bool, cprng_seed_require_jitterentropy,
              {false})

DEFINE_OPTION("kernel.debug.boot-spin", bool, debug_boot_spin, {false})

DEFINE_OPTION("kernel.debug_uart_poll", bool, debug_uart_poll, {false})

DEFINE_OPTION("kernel.enable-debugging-syscalls", bool, enable_debugging_syscalls, {false})

DEFINE_OPTION("kernel.enable-serial-syscalls", SerialDebugSyscalls, enable_serial_syscalls,
              {SerialDebugSyscalls::kDisabled})

// RedactedHex parses an arbitrary-length (but bounded like SmallString) string
// of ASCII hex digits, and then overwrites those digits in the original
// command line text in the ZBI's physical memory so the entropy_mixin string
// in the BootOptions struct is the only place that has those bits.
DEFINE_OPTION("kernel.entropy-mixin", RedactedHex, entropy_mixin, {})

DEFINE_OPTION("kernel.entropy-test.len", uint64_t, entropy_test_len, {kMaxEntropyLength})

DEFINE_OPTION("kernel.entropy-test.src", EntropyTestSource, entropy_test_src,
              {EntropyTestSource::kHwRng})

DEFINE_OPTION("kernel.force-watchdog-disabled", bool, force_watchdog_disabled, {false})

DEFINE_OPTION("kernel.halt-on-panic", bool, halt_on_panic, {false})

DEFINE_OPTION("kernel.heap.alloc-fill-threshold", uint64_t, heap_alloc_fill_threshold, {0})

DEFINE_OPTION("kernel.heap.enable-virtual", bool, enable_virtual_heap, {false})

DEFINE_OPTION("kernel.heap.max-size-mb", uint64_t, heap_max_size_mb, {2048})

DEFINE_OPTION("kernel.jitterentropy.bc", uint32_t, jitterentropy_bc, {512})

DEFINE_OPTION("kernel.jitterentropy.bs", uint32_t, jitterentropy_bs, {64})

DEFINE_OPTION("kernel.jitterentropy.entropy_per_1000_bytes", uint32_t,
              jitterentropy_entropy_per_1000_bytes, {50})

DEFINE_OPTION("kernel.jitterentropy.ll", uint32_t, jitterentropy_ll, {1})

DEFINE_OPTION("kernel.jitterentropy.ml", uint32_t, jitterentropy_ml, {32})

DEFINE_OPTION("kernel.jitterentropy.raw", bool, jitterentropy_raw, {true})

DEFINE_OPTION("kernel.lockup-detector.critical-section-fatal-threshold-ms", uint64_t,
              lockup_detector_critical_section_fatal_threshold_ms, {10000})

// TODO(maniscalco): Set a default threshold that is high enough that it won't erronously trigger
// under qemu.  Alternatively, set an aggressive default threshold in code and override in
// virtualized environments and scripts that start qemu.
DEFINE_OPTION("kernel.lockup-detector.critical-section-threshold-ms", uint64_t,
              lockup_detector_critical_section_threshold_ms, {3000})

DEFINE_OPTION("kernel.lockup-detector.diagnostic-query-timeout-ms", uint64_t,
              lockup_detector_diagnostic_query_timeout_ms, {100})

DEFINE_OPTION("kernel.lockup-detector.fair-starvation-exception", bool,
              lockup_detector_fair_starvation_exception, {false})

DEFINE_OPTION("kernel.lockup-detector.fair-starvation-relief-ms", uint64_t,
              lockup_detector_fair_starvation_relief_ms, {0})

DEFINE_OPTION("kernel.lockup-detector.fair-starvation-relief-percent", uint32_t,
              lockup_detector_fair_starvation_relief_percent, {5})

DEFINE_OPTION("kernel.lockup-detector.fair-starvation-relief-window-ms", uint64_t,
              lockup_detector_fair_starvation_relief_window_ms, {20})

DEFINE_OPTION("kernel.lockup-detector.fair-starvation-threshold-ms", uint64_t,
              lockup_detector_fair_starvation_threshold_ms, {0})

DEFINE_OPTION("kernel.lockup-detector.heartbeat-age-fatal-threshold-ms", uint64_t,
              lockup_detector_age_fatal_threshold_ms, {10000})

DEFINE_OPTION("kernel.lockup-detector.heartbeat-age-threshold-ms", uint64_t,
              lockup_detector_heartbeat_age_threshold_ms, {3000})

DEFINE_OPTION("kernel.lockup-detector.heartbeat-period-ms", uint64_t,
              lockup_detector_heartbeat_period_ms, {1000})

DEFINE_OPTION("kernel.lockup-detector.scheduler-dump-timeout-ms", uint64_t,
              lockup_detector_scheduler_dump_timeout_ms, {10})

DEFINE_OPTION("kernel.memory-limit-dbg", bool, memory_limit_dbg, {true})

DEFINE_OPTION("kernel.memory-limit-mb", uint64_t, memory_limit_mb, {0})

DEFINE_OPTION("kernel.oom.behavior", OomBehavior, oom_behavior, {OomBehavior::kReboot})

DEFINE_OPTION("kernel.oom.critical-mb", uint64_t, oom_critical_threshold_mb, {150})

DEFINE_OPTION("kernel.oom.debounce-mb", uint64_t, oom_debounce_mb, {1})

DEFINE_OPTION("kernel.oom.enable", bool, oom_enabled, {true})

DEFINE_OPTION("kernel.oom.evict-at-warning", bool, oom_evict_at_warning, {false})

DEFINE_OPTION("kernel.oom.evict-continuous", bool, oom_evict_continuous, {false})

DEFINE_OPTION("kernel.oom.evict-with-min-target", bool, oom_evict_with_min_target, {true})

DEFINE_OPTION("kernel.oom.eviction-delay-ms", uint64_t, oom_eviction_delay_ms, {5000})

DEFINE_OPTION("kernel.oom.eviction-delta-at-oom-mb", uint64_t, oom_eviction_delta_at_oom_mb, {10})

DEFINE_OPTION("kernel.oom.experimental_expand_memory_stall", bool, experimental_expand_memory_stall,
              {false})

DEFINE_OPTION("kernel.oom.hysteresis-seconds", uint64_t, oom_hysteresis_seconds, {10})

DEFINE_OPTION("kernel.oom.imminent-oom-delta-mb", uint64_t, oom_imminent_oom_delta_mb, {10})

DEFINE_OPTION("kernel.oom.outofmemory-mb", uint64_t, oom_out_of_memory_threshold_mb, {50})

DEFINE_OPTION("kernel.oom.reboot-timeout-ms", uint32_t, oom_timeout_ms, {50000})

DEFINE_OPTION("kernel.oom.trigger-on-alloc-failure", bool, oom_trigger_on_alloc_failure, {true})

DEFINE_OPTION("kernel.oom.warning-mb", uint64_t, oom_warning_threshold_mb, {300})

DEFINE_OPTION("kernel.page-scanner.accessed-scan-interval-ms", uint32_t,
              page_scanner_accessed_scan_interval_ms, {3000})

DEFINE_OPTION("kernel.page-scanner.active-ratio-multiplier", uint32_t,
              page_scanner_active_ratio_multiplier, {2})

DEFINE_OPTION("kernel.page-scanner.enable-eviction", bool, page_scanner_enable_eviction, {true})

DEFINE_OPTION("kernel.page-scanner.lru-action", ScannerLruAction, lru_action,
              {ScannerLruAction::kNone})

DEFINE_OPTION("kernel.page-scanner.max-aging-interval-ms", uint32_t,
              page_scanner_max_aging_interval_ms, {15000})

DEFINE_OPTION("kernel.page-scanner.min-aging-interval-ms", uint32_t,
              page_scanner_min_aging_interval_ms, {2000})

DEFINE_OPTION("kernel.page-scanner.page-table-eviction-period-ms", uint32_t,
              page_scanner_page_table_eviction_period_ms, {10000})

DEFINE_OPTION("kernel.page-scanner.page-table-eviction-policy", PageTableEvictionPolicy,
              page_scanner_page_table_eviction_policy, {PageTableEvictionPolicy::kAlways})

DEFINE_OPTION("kernel.page-scanner.start-at-boot", bool, page_scanner_start_at_boot, {true})

DEFINE_OPTION("kernel.page-scanner.zero-page-scans-per-second", uint64_t,
              page_scanner_zero_page_scans_per_second, {20000})

DEFINE_OPTION("kernel.persistent-dlog.target-size", uint32_t, persistent_dlog_target_size, {0})

DEFINE_OPTION("kernel.phys.backtrace-max", uint32_t, phys_backtrace_max, {64})

DEFINE_OPTION("kernel.phys.print-stack-max", uint32_t, phys_print_stack_max, {1024})

DEFINE_OPTION("kernel.phys.verbose", bool, phys_verbose, {true})

DEFINE_OPTION("kernel.pmm-checker.action", CheckFailAction, pmm_checker_action,
              {CheckFailAction::kOops})

DEFINE_OPTION("kernel.pmm-checker.enable", CheckerEnable, pmm_checker_enabled,
              {CheckerEnable::kFalse})

DEFINE_OPTION("kernel.pmm-checker.fill-size", AutoOr<uint64_t>, pmm_checker_fill_size, {})

DEFINE_OPTION("kernel.pmm.alloc-random-should-wait", bool, pmm_alloc_random_should_wait, {false})

DEFINE_OPTION("kernel.port.max-observers", uint64_t, max_port_observers, {50000})

DEFINE_OPTION("kernel.portobserver.reserve-pages", uint64_t, port_observer_reserve_pages, {8})

DEFINE_OPTION("kernel.portpacket.reserve-pages", uint64_t, port_packet_reserve_pages, {1})

DEFINE_OPTION("kernel.power.boot-boost", bool, power_boot_boost, {true})

DEFINE_OPTION("kernel.power.cpu-idle", bool, power_cpu_idle, {false})

DEFINE_OPTION("kernel.power.deep-suspend-keep-cpu-state", bool, power_deep_suspend_keep_cpu_state,
              {false})

DEFINE_OPTION("kernel.power.opp-down-hysteresis-us", uint64_t, power_opp_down_hysteresis_us, {500})

DEFINE_OPTION("kernel.power.rppm", bool, power_rppm, {false})

DEFINE_OPTION("kernel.ppb.borrow-on-mru", bool, ppb_borrow_on_mru, {false})

DEFINE_OPTION("kernel.ppb.loan", bool, ppb_loan, {false})

DEFINE_OPTION("kernel.ppb.replace-on-unloan", bool, ppb_replace_on_unloan, {false})

DEFINE_OPTION("kernel.render-dlog-to-crashlog", bool, render_dlog_to_crashlog, {false})

DEFINE_OPTION("kernel.root-job.behavior", RootJobBehavior, root_job_behavior,
              {RootJobBehavior::kReboot})

DEFINE_OPTION("kernel.root-job.notice", SmallString, root_job_notice, {})

DEFINE_OPTION("kernel.scheduler.deadline-wake-affinity", bool, scheduler_deadline_wake_affinity,
              {false})

DEFINE_OPTION("kernel.scheduler.enable-new-wakeup-accounting", bool, enable_new_wakeup_accounting,
              {false})

DEFINE_OPTION("kernel.scheduler.fair-demand-weighted-decay", bool,
              scheduler_fair_demand_weighted_decay, {true})

DEFINE_OPTION("kernel.scheduler.fair-placement-affinity", FairPlacementAffinity,
              scheduler_fair_placement_affinity, {FairPlacementAffinity::kIdle})

DEFINE_OPTION("kernel.scheduler.pi-target-eligibility", bool, scheduler_pi_target_eligibility,
              {true})

DEFINE_OPTION("kernel.scheduler.prefer-little-cpus", bool, scheduler_prefer_little_cpus, {false})

DEFINE_OPTION("kernel.scheduler.variable-demand-migration", bool,
              scheduler_variable_demand_migration, {false})

DEFINE_OPTION("kernel.scheduler.variable-demand-placement", bool,
              scheduler_variable_demand_placement, {false})

DEFINE_OPTION("kernel.scheduler.variable-demand-reservation", bool,
              scheduler_variable_demand_reservation, {false})

DEFINE_OPTION("kernel.select", SmallString, select, {"zircon"})

DEFINE_OPTION("kernel.select.userboot", SmallString, userboot, {"userboot"})

DEFINE_OPTION("kernel.serial", uart::all::Config<>, serial, {})

DEFINE_OPTION("kernel.shell", bool, shell, {false})

DEFINE_OPTION("kernel.shell.script", SmallString, shell_script, {})

DEFINE_OPTION("kernel.smp.ht", bool, smp_ht_enabled, {true})

DEFINE_OPTION("kernel.smp.maxcpus", AutoOr<uint32_t>, smp_max_cpus, {})

DEFINE_OPTION("kernel.stack.canary-percent-free", uint64_t, stack_canary_percent_free, {0})

DEFINE_OPTION("kernel.test.ram.reserve", stdbind::optional<RamReservation>, test_ram_reserve, {})

DEFINE_OPTION("kernel.ubsan.action", CheckFailAction, ubsan_action, {CheckFailAction::kPanic})

DEFINE_OPTION("kernel.userpager.overtime_printout_limit", uint32_t,
              userpager_overtime_printout_limit, {4})

DEFINE_OPTION("kernel.userpager.overtime_timeout_seconds", uint64_t,
              userpager_overtime_timeout_seconds, {300})

DEFINE_OPTION("kernel.userpager.overtime_wait_seconds", uint64_t, userpager_overtime_wait_seconds,
              {20})

DEFINE_OPTION("kernel.vdso.always_use_next", bool, always_use_next_vdso, {false})

DEFINE_OPTION("ktrace.bufsize", uint32_t, ktrace_bufsize, {32})

DEFINE_OPTION("ktrace.grpmask", uint32_t, ktrace_grpmask, {0x000})

DEFINE_OPTION("vdso.clock_get_force_syscall", bool, vdso_clock_get_force_syscall, {false})

DEFINE_OPTION("vdso.ticks_get_force_syscall", bool, vdso_ticks_get_force_syscall, {false})

// Machine-specific options are included here.

#if defined(__x86_64__)
#include "x86.inc"
#elif defined(__aarch64__)
#include "arm64.inc"
#elif defined(__riscv)
#include "riscv64.inc"
#endif
