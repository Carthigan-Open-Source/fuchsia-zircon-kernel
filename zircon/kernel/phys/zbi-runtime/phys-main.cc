// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-options/boot-options.h>
#include <lib/uart/all.h>

#include <ktl/utility.h>
#include <phys/boot-options.h>
#include <phys/output/stdout.h>
#include <phys/runtime/early-boot.h>
#include <phys/runtime/init-info.h>
#include <phys/runtime/main.h>
#include <phys/zbi-runtime/main.h>

#include <ktl/enforce.h>

void CppPhysMain(void* zbi_ptr, arch::EarlyTicks ticks) {
  BootOptions* boot_options = rust_boot_options_get_mut();

  // Construct a view into our ZBI suitable for early data access while the
  // data cache is possibly off and dirty.
  EarlyBootZbiBytes early_zbi_bytes{zbi_ptr};
  EarlyBootZbi early_zbi{&early_zbi_bytes};

  // Obtain proper UART configuration from ZBI, both cmdline items and uart driver items.
  SetBootOptions(boot_options, early_zbi);

  // Configure the selected UART as the console.
  //
  // Note we don't do this after parsing ZBI items and before parsing command
  // line options, because if kernel.serial overrode what the ZBI items said,
  // we shouldn't be sending output to the wrong UART in between.
  gPhysStdout.set_uart(*rust_boot_options_serial(boot_options));
  gPhysStdout.set_verbosity(rust_boot_options_phys_verbose(boot_options));

  // Perform any architecture-specific set-up dependent on ZBI state.
  const ArchInitInfo init_info = ArchInitFromZbi(early_zbi);

  // Call the real entry point now that it can use printf!  It does not return.
  ZbiMain(zbi_ptr, early_zbi, ticks, init_info);
}
