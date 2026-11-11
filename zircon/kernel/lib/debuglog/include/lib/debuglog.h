// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_DEBUGLOG_INCLUDE_LIB_DEBUGLOG_H_
#define ZIRCON_KERNEL_LIB_DEBUGLOG_INCLUDE_LIB_DEBUGLOG_H_

#include <stdint.h>
#include <zircon/types.h>

#include <ktl/string_view.h>

// Severity Levels
#define DEBUGLOG_TRACE (0x10)
#define DEBUGLOG_DEBUG (0x20)
#define DEBUGLOG_INFO (0x30)
#define DEBUGLOG_WARNING (0x40)
#define DEBUGLOG_ERROR (0x50)
#define DEBUGLOG_FATAL (0x60)

// Returns ZX_ERR_BAD_STATE if the dlog has already started shutting down.
zx_status_t dlog_write(uint32_t severity, uint32_t flags, ktl::string_view str);

// Tell the debuglog that the system has started to panic so that subsequent
// writes won't wake any debuglog threads.  This function should be called
// *very* early in the process of panicking.  In particular, it should be called
// before |dlog_bluescreen_init|.
void dlog_panic_start();

// Print the equivalent of a "blue screen" message.  When called during a panic,
// this function should be called after |dlog_panic_start| to ensure that its
// printfs bypass the normal debuglog queue and drainer thread.
void dlog_bluescreen_init();

// Initialize the debuglog subsystem. Called once at extremely early boot.
extern "C" void dlog_init_early();

// Accessor to quickly determine if the debuglog bypass is enabled.
bool dlog_bypass();

#endif  // ZIRCON_KERNEL_LIB_DEBUGLOG_INCLUDE_LIB_DEBUGLOG_H_
