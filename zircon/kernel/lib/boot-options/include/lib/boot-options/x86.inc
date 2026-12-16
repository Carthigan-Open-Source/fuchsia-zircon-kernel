// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/576429247): Delete once the Rust `BootOptions` struct
// (//zircon/kernel/lib/boot-options/src/lib.rs) is the source of truth.
//
// This file is #include'd multiple times with the DEFINE_OPTION macro defined.
// See kernel/lib/boot-options/README.md for details.
//
// These are the x86-specific boot options.

DEFINE_OPTION("kernel.x86.disable_spec_mitigations", bool, x86_disable_spec_mitigations, {false})

DEFINE_OPTION("kernel.x86.enable_pcid", bool, x86_enable_pcid, {true})

DEFINE_OPTION("kernel.x86.hwp", bool, x86_hwp, {true})

DEFINE_OPTION("kernel.x86.hwp_policy", IntelHwpPolicy, x86_hwp_policy,
              {IntelHwpPolicy::kBiosSpecified})

DEFINE_OPTION("kernel.x86.md_clear_on_user_return", bool, x86_md_clear_on_user_return, {true})

DEFINE_OPTION("kernel.x86.spec_store_bypass_disable", bool, x86_spec_store_bypass_disable, {false})

DEFINE_OPTION("kernel.x86.turbo", bool, x86_turbo, {true})

DEFINE_OPTION("kernel.x86.wallclock", X86WallclockType, x86_wallclock,
              {X86WallclockType::kAutoDetect})
