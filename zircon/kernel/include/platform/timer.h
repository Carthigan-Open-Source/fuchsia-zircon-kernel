// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_PLATFORM_TIMER_H_
#define ZIRCON_KERNEL_INCLUDE_PLATFORM_TIMER_H_

#include <zircon/types.h>

// TODO(https://fxbug.dev/540178114): Remove these FFI declarations and C++ wrappers once remaining
// C++ callers are ported to Rust.
extern "C" {
zx_instant_mono_t rust_current_mono_time();
zx_instant_boot_t rust_current_boot_time();
zx_instant_mono_ticks_t rust_current_mono_ticks();
zx_instant_boot_ticks_t rust_current_boot_ticks();
zx_ticks_t rust_ticks_per_second();
}  // extern "C"

// Current monotonic time in nanoseconds.
inline zx_instant_mono_t current_mono_time() { return rust_current_mono_time(); }

// Current boot time in nanoseconds.
inline zx_instant_boot_t current_boot_time() { return rust_current_boot_time(); }

// The current monotonic time in ticks.
inline zx_instant_mono_ticks_t current_mono_ticks() { return rust_current_mono_ticks(); }

// The current boot time in ticks.
inline zx_instant_boot_ticks_t current_boot_ticks() { return rust_current_boot_ticks(); }

// High-precision timer ticks per second.
inline zx_ticks_t ticks_per_second() { return rust_ticks_per_second(); }

#endif  // ZIRCON_KERNEL_INCLUDE_PLATFORM_TIMER_H_
