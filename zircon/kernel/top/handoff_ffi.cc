// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/asm.h>
#include <lib/boot-options/boot-options.h>
#include <lib/thread-stack/abi.h>

#include <arch/kernel_aspace.h>
#include <kernel/ffi.h>
#include <phys/handoff/boot-constants.h>
#include <phys/handoff/handoff.h>
#include <phys/handoff/zircon-abi-spec.h>

// NOLINTNEXTLINE(bugprone-reserved-identifier)
extern arch::AsmLabel __text_start;  // Defined by the linker script.

// Declared in `<phys/handoff/zircon-abi-spec.h>` as `extern constinit const`
// inside `extern "C"`, so the compiler knows it needs to emit a real
// definition here to satisfy link-time references (from `-e`). Defining it as
// `constexpr` here still allows constant folding inside the kernel, though its
// members are only read by physboot and not by the kernel anyway.
extern "C" constexpr ZirconAbiSpec kZirconAbiSpec = {
    .machine_stack = kMachineStack,
#if __has_feature(shadow_call_stack)
    .shadow_call_stack = kShadowCallStack,
#endif
#if __has_feature(safe_stack)
    .unsafe_stack = kUnsafeStack,
#endif

    .boot_constants{kBootConstants},

    .kernel_aspace_base = KERNEL_ASPACE_BASE,
    .kernel_aspace_size = KERNEL_ASPACE_SIZE,

#if LK_DEBUGLEVEL >= 2
    // Without debug support, this stays nullptr and physboot will panic if the
    // `kernel.debug.boot-spin` boot option is used.
    .debug_boot_spin_ready{gDebugBootSpinReady},
#endif

    // This is just handy for physboot to be able to print out.
    .text_start{__text_start[0]},
};

const BootOptions* BootOptions::Get() { return kBootConstants.boot_options.get(); }

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const PhysVmar* cpp_phys_handoff_heap_vmar(const PhysHandoff& handoff) {
  return handoff.heap_vmar.has_value() ? &*handoff.heap_vmar : nullptr;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const crypto::EntropyPool* cpp_phys_handoff_entropy_pool() {
  return gPhysHandoff->entropy_pool.has_value() ? &*gPhysHandoff->entropy_pool : nullptr;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_phys_handoff_reset_entropy_pool() { gPhysHandoff->entropy_pool.reset(); }

}  // extern "C"
