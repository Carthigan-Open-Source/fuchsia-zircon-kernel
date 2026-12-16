// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_EFI_EFI_BINDGEN_H_
#define ZIRCON_KERNEL_LIB_EFI_EFI_BINDGEN_H_

#include <zircon/compiler.h>

#include <efi/boot-services.h>
#include <efi/global-variable.h>
#include <efi/protocol/block-io.h>
#include <efi/protocol/device-path-to-text.h>
#include <efi/protocol/device-path.h>
#include <efi/protocol/disk-io.h>
#include <efi/protocol/driver-binding.h>
#include <efi/protocol/file.h>
#include <efi/protocol/graphics-output.h>
#include <efi/protocol/ip6.h>
#include <efi/protocol/loaded-image.h>
#include <efi/protocol/managed-network.h>
#include <efi/protocol/pci-root-bridge-io.h>
#include <efi/protocol/serial-io.h>
#include <efi/protocol/service-binding.h>
#include <efi/protocol/shell-parameters.h>
#include <efi/protocol/simple-file-system.h>
#include <efi/protocol/simple-network.h>
#include <efi/protocol/simple-text-input.h>
#include <efi/protocol/simple-text-output.h>
#include <efi/protocol/tcg2.h>
#include <efi/protocol/tcp6.h>
#include <efi/protocol/usb-io.h>
#include <efi/runtime-services.h>
#include <efi/system-table.h>
#include <efi/types.h>
#include <efi/zircon.h>

__BEGIN_CDECLS

static const efi_status kEfiSuccess = EFI_SUCCESS;
static const efi_status kEfiInvalidParameter =
    EFI_INVALID_PARAMETER;                                  // NOLINT(bugprone-signed-bitwise)
static const efi_status kEfiNotFound = EFI_NOT_FOUND;       // NOLINT(bugprone-signed-bitwise)
static const efi_status kEfiUnsupported = EFI_UNSUPPORTED;  // NOLINT(bugprone-signed-bitwise)

static const efi_tpl kEfiTplApplication = TPL_APPLICATION;
static const efi_tpl kEfiTplCallback = TPL_CALLBACK;
static const efi_tpl kEfiTplNotify = TPL_NOTIFY;
static const efi_tpl kEfiTplHighLevel = TPL_HIGH_LEVEL;

static const uint64_t kEfiMemoryUc = EFI_MEMORY_UC;
static const uint64_t kEfiMemoryWc = EFI_MEMORY_WC;
static const uint64_t kEfiMemoryWt = EFI_MEMORY_WT;
static const uint64_t kEfiMemoryWb = EFI_MEMORY_WB;
static const uint64_t kEfiMemoryUce = EFI_MEMORY_UCE;
static const uint64_t kEfiMemoryWp = EFI_MEMORY_WP;
static const uint64_t kEfiMemoryRp = EFI_MEMORY_RP;
static const uint64_t kEfiMemoryXp = EFI_MEMORY_XP;
static const uint64_t kEfiMemoryNv = EFI_MEMORY_NV;
static const uint64_t kEfiMemoryMoreReliable = EFI_MEMORY_MORE_RELIABLE;
static const uint64_t kEfiMemoryRo = EFI_MEMORY_RO;
static const uint64_t kEfiMemoryRuntime = EFI_MEMORY_RUNTIME;

static const uint8_t kEfiTimeAdjustDaylight = EFI_TIME_ADJUST_DAYLIGHT;
static const uint8_t kEfiTimeInDaylight = EFI_TIME_IN_DAYLIGHT;
static const int16_t kEfiUnspecifiedTimezone = EFI_UNSPECIFIED_TIMEZONE;

static const size_t kEfiOptionalPtr = EFI_OPTIONAL_PTR;

static const uint64_t kEfiOsIndicationsBootToFwUi = EFI_OS_INDICATIONS_BOOT_TO_FW_UI;
static const uint64_t kEfiOsIndicationsTimestampRevocation =
    EFI_OS_INDICATIONS_TIMESTAMP_REVOCATION;
static const uint64_t kEfiOsIndicationsFileCapsuleDeliverySupported =
    EFI_OS_INDICATIONS_FILE_CAPSULE_DELIVERY_SUPPORTED;
static const uint64_t kEfiOsIndicationsFmpCapsuleSupported =
    EFI_OS_INDICATIONS_FMP_CAPSULE_SUPPORTED;
static const uint64_t kEfiOsIndicationsCapsuleResultVarSupported =
    EFI_OS_INDICATIONS_CAPSULE_RESULT_VAR_SUPPORTED;
static const uint64_t kEfiOsIndicationsStartOsRecovery = EFI_OS_INDICATIONS_START_OS_RECOVERY;
static const uint64_t kEfiOsIndicationsStartPlatformRecovery =
    EFI_OS_INDICATIONS_START_PLATFORM_RECOVERY;

// Typed protocol constants whose UEFI C field/parameter types differ from bindgen's default
// untyped macro inference (u32/i64).
static const uint64_t kEfiBlockIoProtocolRevision2 = EFI_BLOCK_IO_PROTOCOL_REVISION2;
static const uint64_t kEfiBlockIoProtocolRevision3 = EFI_BLOCK_IO_PROTOCOL_REVISION3;
static const uint64_t kEfiDiskIoProtocolRevision = EFI_DISK_IO_PROTOCOL_REVISION;
static const uint64_t kEfiSimpleFileSystemProtocolRevision =
    EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_REVISION;
static const uint64_t kEfiSimpleNetworkProtocolRevision = EFI_SIMPLE_NETWORK_PROTOCOL_REVISION;
static const size_t kEfiMaxMcastFilterCnt = MAX_MCAST_FILTER_CNT;

static const uint64_t kEfiFileProtocolRevision = EFI_FILE_PROTOCOL_REVISION;
static const uint64_t kEfiFileProtocolRevision2 = EFI_FILE_PROTOCOL_REVISION2;
static const uint64_t kEfiFileProtocolLatestRevision = EFI_FILE_PROTOCOL_LATEST_REVISION;
static const uint64_t kEfiFileModeRead = EFI_FILE_MODE_READ;
static const uint64_t kEfiFileModeWrite = EFI_FILE_MODE_WRITE;
static const uint64_t kEfiFileModeCreate = EFI_FILE_MODE_CREATE;
static const uint64_t kEfiFileReadOnly = EFI_FILE_READ_ONLY;
static const uint64_t kEfiFileHidden = EFI_FILE_HIDDEN;
static const uint64_t kEfiFileSystem = EFI_FILE_SYSTEM;
static const uint64_t kEfiFileReserved = EFI_FILE_RESERVED;
static const uint64_t kEfiFileDirectory = EFI_FILE_DIRECTORY;
static const uint64_t kEfiFileArchive = EFI_FILE_ARCHIVE;
static const uint64_t kEfiFileValidAttr = EFI_FILE_VALID_ATTR;

static const uint8_t kEfiDevicePathHardware = DEVICE_PATH_HARDWARE;
static const uint8_t kEfiDevicePathAcpi = DEVICE_PATH_ACPI;
static const uint8_t kEfiDevicePathMessaging = DEVICE_PATH_MESSAGING;
static const uint8_t kEfiDevicePathMedia = DEVICE_PATH_MEDIA;
static const uint8_t kEfiDevicePathBiosBootSpec = DEVICE_PATH_BIOS_BOOT_SPEC;
static const uint8_t kEfiDevicePathEnd = DEVICE_PATH_END;
static const uint8_t kEfiDevicePathInstanceEnd = DEVICE_PATH_INSTANCE_END;
static const uint8_t kEfiDevicePathEntireEnd = DEVICE_PATH_ENTIRE_END;
static const uint8_t kEfiDevicePathHwPci = DEVICE_PATH_HW_PCI;
static const uint8_t kEfiDevicePathHwPccard = DEVICE_PATH_HW_PCCARD;
static const uint8_t kEfiDevicePathHwMemmap = DEVICE_PATH_HW_MEMMAP;
static const uint8_t kEfiDevicePathHwVendor = DEVICE_PATH_HW_VENDOR;
static const uint8_t kEfiDevicePathHwController = DEVICE_PATH_HW_CONTROLLER;
static const uint8_t kEfiDevicePathHwBmc = DEVICE_PATH_HW_BMC;
static const uint8_t kEfiDevicePathMessagingAtapi = DEVICE_PATH_MESSAGING_ATAPI;
static const uint8_t kEfiDevicePathMessagingScsi = DEVICE_PATH_MESSAGING_SCSI;
static const uint8_t kEfiDevicePathMessagingFibreChannel = DEVICE_PATH_MESSAGING_FIBRE_CHANNEL;
static const uint8_t kEfiDevicePathMessaging1394 = DEVICE_PATH_MESSAGING_1394;
static const uint8_t kEfiDevicePathMessagingUsb = DEVICE_PATH_MESSAGING_USB;
static const uint8_t kEfiDevicePathMessagingI2o = DEVICE_PATH_MESSAGING_I2O;
static const uint8_t kEfiDevicePathMessagingInfiniband = DEVICE_PATH_MESSAGING_INFINIBAND;
static const uint8_t kEfiDevicePathMessagingVendor = DEVICE_PATH_MESSAGING_VENDOR;
static const uint8_t kEfiDevicePathMessagingMac = DEVICE_PATH_MESSAGING_MAC;
static const uint8_t kEfiDevicePathMessagingIpv4 = DEVICE_PATH_MESSAGING_IPV4;
static const uint8_t kEfiDevicePathMessagingIpv6 = DEVICE_PATH_MESSAGING_IPV6;
static const uint8_t kEfiDevicePathMessagingUart = DEVICE_PATH_MESSAGING_UART;
static const uint8_t kEfiDevicePathMessagingUsbClass = DEVICE_PATH_MESSAGING_USB_CLASS;
static const uint8_t kEfiDevicePathMessagingUsbWwid = DEVICE_PATH_MESSAGING_USB_WWID;
static const uint8_t kEfiDevicePathMessagingUsbLun = DEVICE_PATH_MESSAGING_USB_LUN;
static const uint8_t kEfiDevicePathMessagingSata = DEVICE_PATH_MESSAGING_SATA;
static const uint8_t kEfiDevicePathMessagingVlan = DEVICE_PATH_MESSAGING_VLAN;
static const uint8_t kEfiDevicePathMessagingFibreChannelEx = DEVICE_PATH_MESSAGING_FIBRE_CHANNEL_EX;

static const char16_t kEfiBoxdrawHorizontal = BOXDRAW_HORIZONTAL;
static const char16_t kEfiBoxdrawVertical = BOXDRAW_VERTICAL;
static const char16_t kEfiBoxdrawDownRight = BOXDRAW_DOWN_RIGHT;
static const char16_t kEfiBoxdrawDownLeft = BOXDRAW_DOWN_LEFT;
static const char16_t kEfiBoxdrawUpRight = BOXDRAW_UP_RIGHT;
static const char16_t kEfiBoxdrawUpLeft = BOXDRAW_UP_LEFT;
static const char16_t kEfiBoxdrawVerticalRight = BOXDRAW_VERTICAL_RIGHT;
static const char16_t kEfiBoxdrawVerticalLeft = BOXDRAW_VERTICAL_LEFT;
static const char16_t kEfiBoxdrawDownHorizontal = BOXDRAW_DOWN_HORIZONTAL;
static const char16_t kEfiBoxdrawUpHorizontal = BOXDRAW_UP_HORIZONTAL;
static const char16_t kEfiBoxdrawVerticalHorizontal = BOXDRAW_VERTICAL_HORIZONTAL;
static const char16_t kEfiBoxdrawDoubleHorizontal = BOXDRAW_DOUBLE_HORIZONTAL;
static const char16_t kEfiBoxdrawDoubleVertical = BOXDRAW_DOUBLE_VERTICAL;
static const char16_t kEfiBoxdrawDownRightDouble = BOXDRAW_DOWN_RIGHT_DOUBLE;
static const char16_t kEfiBoxdrawDownDoubleRight = BOXDRAW_DOWN_DOUBLE_RIGHT;
static const char16_t kEfiBoxdrawDoubleDownRight = BOXDRAW_DOUBLE_DOWN_RIGHT;
static const char16_t kEfiBoxdrawDownLeftDouble = BOXDRAW_DOWN_LEFT_DOUBLE;
static const char16_t kEfiBoxdrawDownDoubleLeft = BOXDRAW_DOWN_DOUBLE_LEFT;
static const char16_t kEfiBoxdrawDoubleDownLeft = BOXDRAW_DOUBLE_DOWN_LEFT;
static const char16_t kEfiBoxdrawUpRightDouble = BOXDRAW_UP_RIGHT_DOUBLE;
static const char16_t kEfiBoxdrawUpDoubleRight = BOXDRAW_UP_DOUBLE_RIGHT;
static const char16_t kEfiBoxdrawDoubleUpRight = BOXDRAW_DOUBLE_UP_RIGHT;
static const char16_t kEfiBoxdrawUpLeftDouble = BOXDRAW_UP_LEFT_DOUBLE;
static const char16_t kEfiBoxdrawUpDoubleLeft = BOXDRAW_UP_DOUBLE_LEFT;
static const char16_t kEfiBoxdrawDoubleUpLeft = BOXDRAW_DOUBLE_UP_LEFT;
static const char16_t kEfiBoxdrawVerticalRightDouble = BOXDRAW_VERTICAL_RIGHT_DOUBLE;
static const char16_t kEfiBoxdrawVerticalDoubleRight = BOXDRAW_VERTICAL_DOUBLE_RIGHT;
static const char16_t kEfiBoxdrawDoubleVerticalRight = BOXDRAW_DOUBLE_VERTICAL_RIGHT;
static const char16_t kEfiBoxdrawVerticalLeftDouble = BOXDRAW_VERTICAL_LEFT_DOUBLE;
static const char16_t kEfiBoxdrawVerticalDoubleLeft = BOXDRAW_VERTICAL_DOUBLE_LEFT;
static const char16_t kEfiBoxdrawDoubleVerticalLeft = BOXDRAW_DOUBLE_VERTICAL_LEFT;
static const char16_t kEfiBoxdrawDownHorizontalDouble = BOXDRAW_DOWN_HORIZONTAL_DOUBLE;
static const char16_t kEfiBoxdrawDownDoubleHorizontal = BOXDRAW_DOWN_DOUBLE_HORIZONTAL;
static const char16_t kEfiBoxdrawDoubleDownHorizontal = BOXDRAW_DOUBLE_DOWN_HORIZONTAL;
static const char16_t kEfiBoxdrawUpHorizontalDouble = BOXDRAW_UP_HORIZONTAL_DOUBLE;
static const char16_t kEfiBoxdrawUpDoubleHorizontal = BOXDRAW_UP_DOUBLE_HORIZONTAL;
static const char16_t kEfiBoxdrawDoubleUpHorizontal = BOXDRAW_DOUBLE_UP_HORIZONTAL;
static const char16_t kEfiBoxdrawVerticalHorizontalDouble = BOXDRAW_VERTICAL_HORIZONTAL_DOUBLE;
static const char16_t kEfiBoxdrawVerticalDoubleHorizontal = BOXDRAW_VERTICAL_DOUBLE_HORIZONTAL;
static const char16_t kEfiBoxdrawDoubleVerticalHorizontal = BOXDRAW_DOUBLE_VERTICAL_HORIZONTAL;
static const char16_t kEfiBlockelementFullBlock = BLOCKELEMENT_FULL_BLOCK;
static const char16_t kEfiBlockelementLightShade = BLOCKELEMENT_LIGHT_SHADE;
static const char16_t kEfiGeometricshapeUpTriangle = GEOMETRICSHAPE_UP_TRIANGLE;
static const char16_t kEfiGeometricshapeRightTriangle = GEOMETRICSHAPE_RIGHT_TRIANGLE;
static const char16_t kEfiGeometricshapeDownTriangle = GEOMETRICSHAPE_DOWN_TRIANGLE;
static const char16_t kEfiGeometricshapeLeftTriangle = GEOMETRICSHAPE_LEFT_TRIANGLE;
static const char16_t kEfiArrowUp = ARROW_UP;
static const char16_t kEfiArrowDown = ARROW_DOWN;

static const size_t kEfiBlack = EFI_BLACK;
static const size_t kEfiBlue = EFI_BLUE;
static const size_t kEfiGreen = EFI_GREEN;
static const size_t kEfiCyan = EFI_CYAN;
static const size_t kEfiRed = EFI_RED;
static const size_t kEfiZircon = EFI_ZIRCON;
static const size_t kEfiBrown = EFI_BROWN;
static const size_t kEfiLightgray = EFI_LIGHTGRAY;
static const size_t kEfiBright = EFI_BRIGHT;
static const size_t kEfiDarkgray = EFI_DARKGRAY;
static const size_t kEfiLightblue = EFI_LIGHTBLUE;
static const size_t kEfiLightgreen = EFI_LIGHTGREEN;
static const size_t kEfiLightcyan = EFI_LIGHTCYAN;
static const size_t kEfiLightred = EFI_LIGHTRED;
static const size_t kEfiLightzircon = EFI_LIGHTZIRCON;
static const size_t kEfiYellow = EFI_YELLOW;
static const size_t kEfiWhite = EFI_WHITE;
static const size_t kEfiBackgroundBlack = EFI_BACKGROUND_BLACK;
static const size_t kEfiBackgroundBlue = EFI_BACKGROUND_BLUE;
static const size_t kEfiBackgroundGreen = EFI_BACKGROUND_GREEN;
static const size_t kEfiBackgroundCyan = EFI_BACKGROUND_CYAN;
static const size_t kEfiBackgroundRed = EFI_BACKGROUND_RED;
static const size_t kEfiBackgroundZircon = EFI_BACKGROUND_ZIRCON;
static const size_t kEfiBackgroundBrown = EFI_BACKGROUND_BROWN;
static const size_t kEfiBackgroundLightgray = EFI_BACKGROUND_LIGHTGRAY;

extern const efi_guid kEfiAcpiTableGuid;
extern const efi_guid kEfiAcpi20TableGuid;
extern const efi_guid kEfiSmbiosTableGuid;
extern const efi_guid kEfiSmbios3TableGuid;
extern const efi_guid kEfiMemoryAttributesGuid;
extern const efi_guid kEfiEventGroupExitBootServices;
extern const efi_guid kEfiEventGroupVirtualAddressChange;
extern const efi_guid kEfiEventGroupMemoryMapChange;
extern const efi_guid kEfiEventGroupReadyToBoot;
extern const efi_guid kEfiHiiPackageListProtocolGuid;
extern const efi_guid kEfiHardwareErrorVariable;
extern const efi_guid kEfiCapsuleReportGuid;
extern const efi_guid kEfiZirconVendorGuid;
extern const char16_t kEfiZirconCrashlogEfivar[9];
extern const efi_guid kEfiSerialTerminalDeviceTypeGuid;
extern const efi_guid kEfiTcp6ServiceBindingProtocolGuid;
extern const efi_guid kEfiTcp6ProtocolGuid;

__END_CDECLS

#endif  // ZIRCON_KERNEL_LIB_EFI_EFI_BINDGEN_H_
