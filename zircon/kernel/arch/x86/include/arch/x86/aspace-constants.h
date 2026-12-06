// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_ASPACE_CONSTANTS_H_
#define ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_ASPACE_CONSTANTS_H_

#include <stddef.h>
#include <stdint.h>

#include <arch/x86/mmu.h>

// Size and alignment of the Rust `X86ArchVmAspace` state that C++ stores inline
// in an `OpaqueStorage`. The size is an upper bound verified at compile time on
// the Rust side via `zr::static_assert_size_and_align!`.
//
// The Rust struct embeds both `IoBitmap` (`TrackedSpinlock`) and `X86PageTable`
// (`TrackedMutex`). Each raw lock grows by 8 bytes when `WITH_LOCK_DEP` is
// enabled and by another 8 bytes when lock name / spinlock tracing is enabled
// (which itself defines `WITH_LOCK_DEP`), so the lockdep bound leaves room for
// both while the non-lockdep bound is exact.
#if WITH_LOCK_DEP
constexpr size_t kX86ArchVmAspaceStateSize = 200;
#else
constexpr size_t kX86ArchVmAspaceStateSize = 168;
#endif
constexpr size_t kX86ArchVmAspaceStateAlign = 8;

constexpr size_t kX86VmICacheConsistencyManagerStateSize = 1;
constexpr size_t kX86VmICacheConsistencyManagerStateAlign = 1;

// Typed page-table geometry constants evaluated from `<page_tables/x86/constants.h>`.
constexpr size_t kX86NoOfPtEntries = NO_OF_PT_ENTRIES;
constexpr size_t kX86Pml4Shift = PML4_SHIFT;
constexpr size_t kX86PdpShift = PDP_SHIFT;
constexpr size_t kX86PdShift = PD_SHIFT;
constexpr size_t kX86PtShift = PT_SHIFT;
constexpr size_t kX86AddrOffset = ADDR_OFFSET;

// Typed page-table entry flags evaluated from `<page_tables/x86/constants.h>`
// and `<arch/x86/mmu.h>`.
constexpr uint64_t kX86MmuPgP = X86_MMU_PG_P;
constexpr uint64_t kX86MmuPgRw = X86_MMU_PG_RW;
constexpr uint64_t kX86MmuPgU = X86_MMU_PG_U;
constexpr uint64_t kX86MmuPgA = X86_MMU_PG_A;
constexpr uint64_t kX86MmuPgD = X86_MMU_PG_D;
constexpr uint64_t kX86MmuPgPs = X86_MMU_PG_PS;
constexpr uint64_t kX86MmuPgPtePat = X86_MMU_PG_PTE_PAT;
constexpr uint64_t kX86MmuPgLargePat = X86_MMU_PG_LARGE_PAT;
constexpr uint64_t kX86MmuPgG = X86_MMU_PG_G;
constexpr uint64_t kX86MmuPgNx = X86_MMU_PG_NX;
constexpr uint64_t kX86FlagsMask = X86_FLAGS_MASK;

// Typed EPT page-table entry flags evaluated from `<arch/x86/mmu.h>`.
constexpr uint64_t kX86EptR = X86_EPT_R;
constexpr uint64_t kX86EptW = X86_EPT_W;
constexpr uint64_t kX86EptX = X86_EPT_X;
constexpr uint64_t kX86EptA = X86_EPT_A;
constexpr uint64_t kX86EptD = X86_EPT_D;
constexpr uint64_t kX86EptMemoryTypeMask = X86_EPT_MEMORY_TYPE_MASK;
constexpr uint64_t kX86EptUc = X86_EPT_UC;
constexpr uint64_t kX86EptWc = X86_EPT_WC;
constexpr uint64_t kX86EptWb = X86_EPT_WB;

// Typed KASAN shadow page-table flags evaluated from `<arch/x86/mmu.h>`.
constexpr uint64_t kX86KernelKasanRwPtFlags = X86_KERNEL_KASAN_RW_PT_FLAGS;
constexpr uint64_t kX86KernelKasanPdFlags = X86_KERNEL_KASAN_PD_FLAGS;

// Computed PAT selector flags and page table masks evaluated by the C
// preprocessor from `<arch/x86/mmu.h>` and `<page_tables/x86/constants.h>`.
constexpr uint64_t kX86MmuPtePatWriteback = X86_MMU_PTE_PAT_WRITEBACK;
constexpr uint64_t kX86MmuPtePatUncachable = X86_MMU_PTE_PAT_UNCACHABLE;
constexpr uint64_t kX86MmuPtePatWriteCombining = X86_MMU_PTE_PAT_WRITE_COMBINING;
constexpr uint64_t kX86MmuPtePatMask = X86_MMU_PTE_PAT_MASK;

constexpr uint64_t kX86MmuLargePatWriteback = X86_MMU_LARGE_PAT_WRITEBACK;
constexpr uint64_t kX86MmuLargePatUncachable = X86_MMU_LARGE_PAT_UNCACHABLE;
constexpr uint64_t kX86MmuLargePatWriteCombining = X86_MMU_LARGE_PAT_WRITE_COMBINING;
constexpr uint64_t kX86MmuLargePatMask = X86_MMU_LARGE_PAT_MASK;

constexpr uint64_t kX86PdptAddrMask = X86_PDPT_ADDR_MASK;
constexpr uint64_t kX86PgFrame = X86_PG_FRAME;
constexpr uint64_t kX86LargePageFrame = X86_LARGE_PAGE_FRAME;
constexpr uint64_t kX86HugePageFrame = X86_HUGE_PAGE_FRAME;
constexpr uint64_t kX86LargeFlagsMask = X86_LARGE_FLAGS_MASK;

constexpr size_t kX86PageOffsetMask4Kb = PAGE_OFFSET_MASK_4KB;
constexpr size_t kX86PageOffsetMaskLarge = PAGE_OFFSET_MASK_LARGE;
constexpr size_t kX86PageOffsetMaskHuge = PAGE_OFFSET_MASK_HUGE;

#endif  // ZIRCON_KERNEL_ARCH_X86_INCLUDE_ARCH_X86_ASPACE_CONSTANTS_H_
