// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_LOCKUP_DETECTOR_INCLUDE_LIB_LOCKUP_DETECTOR_H_
#define ZIRCON_KERNEL_LIB_LOCKUP_DETECTOR_INCLUDE_LIB_LOCKUP_DETECTOR_H_

#include <zircon/compiler.h>

// Documentation for this library can be found in kernel/lib/lockup_detector/README.md.
//
// The lockup detector is implemented in Rust; see lockup_detector.rs in this library's directory.

extern "C" {

// Used to indicate the CPU is entering a critical section with name |name| where it might appear to
// be locked up.
//
// |name| must be a non-null NUL-terminated C string with static lifetime.
//
// Must be called with preemption disabled or interrupts disabled.
//
// Do not use directly.  Use |LOCKUP_BEGIN| macro instead.
void lockup_begin(const char* name) __NONNULL((1));

// Used to indicate the CPU has left a critical section.
//
// Must be called with preemption disabled or interrupts disabled.
//
// Do not use directly.  Use |LOCKUP_END| macro instead.
void lockup_end();

}  // extern "C"

#define LOCKUP_CRITICAL_SECTION_ENALBED 1

#if LOCKUP_CRITICAL_SECTION_ENALBED
#define LOCKUP_BEGIN(name) \
  do {                     \
    lockup_begin(name);    \
  } while (false)
#define LOCKUP_END() \
  do {               \
    lockup_end();    \
  } while (false)
#else
#define LOCKUP_BEGIN(name)
#define LOCKUP_END()
#endif

#endif  // ZIRCON_KERNEL_LIB_LOCKUP_DETECTOR_INCLUDE_LIB_LOCKUP_DETECTOR_H_
