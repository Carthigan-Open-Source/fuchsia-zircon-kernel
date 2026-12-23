// Copyright 2021 The Fuchsia Authors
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
// These are the arm64-specific boot options.

DEFINE_OPTION("kernel.arm64.alternate-vbar", Arm64AlternateVbar, arm64_alternate_vbar,
              {Arm64AlternateVbar::kAuto})

DEFINE_OPTION("kernel.arm64.atomics", Arm64Atomics, arm64_atomics, {Arm64Atomics::kAuto})

DEFINE_OPTION("kernel.arm64.debug.dap-rom-soc", SmallString, arm64_debug_dap_rom_soc, {""})

DEFINE_OPTION("kernel.arm64.disable_spec_mitigations", bool, arm64_disable_spec_mitigations,
              {false})

DEFINE_OPTION("kernel.arm64.enable-amu", bool, arm64_enable_amu, {false})

DEFINE_OPTION("kernel.arm64.enable-asid", bool, arm64_enable_asid, {true})

DEFINE_OPTION("kernel.arm64.enable-hw-af", bool, arm64_enable_hw_af, {true})

DEFINE_OPTION("kernel.arm64.event-stream.enable", bool, arm64_event_stream_enabled, {true})

DEFINE_OPTION("kernel.arm64.event-stream.freq-hz", uint32_t, arm64_event_stream_freq_hz, {10000})

DEFINE_OPTION("kernel.arm64.force-pct", bool, arm64_force_pct, {false})

DEFINE_OPTION("kernel.arm64.phys.mmu", bool, arm64_phys_mmu, {true})

DEFINE_OPTION("kernel.arm64.phys.psci-reset", Arm64PhysPsciReset, arm64_phys_psci_reset,
              {Arm64PhysPsciReset::kReboot})

DEFINE_OPTION("kernel.arm64.smccc-qcom", bool, arm64_smccc_qcom, {false})

DEFINE_OPTION("kernel.arm64.smmu-mode", SmallString, arm64_smmu_mode, {"disabled"})
