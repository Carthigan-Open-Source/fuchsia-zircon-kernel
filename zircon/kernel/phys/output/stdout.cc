// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/uart/all.h>
#include <stdio.h>

#include <ktl/string_view.h>
#include <phys/output/stdout.h>

#include <ktl/enforce.h>

namespace {

int NullWrite(void*, const char*, size_t len) { return static_cast<int>(len); }

constinit FILE gNullFile{NullWrite, nullptr};

}  // namespace

// The clang attribute is here to satisfy the compiler flag -Wexit-time-destructors.  By owning the
// Log type in `log_`, we inherit the nontrivial destructor of the log's buffer.  This attribute
// signals to clang that we won't actually call this destructor.
[[clang::no_destroy]] constinit PhysStdout gPhysStdout;

// This is the stdout of <stdio.h>.  It never changes; the sinks behind it do.
constinit FILE gStdout{&gPhysStdout};

FILE* NullFile() { return &gNullFile; }

UartDriver& PhysStdout::set_uart(const uart::all::Config<>& uart_config) {
  uart_ = uart::all::MakeDriver(uart_config);
  uart_.Visit([](auto& driver) { driver.Init(); });
  return uart_;
}

int PhysStdout::Write(ktl::string_view str) {
  if (verbose_ && uart_) {
    uart_.Write(str);
  }
  if (log_) {
    log_->Write(str);
  }
  return static_cast<int>(str.size());
}
