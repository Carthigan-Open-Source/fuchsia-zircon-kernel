// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! UEFI variable identifier and variable value representations.

use core::cmp::Ordering;

use crate::EfiGuid;
use crate::string::EfiString;

/// Empty UTF-16 slice (excluding NUL terminator) representing the `"\0"` wire constant used by
/// `EfiGetNextVariableName()` to start from the beginning or mark an invalid variable name.
pub const INVALID_VARIABLE_NAME: &[u16] = &[];

/// UEFI variable id struct.
///
/// UEFI uses a variable name string and vendor GUID to uniquely identify a variable.
///
/// `Clone` falls back to an invalid `name` if memory allocation fails; use
/// [`VariableId::try_clone`] when allocation failure must be detected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableId {
    /// Variable name string.
    pub name: EfiString,
    /// Vendor GUID for the variable.
    pub vendor_guid: EfiGuid,
}

impl VariableId {
    /// Creates a new `VariableId` from a name and vendor GUID.
    pub fn new(name: EfiString, vendor_guid: EfiGuid) -> Self {
        Self { name, vendor_guid }
    }

    /// Fallibly clones this `VariableId`, returning `None` if memory allocation fails.
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self { name: self.name.try_clone()?, vendor_guid: self.vendor_guid })
    }

    /// Checks if `VariableId` has valid EFI variable name.
    pub fn is_valid(&self) -> bool {
        self.name != INVALID_VARIABLE_NAME
    }

    /// Marks `VariableId` as invalid.
    pub fn invalidate(&mut self) {
        self.name = EfiString::from_utf16(INVALID_VARIABLE_NAME);
    }
}

impl Default for VariableId {
    fn default() -> Self {
        Self { name: EfiString::new(), vendor_guid: EfiGuid::new(0, 0, 0, [0; 8]) }
    }
}

impl PartialOrd for VariableId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Orders by UTF-8 name bytes, then by GUID wire bytes; only meant for sorting.
impl Ord for VariableId {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.name.as_bytes().cmp(other.name.as_bytes()) {
            Ordering::Equal => self.vendor_guid.cmp(&other.vendor_guid),
            ord => ord,
        }
    }
}

/// Variable value type alias.
pub type VariableValue = fbl::Vector<u8>;

/// Fallibly duplicates `source`, returning `None` if memory allocation fails.
pub fn try_copy_variable_value(source: &VariableValue) -> Option<VariableValue> {
    fbl::Vector::try_from_iter(source.iter().copied()).ok()
}

/// UEFI variable representation: Id and Value.
pub struct Variable {
    /// Variable identifier (name and vendor GUID).
    pub id: VariableId,
    /// Variable byte value.
    pub value: VariableValue,
}

impl Variable {
    /// Constructs a `Variable` by taking ownership of `id` and `value`.
    pub fn new(id: VariableId, value: VariableValue) -> Self {
        Self { id, value }
    }

    /// Fallibly clones this `Variable`, returning `None` if memory allocation fails.
    ///
    /// Prefer this over [`Clone::clone`] before passing a value to UEFI `SetVariable`, because
    /// `Clone::clone` falls back to an empty value on allocation failure, which `SetVariable`
    /// interprets as deleting the variable.
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self { id: self.id.try_clone()?, value: try_copy_variable_value(&self.value)? })
    }
}

/// Deep-copies `id` and `value`.
///
/// Warning: if memory allocation fails, `id.name` becomes invalid or `value` silently becomes
/// empty (`len == 0`). Passing a 0-byte value to UEFI `SetVariable` deletes the variable, so
/// prefer [`Variable::try_clone`] when allocation failure must be detected.
impl Clone for Variable {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            value: try_copy_variable_value(&self.value).unwrap_or_default(),
        }
    }
}

impl core::fmt::Debug for Variable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Variable").field("id", &self.id).field("value", &&self.value[..]).finish()
    }
}

impl PartialEq for Variable {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.value[..] == other.value[..]
    }
}

impl Eq for Variable {}

#[cfg(test)]
mod tests {
    use super::*;

    const EFI_GUID_0: EfiGuid = EfiGuid::new(0x0, 0x0, 0x0, [0x0; 8]);

    fn variable_id_fixture() -> [VariableId; 14] {
        let name_ctrl: [u16; 7] =
            [b'a' as u16, b'\t' as u16, b'b' as u16, b'\n' as u16, b'c' as u16, 0x0001, 0x0002];
        let name_mixed: [u16; 12] = [
            b'a' as u16,
            b'b' as u16,
            b'c' as u16,
            b'D' as u16,
            b'E' as u16,
            b'F' as u16,
            b'1' as u16,
            b'2' as u16,
            b'3' as u16,
            b'!' as u16,
            b'@' as u16,
            b'#' as u16,
        ];
        let utf16_name = |s: &str| {
            let units = fbl::Vector::try_from_iter(s.encode_utf16()).unwrap();
            EfiString::from_utf16(&units[..])
        };
        let name_var0: [u16; 4] = [b'v' as u16, b'a' as u16, b'r' as u16, b'0' as u16];
        let name_var1: [u16; 4] = [b'v' as u16, b'a' as u16, b'r' as u16, b'1' as u16];
        let guid_nz = EfiGuid::new(
            0x00010203,
            0x0405,
            0x0607,
            [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f],
        );

        [
            VariableId::new(EfiString::from_utf16(&[]), EFI_GUID_0),
            VariableId::new(EfiString::from_utf16(&[]), EfiGuid::new(0x1, 0x0, 0x0, [0x0; 8])),
            VariableId::new(EfiString::from_utf16(&name_ctrl), EFI_GUID_0),
            VariableId::new(EfiString::from_utf16(&name_mixed), EFI_GUID_0),
            VariableId::new(utf16_name("abcDEF123!@#Δ☹☼"), guid_nz),
            VariableId::new(utf16_name("abcDEF123!@#Δ☹☼1"), guid_nz),
            VariableId::new(utf16_name("abcDEF123!@#Δ☹☼2"), guid_nz),
            VariableId::new(EfiString::from_utf16(&name_var0), EFI_GUID_0),
            VariableId::new(
                EfiString::from_utf16(&name_var0),
                EfiGuid::new(0x0, 0x0, 0x1, [0x0; 8]),
            ),
            VariableId::new(
                EfiString::from_utf16(&name_var0),
                EfiGuid::new(0x0, 0x0, 0x1, [0x1, 0, 0, 0, 0, 0, 0, 0]),
            ),
            VariableId::new(
                EfiString::from_utf16(&name_var0),
                EfiGuid::new(0x0, 0x1, 0x0, [0x0; 8]),
            ),
            // In little-endian wire byte order, data1 = 0x100 ([0x00, 0x01, 0, 0]) precedes
            // data1 = 0x1 ([0x01, 0x00, 0, 0]), catching regressions to field-wise ordering.
            VariableId::new(
                EfiString::from_utf16(&name_var0),
                EfiGuid::new(0x100, 0x0, 0x0, [0x0; 8]),
            ),
            VariableId::new(
                EfiString::from_utf16(&name_var0),
                EfiGuid::new(0x1, 0x0, 0x0, [0x0; 8]),
            ),
            VariableId::new(EfiString::from_utf16(&name_var1), EFI_GUID_0),
        ]
    }

    fn variable_fixture() -> [Variable; 14] {
        let mut ids = variable_id_fixture().into_iter();
        let mut values = [
            fbl::Vector::try_from_iter([0x00]).unwrap(),
            fbl::Vector::try_from_iter([0x01]).unwrap(),
            fbl::Vector::try_from_iter([0x00]).unwrap(),
            fbl::Vector::try_from_iter([0x02]).unwrap(),
            fbl::Vector::try_from_iter([0x0d]).unwrap(),
            fbl::Vector::try_from_iter([0x0e]).unwrap(),
            fbl::Vector::try_from_iter([0x0f]).unwrap(),
            fbl::Vector::try_from_iter([0x03]).unwrap(),
            fbl::Vector::try_from_iter([0x04]).unwrap(),
            fbl::Vector::try_from_iter([0x05, 0x06]).unwrap(),
            fbl::Vector::try_from_iter([0x07, 0x08, 0x09]).unwrap(),
            fbl::Vector::try_from_iter([0x0a]).unwrap(),
            fbl::Vector::try_from_iter([0x0b]).unwrap(),
            fbl::Vector::try_from_iter([0x0c]).unwrap(),
        ]
        .into_iter();
        core::array::from_fn(|_| Variable::new(ids.next().unwrap(), values.next().unwrap()))
    }

    #[test]
    fn test_default_invalid() {
        assert!(!VariableId::default().is_valid());
    }

    #[test]
    fn test_invalidate_result() {
        let test_utf16: [u16; 4] = [b't' as u16, b'e' as u16, b's' as u16, b't' as u16];
        let mut id = VariableId::new(EfiString::from_utf16(&test_utf16), EFI_GUID_0);
        id.invalidate();
        assert!(!id.is_valid());
    }

    #[test]
    fn test_eq() {
        let input = variable_id_fixture();
        for a in &input {
            let copy = VariableId::new(
                EfiString::from_utf16(a.name.as_utf16()),
                EfiGuid::new(
                    a.vendor_guid.data1,
                    a.vendor_guid.data2,
                    a.vendor_guid.data3,
                    a.vendor_guid.data4,
                ),
            );
            assert_eq!(*a, copy);
        }
    }

    #[test]
    fn test_ne() {
        let input = variable_id_fixture();
        for (i, a) in input.iter().enumerate() {
            for b in &input[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn test_lt_true() {
        let input = variable_id_fixture();
        for (i, a) in input.iter().enumerate() {
            for b in &input[i + 1..] {
                assert!(a < b);
            }
        }
    }

    #[test]
    fn test_lt_false() {
        let input = variable_id_fixture();
        for a in &input {
            assert!(!(a < a));
        }
    }

    #[test]
    fn test_variable_value_copy() {
        for input in variable_fixture() {
            let src = &input.value;
            let dst = try_copy_variable_value(src).unwrap();
            assert_eq!(&src[..], &dst[..]);
        }
    }

    #[test]
    fn test_constructor() {
        for input in variable_fixture() {
            let variable =
                Variable::new(input.id.clone(), try_copy_variable_value(&input.value).unwrap());
            assert_eq!(variable.id, input.id);
            assert_eq!(&variable.value[..], &input.value[..]);
        }
    }

    #[test]
    fn test_copy_constructor() {
        for input in variable_fixture() {
            let variable = input.clone();
            assert_eq!(variable.id, input.id);
            assert_eq!(&variable.value[..], &input.value[..]);

            let fallible = input.try_clone().unwrap();
            assert_eq!(fallible, input);
        }
    }

    #[test]
    fn test_move_constructor() {
        for input in variable_fixture() {
            let tmp_variable = input.clone();
            let variable = tmp_variable;
            assert_eq!(variable.id, input.id);
            assert_eq!(&variable.value[..], &input.value[..]);
        }
    }

    #[test]
    fn test_copy_assignment() {
        for input in variable_fixture() {
            let mut variable = Variable::new(VariableId::default(), VariableValue::new());
            variable.clone_from(&input);
            assert_eq!(variable.id, input.id);
            assert_eq!(&variable.value[..], &input.value[..]);
        }
    }

    #[test]
    fn test_move_assignment() {
        for input in variable_fixture() {
            let tmp_variable = input.clone();
            let mut variable = Variable::new(VariableId::default(), VariableValue::new());
            assert_eq!(variable.id, VariableId::default());
            variable = tmp_variable;
            assert_eq!(variable.id, input.id);
            assert_eq!(&variable.value[..], &input.value[..]);
        }
    }
}
