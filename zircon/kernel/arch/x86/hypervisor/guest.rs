// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Rust definitions backing the C++ `Guest` class declared in `<arch/hypervisor.h>`.
//!
//! Layouts shared with C++ are asserted at compile time against the definitions bindgen generates
//! from the C++ header (the `guest_bindings` crate).

use core::mem::{align_of, size_of};
use guest_bindings as bindings;
use id_allocator::IdAllocator;
use zr::static_assert;

use crate::ksync_kernel::TrackedMutex;

/// Maximum VCPUs per guest.
pub const MAX_GUEST_VCPUS: usize = 64;

static_assert!(MAX_GUEST_VCPUS == bindings::Guest_kMaxGuestVcpus);

/// VPIDs of a guest's VCPUs are allocated in the range [`MIN_VPID`, `MAX_VPID`). VPID 0 is
/// reserved for the host.
const MIN_VPID: usize = 1;
const MAX_VPID: usize = MAX_GUEST_VCPUS + 1;
const VPID_BITMAP_WORDS: usize = MAX_VPID.div_ceil(usize::BITS as usize);

/// Allocates the VPIDs of a guest's VCPUs.
///
/// The C++ `VpidAllocator` in `<arch/hypervisor.h>` is a facade over this type.
pub type VpidAllocator = IdAllocator<u16, TrackedMutex, MAX_VPID, MIN_VPID, VPID_BITMAP_WORDS>;

// `VpidAllocator::init` only fails if the largest VPID does not fit in a `u16`.
static_assert!(MAX_VPID - 1 <= u16::MAX as usize);

// The C++ `VpidAllocator` facade stores the Rust `VpidAllocator` in place.
static_assert!(size_of::<VpidAllocator>() == size_of::<bindings::VpidAllocator>());
static_assert!(align_of::<VpidAllocator>() == align_of::<bindings::VpidAllocator>());
