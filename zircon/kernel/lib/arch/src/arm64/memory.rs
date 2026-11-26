// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::layout;
use regio::arm64::{SysReg, spec};

use super::CacheabilityAttribute;

/// Types of ARM device memory.
///
/// Numeric values are as expected by MAIR_ELx attribute encodings for device
/// memory.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceMemory {
    /// Device-nGnRnE.
    NonGatheringNonReorderingNoEarlyAck = 0b00,
    /// Device-nGnRE.
    NonGatheringNonReorderingEarlyAck = 0b01,
    /// Device-nGRE.
    NonGatheringReorderingEarlyAck = 0b10,
    /// Device-GRE.
    GatheringReorderingEarlyAck = 0b11,
}

/// Represents a MAIR_ELx attribute value for normal memory.
///
/// This representation flattens any "transience" distinctions (an
/// underspecified, additional, implementation-defined attribute), and by
/// default refers to the non-transient version. Ditto for certain
/// feature-aware configurations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MairNormalAttribute {
    /// Inner cacheability attribute.
    pub inner: CacheabilityAttribute,
    /// Outer cacheability attribute.
    pub outer: CacheabilityAttribute,
}

impl Default for MairNormalAttribute {
    #[inline]
    fn default() -> Self {
        Self {
            inner: CacheabilityAttribute::NonCacheable,
            outer: CacheabilityAttribute::NonCacheable,
        }
    }
}

/// Represents a MAIR_ELx attribute value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MairAttribute {
    Normal(MairNormalAttribute),
    Device(DeviceMemory),
}

impl From<MairNormalAttribute> for MairAttribute {
    #[inline]
    fn from(normal: MairNormalAttribute) -> Self {
        Self::Normal(normal)
    }
}

impl From<DeviceMemory> for MairAttribute {
    #[inline]
    fn from(device: DeviceMemory) -> Self {
        Self::Device(device)
    }
}

/// [arm/v8]: D13.2.95  MAIR_EL1, Memory Attribute Indirection Register, EL1
pub const MAIR_EL1: SysReg<spec::MAIR_EL1, MemoryAttrIndirectionRegister> = SysReg::new();

/// [arm/v8]: D13.2.96  MAIR_EL2, Memory Attribute Indirection Register, EL2
pub const MAIR_EL2: SysReg<spec::MAIR_EL2, MemoryAttrIndirectionRegister> = SysReg::new();

layout!({
    /// The layout of [`MAIR_EL1`] and [`MAIR_EL2`].
    pub struct MemoryAttrIndirectionRegister(u64);
    {
        let attr7 @ 63..56;
        let attr6 @ 55..48;
        let attr5 @ 47..40;
        let attr4 @ 39..32;
        let attr3 @ 31..24;
        let attr2 @ 23..16;
        let attr1 @ 15..8;
        let attr0 @ 7..0;
    }
});

impl MemoryAttrIndirectionRegister {
    /// Number of memory attribute slots in `MAIR_ELx`.
    pub const NUM_ATTRIBUTES: usize = 8;

    /// Width of each attribute (in bits).
    const ATTRIBUTE_BITS: usize = 8;

    /// Get the memory attribute at the given index.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    #[inline]
    pub const fn get_attribute_value(&self, index: usize) -> u8 {
        assert!(index < Self::NUM_ATTRIBUTES);
        let low_bit = index * Self::ATTRIBUTE_BITS;
        ((self.bits() >> low_bit) & 0xff) as u8
    }

    /// Decodes the structured [`MairAttribute`] at the given index.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    #[inline]
    pub const fn get_attribute(&self, index: usize) -> Option<MairAttribute> {
        Self::attribute_from_value(self.get_attribute_value(index))
    }

    /// Set the memory attribute at the given index.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    #[inline]
    pub const fn set_attribute_value(&mut self, index: usize, value: u8) -> &mut Self {
        assert!(index < Self::NUM_ATTRIBUTES);

        let low_bit = index * Self::ATTRIBUTE_BITS;
        let mask = !(0xffu64 << low_bit);
        self.0 = (self.0 & mask) | ((value as u64) << low_bit);
        self
    }

    /// Encodes and sets the structured [`MairAttribute`] at the given index.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    #[inline]
    pub const fn set_attribute(&mut self, index: usize, attr: MairAttribute) -> &mut Self {
        self.set_attribute_value(index, Self::attribute_to_value(attr))
    }

    /// Returns the index associated with a given, configured attribute, if
    /// present.
    #[inline]
    pub const fn get_index_by_value(&self, value: u8) -> Option<usize> {
        let mut i = 0;
        while i < Self::NUM_ATTRIBUTES {
            if value == self.get_attribute_value(i) {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Returns the index associated with a given structured [`MairAttribute`], if present.
    #[inline]
    pub const fn get_index(&self, attr: MairAttribute) -> Option<usize> {
        self.get_index_by_value(Self::attribute_to_value(attr))
    }

    /// Converts structured attribute to the associated raw value.
    #[inline]
    pub const fn attribute_to_value(attr: MairAttribute) -> u8 {
        match attr {
            MairAttribute::Normal(normal) => Self::normal_attribute_to_value(normal),
            MairAttribute::Device(device) => Self::device_attribute_to_value(device),
        }
    }

    /// Converts a raw attribute value to the structured version.
    ///
    /// Bizarrely, there are valid attribute encodings that correspond to
    /// currently impossible hardware configurations (limited by what knobs are
    /// available on TCR_ELx); in this case, `None` is returned.
    ///
    /// [arm/v8]: D13.2.95  MAIR_EL1, Memory Attribute Indirection Register, EL1
    /// [arm/v8]: D13.2.96  MAIR_EL2, Memory Attribute Indirection Register, EL2
    pub const fn attribute_from_value(value: u8) -> Option<MairAttribute> {
        type Cacheability = CacheabilityAttribute;

        if (value & 0b0000_1101) == value {
            let device = match value >> 2 {
                0b00 => DeviceMemory::NonGatheringNonReorderingNoEarlyAck,
                0b01 => DeviceMemory::NonGatheringNonReorderingEarlyAck,
                0b10 => DeviceMemory::NonGatheringReorderingEarlyAck,
                0b11 => DeviceMemory::GatheringReorderingEarlyAck,
                _ => unreachable!(),
            };
            return Some(MairAttribute::Device(device));
        }

        const fn cacheability(bits: u8) -> Option<Cacheability> {
            if bits == 0b0100 {
                return Some(Cacheability::NonCacheable);
            }
            let write_back = (bits & 0b0100) != 0;
            let read_allocate = (bits & 0b0010) != 0;
            let write_allocate = (bits & 0b0001) != 0;
            if write_back {
                if read_allocate && write_allocate {
                    return Some(Cacheability::WriteBackReadWriteAllocate);
                }
                if read_allocate {
                    return Some(Cacheability::WriteBackReadAllocate);
                }
            } else if read_allocate && !write_allocate {
                return Some(Cacheability::WriteThroughReadAllocate);
            }
            None
        }

        let outer_attr = value >> 4;
        let inner_attr = value & 0b1111;
        if outer_attr != 0 && inner_attr != 0 {
            let inner = cacheability(inner_attr);
            let outer = cacheability(outer_attr);
            let (Some(inner), Some(outer)) = (inner, outer) else {
                return None;
            };
            return Some(MairAttribute::Normal(MairNormalAttribute { inner, outer }));
        }

        // FEAT_XS (XS = 0) Normal memory encodings (Arm ARM MAIR_EL1 Attr<n>).
        if value == 0b0100_0000 {
            return Some(MairAttribute::Normal(MairNormalAttribute {
                inner: Cacheability::NonCacheable,
                outer: Cacheability::NonCacheable,
            }));
        }
        if value == 0b1010_0000 {
            return Some(MairAttribute::Normal(MairNormalAttribute {
                inner: Cacheability::WriteThroughReadAllocate,
                outer: Cacheability::WriteThroughReadAllocate,
            }));
        }
        None
    }

    const fn device_attribute_to_value(device: DeviceMemory) -> u8 {
        (device as u8) << 2
    }

    /// [arm/v8]: D13.2.95  MAIR_EL1, Memory Attribute Indirection Register, EL1
    /// [arm/v8]: D13.2.96  MAIR_EL2, Memory Attribute Indirection Register, EL2
    const fn normal_attribute_to_value(normal: MairNormalAttribute) -> u8 {
        const fn domain_bits(attr: CacheabilityAttribute) -> u8 {
            match attr {
                CacheabilityAttribute::NonCacheable => 0b0100,
                CacheabilityAttribute::WriteBackReadWriteAllocate => 0b1111,
                CacheabilityAttribute::WriteThroughReadAllocate => 0b1010,
                CacheabilityAttribute::WriteBackReadAllocate => 0b1110,
            }
        }
        (domain_bits(normal.outer) << 4) | domain_bits(normal.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect_attrs_consistent(reg: MemoryAttrIndirectionRegister) {
        assert_eq!(reg.attr0(), reg.get_attribute_value(0));
        assert_eq!(reg.attr1(), reg.get_attribute_value(1));
        assert_eq!(reg.attr2(), reg.get_attribute_value(2));
        assert_eq!(reg.attr3(), reg.get_attribute_value(3));
        assert_eq!(reg.attr4(), reg.get_attribute_value(4));
        assert_eq!(reg.attr5(), reg.get_attribute_value(5));
        assert_eq!(reg.attr6(), reg.get_attribute_value(6));
        assert_eq!(reg.attr7(), reg.get_attribute_value(7));
    }

    #[test]
    fn mair_get_set_attribute() {
        let mut val = MemoryAttrIndirectionRegister::new();

        // Ensure everything consistent to begin with.
        assert_eq!(val.bits(), 0);
        expect_attrs_consistent(val);

        // Set some attributes by the setters. Ensure everything is consistent.
        val.set_attr0(0b1111_1111);
        expect_attrs_consistent(val);
        val.set_attr3(0b0000_0100);
        expect_attrs_consistent(val);
        val.set_attr7(0b0100_0100);
        expect_attrs_consistent(val);

        // Set some attributes using set_attribute_value. Ensure everything is consistent.
        val.set_attribute_value(0, 0b0100_0100);
        expect_attrs_consistent(val);
        val.set_attribute_value(3, 0b1111_1111);
        expect_attrs_consistent(val);
        val.set_attribute_value(7, 0b0000_0100);
        expect_attrs_consistent(val);
    }

    #[test]
    fn mair_attribute_translation() {
        struct TestCase {
            name: &'static str,
            attr: Option<MairAttribute>,
            value: u8,
        }

        const TEST_CASES: &[TestCase] = &[
            TestCase {
                name: "nGnRnE",
                attr: Some(MairAttribute::Device(
                    DeviceMemory::NonGatheringNonReorderingNoEarlyAck,
                )),
                value: 0b0000_0000,
            },
            TestCase {
                name: "nGnRE",
                attr: Some(MairAttribute::Device(DeviceMemory::NonGatheringNonReorderingEarlyAck)),
                value: 0b0000_0100,
            },
            TestCase {
                name: "nGRE",
                attr: Some(MairAttribute::Device(DeviceMemory::NonGatheringReorderingEarlyAck)),
                value: 0b0000_1000,
            },
            TestCase {
                name: "GRE",
                attr: Some(MairAttribute::Device(DeviceMemory::GatheringReorderingEarlyAck)),
                value: 0b0000_1100,
            },
            TestCase {
                name: "inner/outer kNonCacheable",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::NonCacheable,
                    outer: CacheabilityAttribute::NonCacheable,
                })),
                value: 0b0100_0100,
            },
            TestCase {
                name: "inner/outer kWriteBackReadWriteAllocate",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::WriteBackReadWriteAllocate,
                    outer: CacheabilityAttribute::WriteBackReadWriteAllocate,
                })),
                value: 0b1111_1111,
            },
            TestCase {
                name: "inner/outer kWriteThroughReadAllocate",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::WriteThroughReadAllocate,
                    outer: CacheabilityAttribute::WriteThroughReadAllocate,
                })),
                value: 0b1010_1010,
            },
            TestCase {
                name: "inner/outer kWriteBackReadAllocate",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::WriteBackReadAllocate,
                    outer: CacheabilityAttribute::WriteBackReadAllocate,
                })),
                value: 0b1110_1110,
            },
            TestCase {
                name: "inner kNonCacheable; outer kWriteBackReadAllocate",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::NonCacheable,
                    outer: CacheabilityAttribute::WriteBackReadAllocate,
                })),
                value: 0b1110_0100,
            },
            TestCase {
                name: "inner kWriteThroughReadAllocate; outer kWriteBackReadWriteAllocate",
                attr: Some(MairAttribute::Normal(MairNormalAttribute {
                    inner: CacheabilityAttribute::WriteThroughReadAllocate,
                    outer: CacheabilityAttribute::WriteBackReadWriteAllocate,
                })),
                value: 0b1111_1010,
            },
            TestCase { name: "0b1111'0000: invalid", attr: None, value: 0b1111_0000 },
            TestCase {
                name: "0b1111'1011: valid software; invalid hardware",
                attr: None,
                value: 0b1111_1011, // Inner write-through read *and write* allocating.
            },
        ];

        for test in TEST_CASES {
            assert_eq!(
                test.attr,
                MemoryAttrIndirectionRegister::attribute_from_value(test.value),
                "{}",
                test.name
            );
            if let Some(attr) = test.attr {
                assert_eq!(
                    test.value,
                    MemoryAttrIndirectionRegister::attribute_to_value(attr),
                    "{}",
                    test.name
                );
            }
        }

        // One-way FEAT_XS (XS = 0) decodings for Device and Normal memory.
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b0000_0001),
            Some(MairAttribute::Device(DeviceMemory::NonGatheringNonReorderingNoEarlyAck))
        );
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b0000_0101),
            Some(MairAttribute::Device(DeviceMemory::NonGatheringNonReorderingEarlyAck))
        );
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b0000_1001),
            Some(MairAttribute::Device(DeviceMemory::NonGatheringReorderingEarlyAck))
        );
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b0000_1101),
            Some(MairAttribute::Device(DeviceMemory::GatheringReorderingEarlyAck))
        );
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b0100_0000),
            Some(MairAttribute::Normal(MairNormalAttribute {
                inner: CacheabilityAttribute::NonCacheable,
                outer: CacheabilityAttribute::NonCacheable,
            }))
        );
        assert_eq!(
            MemoryAttrIndirectionRegister::attribute_from_value(0b1010_0000),
            Some(MairAttribute::Normal(MairNormalAttribute {
                inner: CacheabilityAttribute::WriteThroughReadAllocate,
                outer: CacheabilityAttribute::WriteThroughReadAllocate,
            }))
        );
    }

    #[test]
    fn mair_structured_accessors_and_lookup() {
        let mut mair = MemoryAttrIndirectionRegister::new();
        let dev_ngnre = MairAttribute::Device(DeviceMemory::NonGatheringNonReorderingEarlyAck);
        let normal_wb = MairAttribute::Normal(MairNormalAttribute {
            inner: CacheabilityAttribute::WriteBackReadWriteAllocate,
            outer: CacheabilityAttribute::WriteBackReadWriteAllocate,
        });
        let normal_nc = MairAttribute::Normal(MairNormalAttribute {
            inner: CacheabilityAttribute::NonCacheable,
            outer: CacheabilityAttribute::NonCacheable,
        });

        mair.set_attribute(2, dev_ngnre).set_attribute(5, normal_wb);
        assert_eq!(mair.get_attribute(2), Some(dev_ngnre));
        assert_eq!(mair.get_attribute(5), Some(normal_wb));
        assert_eq!(mair.get_index(dev_ngnre), Some(2));
        assert_eq!(mair.get_index(normal_wb), Some(5));
        assert_eq!(mair.get_index(normal_nc), None);
        assert_eq!(mair.get_index_by_value(0b0000_0100), Some(2));
        assert_eq!(mair.get_index_by_value(0b1111_1111), Some(5));
        assert_eq!(mair.get_index_by_value(0b0100_0100), None);
    }
}
