// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <zircon/assert.h>

#include <__verbose_abort>

#include <ktl/optional.h>
#include <ktl/utility.h>
#include <phys/output/log.h>
#include <phys/output/stdout.h>
#include <phys/runtime/main.h>
#include <phys/runtime/symbolize.h>

// kernel.phys always compiles with LK_DEBUGLEVEL=2 and assert_level_2 so
// assertions remain enabled regardless of the build-wide zx_assert_level.
static_assert(LK_DEBUGLEVEL == 2);
static_assert(ZX_ASSERT_LEVEL == 2);
static_assert(ZX_DEBUG_ASSERT_IMPLEMENTED);
#ifdef NDEBUG
#error "NDEBUG must not be defined in kernel.phys"
#endif

namespace {

[[noreturn, gnu::format(printf, 1, 0)]]
PHYS_SINGLETHREAD void vpanic(const char* format, va_list args) {
  CppPreparePanic();
  // Print the message.
  vprintf(format, args);
  va_end(args);

  // The format string typically won't have a \n at the end (and is not
  // required to have \n at the end to avoid a run-on line).  Any format
  // strings that have \n at the end will result in an extra empty line, which
  // can be avoided (if desired) by removing the \n from the end of the format
  // string.
  //
  // The semantics of ZX_PANIC() is that a \n at the end of the format string
  // is not needed to avoid a run-on line, so we ensure we won't have a run-on
  // line here.
  printf("\n");

  CppFinishPanic();
}

}  // namespace

// This is what ZX_ASSERT calls.
PHYS_SINGLETHREAD void __zx_panic(const char* format, ...) {
  va_list args;
  va_start(args, format);
  vpanic(format, args);
}

// This is what libc++ headers call.
[[noreturn]] PHYS_SINGLETHREAD void std::__libcpp_verbose_abort(const char* format, ...) noexcept {
  va_list args;
  va_start(args, format);
  vpanic(format, args);
}

extern "C" void CppPreparePanic() {
  // Panic output goes only to the console, in full, whatever the state of
  // stdout was before.
  gPhysStdout.set_verbosity(true);
  if (ktl::optional<Log> log = gPhysStdout.TakeLog()) {
    // Release without freeing back to the allocation pool during a panic.
    ktl::ignore = ktl::move(*log).TakeBuffer().release();
  }

  // LINT.IfChange(zircon_kernel_panic)
  printf("\nZIRCON KERNEL PANIC\n\n");
  // LINT.ThenChange(//zircon/kernel/lib/debuglog/debuglog.rs:zircon_kernel_panic)
}

extern "C" PHYS_SINGLETHREAD void CppFinishPanic() {
  // Print the backtrace and stack dump.
  if (gSymbolize) {
    gSymbolize->PrintBacktraces(gSymbolize->GetFramePointerBacktrace(),
                                gSymbolize->GetShadowCallStackBacktrace());

    uintptr_t sp = reinterpret_cast<uintptr_t>(__builtin_frame_address(0));
    gSymbolize->PrintStack(sp);
  }

  // Now crash.
  ArchPanicReset();
}
