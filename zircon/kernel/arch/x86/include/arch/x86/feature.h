// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_FEATURE_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_FEATURE_H_

#include <assert.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <arch/x86.h>
#include <arch/x86/idle_states.h>

#define MAX_SUPPORTED_CPUID (0x17)
#define MAX_SUPPORTED_CPUID_HYP (0x40000001)
#define MAX_SUPPORTED_CPUID_EXT (0x80000021)

struct cpuid_leaf {
  uint32_t a;
  uint32_t b;
  uint32_t c;
  uint32_t d;
};

enum x86_cpuid_leaf_num {
  X86_CPUID_BASE = 0,
  X86_CPUID_MODEL_FEATURES = 0x1,
  X86_CPUID_CACHE_V1 = 0x2,
  X86_CPUID_CACHE_V2 = 0x4,
  X86_CPUID_MON = 0x5,
  X86_CPUID_THERMAL_AND_POWER = 0x6,
  X86_CPUID_EXTENDED_FEATURE_FLAGS = 0x7,
  X86_CPUID_PERFORMANCE_MONITORING = 0xa,
  X86_CPUID_TOPOLOGY = 0xb,
  X86_CPUID_XSAVE = 0xd,
  X86_CPUID_PT = 0x14,
  X86_CPUID_TSC = 0x15,

  X86_CPUID_HYP_BASE = 0x40000000,
  X86_CPUID_HYP_VENDOR = 0x40000000,
  X86_CPUID_KVM_FEATURES = 0x40000001,

  X86_CPUID_EXT_BASE = 0x80000000,
  X86_CPUID_BRAND = 0x80000002,
  X86_CPUID_AMD_TOPOLOGY = 0x8000001e,
};
static_assert(sizeof(x86_cpuid_leaf_num) == 4);

struct x86_cpuid_bit {
  enum x86_cpuid_leaf_num leaf_num;
  uint8_t word;
  uint8_t bit;
};

static_assert(sizeof(x86_cpuid_bit) == 8);

/* cpu vendors */
enum x86_vendor_list { X86_VENDOR_UNKNOWN, X86_VENDOR_INTEL, X86_VENDOR_AMD };

enum x86_microarch_list {
  X86_MICROARCH_UNKNOWN,
  X86_MICROARCH_INTEL_NEHALEM,
  X86_MICROARCH_INTEL_WESTMERE,
  X86_MICROARCH_INTEL_SANDY_BRIDGE,
  X86_MICROARCH_INTEL_IVY_BRIDGE,
  X86_MICROARCH_INTEL_BROADWELL,
  X86_MICROARCH_INTEL_HASWELL,
  X86_MICROARCH_INTEL_SKYLAKE,  // Skylake, Kaby Lake, Coffee Lake, Whiskey Lake, Amber Lake...
  X86_MICROARCH_INTEL_CANNONLAKE,
  X86_MICROARCH_INTEL_ICELAKE,
  X86_MICROARCH_INTEL_TIGERLAKE,
  X86_MICROARCH_INTEL_ALDERLAKE,
  X86_MICROARCH_INTEL_SILVERMONT,  // Silvermont, Airmont
  X86_MICROARCH_INTEL_GOLDMONT,    // Goldmont
  X86_MICROARCH_INTEL_GOLDMONT_PLUS,
  X86_MICROARCH_AMD_BULLDOZER,
  X86_MICROARCH_AMD_JAGUAR,
  X86_MICROARCH_AMD_ZEN,
};

/* returns 0 if unknown, otherwise value in Hz */
typedef uint64_t (*x86_get_timer_freq_func_t)();

/* attempt to reboot the system; may fail and simply return */
typedef void (*x86_reboot_system_func_t)();

/* attempt to set a reason flag and reboot the system; may fail and simply return */
typedef void (*x86_reboot_reason_func_t)(uint64_t reason);

/* Structure for supporting per-microarchitecture kernel configuration */
typedef struct {
  enum x86_microarch_list x86_microarch;
  x86_get_timer_freq_func_t get_apic_freq;
  x86_get_timer_freq_func_t get_tsc_freq;
  x86_reboot_system_func_t reboot_system;
  x86_reboot_reason_func_t reboot_reason;

  bool disable_c1e;

  // Whether the idle loop should prefer HLT to MWAIT.
  // TODO(https://fxbug.dev/42139534): Allow idle predictor/governor to drive this from a table
  bool idle_prefer_hlt;
  x86_idle_states_t idle_states;
} x86_microarch_config_t;

#ifdef KERNEL_RETPOLINE
constexpr bool kX86KernelRetpoline = true;
#else
constexpr bool kX86KernelRetpoline = false;
#endif
#ifdef X64_KERNEL_JCC_WORKAROUND
constexpr bool kX86KernelJccWorkaround = true;
#else
constexpr bool kX86KernelJccWorkaround = false;
#endif
#ifdef HARDEN_SLS
constexpr bool kX86HardenSls = true;
#else
constexpr bool kX86HardenSls = false;
#endif
#ifdef ZERO_CALL_USED_REGS
constexpr bool kX86ZeroCallUsedRegs = true;
#else
constexpr bool kX86ZeroCallUsedRegs = false;
#endif

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_FEATURE_H_
