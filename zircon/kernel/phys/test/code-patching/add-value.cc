// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "test.h"

// The build compiles this in several different ways, setting ADDEND and
// possibly ADDEND_BIAS differently in each.
#ifndef ADDEND_BIAS
#define ADDEND_BIAS 0
#endif

// Defined with external linkage before the entry point and prevented from being
// inlined so that its section precedes add_value in the object file.  This
// verifies that LLD's --symbol-ordering-file places HERMETIC_ENTRY at offset 0
// of the hermetic code blob without any explicit section attribute.
extern "C" [[gnu::noinline]] uint64_t add_value_helper(uint64_t x) { return x + ADDEND; }

extern "C" uint64_t add_value(uint64_t x) { return add_value_helper(x) + ADDEND_BIAS; }
