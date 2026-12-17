// Copyright 2017 The Fuchsia Authors
// Copyright (c) 2014 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_PMM_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_PMM_H_

#include <zircon/compiler.h>

#include <vm/pmm_node.h>

__BEGIN_CDECLS

// Returns the global PmmNode. See Pmm::Node(). The returned PmmNode is not constructed until the
// Rust `pmm_node_init` LK init hook has run at LK_INIT_LEVEL_PLATFORM_EARLY - 1.
PmmNode* rust_pmm_node();

__END_CDECLS

// Pmm class exists purely to serve as a way to provide a public accessor of the global PmmNode,
// which is owned by Rust.
class Pmm {
 public:
  // Retrieve the global PmmNode. Must not be called before the Rust `pmm_node_init` LK init hook
  // has run, which happens just before platform_early_init().
  static PmmNode& Node() { return *rust_pmm_node(); }
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_PMM_H_
