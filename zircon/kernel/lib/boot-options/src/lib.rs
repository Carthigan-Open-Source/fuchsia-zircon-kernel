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

#![cfg_attr(not(test), no_std)]

mod arm64;
mod types;
mod x86;

pub use arm64::*;
pub use types::*;
pub use x86::*;

use core::{fmt, mem};

use boot_options_bindings as bindings;
use boot_options_macro::{boot_options, check_cpp_layout};

/// The kernel's boot options. The doc comment of each field is the
/// documentation of its option, from which `//docs/gen/boot-options.md` is
/// generated.
///
/// The fields are in one-to-one correspondence with those of the C++
/// `BootOptions`, which are defined by `include/lib/boot-options/options.inc`
/// and the architecture-specific `.inc` files beside it.
///
/// Each field is annotated with `#[option($name (, default = $val)?)]`, which
/// gives the name of the option as spelled on the kernel command line and its
/// default value; if the default is omitted, it is the `OptionType::DEFAULT`
/// of the option's type, which every option type must implement.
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
///
///   /// Returns a BootOptions instance with each field set to its default
///   /// value.
///   pub const fn new() -> Self {...}
///
///   /// Calls `f` with the name, current value, and default value of each
///   /// option in order, the values being displayed as they would be spelled
///   /// on the kernel command line.
///   pub fn for_each_option(
///       &self,
///       f: &mut dyn FnMut(&'static str, &dyn fmt::Display, &dyn fmt::Display),
///   ) {...}
/// }
///
/// /// Serializes as the sequence of the options in order. An option is
/// /// included whether or not it applies to the current architecture and
/// /// serializes as a map of
/// ///
/// /// * "name";
/// /// * "arch" ("arm64", "riscv64", or "x86"), if it is specific to one;
/// /// * "syntax", the `OptionType::syntax()` of its type;
/// /// * "documentation", its doc comment;
/// /// * "default", its default value as given by `OptionType::format()`;
/// /// * "value", its current value in the same manner, if it applies to the
/// ///   current architecture.
/// #[cfg(feature = "serde")]
/// impl serde::Serialize for BootOptions { ... }
/// ```
#[boot_options]
#[check_cpp_layout]
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct BootOptions {
    /// If this option is set, the system will not use Address Space Layout
    /// Randomization.
    #[option("aslr.disable")]
    pub aslr_disabled: bool,

    /// For address spaces that use ASLR this controls the number of bits of entropy in
    /// the randomization. Higher entropy results in a sparser address space and uses
    /// more memory for page tables. Valid values range from 0-36.
    #[option("aslr.entropy_bits", default = 30)]
    pub aslr_entropy_bits: u8,

    /// Specifies the number of pages per CPU to reserve for buffer chain allocations
    /// (channel messages). Higher values reduce contention on the PMM when the
    /// system is under load at the cost of using more memory when the system is
    /// idle.
    ///
    /// TODO(https://fxbug.dev/42147481): Determine an upper bound for this value to prevent
    /// consuming too much memory.
    #[option("kernel.bufferchain.reserve-pages", default = 32)]
    pub bufferchain_reserve_pages: u64,

    /// When enabled, forces output to the console instead of buffering it. The reason
    /// we have both a compile switch and a cmdline parameter is to facilitate prints
    /// in the kernel before cmdline is parsed to be forced to go to the console.
    /// The compile switch setting overrides the cmdline parameter (if both are present).
    /// Note that both the compile switch and the cmdline parameter have the side effect
    /// of disabling irq driven uart Tx.
    #[option("kernel.bypass-debuglog")]
    pub bypass_debuglog: bool,

    /// This option controls whether page compression should be performed in response to memory
    /// pressure.
    ///
    /// For this option to have any effect kernel.page-scanner.enable-eviction needs to be enabled
    /// and both kernel.compression.strategy and kernel.compression.storage-strategy need to be set.
    #[option("kernel.compression.at_memory_pressure")]
    pub compression_at_memory_pressure: bool,

    /// This option controls the acceleration factor provided to the LZ4 compression implementation.
    /// Refer to the current LZ4 implementation for how this value will be interpreted.
    #[option("kernel.compression.lz4.acceleration", default = 11)]
    pub compression_lz4_acceleration: u32,

    /// Enables a testing option that causes the VM to random immediately compress pages, regardless
    /// of their age. This is intended to facilitate testing of the compression paths without
    /// needing to wait for pages to age and put the system into a low memory state. It is an error
    /// to enable this option if the kernel is not built with debugging assertions enabled, or if a
    /// compression and storage strategy are not set.
    #[option("kernel.compression.random-debug-compress")]
    pub random_debug_compress: bool,

    /// This option controls whether anonymous pages are placed in the reclaimable page queues and
    /// have associated age information. Enabling this adds a small overhead to anonymous pages for
    /// age tracking, but is required for options like "kernel.compression.at_memory_pressure" to
    /// have any effect.
    #[option("kernel.compression.reclaim_anonymous")]
    pub compression_reclaim_anonymous: bool,

    /// This option is similar to "kernel.compression.reclaim_anonymous" but applies to the zero
    /// forks of anonymous pages. Enabling this makes the
    /// "kernel.page-scanner.zero-page-scans-per-second" option have no effect, and it is an error
    /// to enable this without enabling "kernel.compression.reclaim_anonymous".
    #[option("kernel.compression.reclaim_zero_forks")]
    pub compression_reclaim_zero_forks: bool,

    /// Supported compression storage strategies are:
    /// - `none`
    /// - `slot`
    ///
    /// This option selects the desired storage strategy to be used for storing data that has been
    /// compressed. If `none` is set then `kernel.compression.strategy` must also be `none`.
    #[option("kernel.compression.storage-strategy")]
    pub compression_storage_strategy: CompressionStorageStrategy,

    /// Supported compression strategies are:
    /// - `none`
    /// - `lz4`
    ///
    /// This option selects the desired compression strategy to be used when a page needs to be
    /// compressed. If `none` is set then `kernel.compression.storage-strategy` must also be `none`.
    /// Selecting `none` effectively disables compression.
    #[option("kernel.compression.strategy")]
    pub compression_strategy: CompressionStrategy,

    /// This option controls the compression threshold that must be achieved for a compressed page
    /// to be stored. Pages that do not achieve this threshold will continue to be stored
    /// uncompressed instead.
    ///
    /// The option is a percentage, with a value of 100 meaning a page just needs to compress to at
    /// least its original size, and a value of 0 meaning that page would need to compress to a zero
    /// size.
    ///
    /// Valid values are between 1 and 100, inclusive.
    #[option("kernel.compression.threshold", default = 80)]
    pub compression_threshold: u32,

    /// Determines whether HW RNG will be used as an entropy source (used for testing)
    #[option("kernel.cprng-disable.hw-rng")]
    pub cprng_disable_hw_rng: bool,

    /// Determines whether jitterentropy will be used as an entropy source (used for testing)
    #[option("kernel.cprng-disable.jitterentropy")]
    pub cprng_disable_jitterentropy: bool,

    /// When enabled and if HW RNG fails at reseeding, CPRNG panics.
    #[option("kernel.cprng-reseed-require.hw-rng")]
    pub cprng_reseed_require_hw_rng: bool,

    /// When enabled and if jitterentropy fails at reseeding, CPRNG panics.
    #[option("kernel.cprng-reseed-require.jitterentropy")]
    pub cprng_reseed_require_jitterentropy: bool,

    /// When enabled and if you do not provide entropy input from the kernel command
    /// line, CPRNG panics.
    #[option("kernel.cprng-seed-require.cmdline")]
    pub cprng_seed_require_cmdline: bool,

    /// When enabled and if HW RNG fails at initial seeding, CPRNG panics.
    #[option("kernel.cprng-seed-require.hw-rng")]
    pub cprng_seed_require_hw_rng: bool,

    /// When enabled and if jitterentropy fails initial seeding, CPRNG panics.
    #[option("kernel.cprng-seed-require.jitterentropy")]
    pub cprng_seed_require_jitterentropy: bool,

    /// _**NOTE:** This is only meant for kernel debugging and is not available in
    /// production kernel builds.  In a kernel compiled without assertions and other
    /// debugging features, the option will have no effect._
    ///
    /// When set, some of the first code in the kernel proper (after physboot hands off)
    /// will be to spin as long as a certain global variable is zero.  The variable must
    /// be set from the debugger attached to the kernel (e.g. via QEMU's -s) for boot to
    /// continue.  This makes it easy to let the virtual boot CPU run through the boot
    /// loader and early boot code with the debugger attached and then interrupt the
    /// spin interactively in the debugger to set breakpoints or step through boot code.
    #[option("kernel.debug.boot-spin")]
    pub debug_boot_spin: bool,

    /// If true, will periodically poll UART and forwards its contents into the console.
    #[option("kernel.debug_uart_poll")]
    pub debug_uart_poll: bool,

    /// When disabled, certain debugging-related syscalls will fail with
    /// `ZX_ERR_NOT_SUPPORTED`. These are:
    ///
    /// * `zx_debug_send_command()`
    /// * `zx_object_get_property()` with `ZX_PROP_PROCESS_HW_TRACE_CONTEXT_ID`
    /// * `zx_process_write_memory()`
    /// * `zx_sampler_create()`
    /// * `zx_sampler_read()`
    /// * `zx_sampler_start()`
    /// * `zx_sampler_stop()`
    /// * `zx_thread_write_state()` (When using the `ZX_THREAD_STATE_DEBUG_REGS` kind.)
    /// * `zx_vmo_op_range()` with `ZX_VMO_OP_CACHE_INVALIDATE`
    #[option("kernel.enable-debugging-syscalls")]
    pub enable_debugging_syscalls: bool,

    /// When `false`, both `zx_debug_read()` and `zx_debug_write()` will fail with
    /// `ZX_ERR_NOT_SUPPORTED`.
    ///
    /// When `output-only`, `zx_debug_read()` will fail with `ZX_ERR_NOT_SUPPORTED`, but
    /// `zx_debug_write()` will work normally.
    ///
    /// When `true`, both will work normally.
    #[option("kernel.enable-serial-syscalls")]
    pub enable_serial_syscalls: SerialDebugSyscalls,

    /// Provides entropy to be mixed into the kernel's CPRNG.  The value must be a
    /// string of lowercase hexadecimal digits.
    ///
    /// The original value will be scrubbed from memory as soon as possible and will be
    /// redacted from all diagnostic output.
    #[option("kernel.entropy-mixin")]
    pub entropy_mixin: RedactedHex,

    /// When running an entropy collector quality test, collect the provided number of
    /// bytes.
    ///
    /// The maximum value can be increased by defining `ENTROPY_COLLECTOR_TEST_MAXLEN` as such
    /// value.
    #[option("kernel.entropy-test.len", default = MAX_ENTROPY_LENGTH)]
    pub entropy_test_len: u64,

    /// When running an entropy collector quality test, use the provided entropy source.
    /// This option is ignored unless the kernel was built with `ENABLE_ENTROPY_COLLECTOR_TEST=1`.
    #[option("kernel.entropy-test.src")]
    pub entropy_test_src: EntropyTestSource,

    /// When set, the system will attempt to disable any hardware watchdog timer armed
    /// and passed by the bootloader as soon as it possibly can in the boot sequence,
    /// presuming that the bootloader provides enough information to know how to disable
    /// the WDT at all.
    #[option("kernel.force-watchdog-disabled")]
    pub force_watchdog_disabled: bool,

    /// If this option is set, the system will halt on a kernel panic instead
    /// of rebooting. To enable halt-on-panic, pass the kernel command line
    /// argument `kernel.halt-on-panic=true`.
    ///
    /// This option is ignored (i.e. the system will reboot) if the kernel panics while
    /// usermode has suspended the kernel's access to the debug serial port (see
    /// `zx_debug_suspend`), since the panic shell would be unreachable.
    ///
    /// Since the kernel can't reliably draw to a framebuffer when the GPU is enabled,
    /// the system will reboot by default if the kernel crashes or panics.
    ///
    /// If the kernel crashes and the system reboots, the log from the kernel panic will
    /// appear at `/boot/log/last-panic.txt`, suitable for viewing, downloading, etc.
    ///
    /// > Please attach your `last-panic.txt` and `vmzircon` files to any kernel
    /// > panic bugs you file.
    ///
    /// If there's a `last-panic.txt`, that indicates that this is the first successful
    /// boot since a kernel panic occurred.
    ///
    /// It is not "sticky" -- if you reboot cleanly, it will be gone, and if you crash
    /// again it will be replaced.
    #[option("kernel.halt-on-panic")]
    pub halt_on_panic: bool,

    /// When set, the kernel heap will zero-fill allocations below this size (in bytes).
    #[option("kernel.heap.alloc-fill-threshold")]
    pub heap_alloc_fill_threshold: u64,

    /// If set to true, enables the use of a virtually managed kernel heap instead of one managed
    /// directly out of the physmap. The virtual heap may have some performance and memory usage
    /// overheads, but will not exhaust due to fragmentation.
    #[option("kernel.heap.enable-virtual")]
    pub enable_virtual_heap: bool,

    /// This option configures the maximum size of the heap. Only has effect if kernel
    /// has been compiled to use a virtual heap.
    #[option("kernel.heap.max-size-mb", default = 2048)]
    pub heap_max_size_mb: u64,

    /// Sets the "memory block count" parameter for jitterentropy. When jitterentropy
    /// is performing memory operations (to increase variation in CPU timing), this
    /// controls how many blocks (of size `kernel.jitterentropy.bs`) are accessed.
    ///
    /// These defaults should generally not be used, and need to be tuned specifically
    /// for each CPU as per go/fuchsia-per-device:jitter.
    #[option("kernel.jitterentropy.bc", default = 512)]
    pub jitterentropy_bc: u32,

    /// Sets the "memory block size" parameter for jitterentropy. When jitterentropy is
    /// performing memory operations (to increase variation in CPU timing), the memory
    /// will be accessed in blocks of this size.
    ///
    /// These defaults should generally not be used, and need to be tuned specifically
    /// for each CPU as per go/fuchsia-per-device:jitter.
    #[option("kernel.jitterentropy.bs", default = 64)]
    pub jitterentropy_bs: u32,

    /// Sets the "entropy per 1000 bytes" parameter for jitterentropy. This is an
    /// estimate of how many bits of entropy are collected for every 1000 bytes of
    /// output from the collector.
    ///
    /// With default parameters (bs=64, bc=512, ml=32, ll=1, raw=true), each byte
    /// of data contributes approximately 0.5 bit of entropy on astro. A safety
    /// factor of 0.1 gives us 0.5 * 0.1 * 1000 = 50 bits of entropy for 1000
    /// bytes of data.
    ///
    /// These defaults should generally not be used, and need to be tuned specifically
    /// for each CPU as per go/fuchsia-per-device:jitter.
    #[option("kernel.jitterentropy.entropy_per_1000_bytes", default = 50)]
    pub jitterentropy_entropy_per_1000_bytes: u32,

    /// Sets the "LFSR loops" parameter for jitterentropy. When
    /// jitterentropy is performing CPU-intensive LFSR operations (to increase variation
    /// in CPU timing), this controls how many times the LFSR routine is repeated.  This
    /// parameter is only used when `kernel.jitterentropy.raw` is true. If the value of
    /// this parameter is `0` or if `kernel.jitterentropy.raw` is `false`, then
    /// jitterentropy chooses the number of loops is a random-ish way.
    ///
    /// These defaults should generally not be used, and need to be tuned specifically
    /// for each CPU as per go/fuchsia-per-device:jitter.
    #[option("kernel.jitterentropy.ll", default = 1)]
    pub jitterentropy_ll: u32,

    /// Sets the "memory loops" parameter for jitterentropy. When jitterentropy is
    /// performing memory operations (to increase variation in CPU timing), this
    /// controls how many times the memory access routine is repeated. This parameter
    /// is only used when `kernel.jitterentropy.raw` is true. If the value of this
    /// parameter is `0` or if `kernel.jitterentropy.raw` is `false`, then
    /// jitterentropy chooses the number of loops is a random-ish way.
    ///
    /// These defaults should generally not be used, and need to be tuned specifically
    /// for each CPU as per go/fuchsia-per-device:jitter.
    #[option("kernel.jitterentropy.ml", default = 32)]
    pub jitterentropy_ml: u32,

    /// When true, the jitterentropy entropy collector will return raw,
    /// unprocessed samples. When false, the raw samples will be processed by
    /// jitterentropy, producing output data that looks closer to uniformly random. Note
    /// that even when set to false, the CPRNG will re-process the samples, so the
    /// processing inside of jitterentropy is somewhat redundant.
    #[option("kernel.jitterentropy.raw", default = true)]
    pub jitterentropy_raw: bool,

    /// When a CPU remains in a designated critical section for longer than this
    /// threshold, a crashlog will be generated and the system will reboot, indicating a
    /// reboot reason of `SOFTWARE_WATCHDOG` as it does.
    ///
    /// See also `k lockup status` and
    /// [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, critical section crashlog generation and reboot is disabled.
    ///
    /// When kernel.lockup-detector.heartbeat-period-ms is 0, critical section lockup
    /// detection is disabled.
    #[option("kernel.lockup-detector.critical-section-fatal-threshold-ms", default = 10000)]
    pub lockup_detector_critical_section_fatal_threshold_ms: u64,

    /// When a CPU remains in a designated critical section for longer than
    /// this threshold, a KERNEL OOPS will be emitted.
    ///
    /// See also `k lockup status` and
    /// [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, critical section lockup detection is disabled.
    ///
    /// When kernel.lockup-detector.heartbeat-period-ms is 0, critical section lockup
    /// detection is disabled.
    #[option("kernel.lockup-detector.critical-section-threshold-ms", default = 3000)]
    pub lockup_detector_critical_section_threshold_ms: u64,

    /// The maximum amount of time to spend trying to get diagnostic data from an
    /// unresponsive CPU before giving up.
    ///
    /// When 0, querying for diagnostic data is disabled.
    #[option("kernel.lockup-detector.diagnostic-query-timeout-ms", default = 100)]
    pub lockup_detector_diagnostic_query_timeout_ms: u64,

    /// When enabled, a fair starvation report (see
    /// `kernel.lockup-detector.fair-starvation-threshold-ms`) also raises a policy
    /// exception on the deadline thread that the report names, if it is a user thread
    /// and is the thread running when the report is made, so that the system's
    /// exception handling records where the thread was executing.  A report that names
    /// no thread raises no exception.  crashsvc prints the thread and resumes it.  If
    /// nothing handles the exception, the thread's process is terminated.
    #[option("kernel.lockup-detector.fair-starvation-exception")]
    pub lockup_detector_fair_starvation_exception: bool,

    /// After a fair starvation report (see
    /// `kernel.lockup-detector.fair-starvation-threshold-ms`), the reporting CPU
    /// guarantees fair threads a share of its time for this long (see
    /// `kernel.lockup-detector.fair-starvation-relief-percent`), ahead of deadline
    /// threads.  Deadline threads on that CPU can miss deadlines during this time.
    /// Nothing is reported during this time.  When the time is up, the guarantee ends
    /// and detection starts over.
    ///
    /// Relief only ever follows a report: fair threads are not protected before the
    /// threshold is reached, so that the starvation remains visible.
    ///
    /// When 0, starvation is reported but not relieved.
    #[option("kernel.lockup-detector.fair-starvation-relief-ms")]
    pub lockup_detector_fair_starvation_relief_ms: u64,

    /// The share of a CPU's time that fair threads are guaranteed during fair
    /// starvation relief (see `kernel.lockup-detector.fair-starvation-relief-ms`),
    /// measured over windows of
    /// `kernel.lockup-detector.fair-starvation-relief-window-ms`.  Values are clamped
    /// to the range 1 to 50.
    #[option("kernel.lockup-detector.fair-starvation-relief-percent", default = 5)]
    pub lockup_detector_fair_starvation_relief_percent: u32,

    /// The window over which fair threads get their share during fair starvation
    /// relief (see `kernel.lockup-detector.fair-starvation-relief-percent`).  In each
    /// window fair threads run ahead of deadline threads until they have had their
    /// share, so deadline threads on that CPU can be delayed by the share of one
    /// window at a time: 1 ms with the defaults.  The delay can be up to twice that
    /// across a window boundary, when fair threads take their share at the end of one
    /// window and at the start of the next.  A running deadline thread is preempted at
    /// the end of each window, so that fair threads get their share however long
    /// deadline threads run.  A shorter window spreads the same share into shorter
    /// delays, at the cost of more context switches.  Values are clamped to the range
    /// 1 to 1000.
    #[option("kernel.lockup-detector.fair-starvation-relief-window-ms", default = 20)]
    pub lockup_detector_fair_starvation_relief_window_ms: u64,

    /// When a CPU has run only deadline threads for longer than this threshold while
    /// fair threads were queued on it, the lockup detector reports a fair starvation
    /// episode: it names the deadline thread that ran for more than half of the
    /// episode, if there is one, and prints the running thread and the queued fair
    /// threads with their ids and affinity masks.  This identifies a deadline thread
    /// that keeps a CPU to itself, for example by polling in a loop for something only
    /// a fair thread on that CPU can provide, and deadline load that exceeds what the
    /// CPU can currently supply, in which case no one thread is named.
    ///
    /// The scheduler tracks the starvation precisely, but the report is made from the
    /// CPU's heartbeat: fair threads are starved for the threshold rounded up to the
    /// next heartbeat, which is up to kernel.lockup-detector.heartbeat-period-ms more
    /// than the threshold.  A threshold shorter than the heartbeat period is raised to
    /// it, with a warning at boot.  An episode that continues is reported again every
    /// 10 thresholds.
    ///
    /// See also `kernel.lockup-detector.fair-starvation-exception`,
    /// `kernel.lockup-detector.fair-starvation-relief-ms` and
    /// [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, fair starvation detection is disabled.
    ///
    /// When kernel.lockup-detector.heartbeat-period-ms is 0, fair starvation detection
    /// is disabled.
    #[option("kernel.lockup-detector.fair-starvation-threshold-ms")]
    pub lockup_detector_fair_starvation_threshold_ms: u64,

    /// The maximum age of a CPU's last heartbeat before it is considered to be locked
    /// up, triggering generation of a crashlog indicating a reboot reason of
    /// `SOFTWARE_WATCHDOG` followed by a reboot.
    ///
    /// See also [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, heartbeat crashlog generation and reboot is disabled.
    #[option("kernel.lockup-detector.heartbeat-age-fatal-threshold-ms", default = 10000)]
    pub lockup_detector_age_fatal_threshold_ms: u64,

    /// The maximum age of a secondary CPU's last heartbeat before it is considered to
    /// be locked up.  This value should be larger than the heartbeat period, but small
    /// enough so as to not miss short-lived lockup events.  3000 is a reasonable value.
    ///
    /// See also [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, heartbeat detection is disabled.
    #[option("kernel.lockup-detector.heartbeat-age-threshold-ms", default = 3000)]
    pub lockup_detector_heartbeat_age_threshold_ms: u64,

    /// How frequently a secondary CPU should emit a heartbeat via kernel timer.  This
    /// value should be large enough to not impact system performance, but should be
    /// smaller than the heartbeat age threshold.  1000 is a reasonable value.
    ///
    /// See also [lockup detector](/zircon/kernel/lib/lockup_detector/README.md).
    ///
    /// When 0, heartbeat detection is disabled.
    #[option("kernel.lockup-detector.heartbeat-period-ms", default = 1000)]
    pub lockup_detector_heartbeat_period_ms: u64,

    /// The maximum amount of time to wait to acquire a suspect CPU's scheduler queue
    /// lock when dumping lockup diagnostics before skipping the scheduler dump.
    ///
    /// Kept separate from `kernel.lockup-detector.diagnostic-query-timeout-ms`, which
    /// governs fatal cross-CPU context queries (and may be raised far higher to avoid
    /// query timeouts).
    ///
    /// When 0, only a single non-blocking acquisition attempt is made.
    #[option("kernel.lockup-detector.scheduler-dump-timeout-ms", default = 10)]
    pub lockup_detector_scheduler_dump_timeout_ms: u64,

    /// This option enables verbose logging from the memory limit library.
    #[option("kernel.memory-limit-dbg", default = true)]
    pub memory_limit_dbg: bool,

    /// This option sets an upper-bound in megabytes for the system memory.
    /// If set to zero, then no upper-bound is set.
    ///
    /// For example, choosing a low enough value would allow a user simulating a system with
    /// less physical memory than it actually has.
    #[option("kernel.memory-limit-mb")]
    pub memory_limit_mb: u64,

    /// This option can be used to configure the behavior of the kernel when
    /// encountering an out-of-memory (OOM) situation. Valid values are `jobkill`, and
    /// `reboot`.
    ///
    /// If set to `jobkill`, when encountering OOM, the kernel attempts to kill jobs that
    /// have the `ZX_PROP_JOB_KILL_ON_OOM` bit set to recover memory.
    ///
    /// If set to `reboot`, when encountering OOM, the kernel signals an out-of-memory event (see
    /// `zx_system_get_event()`), waits some period, and then reboots the system. The length of the
    /// wait period is set by the `kernel.oom.reboot-timeout-ms` boot option, and the expectation is
    /// that during this wait period, userspace will trigger a shutdown upon receiving the OOM
    /// signal.
    #[option("kernel.oom.behavior")]
    pub oom_behavior: OomBehavior,

    /// This option specifies the free memory threshold at which the kernel will signal a Critical
    /// memory pressure event, signaling that processes should free up memory.
    // LINT.IfChange
    #[option("kernel.oom.critical-mb", default = 150)]
    // LINT.ThenChange(//src/starnix/kernel/meta/starnix_kernel.cml)
    pub oom_critical_threshold_mb: u64,

    /// This option specifies the memory debounce value used when computing the memory
    /// pressure state based on the free memory thresholds
    /// (`kernel.oom.outofmemory-mb`, `kernel.oom.critical-mb` and
    /// `kernel.oom.warning-mb`). Transitions between memory availability states are
    /// debounced by not leaving a state until the amount of free memory is at least
    /// `kernel.oom.debounce-mb` outside of that state.
    ///
    /// For example, consider the case where `kernel.oom.critical-mb` is set to 100 MB
    /// and `kernel.oom.debounce-mb` set to 5 MB. If we currently have 90 MB of free
    /// memory on the system, i.e. we're in the Critical state, free memory will have to
    /// increase to at least 105 MB (100 MB + 5 MB) for the state to change from
    /// Critical to Warning.
    #[option("kernel.oom.debounce-mb", default = 1)]
    pub oom_debounce_mb: u64,

    /// This option turns on out-of-memory (OOM) monitoring in the kernel, which takes action per
    /// `kernel.oom.behavior` when the PMM has less than `kernel.oom.outofmemory-mb` free memory,
    /// and no memory can be reclaimed.
    ///
    /// An OOM can be manually triggered by the command `k mem oom`, which will cause
    /// free memory to fall below the `kernel.oom.outofmemory-mb` threshold. An
    /// allocation rate can be provided with `k mem oom <rate>`, where `<rate>` is in MB.
    /// This will cause the specified amount of memory to be allocated every second,
    /// which can be useful for observing memory pressure state transitions.
    ///
    /// Refer to `kernel.oom.outofmemory-mb`, `kernel.oom.critical-mb`,
    /// `kernel.oom.warning-mb`, and `zx_system_get_event()` for further details on
    /// memory pressure state transitions.
    ///
    /// The current memory availability state can be queried with the command
    /// `k mem dump`.
    #[option("kernel.oom.enable", default = true)]
    pub oom_enabled: bool,

    /// If set to `true`, this option triggers kernel eviction of reclaimable memory at the Warning
    /// memory pressure state. If set to `false`, eviction is instead triggered at the Critical
    /// memory pressure state.
    #[option("kernel.oom.evict-at-warning")]
    pub oom_evict_at_warning: bool,

    /// This option configures kernel eviction to run continually in the background to try and
    /// keep the system out of memory pressure, as opposed to triggering one-shot eviction only at
    /// memory pressure state transitions.
    #[option("kernel.oom.evict-continuous")]
    pub oom_evict_continuous: bool,

    /// This option specifies whether the kernel should also evict a minimum amount of memory along
    /// with trying to meet the target free memory goal. If userspace also frees memory in response
    /// to memory pressure, this ensures some fairness by having kernel eviction share the load.
    #[option("kernel.oom.evict-with-min-target", default = true)]
    pub oom_evict_with_min_target: bool,

    /// This option specifies the duration (in milliseconds) by which the kernel delays eviction
    /// when eviction is required by a change in memory pressure state. This delay allows userspace
    /// components responding to memory pressure to reclaim memory first, avoiding thrash due to
    /// interference with kernel eviction.
    #[option("kernel.oom.eviction-delay-ms", default = 5000)]
    pub oom_eviction_delay_ms: u64,

    /// This option specifies the granularity (in MB) at which the kernel will try to synchronously
    /// evict memory to avoid entering the out-of-memory state. Note that this value is independent
    /// of the kernel.oom.evict-with-min-target, and they do not influence each other.
    #[option("kernel.oom.eviction-delta-at-oom-mb", default = 10)]
    pub oom_eviction_delta_at_oom_mb: u64,

    /// When true, expands memory stall measurements to include decompression time and
    /// time spent waiting for user pagers. This brings Zircon's stall metrics closer to
    /// Linux's PSI (Pressure Stall Information) semantics.
    #[option("kernel.oom.experimental_expand_memory_stall")]
    pub experimental_expand_memory_stall: bool,

    /// This option specifies the hysteresis interval (in seconds) between memory
    /// pressure state transitions. Note that hysteresis is only applicable for
    /// transitions from a state with less free memory to a state with more free memory;
    /// transitions in the opposite direction are not delayed.
    #[option("kernel.oom.hysteresis-seconds", default = 10)]
    pub oom_hysteresis_seconds: u64,

    /// This option specifies the delta (in MB) above the out-of-memory threshold at which an
    /// imminent-out-of-memory event will be signaled. This signal is intended to be used for
    /// capturing diagnostic memory information close to the OOM, since capturing state exactly
    /// at the OOM might not be possible.
    ///
    /// For example, if `kernel.oom.outofmemory-mb` is set to 50 and
    /// `kernel.oom.imminent-oom-delta-mb` is set to 20, an imminent-out-of-memory event will be
    /// signaled at 70MB (i.e. 50MB + 20MB) free memory, while out-of-memory will be signaled at
    /// 50MB free memory.
    ///
    /// Setting this value to 0 will disable the imminent-out-of-memory event.
    #[option("kernel.oom.imminent-oom-delta-mb", default = 10)]
    pub oom_imminent_oom_delta_mb: u64,

    /// This option specifies the free memory threshold at which the kernel will signal an
    /// out-of-memory event and take action as specified by `kernel.oom.behavior`, if there is no
    /// reclaimable memory that can be freed up.
    // LINT.IfChange
    #[option("kernel.oom.outofmemory-mb", default = 50)]
    // LINT.ThenChange(//src/starnix/kernel/meta/starnix_kernel.cml)
    pub oom_out_of_memory_threshold_mb: u64,

    /// This option sets the amount of time the kernel will wait before rebooting the
    /// system after it has signaled an out-of-memory (OOM) event. This option is
    /// only relevant when `kernel.oom.behavior` is set to `reboot`.
    #[option("kernel.oom.reboot-timeout-ms", default = 50000)]
    pub oom_timeout_ms: u32,

    /// This option controls whether potentially user-visible PMM allocation failures due to running
    /// out of memory trigger an OOM response.
    #[option("kernel.oom.trigger-on-alloc-failure", default = true)]
    pub oom_trigger_on_alloc_failure: bool,

    /// This option specifies the free memory threshold at which the kernel will signal a Warning
    /// memory pressure event, signaling that processes should slow down memory allocations.
    // LINT.IfChange
    #[option("kernel.oom.warning-mb", default = 300)]
    // LINT.ThenChange(//src/starnix/kernel/meta/starnix_kernel.cml)
    pub oom_warning_threshold_mb: u64,

    /// Sets the time, in milliseconds, between harvesting page access information. Lower values
    /// provide greater age fidelity and will improve accuracy of page reclamation choices at the
    /// expense of increased CPU time spent harvesting.
    ///
    /// There is no benefit to setting this to be lower than the
    /// `kernel.page-scanner.min-aging-interval-ms`.
    #[option("kernel.page-scanner.accessed-scan-interval-ms", default = 3000)]
    pub page_scanner_accessed_scan_interval_ms: u32,

    /// Controls the allowable ratio of active pages, compared to inactive pages, before aging is
    /// triggered. The ratio is represented as a multiplier to simplify the kernel algorithm which
    /// is `should_age = active_page_count * active_ratio_multiplier > inactive_page_count`. Higher
    /// multipliers will result in more frequent aging events and hence less pages being in the
    /// active set. A multiplier of 0 will disable aging based on the active page ratio.
    ///
    /// The active ratio only triggers aging in the period between the
    /// `kernel.page-scanner.min-aging-interval-ms` and the
    /// `kernel.page-scanner.max-aging-interval-ms`, and as such has no effect if the intervals are
    /// equal.
    #[option("kernel.page-scanner.active-ratio-multiplier", default = 2)]
    pub page_scanner_active_ratio_multiplier: u32,

    /// When set, allows the kernel to free up reclaimable memory, by evicting file pages and
    /// unlocked discardable VMOs, or by performing page compressions. Reclamation can reduce memory
    /// usage and prevent out of memory scenarios, but removes some timing predictability from
    /// system behavior.
    #[option("kernel.page-scanner.enable-eviction", default = true)]
    pub page_scanner_enable_eviction: bool,

    /// Sets any reclamation action to take on old pages in the LRU queue. These actions occur
    /// regardless of memory pressure. If the `none` action is specified then pages will not be
    /// reclaimed just because they are old.
    ///
    /// Supported actions are:
    /// - `none`
    /// - `evict_only`
    /// - `compress_only`
    /// - `evict_and_compress`
    #[option("kernel.page-scanner.lru-action")]
    pub lru_action: ScannerLruAction,

    /// Sets the maximum time, in milliseconds, between successive aging events. This time is the
    /// potential worst case coarseness of page age information, and higher values can result in not
    /// having sufficient age information to perform reclamation if system behavior rapidly changes.
    /// Lower values will cause pages to lose fidelity information by accumulating in the oldest
    /// bucket increasing the chance that when reclamation happens a sub-optimal page is chosen.
    ///
    /// This value should be greater than or equal to `kernel.page-scanner.min-aging-interval-ms`.
    #[option("kernel.page-scanner.max-aging-interval-ms", default = 15000)]
    pub page_scanner_max_aging_interval_ms: u32,

    /// Sets the minimum time, in milliseconds, between successive aging events. Higher values here
    /// will provide a more stable active set with less chance of thrashing like behavior and less
    /// time spent harvesting page access information. Lower values will allow for smaller active
    /// sets, increasing opportunities for reclamation.
    ///
    /// This value should be less than or equal to `kernel.page-scanner.max-aging-interval-ms`.
    #[option("kernel.page-scanner.min-aging-interval-ms", default = 2000)]
    pub page_scanner_min_aging_interval_ms: u32,

    /// Sets the rate, in milliseconds, that page tables will be scanned. Any page tables not used
    /// between two successive scans are candidates for eviction.
    ///
    /// This option only has an effect if `kernel.page-scanner.page-table-eviction-policy=always`.
    #[option("kernel.page-scanner.page-table-eviction-period-ms", default = 10000)]
    pub page_scanner_page_table_eviction_period_ms: u32,

    /// Sets the reclamation policy for user page tables that are not accessed.
    ///
    /// When `on_request`, only performs eviction on request, such as in response to a
    /// low memory scenario.
    ///
    /// When `never`, page tables are never evicted.
    ///
    /// When `always`, Unused page tables are evicted periodically. The period can be controlled by
    /// `kernel.page-scanner.page-table-eviction-period`.
    #[option("kernel.page-scanner.page-table-eviction-policy")]
    pub page_scanner_page_table_eviction_policy: PageTableEvictionPolicy,

    /// This option causes the kernels active memory scanner to be initially
    /// enabled on startup. You can also enable and disable it using the kernel
    /// console. If you disable the scanner, you can have additional system
    /// predictability since it removes time based and background memory reclamation.
    ///
    /// Every action the scanner performs can be individually configured and disabled.
    /// If all actions are disabled then enabling the scanner has no effect.
    #[option("kernel.page-scanner.start-at-boot", default = true)]
    pub page_scanner_start_at_boot: bool,

    /// This option configures the maximal number of candidate pages the zero
    /// page scanner will consider every second.
    ///
    /// Setting to zero means no zero page scanning will occur. This can provide
    /// additional system predictability for benchmarking or other workloads.
    ///
    /// The page scanner must be running for this option to have any effect. It can be
    /// enabled at boot with the `kernel.page-scanner.start-at-boot` option.
    ///
    /// This value was chosen to consume, in the worst case, 5% CPU on a lower-end
    /// arm device. Individual configurations may wish to tune this higher (or lower)
    /// as needed.
    #[option("kernel.page-scanner.zero-page-scans-per-second", default = 20000)]
    pub page_scanner_zero_page_scans_per_second: u64,

    /// Sets the target size in bytes for the persistent debuglog in persistent RAM
    /// (passed to the kernel as `ZBI_TYPE_NVRAM` by the bootloader or boot shim). The
    /// persistent debuglog preserves recent kernel logs across warm resets and reports
    /// them in the next boot's crashlog.
    ///
    /// When set to 0, the kernel uses its compile-time target size (usually 0, which
    /// disables the persistent debuglog). Otherwise, the kernel rounds the value down
    /// to the persistent RAM allocation granularity and caps it at half of the space
    /// remaining after the minimum crashlog allocation. Persistent tracing and the
    /// crashlog share the rest.
    ///
    /// If the persistent debuglog is larger than the kernel's static recovery buffer,
    /// the kernel waits until heap initialization to recover the previous log (up to
    /// the maximum single kernel heap allocation size, slightly under 1 MiB), replay
    /// earlier kernel debuglog entries, and start recording new entries.
    ///
    /// This option currently takes effect only on the generic ARM platform.
    #[option("kernel.persistent-dlog.target-size")]
    pub persistent_dlog_target_size: u32,

    /// When there is a crash in the kernel's early boot phase, it can print out
    /// backtraces on the serial console; it prints both a backtrace based on frame
    /// pointers and, when built to use shadow call stacks also a parallel backtrace
    /// based on the shadow call stack.  Each backtrace will print no more than this
    /// many frames.  (Most backtraces will end with the outermost frame before hitting
    /// the limit.)  Setting the limit to zero prints unlimited frames, which for the
    /// frame-pointers backtrace can get into an infinite loop with some bugs.
    #[option("kernel.phys.backtrace-max", default = 64)]
    pub phys_backtrace_max: u32,

    /// When there is a crash in the kernel's early boot phase, it can print out stack
    /// contents on the serial console.  This is the maximum size (in bytes) of stack
    /// memory that will be dumped; the actual amount dumped depends on stack depth.
    /// Each 16 bytes of stack is printed on one line using up to 75 characters.
    #[option("kernel.phys.print-stack-max", default = 1024)]
    pub phys_print_stack_max: u32,

    /// This controls the degree of logging to the serial console in the kernel's early
    /// boot phase; if false, only error-related logging will take place.
    ///
    /// One utility of this option is for benchmarking: synchronous, single-threaded
    /// UART writing can be relatively costly (10 chars/ms) to the entire time
    /// spent in physboot and it is desirable to exclude this sort of work from
    /// holistic time measurements.
    #[option("kernel.phys.verbose", default = true)]
    pub phys_verbose: bool,

    /// This option specifies which action is taken when the PMM checker detects
    /// corruption.  Values must be one of:
    ///  * `oops`
    ///    - A non-fatal kernel OOPS will be emitted when corruption is detected.
    ///  * `panic`
    ///    - A fatal kernel panic will occur when corruption is detected.
    #[option("kernel.pmm-checker.action")]
    pub pmm_checker_action: CheckFailAction,

    /// This controls whether the PMM's use-after-free checker is enabled.
    /// The PMM checker can be expensive and is intended for use in debug and
    /// development builds. Values must be one of:
    ///  * `true`
    ///    - Checker is always enabled.
    ///  * `false`
    ///    - Checker is never enabled.
    ///  * `auto`
    ///    - Kernel makes a decision to enable checker based on the environment and its performance
    ///      characteristics. Running under a hypervisor is one factor taken into consideration.
    /// See also "k pmm checker".
    #[option("kernel.pmm-checker.enable")]
    pub pmm_checker_enabled: CheckerEnable,

    /// This option specifies how many bytes of each free page is filled or checked when
    /// the PMM's use-after-free checker is enabled.  Valid values are multiples of 8,
    /// between 8 and PAGE_SIZE, inclusive. The default "auto" value represents PAGE_SIZE.
    #[option("kernel.pmm-checker.fill-size")]
    pub pmm_checker_fill_size: AutoOr<u64>,

    /// Enables a testing option that causes the PMM to randomly fail wait-able page allocations
    /// with ZX_ERR_SHOULD_WAIT, regardless of the current memory level. This is intended to
    /// facilitate testing of the waiting paths without needing to put the system into a low memory
    /// state. It is an error to enable this option if the kernel is not built with debugging
    /// assertions enabled.
    #[option("kernel.pmm.alloc-random-should-wait")]
    pub pmm_alloc_random_should_wait: bool,

    /// Specifies the maximum number of observers any single port may have. When this limit is
    /// reached, a Zircon exception is raised in the process that crosses the limit. This value
    /// should be high enough that well behaved programs will not hit the limit, but low enough to
    /// terminate misbehaving programs before they impact the system.
    #[option("kernel.port.max-observers", default = 50000)]
    pub max_port_observers: u64,

    /// Specifies the number of pages per CPU to reserve for port observer (async
    /// wait) allocations. Higher values reduce contention on the PMM when the system
    /// is under load at the cost of using more memory when the system is idle.
    #[option("kernel.portobserver.reserve-pages", default = 8)]
    pub port_observer_reserve_pages: u64,

    /// Specifies the number of pages per CPU to reserve for port packet (port_queue)
    /// allocations. Higher values reduce contention on the PMM when the system is
    /// under load at the cost of using more memory when the system is idle.
    #[option("kernel.portpacket.reserve-pages", default = 1)]
    pub port_packet_reserve_pages: u64,

    /// When enabled, platforms with energy models register initial boot performance limits
    /// (e.g. locking to maximum rate or setting boot performance OPPs) to ensure responsive
    /// performance during system boot until userspace updates limits.
    #[option("kernel.power.boot-boost", default = true)]
    pub power_boot_boost: bool,

    /// When enabled, the kernel idle/power thread selects deep processor and domain
    /// idle states from the registered energy model (for example, one registered by a
    /// platform power driver when `kernel.power.rppm` is enabled). Currently only arm64
    /// PSCI CPU_SUSPEND idle states are supported; states that stop the local
    /// architectural timer are skipped unless an always-on wakeup timer is configured.
    #[option("kernel.power.cpu-idle")]
    pub power_cpu_idle: bool,

    /// Controls whether a deep system suspend (`zx_system_suspend_enter` with
    /// `ZX_SYSTEM_SUSPEND_OPTION_DEEP`) powers the secondary CPUs off in place with
    /// their state kept.
    ///
    /// When false (the default), deep suspend takes each secondary CPU offline before
    /// the system suspends, and boots it from scratch on resume.
    ///
    /// When true, deep suspend instead powers each secondary CPU off in place, with its
    /// state kept, and resumes it from where it left off. This only applies when the
    /// platform supports powering a CPU off this way. Otherwise the option has no
    /// effect.
    ///
    /// This option is temporary. It will be removed, together with the path that
    /// takes CPUs offline, once powering CPUs off in place has proven itself.
    #[option("kernel.power.deep-suspend-keep-cpu-state")]
    pub power_deep_suspend_keep_cpu_state: bool,

    /// Minimum duration, in microseconds, that a power domain's clamped demand must remain
    /// below the preceding OPP before RPPM scales the domain down. Upward OPP transitions and
    /// explicit rate limit changes still take effect immediately. Set to 0 to disable down-scale
    /// hysteresis. Values above 100000 (100 ms) are clamped to 100000.
    #[option("kernel.power.opp-down-hysteresis-us", default = 500)]
    pub power_opp_down_hysteresis_us: u64,

    /// Controls whether platform CPU power drivers register the energy model and enable
    /// runtime processor power management (RPPM) by the kernel scheduler.
    #[option("kernel.power.rppm")]
    pub power_rppm: bool,

    /// This controls whether non-loaned pages will be replaced with loaned pages (if
    /// any loaned pages are available) when non-loaned pages are moved to the MRU
    /// queue.  This moving is done lazily under normal circumstances, but near OOM as
    /// eviction proceeds, any pages that should be in the MRU queue are moved to the
    /// MRU queue.
    #[option("kernel.ppb.borrow-on-mru")]
    pub ppb_borrow_on_mru: bool,

    /// This controls whether ZX_VMO_OP_DECOMMIT is enabled on a contiguous VMO.  If
    /// true, decommit on a contiguous VMO can work and return ZX_OK.  The pages are
    /// loaned to the rest of the system for potential borrowing.  If false, decommit
    /// will return ZX_ERR_NOT_SUPPORTED.
    #[option("kernel.ppb.loan")]
    pub ppb_loan: bool,

    /// This controls what happens when a loaned page is re-committed to its original
    /// contiguous VMO. If false, the page is evicted from where it is loaned from,
    /// requiring that content to be faulted back in. If true, the contents are copied
    /// to a new page that is swapped in to replace the loaned page.
    #[option("kernel.ppb.replace-on-unloan")]
    pub ppb_replace_on_unloan: bool,

    /// When set to true, as much of the recent kernel debuglog as will fit will be
    /// appended to the generated crashlog during a kernel panic to assist in debugging.
    #[option("kernel.render-dlog-to-crashlog")]
    pub render_dlog_to_crashlog: bool,

    /// This option specifies what action the kernel should take when the root job is
    /// either terminated, or has no jobs and no processes.
    ///
    /// When `halt`, will halt the system.
    ///
    /// When `reboot`, will reboot the system.
    ///
    /// When `bootloader`, will reboot the system into the bootloader.
    ///
    /// When `recovery`, will reboot the system into the recovery partition.
    ///
    /// When `shutdown`, will shutdown the system.
    #[option("kernel.root-job.behavior")]
    pub root_job_behavior: RootJobBehavior,

    /// The option allows a notice to be printed when the root job is either terminated, or has no
    /// jobs
    ///  and no processes.
    #[option("kernel.root-job.notice")]
    pub root_job_notice: SmallString,

    /// When enabled, a waking deadline thread stays on its last CPU when that CPU can
    /// admit it and has no other runnable deadline work, even if another CPU is idle.
    /// A deadline thread preempts fair work immediately, so moving it from a CPU
    /// running only fair threads to an idle CPU trades cache affinity and an IPI for
    /// no earlier execution.
    ///
    /// When disabled, an idle CPU is preferred.
    ///
    /// TODO(https://fxbug.dev/448195120): Remove once enabled by default.
    #[option("kernel.scheduler.deadline-wake-affinity")]
    pub scheduler_deadline_wake_affinity: bool,

    /// This option disables emulation of the previous scheduling behavior that makes a
    /// newly woken thread less likely to preempt a currently running thread. While the
    /// previous behavior is less fair to newly woken threads than the improved
    /// behavior, emulating the previous behavior reduces the likelihood of certain
    /// types of latent race conditions causing problems in the system. These race
    /// conditions need to be fixed before fully adopting the improved wakeup behavior
    /// on all products.
    ///
    /// TODO(https://fxbug.dev/322207536): Stop resetting start and finish times when
    /// unblocking once we solve races higher in the stack.
    #[option("kernel.scheduler.enable-new-wakeup-accounting")]
    pub enable_new_wakeup_accounting: bool,

    /// When enabled, the per-thread estimate of a fair thread's runtime that feeds the
    /// scheduler's variable bandwidth demand decays in proportion to the length of each
    /// sample. A sample closed by a brief run before blocking (for example one leg of an
    /// IPC round trip) then lowers the estimate only slightly, while a sample that
    /// spans a full time slice decays it at the full rate. Increases in the estimate
    /// are unaffected.
    ///
    /// When disabled, every sample decays the estimate at the full rate regardless of
    /// its length, so a thread alternating brief runs and blocks can lose its estimate
    /// within a few milliseconds.
    ///
    /// TODO(https://fxbug.dev/448195120): Remove the option once the default has
    /// baked.
    #[option("kernel.scheduler.fair-demand-weighted-decay", default = true)]
    pub scheduler_fair_demand_weighted_decay: bool,

    /// When a fair thread wakes or migrates, candidate CPUs that can supply its
    /// estimated demand about equally well are ordered by a secondary policy. This
    /// option selects how the thread's last cluster (cache affinity) is weighed against
    /// CPUs that are available right now:
    ///
    ///  * `cluster`: prefer the warm last cluster, then an idle CPU, then the lowest
    ///    power cost, then the lowest hardware idle exit latency. Last-cluster affinity
    ///    is waived once every active CPU in the cluster's coordinated idle scope has
    ///    powered down (flushing shared cluster cache). A busy CPU in a warm last
    ///    cluster is preferred over an idle CPU elsewhere, which keeps cache affinity
    ///    but leaves a thread whose demand is not yet known waiting behind other work
    ///    in a small cluster (measured as a ~20 ms cold-start regression on a
    ///    heterogeneous device).
    ///  * `idle` (default): prefer an idle CPU, then the warm last cluster, then the
    ///    lowest power cost, then the lowest hardware idle exit latency. Any idle CPU
    ///    is preferred over a busy CPU in the last cluster, including an idle CPU of a
    ///    slower class. On a device whose big cores greatly outnumber its little cores
    ///    this spreads waking threads to free capacity at the cost of occasionally
    ///    running a thread on a little core; refusing the slower class instead was
    ///    measured to be far worse on a device with a single top-class core, because it
    ///    keeps work queued on that core.
    ///  * `queue-time`: order candidates by their effective queue time (the runtime
    ///    estimates of their runnable fair threads at the CPU's processing rate, which
    ///    is zero on an idle CPU, plus any hardware idle exit latency). Within a warm
    ///    last cluster the CPU with the least effective queue time wins; a CPU in
    ///    another cluster is chosen only when the one the thread would otherwise take
    ///    has more than 250us of effective queue time or the last cluster is powered
    ///    down in coordinated deep idle, and the search stops at the first CPU with
    ///    25us or less of effective queue time. This extends the ordering in use before
    ///    share-based placement with hardware idle exit latency; measured on a
    ///    heterogeneous device, replacing `queue-time` with the policies above cost a
    ///    large messaging app about 20 ms of cold-start time that `idle` only partly
    ///    recovered.
    ///  * `headroom`: prefer an available CPU, then the warm last cluster, then an idle
    ///    CPU, then the lowest power cost, then the lowest hardware idle exit latency.
    ///    A CPU is available if it is idle or if its projected fair headroom for the
    ///    thread covers the thread's estimated demand (at least a tenth of a CPU when
    ///    the demand is not yet known). Measured on a heterogeneous device, this keeps
    ///    too many waking threads on busy CPUs in their cluster (about 20% fewer
    ///    migrations to idle CPUs) and costs about 17 ms on cold app launches against
    ///    `idle`, whether or not the thread's demand is known.
    ///
    /// The remaining tie-breaks (projected headroom, weight entitlement, deadline load)
    /// are the same under `cluster`, `idle` and `headroom`; `queue-time` uses the
    /// deadline load as its only further tie-break. Deadline threads are not affected.
    ///
    /// TODO(https://fxbug.dev/448195120): Remove once a policy is chosen.
    #[option("kernel.scheduler.fair-placement-affinity")]
    pub scheduler_fair_placement_affinity: FairPlacementAffinity,

    /// When enabled, priority inheritance keeps the thread it boosts (the target, e.g.
    /// a lock holder) eligible to run:
    ///
    ///  * A deadline target joined by a deadline thread keeps at least its own
    ///    remaining time slice, bounded by the time until the combined deadline and
    ///    the combined capacity. Without this, a target that has consumed more of its
    ///    capacity than its share of the shorter inherited window allows is issued a
    ///    zero time slice, exhausts immediately, and is ineligible until the deadline
    ///    of the very thread waiting on it. The preserved slice is granted in addition
    ///    to what lag conservation allows (by at most the target's old remaining time
    ///    slice) and is reported by the scheduler.pi.join-slice-preserved counters.
    ///
    ///  * A fair target whose start time is in the future (it exhausted its previous
    ///    activation) starts a new activation immediately when it gains inherited
    ///    weight, rather than remaining ineligible for the rest of its period while
    ///    the fair thread that boosted it waits.
    ///
    ///  * A target that becomes fair again, by shedding an inherited deadline or by
    ///    a base profile change, starts a new fair activation immediately instead of
    ///    running out its stale deadline activation. (A target that becomes deadline
    ///    always starts a new deadline activation, carrying over the consumed
    ///    fraction of its fair time slice; that is not gated by this option.)
    ///
    /// When disabled, the time slice of a deadline target is composed strictly by the
    /// lag equation and clamped at zero, and fair activations are left as they are.
    ///
    /// TODO(https://fxbug.dev/573204130): Remove the option once the default has
    /// baked.
    #[option("kernel.scheduler.pi-target-eligibility", default = true)]
    pub scheduler_pi_target_eligibility: bool,

    /// When searching for a CPU on which to place a task, prefer little cores over big cores.
    /// Enabling this option trades off improved performance in favor of reduced power consumption.
    ///
    /// DEPRECATED - This option is scheduled to be removed in an upcoming release.  Do not take any
    /// critical dependencies on it.
    #[option("kernel.scheduler.prefer-little-cpus")]
    pub scheduler_prefer_little_cpus: bool,

    /// When enabled, together with kernel.scheduler.variable-demand-placement, a fair
    /// thread that keeps exhausting its time slice on a CPU whose capacity is saturated
    /// is periodically re-placed as if it demanded more than that CPU can supply at its
    /// maximum processing rate. If another CPU with a higher maximum processing rate
    /// can accommodate it, the thread migrates there. This moves CPU-bound work off
    /// small cores on heterogeneous systems without requiring affinity configuration.
    ///
    /// Has no effect on systems with a single power domain, or when
    /// kernel.scheduler.variable-demand-placement is disabled.
    ///
    /// TODO(https://fxbug.dev/448195120): Enable by default together with
    /// kernel.scheduler.variable-demand-placement.
    #[option("kernel.scheduler.variable-demand-migration")]
    pub scheduler_variable_demand_migration: bool,

    /// When enabled, the scheduler accounts for the estimated (variable) bandwidth
    /// demand of fair threads, in addition to the declared (constant) bandwidth demand
    /// of deadline threads, when selecting a CPU for a waking or migrating thread. A
    /// fair thread whose estimated demand cannot be supplied by a candidate CPU at its
    /// maximum processing rate is placed elsewhere when a feasible candidate exists.
    ///
    /// When disabled, only constant bandwidth demand is considered and fair placement
    /// falls back to `kernel.scheduler.fair-placement-affinity` (`idle` by default),
    /// which prefers an idle CPU over a busy CPU in the thread's last cluster.
    ///
    /// TODO(https://fxbug.dev/448195120): Enable by default once synchronous
    /// hand-offs and producer/consumer pairs on homogeneous cores keep their
    /// co-location (perfcompare regressions on x64 and VIM3 otherwise).
    #[option("kernel.scheduler.variable-demand-placement")]
    pub scheduler_variable_demand_placement: bool,

    /// When enabled, together with kernel.power.rppm, the estimated (variable) bandwidth
    /// demand of a fair thread remains reserved on the CPU it blocked on for one fair
    /// period after it blocks, instead of being withdrawn immediately. A thread that
    /// runs periodically therefore finds the CPU's processing rate still provisioned
    /// for it when its next job begins, rather than having the rate drop between jobs
    /// and ramp again after it wakes. A reservation is withdrawn when the thread wakes
    /// on the same CPU, where its demand is counted again directly; one left on a
    /// different CPU expires on its own.
    ///
    /// When disabled, variable demand is withdrawn as soon as the thread blocks.
    ///
    /// TODO(https://fxbug.dev/448195120): Enable by default once the reservation is
    /// retuned. With kernel.scheduler.fair-demand-weighted-decay the reserved
    /// estimates are larger and longer-lived, and on a heterogeneous device the
    /// reservations held about 25 units of demand on each idle mid/big CPU, raising
    /// the processing rate request by about 13% while idle.
    #[option("kernel.scheduler.variable-demand-reservation")]
    pub scheduler_variable_demand_reservation: bool,

    /// The name of the kernel package to boot from the STORAGE_KERNEL item in the ZBI.
    #[option("kernel.select", default = SmallString::new("zircon"))]
    pub select: SmallString,

    /// Program to run in the first (and only) user process the kernel creates: an ELF
    /// static PIE file inside the package chosen by `kernel.select`.  The first user
    /// process starts with a handle to a channel on which it receives a single message
    /// containing initial handles holding all the privileged and essential
    /// capabilities for the initial process itself and for the system.
    #[option("kernel.select.userboot", default = SmallString::new("userboot"))]
    pub userboot: SmallString,

    /// This controls what serial port is used.  The kernel debug serial port is
    /// a reserved resource and may not be used outside of the kernel.
    ///
    /// If set to `none`, the kernel debug serial port will be disabled and will not
    /// be reserved, allowing the default serial port to be used outside the kernel.
    ///
    /// If there is no explicit setting of this option, then an equivalent value is
    /// derived from the last ZBI item of type `ZBI_TYPE_KERNEL_DRIVER` with one of the
    /// `ZBI_KERNEL_DRIVER_*_UART` subtypes, either one provided in the original ZBI or
    /// one appended by the boot loader (or boot shim).  An explicit boot option always
    /// overrides the ZBI item, even `none`.  (The order of `ZBI_TYPE_CMDLINE` items
    /// with respect to `ZBI_TYPE_KERNEL_DRIVER` items does not matter.)
    ///
    /// The configuration string format is as follows:
    ///   * For MMIO UART:
    ///     - `kernel.serial=UART_MODEL,MMIO_ADDR,IRQ,FLAGS`
    ///   * For PIO UART:
    ///     - `kernel.serial=UART_MODEL,IOPORT,IRQ`
    ///   * For the default used in common QEMU virtual machines on this architecture:
    ///     - `qemu`
    ///   * For the traditional `COM1` setting on x86:
    ///     - `legacy`
    #[option("kernel.serial")]
    pub serial: uart::all::Config,

    /// Tells the kernel to start its own shell on the kernel console instead of starting userspace.
    #[option("kernel.shell")]
    pub shell: bool,

    /// Tells the kernel to run a canned script of `kernel.shell` commands. If
    /// `kernel.shell` is also specified, the kernel shell command prompt comes
    /// after the script completes unless the script shuts down the system.
    /// Since whitespace on the kernel command line separates different boot options,
    /// `+` characters in the script are replaced with spaces to allow for commands
    /// with arguments, and `;` characters can separate commands in the script.
    #[option("kernel.shell.script")]
    pub shell_script: SmallString,

    /// This option specifies whether the HyperThreading (HT) logical CPUs should be enabled or not.
    #[option("kernel.smp.ht", default = true)]
    pub smp_ht_enabled: bool,

    /// This option caps the number of CPUs to initialize.  It cannot be greater than
    /// *SMP\_MAX\_CPUS* for a specific architecture.
    ///
    /// The default "auto" value represents an architecture-specific default.
    #[option("kernel.smp.maxcpus")]
    pub smp_max_cpus: AutoOr<u32>,

    /// This controls the offset at which a canary will be placed on the kernel stacks. If the
    /// canary is corrupted this indicates that the stack reached at least that depth during usage,
    /// and this can be used as an early warning for stack usage nearing the limit. The offset is
    /// defined using a percentage to account for the variability of kernel stack sizes. e.g. a
    /// value of 0 will place the canary at the very end of the stack, meaning it will get corrupted
    /// at the same time as the stack overflows.
    ///
    /// Canary detection is performed on stack free, i.e. thread termination, and will generate a
    /// kernel OOPS if the canary is corrupted.
    #[option("kernel.stack.canary-percent-free")]
    pub stack_canary_percent_free: u64,

    /// Specifies a range of physical RAM to be reserved for testing purposes.
    /// This should be written as just SIZE (an integer byte quantity, which should
    /// be page-aligned) but will be read back as SIZE,ADDRESS after the kernel
    /// assigns an address in early boot.
    #[option("kernel.test.ram.reserve")]
    pub test_ram_reserve: stdbind::Optional<RamReservation>,

    /// When the kernel is instrumented with UndefinedBehaviorSanitizer, problems
    /// it detects are reported on the serial console.  These can be fatal or not.
    /// Values must be one of:
    ///  * `oops`
    ///    - Detected undefined behavior causes a non-fatal kernel OOPS.
    ///  * `panic`
    ///    - Detected undefined behavior causes a fatal kernel panic.
    #[option("kernel.ubsan.action", default = CheckFailAction::Panic)]
    pub ubsan_action: CheckFailAction,

    /// This options configures the maximum number of outstanding requests to emit to the debuglog
    /// when reporting an overtime condition. If there are a large number of outstanding requests,
    /// the details of all of them may not be useful, and can overload the debuglog.
    #[option("kernel.userpager.overtime_printout_limit", default = 4)]
    pub userpager_overtime_printout_limit: u32,

    /// This option configures how long a user pager fault may block before being
    /// aborted. For a hardware page fault, the faulting thread will terminate with a
    /// fatal page fault exception. For a software page fault triggered by a syscall,
    /// the syscall will fail with `ZX_ERR_TIMED_OUT`. A value of 0 indicates a page
    /// fault is never aborted due to a time out.
    #[option("kernel.userpager.overtime_timeout_seconds", default = 300)]
    pub userpager_overtime_timeout_seconds: u64,

    /// This option configures how long a user pager fault may block before being
    /// considered overtime and printing an information message to the debuglog and
    /// continuing to wait. A value of 0 indicates a wait is never considered to be
    /// overtime.
    #[option("kernel.userpager.overtime_wait_seconds", default = 20)]
    pub userpager_overtime_wait_seconds: u64,

    /// If this option is set, the kernel will supply userspace with the "next" vDSO
    /// rather than the "stable" vDSO as the default vDSO.
    #[option("kernel.vdso.always_use_next")]
    pub always_use_next_vdso: bool,

    /// This option specifies the number of megabytes allocated for ktrace records.
    #[option("ktrace.bufsize", default = 32)]
    pub ktrace_bufsize: u32,

    /// This option specifies what ktrace records are emitted.
    /// The value is a bitmask of KTRACE\_GRP\_\* values from lib/zircon-internal/ktrace.h.
    /// Hex values may be specified as 0xnnnn.
    #[option("ktrace.grpmask")]
    pub ktrace_grpmask: u32,

    /// If this option is set, the `zx_clock_get_monotonic` and `zx_clock_get_boot` vDSO calls will
    /// be forced to be a true syscall, instead of simply performing a transformation of the tick
    /// counter in user-mode.
    #[option("vdso.clock_get_force_syscall")]
    pub vdso_clock_get_force_syscall: bool,

    /// If this option is set, the `zx_ticks_get` vDSO call will be forced to be a true
    /// syscall, even if the hardware cycle counter registers are accessible from
    /// user-mode.
    #[option("vdso.ticks_get_force_syscall")]
    pub vdso_ticks_get_force_syscall: bool,

    /// This selects the alternate exception vector implementation used to work around
    /// CPU-specific issues on entry to EL1 from EL0.  Values can be:
    ///  * `none` - No mitigations performed in early EL0 exception paths.
    ///  * `auto` (default) - Select SMCCC function identifier based on availability
    ///    reported by firmware via SMCCC / PSCI interfaces. Then each individual CPU
    ///    queries the firmware for whether the workaround is needed at all. If the
    ///    firmware is not SMCCC >= 1.1 that reports it supports the
    ///    SMCCC_ARCH_WORKAROUND_3 and/or SMCCC_ARCH_WORKAROUND_1 function identifiers,
    ///    then this has the same effect as `none`. If the firmware does support it,
    ///    then each CPU either uses the firmware workaround or not, according to what
    ///    the firmware says is needed on that CPU. Either way, alternative spectre
    ///    mitigations, that are either redundant with the firmware workaround or not
    ///    needed if the firmware workaround is not needed, are disabled.
    ///  * `arch3` - Always use SMCCC_ARCH_WORKAROUND_3 on every CPU.  **This may have
    ///    unpredictable effects if the firmware does not support SMCCC 1.1 or does not
    ///    support SMCCC_ARCH_WORKAROUND_3.** This makes every CPU do what `auto` will
    ///    select for each individual CPU that the firmware says should use it, when
    ///    the firmware supports the function. This also disables alternative spectre
    ///    mitigations that are redundant with SMCCC_ARCH_WORKAROUND_3.
    ///  * `arch1` - Always use SMCCC_ARCH_WORKAROUND_1 on every CPU.  **This may have
    ///    unpredictable effects if the firmware does not support SMCCC 1.1 or does not
    ///    support SMCCC_ARCH_WORKAROUND_1.** This makes every CPU do what `auto` will
    ///    select for each individual CPU that the firmware says should use it, when
    ///    the firmware supports the "1" function but not the "3" function. This also
    ///    disables alternative spectre mitigations that are redundant with
    ///    SMCCC_ARCH_WORKAROUND_1.
    ///  * `psci` - Always use PSCI_VERSION with SMCCC 1.1 calling conventions, on
    ///    every CPU.  **This may have unpredictable effects if the firmware does not
    ///    support SMCCC 1.1.** Currently `auto` never selects this behavior for any
    ///    CPU.
    ///  * `smccc10` - Always use PSCI_VERSION with SMCCC 1.0 calling conventions, on
    ///    every CPU.  This is safe on all systems, though has it more overhead than
    ///    SMCCC 1.1 options and may not be necessary on all CPUs.  Currently `auto`
    ///    never selects this behavior for any CPU.
    /// As on SoCs with heterogeneous cores, a different selection should be made for
    /// each individual CPU, values other than `auto` should only be used in testing.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.alternate-vbar")]
    pub arm64_alternate_vbar: Arm64AlternateVbar,

    /// This selects whether the helper functions that the kernel's compiled code calls
    /// for atomic operations use FEAT_LSE instructions or load-exclusive /
    /// store-exclusive loops.  Values can be:
    ///  * `auto` (default) - Use FEAT_LSE instructions if the boot CPU supports them,
    ///    using `lse-a55` on Cortex-A55.
    ///  * `lse` - Use FEAT_LSE instructions.  Panic if the boot CPU doesn't support them.
    ///  * `lse-a55` - Use FEAT_LSE instructions preceded by `prfm pstl1keep` (for
    ///    Cortex-A55).  Panic if the boot CPU doesn't support FEAT_LSE.
    ///  * `llsc` - Use load-exclusive / store-exclusive loops.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.atomics")]
    pub arm64_atomics: Arm64Atomics,

    /// If set, tries to initialize the dap debug aperture at a hard coded address for the
    /// particular system on chip. Currently accepted values are amlogic-t931g, amlogic-s905d2,
    /// amlogic-s905d3g, and amlogic-a311d.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.debug.dap-rom-soc")]
    pub arm64_debug_dap_rom_soc: SmallString,

    /// If set, disables all speculative execution information leak mitigations.
    ///
    /// If unset, the per-mitigation defaults will be used.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.disable_spec_mitigations")]
    pub arm64_disable_spec_mitigations: bool,

    /// This enables kernel use of the Arm Activity Monitors Unit (FEAT_AMUv1) when
    /// supported by hardware. When enabled, each CPU that has an AMU clears
    /// `AMUSERENR_EL0` and checks that its four architected group 0 counters are
    /// present, 64 bits wide and enabled. A CPU that fails the check is left out.
    /// The kernel keeps the counter totals of a CPU across CPU power-down and
    /// suspend.
    ///
    /// When disabled, the kernel only reads the ID register that says whether a CPU
    /// has an AMU. It does not access the AMU system registers: it leaves the EL0 AMU
    /// access control (`AMUSERENR_EL0`) as firmware configured it, and the `k amu`
    /// console command reads nothing.
    ///
    /// Disabled by default because a higher exception level can trap accesses to the
    /// AMU system registers: EL3 firmware with `CPTR_EL3.TAM`, or EL2 with `CPTR_EL2.TAM`
    /// when the kernel runs at EL1. With the option set, every CPU accesses AMU
    /// registers during boot, each time it is turned on, and after a suspend that
    /// powered it down. On firmware that traps the access a CPU can hang at any of
    /// those points, not only when `k amu` is run.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.enable-amu")]
    pub arm64_enable_amu: bool,

    /// This enables use of ASIDs. True by default if the underlying hardware supports 16-bit ASIDs.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.enable-asid", default = true)]
    pub arm64_enable_asid: bool,

    /// Enables hardware Access Flag management (`FEAT_HAFDBS`, `TCR_EL1.HA`) for user address
    /// spaces when supported by the CPU. When disabled or unsupported, the kernel falls back to
    /// software Access Flag faults.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.enable-hw-af", default = true)]
    pub arm64_enable_hw_af: bool,

    /// When enabled, each ARM cpu will enable an event stream generator, which per-cpu
    /// sets the hidden event flag at a particular rate. This has the effect of kicking
    /// cpus out of any WFE states they may be sitting in.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.event-stream.enable", default = true)]
    pub arm64_event_stream_enabled: bool,

    /// If the event stream is enabled, specifies the frequency at which it will attempt
    /// to run. The resolution is limited, so the driver will only be able to pick the
    /// nearest power of 2 from the cpu timer counter.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.event-stream.freq-hz", default = 10000)]
    pub arm64_event_stream_freq_hz: u32,

    /// By default, the kernel will select the ARM virtual counter (VCT) to use as the
    /// time reference for the system.  It will only choose the physical counter (PCT)
    /// if it was given an IRQ for the physical timer hardware, but not the virtual
    /// timer hardware.  When the force-pct option is set, the kernel will _always_
    /// choose to use the PCT as the time reference, even if a VCT IRQ is offered in the
    /// ZBI.  Please note, setting force-pct on a target which has no defined PCT IRQ
    /// will result in a panic during early boot.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.force-pct")]
    pub arm64_force_pct: bool,

    /// This enables use of the MMU and caches during the kernel's early boot phase.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.phys.mmu", default = true)]
    pub arm64_phys_mmu: bool,

    /// This option determines what kind of PSCI reset operation (if any)
    /// the early boot kernel will use if it needs to panic and crash.
    /// If this is "disabled", the machine may enter an infinite loop on panic.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.phys.psci-reset")]
    pub arm64_phys_psci_reset: Arm64PhysPsciReset,

    /// Enables kernel assisted Yielding SMCCC calls that conform to QCOM's protocol.
    ///
    /// The kernel will automatically resume preempted SMCCC Yielding calls on behalf of the caller.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.smccc-qcom")]
    pub arm64_smccc_qcom: bool,

    /// This option determines how the kernel handles SMMU instances that it is told
    /// about via ZBI parameters at boot time. The format is a comma-separated list
    /// starting with the default mode, and having zero or more `<base-address>=<mode>`
    /// segments following it which may be used to override the default mode for specific
    /// SMMU instances as identified by the base physical address of the SMMU's registers.
    /// A `<base-address>` is hexadecimal with a `0x` or `0X` prefix, or decimal with
    /// no leading zero (other than `0` itself). Anything else (a sign, octal, a value
    /// which does not fit in 64 bits) makes its segment malformed: the kernel warns
    /// that the option is malformed, and the segment overrides nothing. When multiple
    /// segments name the same `<base-address>`,
    /// the first matching segment wins; if a matching segment has an unrecognized `<mode>`
    /// token, the kernel warns and falls back to `disabled` for that SMMU (matching an
    /// unrecognized default mode).
    /// There are three valid values which may be used for modes:
    ///  * `disabled`
    ///    - SMMU hardware is ignored.  Its register regions are not reserved (allowing
    ///      user-mode to claim the registers), and the state of the SMMU hardware is
    ///      left as it was when handed off to Zircon via the bootloader chain. Requests
    ///      to create IOMMU instances of type `ZX_IOMMU_TYPE_ARM_SMMU` will have a
    ///      StubIommu instance substituted instead.  Leaked PMT pages will be
    ///      quarantined as usual.
    ///  * `passthru`
    ///    - SMMU hardware is claimed and the register regions are reserved.  User-mode
    ///      will not be able to access this HW.  BTIs must have valid stream
    ///      identifiers supplied, and are used to configure contexts where all
    ///      operations for all memory are permitted for the associated stream ID.
    ///      Address translation and per-page permissions will not be performed/enforced.
    ///      Leaked PMT pages will be returned to the main page pool after the BTI's
    ///      context has been locked down and denied access.  Passthru mode for a BTI
    ///      resumes when the quarantine is released.
    ///  * `enforced`
    ///    - SMMU hardware is claimed and the register regions are reserved.  User-mode
    ///      will not be able to access this HW.  BTIs must have valid stream
    ///      identifiers supplied and will be used to configure an independent device
    ///      address space for that BTI.  Address translation will take place and
    ///      per-page permissions for pinned memory will be enforced. Leaked PMT pages
    ///      will be returned to the main page pool after the PTEs for the pinned memory
    ///      have been removed, revoking HW access to those pages in the process.
    #[cfg(target_arch = "aarch64")]
    #[option("kernel.arm64.smmu-mode", default = SmallString::new("disabled"))]
    pub arm64_smmu_mode: SmallString,

    /// This enables use of ASIDs. True by default if the underlying hardware supports 16-bit ASIDs.
    #[cfg(target_arch = "riscv64")]
    #[option("kernel.riscv64.enable-asid", default = true)]
    pub riscv64_enable_asid: bool,

    /// This enables use of the MMU in the kernel's early boot phase.
    #[cfg(target_arch = "riscv64")]
    #[option("kernel.riscv64.phys.mmu", default = true)]
    pub riscv64_phys_mmu: bool,

    /// If set, disables all speculative execution information leak mitigations.
    ///
    /// If unset, the per-mitigation defaults will be used.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.disable_spec_mitigations")]
    pub x86_disable_spec_mitigations: bool,

    /// This option controls whether PCIDs are used, if there is sufficient CPU support.
    /// If this option is enabled and there is not sufficient CPU support, then this
    /// option has no effect.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.enable_pcid", default = true)]
    pub x86_enable_pcid: bool,

    /// This settings enables HWP (hardware P-states) on supported chips. This feature
    /// lets Intel CPUs automatically scale their own clock speed.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.hwp", default = true)]
    pub x86_hwp: bool,

    /// Set a power/performance tradeoff policy of the CPU. x86 CPUs with HWP
    /// (hardware P-state) support can be configured to autonomusly scale their
    /// frequency to favour different policies.
    ///
    /// Currently supported policies are:
    ///
    /// *   `bios-specified`: Use the power/performance tradeoff policy
    ///     specified in firmware/BIOS settings. If no policy is available, falls back
    ///     to `balanced`.
    /// *   `performance`: Maximise performance.
    /// *   `balanced`: Balance performance / power savings.
    /// *   `power-save`: Reduce power usage, at the cost of lower performance.
    /// *   `stable-performance`: Use settings that keep system performance consistent.
    ///     This may be useful for benchmarking, for example, where keeping performance
    ///     predictable is more important than maximising performance.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.hwp_policy")]
    pub x86_hwp_policy: IntelHwpPolicy,

    /// MDS (Microarchitectural Data Sampling) is a family of speculative execution
    /// information leak bugs that allow the contents of recent loads or stores to be
    /// inferred by hostile code, regardless of privilege level (CVE-2019-11091,
    /// CVE-2018-12126, CVE-2018-12130, CVE-2018-12127). For example, this could allow
    /// user code to read recent kernel loads/stores.
    ///
    /// To avoid this bug, it is required that all microarchitectural structures
    /// that could leak data be flushed on trust level transitions. Also, it is
    /// important that trust levels do not concurrently execute on a single physical
    /// processor core.
    ///
    /// This option controls whether microarchitectual structures are flushed on
    /// the kernel to user exit path, if possible. It may have a negative performance
    /// impact.
    ///
    /// *   If set to true (the default), structures are flushed if the processor is
    ///     vulnerable.
    /// *   If set to false, no flush is executed on structures.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.md_clear_on_user_return", default = true)]
    pub x86_md_clear_on_user_return: bool,

    /// Spec-store-bypass (Spectre V4) is a speculative execution information leak
    /// vulnerability that affects many Intel and AMD x86 CPUs. It targets memory
    /// disambiguation hardware to infer the contents of recent stores. The attack
    /// only affects same-privilege-level, intra-process data.
    ///
    /// This command line option controls whether a mitigation is enabled. The
    /// mitigation has negative performance impacts.
    ///
    /// * If true, the mitigation is enabled on CPUs that need it.
    /// * If false (the default), the mitigation is not enabled.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.spec_store_bypass_disable")]
    pub x86_spec_store_bypass_disable: bool,

    /// Turbo Boost or Core Performance Boost are mechanisms that allow processors to
    /// dynamically vary their performance at runtime based on available thermal and
    /// electrical budget. This may provide improved interactive performance at the cost
    /// of performance variability. Some workloads may benefit from disabling Turbo; if
    /// this command line flag is set to false, turbo is disabled for all CPUs in the
    /// system.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.turbo", default = true)]
    pub x86_turbo: bool,

    /// This option can be used to force the selection of a particular wall clock on pc builds.
    #[cfg(target_arch = "x86_64")]
    #[option("kernel.x86.wallclock")]
    pub x86_wallclock: X86WallclockType,
}

// The storage of the global `BootOptions` instance is provided from outside
// of this crate, through link-time hooks. Which of them this crate expects
// to be defined is selected by `--cfg=storage`.
//
//  * `storage = "extern"`: The instance is read-only, and is found through
//    `boot_options_extern_storage()`.
//
//  * `storage = "extern-mut"`: The instance may also be modified, for which
//    it is found through `boot_options_extern_storage_mut()`. It is only
//    modified through `get_mut()` and its C++ counterpart, under the
//    contract of the former.
//
// Whoever defines a hook is responsible for it always referring to the same
// instance, which is a `BootOptions` that is fully initialized by the time
// the program is entered. Both hooks refer to the same instance, and short of
// `get_mut()` nothing modifies it once the program is entered. Each hook that
// is expected must be defined exactly once in the program, as a
// `#[unsafe(no_mangle)]` Rust function.
//
// With neither, there is no global instance.

#[cfg(any(storage = "extern", storage = "extern-mut"))]
unsafe extern "Rust" {
    /// Returns a reference to the global `BootOptions` instance, for reading.
    safe fn boot_options_extern_storage() -> &'static BootOptions;
}

#[cfg(storage = "extern-mut")]
unsafe extern "Rust" {
    /// Returns a pointer to the storage of the global `BootOptions` instance,
    /// for modification.
    safe fn boot_options_extern_storage_mut() -> *mut BootOptions;
}

impl BootOptions {
    /// Returns a shared reference to the global `BootOptions` instance, which
    /// lives in storage provided from outside of this crate.
    #[cfg(any(storage = "extern", storage = "extern-mut"))]
    #[inline]
    pub fn get() -> &'static Self {
        boot_options_extern_storage()
    }

    /// Returns an exclusive reference to the same instance as `get()`, for
    /// direct mutation. This is only defined where the storage provided is
    /// mutable.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no reference obtained from `get()` before
    /// this call is used again after it. The caller must also ensure that,
    /// for as long as the returned reference is used, the instance is not
    /// accessed in any other way: not through `get()` or another call to
    /// this, and not from C++.
    #[cfg(storage = "extern-mut")]
    #[inline]
    pub unsafe fn get_mut() -> &'static mut Self {
        let options = boot_options_extern_storage_mut();
        // SAFETY: Whoever defines `boot_options_extern_storage_mut()`
        // guarantees that the pointer is non-null and aligned, and points to
        // a fully initialized `BootOptions` (the layout being that of C++, as
        // asserted above, and each field holding a valid value of its type),
        // and the caller guarantees that access through the reference is
        // exclusive.
        unsafe { options.as_mut_unchecked() }
    }
}

impl Default for BootOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns a pointer to the global `BootOptions` instance: see
/// `BootOptions::Get()` in <lib/boot-options/boot-options.h>.
// SAFETY: This matches the declaration in that header, `BootOptions` having
// the layout of its C++ counterpart (asserted above), and has no other
// definition.
#[cfg(any(storage = "extern", storage = "extern-mut"))]
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_boot_options_get() -> *const BootOptions {
    core::ptr::from_ref(BootOptions::get())
}

/// Returns a pointer to the same instance for direct mutation: see
/// `BootOptions::GetMut()` in <lib/boot-options/boot-options.h>.
// SAFETY: As above.
#[cfg(storage = "extern-mut")]
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_boot_options_get_mut() -> *mut BootOptions {
    boot_options_extern_storage_mut()
}

/// A shim around BootOptions::set() which is callable from C++.
///
/// # Safety
///
/// If `len > 0`, `cmdline` must point to `len` readable and writable bytes.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_boot_options_set(
    opts: &mut BootOptions,
    cmdline: *mut core::ffi::c_char,
    len: usize,
) {
    struct KprintWriter;

    impl fmt::Write for KprintWriter {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            kprint::kprint!("{text:s}");
            Ok(())
        }
    }

    // SAFETY: Per the safety contract above, when `len > 0`, `cmdline` is
    // non-null and valid for reads and writes of `len` bytes.
    let bytes = unsafe { zr::slice_from_raw_parts_mut(cmdline.cast::<u8>(), len) };
    let cmdline = core::str::from_utf8_mut(bytes).expect("kernel command line is not valid UTF-8");
    opts.set(cmdline, &mut KprintWriter);
}

/// Calls `f` with the name and value of each whitespace-separated word of a
/// kernel command line in order: a word is either "name=value" or just
/// "name", for which the value is empty.
pub(crate) fn for_each_word(cmdline: &mut str, f: &mut dyn FnMut(&str, &mut str)) {
    const WHITESPACE: [char; 5] = [' ', '\n', '\r', '\t', '\0'];

    let mut rest = cmdline;
    while let Some(start) = rest.find(|c| !WHITESPACE.contains(&c)) {
        let (_, from_word) = mem::take(&mut rest).split_at_mut(start);
        let end = from_word.find(WHITESPACE).unwrap_or(from_word.len());
        let (word, after_word) = from_word.split_at_mut(end);
        rest = after_word;
        match word.find('=') {
            Some(eq) => {
                let (name, value) = word.split_at_mut(eq);
                f(name, &mut value[1..]);
            }
            None => f(word, Default::default()),
        }
    }
}

/// Sets the option of the given name to the given value as parsed, which
/// redacts the value if the type of the option calls for that. If the value
/// does not parse, the option is set to the given default and a complaint is
/// made.
pub(crate) fn set_option<T: OptionType>(
    option: &mut T,
    default: T,
    name: &str,
    value: &mut str,
    complain: &mut dyn fmt::Write,
) {
    if option.parse(value) {
        return;
    }
    *option = default;
    let _ = writeln!(
        complain,
        "WARN: Kernel ignored unparsable value of option '{name}': expected {}",
        fmt::from_fn(T::syntax)
    );
}

/// Complains about a word of the kernel command line that names no option,
/// provided that it looks to have been meant for the kernel. Its name is not
/// repeated if it is longer than that of any option: only its length is.
pub(crate) fn complain_unrecognized(
    name: &str,
    max_name_len: usize,
    complain: &mut dyn fmt::Write,
) {
    use fmt::Write as _;

    if !name.starts_with("kernel") {
        return;
    }
    if name.len() > max_name_len {
        let _ = writeln!(
            complain,
            "NOTE: Unrecognized kernel option {} characters long (max {max_name_len})",
            name.len()
        );
        return;
    }
    // Only printable ASCII comes through as is.
    let sanitized = fmt::from_fn(|f| {
        name.bytes().try_for_each(|byte| {
            f.write_char(if byte.is_ascii_graphic() { byte.into() } else { '.' })
        })
    });
    let _ = writeln!(complain, "WARN: Kernel ignored unrecognized option '{sanitized}'");
}

#[cfg(test)]
mod tests {
    use boot_options_macro::option_enum;

    #[cfg(feature = "serde")]
    use serde_json::{Value, json};

    use super::*;

    #[option_enum]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum TestEnum {
        #[default]
        #[value("default")]
        Default,

        #[value("value1")]
        Value1,
    }

    /// A stand-in for `BootOptions`, with options that exist only to test
    /// what `#[boot_options]` generates.
    #[boot_options]
    pub struct TestBootOptions {
        /// An `AutoOr<u32>` option.
        #[option("test.option.auto-or-uint32")]
        pub test_auto_or_uint32: AutoOr<u32>,

        /// A `bool` option.
        #[option("test.option.bool")]
        pub test_bool: bool,

        /// An enum option.
        #[option("test.option.enum", default = TestEnum::Value1)]
        pub test_enum: TestEnum,

        /// A `SmallString` option,
        /// documented across lines.
        #[option("test.option.smallstring", default = SmallString::new("test-default-value"))]
        pub test_smallstring: SmallString,

        /// A `u32` option.
        #[option("test.option.uint32", default = 123)]
        pub test_uint32: u32,

        /// A `u64` option.
        #[option("test.option.uint64")]
        pub test_uint64: u64,

        /// An arm64 option.
        #[cfg(target_arch = "aarch64")]
        #[option("test.arm64.option", default = true)]
        pub arm64_test_option: bool,

        /// A riscv64 option.
        #[cfg(target_arch = "riscv64")]
        #[option("test.riscv64.option", default = true)]
        pub riscv64_test_option: bool,

        /// An x86 option.
        #[cfg(target_arch = "x86_64")]
        #[option("test.x86.option", default = true)]
        pub x86_test_option: bool,
    }

    #[test]
    fn defaults() {
        let options = TestBootOptions::new();
        assert_eq!(options.test_auto_or_uint32, AutoOr::None);
        assert!(!options.test_bool);
        assert_eq!(options.test_enum, TestEnum::Value1);
        assert_eq!(options.test_smallstring.to_str(), Ok("test-default-value"));
        assert_eq!(options.test_uint32, 123);
        assert_eq!(options.test_uint64, 0);
        #[cfg(target_arch = "aarch64")]
        assert!(options.arm64_test_option);
        #[cfg(target_arch = "riscv64")]
        assert!(options.riscv64_test_option);
        #[cfg(target_arch = "x86_64")]
        assert!(options.x86_test_option);
    }

    #[test]
    fn name_constants() {
        assert_eq!(TestBootOptions::TEST_AUTO_OR_UINT32_NAME, "test.option.auto-or-uint32");
        assert_eq!(TestBootOptions::TEST_BOOL_NAME, "test.option.bool");
        assert_eq!(TestBootOptions::TEST_ENUM_NAME, "test.option.enum");
        assert_eq!(TestBootOptions::TEST_SMALLSTRING_NAME, "test.option.smallstring");
        assert_eq!(TestBootOptions::TEST_UINT32_NAME, "test.option.uint32");
        assert_eq!(TestBootOptions::TEST_UINT64_NAME, "test.option.uint64");

        // The name of an option is defined whichever architecture it is
        // specific to.
        assert_eq!(TestBootOptions::ARM64_TEST_OPTION_NAME, "test.arm64.option");
        assert_eq!(TestBootOptions::RISCV64_TEST_OPTION_NAME, "test.riscv64.option");
        assert_eq!(TestBootOptions::X86_TEST_OPTION_NAME, "test.x86.option");
    }

    #[test]
    fn for_each_option() {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "riscv64") {
            "riscv64"
        } else {
            "x86"
        };
        let arch_option = format!("test.{arch}.option=true (default true)");

        let mut options = TestBootOptions::new();
        options.test_bool = true;
        options.test_uint32 = 12;

        // Just the options that apply to the current architecture are
        // visited, in order.
        let mut visited = Vec::new();
        options.for_each_option(&mut |name, value, default| {
            visited.push(format!("{name}={value} (default {default})"));
        });
        assert_eq!(
            visited,
            [
                "test.option.auto-or-uint32=auto (default auto)",
                "test.option.bool=true (default false)",
                "test.option.enum=value1 (default value1)",
                "test.option.smallstring=test-default-value (default test-default-value)",
                "test.option.uint32=0xc (default 0x7b)",
                "test.option.uint64=0 (default 0)",
                arch_option.as_str(),
            ]
        );
    }

    /// Returns the name and value of each word of the given command line.
    fn words(cmdline: &str) -> Vec<[String; 2]> {
        let mut words = Vec::new();
        for_each_word(&mut String::from(cmdline), &mut |name, value| {
            words.push([name.to_owned(), value.to_owned()]);
        });
        words
    }

    #[test]
    fn for_each_word_splits_on_whitespace() {
        assert!(words("").is_empty());
        assert!(words(" \n\r\t\0").is_empty());
        assert_eq!(words("a=1"), [["a", "1"]]);
        assert_eq!(
            words("a=1 b=2\nc=3\rd=4\te=5\0f=6"),
            [["a", "1"], ["b", "2"], ["c", "3"], ["d", "4"], ["e", "5"], ["f", "6"]]
        );
        assert_eq!(words("  a=1 \t\n b=2\0\0"), [["a", "1"], ["b", "2"]]);
    }

    #[test]
    fn for_each_word_splits_names_from_values() {
        // Only the first '=' separates the two, either of which may be empty.
        assert_eq!(
            words("a a= a=b a=b=c =b = =="),
            [["a", ""], ["a", ""], ["a", "b"], ["a", "b=c"], ["", "b"], ["", ""], ["", "="]]
        );
    }

    #[test]
    fn for_each_word_gives_values_in_place() {
        let mut cmdline = String::from("a=b c  d=e=f");
        for_each_word(&mut cmdline, &mut |_, value| value.make_ascii_uppercase());
        assert_eq!(cmdline, "a=B c  d=E=F");
    }

    /// Returns the options set from the given command line along with the
    /// complaints made and the command line as it was left.
    fn set(cmdline: &str) -> (TestBootOptions, String, String) {
        let mut options = TestBootOptions::new();
        let mut cmdline = String::from(cmdline);
        let mut complaints = String::new();
        options.set(&mut cmdline, &mut complaints);
        (options, complaints, cmdline)
    }

    #[test]
    fn set_sets_options() {
        let (options, complaints, _) = set("test.option.uint32=0x10 test.option.bool \
             test.option.enum=default\ttest.option.smallstring=a=b\n\
             test.option.auto-or-uint32=7\r\0  test.option.uint64=8");
        assert_eq!(options.test_uint32, 0x10);
        assert!(options.test_bool);
        assert_eq!(options.test_enum, TestEnum::Default);
        // Only the first '=' separates the name from the value.
        assert_eq!(options.test_smallstring.to_str(), Ok("a=b"));
        assert_eq!(options.test_auto_or_uint32, AutoOr::Some(7));
        assert_eq!(options.test_uint64, 8);
        assert_eq!(complaints, "");
    }

    #[test]
    fn set_of_nothing_leaves_defaults() {
        for cmdline in ["", " ", "\n\t \r\0"] {
            let (options, complaints, _) = set(cmdline);
            assert_eq!(options.test_uint32, 123);
            assert_eq!(options.test_enum, TestEnum::Value1);
            assert_eq!(complaints, "");
        }
    }

    #[test]
    fn set_later_words_supersede_earlier_ones() {
        let (options, complaints, _) =
            set("test.option.uint32=1 test.option.bool test.option.uint32=2");
        assert_eq!(options.test_uint32, 2);
        assert!(options.test_bool);
        assert_eq!(complaints, "");

        // The same goes for separate command lines.
        let mut options = TestBootOptions::new();
        let mut complaints = String::new();
        options.set(&mut String::from("test.option.uint32=1 test.option.bool"), &mut complaints);
        options.set(&mut String::from("test.option.bool=false"), &mut complaints);
        assert_eq!(options.test_uint32, 1);
        assert!(!options.test_bool);
        assert_eq!(complaints, "");
    }

    #[test]
    fn set_resets_unparsable_values_to_defaults() {
        let (options, complaints, _) = set("test.option.uint32=1 test.option.uint32=one \
             test.option.enum=default test.option.enum=value2 test.option.uint64");
        assert_eq!(options.test_uint32, 123);
        assert_eq!(options.test_enum, TestEnum::Value1);
        assert_eq!(options.test_uint64, 0);
        assert_eq!(
            complaints,
            "WARN: Kernel ignored unparsable value of option 'test.option.uint32': \
             expected <u32>\n\
             WARN: Kernel ignored unparsable value of option 'test.option.enum': \
             expected [default | value1]\n\
             WARN: Kernel ignored unparsable value of option 'test.option.uint64': \
             expected <u64>\n"
        );
    }

    #[test]
    fn set_complains_about_unrecognized_kernel_options() {
        let (options, complaints, _) =
            set("kernel.nope=1 other.nope kernel.\u{7f}\u{e9} test.option.bool =value");
        assert!(options.test_bool);
        assert_eq!(
            complaints,
            "WARN: Kernel ignored unrecognized option 'kernel.nope'\n\
             WARN: Kernel ignored unrecognized option 'kernel....'\n"
        );

        // A name longer than that of any option is not repeated, whether or
        // not there is a value.
        let longest = TestBootOptions::TEST_AUTO_OR_UINT32_NAME.len();
        let fits = format!("kernel.{}", "x".repeat(longest - 7));
        let (_, complaints, _) = set(&format!("{fits} {fits}y=1 {fits}yz"));
        assert_eq!(
            complaints,
            format!(
                "WARN: Kernel ignored unrecognized option '{fits}'\n\
                 NOTE: Unrecognized kernel option {} characters long (max {longest})\n\
                 NOTE: Unrecognized kernel option {} characters long (max {longest})\n",
                longest + 1,
                longest + 2
            )
        );
    }

    #[test]
    fn set_leaves_command_line_as_is() {
        let cmdline = "test.option.uint32=0x10  test.option.bool\tkernel.nope=1";
        let (_, _, after) = set(cmdline);
        assert_eq!(after, cmdline);
    }

    #[test]
    fn set_redacts_values() {
        let mut options = BootOptions::new();
        let mut complaints = String::new();

        let mut cmdline = String::from("aslr.disable kernel.entropy-mixin=abc123 kernel.shell");
        options.set(&mut cmdline, &mut complaints);
        assert_eq!(cmdline, "aslr.disable kernel.entropy-mixin=xxxxxx kernel.shell");
        let mut expected = RedactedHex::DEFAULT;
        assert!(expected.parse(&mut String::from("abc123")));
        assert_eq!(options.entropy_mixin, expected);
        assert_eq!(complaints, "");

        // A value that does not parse is left as is, with the option reset
        // to its default.
        let mut cmdline = String::from("kernel.entropy-mixin=nothex");
        options.set(&mut cmdline, &mut complaints);
        assert_eq!(cmdline, "kernel.entropy-mixin=nothex");
        assert_eq!(options.entropy_mixin, RedactedHex::DEFAULT);
        assert_eq!(
            complaints,
            "WARN: Kernel ignored unparsable value of option 'kernel.entropy-mixin': \
             expected <hexadecimal>\n"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serialization() {
        /// Returns the expected serialization of the option specific to the
        /// given architecture, which has a value only if that is the current
        /// one.
        fn arch_option(arch: &str, documentation: &str, current: bool) -> Value {
            let mut option = json!({
                "name": format!("test.{arch}.option"),
                "arch": arch,
                "syntax": "<bool>",
                "documentation": documentation,
                "default": "true",
            });
            if current {
                option["value"] = json!("false");
            }
            option
        }

        let mut options = TestBootOptions::new();
        options.test_bool = true;
        options.test_uint32 = 12;
        #[cfg(target_arch = "aarch64")]
        {
            options.arm64_test_option = false;
        }
        #[cfg(target_arch = "riscv64")]
        {
            options.riscv64_test_option = false;
        }
        #[cfg(target_arch = "x86_64")]
        {
            options.x86_test_option = false;
        }

        let expected = json!([
            {
                "name": "test.option.auto-or-uint32",
                "syntax": "[auto | <u32>]",
                "documentation": "An `AutoOr<u32>` option.",
                "default": "auto",
                "value": "auto",
            },
            {
                "name": "test.option.bool",
                "syntax": "<bool>",
                "documentation": "A `bool` option.",
                "default": "false",
                "value": "true",
            },
            {
                "name": "test.option.enum",
                "syntax": "[default | value1]",
                "documentation": "An enum option.",
                "default": "value1",
                "value": "value1",
            },
            {
                "name": "test.option.smallstring",
                "syntax": "<string>",
                "documentation": "A `SmallString` option,\ndocumented across lines.",
                "default": "test-default-value",
                "value": "test-default-value",
            },
            {
                "name": "test.option.uint32",
                "syntax": "<u32>",
                "documentation": "A `u32` option.",
                "default": "0x7b",
                "value": "0xc",
            },
            {
                "name": "test.option.uint64",
                "syntax": "<u64>",
                "documentation": "A `u64` option.",
                "default": "0",
                "value": "0",
            },
            arch_option("arm64", "An arm64 option.", cfg!(target_arch = "aarch64")),
            arch_option("riscv64", "A riscv64 option.", cfg!(target_arch = "riscv64")),
            arch_option("x86", "An x86 option.", cfg!(target_arch = "x86_64")),
        ]);
        assert_eq!(serde_json::to_value(options).unwrap(), expected);
    }

    /// Covers the option types that `TestBootOptions` does not.
    #[cfg(feature = "serde")]
    #[test]
    fn serialization_of_defaults() {
        let serialized = serde_json::to_value(BootOptions::new()).unwrap();
        let options = serialized.as_array().unwrap();
        let option = |name: &str| {
            options.iter().find(|option| option["name"] == name).expect("a serialized option")
        };

        // `RedactedHex`.
        let entropy_mixin = option("kernel.entropy-mixin");
        assert_eq!(entropy_mixin["syntax"], "<hexadecimal>");
        assert_eq!(entropy_mixin["default"], "");
        assert_eq!(entropy_mixin["value"], "");
        assert!(entropy_mixin.get("arch").is_none());

        // `stdbind::Optional<RamReservation>`.
        let ram_reserve = option("kernel.test.ram.reserve");
        assert_eq!(ram_reserve["syntax"], "[<size> | <size>,<address>]");
        assert_eq!(ram_reserve["default"], "");
        assert_eq!(ram_reserve["value"], "");

        // `uart::all::Config`.
        assert_eq!(option("kernel.serial")["default"], "none");
        assert_eq!(option("kernel.serial")["value"], "none");

        // An enum specific to an architecture, which has a value only on it.
        let wallclock = option("kernel.x86.wallclock");
        assert_eq!(wallclock["arch"], "x86");
        assert_eq!(wallclock["syntax"], "[auto | tsc | pit | hpet]");
        assert_eq!(wallclock["default"], "auto");
        assert_eq!(wallclock.get("value").is_some(), cfg!(target_arch = "x86_64"));
    }
}
