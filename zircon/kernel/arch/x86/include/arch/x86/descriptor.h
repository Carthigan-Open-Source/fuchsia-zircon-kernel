// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2009 Corey Tabaka
// Copyright (c) 2014 Intel Corporation
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_DESCRIPTOR_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_DESCRIPTOR_H_

// Kernel 64-bit code segment selector, used by assembly. This must match the GDT layout in
// gdt.S.
#define CODE_64_SELECTOR 0x10

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_DESCRIPTOR_H_
