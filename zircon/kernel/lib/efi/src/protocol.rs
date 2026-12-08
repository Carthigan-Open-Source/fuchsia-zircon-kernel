// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! UEFI storage, device-path, console, and network protocols.
//!
//! # Safety notes
//!
//! - **Revision-dependent tables**: Forming `&T` or `&mut T` to versioned UEFI structs such as
//!   [`efi_serial_io_protocol`] (revision 1.1 adds `DeviceTypeGuid`), [`efi_file_protocol`]
//!   (revision 2 adds `*Ex` methods), and [`efi_block_io_media`] (revisions 2 and 3 add trailing
//!   fields) assumes the firmware table has at least the latest-revision layout (`size_of::<T>()`
//!   bytes readable). When inspecting an older-revision firmware table, read fields through raw
//!   pointers gated on `Revision` rather than forming a Rust reference.
//! - **Flexible-array structs**: [`efi_file_info`] and [`efi_file_system_info`] end in C flexible
//!   array members (`FileName` and `VolumeLabel`). In particular,
//!   `size_of::<efi_file_system_info>()` is 40 bytes (8-byte alignment tail padding overlaps
//!   `VolumeLabel[0..2]`), whereas [`EFI_FILE_SYSTEM_INFO_HEADER_SIZE`] is 36 bytes. Firmware can
//!   validly return a buffer smaller than `size_of::<efi_file_system_info>()` (for example, 38
//!   bytes for an empty label), so forming `&EfiFileSystemInfo` over a firmware buffer is
//!   undefined behavior if the buffer is smaller than `size_of::<EfiFileSystemInfo>()`. Access
//!   fixed fields and trailing array elements through raw pointers derived from the full firmware
//!   buffer allocation.

use core::fmt;

use crate::{char16_t, efi_bindings};

pub use efi_bindings::{
    EFI_SERIAL_CARRIER_DETECT, EFI_SERIAL_CLEAR_TO_SEND, EFI_SERIAL_DATA_SET_READY,
    EFI_SERIAL_DATA_TERMINAL_READY, EFI_SERIAL_HARDWARE_FLOW_CONTROL_ENABLE,
    EFI_SERIAL_HARDWARE_LOOPBACK_ENABLE, EFI_SERIAL_INPUT_BUFFER_EMPTY,
    EFI_SERIAL_IO_PROTOCOL_REVISION, EFI_SERIAL_IO_PROTOCOL_REVISION1p1,
    EFI_SERIAL_OUTPUT_BUFFER_EMPTY, EFI_SERIAL_REQUEST_TO_SEND, EFI_SERIAL_RING_INDICATE,
    EFI_SERIAL_SOFTWARE_LOOPBACK_ENABLE, EFI_SIMPLE_NETWORK_COMMAND_INTERRUPT,
    EFI_SIMPLE_NETWORK_RECEIVE_BROADCAST, EFI_SIMPLE_NETWORK_RECEIVE_INTERRUPT,
    EFI_SIMPLE_NETWORK_RECEIVE_MULTICAST, EFI_SIMPLE_NETWORK_RECEIVE_PROMISCUOUS,
    EFI_SIMPLE_NETWORK_RECEIVE_PROMISCUOUS_MULTICAST, EFI_SIMPLE_NETWORK_RECEIVE_UNICAST,
    EFI_SIMPLE_NETWORK_SOFTWARE_INTERRUPT, EFI_SIMPLE_NETWORK_TRANSMIT_INTERRUPT,
    efi_block_io_media, efi_block_io_protocol, efi_device_path_hw_memmap, efi_device_path_protocol,
    efi_device_path_to_text_protocol, efi_disk_io_protocol, efi_file_info, efi_file_io_token,
    efi_file_protocol, efi_file_system_info, efi_graphics_output_blt_operation,
    efi_graphics_output_blt_pixel, efi_graphics_output_mode, efi_graphics_output_mode_information,
    efi_graphics_output_protocol, efi_graphics_pixel_format, efi_input_key, efi_ip6_address_info,
    efi_ip6_config_data, efi_ip6_icmp_type, efi_ip6_mode_data, efi_ip6_neighbor_cache,
    efi_ip6_neighbor_state, efi_ip6_route_table, efi_managed_network_config_data,
    efi_managed_network_fragment_data, efi_managed_network_protocol,
    efi_managed_network_receive_data, efi_managed_network_sync_completion_token,
    efi_managed_network_transmit_data, efi_network_statistics, efi_parity_type, efi_pixel_bitmask,
    efi_serial_io_protocol, efi_service_binding_protocol, efi_shell_parameters_protocol,
    efi_simple_file_system_protocol, efi_simple_network_mode, efi_simple_network_protocol,
    efi_simple_network_state, efi_simple_text_input_protocol, efi_simple_text_output_protocol,
    efi_stop_bits_type, efi_tcp6_access_point, efi_tcp6_close_token, efi_tcp6_completion_token,
    efi_tcp6_config_data, efi_tcp6_connection_state, efi_tcp6_connection_token,
    efi_tcp6_fragment_data, efi_tcp6_io_token, efi_tcp6_listen_token, efi_tcp6_option,
    efi_tcp6_protocol, efi_tcp6_receive_data, efi_tcp6_transmit_data, serial_io_mode,
    simple_text_output_mode,
};

/// UEFI Block I/O media information (`efi_block_io_media`).
pub type EfiBlockIoMedia = efi_bindings::efi_block_io_media;
/// UEFI Block I/O Protocol (`efi_block_io_protocol`).
pub type EfiBlockIoProtocol = efi_bindings::efi_block_io_protocol;

/// UEFI Device Path Protocol node header (`efi_device_path_protocol`).
pub type EfiDevicePathProtocol = efi_bindings::efi_device_path_protocol;
/// UEFI memory-mapped hardware device path node (`efi_device_path_hw_memmap`).
pub type EfiDevicePathHwMemmap = efi_bindings::efi_device_path_hw_memmap;

/// UEFI Device Path to Text Protocol (`efi_device_path_to_text_protocol`).
pub type EfiDevicePathToTextProtocol = efi_bindings::efi_device_path_to_text_protocol;

/// UEFI Disk I/O Protocol (`efi_disk_io_protocol`).
pub type EfiDiskIoProtocol = efi_bindings::efi_disk_io_protocol;

/// UEFI File I/O asynchronous token (`efi_file_io_token`).
pub type EfiFileIoToken = efi_bindings::efi_file_io_token;
/// UEFI File Information structure (`efi_file_info`).
///
/// Ends in a `char16_t FileName[]` flexible array member starting at
/// [`EFI_FILE_INFO_HEADER_SIZE`]. Access the trailing `FileName` through raw pointers derived from
/// the full firmware buffer allocation rather than through `&EfiFileInfo`.
pub type EfiFileInfo = efi_bindings::efi_file_info;
/// Fixed header size in bytes of [`EfiFileInfo`] up to its trailing `FileName` array.
pub const EFI_FILE_INFO_HEADER_SIZE: usize = core::mem::offset_of!(efi_file_info, FileName);
/// UEFI File System Information structure (`efi_file_system_info`).
///
/// Ends in a `char16_t VolumeLabel[]` flexible array member starting at
/// [`EFI_FILE_SYSTEM_INFO_HEADER_SIZE`] (36 bytes), which is smaller than
/// `size_of::<EfiFileSystemInfo>()` (40 bytes due to 8-byte struct alignment). Access fixed fields
/// and the trailing `VolumeLabel` through raw pointers derived from the full firmware buffer
/// allocation rather than forming `&EfiFileSystemInfo`.
pub type EfiFileSystemInfo = efi_bindings::efi_file_system_info;
/// Fixed header size in bytes of [`EfiFileSystemInfo`] up to its trailing `VolumeLabel` array.
pub const EFI_FILE_SYSTEM_INFO_HEADER_SIZE: usize =
    core::mem::offset_of!(efi_file_system_info, VolumeLabel);
/// UEFI File Protocol (`efi_file_protocol`).
pub type EfiFileProtocol = efi_bindings::efi_file_protocol;

/// UEFI Simple File System Protocol (`efi_simple_file_system_protocol`).
pub type EfiSimpleFileSystemProtocol = efi_bindings::efi_simple_file_system_protocol;

/// UEFI pixel color bitmask (`efi_pixel_bitmask`).
pub type EfiPixelBitmask = efi_bindings::efi_pixel_bitmask;
/// UEFI graphics pixel format (`efi_graphics_pixel_format`).
pub type EfiGraphicsPixelFormat = efi_bindings::efi_graphics_pixel_format;
/// UEFI Graphics Output mode information (`efi_graphics_output_mode_information`).
pub type EfiGraphicsOutputModeInformation = efi_bindings::efi_graphics_output_mode_information;
/// UEFI Graphics Output mode state (`efi_graphics_output_mode`).
pub type EfiGraphicsOutputMode = efi_bindings::efi_graphics_output_mode;
/// UEFI Graphics Output Blt pixel (`efi_graphics_output_blt_pixel`).
pub type EfiGraphicsOutputBltPixel = efi_bindings::efi_graphics_output_blt_pixel;
/// UEFI Graphics Output Blt operation (`efi_graphics_output_blt_operation`).
pub type EfiGraphicsOutputBltOperation = efi_bindings::efi_graphics_output_blt_operation;
/// UEFI Graphics Output Protocol (`efi_graphics_output_protocol`).
pub type EfiGraphicsOutputProtocol = efi_bindings::efi_graphics_output_protocol;

/// UEFI IPv6 configuration data (`efi_ip6_config_data`).
pub type EfiIp6ConfigData = efi_bindings::efi_ip6_config_data;
/// UEFI IPv6 address information (`efi_ip6_address_info`).
pub type EfiIp6AddressInfo = efi_bindings::efi_ip6_address_info;
/// UEFI IPv6 route table entry (`efi_ip6_route_table`).
pub type EfiIp6RouteTable = efi_bindings::efi_ip6_route_table;
/// UEFI IPv6 neighbor discovery state (`efi_ip6_neighbor_state`).
pub type EfiIp6NeighborState = efi_bindings::efi_ip6_neighbor_state;
/// UEFI IPv6 neighbor cache entry (`efi_ip6_neighbor_cache`).
pub type EfiIp6NeighborCache = efi_bindings::efi_ip6_neighbor_cache;
/// UEFI IPv6 ICMP type and code (`efi_ip6_icmp_type`).
pub type EfiIp6IcmpType = efi_bindings::efi_ip6_icmp_type;
/// UEFI IPv6 mode data (`efi_ip6_mode_data`).
pub type EfiIp6ModeData = efi_bindings::efi_ip6_mode_data;

/// UEFI Managed Network receive data (`efi_managed_network_receive_data`).
pub type EfiManagedNetworkReceiveData = efi_bindings::efi_managed_network_receive_data;
/// UEFI Managed Network fragment data (`efi_managed_network_fragment_data`).
pub type EfiManagedNetworkFragmentData = efi_bindings::efi_managed_network_fragment_data;
/// UEFI Managed Network transmit data (`efi_managed_network_transmit_data`).
pub type EfiManagedNetworkTransmitData = efi_bindings::efi_managed_network_transmit_data;
/// UEFI Managed Network configuration data (`efi_managed_network_config_data`).
pub type EfiManagedNetworkConfigData = efi_bindings::efi_managed_network_config_data;
/// UEFI Managed Network completion token (`efi_managed_network_sync_completion_token`).
pub type EfiManagedNetworkSyncCompletionToken =
    efi_bindings::efi_managed_network_sync_completion_token;
/// UEFI Managed Network Protocol (`efi_managed_network_protocol`).
pub type EfiManagedNetworkProtocol = efi_bindings::efi_managed_network_protocol;

/// UEFI serial parity type (`efi_parity_type`).
pub type EfiParityType = efi_bindings::efi_parity_type;
/// UEFI serial stop bits type (`efi_stop_bits_type`).
pub type EfiStopBitsType = efi_bindings::efi_stop_bits_type;
/// UEFI Serial I/O mode values (`serial_io_mode`).
pub type SerialIoMode = efi_bindings::serial_io_mode;
/// UEFI Serial I/O Protocol (`efi_serial_io_protocol`).
pub type EfiSerialIoProtocol = efi_bindings::efi_serial_io_protocol;

/// UEFI Service Binding Protocol (`efi_service_binding_protocol`).
pub type EfiServiceBindingProtocol = efi_bindings::efi_service_binding_protocol;

/// UEFI Shell Parameters Protocol (`efi_shell_parameters_protocol`).
pub type EfiShellParametersProtocol = efi_bindings::efi_shell_parameters_protocol;

/// UEFI Simple Network mode data (`efi_simple_network_mode`).
pub type EfiSimpleNetworkMode = efi_bindings::efi_simple_network_mode;
/// UEFI Simple Network state (`efi_simple_network_state`).
pub type EfiSimpleNetworkState = efi_bindings::efi_simple_network_state;
/// UEFI network statistics (`efi_network_statistics`).
pub type EfiNetworkStatistics = efi_bindings::efi_network_statistics;
/// UEFI Simple Network Protocol (`efi_simple_network_protocol`).
pub type EfiSimpleNetworkProtocol = efi_bindings::efi_simple_network_protocol;

/// UEFI console input keystroke (`efi_input_key`).
pub type EfiInputKey = efi_bindings::efi_input_key;
/// UEFI Simple Text Input Protocol (`efi_simple_text_input_protocol`).
pub type EfiSimpleTextInputProtocol = efi_bindings::efi_simple_text_input_protocol;

/// UEFI Simple Text Output mode state (`simple_text_output_mode`).
pub type SimpleTextOutputMode = efi_bindings::simple_text_output_mode;
/// UEFI Simple Text Output Protocol (`efi_simple_text_output_protocol`).
pub type EfiSimpleTextOutputProtocol = efi_bindings::efi_simple_text_output_protocol;

/// UEFI TCPv6 access point configuration (`efi_tcp6_access_point`).
pub type EfiTcp6AccessPoint = efi_bindings::efi_tcp6_access_point;
/// UEFI TCPv6 connection options (`efi_tcp6_option`).
pub type EfiTcp6Option = efi_bindings::efi_tcp6_option;
/// UEFI TCPv6 configuration data (`efi_tcp6_config_data`).
pub type EfiTcp6ConfigData = efi_bindings::efi_tcp6_config_data;
/// UEFI TCPv6 connection state (`efi_tcp6_connection_state`).
pub type EfiTcp6ConnectionState = efi_bindings::efi_tcp6_connection_state;
/// UEFI TCPv6 completion token (`efi_tcp6_completion_token`).
pub type EfiTcp6CompletionToken = efi_bindings::efi_tcp6_completion_token;
/// UEFI TCPv6 connection token (`efi_tcp6_connection_token`).
pub type EfiTcp6ConnectionToken = efi_bindings::efi_tcp6_connection_token;
/// UEFI TCPv6 listen token (`efi_tcp6_listen_token`).
pub type EfiTcp6ListenToken = efi_bindings::efi_tcp6_listen_token;
/// UEFI TCPv6 packet fragment descriptor (`efi_tcp6_fragment_data`).
pub type EfiTcp6FragmentData = efi_bindings::efi_tcp6_fragment_data;
/// UEFI TCPv6 receive data (`efi_tcp6_receive_data`).
pub type EfiTcp6ReceiveData = efi_bindings::efi_tcp6_receive_data;
/// UEFI TCPv6 transmit data (`efi_tcp6_transmit_data`).
pub type EfiTcp6TransmitData = efi_bindings::efi_tcp6_transmit_data;
/// UEFI TCPv6 I/O token (`efi_tcp6_io_token`).
pub type EfiTcp6IoToken = efi_bindings::efi_tcp6_io_token;
/// UEFI TCPv6 close token (`efi_tcp6_close_token`).
pub type EfiTcp6CloseToken = efi_bindings::efi_tcp6_close_token;
/// UEFI TCPv6 Protocol (`efi_tcp6_protocol`).
pub type EfiTcp6Protocol = efi_bindings::efi_tcp6_protocol;

/// UEFI Block I/O Protocol revision 2.
pub const EFI_BLOCK_IO_PROTOCOL_REVISION2: u64 = efi_bindings::kEfiBlockIoProtocolRevision2;
/// UEFI Block I/O Protocol revision 3.
pub const EFI_BLOCK_IO_PROTOCOL_REVISION3: u64 = efi_bindings::kEfiBlockIoProtocolRevision3;
/// UEFI Disk I/O Protocol revision.
pub const EFI_DISK_IO_PROTOCOL_REVISION: u64 = efi_bindings::kEfiDiskIoProtocolRevision;
/// UEFI Simple File System Protocol revision.
pub const EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_REVISION: u64 =
    efi_bindings::kEfiSimpleFileSystemProtocolRevision;
/// UEFI Simple Network Protocol revision.
pub const EFI_SIMPLE_NETWORK_PROTOCOL_REVISION: u64 =
    efi_bindings::kEfiSimpleNetworkProtocolRevision;
/// Maximum number of multicast MAC address filter entries in [`EfiSimpleNetworkMode`].
pub const MAX_MCAST_FILTER_CNT: usize = efi_bindings::kEfiMaxMcastFilterCnt;

/// UEFI File Protocol revision 1.
pub const EFI_FILE_PROTOCOL_REVISION: u64 = efi_bindings::kEfiFileProtocolRevision;
/// UEFI File Protocol revision 2.
pub const EFI_FILE_PROTOCOL_REVISION2: u64 = efi_bindings::kEfiFileProtocolRevision2;
/// Latest UEFI File Protocol revision.
pub const EFI_FILE_PROTOCOL_LATEST_REVISION: u64 = efi_bindings::kEfiFileProtocolLatestRevision;

/// File open mode: open for reading.
pub const EFI_FILE_MODE_READ: u64 = efi_bindings::kEfiFileModeRead;
/// File open mode: open for writing.
pub const EFI_FILE_MODE_WRITE: u64 = efi_bindings::kEfiFileModeWrite;
/// File open mode: create file if it does not exist.
pub const EFI_FILE_MODE_CREATE: u64 = efi_bindings::kEfiFileModeCreate;

/// File attribute: read-only.
pub const EFI_FILE_READ_ONLY: u64 = efi_bindings::kEfiFileReadOnly;
/// File attribute: hidden.
pub const EFI_FILE_HIDDEN: u64 = efi_bindings::kEfiFileHidden;
/// File attribute: system file.
pub const EFI_FILE_SYSTEM: u64 = efi_bindings::kEfiFileSystem;
/// File attribute: reserved.
pub const EFI_FILE_RESERVED: u64 = efi_bindings::kEfiFileReserved;
/// File attribute: directory.
pub const EFI_FILE_DIRECTORY: u64 = efi_bindings::kEfiFileDirectory;
/// File attribute: archive.
pub const EFI_FILE_ARCHIVE: u64 = efi_bindings::kEfiFileArchive;
/// Mask of all valid file attributes.
pub const EFI_FILE_VALID_ATTR: u64 = efi_bindings::kEfiFileValidAttr;

/// Hardware device path type.
pub const DEVICE_PATH_HARDWARE: u8 = efi_bindings::kEfiDevicePathHardware;
/// ACPI device path type.
pub const DEVICE_PATH_ACPI: u8 = efi_bindings::kEfiDevicePathAcpi;
/// Messaging device path type.
pub const DEVICE_PATH_MESSAGING: u8 = efi_bindings::kEfiDevicePathMessaging;
/// Media device path type.
pub const DEVICE_PATH_MEDIA: u8 = efi_bindings::kEfiDevicePathMedia;
/// BIOS Boot Specification device path type.
pub const DEVICE_PATH_BIOS_BOOT_SPEC: u8 = efi_bindings::kEfiDevicePathBiosBootSpec;
/// End of hardware device path type.
pub const DEVICE_PATH_END: u8 = efi_bindings::kEfiDevicePathEnd;

/// End This Instance of a Device Path sub-type.
pub const DEVICE_PATH_INSTANCE_END: u8 = efi_bindings::kEfiDevicePathInstanceEnd;
/// End Entire Device Path sub-type.
pub const DEVICE_PATH_ENTIRE_END: u8 = efi_bindings::kEfiDevicePathEntireEnd;

/// PCI hardware device path sub-type.
pub const DEVICE_PATH_HW_PCI: u8 = efi_bindings::kEfiDevicePathHwPci;
/// PCCARD hardware device path sub-type.
pub const DEVICE_PATH_HW_PCCARD: u8 = efi_bindings::kEfiDevicePathHwPccard;
/// Memory-mapped hardware device path sub-type.
pub const DEVICE_PATH_HW_MEMMAP: u8 = efi_bindings::kEfiDevicePathHwMemmap;
/// Vendor-defined hardware device path sub-type.
pub const DEVICE_PATH_HW_VENDOR: u8 = efi_bindings::kEfiDevicePathHwVendor;
/// Controller hardware device path sub-type.
pub const DEVICE_PATH_HW_CONTROLLER: u8 = efi_bindings::kEfiDevicePathHwController;
/// Baseboard Management Controller (BMC) hardware device path sub-type.
pub const DEVICE_PATH_HW_BMC: u8 = efi_bindings::kEfiDevicePathHwBmc;

/// ATAPI messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_ATAPI: u8 = efi_bindings::kEfiDevicePathMessagingAtapi;
/// SCSI messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_SCSI: u8 = efi_bindings::kEfiDevicePathMessagingScsi;
/// Fibre Channel messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_FIBRE_CHANNEL: u8 =
    efi_bindings::kEfiDevicePathMessagingFibreChannel;
/// 1394 (FireWire) messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_1394: u8 = efi_bindings::kEfiDevicePathMessaging1394;
/// USB messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_USB: u8 = efi_bindings::kEfiDevicePathMessagingUsb;
/// I2O messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_I2O: u8 = efi_bindings::kEfiDevicePathMessagingI2o;
/// InfiniBand messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_INFINIBAND: u8 = efi_bindings::kEfiDevicePathMessagingInfiniband;
/// Vendor-defined messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_VENDOR: u8 = efi_bindings::kEfiDevicePathMessagingVendor;
/// MAC address messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_MAC: u8 = efi_bindings::kEfiDevicePathMessagingMac;
/// IPv4 messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_IPV4: u8 = efi_bindings::kEfiDevicePathMessagingIpv4;
/// IPv6 messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_IPV6: u8 = efi_bindings::kEfiDevicePathMessagingIpv6;
/// UART messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_UART: u8 = efi_bindings::kEfiDevicePathMessagingUart;
/// USB Class messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_USB_CLASS: u8 = efi_bindings::kEfiDevicePathMessagingUsbClass;
/// USB WWID messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_USB_WWID: u8 = efi_bindings::kEfiDevicePathMessagingUsbWwid;
/// Device Logical Unit messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_USB_LUN: u8 = efi_bindings::kEfiDevicePathMessagingUsbLun;
/// SATA messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_SATA: u8 = efi_bindings::kEfiDevicePathMessagingSata;
/// VLAN messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_VLAN: u8 = efi_bindings::kEfiDevicePathMessagingVlan;
/// Fibre Channel Ex messaging device path sub-type.
pub const DEVICE_PATH_MESSAGING_FIBRE_CHANNEL_EX: u8 =
    efi_bindings::kEfiDevicePathMessagingFibreChannelEx;

/// Unicode box-drawing character `─`.
pub const BOXDRAW_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawHorizontal;
/// Unicode box-drawing character `│`.
pub const BOXDRAW_VERTICAL: char16_t = efi_bindings::kEfiBoxdrawVertical;
/// Unicode box-drawing character `┌`.
pub const BOXDRAW_DOWN_RIGHT: char16_t = efi_bindings::kEfiBoxdrawDownRight;
/// Unicode box-drawing character `┐`.
pub const BOXDRAW_DOWN_LEFT: char16_t = efi_bindings::kEfiBoxdrawDownLeft;
/// Unicode box-drawing character `└`.
pub const BOXDRAW_UP_RIGHT: char16_t = efi_bindings::kEfiBoxdrawUpRight;
/// Unicode box-drawing character `┘`.
pub const BOXDRAW_UP_LEFT: char16_t = efi_bindings::kEfiBoxdrawUpLeft;
/// Unicode box-drawing character `├`.
pub const BOXDRAW_VERTICAL_RIGHT: char16_t = efi_bindings::kEfiBoxdrawVerticalRight;
/// Unicode box-drawing character `┤`.
pub const BOXDRAW_VERTICAL_LEFT: char16_t = efi_bindings::kEfiBoxdrawVerticalLeft;
/// Unicode box-drawing character `┬`.
pub const BOXDRAW_DOWN_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawDownHorizontal;
/// Unicode box-drawing character `┴`.
pub const BOXDRAW_UP_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawUpHorizontal;
/// Unicode box-drawing character `┼`.
pub const BOXDRAW_VERTICAL_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawVerticalHorizontal;
/// Unicode box-drawing character `═`.
pub const BOXDRAW_DOUBLE_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawDoubleHorizontal;
/// Unicode box-drawing character `║`.
pub const BOXDRAW_DOUBLE_VERTICAL: char16_t = efi_bindings::kEfiBoxdrawDoubleVertical;
/// Unicode box-drawing character `╒`.
pub const BOXDRAW_DOWN_RIGHT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawDownRightDouble;
/// Unicode box-drawing character `╓`.
pub const BOXDRAW_DOWN_DOUBLE_RIGHT: char16_t = efi_bindings::kEfiBoxdrawDownDoubleRight;
/// Unicode box-drawing character `╔`.
pub const BOXDRAW_DOUBLE_DOWN_RIGHT: char16_t = efi_bindings::kEfiBoxdrawDoubleDownRight;
/// Unicode box-drawing character `╕`.
pub const BOXDRAW_DOWN_LEFT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawDownLeftDouble;
/// Unicode box-drawing character `╖`.
pub const BOXDRAW_DOWN_DOUBLE_LEFT: char16_t = efi_bindings::kEfiBoxdrawDownDoubleLeft;
/// Unicode box-drawing character `╗`.
pub const BOXDRAW_DOUBLE_DOWN_LEFT: char16_t = efi_bindings::kEfiBoxdrawDoubleDownLeft;
/// Unicode box-drawing character `╘`.
pub const BOXDRAW_UP_RIGHT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawUpRightDouble;
/// Unicode box-drawing character `╙`.
pub const BOXDRAW_UP_DOUBLE_RIGHT: char16_t = efi_bindings::kEfiBoxdrawUpDoubleRight;
/// Unicode box-drawing character `╚`.
pub const BOXDRAW_DOUBLE_UP_RIGHT: char16_t = efi_bindings::kEfiBoxdrawDoubleUpRight;
/// Unicode box-drawing character `╛`.
pub const BOXDRAW_UP_LEFT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawUpLeftDouble;
/// Unicode box-drawing character `╜`.
pub const BOXDRAW_UP_DOUBLE_LEFT: char16_t = efi_bindings::kEfiBoxdrawUpDoubleLeft;
/// Unicode box-drawing character `╝`.
pub const BOXDRAW_DOUBLE_UP_LEFT: char16_t = efi_bindings::kEfiBoxdrawDoubleUpLeft;
/// Unicode box-drawing character `╞`.
pub const BOXDRAW_VERTICAL_RIGHT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawVerticalRightDouble;
/// Unicode box-drawing character `╟`.
pub const BOXDRAW_VERTICAL_DOUBLE_RIGHT: char16_t = efi_bindings::kEfiBoxdrawVerticalDoubleRight;
/// Unicode box-drawing character `╠`.
pub const BOXDRAW_DOUBLE_VERTICAL_RIGHT: char16_t = efi_bindings::kEfiBoxdrawDoubleVerticalRight;
/// Unicode box-drawing character `╡`.
pub const BOXDRAW_VERTICAL_LEFT_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawVerticalLeftDouble;
/// Unicode box-drawing character `╢`.
pub const BOXDRAW_VERTICAL_DOUBLE_LEFT: char16_t = efi_bindings::kEfiBoxdrawVerticalDoubleLeft;
/// Unicode box-drawing character `╣`.
pub const BOXDRAW_DOUBLE_VERTICAL_LEFT: char16_t = efi_bindings::kEfiBoxdrawDoubleVerticalLeft;
/// Unicode box-drawing character `╤`.
pub const BOXDRAW_DOWN_HORIZONTAL_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawDownHorizontalDouble;
/// Unicode box-drawing character `╥`.
pub const BOXDRAW_DOWN_DOUBLE_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawDownDoubleHorizontal;
/// Unicode box-drawing character `╦`.
pub const BOXDRAW_DOUBLE_DOWN_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawDoubleDownHorizontal;
/// Unicode box-drawing character `╧`.
pub const BOXDRAW_UP_HORIZONTAL_DOUBLE: char16_t = efi_bindings::kEfiBoxdrawUpHorizontalDouble;
/// Unicode box-drawing character `╨`.
pub const BOXDRAW_UP_DOUBLE_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawUpDoubleHorizontal;
/// Unicode box-drawing character `╩`.
pub const BOXDRAW_DOUBLE_UP_HORIZONTAL: char16_t = efi_bindings::kEfiBoxdrawDoubleUpHorizontal;
/// Unicode box-drawing character `╪`.
pub const BOXDRAW_VERTICAL_HORIZONTAL_DOUBLE: char16_t =
    efi_bindings::kEfiBoxdrawVerticalHorizontalDouble;
/// Unicode box-drawing character `╫`.
pub const BOXDRAW_VERTICAL_DOUBLE_HORIZONTAL: char16_t =
    efi_bindings::kEfiBoxdrawVerticalDoubleHorizontal;
/// Unicode box-drawing character `╬`.
pub const BOXDRAW_DOUBLE_VERTICAL_HORIZONTAL: char16_t =
    efi_bindings::kEfiBoxdrawDoubleVerticalHorizontal;

/// Unicode block element character `█`.
pub const BLOCKELEMENT_FULL_BLOCK: char16_t = efi_bindings::kEfiBlockelementFullBlock;
/// Unicode block element character `░`.
pub const BLOCKELEMENT_LIGHT_SHADE: char16_t = efi_bindings::kEfiBlockelementLightShade;

/// Unicode geometric shape character `▲`.
pub const GEOMETRICSHAPE_UP_TRIANGLE: char16_t = efi_bindings::kEfiGeometricshapeUpTriangle;
/// Unicode geometric shape character `►`.
pub const GEOMETRICSHAPE_RIGHT_TRIANGLE: char16_t = efi_bindings::kEfiGeometricshapeRightTriangle;
/// Unicode geometric shape character `▼`.
pub const GEOMETRICSHAPE_DOWN_TRIANGLE: char16_t = efi_bindings::kEfiGeometricshapeDownTriangle;
/// Unicode geometric shape character `◄`.
pub const GEOMETRICSHAPE_LEFT_TRIANGLE: char16_t = efi_bindings::kEfiGeometricshapeLeftTriangle;

/// Unicode arrow character `↑`.
pub const ARROW_UP: char16_t = efi_bindings::kEfiArrowUp;
/// Unicode arrow character `↓`.
pub const ARROW_DOWN: char16_t = efi_bindings::kEfiArrowDown;

/// Console foreground color attribute: black.
pub const EFI_BLACK: usize = efi_bindings::kEfiBlack;
/// Console foreground color attribute: blue.
pub const EFI_BLUE: usize = efi_bindings::kEfiBlue;
/// Console foreground color attribute: green.
pub const EFI_GREEN: usize = efi_bindings::kEfiGreen;
/// Console foreground color attribute: cyan.
pub const EFI_CYAN: usize = efi_bindings::kEfiCyan;
/// Console foreground color attribute: red.
pub const EFI_RED: usize = efi_bindings::kEfiRed;
/// Console foreground color attribute: magenta/zircon.
pub const EFI_ZIRCON: usize = efi_bindings::kEfiZircon;
/// Console foreground color attribute: brown.
pub const EFI_BROWN: usize = efi_bindings::kEfiBrown;
/// Console foreground color attribute: light gray.
pub const EFI_LIGHTGRAY: usize = efi_bindings::kEfiLightgray;
/// Console foreground brightness bit.
pub const EFI_BRIGHT: usize = efi_bindings::kEfiBright;
/// Console foreground color attribute: dark gray.
pub const EFI_DARKGRAY: usize = efi_bindings::kEfiDarkgray;
/// Console foreground color attribute: light blue.
pub const EFI_LIGHTBLUE: usize = efi_bindings::kEfiLightblue;
/// Console foreground color attribute: light green.
pub const EFI_LIGHTGREEN: usize = efi_bindings::kEfiLightgreen;
/// Console foreground color attribute: light cyan.
pub const EFI_LIGHTCYAN: usize = efi_bindings::kEfiLightcyan;
/// Console foreground color attribute: light red.
pub const EFI_LIGHTRED: usize = efi_bindings::kEfiLightred;
/// Console foreground color attribute: light magenta/zircon.
pub const EFI_LIGHTZIRCON: usize = efi_bindings::kEfiLightzircon;
/// Console foreground color attribute: yellow.
pub const EFI_YELLOW: usize = efi_bindings::kEfiYellow;
/// Console foreground color attribute: white.
pub const EFI_WHITE: usize = efi_bindings::kEfiWhite;
/// Console background color attribute: black.
pub const EFI_BACKGROUND_BLACK: usize = efi_bindings::kEfiBackgroundBlack;
/// Console background color attribute: blue.
pub const EFI_BACKGROUND_BLUE: usize = efi_bindings::kEfiBackgroundBlue;
/// Console background color attribute: green.
pub const EFI_BACKGROUND_GREEN: usize = efi_bindings::kEfiBackgroundGreen;
/// Console background color attribute: cyan.
pub const EFI_BACKGROUND_CYAN: usize = efi_bindings::kEfiBackgroundCyan;
/// Console background color attribute: red.
pub const EFI_BACKGROUND_RED: usize = efi_bindings::kEfiBackgroundRed;
/// Console background color attribute: magenta/zircon.
pub const EFI_BACKGROUND_ZIRCON: usize = efi_bindings::kEfiBackgroundZircon;
/// Console background color attribute: brown.
pub const EFI_BACKGROUND_BROWN: usize = efi_bindings::kEfiBackgroundBrown;
/// Console background color attribute: light gray.
pub const EFI_BACKGROUND_LIGHTGRAY: usize = efi_bindings::kEfiBackgroundLightgray;

impl fmt::Debug for efi_block_io_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_block_io_protocol")
            .field("Revision", &self.Revision)
            .field("Media", &self.Media)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_device_path_to_text_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_device_path_to_text_protocol").finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_disk_io_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_disk_io_protocol")
            .field("Revision", &self.Revision)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_file_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_file_protocol")
            .field("Revision", &self.Revision)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_graphics_output_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_graphics_output_protocol")
            .field("Mode", &self.Mode)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_managed_network_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_managed_network_protocol").finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_managed_network_sync_completion_token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_managed_network_sync_completion_token")
            .field("Event", &self.Event)
            .field("Status", &self.Status)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_serial_io_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("efi_serial_io_protocol");
        s.field("Revision", &self.Revision).field("Mode", &self.Mode);
        if self.Revision >= EFI_SERIAL_IO_PROTOCOL_REVISION1p1 {
            s.field("DeviceTypeGuid", &self.DeviceTypeGuid);
        }
        s.finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_service_binding_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_service_binding_protocol").finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_simple_file_system_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_simple_file_system_protocol")
            .field("Revision", &self.Revision)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_simple_network_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_simple_network_protocol")
            .field("Revision", &self.Revision)
            .field("Mode", &self.Mode)
            .finish_non_exhaustive()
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

impl fmt::Debug for efi_tcp6_io_token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_tcp6_io_token")
            .field("CompletionToken", &self.CompletionToken)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for efi_tcp6_protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("efi_tcp6_protocol").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{efi_guid, efi_status};

    // Compile-time UEFI specification layout checks for flexible-array structs.
    const _: () = assert!(EFI_FILE_INFO_HEADER_SIZE == 80);
    const _: () = assert!(EFI_FILE_SYSTEM_INFO_HEADER_SIZE == 36);

    // Compile-time ABI/signature regression checks for the protocol header bindings.
    #[cfg(target_arch = "x86_64")]
    type FlushBlocksFn = unsafe extern "win64" fn(*mut efi_block_io_protocol) -> efi_status;
    #[cfg(not(target_arch = "x86_64"))]
    type FlushBlocksFn = unsafe extern "C" fn(*mut efi_block_io_protocol) -> efi_status;

    #[cfg(target_arch = "x86_64")]
    type OpenExFn = unsafe extern "win64" fn(
        *mut efi_file_protocol,
        *mut *mut efi_file_protocol,
        *mut char16_t,
        u64,
        u64,
        *mut efi_file_io_token,
    ) -> efi_status;
    #[cfg(not(target_arch = "x86_64"))]
    type OpenExFn = unsafe extern "C" fn(
        *mut efi_file_protocol,
        *mut *mut efi_file_protocol,
        *mut char16_t,
        u64,
        u64,
        *mut efi_file_io_token,
    ) -> efi_status;

    const _: fn(&efi_block_io_protocol) -> Option<FlushBlocksFn> = |p| p.FlushBlocks;
    const _: fn(&efi_file_protocol) -> Option<OpenExFn> = |p| p.OpenEx;
    const _: fn(&efi_serial_io_protocol) -> *const efi_guid = |p| p.DeviceTypeGuid;

    #[test]
    fn test_typed_protocol_constants() {
        // Verify 64-bit high-bit flag preserves unsigned bit 63 via typed C constant.
        assert_eq!(EFI_FILE_MODE_CREATE, 0x8000_0000_0000_0000u64);
        assert_eq!(
            EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE | EFI_FILE_MODE_CREATE,
            0x8000_0000_0000_0003u64
        );
        assert_eq!(
            EFI_FILE_READ_ONLY
                | EFI_FILE_HIDDEN
                | EFI_FILE_SYSTEM
                | EFI_FILE_DIRECTORY
                | EFI_FILE_ARCHIVE,
            EFI_FILE_VALID_ATTR
        );
        assert_eq!(EFI_FILE_PROTOCOL_LATEST_REVISION, EFI_FILE_PROTOCOL_REVISION2);
    }

    #[test]
    fn test_serial_io_debug_gates_device_type_guid_on_revision() {
        let mut proto = efi_serial_io_protocol::default();
        proto.Revision = EFI_SERIAL_IO_PROTOCOL_REVISION;
        let rev1_debug = std::format!("{proto:?}");
        assert!(!rev1_debug.contains("DeviceTypeGuid"), "rev 1.0 debug: {rev1_debug}");

        proto.Revision = EFI_SERIAL_IO_PROTOCOL_REVISION1p1;
        let rev1p1_debug = std::format!("{proto:?}");
        assert!(rev1p1_debug.contains("DeviceTypeGuid"), "rev 1.1 debug: {rev1p1_debug}");
    }
}
