// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V feature set.
//!
//! This mirrors `arch::RiscvFeature` / `arch::RiscvFeatures` in
//! `<lib/arch/riscv64/feature.h>`. Only the enumerator *order* is shared
//! between the two: the C++ container's layout is private, and C++
//! `arch::RiscvFeatures::SetMany` delegates ISA string parsing to this module
//! over FFI (`rust_arch_riscv_features_set_many` in `src/ffi.rs`).

use core::ops;

/// An enumeration of RISC-V features.
///
/// This is not intended to be exhaustive, but rather to include the features
/// that the kernel currently depends on.
///
/// The discriminants must match `arch::RiscvFeature` in
/// `<lib/arch/riscv64/feature.h>`, which is where they are checked.
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RiscvFeature {
    /// Extension for supervisor based timer.
    Sstc = 0,
    /// SuperVisor extension for Page-Based Memory Types.
    Svpbmt = 1,
    /// The standard V extension for vector support.
    Vector = 2,
    /// Cache-Block Management Operations.
    Zicbom = 3,
    /// Cache-Block Zero Operations.
    Zicboz = 4,
    /// Counter CSRs are accessible.
    Zicntr = 5,
}

impl RiscvFeature {
    /// Every feature, in discriminant order.
    pub const ALL: [RiscvFeature; 6] = [
        RiscvFeature::Sstc,
        RiscvFeature::Svpbmt,
        RiscvFeature::Vector,
        RiscvFeature::Zicbom,
        RiscvFeature::Zicboz,
        RiscvFeature::Zicntr,
    ];
}

/// A simple container abstraction around the set of RISC-V features.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RiscvFeatures {
    bits: u64,
    cbom_size: u16,
    cboz_size: u16,
}

impl RiscvFeatures {
    /// Constructs a feature set from a raw bitmask, in which bit `n` records
    /// support for the feature whose discriminant is `n`.
    pub const fn from_bits(bits: u64) -> Self {
        Self { bits, cbom_size: 0, cboz_size: 0 }
    }

    /// Constructs a feature set from raw bitmask and cache-block sizes.
    pub const fn from_raw(bits: u64, cbom_size: u16, cboz_size: u16) -> Self {
        Self { bits, cbom_size, cboz_size }
    }

    /// Decomposes the feature set into its raw `(bits, cbom_size, cboz_size)` components.
    pub const fn into_raw(self) -> (u64, u16, u16) {
        (self.bits, self.cbom_size, self.cboz_size)
    }

    /// The raw bitmask, in which bit `n` records support for the feature whose
    /// discriminant is `n`.
    pub const fn bits(&self) -> u64 {
        self.bits
    }

    /// Whether a given feature is supported.
    pub const fn supports(&self, feature: RiscvFeature) -> bool {
        (self.bits & (1 << (feature as u32))) != 0
    }

    /// Sets support for a given feature.
    pub fn set(&mut self, feature: RiscvFeature, supported: bool) -> &mut Self {
        if supported {
            self.bits |= 1 << (feature as u32);
        } else {
            self.bits &= !(1 << (feature as u32));
        }
        self
    }

    /// Sets all features referenced in an ISA string.
    pub fn set_many<'a>(&mut self, mut isa_string: &'a str) -> &mut Self {
        let next_token = |isa_string: &mut &'a str| -> &'a str {
            let Some(pos) = isa_string.find('_') else {
                // Last token.
                return core::mem::take(isa_string);
            };
            let token = &isa_string[..pos];
            *isa_string = &isa_string[pos + 1..];
            token
        };

        // Parses a decimal number following a prefix of length `prefix_len` in the extension
        // token `ext`. Returns 0 if the suffix contains non-digit characters or is empty.
        let parse_size = |ext: &str, prefix_len: usize| -> u16 {
            let size_str = &ext[prefix_len..];
            let mut size: u16 = 0;
            for c in size_str.bytes() {
                if c.is_ascii_digit() {
                    size = size.wrapping_mul(10).wrapping_add(u16::from(c - b'0'));
                } else {
                    return 0;
                }
            }
            size
        };

        let mut standard_exts = next_token(&mut isa_string);
        assert!(standard_exts.starts_with("rv32") || standard_exts.starts_with("rv64"));
        standard_exts = &standard_exts[4..]; // Eat "rv{32,64}".
        if standard_exts.contains('v') {
            self.set(RiscvFeature::Vector, true);
        }

        while !isa_string.is_empty() {
            let ext = next_token(&mut isa_string);
            if ext == "sstc" {
                self.set(RiscvFeature::Sstc, true);
            } else if ext == "svpbmt" {
                self.set(RiscvFeature::Svpbmt, true);
            } else if ext == "zicbom" {
                self.set(RiscvFeature::Zicbom, true);
            } else if ext.starts_with("zicbom") {
                let size = parse_size(ext, 6);
                if size > 0 {
                    self.set(RiscvFeature::Zicbom, true);
                    self.set_cbom_size(size);
                }
            } else if ext == "zicboz" {
                self.set(RiscvFeature::Zicboz, true);
            } else if ext.starts_with("zicboz") {
                let size = parse_size(ext, 6);
                if size > 0 {
                    self.set(RiscvFeature::Zicboz, true);
                    self.set_cboz_size(size);
                }
            } else if ext == "zicntr" {
                self.set(RiscvFeature::Zicntr, true);
            }
        }
        self
    }

    /// The cache block size for Cache-Block Management Operations, in bytes.
    pub const fn cbom_size(&self) -> u16 {
        self.cbom_size
    }

    /// The cache block size for Cache-Block Zero Operations, in bytes.
    pub const fn cboz_size(&self) -> u16 {
        self.cboz_size
    }

    /// Sets the Cache-Block Management Operations block size.
    pub fn set_cbom_size(&mut self, size: u16) -> &mut Self {
        debug_assert!(self[RiscvFeature::Zicbom]);
        self.cbom_size = size;
        self
    }

    /// Sets the Cache-Block Zero Operations block size.
    pub fn set_cboz_size(&mut self, size: u16) -> &mut Self {
        debug_assert!(self[RiscvFeature::Zicboz]);
        self.cboz_size = size;
        self
    }
}

impl ops::Index<RiscvFeature> for RiscvFeatures {
    type Output = bool;

    fn index(&self, feature: RiscvFeature) -> &Self::Output {
        if self.supports(feature) { &true } else { &false }
    }
}

impl ops::BitAndAssign<&Self> for RiscvFeatures {
    fn bitand_assign(&mut self, other: &Self) {
        self.bits &= other.bits;
        self.cbom_size = self.cbom_size.min(other.cbom_size);
        self.cboz_size = self.cboz_size.min(other.cboz_size);
    }
}

impl ops::BitAndAssign for RiscvFeatures {
    fn bitand_assign(&mut self, other: Self) {
        *self &= &other;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_and_set() {
        let mut features = RiscvFeatures::default();
        assert!(!features[RiscvFeature::Vector]);
        assert!(!features.supports(RiscvFeature::Vector));

        features.set(RiscvFeature::Vector, true).set(RiscvFeature::Zicbom, true);
        assert!(features[RiscvFeature::Vector]);
        assert!(features.supports(RiscvFeature::Vector));
        assert!(features[RiscvFeature::Zicbom]);
        assert!(features.supports(RiscvFeature::Zicbom));
        assert!(!features[RiscvFeature::Zicboz]);
        assert!(!features.supports(RiscvFeature::Zicboz));

        features.set(RiscvFeature::Vector, false);
        assert!(!features[RiscvFeature::Vector]);
        assert!(!features.supports(RiscvFeature::Vector));
        assert!(features[RiscvFeature::Zicbom]);
        assert!(features.supports(RiscvFeature::Zicbom));
    }

    #[test]
    fn and() {
        let mut a = RiscvFeatures::default();
        let mut b = RiscvFeatures::default();

        a.set(RiscvFeature::Vector, false);
        b.set(RiscvFeature::Vector, false);

        a.set(RiscvFeature::Svpbmt, false);
        b.set(RiscvFeature::Svpbmt, true);

        a.set(RiscvFeature::Zicbom, true);
        b.set(RiscvFeature::Zicbom, false);

        a.set(RiscvFeature::Zicboz, true);
        b.set(RiscvFeature::Zicboz, true);

        a &= b;
        assert!(!a[RiscvFeature::Vector]); // 0 & 0
        assert!(!a[RiscvFeature::Svpbmt]); // 0 & 1
        assert!(!a[RiscvFeature::Zicbom]); // 1 & 0
        assert!(a[RiscvFeature::Zicboz]); // 1 & 1
    }

    #[test]
    fn set_many() {
        const ISA_STRING_1: &str = "rv64imafdch_zicsr_zifencei_zihintpause_zba_zbb_zbc_zbs";
        const ISA_STRING_2: &str = "rv64imafdcvh_zicbom_zicboz_zicsr_zifencei_zihintpause_\
            zawrs_zba_zbb_zbc_zbs_zve32f_zve64f_zve64d_sstc_svadu_svpbmt_zicntr";

        let mut features = RiscvFeatures::default();

        features.set_many(ISA_STRING_1);
        assert!(!features[RiscvFeature::Sstc]);
        assert!(!features[RiscvFeature::Vector]);
        assert!(!features[RiscvFeature::Svpbmt]);
        assert!(!features[RiscvFeature::Zicbom]);
        assert!(!features[RiscvFeature::Zicboz]);
        assert!(!features[RiscvFeature::Zicntr]);

        features.set_many(ISA_STRING_2);
        assert!(features[RiscvFeature::Sstc]);
        assert!(features[RiscvFeature::Vector]);
        assert!(features[RiscvFeature::Svpbmt]);
        assert!(features[RiscvFeature::Zicbom]);
        assert!(features[RiscvFeature::Zicboz]);
        assert!(features[RiscvFeature::Zicntr]);
    }

    #[test]
    fn parse_sizes() {
        {
            let mut features = RiscvFeatures::default();
            features.set_many("rv64imafdc_zicbom64_zicboz128");
            assert!(features[RiscvFeature::Zicbom]);
            assert_eq!(features.cbom_size(), 64);
            assert!(features[RiscvFeature::Zicboz]);
            assert_eq!(features.cboz_size(), 128);
        }

        {
            let mut features = RiscvFeatures::default();
            features.set_many("rv64imafdc_zicbom_zicboz");
            assert!(features[RiscvFeature::Zicbom]);
            assert_eq!(features.cbom_size(), 0);
            assert!(features[RiscvFeature::Zicboz]);
            assert_eq!(features.cboz_size(), 0);
        }

        {
            let mut features = RiscvFeatures::default();
            features.set_many("rv64imafdc_zicbom_zicbom32");
            assert!(features[RiscvFeature::Zicbom]);
            assert_eq!(features.cbom_size(), 32);
        }
    }

    #[test]
    fn size_aggregation() {
        let mut a = RiscvFeatures::default();
        let mut b = RiscvFeatures::default();
        let mut c = RiscvFeatures::default();

        a.set_many("rv64imafdc_zicbom64_zicboz128");
        b.set_many("rv64imafdc_zicbom32_zicboz256");
        c.set_many("rv64imafdc_zicbom_zicboz");

        {
            let mut res = a;
            res &= b;
            assert!(res[RiscvFeature::Zicbom]);
            assert_eq!(res.cbom_size(), 32);
            assert!(res[RiscvFeature::Zicboz]);
            assert_eq!(res.cboz_size(), 128);
        }

        {
            let mut res = a;
            res &= c;
            assert!(res[RiscvFeature::Zicbom]);
            assert_eq!(res.cbom_size(), 0);
            assert!(res[RiscvFeature::Zicboz]);
            assert_eq!(res.cboz_size(), 0);
        }
    }

    #[test]
    fn bits_round_trip() {
        let mut features = RiscvFeatures::default();
        for feature in RiscvFeature::ALL {
            features.set(feature, true);
        }
        assert_eq!(features.bits(), 0b11_1111);
        assert_eq!(RiscvFeatures::from_bits(features.bits()), RiscvFeatures::from_bits(0b11_1111));
    }
}
