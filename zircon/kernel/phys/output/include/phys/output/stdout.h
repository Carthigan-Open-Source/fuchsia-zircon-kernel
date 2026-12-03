// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_
#define ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_

#include <lib/uart/all.h>
#include <stdio.h>

#include <ktl/optional.h>
#include <ktl/string_view.h>
#include <ktl/utility.h>
#include <phys/output/log.h>
#include <phys/output/uart.h>

// Returns a FILE that discards everything written to it.
FILE* NullFile();

// The object behind stdout. Output is written to the UART console unless
// verbosity is disabled, and then to the log, if any. Verbosity only mutes
// the UART console; the log, if set, always sees everything.
class PhysStdout {
 public:
  UartDriver& uart() { return uart_; }
  const UartDriver& uart() const { return uart_; }

  // Reconfigures and initializes the UART driver, returning uart().
  UartDriver& set_uart(const uart::all::Config<>& uart_config);

  // Mutes (false) or unmutes (true) the console. The log is unaffected.
  void set_verbosity(bool verbose) { verbose_ = verbose; }

  // Returns the active log sink, if any.
  ktl::optional<Log>& log() { return log_; }
  const ktl::optional<Log>& log() const { return log_; }

  // Installs the log sink, which sees all output regardless of verbosity.
  void set_log(Log log) { log_ = ktl::move(log); }

  // Detaches and returns the log sink, if any.
  ktl::optional<Log> TakeLog() { return ktl::exchange(log_, ktl::nullopt); }

  // This is the FILE-compatible API; stdout is FILE{&gPhysStdout}.
  int Write(ktl::string_view str);

 private:
  UartDriver uart_;
  ktl::optional<Log> log_;
  bool verbose_ = true;
};

extern PhysStdout gPhysStdout;

#endif  // ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_
