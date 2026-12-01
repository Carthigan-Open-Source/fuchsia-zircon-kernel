// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-options/boot-options.h>

#include <phys/handoff/boot-constants.h>

// In the kernel proper, the global BootOptions instance is the one that
// physboot prepared in permanent hand-off data and pointed kBootConstants at
// before the kernel's first instruction.  So the pointer is always set.

const BootOptions& BootOptions::Get() { return *kBootConstants.boot_options; }
