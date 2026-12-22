// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2015 Intel Corporation
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_THREAD_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_THREAD_H_

// Whether `ArchThread` and the context switch ABI carry an unsafe stack pointer, validated at
// compile time in `//zircon/kernel/arch/x86/src/thread.rs`.
// NOLINTBEGIN(modernize-macro-to-enum)
#if __has_feature(safe_stack)
#define ARCH_THREAD_HAS_UNSAFE_SP 1
#else
#define ARCH_THREAD_HAS_UNSAFE_SP 0
#endif
// NOLINTEND(modernize-macro-to-enum)

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_ARCH_THREAD_H_
