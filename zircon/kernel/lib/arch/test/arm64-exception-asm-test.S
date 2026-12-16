// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/arch/arm64/exception-asm.h>

// Verify a table with no explicit entries using .vbar_default_entry.
.vbar_table test_default_table, global
.end_vbar_table

// Default handler that encodes its table offset into x0 so the test can
// confirm every omitted slot received its own offset (not 0).
.macro test_default_slot name, offset
  movz x0, #\offset
  ret
.endm

// Verify leading, middle (after defined entries), and trailing omitted slots,
// plus a full 32-instruction entry and an empty entry.
.vbar_table test_sparse_table, global, test_default_slot
  .vbar_function test_sparse_table_sync_current_sp_elx
    movz x0, #0x1200
    ret
  .end_vbar_function

  .vbar_function test_sparse_table_irq_current_sp_elx
    .rept 31
      nop
    .endr
    ret
  .end_vbar_function

  // fiq_current_sp_elx (0x300) intentionally omitted.

  .vbar_function test_sparse_table_serror_current_sp_elx
    movz x0, #0x1380
    ret
  .end_vbar_function

  // Empty entry (0 instructions): should still pad to the next 0x80 boundary.
  .vbar_function test_sparse_table_sync_lower_a64
  .end_vbar_function

  .vbar_function test_sparse_table_irq_lower_a64
    movz x0, #0x1480
    ret
  .end_vbar_function

  // fiq_lower_a64 (0x500) intentionally omitted.

  .vbar_function test_sparse_table_serror_lower_a64
    movz x0, #0x1580
    ret
  .end_vbar_function

  // lower_a32 (0x600..0x780) intentionally omitted.
.end_vbar_table
