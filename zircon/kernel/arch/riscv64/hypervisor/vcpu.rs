// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Nulled-out RISC-V hypervisor `Vcpu` stub.

use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{Recyclable, UniquePtr};
use zx_status::Status;
use zx_types::{zx_info_vcpu_t, zx_port_packet_t, zx_vaddr_t, zx_vcpu_io_t, zx_vcpu_state_t};

use super::guest::Guest;

/// Represents a virtual CPU within a guest.
///
/// Uninhabited on RISC-V because hypervisor support is not implemented.
#[derive(Debug)]
pub enum Vcpu {}

// SAFETY: `Vcpu` is uninhabited, so no valid, fully-initialized `Vcpu` can ever exist.
// `allocate` retains the default `Err(AllocError)` implementation, and `recycle` is unreachable
// for any caller satisfying its `# Safety` precondition that `ptr` points to a valid,
// fully-initialized `Vcpu`.
unsafe impl Recyclable for Vcpu {
    /// # Safety
    ///
    /// Per [`Recyclable::recycle`], the caller must ensure `ptr` points to a valid,
    /// fully-initialized `Vcpu` with no other references and is not used after this call. Because
    /// `Vcpu` is uninhabited on RISC-V, no valid instance can exist and this method is unreachable.
    unsafe fn recycle(_ptr: NonNull<Self>) {
        unreachable!("Vcpu is uninhabited on riscv64");
    }
}

impl Vcpu {
    /// Creates a new `Vcpu` within `guest`, which begins execution at `entry`.
    ///
    /// Always returns `Err(Status::NOT_SUPPORTED)` on RISC-V.
    ///
    /// # Safety
    ///
    /// Marked `unsafe` to match the cross-architecture `Vcpu::create` signature implemented on
    /// `arm64` and `x86` (see those architectures' `Vcpu::create` `# Safety` sections for the
    /// cross-architecture caller contract). This RISC-V stub imposes no additional preconditions
    /// and unconditionally returns `Err(Status::NOT_SUPPORTED)`.
    pub unsafe fn create(
        _guest: &Guest,
        _entry: zx_vaddr_t,
    ) -> Result<Pin<UniquePtr<Self>>, Status> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Enters the guest, returning once the guest traps, faults, or is kicked.
    pub fn enter(&self, _packet: &mut zx_port_packet_t) -> Result<(), Status> {
        match *self {}
    }

    /// Kicks the VCPU out of the guest, causing a pending or future `enter` to return.
    pub fn kick(&self) {
        match *self {}
    }

    /// Raises an interrupt on the VCPU.
    pub fn interrupt(&self, _vector: u32) -> Result<(), Status> {
        match *self {}
    }

    /// Reads the VCPU's register state.
    pub fn read_state(&self) -> Result<zx_vcpu_state_t, Status> {
        match *self {}
    }

    /// Writes the VCPU's register state.
    pub fn write_state(&self, _vcpu_state: &zx_vcpu_state_t) -> Result<(), Status> {
        match *self {}
    }

    /// Writes the VCPU's pending I/O state.
    pub fn write_io_state(&self, _io_state: &zx_vcpu_io_t) -> Result<(), Status> {
        match *self {}
    }

    /// Returns information about the VCPU.
    pub fn get_info(&self) -> zx_info_vcpu_t {
        match *self {}
    }
}
