// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM GICv2 virtual interface control (`GICH`) hardware operations for the hypervisor.

use lazy_init::LazyInit;
use regio::{MmioBank, MmioPtr, Offset, Ro, RwSafe};
use zr::static_assert;
use zx_status::Status;

use super::IchState;
use crate::arm_gicv2::{GICH_REG_SIZE, gich_address, gicv_address};
use crate::gic_common::{ArmGicHwInterfaceOps, InterruptState, arm_gic_hw_interface_register};
use crate::kernel::bits::bits_shift;
use crate::kernel::types::{PAddr, VAddr};
use crate::vm::vm::vaddr_to_paddr;

const NUM_LRS: usize = 64;
static_assert!(NUM_LRS == hypervisor_bindings::IS_MAX_LRS as usize);

/// Bit offset of the pending state bit in `GICH_LR<n>`.
const GICH_LR_PENDING_BIT: usize = 28;
/// Bit offset of the active state bit in `GICH_LR<n>`.
const GICH_LR_ACTIVE_BIT: usize = 29;
/// Virtual Group 0 enable bit in `GICH_VMCR`.
const GICH_VMCR_VENG0: u32 = 1 << 0;
/// Default virtual priority mask field in `GICH_VMCR`.
const GICH_VMCR_VPMR: u32 = 0x1f << 27;

/// Minimum byte span of the `GICH` register block (`GICH_HCR` through `GICH_LR63`).
const GICH_SIZE: usize = 0x200;
static_assert!(GICH_SIZE <= GICH_REG_SIZE);

// GICH register offsets (ARM Generic Interrupt Controller Architecture Specification v2, 5.3).
const GICH_HCR: Offset<u32, RwSafe> = Offset::new(0x00);
const GICH_VTR: Offset<u32, Ro> = Offset::new(0x04);
const GICH_VMCR: Offset<u32, RwSafe> = Offset::new(0x08);
const GICH_MISR: Offset<u32, Ro> = Offset::new(0x10);
const GICH_ELRSR0: Offset<u32, Ro> = Offset::new(0x30);
const GICH_ELRSR1: Offset<u32, Ro> = Offset::new(0x34);
const GICH_APR: Offset<u32, RwSafe> = Offset::new(0xf0);

/// Returns the MMIO register offset of list register `GICH_LR<n>`.
#[inline]
const fn gich_lr(n: usize) -> Offset<u32, RwSafe> {
    Offset::new(0x100 + n * 4)
}

/// Masks `id` into the `GICH_LR<n>` VirtualID field (`bits[9:0]`).
#[inline]
const fn gich_lr_virtual_id(id: u64) -> u64 {
    id & 0x3ff
}

/// Encodes `prio` into the `GICH_LR<n>` Priority field (`bits[27:23]`).
#[inline]
const fn gich_lr_priority(prio: u8) -> u64 {
    ((prio as u64) & 0x1f) << 23
}

/// Extracts the number of preemption bits from `GICH_VTR` (`bits[28:26] + 1`).
#[inline]
const fn gich_vtr_pres(vtr: u32) -> u8 {
    (((vtr & (0x7 << 26)) >> 26) + 1) as u8
}

/// Extracts the number of implemented list registers from `GICH_VTR` (`bits[5:0] + 1`).
#[inline]
const fn gich_vtr_lrs(vtr: u32) -> u8 {
    ((vtr & 0x3f) + 1) as u8
}

// Check that InterruptState corresponds exactly to the LR state bits.
static_assert!(
    bits_shift(0, GICH_LR_ACTIVE_BIT, GICH_LR_PENDING_BIT) == InterruptState::Inactive as u64
);
static_assert!(
    bits_shift(1 << GICH_LR_PENDING_BIT, GICH_LR_ACTIVE_BIT, GICH_LR_PENDING_BIT)
        == InterruptState::Pending as u64
);
static_assert!(
    bits_shift(1 << GICH_LR_ACTIVE_BIT, GICH_LR_ACTIVE_BIT, GICH_LR_PENDING_BIT)
        == InterruptState::Active as u64
);
static_assert!(
    bits_shift(
        (1 << GICH_LR_PENDING_BIT) | (1 << GICH_LR_ACTIVE_BIT),
        GICH_LR_ACTIVE_BIT,
        GICH_LR_PENDING_BIT,
    ) == InterruptState::PendingAndActive as u64
);

// Safety invariant: If initialized, initialized once in `gicv2_hw_interface_register` from
// `gich_address()`, whose `# Safety-usable invariant` guarantees a permanently mapped,
// uncached-device, 4-byte aligned, per-CPU hardware-banked GICH MMIO aperture of `GICH_REG_SIZE`
// bytes (>= `GICH_SIZE`) where 32-bit volatile accesses never trap and arbitrary `u32` writes
// cannot cause memory-safety undefined behavior (`SafeWrite`).
static GICH: LazyInit<MmioPtr<u32, RwSafe>> = LazyInit::uninit();

/// Returns a bank covering the first [`GICH_SIZE`] bytes of the GICH aperture at `base`.
///
/// # Safety
///
/// `base` must be the 4-byte aligned base pointer of at least [`GICH_SIZE`] bytes of a live mapped
/// `GICH` register aperture (or RAM test backing allocation) that remains so for the lifetime of
/// the returned bank and of any register obtained from it.
unsafe fn gich_bank(base: MmioPtr<u32, RwSafe>) -> MmioBank<u32> {
    // SAFETY: The caller's guarantee.
    unsafe { MmioBank::new(base.as_ptr().expose_provenance(), GICH_SIZE) }
}

/// Reads `GICH_VTR` on the calling CPU.
fn read_gich_vtr() -> u32 {
    let base = *GICH.get();
    // SAFETY: `GICH.get()` ensures `GICH` was initialized, so by `GICH`'s safety invariant
    // (`GICH_REG_SIZE >= GICH_SIZE`), `base` covers a permanently mapped, 4-byte aligned GICH
    // MMIO aperture.
    let gich = unsafe { gich_bank(base) };
    // SAFETY: By `GICH`'s safety invariant, accesses within the aperture never trap. `GICH_VTR`
    // is read-only and banked per CPU in GICv2 hardware, so concurrent reads without disabling
    // interrupts/preemption are data-race-free.
    unsafe { gich.at(GICH_VTR) }.read()
}

/// Reads the GICH register state from `base` into `state` and zeroes `GICH_HCR`.
///
/// # Panics
///
/// Panics if `state.num_aprs != 1` or `usize::from(state.num_lrs) > NUM_LRS`.
///
/// # Safety
///
/// The caller must ensure:
///
/// - `base` is the 4-byte aligned base pointer of at least [`GICH_SIZE`] bytes of a live mapped
///   `GICH` register aperture (or RAM test backing allocation) with exclusive access on the calling
///   CPU for the duration of the call, where 32-bit volatile accesses never trap and arbitrary
///   `u32` writes cannot cause memory-safety undefined behavior (`SafeWrite`).
/// - When `base` is backed by RAM rather than MMIO registers, the fields read by this function
///   (`GICH_VMCR`, `GICH_MISR`, `GICH_ELRSR0`, `GICH_ELRSR1`, `GICH_APR`, and
///   `GICH_LR[..usize::from(state.num_lrs)]`) must be initialized prior to calling.
///
/// As a safety postcondition, this function does not retain any copy of `base` after returning.
unsafe fn read_gich_state_from(base: MmioPtr<u32, RwSafe>, state: &mut IchState) {
    assert!(state.num_aprs == 1);
    assert!(usize::from(state.num_lrs) <= NUM_LRS);
    let num_lrs = usize::from(state.num_lrs);
    // SAFETY: Caller guarantees `base` backs at least `GICH_SIZE` bytes of live, 4-byte aligned,
    // non-trapping, `SafeWrite`-sound GICH MMIO or exclusive RAM.
    let gich = unsafe { gich_bank(base) };
    // SAFETY: As above: accesses never trap and any `u32` write is sound.
    unsafe { gich.at(GICH_HCR) }.write(0);
    // SAFETY: As above, and `GICH_VMCR` is initialized when RAM-backed.
    state.vmcr.0 = unsafe { gich.at(GICH_VMCR) }.read();
    // SAFETY: As above, and `GICH_MISR` is initialized when RAM-backed.
    state.misr.0 = unsafe { gich.at(GICH_MISR) }.read();
    // SAFETY: As above, and `GICH_ELRSR0` is initialized when RAM-backed.
    let elrsr0 = unsafe { gich.at(GICH_ELRSR0) }.read();
    // SAFETY: As above, and `GICH_ELRSR1` is initialized when RAM-backed.
    let elrsr1 = unsafe { gich.at(GICH_ELRSR1) }.read();
    state.elrsr = u64::from(elrsr0) | (u64::from(elrsr1) << 32);
    // SAFETY: As above, and `GICH_APR` is initialized when RAM-backed.
    state.apr[0][0] = u64::from(unsafe { gich.at(GICH_APR) }.read());
    for (i, lr) in state.lr.iter_mut().take(num_lrs).enumerate() {
        // SAFETY: As above, `gich_lr(i)` lies within `GICH_SIZE` for `i < NUM_LRS`, and this
        // register slot is initialized when RAM-backed.
        *lr = u64::from(unsafe { gich.at(gich_lr(i)) }.read());
    }
}

/// Writes `state` and `hcr` into the GICH register aperture at `base`.
///
/// # Panics
///
/// Panics if `state.num_aprs != 1` or `usize::from(state.num_lrs) > NUM_LRS`.
///
/// # Safety
///
/// The caller must ensure `base` is the 4-byte aligned base pointer of at least [`GICH_SIZE`] bytes
/// of a live mapped `GICH` register aperture (or RAM test backing allocation) with exclusive access
/// on the calling CPU for the duration of the call, where 32-bit volatile accesses never trap and
/// arbitrary `u32` writes cannot cause memory-safety undefined behavior (`SafeWrite`).
///
/// As a safety postcondition, this function does not retain any copy of `base` after returning.
unsafe fn write_gich_state_to(base: MmioPtr<u32, RwSafe>, state: &IchState, hcr: u32) {
    assert!(state.num_aprs == 1);
    assert!(usize::from(state.num_lrs) <= NUM_LRS);
    let num_lrs = usize::from(state.num_lrs);
    // SAFETY: Caller guarantees `base` backs at least `GICH_SIZE` bytes of live, 4-byte aligned,
    // non-trapping, `SafeWrite`-sound GICH MMIO or exclusive RAM.
    let gich = unsafe { gich_bank(base) };
    // SAFETY: As above: accesses never trap and any `u32` write is sound.
    unsafe { gich.at(GICH_HCR) }.write(hcr);
    // SAFETY: As above.
    unsafe { gich.at(GICH_VMCR) }.write(state.vmcr.0);
    // SAFETY: As above.
    unsafe { gich.at(GICH_APR) }.write(state.apr[0][0] as u32);
    for (i, &lr) in state.lr.iter().take(num_lrs).enumerate() {
        // SAFETY: As above, and `gich_lr(i)` lies within `GICH_SIZE` for `i < NUM_LRS`.
        unsafe { gich.at(gich_lr(i)) }.write(lr as u32);
    }
}

struct Gicv2HwInterface;

impl ArmGicHwInterfaceOps for Gicv2HwInterface {
    fn get_gicv(&self) -> Result<PAddr, Status> {
        // Check for presence of GICv2 virtualization extensions.
        let gicv_addr = gicv_address().ok_or(Status::NOT_SUPPORTED)?;
        if gich_address().is_none() {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(vaddr_to_paddr(VAddr(gicv_addr.addr().get())))
    }

    unsafe fn read_gich_state(&self, state: &mut IchState) {
        let base = *GICH.get();
        // SAFETY: `GICH.get()` ensures `GICH` was initialized, so by `GICH`'s safety invariant
        // (`GICH_REG_SIZE >= GICH_SIZE` verified by `static_assert!`), `base` covers `GICH_SIZE`
        // bytes of a 4-byte aligned, permanently mapped, non-trapping, `SafeWrite`-sound, per-CPU
        // hardware-banked GICH MMIO aperture, and the caller guarantees interrupts and preemption
        // are disabled on the calling CPU so access is exclusive.
        unsafe { read_gich_state_from(base, state) };
    }

    unsafe fn write_gich_state(&self, state: &IchState, hcr: u32) {
        let base = *GICH.get();
        // SAFETY: `GICH.get()` ensures `GICH` was initialized, so by `GICH`'s safety invariant
        // (`GICH_REG_SIZE >= GICH_SIZE` verified by `static_assert!`), `base` covers `GICH_SIZE`
        // bytes of a 4-byte aligned, permanently mapped, non-trapping, `SafeWrite`-sound, per-CPU
        // hardware-banked GICH MMIO aperture, and the caller guarantees interrupts and preemption
        // are disabled on the calling CPU so access is exclusive.
        unsafe { write_gich_state_to(base, state, hcr) };
    }

    fn default_gich_vmcr(&self) -> u32 {
        GICH_VMCR_VPMR | GICH_VMCR_VENG0
    }

    fn get_lr_from_vector(&self, prio: u8, state: InterruptState, vector: u32) -> u64 {
        ((state as u64) << GICH_LR_PENDING_BIT)
            | gich_lr_priority(prio)
            | gich_lr_virtual_id(vector as u64)
    }

    fn get_vector_from_lr(&self, lr: u64) -> (u32, InterruptState) {
        let state = InterruptState::from_bits(bits_shift(
            lr,
            GICH_LR_ACTIVE_BIT,
            GICH_LR_PENDING_BIT,
        ) as u8);
        let vector = (lr & gich_lr_virtual_id(u64::MAX)) as u32;
        (vector, state)
    }

    unsafe fn get_num_pres(&self) -> u8 {
        gich_vtr_pres(read_gich_vtr())
    }

    unsafe fn get_num_lrs(&self) -> u8 {
        gich_vtr_lrs(read_gich_vtr())
    }
}

static GICV2_HW_INTERFACE: Gicv2HwInterface = Gicv2HwInterface;

/// Registers the GICv2 hypervisor hardware interface operations with the common GIC layer.
///
/// # Panics
///
/// Panics if `GICH` or `GIC_OPS` has already been initialized.
///
/// # Safety
///
/// The caller must ensure:
///
/// - This is called at most once across all GIC drivers (no prior or concurrent GICv2 or GICv3
///   registration via [`arm_gic_hw_interface_register`]) during single-threaded post-VM boot
///   initialization, after `arm_gicv2_init_early` and permanent GICv2 MMIO mapping setup
///   (`GIC_BASE`, `GIC_MMIO_SIZE`, `GICH_OFFSET`, `GICV_OFFSET`).
/// - Secondary CPUs have not yet been brought up, and no `gic_*` hardware interface calls run
///   before or concurrently with this call.
pub unsafe fn gicv2_hw_interface_register() {
    // Populate GICH if virtualization extensions are present.
    if let Some(gich) = gich_address() {
        // SAFETY: Caller guarantees this is called at most once during single-threaded post-VM boot
        // execution before secondary CPUs and before any readers access `GICH`, leaving `GICH`
        // uninitialized until now and avoiding concurrent access; `BasicCheck` enforces
        // at-most-once initialization.
        unsafe {
            GICH.init(gich);
        }
    }
    // SAFETY: Caller guarantees this is called at most once across all GIC drivers (neither GICv2
    // nor GICv3 has previously registered) during single-threaded post-VM boot before secondary
    // CPUs are brought up and before any `gic_*` hardware interface calls run. `get_gicv` returns
    // only the physical address of `gicv_address()`, which by its safety-usable invariant is in the
    // driver's uncached device mapping of the GICV registers. The physmap covers only RAM, so the
    // kernel maps them no other way.
    unsafe {
        arm_gic_hw_interface_register(&GICV2_HW_INTERFACE);
    }
}

/// Unit tests for the GICv2 hypervisor hardware interface helpers.
#[cfg(ktest)]
#[unittest::suite(name = "arm64_hypervisor_gicv2")]
mod tests {
    use core::mem::size_of_val;
    use kalloc::Box;
    use kalloc::prelude::*;
    use regio::{MmioPtr, RwSafe};
    use unittest::{expect_eq, unwrap_ok};

    /// Verifies `Gicv2HwInterface::default_gich_vmcr` sets `VPMR` and `VENG0`.
    #[test]
    fn default_gich_vmcr() {
        expect_eq!(0xf800_0001u32, GICV2_HW_INTERFACE.default_gich_vmcr());
    }

    /// Verifies list-register encoding and decoding across states, priorities, and vectors.
    #[test]
    fn lr_encode_decode() {
        const GICH_LR_GROUP1_AND_HW: u64 = (1 << 30) | (1 << 31);
        const GICH_LR_PHYS_ID_TEST: u64 = 0x2aa << 10;
        const STATES: [InterruptState; 4] = [
            InterruptState::Inactive,
            InterruptState::Pending,
            InterruptState::Active,
            InterruptState::PendingAndActive,
        ];
        const PRIOS: [u8; 4] = [0x00, 0x10, 0x1f, 0xff];
        const VECTORS: [u32; 5] = [0, 25, 27, 32, 0x3ff];

        for state in STATES {
            for prio in PRIOS {
                for vector in VECTORS {
                    let lr = GICV2_HW_INTERFACE.get_lr_from_vector(prio, state, vector);
                    expect_eq!(0u64, lr & (GICH_LR_GROUP1_AND_HW | GICH_LR_PHYS_ID_TEST));
                    expect_eq!(((prio as u64) & 0x1f) << 23, lr & (0x1f << 23));
                    let (decoded_vec, decoded_state) = GICV2_HW_INTERFACE.get_vector_from_lr(lr);
                    expect_eq!(vector, decoded_vec);
                    expect_eq!(state, decoded_state);

                    // Upper flags and physical ID bits must not perturb vector/state extraction.
                    let decorated = lr | GICH_LR_GROUP1_AND_HW | GICH_LR_PHYS_ID_TEST;
                    let (decoded_vec2, decoded_state2) =
                        GICV2_HW_INTERFACE.get_vector_from_lr(decorated);
                    expect_eq!(vector, decoded_vec2);
                    expect_eq!(state, decoded_state2);
                }
            }
        }

        // Vector bits above 10 bits are masked out by `gich_lr_virtual_id`.
        let lr = GICV2_HW_INTERFACE.get_lr_from_vector(0, InterruptState::Pending, 0xffff_fc2a);
        let (vec, state) = GICV2_HW_INTERFACE.get_vector_from_lr(lr);
        expect_eq!(0x2au32, vec);
        expect_eq!(InterruptState::Pending, state);
    }

    /// Verifies `GICH_VTR` preemption-bit and list-register count extraction.
    #[test]
    fn vtr_extraction() {
        expect_eq!(1u8, gich_vtr_pres(0));
        expect_eq!(5u8, gich_vtr_pres(4 << 26));
        expect_eq!(1u8, gich_vtr_pres(!(0x7 << 26)));
        expect_eq!(8u8, gich_vtr_pres(0xffff_ffff));

        expect_eq!(1u8, gich_vtr_lrs(0));
        expect_eq!(4u8, gich_vtr_lrs(3));
        expect_eq!(64u8, gich_vtr_lrs(63));
        // Bit 6 (`0x40`) is outside the 6-bit `GICH_VTR.ListRegs` field.
        expect_eq!(1u8, gich_vtr_lrs(0x40));
        expect_eq!(64u8, gich_vtr_lrs(0xffff_ffff));
    }

    /// Verifies `read_gich_state_from` and `write_gich_state_to` against a RAM-backed `MmioPtr`.
    #[test]
    fn gich_state_read_write_invariants() {
        const WORDS: usize = GICH_SIZE / size_of::<u32>();
        const LR_WORD_BASE: usize = 0x100 / size_of::<u32>();

        let mut buf = unwrap_ok!(Box::<[u32]>::try_new_zeroed_init_slice(WORDS));
        let uninit_state = unwrap_ok!(Box::<IchState>::try_new_zeroed());
        // SAFETY: `IchState: Zeroable`, so all-zeroes is valid.
        let mut state = unsafe { uninit_state.assume_init() };
        let uninit_out_state = unwrap_ok!(Box::<IchState>::try_new_zeroed());
        // SAFETY: `IchState: Zeroable`, so all-zeroes is valid for `IchState`.
        let mut out_state = unsafe { uninit_out_state.assume_init() };

        state.num_aprs = 1;
        state.vmcr.0 = 0xf800_0001;
        state.apr[0][0] = 0xdead_beef_1234_5678;
        for (i, lr) in state.lr.iter_mut().enumerate() {
            *lr = 0xaaaa_0000_1000_0000 | (i as u64);
        }

        expect_eq!(GICH_SIZE, size_of_val(&*buf));
        for num_lrs in [0u8, 4, NUM_LRS as u8] {
            let lr_count = usize::from(num_lrs);
            buf.fill(0);
            buf[LR_WORD_BASE..].fill(0x9999_9999);
            state.num_lrs = num_lrs;

            {
                // SAFETY: `buf` is a uniquely owned, zero-initialized, 4-byte aligned heap slice
                // of `GICH_SIZE` bytes that remains live across this call; volatile RAM accesses
                // never trap, arbitrary `u32` writes to `[u32]` are sound (`SafeWrite`), and
                // `write_gich_state_to` guarantees by postcondition not to retain any copy of
                // `ptr` after returning.
                let ptr = unsafe { MmioPtr::<u32, RwSafe>::new(buf.as_mut_ptr()) };
                // SAFETY: `ptr` exclusively covers `GICH_SIZE` bytes of `buf` for the duration of
                // the call, and satisfies the alignment, non-trapping, and `SafeWrite`
                // preconditions.
                unsafe { write_gich_state_to(ptr, &state, 0x3) };
            }

            expect_eq!(0x3u32, buf[GICH_HCR.value / 4]);
            expect_eq!(0xf800_0001u32, buf[GICH_VMCR.value / 4]);
            // `apr` and `lr` truncate 64-bit `IchState` values to 32-bit `GICH` registers, and
            // LRs at or above `num_lrs` remain untouched.
            expect_eq!(0x1234_5678u32, buf[GICH_APR.value / 4]);
            for (i, &lr) in buf[LR_WORD_BASE..LR_WORD_BASE + lr_count].iter().enumerate() {
                expect_eq!(0x1000_0000 | (i as u32), lr);
            }
            for &lr in &buf[LR_WORD_BASE + lr_count..] {
                expect_eq!(0x9999_9999u32, lr);
            }

            // Populate `GICH` registers and verify `read_gich_state_from` zeroes `GICH_HCR`,
            // combines `GICH_ELRSR0` and `GICH_ELRSR1`, and only updates `lr[0..num_lrs]`.
            buf[GICH_VMCR.value / 4] = 0xa5a5_5a5a;
            buf[GICH_MISR.value / 4] = 0x2;
            buf[GICH_ELRSR0.value / 4] = 0x89ab_cdef;
            buf[GICH_ELRSR1.value / 4] = 0x0123_4567;
            buf[GICH_APR.value / 4] = 0xfeed_face;
            for (i, lr) in buf[LR_WORD_BASE..].iter_mut().enumerate() {
                *lr = 0x2000_0000 | (i as u32);
            }

            out_state.num_aprs = 1;
            out_state.num_lrs = num_lrs;
            out_state.lr.fill(0x7777_7777_7777_7777);

            {
                // SAFETY: `buf` is a uniquely owned, fully initialized, 4-byte aligned heap slice
                // of `GICH_SIZE` bytes that remains live across this call; volatile RAM accesses
                // never trap, arbitrary `u32` writes to `[u32]` are sound (`SafeWrite`), and
                // `read_gich_state_from` guarantees by postcondition not to retain any copy of
                // `ptr` after returning.
                let ptr = unsafe { MmioPtr::<u32, RwSafe>::new(buf.as_mut_ptr()) };
                // SAFETY: `ptr` exclusively covers initialized `GICH_SIZE`-byte `buf` for the
                // duration of the call, and satisfies alignment, non-trapping, and `SafeWrite`
                // preconditions.
                unsafe { read_gich_state_from(ptr, &mut out_state) };
            }

            expect_eq!(0u32, buf[GICH_HCR.value / 4]);
            expect_eq!(0xa5a5_5a5au32, out_state.vmcr.0);
            expect_eq!(0x2u32, out_state.misr.0);
            expect_eq!(0x0123_4567_89ab_cdefu64, out_state.elrsr);
            expect_eq!(0xfeed_faceu64, out_state.apr[0][0]);
            for (i, &lr) in out_state.lr[..lr_count].iter().enumerate() {
                expect_eq!(0x2000_0000 | (i as u64), lr);
            }
            for &lr in &out_state.lr[lr_count..] {
                expect_eq!(0x7777_7777_7777_7777u64, lr);
            }
        }
    }
}
