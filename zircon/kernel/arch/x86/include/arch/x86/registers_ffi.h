// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/540178114): Remove once all C++ callers are ported to Rust.

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_FFI_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_FFI_H_

#include <stdio.h>
#include <zircon/compiler.h>

struct iframe_t;

__BEGIN_CDECLS

void rust_x86_print_frame(FILE* file, const struct iframe_t* iframe);

__END_CDECLS

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_REGISTERS_FFI_H_
