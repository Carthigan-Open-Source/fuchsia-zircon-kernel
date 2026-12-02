// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_
#define ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_

#include <lib/uart/all.h>
#include <stdio.h>

#include <ktl/string_view.h>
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

  // Sets the log sink, which sees all output regardless of verbosity.
  void set_log(FILE log) { log_ = log; }

  // Removes the log sink.
  void clear_log() { log_ = FILE{}; }

  // This is the FILE-compatible API; stdout is FILE{&gPhysStdout}.
  int Write(ktl::string_view str);

 private:
  UartDriver uart_;
  FILE log_;
  bool verbose_ = true;
};

extern PhysStdout gPhysStdout;

#endif  // ZIRCON_KERNEL_PHYS_OUTPUT_INCLUDE_PHYS_OUTPUT_STDOUT_H_
