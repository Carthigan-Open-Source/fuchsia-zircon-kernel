// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![no_std]
#![no_main]
// TODO(https://fxbug.dev/539292628): Allow dead code during the initial Rust
// conversion process.
#![allow(dead_code)]
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::new_without_default)]
#![allow(internal_features)]
#![feature(atomic_volatile)]
#![feature(cfg_sanitize)]
#![cfg_attr(sancov, feature(core_intrinsics))]
// TODO(https://fxbug.dev/581987928): Remove once compiler options can control atomic coverage
// counter updates.
#![feature(coverage_attribute)]
// `AtomicU128` (and so this library feature) only exists on targets with 16-byte atomics.
#![cfg_attr(target_has_atomic = "128", feature(integer_atomics))]
#![feature(link_llvm_intrinsics)]
#![feature(sanitize)]

// `libarch` uses `output_prefix_override` (`libarch.rlib`), so resolve its
// `--extern` path in `cstore` before submodules load transitive dependents.
use libarch as _;

#[allow(unused_imports)]
#[macro_use(assert, assert_eq, assert_ne, debug_assert, debug_assert_eq, debug_assert_ne)]
extern crate zr;

// Submodules in the kernel crate:

#[path = "arch/src/mod.rs"]
pub mod arch_rs;

#[path = "dev/hw_rng/hw_rng.rs"]
pub mod hw_rng;

#[path = "dev/init.rs"]
pub mod dev_init;

#[path = "dev/interrupt/interrupt.rs"]
pub mod dev_interrupt;

#[path = "dev/iommu/mod.rs"]
pub mod iommu;

#[path = "dev/pdev/hw_watchdog/watchdog.rs"]
pub mod pdev_watchdog;

#[path = "dev/pdev/power/power.rs"]
pub mod pdev_power;

#[path = "hypervisor/mod.rs"]
pub mod hypervisor;

#[path = "kernel/mod.rs"]
pub mod kernel;

#[path = "lib/backtrace/src/mod.rs"]
pub mod backtrace;

#[path = "lib/btree/src/mod.rs"]
pub mod btree;

#[path = "lib/cbuf/src/mod.rs"]
pub mod cbuf;

#[cfg(console_enabled)]
#[path = "lib/console/mod.rs"]
pub mod console;

#[cfg(not(console_enabled))]
use console_env as _;

#[path = "lib/control-region/control_region.rs"]
pub mod control_region;

#[path = "lib/counters/src/lib.rs"]
pub mod counters;

#[path = "lib/crashlog/src/crashlog.rs"]
pub mod crashlog;

#[path = "lib/crypto/mod.rs"]
pub mod crypto;

#[path = "lib/debuglog/debuglog.rs"]
pub mod debuglog_rs;

#[path = "lib/fbl/gparena.rs"]
pub mod gparena;

#[path = "lib/flow-id/src/lib.rs"]
pub mod flow_id;

#[path = "lib/instrumentation/mod.rs"]
pub mod instrumentation;

#[path = "lib/io/console.rs"]
pub mod io;

#[path = "lib/jtrace/jtrace.rs"]
pub mod jtrace;

#[path = "lib/kconcurrent/src/mod.rs"]
pub mod kconcurrent;

#[path = "lib/ksync/mod.rs"]
pub mod ksync_kernel;

#[path = "lib/ktrace/src/mod.rs"]
pub mod ktrace;

#[cfg(with_lock_dep)]
#[path = "lib/lockdep/lock_dep.rs"]
pub mod lockdep_rs;

#[path = "lib/lockup_detector/lockup_detector.rs"]
pub mod lockup_detector;

#[path = "lib/mmu_rcu/src/mod.rs"]
pub mod mmu_rcu;

#[path = "lib/object_cache/src/lib.rs"]
pub mod object_cache;

#[path = "lib/page-map/src/lib.rs"]
pub mod page_map;

#[path = "lib/page_cache/page_cache.rs"]
pub mod page_cache;

#[path = "lib/percpu_writer/allocator.rs"]
pub mod percpu_writer;

#[path = "lib/persistent-debuglog/persistent_debuglog.rs"]
pub mod persistent_debuglog_rs;

#[path = "lib/power-management/mod.rs"]
pub mod power_management;

#[path = "lib/root_resource_filter/src/mod.rs"]
pub mod root_resource_filter;

#[path = "lib/stall/src/mod.rs"]
pub mod stall;

#[path = "lib/suspend_wakeup_timer/suspend_wakeup_timer.rs"]
pub mod suspend_wakeup_timer;

#[path = "lib/syscalls/mod.rs"]
pub mod syscalls_rs;

#[path = "lib/thread-stack/src/mod.rs"]
pub mod thread_stack;

#[path = "lib/thread_sampler/thread_sampler.rs"]
pub mod thread_sampler;

#[path = "lib/topology/src/mod.rs"]
pub mod topology;

#[path = "lib/user_copy/src/mod.rs"]
pub mod user_copy;

#[path = "lib/userabi/userabi.rs"]
pub mod userabi;

#[path = "lib/virtual_alloc/virtual_alloc.rs"]
pub mod virtual_alloc;

#[path = "lib/wake-vector/wake_vector.rs"]
pub mod wake_vector;

#[path = "object/object.rs"]
pub mod object;

#[path = "platform/platform.rs"]
pub mod platform_rs;

#[path = "top/mod.rs"]
pub mod top;

#[path = "top/rust_panic.rs"]
pub mod rust_panic;

#[path = "vm/mod.rs"]
pub mod vm;

#[path = "../third_party/lib/jitterentropy/jitterentropy.rs"]
pub mod jitterentropy;

// Target/board-specific modules:

#[cfg(target_arch = "x86_64")]
#[path = "platform/pc/mod.rs"]
pub mod platform_pc;

#[cfg(target_arch = "aarch64")]
#[path = "platform/generic-arm/mod.rs"]
pub mod generic_arm;

#[cfg(target_arch = "riscv64")]
#[path = "platform/generic-riscv64/src/mod.rs"]
pub mod generic_riscv64;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
#[path = "dev/pdev/interrupt/interrupt.rs"]
pub mod pdev_interrupt;

#[cfg(target_arch = "aarch64")]
#[path = "dev/hdcp/amlogic_s912/hdcp.rs"]
pub mod amlogic_s912_hdcp;

#[cfg(target_arch = "aarch64")]
#[path = "dev/hw_rng/amlogic_rng/amlogic_rng.rs"]
pub mod amlogic_rng;

#[cfg(target_arch = "aarch64")]
#[path = "dev/hw_rng/qcom_rng/qcom_rng.rs"]
pub mod qcom_rng;

#[cfg(target_arch = "x86_64")]
#[path = "dev/hw_rng/intel_rng/intel_rng.rs"]
pub mod intel_rng;

#[cfg(target_arch = "aarch64")]
#[path = "dev/hw_watchdog/generic32/generic32.rs"]
pub mod generic32;

#[cfg(target_arch = "riscv64")]
#[path = "dev/interrupt/plic/plic.rs"]
pub mod plic;

#[cfg(target_arch = "aarch64")]
#[path = "dev/interrupt/gic/common/gic_common.rs"]
pub mod gic_common;

#[cfg(target_arch = "aarch64")]
#[path = "dev/interrupt/gic/v2/arm_gicv2.rs"]
pub mod arm_gicv2;

#[cfg(target_arch = "aarch64")]
#[path = "dev/interrupt/gic/v3/arm_gicv3.rs"]
pub mod arm_gicv3;

#[cfg(target_arch = "aarch64")]
#[path = "dev/iommu/arm_smmu/mod.rs"]
pub mod arm_smmu;

#[cfg(target_arch = "aarch64")]
#[path = "dev/power/iris/iris.rs"]
pub mod power_iris;

#[cfg(target_arch = "aarch64")]
#[path = "dev/power/moonflower/moonflower.rs"]
pub mod power_moonflower;

#[cfg(target_arch = "aarch64")]
#[path = "dev/power/motmot/motmot.rs"]
pub mod power_motmot;

#[cfg(target_arch = "aarch64")]
#[path = "dev/psci/psci.rs"]
pub mod psci;

#[cfg(target_arch = "aarch64")]
#[path = "dev/timer/arm_generic/arm_generic_timer.rs"]
pub mod arm_generic_timer;

#[cfg(target_arch = "aarch64")]
#[path = "dev/timer/armv7_mmio_timer/armv7_mmio_timer.rs"]
pub mod armv7_mmio_timer;

#[cfg(target_arch = "aarch64")]
#[path = "dev/timer/sst/sst_timer.rs"]
pub mod sst_timer;

// Test modules:

#[cfg(all(console_enabled, ktest))]
#[path = "lib/boot-options/console.rs"]
pub mod boot_options_cli;

#[cfg(ktest)]
#[path = "lib/console/tests/mod.rs"]
pub mod console_tests_rust;

#[cfg(ktest)]
#[path = "lib/control-region/tests/kernel.rs"]
pub mod control_region_tests;

#[cfg(ktest)]
#[path = "lib/fbl/tests/kernel.rs"]
pub mod fbl_name_tests;

#[cfg(ktest)]
#[path = "lib/io/tests/io_tests.rs"]
pub mod io_tests;

#[cfg(ktest)]
#[path = "lib/libc/tests/string_file_tests.rs"]
pub mod string_file_tests_rust;

#[cfg(ktest)]
#[path = "lib/pow2_range_allocator/tests/kernel.rs"]
pub mod pow2_range_allocator_tests;

#[cfg(all(console_enabled, ktest))]
#[path = "debugcommands/debugcommands.rs"]
pub mod debugcommands;

#[cfg(all(console_enabled, ktest))]
#[path = "lib/unittest/console.rs"]
pub mod unittest_console;

#[cfg(ktest)]
#[path = "lib/unittest/user_memory.rs"]
pub mod user_memory;

#[cfg(ktest)]
#[path = "lib/user_copy/tests/kernel.rs"]
pub mod user_copy_rs_kernel_tests;

#[cfg(ktest)]
#[path = "vm/unittests/mod.rs"]
pub mod vm_unittests;

#[cfg(ktest)]
#[path = "../../src/lib/ksync/tests/kernel.rs"]
pub mod ksync_kernel_tests;

#[cfg(ktest)]
#[path = "tests/rustlang-support/test_mod.rs"]
pub mod test_mod;

#[cfg(all(console_enabled, ktest))]
#[path = "tests/tests.rs"]
pub mod kernel_tests;

// Force linking of extern crates that provide C entry points:
use init as _;
use relaxed_atomic as _;
#[cfg(ktest)]
use rust_libc_tests as _;
#[cfg(ktest)]
use trivial_tests as _;
