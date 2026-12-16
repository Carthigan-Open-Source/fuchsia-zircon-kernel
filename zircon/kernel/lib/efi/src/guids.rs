// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! UEFI GUID constants, byte ordering, and comparisons.

use core::{cmp, hash};

use crate::EfiGuid;

const _: () = assert!(core::mem::size_of::<EfiGuid>() == 16, "Unexpected efi_guid size");

impl EfiGuid {
    /// Creates a new [`EfiGuid`] from its component fields.
    #[inline]
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self { data1, data2, data3, data4 }
    }

    /// Returns the 16-byte UEFI little-endian wire representation of this [`EfiGuid`].
    #[inline]
    pub const fn to_bytes(&self) -> [u8; 16] {
        let d1 = self.data1.to_le_bytes();
        let d2 = self.data2.to_le_bytes();
        let d3 = self.data3.to_le_bytes();
        let d4 = self.data4;
        [
            d1[0], d1[1], d1[2], d1[3], d2[0], d2[1], d3[0], d3[1], d4[0], d4[1], d4[2], d4[3],
            d4[4], d4[5], d4[6], d4[7],
        ]
    }
}

impl PartialOrd for EfiGuid {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EfiGuid {
    #[inline]
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.to_bytes().cmp(&other.to_bytes())
    }
}

impl hash::Hash for EfiGuid {
    #[inline]
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.to_bytes().hash(state);
    }
}

/// UEFI Block I/O Protocol GUID (`EFI_BLOCK_IO_PROTOCOL_GUID`).
pub const BLOCK_IO_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x964e5b21, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`BLOCK_IO_PROTOCOL_GUID`].
pub const EFI_BLOCK_IO_PROTOCOL_GUID: EfiGuid = BLOCK_IO_PROTOCOL_GUID;
/// Alias for [`BLOCK_IO_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const BlockIoProtocol: EfiGuid = BLOCK_IO_PROTOCOL_GUID;

/// UEFI Device Path Protocol GUID (`EFI_DEVICE_PATH_PROTOCOL_GUID`).
pub const DEVICE_PATH_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x09576e91, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`DEVICE_PATH_PROTOCOL_GUID`].
pub const EFI_DEVICE_PATH_PROTOCOL_GUID: EfiGuid = DEVICE_PATH_PROTOCOL_GUID;
/// Alias for [`DEVICE_PATH_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const DevicePathProtocol: EfiGuid = DEVICE_PATH_PROTOCOL_GUID;

/// UEFI Device Path to Text Protocol GUID (`EFI_DEVICE_PATH_TO_TEXT_PROTOCOL_GUID`).
pub const DEVICE_PATH_TO_TEXT_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x8b843e20, 0x8132, 0x4852, [0x90, 0xcc, 0x55, 0x1a, 0x4e, 0x4a, 0x7f, 0x1c]);
/// Alias for [`DEVICE_PATH_TO_TEXT_PROTOCOL_GUID`].
pub const EFI_DEVICE_PATH_TO_TEXT_PROTOCOL_GUID: EfiGuid = DEVICE_PATH_TO_TEXT_PROTOCOL_GUID;
/// Alias for [`DEVICE_PATH_TO_TEXT_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const DevicePathToTextProtocol: EfiGuid = DEVICE_PATH_TO_TEXT_PROTOCOL_GUID;

/// UEFI Disk I/O Protocol GUID (`EFI_DISK_IO_PROTOCOL_GUID`).
pub const DISK_IO_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0xce345171, 0xba0b, 0x11d2, [0x8e, 0x4f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`DISK_IO_PROTOCOL_GUID`].
pub const EFI_DISK_IO_PROTOCOL_GUID: EfiGuid = DISK_IO_PROTOCOL_GUID;
/// Alias for [`DISK_IO_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const DiskIoProtocol: EfiGuid = DISK_IO_PROTOCOL_GUID;

/// UEFI Driver Binding Protocol GUID (`EFI_DRIVER_BINDING_PROTOCOL_GUID`).
pub const DRIVER_BINDING_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x18a031ab, 0xb443, 0x4d1a, [0xa5, 0xc0, 0x0c, 0x09, 0x26, 0x1e, 0x9f, 0x71]);
/// Alias for [`DRIVER_BINDING_PROTOCOL_GUID`].
pub const EFI_DRIVER_BINDING_PROTOCOL_GUID: EfiGuid = DRIVER_BINDING_PROTOCOL_GUID;
/// Alias for [`DRIVER_BINDING_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const DriverBindingProtocol: EfiGuid = DRIVER_BINDING_PROTOCOL_GUID;

/// UEFI File Info GUID (`EFI_FILE_INFO_GUID`).
pub const FILE_INFO_GUID: EfiGuid =
    EfiGuid::new(0x09576e92, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`FILE_INFO_GUID`].
pub const EFI_FILE_INFO_GUID: EfiGuid = FILE_INFO_GUID;
/// Alias for [`FILE_INFO_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const FileInfoGuid: EfiGuid = FILE_INFO_GUID;

/// UEFI File System Info GUID (`EFI_FILE_SYSTEM_INFO_GUID`).
pub const FILE_SYSTEM_INFO_GUID: EfiGuid =
    EfiGuid::new(0x09576e93, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`FILE_SYSTEM_INFO_GUID`].
pub const EFI_FILE_SYSTEM_INFO_GUID: EfiGuid = FILE_SYSTEM_INFO_GUID;
/// Alias for [`FILE_SYSTEM_INFO_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const FileSystemInfoGuid: EfiGuid = FILE_SYSTEM_INFO_GUID;

/// UEFI Graphics Output Protocol GUID (`EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID`).
pub const GRAPHICS_OUTPUT_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x9042a9de, 0x23dc, 0x4a38, [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a]);
/// Alias for [`GRAPHICS_OUTPUT_PROTOCOL_GUID`].
pub const EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID: EfiGuid = GRAPHICS_OUTPUT_PROTOCOL_GUID;
/// Alias for [`GRAPHICS_OUTPUT_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const GraphicsOutputProtocol: EfiGuid = GRAPHICS_OUTPUT_PROTOCOL_GUID;

/// UEFI Loaded Image Protocol GUID (`EFI_LOADED_IMAGE_PROTOCOL_GUID`).
pub const LOADED_IMAGE_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x5b1b31a1, 0x9562, 0x11d2, [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`LOADED_IMAGE_PROTOCOL_GUID`].
pub const EFI_LOADED_IMAGE_PROTOCOL_GUID: EfiGuid = LOADED_IMAGE_PROTOCOL_GUID;
/// Alias for [`LOADED_IMAGE_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const LoadedImageProtocol: EfiGuid = LOADED_IMAGE_PROTOCOL_GUID;

/// UEFI Managed Network Protocol GUID (`EFI_MANAGED_NETWORK_PROTOCOL_GUID`).
pub const MANAGED_NETWORK_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x7ab33a91, 0xace5, 0x4326, [0xb5, 0x72, 0xe7, 0xee, 0x33, 0xd3, 0x9f, 0x16]);
/// Alias for [`MANAGED_NETWORK_PROTOCOL_GUID`].
pub const EFI_MANAGED_NETWORK_PROTOCOL_GUID: EfiGuid = MANAGED_NETWORK_PROTOCOL_GUID;
/// Alias for [`MANAGED_NETWORK_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const ManagedNetworkProtocol: EfiGuid = MANAGED_NETWORK_PROTOCOL_GUID;

/// UEFI PCI Root Bridge I/O Protocol GUID (`EFI_PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID`).
pub const PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x2f707ebb, 0x4a1a, 0x11d4, [0x9a, 0x38, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);
/// Alias for [`PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID`].
pub const EFI_PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID: EfiGuid = PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID;
/// Alias for [`PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const PciRootBridgeIoProtocol: EfiGuid = PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID;

/// UEFI Simple File System Protocol GUID (`EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID`).
pub const SIMPLE_FILE_SYSTEM_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x964e5b22, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`SIMPLE_FILE_SYSTEM_PROTOCOL_GUID`].
pub const EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID: EfiGuid = SIMPLE_FILE_SYSTEM_PROTOCOL_GUID;
/// Alias for [`SIMPLE_FILE_SYSTEM_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const SimpleFileSystemProtocol: EfiGuid = SIMPLE_FILE_SYSTEM_PROTOCOL_GUID;

/// UEFI Simple Network Protocol GUID (`EFI_SIMPLE_NETWORK_PROTOCOL_GUID`).
pub const SIMPLE_NETWORK_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0xa19832b9, 0xac25, 0x11d3, [0x9a, 0x2d, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);
/// Alias for [`SIMPLE_NETWORK_PROTOCOL_GUID`].
pub const EFI_SIMPLE_NETWORK_PROTOCOL_GUID: EfiGuid = SIMPLE_NETWORK_PROTOCOL_GUID;
/// Alias for [`SIMPLE_NETWORK_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const SimpleNetworkProtocol: EfiGuid = SIMPLE_NETWORK_PROTOCOL_GUID;

/// UEFI Simple Text Input Protocol GUID (`EFI_SIMPLE_TEXT_INPUT_PROTOCOL_GUID`).
pub const SIMPLE_TEXT_INPUT_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x387477c1, 0x69c7, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`SIMPLE_TEXT_INPUT_PROTOCOL_GUID`].
pub const EFI_SIMPLE_TEXT_INPUT_PROTOCOL_GUID: EfiGuid = SIMPLE_TEXT_INPUT_PROTOCOL_GUID;
/// Alias for [`SIMPLE_TEXT_INPUT_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const SimpleTextInputProtocol: EfiGuid = SIMPLE_TEXT_INPUT_PROTOCOL_GUID;

/// UEFI Simple Text Output Protocol GUID (`EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID`).
pub const SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x387477c2, 0x69c7, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
/// Alias for [`SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID`].
pub const EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID: EfiGuid = SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID;
/// Alias for [`SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const SimpleTextOutputProtocol: EfiGuid = SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID;

/// UEFI USB I/O Protocol GUID (`EFI_USB_IO_PROTOCOL_GUID`).
pub const USB_IO_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x2b2f68d6, 0x0cd2, 0x44cf, [0x8e, 0x8b, 0xbb, 0xa2, 0x0b, 0x1b, 0x5b, 0x75]);
/// Alias for [`USB_IO_PROTOCOL_GUID`].
pub const EFI_USB_IO_PROTOCOL_GUID: EfiGuid = USB_IO_PROTOCOL_GUID;
/// Alias for [`USB_IO_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const UsbIoProtocol: EfiGuid = USB_IO_PROTOCOL_GUID;

/// UEFI Serial I/O Protocol GUID (`EFI_SERIAL_IO_PROTOCOL_GUID`).
pub const SERIAL_IO_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0xbb25cf6f, 0xf1d4, 0x11d2, [0x9a, 0x0c, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0xfd]);
/// Alias for [`SERIAL_IO_PROTOCOL_GUID`].
pub const EFI_SERIAL_IO_PROTOCOL_GUID: EfiGuid = SERIAL_IO_PROTOCOL_GUID;
/// Alias for [`SERIAL_IO_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const SerialIoProtocol: EfiGuid = SERIAL_IO_PROTOCOL_GUID;

/// UEFI Shell Parameters Protocol GUID (`EFI_SHELL_PARAMETERS_PROTOCOL_GUID`).
pub const SHELL_PARAMETERS_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x752f3136, 0x4e16, 0x4fdc, [0xa2, 0x2a, 0xe5, 0xf4, 0x68, 0x12, 0xf4, 0xca]);
/// Alias for [`SHELL_PARAMETERS_PROTOCOL_GUID`].
pub const EFI_SHELL_PARAMETERS_PROTOCOL_GUID: EfiGuid = SHELL_PARAMETERS_PROTOCOL_GUID;
/// Alias for [`SHELL_PARAMETERS_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const ShellParametersProtocol: EfiGuid = SHELL_PARAMETERS_PROTOCOL_GUID;

/// UEFI TCG2 Protocol GUID (`EFI_TCG2_PROTOCOL_GUID`).
pub const TCG2_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x607f766c, 0x7455, 0x42be, [0x93, 0x0b, 0xe4, 0xd7, 0x6d, 0xb2, 0x72, 0x0f]);
/// Alias for [`TCG2_PROTOCOL_GUID`].
pub const EFI_TCG2_PROTOCOL_GUID: EfiGuid = TCG2_PROTOCOL_GUID;
/// Alias for [`TCG2_PROTOCOL_GUID`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const Tcg2Protocol: EfiGuid = TCG2_PROTOCOL_GUID;

/// UEFI Global Variable Vendor GUID (`EFI_GLOBAL_VARIABLE`).
pub const EFI_GLOBAL_VARIABLE: EfiGuid =
    EfiGuid::new(0x8be4df61, 0x93ca, 0x11d2, [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c]);
/// Alias for [`EFI_GLOBAL_VARIABLE`].
pub const GLOBAL_VARIABLE_GUID: EfiGuid = EFI_GLOBAL_VARIABLE;
/// Alias for [`EFI_GLOBAL_VARIABLE`] matching `guids.c`.
#[allow(non_upper_case_globals)]
pub const GlobalVariableGuid: EfiGuid = EFI_GLOBAL_VARIABLE;

/// ACPI 1.0 RSDP Configuration Table GUID (`ACPI_TABLE_GUID`).
pub const ACPI_TABLE_GUID: EfiGuid =
    EfiGuid::new(0xeb9d2d30, 0x2d88, 0x11d3, [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);

/// ACPI 2.0+ RSDP Configuration Table GUID (`ACPI_20_TABLE_GUID`).
pub const ACPI_20_TABLE_GUID: EfiGuid =
    EfiGuid::new(0x8868e871, 0xe4f1, 0x11d3, [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81]);

/// SMBIOS 2.x Configuration Table GUID (`SMBIOS_TABLE_GUID`).
pub const SMBIOS_TABLE_GUID: EfiGuid =
    EfiGuid::new(0xeb9d2d31, 0x2d88, 0x11d3, [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);

/// SMBIOS 3.0+ Configuration Table GUID (`SMBIOS3_TABLE_GUID`).
pub const SMBIOS3_TABLE_GUID: EfiGuid =
    EfiGuid::new(0xf2fd1544, 0x9794, 0x4a2c, [0x99, 0x2e, 0xe5, 0xbb, 0xcf, 0x20, 0xe3, 0x94]);

/// UEFI Memory Attributes Table GUID (`EFI_MEMORY_ATTRIBUTES_GUID`).
pub const EFI_MEMORY_ATTRIBUTES_GUID: EfiGuid =
    EfiGuid::new(0xdcfa911d, 0x26eb, 0x469f, [0xa2, 0x20, 0x38, 0xb7, 0xdc, 0x46, 0x12, 0x20]);

/// Event group signaled on `ExitBootServices()` (`EFI_EVENT_GROUP_EXIT_BOOT_SERVICES`).
pub const EFI_EVENT_GROUP_EXIT_BOOT_SERVICES: EfiGuid =
    EfiGuid::new(0x27abf055, 0xb1b8, 0x4c26, [0x80, 0x48, 0x74, 0x8f, 0x37, 0xba, 0xa2, 0xdf]);

/// Event group signaled on `SetVirtualAddressMap()` (`EFI_EVENT_GROUP_VIRTUAL_ADDRESS_CHANGE`).
pub const EFI_EVENT_GROUP_VIRTUAL_ADDRESS_CHANGE: EfiGuid =
    EfiGuid::new(0x13fa7698, 0xc831, 0x49c7, [0x87, 0xea, 0x8f, 0x43, 0xfc, 0xc2, 0x51, 0x96]);

/// Event group signaled when the memory map changes (`EFI_EVENT_GROUP_MEMORY_MAP_CHANGE`).
pub const EFI_EVENT_GROUP_MEMORY_MAP_CHANGE: EfiGuid =
    EfiGuid::new(0x78bee926, 0x692f, 0x48fd, [0x9e, 0xdb, 0x01, 0x42, 0x2e, 0xf0, 0xd7, 0xab]);

/// Event group signaled when the system is ready to boot (`EFI_EVENT_GROUP_READY_TO_BOOT`).
pub const EFI_EVENT_GROUP_READY_TO_BOOT: EfiGuid =
    EfiGuid::new(0x7ce88fb3, 0x4bd7, 0x4679, [0x87, 0xa8, 0xa8, 0xd8, 0xde, 0xe5, 0x0d, 0x2b]);

/// UEFI Serial Terminal Device Type GUID (`EFI_SERIAL_TERMINAL_DEVICE_TYPE_GUID`).
pub const EFI_SERIAL_TERMINAL_DEVICE_TYPE_GUID: EfiGuid =
    EfiGuid::new(0x6ad9a60f, 0x5815, 0x4c7c, [0x8a, 0x10, 0x50, 0x53, 0xd2, 0xbf, 0x7a, 0x1b]);

/// UEFI TCPv6 Service Binding Protocol GUID (`EFI_TCP6_SERVICE_BINDING_PROTOCOL_GUID`).
pub const EFI_TCP6_SERVICE_BINDING_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0xec20eb79, 0x6c1a, 0x4664, [0x9a, 0x0d, 0xd2, 0xe4, 0xcc, 0x16, 0xd6, 0x64]);

/// UEFI TCPv6 Protocol GUID (`EFI_TCP6_PROTOCOL_GUID`).
pub const EFI_TCP6_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x46e44855, 0xbd60, 0x4ab7, [0xab, 0x0d, 0xa6, 0x79, 0xb9, 0x44, 0x7d, 0x77]);

/// UEFI HII Package List Protocol GUID (`EFI_HII_PACKAGE_LIST_PROTOCOL_GUID`).
pub const EFI_HII_PACKAGE_LIST_PROTOCOL_GUID: EfiGuid =
    EfiGuid::new(0x6a1ee763, 0xd47a, 0x43b4, [0xaa, 0xbe, 0xef, 0x1d, 0xe2, 0xab, 0x56, 0xfc]);

/// UEFI Hardware Error Variable Vendor GUID (`EFI_HARDWARE_ERROR_VARIABLE`).
pub const EFI_HARDWARE_ERROR_VARIABLE: EfiGuid =
    EfiGuid::new(0x414e6bdd, 0xe47b, 0x47cc, [0xb2, 0x44, 0xbb, 0x61, 0x02, 0x0c, 0xf5, 0x16]);

/// UEFI Capsule Report Variable Vendor GUID (`EFI_CAPSULE_REPORT_GUID`).
pub const EFI_CAPSULE_REPORT_GUID: EfiGuid =
    EfiGuid::new(0x39b68c46, 0xf7fb, 0x441b, [0xb6, 0xec, 0x16, 0xb0, 0xf6, 0x98, 0x21, 0xf3]);

/// EFI Variable Vendor GUID for Zircon Crash Log (`ZIRCON_VENDOR_GUID`).
pub const ZIRCON_VENDOR_GUID: EfiGuid =
    EfiGuid::new(0x82305eb2, 0xd39e, 0x4575, [0xa0, 0xc8, 0x6c, 0x20, 0x72, 0xd0, 0x84, 0x4c]);

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use super::*;
    use crate::{
        EFI_ERROR_MASK, EFI_INVALID_PARAMETER, EFI_LOAD_ERROR, EFI_NOT_FOUND, EFI_SUCCESS,
        ZIRCON_CRASHLOG_EFIVAR, efi_err, efi_error,
    };

    const TEST_GUIDS: [EfiGuid; 23] = [
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0000, [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0100, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0000, 0x0001, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0100, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000000, 0x0001, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x01000000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00010000, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000100, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x00000001, 0x0000, 0x0000, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        EfiGuid::new(0x01020304, 0x0506, 0x0708, [0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10]),
        EfiGuid::new(0x01234567, 0x89ab, 0xcdef, [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xee]),
        EfiGuid::new(0x01234567, 0x89ab, 0xcdef, [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]),
        EfiGuid::new(0xf1234567, 0x89ab, 0xcdef, [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]),
        EfiGuid::new(0x1fffffff, 0x89ab, 0xcdef, [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]),
        EfiGuid::new(0xffffffff, 0xffff, 0xffff, [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
    ];

    /// Make sure struct is packed.
    #[test]
    fn test_guid_size() {
        let struct_size = size_of::<EfiGuid>();
        let members_size =
            size_of::<u32>() + size_of::<u16>() + size_of::<u16>() + size_of::<[u8; 8]>();
        assert_eq!(struct_size, members_size);
    }

    #[test]
    fn test_guid_equal() {
        for guid in &TEST_GUIDS {
            let copy = EfiGuid::new(guid.data1, guid.data2, guid.data3, guid.data4);
            assert_eq!(*guid, copy);
        }
    }

    #[test]
    fn test_guid_not_equal() {
        for i in 0..TEST_GUIDS.len() {
            for j in (i + 1)..TEST_GUIDS.len() {
                assert_ne!(TEST_GUIDS[i], TEST_GUIDS[j]);
            }
        }
    }

    #[test]
    fn test_guid_less_than() {
        for i in 0..TEST_GUIDS.len() {
            for j in (i + 1)..TEST_GUIDS.len() {
                assert!(TEST_GUIDS[i] < TEST_GUIDS[j]);
            }
        }
    }

    #[test]
    fn test_efi_err_and_error() {
        assert_eq!(EFI_SUCCESS, 0);
        assert!(!efi_error(EFI_SUCCESS));

        assert_eq!(EFI_LOAD_ERROR, EFI_ERROR_MASK | 1);
        assert_eq!(EFI_INVALID_PARAMETER, efi_err(2));
        assert_eq!(EFI_NOT_FOUND, efi_err(14));
        assert!(efi_error(EFI_LOAD_ERROR));
        assert!(efi_error(EFI_INVALID_PARAMETER));
        assert!(efi_error(EFI_NOT_FOUND));
    }

    #[test]
    fn test_guid_constants() {
        // SAFETY: The `kEfi*` symbols and `guids.c` globals are immutable C constants linked from
        // `efi_bindgen.c` and `guids.c`.
        unsafe {
            assert_eq!(ACPI_TABLE_GUID, crate::efi_bindings::kEfiAcpiTableGuid);
            assert_eq!(ACPI_20_TABLE_GUID, crate::efi_bindings::kEfiAcpi20TableGuid);
            assert_eq!(SMBIOS_TABLE_GUID, crate::efi_bindings::kEfiSmbiosTableGuid);
            assert_eq!(SMBIOS3_TABLE_GUID, crate::efi_bindings::kEfiSmbios3TableGuid);
            assert_eq!(EFI_MEMORY_ATTRIBUTES_GUID, crate::efi_bindings::kEfiMemoryAttributesGuid);
            assert_eq!(
                EFI_EVENT_GROUP_EXIT_BOOT_SERVICES,
                crate::efi_bindings::kEfiEventGroupExitBootServices
            );
            assert_eq!(
                EFI_EVENT_GROUP_VIRTUAL_ADDRESS_CHANGE,
                crate::efi_bindings::kEfiEventGroupVirtualAddressChange
            );
            assert_eq!(
                EFI_EVENT_GROUP_MEMORY_MAP_CHANGE,
                crate::efi_bindings::kEfiEventGroupMemoryMapChange
            );
            assert_eq!(
                EFI_EVENT_GROUP_READY_TO_BOOT,
                crate::efi_bindings::kEfiEventGroupReadyToBoot
            );
            assert_eq!(
                EFI_HII_PACKAGE_LIST_PROTOCOL_GUID,
                crate::efi_bindings::kEfiHiiPackageListProtocolGuid
            );
            assert_eq!(EFI_HARDWARE_ERROR_VARIABLE, crate::efi_bindings::kEfiHardwareErrorVariable);
            assert_eq!(EFI_CAPSULE_REPORT_GUID, crate::efi_bindings::kEfiCapsuleReportGuid);
            assert_eq!(ZIRCON_VENDOR_GUID, crate::efi_bindings::kEfiZirconVendorGuid);
            assert_eq!(ZIRCON_CRASHLOG_EFIVAR, crate::efi_bindings::kEfiZirconCrashlogEfivar);
            assert_eq!(
                EFI_SERIAL_TERMINAL_DEVICE_TYPE_GUID,
                crate::efi_bindings::kEfiSerialTerminalDeviceTypeGuid
            );
            assert_eq!(
                EFI_TCP6_SERVICE_BINDING_PROTOCOL_GUID,
                crate::efi_bindings::kEfiTcp6ServiceBindingProtocolGuid
            );
            assert_eq!(EFI_TCP6_PROTOCOL_GUID, crate::efi_bindings::kEfiTcp6ProtocolGuid);

            assert_eq!(crate::efi_bindings::BlockIoProtocol, BLOCK_IO_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::DevicePathProtocol, DEVICE_PATH_PROTOCOL_GUID);
            assert_eq!(
                crate::efi_bindings::DevicePathToTextProtocol,
                DEVICE_PATH_TO_TEXT_PROTOCOL_GUID
            );
            assert_eq!(crate::efi_bindings::DiskIoProtocol, DISK_IO_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::DriverBindingProtocol, DRIVER_BINDING_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::FileInfoGuid, FILE_INFO_GUID);
            assert_eq!(crate::efi_bindings::FileSystemInfoGuid, FILE_SYSTEM_INFO_GUID);
            assert_eq!(crate::efi_bindings::GraphicsOutputProtocol, GRAPHICS_OUTPUT_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::LoadedImageProtocol, LOADED_IMAGE_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::ManagedNetworkProtocol, MANAGED_NETWORK_PROTOCOL_GUID);
            assert_eq!(
                crate::efi_bindings::PciRootBridgeIoProtocol,
                PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID
            );
            assert_eq!(
                crate::efi_bindings::SimpleFileSystemProtocol,
                SIMPLE_FILE_SYSTEM_PROTOCOL_GUID
            );
            assert_eq!(crate::efi_bindings::SimpleNetworkProtocol, SIMPLE_NETWORK_PROTOCOL_GUID);
            assert_eq!(
                crate::efi_bindings::SimpleTextInputProtocol,
                SIMPLE_TEXT_INPUT_PROTOCOL_GUID
            );
            assert_eq!(
                crate::efi_bindings::SimpleTextOutputProtocol,
                SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID
            );
            assert_eq!(crate::efi_bindings::UsbIoProtocol, USB_IO_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::SerialIoProtocol, SERIAL_IO_PROTOCOL_GUID);
            assert_eq!(
                crate::efi_bindings::ShellParametersProtocol,
                SHELL_PARAMETERS_PROTOCOL_GUID
            );
            assert_eq!(crate::efi_bindings::Tcg2Protocol, TCG2_PROTOCOL_GUID);
            assert_eq!(crate::efi_bindings::GlobalVariableGuid, GLOBAL_VARIABLE_GUID);
        }

        assert_eq!(BlockIoProtocol, BLOCK_IO_PROTOCOL_GUID);
        assert_eq!(DevicePathProtocol, DEVICE_PATH_PROTOCOL_GUID);
        assert_eq!(DevicePathToTextProtocol, DEVICE_PATH_TO_TEXT_PROTOCOL_GUID);
        assert_eq!(DiskIoProtocol, DISK_IO_PROTOCOL_GUID);
        assert_eq!(DriverBindingProtocol, DRIVER_BINDING_PROTOCOL_GUID);
        assert_eq!(FileInfoGuid, FILE_INFO_GUID);
        assert_eq!(FileSystemInfoGuid, FILE_SYSTEM_INFO_GUID);
        assert_eq!(GraphicsOutputProtocol, GRAPHICS_OUTPUT_PROTOCOL_GUID);
        assert_eq!(LoadedImageProtocol, LOADED_IMAGE_PROTOCOL_GUID);
        assert_eq!(ManagedNetworkProtocol, MANAGED_NETWORK_PROTOCOL_GUID);
        assert_eq!(PciRootBridgeIoProtocol, PCI_ROOT_BRIDGE_IO_PROTOCOL_GUID);
        assert_eq!(SimpleFileSystemProtocol, SIMPLE_FILE_SYSTEM_PROTOCOL_GUID);
        assert_eq!(SimpleNetworkProtocol, SIMPLE_NETWORK_PROTOCOL_GUID);
        assert_eq!(SimpleTextInputProtocol, SIMPLE_TEXT_INPUT_PROTOCOL_GUID);
        assert_eq!(SimpleTextOutputProtocol, SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID);
        assert_eq!(UsbIoProtocol, USB_IO_PROTOCOL_GUID);
        assert_eq!(SerialIoProtocol, SERIAL_IO_PROTOCOL_GUID);
        assert_eq!(ShellParametersProtocol, SHELL_PARAMETERS_PROTOCOL_GUID);
        assert_eq!(Tcg2Protocol, TCG2_PROTOCOL_GUID);
        assert_eq!(GlobalVariableGuid, GLOBAL_VARIABLE_GUID);
        assert_eq!(GLOBAL_VARIABLE_GUID, EFI_GLOBAL_VARIABLE);
    }
}
