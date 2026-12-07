// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <zircon/types.h>

#ifndef ZIRCON_KERNEL_ARCH_ARM64_USER_COPY_USER_COPY_H_
#define ZIRCON_KERNEL_ARCH_ARM64_USER_COPY_USER_COPY_H_

// Typically we would not use structs as function return values, but in this case it enables us to
// very efficiently use the 2 registers for return values to encode the optional flags and va
// page fault values.
struct Arm64UserCopyRet {
  zx_status_t status;
  unsigned int pf_flags;
  zx_vaddr_t pf_va;
};
static_assert(sizeof(Arm64UserCopyRet) == 16, "Arm64UserCopyRet has unexpected size");

#ifndef ARM64_USERCOPY_FN
#define ARM64_USERCOPY_FN _arm64_user_copy
#endif

// This is the same as memcpy, except that it takes a pointer to the current thread's
// `data_fault_resume`, where it temporarily stores the fault recovery PC for bad page faults to
// user addresses during the call, and a `fault_return_mask`. When `fault_return_mask` clears fault
// handler bits (e.g. `ARM64_USER_COPY_CAPTURE_PAGE_FAULTS` or
// `ARM64_USER_COPY_CAPTURE_ALL_FAULTS`), the returned struct has `pf_flags` and `pf_va` filled out
// on fault; otherwise they are ignored. `arch_copy_from_user*` and `arch_copy_to_user*` in
// `arch/arm64/src/user_copy.rs` and benchmarks should be the only callers of this.
extern "C" Arm64UserCopyRet ARM64_USERCOPY_FN(void* dst, const void* src, size_t len,
                                              uint64_t* fault_return, uint64_t fault_return_mask);
#endif  // ZIRCON_KERNEL_ARCH_ARM64_USER_COPY_USER_COPY_H_
