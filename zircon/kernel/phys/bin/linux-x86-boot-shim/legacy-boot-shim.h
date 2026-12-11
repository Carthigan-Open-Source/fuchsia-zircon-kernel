// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_BIN_LINUX_X86_BOOT_SHIM_LEGACY_BOOT_SHIM_H_
#define ZIRCON_KERNEL_PHYS_BIN_LINUX_X86_BOOT_SHIM_LEGACY_BOOT_SHIM_H_

#include <inttypes.h>
#include <lib/boot-shim/acpi.h>
#include <lib/boot-shim/boot-shim.h>
#include <lib/boot-shim/item-base.h>
#include <lib/boot-shim/pool-mem-config.h>
#include <lib/boot-shim/test-serial-number.h>
#include <lib/boot-shim/uart.h>
#include <lib/memalloc/pool.h>
#include <lib/zbi-format/zbi.h>
#include <stdint.h>
#include <stdio.h>

#include <span>

#include <phys/linuxboot-runtime/x86/legacy-boot.h>

// Must be defined by each legacy shim.
extern const char* kLegacyShimName;

class BootZbi;

using SmbiosItem = boot_shim::SingleOptionalItem<uint64_t, ZBI_TYPE_SMBIOS>;

using LegacyBootShimBase = boot_shim::BootShim<  //
    boot_shim::PoolMemConfigItem,                //
    boot_shim::UartItem<>,                       //
    boot_shim::AcpiRsdpItem,                     //
    SmbiosItem,                                  //
    boot_shim::TestSerialNumberItem>;

class LegacyBootShim : public LegacyBootShimBase {
 public:
  LegacyBootShim(const char* name, const LegacyBoot& info, FILE* log = stdout)
      : LegacyBootShimBase(name, log), input_zbi_(std::as_bytes(info.ramdisk)) {
    set_info(info.bootloader);
    set_cmdline(info.cmdline);
    Log(input_zbi_.storage());
    Check("Error scanning ZBI", Get<SerialNumber>().Init(input_zbi_));
    if (info.acpi_rsdp != 0) {
      fprintf(log, "%s:   ACPI RSDP @ %#" PRIx64 "\n", name, info.acpi_rsdp);
      Get<boot_shim::AcpiRsdpItem>().set_payload(info.acpi_rsdp);
    } else {
      fprintf(log, "%s:   ACPI RSDP not found\n", name);
    }
    if (info.smbios != 0) {
      fprintf(log, "%s:   SMBIOS @ %#" PRIx64 "\n", name, info.smbios);
      Get<SmbiosItem>().set_payload(info.smbios);
    } else {
      fprintf(log, "%s:   SMBIOS not found\n", name);
    }
    Get<boot_shim::UartItem<>>().Init(info.uart_config);
  }

  void InitMemConfig(const memalloc::Pool& pool) { Get<boot_shim::PoolMemConfigItem>().Init(pool); }

  InputZbi& input_zbi() { return input_zbi_; }

  bool Load(BootZbi& boot);

 private:
  using SerialNumber = boot_shim::TestSerialNumberItem;

  InputZbi input_zbi_;
};

#endif  // ZIRCON_KERNEL_PHYS_BIN_LINUX_X86_BOOT_SHIM_LEGACY_BOOT_SHIM_H_
