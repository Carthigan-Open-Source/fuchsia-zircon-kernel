// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Backend-agnostic guest port packet serialization and I/O and memory trap handling.

use core::mem::{offset_of, size_of};
use debug::dprintf;
use zx_status::Status;
use zx_types::{
    PadByte, ZX_GUEST_TRAP_BELL, ZX_GUEST_TRAP_IO, ZX_GUEST_TRAP_MEM, zx_gpaddr_t,
    zx_packet_guest_bell_t, zx_packet_guest_io_t, zx_packet_guest_mem_t,
    zx_packet_guest_vcpu_interrupt_t, zx_packet_guest_vcpu_startup_t, zx_packet_guest_vcpu_t,
    zx_packet_guest_vcpu_type_t, zx_packet_guest_vcpu_union_t, zx_packet_type_t, zx_port_packet_t,
    zx_vaddr_t,
};

use crate::hypervisor::aspace::GuestPhysicalAspace;
use crate::hypervisor::state_invalidator::Invalidate;
use crate::hypervisor::trap_map::{Trap, TrapMap};

/// NOTE: x86 instructions are guaranteed to be 15 bytes or fewer.
pub(in super::super) const MAX_INSTRUCTION_SIZE: u8 = 15;

/// Guest port packet payload whose leading `INIT_BYTES` bytes contain no uninitialized padding
/// for safely constructed values.
///
/// # Safety
///
/// For every safely constructed value of `Self` (such as via field initialization, `Default`, or
/// writing a union variant), all bytes in `0..Self::INIT_BYTES` must be initialized (with no
/// unnamed padding in that prefix), and `Self::INIT_BYTES <= size_of::<Self>()`.
pub(super) unsafe trait PacketPayload: Copy {
    const INIT_BYTES: usize = size_of::<Self>();
}

// SAFETY: `zx_packet_guest_bell_t` has a single `zx_gpaddr_t` field with no padding.
unsafe impl PacketPayload for zx_packet_guest_bell_t {}
zr::static_assert!(size_of::<zx_packet_guest_bell_t>() == size_of::<zx_gpaddr_t>());

// SAFETY: `zx_packet_guest_io_t` fields (`u16`, `u8`, `bool`, `[u8; 4]`) pack with no padding.
unsafe impl PacketPayload for zx_packet_guest_io_t {}
zr::static_assert!(
    size_of::<zx_packet_guest_io_t>()
        == size_of::<u16>() + size_of::<u8>() + size_of::<bool>() + size_of::<[u8; 4]>()
);

// SAFETY: `zx_packet_guest_vcpu_t` is `#[repr(C)]` with `r#type: zx_packet_guest_vcpu_type_t`
// (`#[repr(u32)]`, bytes `0..4`), private `padding1: [PadByte; 4]` (bytes `4..8`), and `union`
// at offset 8 (bytes `8..32`, 24 bytes). Rust union validity rules allow uninitialized bytes in
// general (which is why `zx_packet_guest_vcpu_union_t` omits `zerocopy::IntoBytes`), but every
// safely constructed value of `zx_packet_guest_vcpu_t` must originate from `Default` (which
// zero-initializes `padding1` and `union`) and can only overwrite `union` with one of its two
// 24-byte variants (`interrupt`: `u64` + `u8` + `[PadByte; 15]`; `startup`: `u64` + `zx_gpaddr_t`
// + `u64`), both of which have zero unnamed padding (`PadByte` is `#[repr(transparent)]` over
// `u8`). Thus every safely constructed `zx_packet_guest_vcpu_t` has all 32 bytes initialized.
unsafe impl PacketPayload for zx_packet_guest_vcpu_t {}
zr::static_assert!(size_of::<zx_packet_guest_vcpu_type_t>() == size_of::<u32>());
zr::static_assert!(
    offset_of!(zx_packet_guest_vcpu_t, union)
        == size_of::<zx_packet_guest_vcpu_type_t>() + size_of::<[PadByte; 4]>()
);
zr::static_assert!(
    size_of::<zx_packet_guest_vcpu_interrupt_t>()
        == size_of::<u64>() + size_of::<u8>() + size_of::<[PadByte; 15]>()
);
zr::static_assert!(
    size_of::<zx_packet_guest_vcpu_startup_t>()
        == size_of::<u64>() + size_of::<zx_gpaddr_t>() + size_of::<u64>()
);
zr::static_assert!(
    size_of::<zx_packet_guest_vcpu_union_t>() == size_of::<zx_packet_guest_vcpu_interrupt_t>()
);
zr::static_assert!(
    size_of::<zx_packet_guest_vcpu_union_t>() == size_of::<zx_packet_guest_vcpu_startup_t>()
);
zr::static_assert!(
    size_of::<zx_packet_guest_vcpu_t>()
        == offset_of!(zx_packet_guest_vcpu_t, union) + size_of::<zx_packet_guest_vcpu_union_t>()
);
zr::static_assert!(size_of::<zx_packet_guest_vcpu_t>() == 32);

// SAFETY: `zx_packet_guest_mem_t` has 26 contiguous initialized field bytes (`addr`, `cr3`, `rip`,
// `instruction_size`, `default_operand_size`) followed by 6 bytes of trailing struct padding that
// `INIT_BYTES` excludes so `packet.union[26..32]` retains its zeroed bytes.
unsafe impl PacketPayload for zx_packet_guest_mem_t {
    const INIT_BYTES: usize = offset_of!(Self, default_operand_size) + size_of::<u8>();
}
zr::static_assert!(
    zx_packet_guest_mem_t::INIT_BYTES
        == size_of::<zx_gpaddr_t>()
            + size_of::<zx_gpaddr_t>()
            + size_of::<zx_vaddr_t>()
            + size_of::<u8>()
            + size_of::<u8>()
);

/// Writes the initialized payload bytes of `value` into the union of `packet`.
#[inline]
pub(super) fn set_packet<T: PacketPayload>(packet: &mut zx_port_packet_t, value: T) {
    const {
        assert!(T::INIT_BYTES <= size_of::<T>());
        assert!(T::INIT_BYTES <= size_of::<[u8; 32]>());
    }
    // SAFETY: `T: PacketPayload` and the compile-time assertions guarantee that the first
    // `T::INIT_BYTES` bytes of any safely constructed `value` are initialized and fit within
    // `packet.union`, and `value` (a local stack copy) does not overlap `*packet`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            (&raw const value).cast::<u8>(),
            packet.union.as_mut_ptr(),
            T::INIT_BYTES,
        );
    }
}

/// Decoded x86 port I/O instruction parameters.
pub(in super::super) struct IoInfo {
    pub(in super::super) access_size: u8,
    pub(in super::super) input: bool,
    pub(in super::super) string: bool,
    pub(in super::super) repeat: bool,
    pub(in super::super) port: u16,
}

#[cold]
#[inline(never)]
fn log_unsupported_io_instruction() {
    dprintf!(INFO, "hypervisor: Unsupported guest IO instruction\n");
}

#[cold]
#[inline(never)]
fn log_unhandled_io_port(input: bool, port: u16) {
    dprintf!(
        INFO,
        "hypervisor: Unhandled guest IO port {} {:#x}\n",
        if input { "read" } else { "write" },
        port
    );
}

/// Handles a guest port I/O VM exit.
///
/// Calls `advance_rip` only after verifying the I/O instruction is supported and matches an
/// installed `ZX_GUEST_TRAP_IO` trap, and before invalidating `state` to queue on an async port.
#[inline]
pub(in super::super) fn handle_io_trap<S: Invalidate>(
    io_info: &IoInfo,
    guest_rax: &mut u64,
    traps: &TrapMap,
    packet: &mut zx_port_packet_t,
    state: &mut S,
    advance_rip: impl FnOnce(&mut S),
) -> Result<(), Status> {
    if io_info.string || io_info.repeat {
        log_unsupported_io_instruction();
        return Err(Status::NOT_SUPPORTED);
    }

    let trap = match traps.find_trap(ZX_GUEST_TRAP_IO, zx_gpaddr_t::from(io_info.port)) {
        Ok(trap) => trap,
        Err(status) => {
            log_unhandled_io_port(io_info.input, io_info.port);
            return Err(status);
        }
    };
    advance_rip(state);

    *packet = zx_port_packet_t::default();
    packet.key = trap.key();
    packet.packet_type = zx_packet_type_t::ZX_PKT_TYPE_GUEST_IO;
    let mut io_packet = zx_packet_guest_io_t {
        port: io_info.port,
        access_size: io_info.access_size,
        input: io_info.input,
        data: [0; 4],
    };
    if io_info.input {
        // From Volume 1, Section 3.4.1.1: 32-bit operands generate a 32-bit
        // result, zero-extended to a 64-bit result in the destination general-
        // purpose register.
        if io_info.access_size == 4 {
            *guest_rax = 0;
        }
    } else {
        let mask = (1u64 << (u32::from(io_info.access_size.min(4)) * 8)) - 1;
        io_packet.data = ((*guest_rax & mask) as u32).to_ne_bytes();
    }
    set_packet(packet, io_packet);
    if !io_info.input && trap.has_port() {
        state.invalidate();
        return trap.queue(packet, None);
    }
    // If there was no port for the range, then return to user-space.
    Err(Status::NEXT)
}

/// Instruction and address-space context populated lazily for `ZX_GUEST_TRAP_MEM` traps.
pub(in super::super) struct MemTrapInfo {
    pub(in super::super) guest_cr3: zx_gpaddr_t,
    pub(in super::super) guest_rip: zx_vaddr_t,
    pub(in super::super) instruction_size: u32,
    pub(in super::super) default_operand_size: u8,
}

/// Dispatches an already-matched `ZX_GUEST_TRAP_BELL` or `ZX_GUEST_TRAP_MEM` trap.
///
/// The caller must advance guest RIP before calling this function. `mem_info` is evaluated lazily
/// only when `trap.kind() == ZX_GUEST_TRAP_MEM`, avoiding unnecessary VMCS/state reads on
/// `ZX_GUEST_TRAP_BELL` exits.
#[inline]
pub(in super::super) fn dispatch_mem_trap<S: Invalidate>(
    trap: &Trap,
    guest_paddr: zx_gpaddr_t,
    read: bool,
    packet: &mut zx_port_packet_t,
    state: &mut S,
    mem_info: impl FnOnce(&S) -> MemTrapInfo,
) -> Result<(), Status> {
    match trap.kind() {
        ZX_GUEST_TRAP_BELL => {
            if read {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }
            *packet = zx_port_packet_t::default();
            packet.key = trap.key();
            packet.packet_type = zx_packet_type_t::ZX_PKT_TYPE_GUEST_BELL;
            set_packet(packet, zx_packet_guest_bell_t { addr: guest_paddr });
            if !trap.has_port() {
                core::hint::cold_path();
                return Err(Status::BAD_STATE);
            }
            state.invalidate();
            trap.queue(packet, None)
        }
        ZX_GUEST_TRAP_MEM => {
            let info = mem_info(state);
            if info.instruction_size > u32::from(MAX_INSTRUCTION_SIZE) {
                core::hint::cold_path();
                return Err(Status::INTERNAL);
            }
            *packet = zx_port_packet_t::default();
            packet.key = trap.key();
            packet.packet_type = zx_packet_type_t::ZX_PKT_TYPE_GUEST_MEM;
            set_packet(
                packet,
                zx_packet_guest_mem_t {
                    addr: guest_paddr,
                    cr3: info.guest_cr3,
                    rip: info.guest_rip,
                    instruction_size: info.instruction_size as u8,
                    default_operand_size: info.default_operand_size,
                },
            );
            Err(Status::NEXT)
        }
        _ => {
            core::hint::cold_path();
            Err(Status::BAD_STATE)
        }
    }
}

/// Invalidates `state` and resolves a demand-paging fault on `gpa` at `guest_paddr`, invoking
/// `on_fault_error` if `gpa.page_fault` returns an error.
#[inline]
pub(in super::super) fn handle_gpa_page_fault<S: Invalidate>(
    guest_paddr: zx_gpaddr_t,
    gpa: &GuestPhysicalAspace,
    state: &mut S,
    on_fault_error: impl FnOnce(zx_gpaddr_t),
) -> Result<(), Status> {
    // We may have to block when handling the page fault.
    state.invalidate();

    // If there was no trap associated with this address and it is outside of
    // guest physical address space, return failure.
    if guest_paddr >= gpa.size() {
        core::hint::cold_path();
        return Err(Status::OUT_OF_RANGE);
    }

    let result = gpa.page_fault(guest_paddr);
    if result.is_err() {
        core::hint::cold_path();
        on_fault_error(guest_paddr);
    }
    result
}

/// Unit tests for guest port packet payload serialization.
#[cfg(ktest)]
#[unittest::suite(name = "x86_hypervisor_trap")]
mod tests {
    use super::set_packet;
    use unittest::{expect_eq, expect_true};
    use zx_types::{
        zx_packet_guest_bell_t, zx_packet_guest_io_t, zx_packet_guest_mem_t,
        zx_packet_guest_vcpu_interrupt_t, zx_packet_guest_vcpu_t, zx_packet_guest_vcpu_type_t,
        zx_packet_guest_vcpu_union_t, zx_port_packet_t,
    };

    /// Verifies writing typed guest packet payloads without clobbering trailing bytes.
    #[test]
    fn set_packet_payloads() {
        let mut packet = zx_port_packet_t::default();
        set_packet(&mut packet, zx_packet_guest_bell_t { addr: 0x1234_5678_9abc_def0 });
        expect_true!(packet.union[..8] == 0x1234_5678_9abc_def0_u64.to_ne_bytes());
        expect_true!(packet.union[8..] == [0; 24]);

        packet = zx_port_packet_t::default();
        set_packet(
            &mut packet,
            zx_packet_guest_io_t {
                port: 0x3f8,
                access_size: 2,
                input: false,
                data: [0xaa, 0xbb, 0, 0],
            },
        );
        expect_true!(packet.union[..2] == 0x3f8_u16.to_ne_bytes());
        expect_eq!(2, packet.union[2]);
        expect_eq!(0, packet.union[3]);
        expect_true!(packet.union[4..8] == [0xaa, 0xbb, 0, 0]);
        expect_true!(packet.union[8..] == [0; 24]);

        // Verify `zx_packet_guest_mem_t` only copies its 26 initialized bytes (`0..26`), leaving
        // trailing bytes (`26..32`) untouched (zeroed after `zx_port_packet_t::default()`).
        packet.union = [0xff; 32];
        set_packet(
            &mut packet,
            zx_packet_guest_mem_t {
                addr: 0x1000,
                cr3: 0x2000,
                rip: 0x3000,
                instruction_size: 6,
                default_operand_size: 4,
            },
        );
        expect_true!(packet.union[0..8] == 0x1000_usize.to_ne_bytes());
        expect_true!(packet.union[8..16] == 0x2000_usize.to_ne_bytes());
        expect_true!(packet.union[16..24] == 0x3000_usize.to_ne_bytes());
        expect_eq!(6, packet.union[24]);
        expect_eq!(4, packet.union[25]);
        expect_true!(packet.union[26..32] == [0xff; 6]);

        packet.union = [0xff; 32];
        let mut vcpu = zx_packet_guest_vcpu_t::default();
        let mut interrupt = zx_packet_guest_vcpu_interrupt_t::default();
        interrupt.mask = 0x55;
        interrupt.vector = 0x20;
        vcpu.r#type = zx_packet_guest_vcpu_type_t::ZX_PKT_GUEST_VCPU_INTERRUPT;
        vcpu.union = zx_packet_guest_vcpu_union_t { interrupt };
        set_packet(&mut packet, vcpu);
        expect_true!(packet.union[4..8] == [0; 4]);
        expect_true!(packet.union[8..16] == 0x55_u64.to_ne_bytes());
        expect_eq!(0x20, packet.union[16]);
        expect_true!(packet.union[17..32] == [0; 15]);
    }
}
