// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "zircon/system/ulib/inspector/gwp-asan.h"

#include <elf-search.h>
#include <lib/elfldltl/note.h>
#include <zircon/syscalls.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <span>
#include <type_traits>
#include <vector>

#include "sdk/lib/c/scudo/gwp_asan_info.h"

namespace inspector {
namespace {

// Upper bound on allocations made from untrusted crashed-process metadata (~2 MiB max).
constexpr size_t kMaxSimultaneousAllocations = 4096;

// Upper bound on a target PT_NOTE segment read to avoid OOM on corrupted program headers.
constexpr size_t kMaxNoteSegmentSize = 64 * 1024;

// Keep metadata and (2N + 2)-page pool byte-size calculations below free of size_t overflow.
static_assert(std::is_same_v<decltype(zx_system_get_page_size()), uint32_t>);
static_assert(kMaxSimultaneousAllocations <= SIZE_MAX / sizeof(gwp_asan::AllocationMetadata));
static_assert((2 * kMaxSimultaneousAllocations) + 2 <= SIZE_MAX / UINT32_MAX);

// Untrusted memory may hold non-{0,1} bytes in a bool, which is UB to load directly.
bool ValidateBool(const bool& untrusted_value) {
  static_assert(sizeof(bool) == sizeof(uint8_t));
  uint8_t raw = 0;
  memcpy(&raw, &untrusted_value, sizeof(raw));
  return raw == 0 || raw == 1;
}

// Reject invalid raw bytes that would trigger __builtin_trap() in gwp_asan::ErrorToString().
bool ValidateErrorType(gwp_asan::Error error) {
  switch (error) {
    case gwp_asan::Error::UNKNOWN:
    case gwp_asan::Error::USE_AFTER_FREE:
    case gwp_asan::Error::DOUBLE_FREE:
    case gwp_asan::Error::INVALID_FREE:
    case gwp_asan::Error::BUFFER_OVERFLOW:
    case gwp_asan::Error::BUFFER_UNDERFLOW:
      return true;
  }
  return false;
}

fit::result<GwpAsanError> ValidateAllocatorState(const gwp_asan::AllocatorState& state) {
  auto make_error = [&] {
    std::array<uint8_t, 4> magic;
    memcpy(magic.data(), state.VersionMagic.Magic, 4);
    return fit::error(ValidationFailed{
        .magic = magic,
        .version = state.VersionMagic.Version,
        .max_allocations = state.MaxSimultaneousAllocations,
    });
  };

  using gwp_asan::AllocatorVersionMagic;
  const size_t page_size = zx_system_get_page_size();
  if (state.MaxSimultaneousAllocations == 0 ||
      state.MaxSimultaneousAllocations > kMaxSimultaneousAllocations ||
      memcmp(state.VersionMagic.Magic, AllocatorVersionMagic::kAllocatorVersionMagic,
             sizeof(AllocatorVersionMagic::kAllocatorVersionMagic)) != 0 ||
      state.VersionMagic.Version != AllocatorVersionMagic::kAllocatorVersion ||
      state.PageSize != page_size || !ValidateErrorType(state.FailureType)) {
    return make_error();
  }

  // A zero base would let __gwp_asan_error_is_mine() falsely claim non-page-fault crashes (addr 0).
  if (state.GuardedPagePool == 0 || state.GuardedPagePool >= state.GuardedPagePoolEnd) {
    return make_error();
  }
  // Upstream getNearestSlot() uses raw `Ptr % PageSize`, assuming a page-aligned pool base.
  if (state.GuardedPagePool % page_size != 0) {
    return make_error();
  }
  // GuardedPoolAllocator::init() maps N slots, N+1 guard pages, and 1 internal-crash page.
  const size_t expected_pool_bytes =
      (state.MaxSimultaneousAllocations * state.maximumAllocationSize()) +
      ((state.MaxSimultaneousAllocations + 1) * page_size) + page_size;
  if (state.GuardedPagePoolEnd - state.GuardedPagePool != expected_pool_bytes) {
    return make_error();
  }
  return fit::ok();
}

fit::result<GwpAsanError> ValidateMetadataForFault(
    const gwp_asan::AllocatorState& state,
    std::span<const gwp_asan::AllocationMetadata> metadata_list, uintptr_t faulting_addr) {
  // Upstream getNearestSlot() can return MaxSimultaneousAllocations on the last two pool pages.
  if (!state.pointerIsMine(reinterpret_cast<const void*>(faulting_addr))) {
    return fit::error(MetadataMappingFailed{.faulting_addr = faulting_addr});
  }
  const size_t slot = state.getNearestSlot(faulting_addr);
  if (slot >= metadata_list.size()) {
    return fit::error(MetadataMappingFailed{.faulting_addr = faulting_addr});
  }

  // Reject corrupted bools (UB on load) or oversized TraceSize (OOB read in upstream unpack()).
  const auto& meta = metadata_list[slot];
  if (!ValidateBool(meta.IsDeallocated) || !ValidateBool(meta.HasCrashed) ||
      meta.AllocationTrace.TraceSize > gwp_asan::AllocationMetadata::kStackFrameStorageBytes ||
      meta.DeallocationTrace.TraceSize > gwp_asan::AllocationMetadata::kStackFrameStorageBytes) {
    return fit::error(MetadataMappingFailed{.faulting_addr = faulting_addr});
  }
  return fit::ok();
}

uintptr_t FindGwpAsanInfoAddr(const zx::process& process) {
  uintptr_t libc_gwp_asan_info_addr = 0;
  elf_search::ForEachModule(process, [&](const elf_search::ModuleInfo& info) {
    if (info.name != "libc.so") {
      return;
    }
    for (const auto& phdr : info.phdrs) {
      if (phdr.p_type != PT_NOTE || phdr.p_memsz > kMaxNoteSegmentSize) {
        continue;
      }
      // Read the whole segment.
      std::vector<std::byte> notes(phdr.p_memsz);
      size_t actual;
      if (process.read_memory(info.vaddr + phdr.p_vaddr, notes.data(), notes.size(), &actual) !=
              ZX_OK ||
          actual != notes.size()) {
        return;
      }
      for (const elfldltl::ElfNote& note : elfldltl::ElfNoteSegment<>(notes)) {
        if (note.type == GWP_ASAN_NOTE_TYPE) {
          if (note.desc.size() != sizeof(uint64_t)) {
            return;
          }
          uint64_t rel_addr;
          memcpy(&rel_addr, note.desc.data(), sizeof(rel_addr));
          const size_t desc_offset = static_cast<size_t>(note.desc.data() - notes.data());
          // gwp_asan_note.S encodes an offset relative to this descriptor's own virtual address.
          libc_gwp_asan_info_addr = info.vaddr + phdr.p_vaddr + desc_offset + rel_addr;
          break;
        }
      }
    }
  });
  return libc_gwp_asan_info_addr;
}

}  // namespace

uintptr_t FindGwpAsanInfoAddrForTesting(const zx::process& process) {
  return FindGwpAsanInfoAddr(process);
}

fit::result<GwpAsanError> inspector_get_gwp_asan_info(const zx::process& process,
                                                      const zx_exception_report_t& exception_report,
                                                      GwpAsanInfo* info) {
  // If a page fault was caused because there is no memory available,
  // it's not a gwp-asan error.
  if (exception_report.header.type == ZX_EXCP_FATAL_PAGE_FAULT &&
      static_cast<zx_status_t>(exception_report.context.synth_code) == ZX_ERR_NO_MEMORY) {
    info->error_type = nullptr;
    return fit::ok();
  }

  // Find the GWP-ASan note.
  const uintptr_t libc_gwp_asan_info_addr = FindGwpAsanInfoAddr(process);
  if (!libc_gwp_asan_info_addr) {
    return fit::error(GwpAsanInfoAddressNotFound{});
  }

  // Read the __libc_gwp_asan_info.
  gwp_asan::LibcGwpAsanInfo libc_gwp_asan_info;
  size_t actual;
  zx_status_t status = process.read_memory(libc_gwp_asan_info_addr, &libc_gwp_asan_info,
                                           sizeof(libc_gwp_asan_info), &actual);
  if (status != ZX_OK || actual != sizeof(libc_gwp_asan_info)) {
    return fit::error(LibcGwpAsanInfoReadFailed{
        .status = status,
        .libc_gwp_asan_info_addr = libc_gwp_asan_info_addr,
        .actual_size = actual,
    });
  }

  // Read the allocator state.
  gwp_asan::AllocatorState state;
  uintptr_t state_addr = reinterpret_cast<uintptr_t>(libc_gwp_asan_info.state);
  status = process.read_memory(state_addr, &state, sizeof(state), &actual);
  if (status != ZX_OK || actual != sizeof(state)) {
    return fit::error(AllocatorStateReadFailed{
        .status = status,
        .address = state_addr,
        .actual_size = actual,
    });
  }

  // Validate untrusted state from the crashed process (also unset when GWP-ASan is disabled).
  if (auto result = ValidateAllocatorState(state); result.is_error()) {
    return result;
  }

  uint64_t faulting_addr = 0;
  if (exception_report.header.type == ZX_EXCP_FATAL_PAGE_FAULT) {
#if defined(__x86_64__)
    faulting_addr = exception_report.context.arch.u.x86_64.cr2;
#elif defined(__aarch64__)
    faulting_addr = exception_report.context.arch.u.arm_64.far;
#elif defined(__riscv)
    faulting_addr = exception_report.context.arch.u.riscv_64.tval;
#else
#error What arch?
#endif
  }

  if (!__gwp_asan_error_is_mine(&state, faulting_addr)) {
    info->error_type = nullptr;
    return fit::ok();
  }

  // Read the allocator metadata.
  using gwp_asan::AllocationMetadata;
  std::vector<AllocationMetadata> metadata_list(state.MaxSimultaneousAllocations);
  uintptr_t metadata_addr = reinterpret_cast<uintptr_t>(libc_gwp_asan_info.metadata);
  size_t expected_size = sizeof(AllocationMetadata) * metadata_list.size();
  status = process.read_memory(metadata_addr, metadata_list.data(), expected_size, &actual);
  if (status != ZX_OK || actual != expected_size) {
    return fit::error(MetadataReadFailed{
        .status = status,
        .address = metadata_addr,
        .expected_size = expected_size,
        .actual_size = actual,
    });
  }

  if (!faulting_addr) {
    faulting_addr =
        __gwp_asan_get_internal_crash_address(&state, state.internallyDetectedErrorFaultAddress());
  }

  if (auto result = ValidateMetadataForFault(state, metadata_list, faulting_addr);
      result.is_error()) {
    return result;
  }

  info->faulting_addr = faulting_addr;
  info->error_type = gwp_asan::ErrorToString(
      __gwp_asan_diagnose_error(&state, metadata_list.data(), faulting_addr));

  const AllocationMetadata* metadata =
      __gwp_asan_get_metadata(&state, metadata_list.data(), faulting_addr);
  if (!metadata) {
    return fit::error(MetadataMappingFailed{
        .faulting_addr = faulting_addr,
    });
  }
  info->allocation_address = __gwp_asan_get_allocation_address(metadata);
  info->allocation_size = __gwp_asan_get_allocation_size(metadata);

  // TODO: Also include the thread id after gwp_asan::getThreadID() is supported on Fuchsia,
  //       which lives in //third_party/scudo/gwp_asan/platform_specific/common_fuchsia.cpp.
  info->allocation_trace.resize(AllocationMetadata::kMaxTraceLengthToCollect);
  size_t trace_size = __gwp_asan_get_allocation_trace(metadata, info->allocation_trace.data(),
                                                      AllocationMetadata::kMaxTraceLengthToCollect);
  info->allocation_trace.resize(trace_size);

  if (__gwp_asan_is_deallocated(metadata)) {
    info->deallocation_trace.resize(AllocationMetadata::kMaxTraceLengthToCollect);
    trace_size = __gwp_asan_get_deallocation_trace(metadata, info->deallocation_trace.data(),
                                                   AllocationMetadata::kMaxTraceLengthToCollect);
    info->deallocation_trace.resize(trace_size);
  } else {
    info->deallocation_trace.resize(0);
  }

  return fit::ok();
}

}  // namespace inspector
