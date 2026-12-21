// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_SPINLOCK_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_SPINLOCK_H_

#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>

#include <kernel/cpu.h>
#include <kernel/spin_tracing_config.h>
#include <kernel/spin_tracing_storage.h>
#include <ktl/atomic.h>
#include <lockdep/lockdep.h>

enum class SpinLockOptions : uint8_t {
  None = 0,

  // Enable integration with the lockup_detector to monitor spinlock critical sections.
  //
  // See //zircon/kernel/lib/lockup_detector/README.md.
  Monitored = (1 << 0),
};

// Layout-only mirror of the Rust `SpinLock` / `MonitoredSpinLock` in
// `//zircon/kernel/kernel/spinlock.rs` for C++ lockdep traits, `ksync` layout assertions, and
// Clang thread-safety capability annotations.
template <SpinLockOptions Options>
class TA_CAP("mutex") alignas(8) SpinLockBase
    : public spin_tracing::LockNameStorage<spin_tracing::LockType::kSpinlock,
                                           kSchedulerLockSpinTracingEnabled> {
 public:
  // kernel/spinlock.rs implements the SpinLock and MonitoredSpinLock instantiations.
  static_assert(Options == SpinLockOptions::None || Options == SpinLockOptions::Monitored,
                "unsupported SpinLockOptions combination");

  // This is a layout-only mirror; C++ cannot instantiate it. Leave the destructor defaulted so
  // `lockdep::Lock<SpinLock>` does not trigger `-Wdefaulted-function-deleted`.
  SpinLockBase() = delete;

  // SpinLocks cannot be copied or moved.
  SpinLockBase(const SpinLockBase& am) = delete;
  SpinLockBase& operator=(const SpinLockBase& am) = delete;
  SpinLockBase(SpinLockBase&& c) = delete;
  SpinLockBase& operator=(SpinLockBase&& c) = delete;

 private:
  // The lock word: the number of the holding CPU plus one, so that 0 means unheld.
  [[maybe_unused]] ktl::atomic<cpu_num_t> spinlock_;
};

using SpinLock = SpinLockBase<SpinLockOptions::None>;
using MonitoredSpinLock = SpinLockBase<SpinLockOptions::Monitored>;

// kernel/spinlock.rs asserts the same layout for its SpinLockBase.
static_assert(sizeof(ktl::atomic<cpu_num_t>) == sizeof(cpu_num_t));
static_assert(alignof(ktl::atomic<cpu_num_t>) == alignof(cpu_num_t));
static_assert(sizeof(SpinLock) == (kSchedulerLockSpinTracingEnabled ? 16 : 8));
static_assert(alignof(SpinLock) == 8);
static_assert(sizeof(MonitoredSpinLock) == sizeof(SpinLock));
static_assert(alignof(MonitoredSpinLock) == alignof(SpinLock));

// Configure lockdep to check irq-safety rules.
LOCK_DEP_TRAITS(SpinLock, lockdep::LockFlagsIrqSafe);
LOCK_DEP_TRAITS(MonitoredSpinLock, lockdep::LockFlagsIrqSafe);

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_SPINLOCK_H_
