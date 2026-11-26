// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_UNITTESTS_TEST_HELPER_FFI_H_
#define ZIRCON_KERNEL_VM_UNITTESTS_TEST_HELPER_FFI_H_

#include <zircon/compiler.h>

#include <vm/page_source.h>

__BEGIN_CDECLS

// TODO(https://fxbug.dev/549878149): Remove this temporary FFI shim once PageProvider is ported
// to Rust.
PageProvider* cpp_create_stub_page_provider(bool trap_dirty, bool ignore_requests);

__END_CDECLS

#endif  // ZIRCON_KERNEL_VM_UNITTESTS_TEST_HELPER_FFI_H_
