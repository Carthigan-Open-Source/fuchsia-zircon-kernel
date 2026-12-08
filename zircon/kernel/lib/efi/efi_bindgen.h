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
#include <efi/protocol/loaded-image.h>
#include <efi/protocol/managed-network.h>
#include <efi/protocol/pci-root-bridge-io.h>
#include <efi/protocol/serial-io.h>
#include <efi/protocol/shell-parameters.h>
#include <efi/protocol/simple-file-system.h>
#include <efi/protocol/simple-network.h>
#include <efi/protocol/simple-text-input.h>
#include <efi/protocol/simple-text-output.h>
#include <efi/protocol/tcg2.h>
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

__END_CDECLS

#endif  // ZIRCON_KERNEL_LIB_EFI_EFI_BINDGEN_H_
