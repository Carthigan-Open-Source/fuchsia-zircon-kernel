// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_IDLE_STATES_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_IDLE_STATES_H_

#include <zircon/compiler.h>
#include <zircon/time.h>
#include <zircon/types.h>

#define X86_MAX_CSTATES 12

typedef struct x86_idle_state {  // NOLINT(modernize-use-using)
  // A human-readable name for the state.
  const char* name;
  // The value to set the mwait hint register to in order to enter the state.
  uint32_t mwait_hint;
  // The expected latency (in us) of exiting the C-state.
  uint32_t exit_latency;
  // Whether entering the state can result in a TLB flush.
  bool flushes_tlb;
} x86_idle_state_t;

typedef struct x86_idle_states {  // NOLINT(modernize-use-using)
  // A list of states supported by the system, sorted by descending
  // latency to exit the state.
  // The list must be non-empty and end with X86_CSTATE_C1; all states after
  // this entry must be ignored.
  x86_idle_state_t states[X86_MAX_CSTATES];
  // A bitmask of MWAIT hints which the system can request to enter.
  //
  // Bit x being set means that MWAIT(Cx+1) can be requested. For example:
  //   0b0000 0000 0001 1111
  // Allows states MWAIT(C1-C5) (and all of their sub-states) to be requested.
  //
  // NB:
  //  - The base state C1 is always allowed, so bit 0 is ignored.
  //  - MWAIT(Cx) does not necessarily map to C-state x; for example on Kaby
  //    Lake processors, C-state C6 has mwait hint 0x20 (MWAIT(C3)).
  //
  // Can be overridden via `k idlestates setmask`.
  uint32_t default_state_mask;
} x86_idle_states_t;

// Every processor must support at least C1.
#define X86_CSTATE_C1_MWAIT_HINT 0x00

constexpr uint32_t kX86IdleStateMaskC1Only = 0x1;

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_IDLE_STATES_H_
