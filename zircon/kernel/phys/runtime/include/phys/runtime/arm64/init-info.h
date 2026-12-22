// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_ARM64_INIT_INFO_H_
#define ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_ARM64_INIT_INFO_H_

// This is data that physboot et al might need from phys early start-up.
// It's initialized in physboot and then referred to by reference elsewhere.
struct ArchInitInfo {
  bool smccc_use_hvc = false;
  bool smccc_disabled = true;
  bool have_psci_features = false;
};

#endif  // ZIRCON_KERNEL_PHYS_RUNTIME_INCLUDE_PHYS_RUNTIME_ARM64_INIT_INFO_H_
