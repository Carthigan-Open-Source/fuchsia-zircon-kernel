// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_PLATFORM_DEBUG_FFI_H_
#define ZIRCON_KERNEL_PLATFORM_DEBUG_FFI_H_

#include <stddef.h>
#include <stdint.h>

extern "C" {

enum class UartDriverKind : uint32_t {
  kNull = 0,
  kMmio = 1,
  kPio = 2,
};

struct UartDriverInfo {
  UartDriverKind kind;
  uint32_t irq;
  bool has_simple_cfg;
  uint32_t cfg_flags;
  size_t io_base;
  size_t io_size;
};

static_assert(sizeof(UartDriverKind) == 4);
static_assert(alignof(UartDriverKind) == 4);
static_assert(sizeof(UartDriverInfo) == 32);
static_assert(alignof(UartDriverInfo) == 8);

void rust_uart_irq_provider_set_interrupts_enabled(uint32_t irq_num, bool enabled);
void rust_uart_tx_wait(void* guard_ctx, void (*enable_tx_irq)(void*), void* enable_ctx,
                       bool blocking);
void rust_uart_rx_irq(void* ctx, uint8_t (*read_char)(void*), void (*disable_rx)(void*));
void rust_uart_tx_irq(void* ctx, void (*disable_tx)(void*));

bool cpp_uart_enabled();
void cpp_uart_set_driver(const void* serial);
size_t cpp_uart_unparse(char* buf, size_t len);
void cpp_uart_get_driver_info(UartDriverInfo* out);
void cpp_uart_init_interrupt(uint32_t uart_irq);
void cpp_uart_interrupt();
void cpp_uart_enable_rx_interrupt();
bool cpp_uart_tx_drained();
void cpp_uart_prepare_for_suspend();
void cpp_uart_wakeup_from_suspend();
bool cpp_uart_read(uint8_t* out_c);
void cpp_uart_write(const char* str, size_t len, void* guard_ctx, bool blocking);

}  // extern "C"

#endif  // ZIRCON_KERNEL_PLATFORM_DEBUG_FFI_H_
