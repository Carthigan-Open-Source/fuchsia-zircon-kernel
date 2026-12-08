// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <cstddef>
#include <type_traits>

#include <efi/protocol/block-io.h>
#include <efi/protocol/file.h>
#include <efi/protocol/serial-io.h>

namespace efi {
namespace {

typedef efi_status (*FlushBlocksFn)(efi_block_io_protocol*) EFIAPI;
typedef efi_status (*OpenExFn)(efi_file_protocol*, efi_file_protocol**, char16_t*, uint64_t,
                               uint64_t, efi_file_io_token*) EFIAPI;

static_assert(offsetof(efi_file_system_info, VolumeLabel) == 36,
              "efi_file_system_info::VolumeLabel must start at offset 36 per UEFI spec");
static_assert(sizeof(efi_file_system_info) == 40,
              "sizeof(efi_file_system_info) includes 4 bytes of tail padding; use "
              "offsetof(efi_file_system_info, VolumeLabel) for buffer-size calculations");
static_assert(std::is_same_v<decltype(efi_file_system_info::VolumeLabel), char16_t[]>,
              "efi_file_system_info::VolumeLabel must be a char16_t flexible array member");

static_assert(std::is_same_v<decltype(efi_block_io_protocol::FlushBlocks), FlushBlocksFn>,
              "efi_block_io_protocol::FlushBlocks must use EFIAPI calling convention");

static_assert(std::is_same_v<decltype(efi_file_protocol::OpenEx), OpenExFn>,
              "efi_file_protocol::OpenEx must take efi_file_protocol** for new_handle");

static_assert(std::is_same_v<decltype(efi_serial_io_protocol::DeviceTypeGuid), const efi_guid*>,
              "efi_serial_io_protocol::DeviceTypeGuid must be const efi_guid*");

}  // namespace
}  // namespace efi
