// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "zircon/system/utest/device-enumeration/aemu.h"

#include <fidl/fuchsia.acpi.tables/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <algorithm>
#include <string_view>

#include <zxtest/zxtest.h>

namespace device_enumeration {
namespace {

using fuchsia_acpi_tables::Tables;
using fuchsia_acpi_tables::wire::TableInfo;

constexpr std::string_view kDsdtName = "DSDT";

// Serves a single ACPI table, a DSDT with the contents `dsdt`. Reads of it fail
// with `read_status` unless that is ZX_OK.
class FakeAcpiTables : public fidl::WireServer<Tables> {
 public:
  explicit FakeAcpiTables(std::string_view dsdt, zx_status_t read_status = ZX_OK)
      : dsdt_(dsdt), read_status_(read_status) {}

  void ListTableEntries(ListTableEntriesCompleter::Sync& completer) override {
    TableInfo entry = {.size = static_cast<uint32_t>(dsdt_.size())};
    std::ranges::copy(kDsdtName, entry.name.begin());
    completer.ReplySuccess(fidl::VectorView<TableInfo>::FromExternal(&entry, 1));
  }

  void ReadNamedTable(ReadNamedTableRequestView request,
                      ReadNamedTableCompleter::Sync& completer) override {
    if (!std::ranges::equal(request->name, kDsdtName) || request->instance != 0) {
      completer.ReplyError(ZX_ERR_NOT_FOUND);
      return;
    }
    if (read_status_ != ZX_OK) {
      completer.ReplyError(read_status_);
      return;
    }
    if (zx_status_t status = request->result.write(dsdt_.data(), 0, dsdt_.size());
        status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    completer.ReplySuccess(static_cast<uint32_t>(dsdt_.size()));
  }

 private:
  const std::string_view dsdt_;
  const zx_status_t read_status_;
};

// Returns what IsAemuBoard() makes of the ACPI tables that `acpi_tables` serves.
bool IsAemuBoardWith(FakeAcpiTables acpi_tables) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  EXPECT_OK(loop.StartThread("fake-acpi-tables"));
  auto [client_end, server_end] = fidl::Endpoints<Tables>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(server_end), &acpi_tables);

  bool is_aemu_board = IsAemuBoard(client_end);

  // Stop serving before `acpi_tables` goes away.
  loop.Shutdown();
  return is_aemu_board;
}

// A DSDT that describes the Goldfish pipe device is an AEMU board's.
TEST(AemuTest, GoldfishPipeInDsdt) {
  EXPECT_TRUE(IsAemuBoardWith(FakeAcpiTables("...GFSH0002...")));
}

// A DSDT without the Goldfish pipe device is not an AEMU board's.
TEST(AemuTest, NoGoldfishPipeInDsdt) {
  EXPECT_FALSE(IsAemuBoardWith(FakeAcpiTables("...PNP0A08...")));
}

// A DSDT that cannot be read is not taken to be an AEMU board's.
TEST(AemuTest, ReadNamedTableError) {
  EXPECT_FALSE(IsAemuBoardWith(FakeAcpiTables("...GFSH0002...", ZX_ERR_IO)));
}

}  // namespace
}  // namespace device_enumeration
