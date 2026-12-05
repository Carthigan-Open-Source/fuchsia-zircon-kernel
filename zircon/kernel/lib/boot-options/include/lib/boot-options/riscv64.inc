// Copyright 2023 The Fuchsia Authors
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
// These are the riscv64-specific boot options.

DEFINE_OPTION("kernel.riscv64.enable-asid", bool, riscv64_enable_asid, {true})

DEFINE_OPTION("kernel.riscv64.phys.mmu", bool, riscv64_phys_mmu, {true})
