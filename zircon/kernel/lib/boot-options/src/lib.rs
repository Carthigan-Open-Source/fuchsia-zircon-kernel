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
use boot_options_macro::{boot_options, check_cpp_layout};

/// The kernel's boot options, as documented in `//docs/gen/boot-options.md`.
///
/// The fields are in one-to-one correspondence with those of the C++
/// `BootOptions`, which are defined by `include/lib/boot-options/options.inc`
/// and the architecture-specific `.inc` files beside it.
///
/// Each field is annotated with `#[option($name)]`, which gives the name of
/// the option as spelled on the kernel command line.
///
/// An option specific to an architecture must have its name and field of the
/// forms `*.$arch.*` and `$arch_*`, respectively. The options common to all
/// architectures are listed first, in alphabetical order by name; they are
/// followed by those specific to each architecture in turn, which are also in
/// alphabetical order by name. `#[boot_options]` enforces all of this.
///
/// The macro further generates the following:
///
/// ```ignore
/// impl BootOptions {
///   /// Associated option name constant, where `FOO_BAR` is the all-caps
///   /// version of the associated field name `foo_bar`.
///   pub const FOO_BAR_NAME: &'static str = "kernel.foo.bar";
///   ...
/// }
/// ```
#[boot_options]
#[check_cpp_layout]
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct BootOptions {
    #[option("aslr.disable")]
    pub aslr_disabled: bool,

    #[option("aslr.entropy_bits")]
    pub aslr_entropy_bits: u8,

    #[option("kernel.bufferchain.reserve-pages")]
    pub bufferchain_reserve_pages: u64,

    #[option("kernel.bypass-debuglog")]
    pub bypass_debuglog: bool,

    #[option("kernel.compression.at_memory_pressure")]
    pub compression_at_memory_pressure: bool,

    #[option("kernel.compression.lz4.acceleration")]
    pub compression_lz4_acceleration: u32,

    #[option("kernel.compression.random-debug-compress")]
    pub random_debug_compress: bool,

    #[option("kernel.compression.reclaim_anonymous")]
    pub compression_reclaim_anonymous: bool,

    #[option("kernel.compression.reclaim_zero_forks")]
    pub compression_reclaim_zero_forks: bool,

    #[option("kernel.compression.storage-strategy")]
    pub compression_storage_strategy: CompressionStorageStrategy,

    #[option("kernel.compression.strategy")]
    pub compression_strategy: CompressionStrategy,

    #[option("kernel.compression.threshold")]
    pub compression_threshold: u32,

    #[option("kernel.cprng-disable.hw-rng")]
    pub cprng_disable_hw_rng: bool,

    #[option("kernel.cprng-disable.jitterentropy")]
    pub cprng_disable_jitterentropy: bool,

    #[option("kernel.cprng-reseed-require.hw-rng")]
    pub cprng_reseed_require_hw_rng: bool,

    #[option("kernel.cprng-reseed-require.jitterentropy")]
    pub cprng_reseed_require_jitterentropy: bool,

    #[option("kernel.cprng-seed-require.cmdline")]
    pub cprng_seed_require_cmdline: bool,

    #[option("kernel.cprng-seed-require.hw-rng")]
    pub cprng_seed_require_hw_rng: bool,

    #[option("kernel.cprng-seed-require.jitterentropy")]
    pub cprng_seed_require_jitterentropy: bool,

    #[option("kernel.debug.boot-spin")]
    pub debug_boot_spin: bool,

    #[option("kernel.debug_uart_poll")]
    pub debug_uart_poll: bool,

    #[option("kernel.enable-debugging-syscalls")]
    pub enable_debugging_syscalls: bool,

    #[option("kernel.enable-serial-syscalls")]
    pub enable_serial_syscalls: SerialDebugSyscalls,

    #[option("kernel.entropy-mixin")]
    pub entropy_mixin: RedactedHex,

    #[option("kernel.entropy-test.len")]
    pub entropy_test_len: u64,

    #[option("kernel.entropy-test.src")]
    pub entropy_test_src: EntropyTestSource,

    #[option("kernel.force-watchdog-disabled")]
    pub force_watchdog_disabled: bool,

    #[option("kernel.halt-on-panic")]
    pub halt_on_panic: bool,

    #[option("kernel.heap.alloc-fill-threshold")]
    pub heap_alloc_fill_threshold: u64,

    #[option("kernel.heap.enable-virtual")]
    pub enable_virtual_heap: bool,

    #[option("kernel.heap.max-size-mb")]
    pub heap_max_size_mb: u64,

    #[option("kernel.jitterentropy.bc")]
    pub jitterentropy_bc: u32,

    #[option("kernel.jitterentropy.bs")]
    pub jitterentropy_bs: u32,

    #[option("kernel.jitterentropy.entropy_per_1000_bytes")]
    pub jitterentropy_entropy_per_1000_bytes: u32,

    #[option("kernel.jitterentropy.ll")]
    pub jitterentropy_ll: u32,

    #[option("kernel.jitterentropy.ml")]
    pub jitterentropy_ml: u32,

    #[option("kernel.jitterentropy.raw")]
    pub jitterentropy_raw: bool,

    #[option("kernel.lockup-detector.critical-section-fatal-threshold-ms")]
    pub lockup_detector_critical_section_fatal_threshold_ms: u64,

    #[option("kernel.lockup-detector.critical-section-threshold-ms")]
    pub lockup_detector_critical_section_threshold_ms: u64,

    #[option("kernel.lockup-detector.diagnostic-query-timeout-ms")]
    pub lockup_detector_diagnostic_query_timeout_ms: u64,

    #[option("kernel.lockup-detector.fair-starvation-exception")]
    pub lockup_detector_fair_starvation_exception: bool,

    #[option("kernel.lockup-detector.fair-starvation-relief-ms")]
    pub lockup_detector_fair_starvation_relief_ms: u64,

    #[option("kernel.lockup-detector.fair-starvation-relief-percent")]
    pub lockup_detector_fair_starvation_relief_percent: u32,

    #[option("kernel.lockup-detector.fair-starvation-relief-window-ms")]
    pub lockup_detector_fair_starvation_relief_window_ms: u64,

    #[option("kernel.lockup-detector.fair-starvation-threshold-ms")]
    pub lockup_detector_fair_starvation_threshold_ms: u64,

    #[option("kernel.lockup-detector.heartbeat-age-fatal-threshold-ms")]
    pub lockup_detector_age_fatal_threshold_ms: u64,

    #[option("kernel.lockup-detector.heartbeat-age-threshold-ms")]
    pub lockup_detector_heartbeat_age_threshold_ms: u64,

    #[option("kernel.lockup-detector.heartbeat-period-ms")]
    pub lockup_detector_heartbeat_period_ms: u64,

    #[option("kernel.memory-limit-dbg")]
    pub memory_limit_dbg: bool,

    #[option("kernel.memory-limit-mb")]
    pub memory_limit_mb: u64,

    #[option("kernel.oom.behavior")]
    pub oom_behavior: OomBehavior,

    #[option("kernel.oom.critical-mb")]
    pub oom_critical_threshold_mb: u64,

    #[option("kernel.oom.debounce-mb")]
    pub oom_debounce_mb: u64,

    #[option("kernel.oom.enable")]
    pub oom_enabled: bool,

    #[option("kernel.oom.evict-at-warning")]
    pub oom_evict_at_warning: bool,

    #[option("kernel.oom.evict-continuous")]
    pub oom_evict_continuous: bool,

    #[option("kernel.oom.evict-with-min-target")]
    pub oom_evict_with_min_target: bool,

    #[option("kernel.oom.eviction-delay-ms")]
    pub oom_eviction_delay_ms: u64,

    #[option("kernel.oom.eviction-delta-at-oom-mb")]
    pub oom_eviction_delta_at_oom_mb: u64,

    #[option("kernel.oom.experimental_expand_memory_stall")]
    pub experimental_expand_memory_stall: bool,

    #[option("kernel.oom.hysteresis-seconds")]
    pub oom_hysteresis_seconds: u64,

    #[option("kernel.oom.imminent-oom-delta-mb")]
    pub oom_imminent_oom_delta_mb: u64,

    #[option("kernel.oom.outofmemory-mb")]
    pub oom_out_of_memory_threshold_mb: u64,

    #[option("kernel.oom.reboot-timeout-ms")]
    pub oom_timeout_ms: u32,

    #[option("kernel.oom.trigger-on-alloc-failure")]
    pub oom_trigger_on_alloc_failure: bool,

    #[option("kernel.oom.warning-mb")]
    pub oom_warning_threshold_mb: u64,

    #[option("kernel.page-scanner.accessed-scan-interval-ms")]
    pub page_scanner_accessed_scan_interval_ms: u32,

    #[option("kernel.page-scanner.active-ratio-multiplier")]
    pub page_scanner_active_ratio_multiplier: u32,

    #[option("kernel.page-scanner.enable-eviction")]
    pub page_scanner_enable_eviction: bool,

    #[option("kernel.page-scanner.lru-action")]
    pub lru_action: ScannerLruAction,

    #[option("kernel.page-scanner.max-aging-interval-ms")]
    pub page_scanner_max_aging_interval_ms: u32,

    #[option("kernel.page-scanner.min-aging-interval-ms")]
    pub page_scanner_min_aging_interval_ms: u32,

    #[option("kernel.page-scanner.page-table-eviction-period-ms")]
    pub page_scanner_page_table_eviction_period_ms: u32,

    #[option("kernel.page-scanner.page-table-eviction-policy")]
    pub page_scanner_page_table_eviction_policy: PageTableEvictionPolicy,

    #[option("kernel.page-scanner.start-at-boot")]
    pub page_scanner_start_at_boot: bool,

    #[option("kernel.page-scanner.zero-page-scans-per-second")]
    pub page_scanner_zero_page_scans_per_second: u64,

    #[option("kernel.persistent-dlog.target-size")]
    pub persistent_dlog_target_size: u32,

    #[option("kernel.phys.backtrace-max")]
    pub phys_backtrace_max: u32,

    #[option("kernel.phys.print-stack-max")]
    pub phys_print_stack_max: u32,

    #[option("kernel.phys.verbose")]
    pub phys_verbose: bool,

    #[option("kernel.pmm-checker.action")]
    pub pmm_checker_action: CheckFailAction,

    #[option("kernel.pmm-checker.enable")]
    pub pmm_checker_enabled: CheckerEnable,

    #[option("kernel.pmm-checker.fill-size")]
    pub pmm_checker_fill_size: AutoOr<u64>,

    #[option("kernel.pmm.alloc-random-should-wait")]
    pub pmm_alloc_random_should_wait: bool,

    #[option("kernel.port.max-observers")]
    pub max_port_observers: u64,

    #[option("kernel.portobserver.reserve-pages")]
    pub port_observer_reserve_pages: u64,

    #[option("kernel.portpacket.reserve-pages")]
    pub port_packet_reserve_pages: u64,

    #[option("kernel.power.boot-boost")]
    pub power_boot_boost: bool,

    #[option("kernel.power.rppm")]
    pub power_rppm: bool,

    #[option("kernel.ppb.borrow-on-mru")]
    pub ppb_borrow_on_mru: bool,

    #[option("kernel.ppb.loan")]
    pub ppb_loan: bool,

    #[option("kernel.ppb.replace-on-unloan")]
    pub ppb_replace_on_unloan: bool,

    #[option("kernel.render-dlog-to-crashlog")]
    pub render_dlog_to_crashlog: bool,

    #[option("kernel.root-job.behavior")]
    pub root_job_behavior: RootJobBehavior,

    #[option("kernel.root-job.notice")]
    pub root_job_notice: SmallString,

    #[option("kernel.scheduler.deadline-wake-affinity")]
    pub scheduler_deadline_wake_affinity: bool,

    #[option("kernel.scheduler.enable-new-wakeup-accounting")]
    pub enable_new_wakeup_accounting: bool,

    #[option("kernel.scheduler.fair-demand-weighted-decay")]
    pub scheduler_fair_demand_weighted_decay: bool,

    #[option("kernel.scheduler.fair-placement-affinity")]
    pub scheduler_fair_placement_affinity: FairPlacementAffinity,

    #[option("kernel.scheduler.pi-target-eligibility")]
    pub scheduler_pi_target_eligibility: bool,

    #[option("kernel.scheduler.prefer-little-cpus")]
    pub scheduler_prefer_little_cpus: bool,

    #[option("kernel.scheduler.variable-demand-migration")]
    pub scheduler_variable_demand_migration: bool,

    #[option("kernel.scheduler.variable-demand-placement")]
    pub scheduler_variable_demand_placement: bool,

    #[option("kernel.scheduler.variable-demand-reservation")]
    pub scheduler_variable_demand_reservation: bool,

    #[option("kernel.select")]
    pub select: SmallString,

    #[option("kernel.select.userboot")]
    pub userboot: SmallString,

    #[option("kernel.serial")]
    pub serial: uart::all::Config,

    #[option("kernel.shell")]
    pub shell: bool,

    #[option("kernel.shell.script")]
    pub shell_script: SmallString,

    #[option("kernel.smp.ht")]
    pub smp_ht_enabled: bool,

    #[option("kernel.smp.maxcpus")]
    pub smp_max_cpus: AutoOr<u32>,

    #[option("kernel.stack.canary-percent-free")]
    pub stack_canary_percent_free: u64,

    #[option("kernel.test.ram.reserve")]
    pub test_ram_reserve: stdbind::Optional<RamReservation>,

    #[option("kernel.ubsan.action")]
    pub ubsan_action: CheckFailAction,

    #[option("kernel.userpager.overtime_printout_limit")]
    pub userpager_overtime_printout_limit: u32,

    #[option("kernel.userpager.overtime_timeout_seconds")]
    pub userpager_overtime_timeout_seconds: u64,

    #[option("kernel.userpager.overtime_wait_seconds")]
    pub userpager_overtime_wait_seconds: u64,

    #[option("kernel.vdso.always_use_next")]
    pub always_use_next_vdso: bool,

    #[option("ktrace.bufsize")]
    pub ktrace_bufsize: u32,

    #[option("ktrace.grpmask")]
    pub ktrace_grpmask: u32,

    #[option("test.option.auto-or-uint32")]
    pub test_auto_or_uint32: AutoOr<u32>,

    #[option("test.option.auto-or-uint64")]
    pub test_auto_or_uint64: AutoOr<u64>,

    #[option("test.option.bool")]
    pub test_bool: bool,

    #[option("test.option.enum")]
    pub test_enum: TestEnum,

    #[option("test.option.redacted_hex")]
    pub test_redacted_hex: RedactedHex,

    #[option("test.option.smallstring")]
    pub test_smallstring: SmallString,

    #[option("test.option.struct")]
    pub test_struct: TestStruct,

    #[option("test.option.uint32")]
    pub test_uint32: u32,

    #[option("test.option.uint64")]
    pub test_uint64: u64,

    #[option("vdso.clock_get_force_syscall")]
    pub vdso_clock_get_force_syscall: bool,

    #[option("vdso.ticks_get_force_syscall")]
    pub vdso_ticks_get_force_syscall: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.alternate-vbar")]
    pub arm64_alternate_vbar: Arm64AlternateVbar,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.atomics")]
    pub arm64_atomics: Arm64Atomics,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.debug.dap-rom-soc")]
    pub arm64_debug_dap_rom_soc: SmallString,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.disable_spec_mitigations")]
    pub arm64_disable_spec_mitigations: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.enable-asid")]
    pub arm64_enable_asid: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.event-stream.enable")]
    pub arm64_event_stream_enabled: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.event-stream.freq-hz")]
    pub arm64_event_stream_freq_hz: u32,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.force-pct")]
    pub arm64_force_pct: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.phys.mmu")]
    pub arm64_phys_mmu: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.phys.psci-reset")]
    pub arm64_phys_psci_reset: Arm64PhysPsciReset,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.smccc-qcom")]
    pub arm64_smccc_qcom: bool,

    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.smmu-mode")]
    pub arm64_smmu_mode: SmallString,

    #[cfg(target_arch = "riscv64")]
    #[option("kernel.riscv64.enable-asid")]
    pub riscv64_enable_asid: bool,

    #[cfg(target_arch = "riscv64")]
    #[option("kernel.riscv64.phys.mmu")]
    pub riscv64_phys_mmu: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.disable_spec_mitigations")]
    pub x86_disable_spec_mitigations: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.enable_pcid")]
    pub x86_enable_pcid: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.hwp")]
    pub x86_hwp: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.hwp_policy")]
    pub x86_hwp_policy: IntelHwpPolicy,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.md_clear_on_user_return")]
    pub x86_md_clear_on_user_return: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.spec_store_bypass_disable")]
    pub x86_spec_store_bypass_disable: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.turbo")]
    pub x86_turbo: bool,

    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.wallclock")]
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
