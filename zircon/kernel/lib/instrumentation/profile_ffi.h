// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_INSTRUMENTATION_PROFILE_FFI_H_
#define ZIRCON_KERNEL_LIB_INSTRUMENTATION_PROFILE_FFI_H_

#include <lib/llvm-profdata/llvm-profdata.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>

#include <kernel/ffi.h>

__BEGIN_CDECLS

void cpp_llvm_profdata_new(ffi::Uninitialized<LlvmProfdata>* out);
void cpp_llvm_profdata_init(LlvmProfdata* profdata, const uint8_t* build_id, size_t build_id_len);
size_t cpp_llvm_profdata_size_bytes(const LlvmProfdata* profdata);
void cpp_llvm_profdata_write_fixed_data(LlvmProfdata* profdata, uint8_t* data, size_t data_len,
                                        ffi::Uninitialized<LlvmProfdata::LiveData>* out);
void cpp_llvm_profdata_bounds(const LlvmProfdata* profdata,
                              ffi::Uninitialized<LlvmProfdata::LiveDataBounds>* out);
void cpp_llvm_profdata_live_data_for_bounds(const LlvmProfdata* profdata, uint8_t* bounds_data,
                                            size_t bounds_size,
                                            ffi::Uninitialized<LlvmProfdata::LiveData>* out);
void cpp_llvm_profdata_copy_live_data(LlvmProfdata* profdata, const LlvmProfdata::LiveData* data);
void cpp_llvm_profdata_use_live_data(const LlvmProfdata::LiveData* data);

__END_CDECLS

#endif  // ZIRCON_KERNEL_LIB_INSTRUMENTATION_PROFILE_FFI_H_
