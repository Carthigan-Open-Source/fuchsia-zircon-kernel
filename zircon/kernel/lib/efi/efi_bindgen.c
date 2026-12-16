// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "efi_bindgen.h"

const efi_guid kEfiAcpiTableGuid = ACPI_TABLE_GUID;
const efi_guid kEfiAcpi20TableGuid = ACPI_20_TABLE_GUID;
const efi_guid kEfiSmbiosTableGuid = SMBIOS_TABLE_GUID;
const efi_guid kEfiSmbios3TableGuid = SMBIOS3_TABLE_GUID;
const efi_guid kEfiMemoryAttributesGuid = EFI_MEMORY_ATTRIBUTES_GUID;
const efi_guid kEfiEventGroupExitBootServices = EFI_EVENT_GROUP_EXIT_BOOT_SERVICES;
const efi_guid kEfiEventGroupVirtualAddressChange = EFI_EVENT_GROUP_VIRTUAL_ADDRESS_CHANGE;
const efi_guid kEfiEventGroupMemoryMapChange = EFI_EVENT_GROUP_MEMORY_MAP_CHANGE;
const efi_guid kEfiEventGroupReadyToBoot = EFI_EVENT_GROUP_READY_TO_BOOT;
const efi_guid kEfiHiiPackageListProtocolGuid = EFI_HII_PACKAGE_LIST_PROTOCOL_GUID;
const efi_guid kEfiHardwareErrorVariable = EFI_HARDWARE_ERROR_VARIABLE;
const efi_guid kEfiCapsuleReportGuid = EFI_CAPSULE_REPORT_GUID;
const efi_guid kEfiZirconVendorGuid = ZIRCON_VENDOR_GUID;
const char16_t kEfiZirconCrashlogEfivar[9] = ZIRCON_CRASHLOG_EFIVAR;
const efi_guid kEfiSerialTerminalDeviceTypeGuid = EFI_SERIAL_TERMINAL_DEVICE_TYPE_GUID;
const efi_guid kEfiTcp6ServiceBindingProtocolGuid = EFI_TCP6_SERVICE_BINDING_PROTOCOL_GUID;
const efi_guid kEfiTcp6ProtocolGuid = EFI_TCP6_PROTOCOL_GUID;
