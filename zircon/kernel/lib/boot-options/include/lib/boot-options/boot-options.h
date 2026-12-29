// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_
#define ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_

#include <lib/stdbind/optional.h>
#include <lib/uart/all.h>

#include <cstddef>
#include <cstdint>
#include <optional>
#include <string_view>

#include "types.h"

// Intentionally left incomplete. Instances are owned and laid out by Rust
// (//zircon/kernel/lib/boot-options/src/lib.rs); C++ accesses the global
// instance via `rust_boot_options_get()` / `rust_boot_options_get_mut()` and
// individual fields via `rust_boot_options_*()`.
struct BootOptions;

extern "C" {
// Returns the only instance of BootOptions that is expected to live outside of
// test code. It is defined by the Rust `boot_options` crate
// (//zircon/kernel/lib/boot-options/src/ffi.rs), and where it lives is a
// link-time matter of the environment:
//
//  * In phys, the phys runtime provides constant-initialized static storage.
//    The instance holds default values until the options are parsed, and is
//    filled via `rust_boot_options_get_mut()`.
//
//  * In the kernel proper, the instance is the one physboot handed off via
//    kBootConstants; it is only ever read.
//
// Either way it is always valid and always returns the same address. Elsewhere
// (e.g., userland and host code) there is no global instance at all and this
// is not to be called.
[[gnu::const]] const BootOptions* rust_boot_options_get();

// Returns the same object as `rust_boot_options_get()`, for direct mutation.
// It is only to be called where the storage provided is mutable (i.e., in
// phys). Rust code must not use a reference that it obtained from the crate's
// `BootOptions::get()` beforehand once the object is modified through this.
[[gnu::const]] BootOptions* rust_boot_options_get_mut();

// Splits the UTF-8 command line into words and parses each one as an option,
// updating the corresponding member in `*opts`. When `len > 0`, `cmdline` must
// point to `len` readable and writable bytes that do not overlap `*opts`. Only
// callable where the Rust `boot-options` crate is linked (i.e., in the kernel
// and phys).
void rust_boot_options_set(BootOptions* opts, char* cmdline, size_t len);

// Layout and copy helpers for opaque BootOptions allocation from C++.
[[gnu::const]] size_t rust_boot_options_size();
[[gnu::const]] size_t rust_boot_options_align();
BootOptions* rust_boot_options_copy(void* dst, const BootOptions* src);

// Field accessors defined in //zircon/kernel/lib/boot-options/src/ffi.rs
// for the subset of fields accessed by C++ phys code and tests.
[[gnu::pure]] bool rust_boot_options_bypass_debuglog(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_cprng_seed_require_cmdline(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_debug_boot_spin(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_enable_virtual_heap(const BootOptions* opts);
[[gnu::const]] const RedactedHex* rust_boot_options_entropy_mixin(const BootOptions* opts);
[[gnu::pure]] uint64_t rust_boot_options_heap_max_size_mb(const BootOptions* opts);
[[gnu::pure]] uint64_t rust_boot_options_memory_limit_mb(const BootOptions* opts);
[[gnu::pure]] uint32_t rust_boot_options_phys_backtrace_max(const BootOptions* opts);
[[gnu::pure]] uint32_t rust_boot_options_phys_print_stack_max(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_phys_verbose(const BootOptions* opts);
[[gnu::const]] const SmallString* rust_boot_options_select(const BootOptions* opts);
[[gnu::const]] const uart::all::Config<>* rust_boot_options_serial(const BootOptions* opts);
[[gnu::const]] const SmallString* rust_boot_options_userboot(const BootOptions* opts);
#ifdef __aarch64__
[[gnu::pure]] Arm64AlternateVbar rust_boot_options_arm64_alternate_vbar(const BootOptions* opts);
[[gnu::pure]] Arm64Atomics rust_boot_options_arm64_atomics(const BootOptions* opts);
[[gnu::pure]] bool rust_boot_options_arm64_phys_mmu(const BootOptions* opts);
[[gnu::pure]] Arm64PhysPsciReset rust_boot_options_arm64_phys_psci_reset(const BootOptions* opts);
#endif
#ifdef __riscv
[[gnu::pure]] bool rust_boot_options_riscv64_phys_mmu(const BootOptions* opts);
#endif
#ifdef __x86_64__
[[gnu::pure]] bool rust_boot_options_x86_disable_spec_mitigations(const BootOptions* opts);
#endif

#ifndef _KERNEL
// Mutable field accessors are only defined where the storage provided is
// mutable (i.e., in phys).
[[gnu::const]] RedactedHex* rust_boot_options_entropy_mixin_mut(BootOptions* opts);
[[gnu::const]] uart::all::Config<>* rust_boot_options_serial_mut(BootOptions* opts);
[[gnu::const]] stdbind::optional<RamReservation>* rust_boot_options_test_ram_reserve_mut(
    BootOptions* opts);
#endif
}

// Parse a string to an integer in C syntax.
std::optional<int64_t> BootOptionsParseInt(std::string_view value,
                                           std::string_view* rest = nullptr);

#endif  // ZIRCON_KERNEL_LIB_BOOT_OPTIONS_INCLUDE_LIB_BOOT_OPTIONS_BOOT_OPTIONS_H_
