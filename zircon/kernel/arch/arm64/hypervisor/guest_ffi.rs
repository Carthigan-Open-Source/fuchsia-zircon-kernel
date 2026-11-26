// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// TODO(https://fxbug.dev/572853263): Remove once vcpu.cc is ported to Rust.

use core::mem::MaybeUninit;
use zx_status::Status;

use super::guest::VpidAllocator;

/// FFI entry point for `VpidAllocator::TryAlloc`, writing the allocated VPID to `out` on `Ok(())`.
// SAFETY: Symbol name is prefixed and unique across the kernel link unit, matching the C++
// declaration in `<arch/hypervisor.h>` with compatible C ABI types (`out` is write-only and may
// be uninitialized on entry).
#[unsafe(no_mangle)]
extern "C" fn rust_vpid_allocator_try_alloc(
    allocator: &VpidAllocator,
    out: &mut MaybeUninit<u16>,
) -> Result<(), Status> {
    out.write(allocator.try_alloc()?);
    Ok(())
}

/// FFI entry point for `VpidAllocator::Free`.
// SAFETY: Symbol name is prefixed and unique across the kernel link unit, matching the C++
// declaration in `<arch/hypervisor.h>` with compatible C ABI types.
#[unsafe(no_mangle)]
extern "C" fn rust_vpid_allocator_free(allocator: &VpidAllocator, vpid: u16) -> Result<(), Status> {
    allocator.free(vpid)
}
