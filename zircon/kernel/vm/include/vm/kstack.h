// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_KSTACK_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_KSTACK_H_

#include <kernel/ffi.h>

// KernelStack encapsulates a kernel stack.
//
// KernelStack is implemented in Rust (vm/kstack.rs), which shares this layout. C++ only embeds it
// in Thread for its size and alignment, and cannot construct, destroy or call it.
class KernelStack {
 public:
  KernelStack() = delete;
  ~KernelStack() = delete;

  // Disallow copy; disallow move.
  KernelStack(KernelStack&) = delete;
  KernelStack& operator=(KernelStack&) = delete;
  KernelStack(KernelStack&&) = delete;
  KernelStack& operator=(KernelStack&&) = delete;

 private:
  // Each Rust `Mapping` holds an `Option<RefPtr<VmAddressRegion>>`.
  using Mapping = OpaqueStorage<sizeof(void*), alignof(void*)>;

  [[maybe_unused]] Mapping main_map_;

#if __has_feature(safe_stack)
#ifndef __x86_64__
#error "SafeStack in kernel supported only for x86; use ShadowCallStack"
#endif
  [[maybe_unused]] Mapping unsafe_map_;
#endif

#if __has_feature(shadow_call_stack)
  [[maybe_unused]] Mapping shadow_call_map_;
#endif
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_KSTACK_H_
