// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust definitions of the C++ `BootOptions` struct and its member types.
//!
//! These are spelled out by hand and must be kept in sync with the C++
//! definitions under `include/lib/boot-options/`. Each is annotated with
//! `#[check_cpp_layout]`, which statically asserts that its layout is that of the
//! bindgen-generated definition of the C++ type.
//!
//! TODO(https://fxbug.dev/576429247): Remove layout checks once the Rust is the
//! source of truth.

#![no_std]

mod arm64;
mod types;
mod x86;

pub use arm64::*;
pub use types::*;
pub use x86::*;

use core::ffi::{c_char, c_int};

use boot_options_bindings as bindings;
use boot_options_macro::check_cpp_layout;

/// The kernel's boot options, as documented in `//docs/gen/boot-options.md`.
///
/// The fields are in one-to-one correspondence with those of the C++
/// `BootOptions`, which are defined by `include/lib/boot-options/options.inc`
/// and the architecture-specific `.inc` files beside it.
#[check_cpp_layout]
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct BootOptions {
    /// See `aslr.disable`.
    pub aslr_disabled: bool,

    /// See `aslr.entropy_bits`.
    pub aslr_entropy_bits: u8,

    /// See `kernel.bufferchain.reserve-pages`.
    pub bufferchain_reserve_pages: u64,

    /// See `kernel.bypass-debuglog`.
    pub bypass_debuglog: bool,

    /// See `kernel.compression.at_memory_pressure`.
    pub compression_at_memory_pressure: bool,

    /// See `kernel.compression.lz4.acceleration`.
    pub compression_lz4_acceleration: u32,

    /// See `kernel.compression.random-debug-compress`.
    pub random_debug_compress: bool,

    /// See `kernel.compression.reclaim_anonymous`.
    pub compression_reclaim_anonymous: bool,

    /// See `kernel.compression.reclaim_zero_forks`.
    pub compression_reclaim_zero_forks: bool,

    /// See `kernel.compression.storage-strategy`.
    pub compression_storage_strategy: CompressionStorageStrategy,

    /// See `kernel.compression.strategy`.
    pub compression_strategy: CompressionStrategy,

    /// See `kernel.compression.threshold`.
    pub compression_threshold: u32,

    /// See `kernel.cprng-disable.hw-rng`.
    pub cprng_disable_hw_rng: bool,

    /// See `kernel.cprng-disable.jitterentropy`.
    pub cprng_disable_jitterentropy: bool,

    /// See `kernel.cprng-reseed-require.hw-rng`.
    pub cprng_reseed_require_hw_rng: bool,

    /// See `kernel.cprng-reseed-require.jitterentropy`.
    pub cprng_reseed_require_jitterentropy: bool,

    /// See `kernel.cprng-seed-require.cmdline`.
    pub cprng_seed_require_cmdline: bool,

    /// See `kernel.cprng-seed-require.hw-rng`.
    pub cprng_seed_require_hw_rng: bool,

    /// See `kernel.cprng-seed-require.jitterentropy`.
    pub cprng_seed_require_jitterentropy: bool,

    /// See `kernel.debug.boot-spin`.
    pub debug_boot_spin: bool,

    /// See `kernel.debug_uart_poll`.
    pub debug_uart_poll: bool,

    /// See `kernel.enable-debugging-syscalls`.
    pub enable_debugging_syscalls: bool,

    /// See `kernel.enable-serial-syscalls`.
    pub enable_serial_syscalls: SerialDebugSyscalls,

    /// See `kernel.entropy-mixin`.
    pub entropy_mixin: RedactedHex,

    /// See `kernel.entropy-test.len`.
    pub entropy_test_len: u64,

    /// See `kernel.entropy-test.src`.
    pub entropy_test_src: EntropyTestSource,

    /// See `kernel.force-watchdog-disabled`.
    pub force_watchdog_disabled: bool,

    /// See `kernel.halt-on-panic`.
    pub halt_on_panic: bool,

    /// See `kernel.heap.alloc-fill-threshold`.
    pub heap_alloc_fill_threshold: u64,

    /// See `kernel.heap.enable-virtual`.
    pub enable_virtual_heap: bool,

    /// See `kernel.heap.max-size-mb`.
    pub heap_max_size_mb: u64,

    /// See `kernel.jitterentropy.bc`.
    pub jitterentropy_bc: u32,

    /// See `kernel.jitterentropy.bs`.
    pub jitterentropy_bs: u32,

    /// See `kernel.jitterentropy.entropy_per_1000_bytes`.
    pub jitterentropy_entropy_per_1000_bytes: u32,

    /// See `kernel.jitterentropy.ll`.
    pub jitterentropy_ll: u32,

    /// See `kernel.jitterentropy.ml`.
    pub jitterentropy_ml: u32,

    /// See `kernel.jitterentropy.raw`.
    pub jitterentropy_raw: bool,

    /// See `kernel.lockup-detector.critical-section-fatal-threshold-ms`.
    pub lockup_detector_critical_section_fatal_threshold_ms: u64,

    /// See `kernel.lockup-detector.critical-section-threshold-ms`.
    pub lockup_detector_critical_section_threshold_ms: u64,

    /// See `kernel.lockup-detector.diagnostic-query-timeout-ms`.
    pub lockup_detector_diagnostic_query_timeout_ms: u64,

    /// See `kernel.lockup-detector.fair-starvation-exception`.
    pub lockup_detector_fair_starvation_exception: bool,

    /// See `kernel.lockup-detector.fair-starvation-relief-ms`.
    pub lockup_detector_fair_starvation_relief_ms: u64,

    /// See `kernel.lockup-detector.fair-starvation-relief-percent`.
    pub lockup_detector_fair_starvation_relief_percent: u32,

    /// See `kernel.lockup-detector.fair-starvation-relief-window-ms`.
    pub lockup_detector_fair_starvation_relief_window_ms: u64,

    /// See `kernel.lockup-detector.fair-starvation-threshold-ms`.
    pub lockup_detector_fair_starvation_threshold_ms: u64,

    /// See `kernel.lockup-detector.heartbeat-age-fatal-threshold-ms`.
    pub lockup_detector_age_fatal_threshold_ms: u64,

    /// See `kernel.lockup-detector.heartbeat-age-threshold-ms`.
    pub lockup_detector_heartbeat_age_threshold_ms: u64,

    /// See `kernel.lockup-detector.heartbeat-period-ms`.
    pub lockup_detector_heartbeat_period_ms: u64,

    /// See `kernel.memory-limit-dbg`.
    pub memory_limit_dbg: bool,

    /// See `kernel.memory-limit-mb`.
    pub memory_limit_mb: u64,

    /// See `kernel.oom.behavior`.
    pub oom_behavior: OomBehavior,

    /// See `kernel.oom.critical-mb`.
    pub oom_critical_threshold_mb: u64,

    /// See `kernel.oom.debounce-mb`.
    pub oom_debounce_mb: u64,

    /// See `kernel.oom.enable`.
    pub oom_enabled: bool,

    /// See `kernel.oom.evict-at-warning`.
    pub oom_evict_at_warning: bool,

    /// See `kernel.oom.evict-continuous`.
    pub oom_evict_continuous: bool,

    /// See `kernel.oom.evict-with-min-target`.
    pub oom_evict_with_min_target: bool,

    /// See `kernel.oom.eviction-delay-ms`.
    pub oom_eviction_delay_ms: u64,

    /// See `kernel.oom.eviction-delta-at-oom-mb`.
    pub oom_eviction_delta_at_oom_mb: u64,

    /// See `kernel.oom.experimental_expand_memory_stall`.
    pub experimental_expand_memory_stall: bool,

    /// See `kernel.oom.hysteresis-seconds`.
    pub oom_hysteresis_seconds: u64,

    /// See `kernel.oom.imminent-oom-delta-mb`.
    pub oom_imminent_oom_delta_mb: u64,

    /// See `kernel.oom.outofmemory-mb`.
    pub oom_out_of_memory_threshold_mb: u64,

    /// See `kernel.oom.reboot-timeout-ms`.
    pub oom_timeout_ms: u32,

    /// See `kernel.oom.trigger-on-alloc-failure`.
    pub oom_trigger_on_alloc_failure: bool,

    /// See `kernel.oom.warning-mb`.
    pub oom_warning_threshold_mb: u64,

    /// See `kernel.page-scanner.accessed-scan-interval-ms`.
    pub page_scanner_accessed_scan_interval_ms: u32,

    /// See `kernel.page-scanner.active-ratio-multiplier`.
    pub page_scanner_active_ratio_multiplier: u32,

    /// See `kernel.page-scanner.enable-eviction`.
    pub page_scanner_enable_eviction: bool,

    /// See `kernel.page-scanner.lru-action`.
    pub lru_action: ScannerLruAction,

    /// See `kernel.page-scanner.max-aging-interval-ms`.
    pub page_scanner_max_aging_interval_ms: u32,

    /// See `kernel.page-scanner.min-aging-interval-ms`.
    pub page_scanner_min_aging_interval_ms: u32,

    /// See `kernel.page-scanner.page-table-eviction-period-ms`.
    pub page_scanner_page_table_eviction_period_ms: u32,

    /// See `kernel.page-scanner.page-table-eviction-policy`.
    pub page_scanner_page_table_eviction_policy: PageTableEvictionPolicy,

    /// See `kernel.page-scanner.start-at-boot`.
    pub page_scanner_start_at_boot: bool,

    /// See `kernel.page-scanner.zero-page-scans-per-second`.
    pub page_scanner_zero_page_scans_per_second: u64,

    /// See `kernel.persistent-dlog.target-size`.
    pub persistent_dlog_target_size: u32,

    /// See `kernel.phys.backtrace-max`.
    pub phys_backtrace_max: u32,

    /// See `kernel.phys.print-stack-max`.
    pub phys_print_stack_max: u32,

    /// See `kernel.phys.verbose`.
    pub phys_verbose: bool,

    /// See `kernel.pmm-checker.action`.
    pub pmm_checker_action: CheckFailAction,

    /// See `kernel.pmm-checker.enable`.
    pub pmm_checker_enabled: CheckerEnable,

    /// See `kernel.pmm-checker.fill-size`.
    pub pmm_checker_fill_size: AutoOr<u64>,

    /// See `kernel.pmm.alloc-random-should-wait`.
    pub pmm_alloc_random_should_wait: bool,

    /// See `kernel.port.max-observers`.
    pub max_port_observers: u64,

    /// See `kernel.portobserver.reserve-pages`.
    pub port_observer_reserve_pages: u64,

    /// See `kernel.portpacket.reserve-pages`.
    pub port_packet_reserve_pages: u64,

    /// See `kernel.power.boot-boost`.
    pub power_boot_boost: bool,

    /// See `kernel.power.rppm`.
    pub power_rppm: bool,

    /// See `kernel.ppb.borrow-on-mru`.
    pub ppb_borrow_on_mru: bool,

    /// See `kernel.ppb.loan`.
    pub ppb_loan: bool,

    /// See `kernel.ppb.replace-on-unloan`.
    pub ppb_replace_on_unloan: bool,

    /// See `kernel.render-dlog-to-crashlog`.
    pub render_dlog_to_crashlog: bool,

    /// See `kernel.root-job.behavior`.
    pub root_job_behavior: RootJobBehavior,

    /// See `kernel.root-job.notice`.
    pub root_job_notice: SmallString,

    /// See `kernel.scheduler.deadline-wake-affinity`.
    pub scheduler_deadline_wake_affinity: bool,

    /// See `kernel.scheduler.enable-new-wakeup-accounting`.
    pub enable_new_wakeup_accounting: bool,

    /// See `kernel.scheduler.fair-demand-weighted-decay`.
    pub scheduler_fair_demand_weighted_decay: bool,

    /// See `kernel.scheduler.fair-placement-affinity`.
    pub scheduler_fair_placement_affinity: FairPlacementAffinity,

    /// See `kernel.scheduler.pi-target-eligibility`.
    pub scheduler_pi_target_eligibility: bool,

    /// See `kernel.scheduler.prefer-little-cpus`.
    pub scheduler_prefer_little_cpus: bool,

    /// See `kernel.scheduler.variable-demand-migration`.
    pub scheduler_variable_demand_migration: bool,

    /// See `kernel.scheduler.variable-demand-placement`.
    pub scheduler_variable_demand_placement: bool,

    /// See `kernel.scheduler.variable-demand-reservation`.
    pub scheduler_variable_demand_reservation: bool,

    /// See `kernel.select`.
    pub select: SmallString,

    /// See `kernel.select.userboot`.
    pub userboot: SmallString,

    /// See `kernel.serial`.
    pub serial: uart::all::Config,

    /// See `kernel.shell`.
    pub shell: bool,

    /// See `kernel.shell.script`.
    pub shell_script: SmallString,

    /// See `kernel.smp.ht`.
    pub smp_ht_enabled: bool,

    /// See `kernel.smp.maxcpus`.
    pub smp_max_cpus: AutoOr<u32>,

    /// See `kernel.stack.canary-percent-free`.
    pub stack_canary_percent_free: u64,

    /// See `kernel.test.ram.reserve`.
    pub test_ram_reserve: stdbind::Optional<RamReservation>,

    /// See `kernel.ubsan.action`.
    pub ubsan_action: CheckFailAction,

    /// See `kernel.userpager.overtime_printout_limit`.
    pub userpager_overtime_printout_limit: u32,

    /// See `kernel.userpager.overtime_timeout_seconds`.
    pub userpager_overtime_timeout_seconds: u64,

    /// See `kernel.userpager.overtime_wait_seconds`.
    pub userpager_overtime_wait_seconds: u64,

    /// See `kernel.vdso.always_use_next`.
    pub always_use_next_vdso: bool,

    /// See `ktrace.bufsize`.
    pub ktrace_bufsize: u32,

    /// See `ktrace.grpmask`.
    pub ktrace_grpmask: u32,

    /// See `test.option.auto-or-uint32`.
    pub test_auto_or_uint32: AutoOr<u32>,

    /// See `test.option.auto-or-uint64`.
    pub test_auto_or_uint64: AutoOr<u64>,

    /// See `test.option.bool`.
    pub test_bool: bool,

    /// See `test.option.enum`.
    pub test_enum: TestEnum,

    /// See `test.option.redacted_hex`.
    pub test_redacted_hex: RedactedHex,

    /// See `test.option.smallstring`.
    pub test_smallstring: SmallString,

    /// See `test.option.struct`.
    pub test_struct: TestStruct,

    /// See `test.option.uint32`.
    pub test_uint32: u32,

    /// See `test.option.uint64`.
    pub test_uint64: u64,

    /// See `vdso.clock_get_force_syscall`.
    pub vdso_clock_get_force_syscall: bool,

    /// See `vdso.ticks_get_force_syscall`.
    pub vdso_ticks_get_force_syscall: bool,

    /// See `kernel.arm64.alternate-vbar`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_alternate_vbar: Arm64AlternateVbar,

    /// See `kernel.arm64.atomics`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_atomics: Arm64Atomics,

    /// See `kernel.arm64.debug.dap-rom-soc`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_debug_dap_rom_soc: SmallString,

    /// See `kernel.arm64.disable_spec_mitigations`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_disable_spec_mitigations: bool,

    /// See `kernel.arm64.enable-asid`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_enable_asid: bool,

    /// See `kernel.arm64.event-stream.enable`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_event_stream_enabled: bool,

    /// See `kernel.arm64.event-stream.freq-hz`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_event_stream_freq_hz: u32,

    /// See `kernel.arm64.force-pct`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_force_pct: bool,

    /// See `kernel.arm64.phys.mmu`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_phys_mmu: bool,

    /// See `kernel.arm64.phys.psci-reset`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_phys_psci_reset: Arm64PhysPsciReset,

    /// See `kernel.arm64.smccc-qcom`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_smccc_qcom: bool,

    /// See `kernel.arm64.smmu-mode`.
    #[cfg(target_arch = "aarch64")]
    pub arm64_smmu_mode: SmallString,

    /// See `kernel.riscv64.enable-asid`.
    #[cfg(target_arch = "riscv64")]
    pub riscv64_enable_asid: bool,

    /// See `kernel.riscv64.phys.mmu`.
    #[cfg(target_arch = "riscv64")]
    pub riscv64_phys_mmu: bool,

    /// See `kernel.x86.disable_spec_mitigations`.
    #[cfg(target_arch = "x86_64")]
    pub x86_disable_spec_mitigations: bool,

    /// See `kernel.x86.enable_pcid`.
    #[cfg(target_arch = "x86_64")]
    pub x86_enable_pcid: bool,

    /// See `kernel.x86.hwp`.
    #[cfg(target_arch = "x86_64")]
    pub x86_hwp: bool,

    /// See `kernel.x86.hwp_policy`.
    #[cfg(target_arch = "x86_64")]
    pub x86_hwp_policy: IntelHwpPolicy,

    /// See `kernel.x86.md_clear_on_user_return`.
    #[cfg(target_arch = "x86_64")]
    pub x86_md_clear_on_user_return: bool,

    /// See `kernel.x86.spec_store_bypass_disable`.
    #[cfg(target_arch = "x86_64")]
    pub x86_spec_store_bypass_disable: bool,

    /// See `kernel.x86.turbo`.
    #[cfg(target_arch = "x86_64")]
    pub x86_turbo: bool,

    /// See `kernel.x86.wallclock`.
    #[cfg(target_arch = "x86_64")]
    pub x86_wallclock: X86WallclockType,
}

// SAFETY: These match the declarations in <lib/boot-options/boot-options.h>,
// where `BootOptions` has the layout of its C++ counterpart (asserted above).
unsafe extern "C" {
    /// Returns a pointer to the global `BootOptions` instance.
    ///
    /// # Safety
    ///
    /// This is always safe to call in the kernel proper. The returned pointer
    /// is non-null and aligned, and the instance it points to is valid and
    /// never modified for the lifetime of the kernel.
    #[cfg(feature = "kernel")]
    fn cpp_boot_options_get() -> *const BootOptions;

    /// Prints the current value and default of the option named by the `len`
    /// bytes at `ptr`, returning zero if there is such an option and a
    /// negative value otherwise.
    ///
    /// # Safety
    ///
    /// `opts` must point to a valid `BootOptions`, which is only read and not
    /// retained. `ptr` must be valid for reads of `len` bytes, and is ignored
    /// if `len` is zero; the bytes are not retained.
    fn cpp_boot_options_show_key(opts: *const BootOptions, ptr: *const c_char, len: usize)
    -> c_int;

    /// Prints all options and their current values.
    ///
    /// # Safety
    ///
    /// `opts` must point to a valid `BootOptions`, which is only read and not
    /// retained.
    fn cpp_boot_options_show_all(opts: *const BootOptions);
}

impl BootOptions {
    /// Returns a shared reference to the global `BootOptions` instance.
    #[cfg(feature = "kernel")]
    #[inline]
    pub fn get() -> &'static Self {
        // SAFETY: `cpp_boot_options_get()` has no preconditions in the kernel
        // proper, to which the "kernel" feature is limited. The pointer it
        // returns is that of the instance in the permanent hand-off data,
        // which is set before the kernel's first instruction: it is non-null
        // and aligned, and points to a fully initialized `BootOptions` (the
        // layout being that of C++, as asserted above, and each field holding
        // a valid value of its type) that is never modified thereafter, and
        // so may be shared for `'static`.
        unsafe { cpp_boot_options_get().as_ref_unchecked() }
    }

    /// Prints the current value and defaults for the boot option named `key`.
    pub fn show_key(&self, key: &str) -> i32 {
        // SAFETY: `self` is a valid `BootOptions` with the layout of its C++
        // counterpart (asserted above), which is only read and not retained.
        // `key` is valid for reads of its length and is not retained; when
        // empty, its (dangling) pointer is ignored.
        unsafe { cpp_boot_options_show_key(self, key.as_ptr().cast(), key.len()) }
    }

    /// Prints all boot options and their current values.
    pub fn show(&self) {
        // SAFETY: `self` is a valid `BootOptions` with the layout of its C++
        // counterpart (asserted above), which is only read and not retained.
        unsafe { cpp_boot_options_show_all(self) };
    }
}

/// See `kernel.page-scanner.enable-eviction`.
pub const PAGE_SCANNER_ENABLE_EVICTION_NAME: &str = "kernel.page-scanner.enable-eviction";

/// See `kernel.pmm-checker.fill-size`.
pub const PMM_CHECKER_FILL_SIZE_NAME: &str = "kernel.pmm-checker.fill-size";
