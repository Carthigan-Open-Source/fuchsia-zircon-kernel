// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef ZIRCON_SYSTEM_ULIB_UART_FFI_H_
#define ZIRCON_SYSTEM_ULIB_UART_FFI_H_

#include <lib/uart/all.h>

// The C++ side of the Rust `uart` crate.

// Gives bindgen the layout of uart::all::Config<>, which the Rust
// `uart::all::Config` stands for. bindgen cannot give the layout of the
// template instantiation itself, but can for a struct that holds one.
struct UartAllConfigLayout {
  uart::all::Config<> config;
};

// The parts of a uart::all::Config<> as it would be spelled for kernel.serial:
// "<name>[,<arg>...]".
struct UartAllConfigParts {
  const char* name;
  size_t name_len;
  uint64_t args[3];
  size_t num_args;
};

extern "C" bool cpp_uart_all_config_eq(const uart::all::Config<>* lhs,
                                       const uart::all::Config<>* rhs);

// Sets the given configuration, which may be uninitialized, to the
// default-constructed state.
extern "C" void cpp_uart_all_config_init_default(uart::all::Config<>* config);

// Gives the parts of the given configuration. `name` points to static
// storage.
extern "C" UartAllConfigParts cpp_uart_all_config_parts(const uart::all::Config<>* config);

// Parses a configuration as it would be spelled for kernel.serial,
// constructing it in `config`, which may be uninitialized. Returns false -
// leaving `config` untouched - if the string does not give a configuration
// of a supported driver. `ptr` is ignored when `len` is zero.
extern "C" bool cpp_uart_all_config_parse(const char* ptr, size_t len, uart::all::Config<>* config);

#endif  // ZIRCON_SYSTEM_ULIB_UART_FFI_H_
