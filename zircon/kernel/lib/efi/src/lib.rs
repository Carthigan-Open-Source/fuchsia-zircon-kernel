// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Core UEFI types, status codes, GUIDs, and service tables.
//!
//! # Safety notes for versioned service tables
//!
//! Firmware-provided tables such as [`efi_system_table`], [`efi_boot_services`], and
//! [`efi_runtime_services`] are versioned by `Hdr.Revision` / `Hdr.HeaderSize`. Forming a Rust
//! `&T` reference to these structs assumes the table covers at least `size_of::<T>()` bytes;
//! callers handling older firmware revisions must inspect `Hdr` through raw pointers first.

#![no_std]

use core::fmt;

#[allow(dead_code, non_camel_case_types, non_snake_case, non_upper_case_globals)]
mod efi_bindings {
    include!(rustenv_path::envpath!("EFI_BINDINGS_RS"));
}

pub mod guids;

pub use efi_bindings::{
    CAPSULE_FLAGS_INITIATE_RESET, CAPSULE_FLAGS_PERSIST_ACROSS_RESET,
    CAPSULE_FLAGS_POPULATE_SYSTEM_TABLE, EFI_1_02_SYSTEM_TABLE_REVISION,
    EFI_1_10_SYSTEM_TABLE_REVISION, EFI_2_00_SYSTEM_TABLE_REVISION, EFI_2_10_SYSTEM_TABLE_REVISION,
    EFI_2_20_SYSTEM_TABLE_REVISION, EFI_2_30_SYSTEM_TABLE_REVISION, EFI_2_31_SYSTEM_TABLE_REVISION,
    EFI_2_40_SYSTEM_TABLE_REVISION, EFI_2_50_SYSTEM_TABLE_REVISION, EFI_2_60_SYSTEM_TABLE_REVISION,
    EFI_BOOT_SERVICES_SIGNATURE, EFI_MEMORY_DESCRIPTOR_VERSION,
    EFI_OPEN_PROTOCOL_BY_CHILD_CONTROLLER, EFI_OPEN_PROTOCOL_BY_DRIVER,
    EFI_OPEN_PROTOCOL_BY_HANDLE_PROTOCOL, EFI_OPEN_PROTOCOL_EXCLUSIVE,
    EFI_OPEN_PROTOCOL_GET_PROTOCOL, EFI_OPEN_PROTOCOL_TEST_PROTOCOL,
    EFI_RUNTIME_SERVICES_SIGNATURE, EFI_SYSTEM_TABLE_REVISION, EFI_SYSTEM_TABLE_SIGNATURE,
    EFI_VARIABLE_APPEND_WRITE, EFI_VARIABLE_AUTHENTICATED_WRITE_ACCESS,
    EFI_VARIABLE_BOOTSERVICE_ACCESS, EFI_VARIABLE_HARDWARE_ERROR_RECORD, EFI_VARIABLE_NON_VOLATILE,
    EFI_VARIABLE_RUNTIME_ACCESS, EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS,
    EVT_NOTIFY_SIGNAL, EVT_NOTIFY_WAIT, EVT_RUNTIME, EVT_SIGNAL_EXIT_BOOT_SERVICES,
    EVT_SIGNAL_VIRTUAL_ADDRESS_CHANGE, EVT_TIMER, ZIRCON_CRASHLOG_EFIATTR, char16_t,
    efi_allocate_type, efi_boot_services, efi_capsule_block_descriptor, efi_capsule_header,
    efi_capsule_result_variable_header, efi_configuration_table, efi_device_path_protocol,
    efi_event, efi_event_notify, efi_guid, efi_handle, efi_hii_package_list_header,
    efi_hii_package_list_protocol, efi_image_entry_point, efi_input_key, efi_interface_type,
    efi_ip_addr, efi_ipv4_addr, efi_ipv6_addr, efi_locate_search_type, efi_mac_addr,
    efi_memory_attributes_table_header, efi_memory_descriptor, efi_memory_type,
    efi_open_protocol_information_entry, efi_physical_addr, efi_reset_type, efi_runtime_services,
    efi_simple_text_input_protocol, efi_simple_text_output_protocol, efi_status, efi_system_table,
    efi_table_header, efi_time, efi_time_capabilities, efi_timer_delay, efi_tpl, efi_virtual_addr,
    simple_text_output_mode,
};
pub use guids::*;

/// UEFI GUID structure (`efi_guid`).
pub type EfiGuid = efi_bindings::efi_guid;
/// UEFI status code (`efi_status`).
pub type EfiStatus = efi_bindings::efi_status;
/// UEFI object handle (`efi_handle`).
pub type EfiHandle = efi_bindings::efi_handle;
/// UEFI event handle (`efi_event`).
pub type EfiEvent = efi_bindings::efi_event;
/// UEFI event notification callback (`efi_event_notify`).
pub type EfiEventNotify = efi_bindings::efi_event_notify;
/// UEFI task priority level (`efi_tpl`).
pub type EfiTpl = efi_bindings::efi_tpl;
/// UEFI physical memory address (`efi_physical_addr`).
pub type EfiPhysicalAddr = efi_bindings::efi_physical_addr;
/// UEFI virtual memory address (`efi_virtual_addr`).
pub type EfiVirtualAddr = efi_bindings::efi_virtual_addr;
/// Common UEFI table header (`efi_table_header`).
pub type EfiTableHeader = efi_bindings::efi_table_header;
/// UEFI Boot Services table (`efi_boot_services`).
pub type EfiBootServices = efi_bindings::efi_boot_services;
/// UEFI Runtime Services table (`efi_runtime_services`).
pub type EfiRuntimeServices = efi_bindings::efi_runtime_services;
/// UEFI System Table (`efi_system_table`).
pub type EfiSystemTable = efi_bindings::efi_system_table;
/// UEFI Configuration Table entry (`efi_configuration_table`).
pub type EfiConfigurationTable = efi_bindings::efi_configuration_table;
/// UEFI memory map descriptor (`efi_memory_descriptor`).
pub type EfiMemoryDescriptor = efi_bindings::efi_memory_descriptor;
/// UEFI memory region type (`efi_memory_type`).
pub type EfiMemoryType = efi_bindings::efi_memory_type;
/// UEFI Memory Attributes Table header (`efi_memory_attributes_table_header`).
pub type EfiMemoryAttributesTableHeader = efi_bindings::efi_memory_attributes_table_header;
/// UEFI time representation (`efi_time`).
pub type EfiTime = efi_bindings::efi_time;
/// UEFI real-time clock capabilities (`efi_time_capabilities`).
pub type EfiTimeCapabilities = efi_bindings::efi_time_capabilities;
/// UEFI page allocation strategy (`efi_allocate_type`).
pub type EfiAllocateType = efi_bindings::efi_allocate_type;
/// UEFI protocol interface type (`efi_interface_type`).
pub type EfiInterfaceType = efi_bindings::efi_interface_type;
/// UEFI handle search type (`efi_locate_search_type`).
pub type EfiLocateSearchType = efi_bindings::efi_locate_search_type;
/// UEFI open protocol information entry (`efi_open_protocol_information_entry`).
pub type EfiOpenProtocolInformationEntry = efi_bindings::efi_open_protocol_information_entry;
/// UEFI HII Package List header (`efi_hii_package_list_header`).
pub type EfiHiiPackageListHeader = efi_bindings::efi_hii_package_list_header;
/// UEFI HII Package List Protocol (`efi_hii_package_list_protocol`).
pub type EfiHiiPackageListProtocol = efi_bindings::efi_hii_package_list_protocol;
/// UEFI image entry point signature (`efi_image_entry_point`).
pub type EfiImageEntryPoint = efi_bindings::efi_image_entry_point;
/// UEFI system reset type (`efi_reset_type`).
pub type EfiResetType = efi_bindings::efi_reset_type;
/// UEFI timer delay type (`efi_timer_delay`).
pub type EfiTimerDelay = efi_bindings::efi_timer_delay;
/// UEFI network MAC address (`efi_mac_addr`).
pub type EfiMacAddr = efi_bindings::efi_mac_addr;
/// UEFI IPv4 address (`efi_ipv4_addr`).
pub type EfiIpv4Addr = efi_bindings::efi_ipv4_addr;
/// UEFI IPv6 address (`efi_ipv6_addr`).
pub type EfiIpv6Addr = efi_bindings::efi_ipv6_addr;
/// UEFI IPv4/IPv6 union address (`efi_ip_addr`).
pub type EfiIpAddr = efi_bindings::efi_ip_addr;
/// UEFI capsule scatter-gather block descriptor (`efi_capsule_block_descriptor`).
pub type EfiCapsuleBlockDescriptor = efi_bindings::efi_capsule_block_descriptor;
/// UEFI capsule header (`efi_capsule_header`).
pub type EfiCapsuleHeader = efi_bindings::efi_capsule_header;
/// UEFI capsule report variable header (`efi_capsule_result_variable_header`).
pub type EfiCapsuleResultVariableHeader = efi_bindings::efi_capsule_result_variable_header;
/// UEFI Device Path Protocol (`efi_device_path_protocol`).
pub type EfiDevicePathProtocol = efi_bindings::efi_device_path_protocol;
/// UEFI console input keystroke (`efi_input_key`).
pub type EfiInputKey = efi_bindings::efi_input_key;
/// UEFI Simple Text Input Protocol (`efi_simple_text_input_protocol`).
pub type EfiSimpleTextInputProtocol = efi_bindings::efi_simple_text_input_protocol;
/// UEFI Simple Text Output Protocol (`efi_simple_text_output_protocol`).
pub type EfiSimpleTextOutputProtocol = efi_bindings::efi_simple_text_output_protocol;
/// UEFI Simple Text Output mode state (`simple_text_output_mode`).
pub type SimpleTextOutputMode = efi_bindings::simple_text_output_mode;

/// High-bit mask indicating an EFI error status code.
pub const EFI_ERROR_MASK: EfiStatus = (isize::MAX as usize) + 1;

/// Constructs an EFI error status code from the given error number `n`.
#[inline]
pub const fn efi_err(n: usize) -> EfiStatus {
    EFI_ERROR_MASK | n
}

/// Returns `true` if `v` represents an EFI error status code (high bit set).
#[inline]
pub const fn efi_error(v: EfiStatus) -> bool {
    (v as isize) < 0
}

/// The operation completed successfully.
pub const EFI_SUCCESS: EfiStatus = efi_bindings::kEfiSuccess;
/// The image failed to load.
pub const EFI_LOAD_ERROR: EfiStatus = efi_err(1);
/// A parameter was incorrect.
pub const EFI_INVALID_PARAMETER: EfiStatus = efi_bindings::kEfiInvalidParameter;
/// The operation is not supported.
pub const EFI_UNSUPPORTED: EfiStatus = efi_bindings::kEfiUnsupported;
/// The buffer was not the proper size for the request.
pub const EFI_BAD_BUFFER_SIZE: EfiStatus = efi_err(4);
/// The buffer is not large enough to hold the requested data.
pub const EFI_BUFFER_TOO_SMALL: EfiStatus = efi_err(5);
/// There is no data pending upon return.
pub const EFI_NOT_READY: EfiStatus = efi_err(6);
/// The physical device reported an error while attempting the operation.
pub const EFI_DEVICE_ERROR: EfiStatus = efi_err(7);
/// The device cannot be written to.
pub const EFI_WRITE_PROTECTED: EfiStatus = efi_err(8);
/// A resource has run out.
pub const EFI_OUT_OF_RESOURCES: EfiStatus = efi_err(9);
/// An inconsistency was detected on the file system causing the operation to fail.
pub const EFI_VOLUME_CORRUPTED: EfiStatus = efi_err(10);
/// There is no more space on the file system.
pub const EFI_VOLUME_FULL: EfiStatus = efi_err(11);
/// The device does not contain any medium to perform the operation.
pub const EFI_NO_MEDIA: EfiStatus = efi_err(12);
/// The medium in the device has changed since the last access.
pub const EFI_MEDIA_CHANGED: EfiStatus = efi_err(13);
/// The item was not found.
pub const EFI_NOT_FOUND: EfiStatus = efi_bindings::kEfiNotFound;
/// Access was denied.
pub const EFI_ACCESS_DENIED: EfiStatus = efi_err(15);
/// The server was not found or did not respond to the request.
pub const EFI_NO_RESPONSE: EfiStatus = efi_err(16);
/// A mapping to a device does not exist.
pub const EFI_NO_MAPPING: EfiStatus = efi_err(17);
/// The timeout time expired.
pub const EFI_TIMEOUT: EfiStatus = efi_err(18);
/// The protocol has not been started.
pub const EFI_NOT_STARTED: EfiStatus = efi_err(19);
/// The protocol has already been started.
pub const EFI_ALREADY_STARTED: EfiStatus = efi_err(20);
/// The operation was aborted.
pub const EFI_ABORTED: EfiStatus = efi_err(21);
/// An ICMP error occurred during the network operation.
pub const EFI_ICMP_ERROR: EfiStatus = efi_err(22);
/// A TFTP error occurred during the network operation.
pub const EFI_TFTP_ERROR: EfiStatus = efi_err(23);
/// A protocol error occurred during the network operation.
pub const EFI_PROTOCOL_ERROR: EfiStatus = efi_err(24);
/// The function encountered an internal version that was incompatible with a version requested by
/// the caller.
pub const EFI_INCOMPATIBLE_VERSION: EfiStatus = efi_err(25);
/// The function was not performed due to a security violation.
pub const EFI_SECURITY_VIOLATION: EfiStatus = efi_err(26);
/// A CRC error was detected.
pub const EFI_CRC_ERROR: EfiStatus = efi_err(27);
/// Beginning or end of media was reached.
pub const EFI_END_OF_MEDIA: EfiStatus = efi_err(28);
/// The end of the file was reached.
pub const EFI_END_OF_FILE: EfiStatus = efi_err(31);
/// The language specified was invalid.
pub const EFI_INVALID_LANGUAGE: EfiStatus = efi_err(32);
/// The security status of the data is unknown or compromised and the data must be updated or
/// replaced to restore a valid security status.
pub const EFI_COMPROMISED_DATA: EfiStatus = efi_err(33);
/// There is an address conflict during address allocation.
pub const EFI_IP_ADDRESS_CONFLICT: EfiStatus = efi_err(34);
/// An HTTP error occurred during the network operation.
pub const EFI_HTTP_ERROR: EfiStatus = efi_err(35);
/// The remote endpoint closed the connection.
pub const EFI_CONNECTION_FIN: EfiStatus = efi_err(104);
/// The connection was reset.
pub const EFI_CONNECTION_RESET: EfiStatus = efi_err(105);
/// The connection was refused.
pub const EFI_CONNECTION_REFUSED: EfiStatus = efi_err(106);

/// Memory type code for runtime services code (`EfiRuntimeServicesCode.0`).
pub const EFI_RUNTIME_SERVICES_CODE: u32 = efi_bindings::efi_memory_type::EfiRuntimeServicesCode.0;
/// Memory type code for runtime services data (`EfiRuntimeServicesData.0`).
pub const EFI_RUNTIME_SERVICES_DATA: u32 = efi_bindings::efi_memory_type::EfiRuntimeServicesData.0;
/// Memory type code for memory-mapped I/O (`EfiMemoryMappedIO.0`).
pub const EFI_MEMORY_MAPPED_IO: u32 = efi_bindings::efi_memory_type::EfiMemoryMappedIO.0;

/// Application task priority level.
pub const TPL_APPLICATION: EfiTpl = efi_bindings::kEfiTplApplication;
/// Callback task priority level.
pub const TPL_CALLBACK: EfiTpl = efi_bindings::kEfiTplCallback;
/// Notify task priority level.
pub const TPL_NOTIFY: EfiTpl = efi_bindings::kEfiTplNotify;
/// High-level (interrupts disabled) task priority level.
pub const TPL_HIGH_LEVEL: EfiTpl = efi_bindings::kEfiTplHighLevel;

/// Memory cacheability attribute: uncached.
pub const EFI_MEMORY_UC: u64 = efi_bindings::kEfiMemoryUc;
/// Memory cacheability attribute: write-combining.
pub const EFI_MEMORY_WC: u64 = efi_bindings::kEfiMemoryWc;
/// Memory cacheability attribute: write-through.
pub const EFI_MEMORY_WT: u64 = efi_bindings::kEfiMemoryWt;
/// Memory cacheability attribute: write-back.
pub const EFI_MEMORY_WB: u64 = efi_bindings::kEfiMemoryWb;
/// Memory cacheability attribute: uncached, exported, and supports fetch and add.
pub const EFI_MEMORY_UCE: u64 = efi_bindings::kEfiMemoryUce;
/// Physical memory protection attribute: write-protected.
pub const EFI_MEMORY_WP: u64 = efi_bindings::kEfiMemoryWp;
/// Physical memory protection attribute: read-protected.
pub const EFI_MEMORY_RP: u64 = efi_bindings::kEfiMemoryRp;
/// Physical memory protection attribute: execute-protected.
pub const EFI_MEMORY_XP: u64 = efi_bindings::kEfiMemoryXp;
/// Runtime memory attribute: non-volatile.
pub const EFI_MEMORY_NV: u64 = efi_bindings::kEfiMemoryNv;
/// Memory attribute: higher reliability relative to other memory in the system.
pub const EFI_MEMORY_MORE_RELIABLE: u64 = efi_bindings::kEfiMemoryMoreReliable;
/// Physical memory protection attribute: read-only.
pub const EFI_MEMORY_RO: u64 = efi_bindings::kEfiMemoryRo;
/// Runtime memory attribute: needs to be given a virtual mapping by the OS for runtime services.
pub const EFI_MEMORY_RUNTIME: u64 = efi_bindings::kEfiMemoryRuntime;

/// Time daylight flag: time is affected by daylight savings time.
pub const EFI_TIME_ADJUST_DAYLIGHT: u8 = efi_bindings::kEfiTimeAdjustDaylight;
/// Time daylight flag: time has been adjusted for daylight savings time.
pub const EFI_TIME_IN_DAYLIGHT: u8 = efi_bindings::kEfiTimeInDaylight;
/// Timezone value indicating local time with an unspecified timezone offset.
pub const EFI_UNSPECIFIED_TIMEZONE: i16 = efi_bindings::kEfiUnspecifiedTimezone;

/// Flag for `ConvertPointer` indicating that a null address is valid.
pub const EFI_OPTIONAL_PTR: usize = efi_bindings::kEfiOptionalPtr;

/// OS indication: stop boot and enter firmware user interface on next boot.
pub const EFI_OS_INDICATIONS_BOOT_TO_FW_UI: u64 = efi_bindings::kEfiOsIndicationsBootToFwUi;
/// OS indication: timestamp-based revocation is supported.
pub const EFI_OS_INDICATIONS_TIMESTAMP_REVOCATION: u64 =
    efi_bindings::kEfiOsIndicationsTimestampRevocation;
/// OS indication: capsule delivery via mass storage file is supported.
pub const EFI_OS_INDICATIONS_FILE_CAPSULE_DELIVERY_SUPPORTED: u64 =
    efi_bindings::kEfiOsIndicationsFileCapsuleDeliverySupported;
/// OS indication: Firmware Management Protocol capsule format is supported.
pub const EFI_OS_INDICATIONS_FMP_CAPSULE_SUPPORTED: u64 =
    efi_bindings::kEfiOsIndicationsFmpCapsuleSupported;
/// OS indication: capsule result variable reporting is supported.
pub const EFI_OS_INDICATIONS_CAPSULE_RESULT_VAR_SUPPORTED: u64 =
    efi_bindings::kEfiOsIndicationsCapsuleResultVarSupported;
/// OS indication: start OS recovery on next boot.
pub const EFI_OS_INDICATIONS_START_OS_RECOVERY: u64 =
    efi_bindings::kEfiOsIndicationsStartOsRecovery;
/// OS indication: start platform recovery on next boot.
pub const EFI_OS_INDICATIONS_START_PLATFORM_RECOVERY: u64 =
    efi_bindings::kEfiOsIndicationsStartPlatformRecovery;

/// UEFI specification version supported by these headers.
pub const EFI_SPECIFICATION_VERSION: u32 = EFI_SYSTEM_TABLE_REVISION;
/// UEFI Boot Services table revision.
pub const EFI_BOOT_SERVICES_REVISION: u32 = EFI_SPECIFICATION_VERSION;
/// UEFI Runtime Services table revision.
pub const EFI_RUNTIME_SERVICES_REVISION: u32 = EFI_SPECIFICATION_VERSION;

/// Null-terminated UCS-2 variable name (`"crashlog"`) for the Zircon EFI crashlog variable.
pub const ZIRCON_CRASHLOG_EFIVAR: [u16; 9] = [
    b'c' as u16,
    b'r' as u16,
    b'a' as u16,
    b's' as u16,
    b'h' as u16,
    b'l' as u16,
    b'o' as u16,
    b'g' as u16,
    0,
];

impl fmt::Debug for efi_boot_services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_boot_services").field("Hdr", &self.Hdr).finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_capsule_block_descriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_capsule_block_descriptor")
            .field("Length", &self.Length)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_ip_addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_ip_addr").finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_runtime_services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_runtime_services").field("Hdr", &self.Hdr).finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_simple_text_input_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_simple_text_input_protocol")
            .field("WaitForKey", &self.WaitForKey)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_simple_text_output_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_simple_text_output_protocol")
            .field("Mode", &self.Mode)
            .finish_non_exhaustive()
    }
}
