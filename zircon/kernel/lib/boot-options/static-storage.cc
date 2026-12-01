// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-options/boot-options.h>

// This provides the storage for the global BootOptions instance in
// environments that own it outright (i.e., phys).  It is constant-initialized
// to the default values, so BootOptions::Get() is valid from the very first
// instruction.

namespace {

constinit BootOptions gBootOptions;

}  // namespace

const BootOptions& BootOptions::Get() { return gBootOptions; }

BootOptions& BootOptions::GetMut() { return gBootOptions; }
