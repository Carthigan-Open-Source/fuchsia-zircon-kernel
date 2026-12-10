// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_SYSTEM_UTEST_DEVICE_ENUMERATION_AEMU_H_
#define ZIRCON_SYSTEM_UTEST_DEVICE_ENUMERATION_AEMU_H_

#include <fidl/fuchsia.acpi.tables/cpp/wire.h>

namespace device_enumeration {

bool IsAemuBoard();

// Returns whether the ACPI tables that `acpi_tables` serves are an AEMU board's.
bool IsAemuBoard(const fidl::ClientEnd<fuchsia_acpi_tables::Tables>& acpi_tables);

}  // namespace device_enumeration

#endif  // ZIRCON_SYSTEM_UTEST_DEVICE_ENUMERATION_AEMU_H_
