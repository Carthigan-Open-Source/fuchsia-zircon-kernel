// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic guest `CPUID` leaf emulation.

use zx_status::Status;

use super::regs::set_low32;
use super::xcr::{GUEST_XCR0_MASK, compute_xsave_size};
use crate::arch_rs::x86::feature::{
    MAX_SUPPORTED_CPUID, MAX_SUPPORTED_CPUID_EXT, X86_FEATURE_ACPI, X86_FEATURE_ARCH_CAPABILITIES,
    X86_FEATURE_AVX512BITALG, X86_FEATURE_AVX512BW, X86_FEATURE_AVX512CD, X86_FEATURE_AVX512DQ,
    X86_FEATURE_AVX512ER, X86_FEATURE_AVX512F, X86_FEATURE_AVX512IFMA, X86_FEATURE_AVX512PF,
    X86_FEATURE_AVX512QFMA, X86_FEATURE_AVX512QVNNIW, X86_FEATURE_AVX512VBMI,
    X86_FEATURE_AVX512VBMI2, X86_FEATURE_AVX512VL, X86_FEATURE_AVX512VNNI, X86_FEATURE_AVX512VPDQ,
    X86_FEATURE_DTS, X86_FEATURE_HW_FEEDBACK, X86_FEATURE_HWP, X86_FEATURE_HWP_ACT,
    X86_FEATURE_HWP_NOT, X86_FEATURE_HWP_PREF, X86_FEATURE_HYPERVISOR, X86_FEATURE_IBRS_IBPB,
    X86_FEATURE_INVPCID, X86_FEATURE_L1D_FLUSH, X86_FEATURE_LA57, X86_FEATURE_MON,
    X86_FEATURE_PDCM, X86_FEATURE_PERF_BIAS, X86_FEATURE_PLN, X86_FEATURE_PT, X86_FEATURE_PTM,
    X86_FEATURE_SEP, X86_FEATURE_SSBD, X86_FEATURE_STIBP, X86_FEATURE_TM, X86_FEATURE_TM2,
    X86_FEATURE_TOPOLOGY_LOGICAL_PROCESSOR, X86_FEATURE_TOPOLOGY_SINGLE_PROCESSOR,
    X86_FEATURE_TSC_ADJUST, X86_FEATURE_TSC_DEADLINE, X86_FEATURE_TURBO, X86_FEATURE_TURBO_MAX,
    X86_FEATURE_VMX, X86_FEATURE_X2APIC, X86CpuidBit, X86CpuidLeafNum,
};
use crate::arch_rs::x86::pv::{KVM_FEATURE_CLOCK_SOURCE, KVM_FEATURE_CLOCK_SOURCE_OLD};
use crate::arch_rs::x86::registers::xsave_supported;

/// Precomputed hypervisor vendor ID registers (`"KVMKVMKVM\0\0\0"`) returned for CPUID leaf
/// `0x4000_0000`.
const HYP_VENDOR_ID_REGS: [u32; 3] =
    [u32::from_ne_bytes(*b"KVMK"), u32::from_ne_bytes(*b"VMKV"), u32::from_ne_bytes(*b"M\0\0\0")];

const KVM_FEATURE_NO_IO_DELAY: u64 = 1 << 1;

// CPUID leaves.
const X86_CPUID_BASE: u32 = X86CpuidLeafNum::Base as u32;
const X86_CPUID_MODEL_FEATURES: u32 = X86CpuidLeafNum::ModelFeatures as u32;
const X86_CPUID_MON: u32 = X86CpuidLeafNum::Mon as u32;
const X86_CPUID_THERMAL_AND_POWER: u32 = X86CpuidLeafNum::ThermalAndPower as u32;
const X86_CPUID_EXTENDED_FEATURE_FLAGS: u32 = X86CpuidLeafNum::ExtendedFeatureFlags as u32;
const X86_CPUID_PERFORMANCE_MONITORING: u32 = X86CpuidLeafNum::PerformanceMonitoring as u32;
const X86_CPUID_TOPOLOGY: u32 = X86CpuidLeafNum::Topology as u32;
const X86_CPUID_XSAVE: u32 = X86CpuidLeafNum::XSave as u32;
const X86_CPUID_HYP_VENDOR: u32 = X86CpuidLeafNum::HypVendor as u32;
const X86_CPUID_KVM_FEATURES: u32 = X86CpuidLeafNum::KvmFeatures as u32;
const X86_CPUID_EXT_BASE: u32 = X86CpuidLeafNum::ExtBase as u32;

/// Returns the CPUID feature bit `feature` as a `u32` mask (`1 << feature.bit`).
#[inline]
fn feature_mask(feature: X86CpuidBit) -> u32 {
    1 << feature.bit
}

/// Guest general-purpose registers read and written by `CPUID`.
pub(in super::super) struct CpuidRegs {
    pub(in super::super) rax: u64,
    pub(in super::super) rbx: u64,
    pub(in super::super) rcx: u64,
    pub(in super::super) rdx: u64,
}

/// Executes CPUID `leaf` with subleaf `subleaf`, storing the results in the low 32 bits of
/// `regs`.
fn cpuid_c(leaf: u32, subleaf: u32, regs: &mut CpuidRegs) {
    let result = core::arch::x86_64::__cpuid_count(leaf, subleaf);
    set_low32(&mut regs.rax, result.eax);
    set_low32(&mut regs.rbx, result.ebx);
    set_low32(&mut regs.rcx, result.ecx);
    set_low32(&mut regs.rdx, result.edx);
}

/// Executes CPUID `leaf`, storing the results in the low 32 bits of `regs`.
fn cpuid(leaf: u32, regs: &mut CpuidRegs) {
    let result = core::arch::x86_64::__cpuid(leaf);
    set_low32(&mut regs.rax, result.eax);
    set_low32(&mut regs.rbx, result.ebx);
    set_low32(&mut regs.rcx, result.ecx);
    set_low32(&mut regs.rdx, result.edx);
}

/// Emulates a guest `CPUID` instruction for standard, hypervisor, and extended leaves, updating
/// `regs` in place.
///
/// `apic_id` is the 0-based APIC ID of the VCPU (`vcpu_id - 1`), `guest_xcr0` is the guest's
/// `XCR0` value used to compute the active XSAVE area size in leaf `0xD` subleaf `0`, and
/// `invpcid_enabled` is evaluated lazily only for leaf `0x7` (`X86_CPUID_EXTENDED_FEATURE_FLAGS`)
/// so backends do not perform unnecessary VMCS/feature reads on other leaves.
#[inline]
pub(in super::super) fn emulate_cpuid(
    regs: &mut CpuidRegs,
    apic_id: u16,
    guest_xcr0: u64,
    invpcid_enabled: impl FnOnce() -> bool,
) -> Result<(), Status> {
    let leaf = regs.rax as u32;
    let subleaf = regs.rcx as u32;

    match leaf {
        X86_CPUID_BASE | X86_CPUID_EXT_BASE => {
            cpuid(leaf, regs);
            Ok(())
        }
        _ if (X86_CPUID_BASE + 1..=MAX_SUPPORTED_CPUID).contains(&leaf)
            || (X86_CPUID_EXT_BASE + 1..=MAX_SUPPORTED_CPUID_EXT).contains(&leaf) =>
        {
            cpuid_c(leaf, subleaf, regs);
            match leaf {
                X86_CPUID_MODEL_FEATURES => {
                    // Override the initial local APIC ID. From Vol 2, Table 3-8.
                    regs.rbx &= !(0xff_i32 << 24) as u64;
                    regs.rbx |= u64::from(apic_id) << 24;
                    // Enable the hypervisor bit.
                    regs.rcx |= u64::from(feature_mask(X86_FEATURE_HYPERVISOR));
                    // Enable the x2APIC bit.
                    regs.rcx |= u64::from(feature_mask(X86_FEATURE_X2APIC));
                    // Always enable TSC deadline (this doesn't depend on the host feature).
                    regs.rcx |= u64::from(feature_mask(X86_FEATURE_TSC_DEADLINE));
                    // Disable the VMX bit.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_VMX));
                    // Disable the PDCM bit.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_PDCM));
                    // Disable MONITOR/MWAIT.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_MON));
                    // Disable THERM_INTERRUPT and THERM_STATUS MSRs
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_TM2));
                    // Enable the SEP (SYSENTER support).
                    regs.rdx |= u64::from(feature_mask(X86_FEATURE_SEP));
                    // Disable the Thermal Monitor bit.
                    regs.rdx &= u64::from(!feature_mask(X86_FEATURE_TM));
                    // Disable the THERM_CONTROL_MSR bit.
                    regs.rdx &= u64::from(!feature_mask(X86_FEATURE_ACPI));
                }
                // Modern CPUs (2018+) support a newer extended topology leaf (leaf 0x1f). However,
                // reporting it breaks Linux guests. We can get away with reporting only the older
                // topology, since software should fallback to it. From Intel Volume 1, Section
                // 21.3: "CPUID.1FH is a preferred superset to leaf 0BH. Intel recommends first
                // checking for the existence of leaf 1FH before using leaf 0BH."
                X86_CPUID_TOPOLOGY => {
                    if subleaf == 0 {
                        regs.rax = 0;
                        regs.rbx = u64::from(X86_FEATURE_TOPOLOGY_SINGLE_PROCESSOR.bit);
                        // Bits [07-00] are the index (0), bits [15-08] are the subleaf identifier.
                        regs.rcx = u64::from(feature_mask(X86_FEATURE_TOPOLOGY_LOGICAL_PROCESSOR));
                        regs.rdx = u64::from(apic_id);
                    } else {
                        // No need to report further subleafs.
                        regs.rax = 0;
                        regs.rbx = 0;
                        regs.rcx = 0;
                        regs.rdx = 0;
                    }
                }
                // XSAVE registers are enumerated in Intel Vol. 2A, Table 3-8.
                X86_CPUID_XSAVE => {
                    if subleaf == 0 {
                        let xsave_size = compute_xsave_size(guest_xcr0)?;
                        regs.rbx = u64::from(xsave_size);
                    } else if subleaf == 1 {
                        // TODO(https://fxbug.dev/506251881): Properly support XSAVEC, which is
                        // currently not feasible due to missing support for extended state
                        // components such as AVX-512. In the meantime, we'll clear bit 01, which
                        // indicates that we don't support XSAVEC.
                        regs.rax &= u64::from(!(1u32 << 1));
                        // Clear bit 03, which indicates that we don't support XSAVES/XRSTORS and
                        // IA32_XSS.
                        regs.rax &= u64::from(!(1u32 << 3));
                        // From the Intel manual (Vol. 2A, Table 3-8): "If EAX[1] and EAX[3] are
                        // both enumerated as 0, EBX enumerates zero."
                        regs.rbx = 0;
                        // ECX and EDX are for enumerating the IA32_XSS MSR size, which is a
                        // feature we've explicitly disabled above.
                        regs.rcx = 0;
                        regs.rdx = 0;
                    }
                }
                X86_CPUID_THERMAL_AND_POWER => {
                    // Disable the performance energy bias bit.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_PERF_BIAS));
                    // Disable the hardware coordination feedback bit.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_HW_FEEDBACK));
                    regs.rax &= u64::from(
                        !(
                            // Disable Digital Thermal Sensor
                            feature_mask(X86_FEATURE_DTS) |
                            // Disable Package Thermal Status MSR.
                            feature_mask(X86_FEATURE_PTM) |
                            // Disable THERM_STATUS MSR bits 10/11 & THERM_INTERRUPT MSR bit 24
                            feature_mask(X86_FEATURE_PLN) |
                            // Disable HWP MSRs.
                            feature_mask(X86_FEATURE_HWP) | feature_mask(X86_FEATURE_HWP_NOT) |
                            feature_mask(X86_FEATURE_HWP_ACT) | feature_mask(X86_FEATURE_HWP_PREF) |
                            // Don't advertise Turbo.
                            feature_mask(X86_FEATURE_TURBO) | feature_mask(X86_FEATURE_TURBO_MAX)
                        ),
                    );
                }
                X86_CPUID_PERFORMANCE_MONITORING => {
                    // Disable all performance monitoring.
                    // 31-07 = Reserved 0, 06-00 = 1 if event is not available.
                    const PERFORMANCE_MONITORING_NO_EVENTS: u32 = 0b1111111;
                    regs.rax = 0;
                    regs.rbx = u64::from(PERFORMANCE_MONITORING_NO_EVENTS);
                    regs.rcx = 0;
                    regs.rdx = 0;
                }
                X86_CPUID_MON => {
                    // MONITOR/MWAIT are not implemented.
                    regs.rax = 0;
                    regs.rbx = 0;
                    regs.rcx = 0;
                    regs.rdx = 0;
                }
                X86_CPUID_EXTENDED_FEATURE_FLAGS => {
                    // It's possible when running under KVM in nVMX mode, that host
                    // CPUID indicates that invpcid is supported but VMX doesn't allow
                    // to enable INVPCID bit in secondary processor based controls.
                    // Therefore explicitly clear INVPCID bit in CPUID if the backend
                    // did not enable it.
                    if !invpcid_enabled() {
                        regs.rbx &= u64::from(!feature_mask(X86_FEATURE_INVPCID));
                    }
                    // Disable:
                    //  * Processor Trace bit
                    //  * TSC Adjust bit
                    regs.rbx &= u64::from(
                        !(feature_mask(X86_FEATURE_PT) | feature_mask(X86_FEATURE_TSC_ADJUST)),
                    );
                    // Disable the LA57 bit.
                    regs.rcx &= u64::from(!feature_mask(X86_FEATURE_LA57));
                    // Disable:
                    //  * Indirect Branch Prediction Barrier bit
                    //  * Single Thread Indirect Branch Predictors bit
                    //  * Speculative Store Bypass Disable bit
                    // These imply support for the IA32_SPEC_CTRL and IA32_PRED_CMD
                    // MSRs, which are not implemented.
                    regs.rdx &= u64::from(
                        !(feature_mask(X86_FEATURE_IBRS_IBPB)
                            | feature_mask(X86_FEATURE_STIBP)
                            | feature_mask(X86_FEATURE_SSBD)),
                    );
                    // Disable support for the IA32_ARCH_CAPABILITIES MSR.
                    regs.rdx &= u64::from(!feature_mask(X86_FEATURE_ARCH_CAPABILITIES));
                    // Disable support for the IA32_FLUSH_CMD MSR.
                    regs.rdx &= u64::from(!feature_mask(X86_FEATURE_L1D_FLUSH));

                    // TODO(https://fxbug.dev/42060002): Enable AVX-512 if supported.
                    //
                    // Disabling this to work around invalid opcode errors trying to execute these
                    // instructions.
                    regs.rbx &= u64::from(
                        !(feature_mask(X86_FEATURE_AVX512F)
                            | feature_mask(X86_FEATURE_AVX512DQ)
                            | feature_mask(X86_FEATURE_AVX512IFMA)
                            | feature_mask(X86_FEATURE_AVX512PF)
                            | feature_mask(X86_FEATURE_AVX512ER)
                            | feature_mask(X86_FEATURE_AVX512CD)
                            | feature_mask(X86_FEATURE_AVX512BW)
                            | feature_mask(X86_FEATURE_AVX512VL)),
                    );
                    regs.rcx &= u64::from(
                        !(feature_mask(X86_FEATURE_AVX512VBMI)
                            | feature_mask(X86_FEATURE_AVX512VBMI2)
                            | feature_mask(X86_FEATURE_AVX512VNNI)
                            | feature_mask(X86_FEATURE_AVX512BITALG)
                            | feature_mask(X86_FEATURE_AVX512VPDQ)),
                    );
                    regs.rdx &= u64::from(
                        !(feature_mask(X86_FEATURE_AVX512QVNNIW)
                            | feature_mask(X86_FEATURE_AVX512QFMA)),
                    );
                }
                _ => {}
            }
            Ok(())
        }
        X86_CPUID_HYP_VENDOR => {
            // This leaf is commonly used to identify a hypervisor via ebx:ecx:edx.
            // Since Zircon hypervisor disguises itself as KVM, it needs to return
            // in EAX max CPUID function supported by hypervisor. Zero in EAX
            // should be interpreted as 0x40000001. Details are available in the
            // Linux kernel documentation (Documentation/virtual/kvm/cpuid.txt).
            regs.rax = u64::from(X86_CPUID_KVM_FEATURES);
            regs.rbx = u64::from(HYP_VENDOR_ID_REGS[0]);
            regs.rcx = u64::from(HYP_VENDOR_ID_REGS[1]);
            regs.rdx = u64::from(HYP_VENDOR_ID_REGS[2]);
            Ok(())
        }
        X86_CPUID_KVM_FEATURES => {
            // We support KVM clock.
            regs.rax = u64::from(KVM_FEATURE_CLOCK_SOURCE_OLD | KVM_FEATURE_CLOCK_SOURCE)
                | KVM_FEATURE_NO_IO_DELAY;
            regs.rbx = 0;
            regs.rcx = 0;
            regs.rdx = 0;
            Ok(())
        }
        // From Volume 2A, CPUID instruction reference. If the EAX value is outside
        // the range recognized by CPUID then the information for the highest
        // supported base information leaf is returned. Any value in ECX is
        // honored.
        _ => {
            cpuid_c(MAX_SUPPORTED_CPUID, subleaf, regs);
            Ok(())
        }
    }
}

/// Computes `(allowed_xcr0, max_xsave_size)` for post-[`emulate_cpuid`] leaf `0xD` masking.
///
/// Returns `(0, None)` for leaves other than `0xD` (`X86_CPUID_XSAVE`) or when XSAVE is
/// unsupported.
#[inline]
pub(in super::super) fn xsave_cpuid_bounds(
    leaf: u32,
    subleaf: u32,
    host_xcr0: u64,
) -> Result<(u64, Option<u32>), Status> {
    if leaf != X86_CPUID_XSAVE || !xsave_supported() {
        return Ok((0, None));
    }
    let allowed_xcr0 = host_xcr0 & GUEST_XCR0_MASK;
    let max_xsave_size = if subleaf == 0 && allowed_xcr0 != 0 {
        Some(compute_xsave_size(allowed_xcr0)?)
    } else {
        None
    };
    Ok((allowed_xcr0, max_xsave_size))
}

/// Masks `CPUID.(0xD, subleaf)` in `regs` to the guest-permitted `XCR0` bits
/// `allowed_xcr0 & GUEST_XCR0_MASK`.
///
/// For `subleaf == 0` when the masked `XCR0` is non-zero, `max_xsave_size` supplies the maximum
/// XSAVE area size (`ECX`) for those permitted components and upper-bounds `EBX`.
pub(in super::super) fn mask_xsave_cpuid(
    subleaf: u32,
    allowed_xcr0: u64,
    max_xsave_size: Option<u32>,
    regs: &mut CpuidRegs,
) {
    let allowed = allowed_xcr0 & GUEST_XCR0_MASK;
    match subleaf {
        0 if allowed != 0 => {
            regs.rax &= u64::from(allowed as u32);
            regs.rdx = 0;
            if let Some(max_size) = max_xsave_size {
                regs.rcx = u64::from(max_size);
                regs.rbx = u64::from((regs.rbx as u32).min(max_size));
            }
        }
        1 if allowed != 0 => {}
        s if s < 64 && (allowed & (1u64 << s)) != 0 => {}
        _ => *regs = CpuidRegs { rax: 0, rbx: 0, rcx: 0, rdx: 0 },
    }
}

/// Unit tests for guest CPUID helpers.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_cpuid")]
mod tests {
    use super::{
        HYP_VENDOR_ID_REGS, X86_CPUID_EXTENDED_FEATURE_FLAGS, X86_CPUID_XSAVE, xsave_cpuid_bounds,
    };
    use crate::arch_rs::x86::registers::{
        X86_XSAVE_STATE_BIT_SSE, X86_XSAVE_STATE_BIT_X87, xsave_supported,
    };
    use unittest::{expect_eq, expect_true, unwrap_ok};

    /// Verifies the precomputed hypervisor vendor ID CPUID registers.
    #[test]
    fn hyp_vendor_id_regs() {
        let bytes = [
            HYP_VENDOR_ID_REGS[0].to_ne_bytes(),
            HYP_VENDOR_ID_REGS[1].to_ne_bytes(),
            HYP_VENDOR_ID_REGS[2].to_ne_bytes(),
        ];
        expect_true!(bytes.as_flattened() == b"KVMKVMKVM\0\0\0");
    }

    /// Verifies `xsave_cpuid_bounds` gates leaf `0xD` masking to `GUEST_XCR0_MASK`.
    #[test]
    fn xsave_cpuid_bounds_values() {
        let x87_sse = X86_XSAVE_STATE_BIT_X87 | X86_XSAVE_STATE_BIT_SSE;
        expect_true!(
            unwrap_ok!(xsave_cpuid_bounds(X86_CPUID_EXTENDED_FEATURE_FLAGS, 0, 0x2e7)) == (0, None)
        );
        expect_true!(unwrap_ok!(xsave_cpuid_bounds(X86_CPUID_XSAVE, 0, 0x2e0)) == (0, None));
        if xsave_supported() {
            let (allowed, max_size) =
                unwrap_ok!(xsave_cpuid_bounds(X86_CPUID_XSAVE, 0, x87_sse | 0x2e0));
            expect_eq!(allowed, x87_sse);
            expect_true!(max_size == Some(576));
            expect_true!(
                unwrap_ok!(xsave_cpuid_bounds(X86_CPUID_XSAVE, 1, x87_sse | 0x2e0))
                    == (x87_sse, None)
            );
        } else {
            expect_true!(unwrap_ok!(xsave_cpuid_bounds(X86_CPUID_XSAVE, 0, x87_sse)) == (0, None));
        }
    }
}
