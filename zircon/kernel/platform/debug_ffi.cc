// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "debug_ffi.h"

#include <lib/page/size.h>
#include <lib/uart/all.h>
#include <lib/uart/null.h>
#include <lib/uart/sync.h>
#include <lib/uart/uart.h>
#include <lib/zbi-format/driver-config.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stddef.h>
#include <stdint.h>
#include <string-file.h>
#include <zircon/assert.h>

#include <kernel/ffi.h>
#include <ktl/optional.h>
#include <ktl/type_traits.h>
#include <platform/uart.h>

namespace {

struct UartVoidCallback {
  void (*fn)(void*);
  void* target;
};

struct UartRxCallbacks {
  uint8_t (*read_char)(void*);
  void (*disable_rx)(void*);
  void* target;
};

extern "C" {

static void InvokeVoidCallback(void* ctx) {
  auto* cb = static_cast<UartVoidCallback*>(ctx);
  cb->fn(cb->target);
}

static uint8_t InvokeRxReadChar(void* ctx) {
  auto* cbs = static_cast<UartRxCallbacks*>(ctx);
  return cbs->read_char(cbs->target);
}

static void InvokeRxDisable(void* ctx) {
  auto* cbs = static_cast<UartRxCallbacks*>(ctx);
  cbs->disable_rx(cbs->target);
}

}  // extern "C"

// Implements SyncPolicy as defined in <lib/uart/sync.h>.
//
// The actual MonitoredSpinLock and AutounsignalEvent live in Rust (`UartSync` in debug.rs).
// Rust acquires and releases the spinlock around each `cpp_uart_*` call (or inside the
// `rust_uart_{rx,tx}_irq` callbacks), so the C++ lock and guard are no-ops inherited from
// `uart::UnsynchronizedPolicy`, and `Waiter::Wait` delegates back to Rust so it can temporarily
// drop its pinned lock guard via `call_unlocked`.
struct UartSyncPolicy : public uart::UnsynchronizedPolicy {
  struct Waiter {
    template <typename Guard, typename T>
    void Wait(Guard& guard, T&& enable_tx_interrupt, void* guard_ctx, bool blocking) TA_REQ(guard) {
      using Fn = ktl::remove_reference_t<T>;
      UartVoidCallback cb{
          .fn = +[](void* ctx) { (*static_cast<Fn*>(ctx))(); },
          .target = &enable_tx_interrupt,
      };
      rust_uart_tx_wait(guard_ctx, InvokeVoidCallback, &cb, blocking);
    }
  };
};

class KernelIrqProvider {
 public:
  KernelIrqProvider() = default;
  ~KernelIrqProvider() = default;

  // No copy, no move.
  KernelIrqProvider(const KernelIrqProvider&) = delete;
  KernelIrqProvider& operator=(const KernelIrqProvider&) = delete;
  KernelIrqProvider(KernelIrqProvider&&) = delete;
  KernelIrqProvider& operator=(KernelIrqProvider&&) = delete;

  void Init(int irq_num) { irq_num_ = irq_num; }
  void SetInterruptsEnabled(bool enabled) const {
    rust_uart_irq_provider_set_interrupts_enabled(static_cast<uint32_t>(irq_num_), enabled);
  }

 private:
  int irq_num_{0};
};

uart::all::KernelDriver<PlatformUartIoProvider, UartSyncPolicy, KernelIrqProvider> gUart;

size_t UnparseUart(char* buf, size_t len) {
  StringFile file{{buf, len}};
  gUart.Unparse(&file);
  return file.as_string_view().size();
}

void GetUartDriverInfo(UartDriverInfo* out) {
  gUart.Visit([out]<typename DriverType>(DriverType& driver) {
    using uart_type = DriverType::uart_type;
    using cfg_type = uart_type::config_type;
    if constexpr (ktl::is_same_v<cfg_type, zbi_dcfg_simple_t>) {
      out->has_simple_cfg = true;
      out->cfg_flags = driver.config().flags;
    } else {
      out->has_simple_cfg = false;
      out->cfg_flags = 0;
    }
    if constexpr (uart::MmioDriver<uart_type>) {
      out->kind = UartDriverKind::kMmio;
      out->irq = driver.config().irq;
      uart::MmioRange aligned_mmio_range = driver.mmio_range().AlignedTo(kPageSize);
      out->io_base = aligned_mmio_range.address;
      out->io_size = aligned_mmio_range.size;
    } else if constexpr (uart::PioDriver<uart_type>) {
      out->kind = UartDriverKind::kPio;
      out->irq = driver.config().irq;
      uart::IoPortRange ioports = driver.ioports();
      out->io_base = ioports.base;
      out->io_size = ioports.count;
    } else {  // Only |uart::null::Driver| is expected to have a different configuration type.
      constexpr auto kIsNullDriver = ktl::is_same_v<uart_type, uart::null::Driver>;
      ZX_ASSERT_MSG(kIsNullDriver, "Unexpected UART Configuration.");
      out->kind = UartDriverKind::kNull;
      out->irq = 0;
      out->io_base = 0;
      out->io_size = 0;
    }
  });
}

void InitUartInterrupt(uint32_t uart_irq) {
  gUart.Visit([uart_irq](auto& driver) { driver.InitInterrupt(uart_irq); });
}

void HandleUartInterrupt() {
  static constexpr auto rx_irq_handler = [](auto& rx_interrupt) {
    using RxInt = ktl::remove_reference_t<decltype(rx_interrupt)>;
    UartRxCallbacks cbs{
        .read_char = +[](void* ctx) -> uint8_t {
          auto& rx_int = *static_cast<RxInt*>(ctx);
          UartSyncPolicy::AssertHeld(rx_int.lock());
          return static_cast<uint8_t>(rx_int.ReadChar());
        },
        .disable_rx = +[](void* ctx) {
          auto& rx_int = *static_cast<RxInt*>(ctx);
          UartSyncPolicy::AssertHeld(rx_int.lock());
          rx_int.DisableInterrupt();
        },
        .target = &rx_interrupt,
    };
    rust_uart_rx_irq(&cbs, InvokeRxReadChar, InvokeRxDisable);
  };

  static constexpr auto tx_irq_handler = [](auto& tx_interrupt) {
    using TxInt = ktl::remove_reference_t<decltype(tx_interrupt)>;
    UartVoidCallback cb{
        .fn = +[](void* ctx) {
          auto& tx_int = *static_cast<TxInt*>(ctx);
          UartSyncPolicy::AssertHeld(tx_int.lock());
          tx_int.DisableInterrupt();
        },
        .target = &tx_interrupt,
    };
    rust_uart_tx_irq(&cb, InvokeVoidCallback);
  };

  gUart.Visit([](auto& driver) { driver.Interrupt(tx_irq_handler, rx_irq_handler); });
}

void EnableUartRxInterrupt() {
  gUart.Visit([](auto& driver) { driver.EnableRxInterrupt(); });
}

bool IsUartTxDrained() {
  bool drained = true;
  gUart.Visit([&drained](auto& driver) { drained = driver.TxDrained(); });
  return drained;
}

void PrepareUartForSuspend() {
  gUart.Visit([](auto& driver) { driver.PrepareForSuspend(); });
}

void WakeupUartFromSuspend() {
  gUart.Visit([](auto& driver) { driver.WakeupFromSuspend(); });
}

bool ReadUartChar(uint8_t* out_c) {
  ktl::optional<uint8_t> read;
  gUart.Visit([&](auto& driver) { read = driver.Read(); });
  if (read) {
    *out_c = *read;
    return true;
  }
  return false;
}

void WriteUart(const char* str, size_t len, void* guard_ctx, bool blocking) {
  gUart.Visit([str, len, guard_ctx, blocking](auto& driver) {
    driver.Write({str, len}, guard_ctx, blocking);
  });
}

}  // namespace

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_uart_enabled() { return static_cast<bool>(gUart); }

FFI_ALWAYS_INLINE void cpp_uart_set_driver(const void* serial) {
  gUart = *static_cast<const uart::all::Driver*>(serial);
}

FFI_ALWAYS_INLINE size_t cpp_uart_unparse(char* buf, size_t len) { return UnparseUart(buf, len); }

FFI_ALWAYS_INLINE void cpp_uart_get_driver_info(UartDriverInfo* out) { GetUartDriverInfo(out); }

FFI_ALWAYS_INLINE void cpp_uart_init_interrupt(uint32_t uart_irq) { InitUartInterrupt(uart_irq); }

FFI_ALWAYS_INLINE void cpp_uart_interrupt() { HandleUartInterrupt(); }

FFI_ALWAYS_INLINE void cpp_uart_enable_rx_interrupt() { EnableUartRxInterrupt(); }

FFI_ALWAYS_INLINE bool cpp_uart_tx_drained() { return IsUartTxDrained(); }

FFI_ALWAYS_INLINE void cpp_uart_prepare_for_suspend() { PrepareUartForSuspend(); }

FFI_ALWAYS_INLINE void cpp_uart_wakeup_from_suspend() { WakeupUartFromSuspend(); }

FFI_ALWAYS_INLINE bool cpp_uart_read(uint8_t* out_c) { return ReadUartChar(out_c); }

FFI_ALWAYS_INLINE void cpp_uart_write(const char* str, size_t len, void* guard_ctx, bool blocking) {
  WriteUart(str, len, guard_ctx, blocking);
}

}  // extern "C"
