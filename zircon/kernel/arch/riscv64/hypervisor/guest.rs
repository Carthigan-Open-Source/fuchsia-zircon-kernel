// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Nulled-out RISC-V hypervisor `Guest` stub.

use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{Recyclable, RefPtr, UniquePtr};
use zx_status::Status;
use zx_types::zx_vaddr_t;

use crate::object::PortDispatcher;
use crate::vm::vm_address_region::VmAddressRegion;

/// Represents a guest within the hypervisor.
///
/// Uninhabited on RISC-V because hypervisor support is not implemented.
///
/// # Safety-usable invariant
///
/// Any live `Guest` returned by [`Guest::create`] vacuously satisfies the cross-architecture
/// `Guest` invariants (including `LK_INIT_LEVEL_KERNEL` completion), because `Guest` is
/// uninhabited and [`Guest::create`] always returns `Err(Status::NOT_SUPPORTED)`.
#[derive(Debug)]
pub enum Guest {}

// SAFETY: `Guest` is uninhabited, so no valid, fully-initialized `Guest` can ever exist.
// `allocate` retains the default `Err(AllocError)` implementation, and `recycle` is unreachable
// for any caller satisfying its `# Safety` precondition that `ptr` points to a valid,
// fully-initialized `Guest`.
unsafe impl Recyclable for Guest {
    /// # Safety
    ///
    /// Per [`Recyclable::recycle`], the caller must ensure `ptr` points to a valid,
    /// fully-initialized `Guest` with no other references and is not used after this call. Because
    /// `Guest` is uninhabited on RISC-V, no valid instance can exist and this method is
    /// unreachable.
    unsafe fn recycle(_ptr: NonNull<Self>) {
        unreachable!("Guest is uninhabited on riscv64");
    }
}

impl Guest {
    /// Creates a guest.
    ///
    /// Always returns `Err(Status::NOT_SUPPORTED)` on RISC-V.
    ///
    /// # Safety-usable invariant
    ///
    /// On `Ok(guest)`, `guest` vacuously satisfies the [`Guest`] type invariants because this
    /// function unconditionally returns `Err(Status::NOT_SUPPORTED)`.
    pub fn create() -> Result<Pin<UniquePtr<Self>>, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Returns the root `VmAddressRegion` of the guest physical address space.
    pub fn root_vmar(&self) -> RefPtr<VmAddressRegion> {
        match *self {}
    }

    /// Sets a trap on the guest within the specified address range.
    pub fn set_trap(
        &self,
        _kind: u32,
        _addr: zx_vaddr_t,
        _len: usize,
        _port: Option<RefPtr<PortDispatcher>>,
        _key: u64,
    ) -> Result<(), Status> {
        match *self {}
    }
}

/// Unit tests for the RISC-V hypervisor stub.
#[cfg(ktest)]
#[unittest::suite(name = "riscv64_hypervisor")]
mod tests {
    use super::Guest;
    use unittest::expect_err;
    use zx_status::Status;

    /// Verifies that creating a hypervisor guest is unsupported on RISC-V.
    #[test]
    fn guest_create_not_supported() {
        expect_err!(Guest::create(), Status::NOT_SUPPORTED);
    }
}
