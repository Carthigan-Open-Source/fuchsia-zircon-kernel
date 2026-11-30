// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitrs::{bitfield_repr, layout};
use regio::arm64::{SysReg, spec};

/// The cache shareability attribute for memory regions, as defined by the
/// TCR_ELx.SHn fields.
///
/// [arm/v8]: D13.2.120 TCR_EL1, Translation Control Register (EL1)
/// [arm/v8]: D13.2.121 TCR_EL2, Translation Control Register (EL2)
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum ShareabilityAttribute {
    None = 0b00,
    // 0b01 is reserved.
    Outer = 0b10,
    Inner = 0b11,
}

/// The cacheability attribute of normal memory regions, as defined by the
/// TCR_ELx.IRGNn and TCR_ELx.ORGNn fields.
///
/// [arm/v8]: D13.2.120 TCR_EL1, Translation Control Register (EL1)
/// [arm/v8]: D13.2.121 TCR_EL2, Translation Control Register (EL2)
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum CacheabilityAttribute {
    NonCacheable = 0b00,
    WriteBackReadWriteAllocate = 0b01,
    WriteThroughReadAllocate = 0b10,
    WriteBackReadAllocate = 0b11,
}

/// Types of ARM device memory.
///
/// Numeric values are as expected by MAIR_ELx attribute encodings for device
/// memory.
#[bitfield_repr(u8)]
#[derive(Clone, Copy)]
pub enum DeviceMemory {
    /// nGnRnE
    NonGatheringNonReorderingNoEarlyAck = 0b00,
    /// nGnRE
    NonGatheringNonReorderingEarlyAck = 0b01,
    /// nGRE
    NonGatheringReorderingEarlyAck = 0b10,
    /// GRE
    GatheringReorderingEarlyAck = 0b11,
}

/// A MAIR_ELx attribute value for normal memory.
///
/// This representation flattens any "transience" distinctions (an
/// underspecified, additional, implementation-defined attribute), and by
/// default refers to the non-transient version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MairNormalAttribute {
    pub inner: CacheabilityAttribute,
    pub outer: CacheabilityAttribute,
}

/// A MAIR_ELx attribute value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MairAttribute {
    Normal(MairNormalAttribute),
    Device(DeviceMemory),
}

impl MairAttribute {
    /// The bits reserved-as-zero in a device memory encoding. An encoding with
    /// any of them set is either normal memory or an invalid device encoding
    /// with bit 1 set (which the normal-memory path rejects due to a zero outer
    /// nibble).
    const NORMAL_MEMORY_MASK: u8 = encoding::Device::RSVD0_MASK;

    /// Converts a raw attribute encoding to the structured version.
    ///
    /// Bizarrely, there are valid attribute encodings that correspond to
    /// currently impossible hardware configurations (limited by what knobs
    /// are available on TCR_ELx); in this case, `None` is returned.
    ///
    /// [arm/v8]: D13.2.95  MAIR_EL1, Memory Attribute Indirection Register, EL1
    /// [arm/v8]: D13.2.96  MAIR_EL2, Memory Attribute Indirection Register, EL2
    pub fn from_raw(value: u8) -> Option<Self> {
        if value & Self::NORMAL_MEMORY_MASK == 0 {
            let device = encoding::Device::from(value);
            // FEAT_XS device encodings are intentionally unsupported.
            if device.xs() {
                return None;
            }
            return Some(Self::Device(device.device()));
        }

        // Normal memory requires non-zero outer and inner nibbles. Inner-zero
        // encodings (FEAT_XS and FEAT_MTE2) are intentionally unsupported.
        let normal = encoding::Normal::from(value);
        let outer = normal.outer().as_attribute()?;
        let inner = normal.inner().as_attribute()?;
        Some(Self::Normal(MairNormalAttribute { inner, outer }))
    }

    /// Converts the structured attribute to its raw encoding.
    pub fn as_raw(self) -> u8 {
        match self {
            Self::Device(device) => encoding::Device::new().set_device(device).bits(),
            Self::Normal(normal) => encoding::Normal::new()
                .set_outer(normal.outer.into())
                .set_inner(normal.inner.into())
                .bits(),
        }
    }
}

impl From<MairNormalAttribute> for MairAttribute {
    fn from(normal: MairNormalAttribute) -> Self {
        Self::Normal(normal)
    }
}

impl From<DeviceMemory> for MairAttribute {
    fn from(device: DeviceMemory) -> Self {
        Self::Device(device)
    }
}

/// The MAIR_ELx encodings of [`MairAttribute`] and its components.
///
/// [arm/v8]: D13.2.95  MAIR_EL1, Memory Attribute Indirection Register, EL1
/// [arm/v8]: D13.2.96  MAIR_EL2, Memory Attribute Indirection Register, EL2
mod encoding {
    use bitrs::layout;
    use zerocopy::{Immutable, IntoBytes, TryFromBytes};

    use super::{CacheabilityAttribute, DeviceMemory};

    layout!({
        /// The encoding of a device memory attribute.
        pub struct Device(u8);
        {
            let __ @ 7..4 = 0;
            let device @ 3..2: DeviceMemory;
            let __ @ 1 = 0;
            /// The XS variant when FEAT_XS is implemented.
            let xs @ 0;
        }
    });

    layout!({
        /// The encoding of a normal memory attribute.
        pub struct Normal(u8);
        {
            let outer @ 7..4: Cacheability;
            let inner @ 3..0: Cacheability;
        }
    });

    layout!({
        /// The encoding of a [`CacheabilityAttribute`]: one nibble of a
        /// normal memory attribute.
        #[repr(transparent)]
        #[derive(Immutable, IntoBytes, TryFromBytes)]
        pub struct Cacheability(u8);
        {
            let __ @ 7..4 = 0;
            /// Clear in transient encodings, which [`CacheabilityAttribute`]
            /// flattens away. Clear also in the non-cacheable encoding (see
            /// [`Self::NON_CACHEABLE`]).
            let non_transient @ 3;
            let write_back @ 2;
            let read_allocate @ 1;
            let write_allocate @ 0;
        }
    });

    impl Cacheability {
        /// The non-cacheable encoding, which does not follow the structure of
        /// the other fields.
        const NON_CACHEABLE: Self = Self(0b0100);

        /// The attribute this encodes, if it corresponds to one expressible
        /// by the TCR_ELx fields; transience is disregarded.
        pub fn as_attribute(self) -> Option<CacheabilityAttribute> {
            if self == Self::NON_CACHEABLE {
                return Some(CacheabilityAttribute::NonCacheable);
            }
            if self.write_back() {
                if self.read_allocate() && self.write_allocate() {
                    return Some(CacheabilityAttribute::WriteBackReadWriteAllocate);
                }
                if self.read_allocate() {
                    return Some(CacheabilityAttribute::WriteBackReadAllocate);
                }
            } else if self.read_allocate() && !self.write_allocate() {
                return Some(CacheabilityAttribute::WriteThroughReadAllocate);
            }
            None
        }
    }

    impl From<CacheabilityAttribute> for Cacheability {
        fn from(attr: CacheabilityAttribute) -> Self {
            match attr {
                CacheabilityAttribute::NonCacheable => Self::NON_CACHEABLE,
                CacheabilityAttribute::WriteBackReadWriteAllocate => *Self::new()
                    .set_non_transient(true)
                    .set_write_back(true)
                    .set_read_allocate(true)
                    .set_write_allocate(true),
                CacheabilityAttribute::WriteThroughReadAllocate => {
                    *Self::new().set_non_transient(true).set_read_allocate(true)
                }
                CacheabilityAttribute::WriteBackReadAllocate => *Self::new()
                    .set_non_transient(true)
                    .set_write_back(true)
                    .set_read_allocate(true),
            }
        }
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
    pub const NUM_ATTRIBUTES: usize = 8;

    /// Gets the memory attribute at the given index, if it has a structured
    /// representation.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    pub fn attribute(&self, index: usize) -> Option<MairAttribute> {
        MairAttribute::from_raw(self.raw_attribute(index))
    }

    /// Sets the memory attribute at the given index.
    ///
    /// # Panics
    ///
    /// Panics if `index >= Self::NUM_ATTRIBUTES`.
    pub fn set_attribute(&mut self, index: usize, attr: MairAttribute) -> &mut Self {
        let shift = Self::attribute_shift(index);
        self.0 = (self.0 & !((u8::MAX as u64) << shift)) | ((attr.as_raw() as u64) << shift);
        self
    }

    /// Returns the index associated with a given, configured attribute, if
    /// present.
    pub fn index_of(&self, attr: MairAttribute) -> Option<usize> {
        let raw = attr.as_raw();
        (0..Self::NUM_ATTRIBUTES).find(|&index| self.raw_attribute(index) == raw)
    }

    /// The raw attribute encoding at the given index.
    const fn raw_attribute(&self, index: usize) -> u8 {
        (self.bits() >> Self::attribute_shift(index)) as u8
    }

    /// The bit shift of the attribute at the given index.
    const fn attribute_shift(index: usize) -> usize {
        assert!(index < Self::NUM_ATTRIBUTES, "MAIR index out of range");
        u8::BITS as usize * index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CacheabilityAttribute::*;
    use DeviceMemory::*;

    fn assert_attrs_consistent(reg: &MemoryAttrIndirectionRegister) {
        assert_eq!(reg.attr0(), reg.raw_attribute(0));
        assert_eq!(reg.attr1(), reg.raw_attribute(1));
        assert_eq!(reg.attr2(), reg.raw_attribute(2));
        assert_eq!(reg.attr3(), reg.raw_attribute(3));
        assert_eq!(reg.attr4(), reg.raw_attribute(4));
        assert_eq!(reg.attr5(), reg.raw_attribute(5));
        assert_eq!(reg.attr6(), reg.raw_attribute(6));
        assert_eq!(reg.attr7(), reg.raw_attribute(7));
    }

    #[test]
    fn mair_get_set_attribute() {
        let non_cacheable: MairAttribute =
            MairNormalAttribute { inner: NonCacheable, outer: NonCacheable }.into();
        let write_back: MairAttribute = MairNormalAttribute {
            inner: WriteBackReadWriteAllocate,
            outer: WriteBackReadWriteAllocate,
        }
        .into();
        let device: MairAttribute = NonGatheringNonReorderingEarlyAck.into();
        let write_through: MairAttribute = MairNormalAttribute {
            inner: WriteThroughReadAllocate,
            outer: WriteThroughReadAllocate,
        }
        .into();

        let mut mair = MemoryAttrIndirectionRegister::new();
        assert_eq!(mair.bits(), 0);
        assert_attrs_consistent(&mair);

        mair.set_attr0(0b1111_1111);
        assert_attrs_consistent(&mair);
        mair.set_attr3(0b0000_0100);
        assert_attrs_consistent(&mair);
        mair.set_attr7(0b0100_0100);
        assert_attrs_consistent(&mair);

        mair.set_attribute(0, non_cacheable);
        assert_attrs_consistent(&mair);
        mair.set_attribute(3, write_back);
        assert_attrs_consistent(&mair);
        mair.set_attribute(7, device);
        assert_attrs_consistent(&mair);

        assert_eq!(mair.attr0(), 0b0100_0100);
        assert_eq!(mair.attr3(), 0b1111_1111);
        assert_eq!(mair.attr7(), 0b0000_0100);

        assert_eq!(mair.attribute(0), Some(non_cacheable));
        assert_eq!(mair.attribute(3), Some(write_back));
        assert_eq!(mair.attribute(7), Some(device));
        assert_eq!(mair.attribute(1), Some(NonGatheringNonReorderingNoEarlyAck.into()));

        assert_eq!(mair.index_of(non_cacheable), Some(0));
        assert_eq!(mair.index_of(write_back), Some(3));
        assert_eq!(mair.index_of(device), Some(7));
        assert_eq!(mair.index_of(write_through), None);
    }

    #[test]
    fn mair_attribute_translation() {
        let normal =
            |inner, outer| Some(MairAttribute::Normal(MairNormalAttribute { inner, outer }));
        let cases: [(&str, Option<MairAttribute>, u8); 17] = [
            ("nGnRnE", Some(NonGatheringNonReorderingNoEarlyAck.into()), 0b0000_0000),
            ("nGnRE", Some(NonGatheringNonReorderingEarlyAck.into()), 0b0000_0100),
            ("nGRE", Some(NonGatheringReorderingEarlyAck.into()), 0b0000_1000),
            ("GRE", Some(GatheringReorderingEarlyAck.into()), 0b0000_1100),
            ("inner/outer NonCacheable", normal(NonCacheable, NonCacheable), 0b0100_0100),
            (
                "inner/outer WriteBackReadWriteAllocate",
                normal(WriteBackReadWriteAllocate, WriteBackReadWriteAllocate),
                0b1111_1111,
            ),
            (
                "inner/outer WriteThroughReadAllocate",
                normal(WriteThroughReadAllocate, WriteThroughReadAllocate),
                0b1010_1010,
            ),
            (
                "inner/outer WriteBackReadAllocate",
                normal(WriteBackReadAllocate, WriteBackReadAllocate),
                0b1110_1110,
            ),
            (
                "inner NonCacheable; outer WriteBackReadAllocate",
                normal(NonCacheable, WriteBackReadAllocate),
                0b1110_0100,
            ),
            (
                "inner WriteThroughReadAllocate; outer WriteBackReadWriteAllocate",
                normal(WriteThroughReadAllocate, WriteBackReadWriteAllocate),
                0b1111_1010,
            ),
            ("0b0000_0001: FEAT_XS device unsupported", None, 0b0000_0001),
            ("0b0000_1010: outer nibble of zero", None, 0b0000_1010),
            ("0b0100_0000: FEAT_XS inner zero unsupported", None, 0b0100_0000),
            ("0b1010_0000: FEAT_XS inner zero unsupported", None, 0b1010_0000),
            ("0b1111_0000: FEAT_MTE2 inner zero unsupported", None, 0b1111_0000),
            // Inner write-through read *and write* allocating.
            ("0b1111_1011: valid software; invalid hardware", None, 0b1111_1011),
            // Outer write-back non-transient without allocation.
            ("0b1100_0100: valid software; invalid hardware", None, 0b1100_0100),
        ];

        for (name, attr, value) in cases {
            assert_eq!(attr, MairAttribute::from_raw(value), "{name}");
            if let Some(attr) = attr {
                assert_eq!(value, attr.as_raw(), "{name}");
            }
        }

        // Transient encodings decode as their non-transient counterparts, and so
        // re-encode canonically rather than round-trip.
        let transient = MairAttribute::from_raw(0b0111_0010);
        assert_eq!(transient, normal(WriteThroughReadAllocate, WriteBackReadWriteAllocate));
        assert_eq!(transient.unwrap().as_raw(), 0b1111_1010);
    }
}
