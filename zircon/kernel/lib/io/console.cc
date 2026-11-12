// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <assert.h>
#include <ctype.h>
#include <debug.h>
#include <lib/counters.h>
#include <lib/debuglog.h>
#include <lib/io.h>
#include <lib/kconcurrent/chainlock_transaction.h>
#include <lib/persistent-debuglog.h>
#include <lib/zircon-internal/macros.h>
#include <platform.h>
#include <string.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <arch/ops.h>
#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/percpu.h>
#include <kernel/thread.h>
#include <ktl/array.h>
#include <ktl/atomic.h>
#include <platform/debug.h>
#include <vm/vm.h>

namespace {

enum class SkipPersistedDebuglog { No = 0, Yes };

constexpr size_t kMaxFlushDepth = PerCpuStdoutState::kMaxFlushDepth;

KCOUNTER(stdout_dropped_lines, "io.stdout.dropped_lines")

DECLARE_SINGLETON_SPINLOCK_WITH_TYPE(dputc_spin_lock, MonitoredSpinLock);

// Tracks active flush nesting on this CPU and claims a per-CPU staging buffer
// when available.
//
// Only a holder that cannot be rescheduled uses the per-CPU state. That is the
// case when blocking is disallowed, or when interrupts are disabled and a
// spinlock is held, which defers any reschedule until after this scope.
// Otherwise the constructor disables preemption.
//
// The exception is a thread with interrupts disabled, no spinlock held, and an
// active ChainLockTransaction. Reenabling preemption there could flush a
// pending preemption inside the transaction, so it claims nothing. It falls
// back to the stack, and its flushes do not count toward kMaxFlushDepth.
class ScopedFlushBuffer {
 public:
  ScopedFlushBuffer() {
    if (!arch_blocking_disallowed()) {
      const bool ints_disabled = arch_ints_disabled();
      if (!ints_disabled || arch_num_spinlocks_held() == 0) {
        if (unlikely(ints_disabled && ChainLockTransaction::Active() != nullptr)) {
          return;
        }
        disable_preempt_ = true;
        Thread::Current::preemption_state().PreemptDisable();
      }
    }
    ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
    state_ = &percpu::GetCurrent().stdout_state;
    depth_ = state_->flush_depth.load(ktl::memory_order_relaxed);
    if (likely(depth_ < kMaxFlushDepth)) {
      state_->flush_depth.store(depth_ + 1, ktl::memory_order_relaxed);
      ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
    }
  }

  ~ScopedFlushBuffer() {
    if (likely(state_ != nullptr && depth_ < kMaxFlushDepth)) {
      ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
      state_->flush_depth.store(depth_, ktl::memory_order_relaxed);
      ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
    }
    if (disable_preempt_) {
      Thread::Current::preemption_state().PreemptReenable();
    }
  }

  ScopedFlushBuffer(const ScopedFlushBuffer&) = delete;
  ScopedFlushBuffer& operator=(const ScopedFlushBuffer&) = delete;

  // Returns true if this flush is nested too deeply and its line must be dropped.
  bool too_deep() const { return depth_ >= kMaxFlushDepth; }

  char* data() {
    return likely(state_ != nullptr && depth_ < state_->flush_buffers.size())
               ? state_->flush_buffers[depth_].data()
               : nullptr;
  }

 private:
  PerCpuStdoutState* state_ = nullptr;
  size_t depth_ = 0;
  bool disable_preempt_ = false;
};

}  // namespace

void serial_write(ktl::string_view str) {
  Guard<MonitoredSpinLock, IrqSave> guard{dputc_spin_lock::Get(), SOURCE_TAG};

  // Write out the serial port.
  platform_dputs_irq(str.data(), str.size());
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
extern "C" FFI_ALWAYS_INLINE void cpp_serial_write(const char* ptr, size_t len) {
  serial_write({ptr, len});
}

static void stdout_write(ktl::string_view str, SkipPersistedDebuglog skip_pdlog) {
  if (skip_pdlog == SkipPersistedDebuglog::No) {
    persistent_dlog_write(str);
  }

  if (dlog_bypass() == false) {
    if (dlog_write(DEBUGLOG_INFO, 0, str) == ZX_OK)
      return;
  }
  serial_write(str);
}

// Flushes `lb` through a stack buffer when per-CPU staging buffers are in use.
[[gnu::noinline, gnu::cold]] static void flush_linebuffer_stack(Thread::Linebuffer& lb, size_t len,
                                                                SkipPersistedDebuglog skip_pdlog) {
  ktl::array<char, Thread::Linebuffer::kBufferSize> buf;
  memcpy(buf.data(), lb.buffer.data(), len);
  lb.pos = 0;

  stdout_write({buf.data(), len}, skip_pdlog);
}

static void flush_linebuffer(Thread::Linebuffer& lb, size_t len, SkipPersistedDebuglog skip_pdlog) {
  ScopedFlushBuffer flush_buf;
  if (likely(flush_buf.data() != nullptr)) {
    memcpy(flush_buf.data(), lb.buffer.data(), len);
    lb.pos = 0;

    stdout_write({flush_buf.data(), len}, skip_pdlog);
    return;
  }

  if (likely(!flush_buf.too_deep())) {
    flush_linebuffer_stack(lb, len, skip_pdlog);
  } else {
    kcounter_add(stdout_dropped_lines, 1);
    lb.pos = 0;
  }
}

static void stdout_write_buffered(ktl::string_view str, SkipPersistedDebuglog skip_pdlog) {
  Thread* t = Thread::Current::Get();

  if (unlikely(t == nullptr)) {
    stdout_write(str, skip_pdlog);
    return;
  }

  // Use a per-CPU buffer when blocking is disallowed so interrupt handlers do
  // not touch the interrupted thread's buffer.
  Thread::Linebuffer& lb = arch_blocking_disallowed()
                               ? percpu::GetCurrent().stdout_state.irq_linebuffer
                               : t->linebuffer();

  // Don't continue if the line buffer pointer is corrupted.
  if (unlikely(!is_kernel_address((uintptr_t)lb.buffer.data()))) {
    stdout_write("<linebuffer corruption>\n"sv, skip_pdlog);
    return;
  }

  while (!str.empty()) {
    size_t pos = lb.pos;
    // Don't continue if the buffer position is corrupted.
    if (unlikely(pos >= lb.buffer.size())) {
      stdout_write("<linebuffer corruption>\n"sv, skip_pdlog);
      return;
    }

    size_t remaining = lb.buffer.size() - pos;
    auto substring = str.substr(0, remaining);
    size_t newline_pos = substring.find_first_of('\n');

    size_t size;
    bool inject;
    bool flush;
    if (newline_pos != substring.npos) {
      // A newline that fits in our remaining buffer.
      size = newline_pos + 1;
      inject = false;
      flush = true;
    } else if (substring.size() == remaining) {
      // We fill the buffer, injecting a newline.
      size = remaining - 1;
      inject = true;
      flush = true;
    } else {
      // We only add to the buffer.
      size = substring.size();
      inject = false;
      flush = false;
    }

    memcpy(&lb.buffer[pos], substring.data(), size);
    str.remove_prefix(size);
    pos += size;

    if (inject) {
      lb.buffer[pos] = '\n';
      pos += 1;
    }
    if (flush) {
      flush_linebuffer(lb, pos, skip_pdlog);
    } else {
      lb.pos = pos;
    }
  }
}

// This is what printf calls.  Really this could and should be const.
// But all the stdio function signatures require non-const `FILE*`.
FILE gStdout{[](ktl::string_view str) {
  stdout_write_buffered(str, SkipPersistedDebuglog::No);
  return static_cast<int>(str.size());
}};

FILE gSerialFile{[](ktl::string_view str) {
  serial_write(str);
  return static_cast<int>(str.size());
}};

FILE gStdoutUnbuffered{[](ktl::string_view str) {
  stdout_write(str, SkipPersistedDebuglog::No);
  return static_cast<int>(str.size());
}};

FILE gStdoutNoPersist{[](ktl::string_view str) {
  stdout_write_buffered(str, SkipPersistedDebuglog::Yes);
  return static_cast<int>(str.size());
}};
