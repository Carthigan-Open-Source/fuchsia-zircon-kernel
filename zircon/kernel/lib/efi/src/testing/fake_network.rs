// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake `efi_managed_network_protocol` implementation for unit testing.

use core::cell::{Ref, RefCell};
use core::pin::Pin;

use efi::{
    EFI_INVALID_PARAMETER, EFI_SUCCESS, EFI_UNSUPPORTED, efi_managed_network_config_data,
    efi_managed_network_fragment_data, efi_managed_network_protocol,
    efi_managed_network_sync_completion_token, efi_managed_network_transmit_data,
    efi_simple_network_mode, efi_status,
};

use crate::{ProtocolObject, ProtocolWrapper, efiapi_fn};

#[derive(Debug)]
struct FakeManagedNetworkState {
    mnp_data: efi_managed_network_config_data,
    snp_mode_data: efi_simple_network_mode,
    most_recent_tx: Vec<u8>,
}

/// Fake implementation of `efi_managed_network_protocol` for unit testing.
///
/// If layout changes, we either need to modify our struct layout or change how we convert between
/// `efi_managed_network_protocol` and `FakeManagedNetworkProtocol`.
#[derive(Debug)]
#[repr(C)]
pub struct FakeManagedNetworkProtocol {
    wrapper: ProtocolWrapper<efi_managed_network_protocol, Self>,
    state: RefCell<FakeManagedNetworkState>,
}

// SAFETY: `FakeManagedNetworkProtocol` is non-packed `#[repr(C)]` with `wrapper` at offset 0, is
// `!Unpin` via `ProtocolWrapper`, and mutates only through `RefCell`.
unsafe impl ProtocolObject<efi_managed_network_protocol> for FakeManagedNetworkProtocol {
    const WRAPPER_OFFSET: usize = core::mem::offset_of!(Self, wrapper);
}

impl FakeManagedNetworkProtocol {
    /// Creates a new heap-pinned `FakeManagedNetworkProtocol` with `snp_mode_data` set to `data`.
    pub fn new(data: efi_simple_network_mode) -> Pin<Box<Self>> {
        Box::pin(Self {
            wrapper: ProtocolWrapper::new(efi_managed_network_protocol {
                GetModeData: Some(Self::c_get_mode),
                Configure: Some(Self::c_configure),
                McastIpToMac: None,
                Groups: None,
                Transmit: Some(Self::c_transmit),
                Receive: None,
                Cancel: None,
                Poll: None,
            }),
            state: RefCell::new(FakeManagedNetworkState {
                mnp_data: efi_managed_network_config_data::default(),
                snp_mode_data: data,
                most_recent_tx: Vec::new(),
            }),
        })
    }

    /// Returns a pointer to the underlying `efi_managed_network_protocol` table.
    ///
    /// # Safety-usable invariant
    ///
    /// The returned pointer is non-null, aligned, and points to the initialized protocol table
    /// with shared full-`Self` provenance (including interior mutability for internal state). It
    /// stays valid across accessor calls until `self` is dropped. Callers must not modify the
    /// protocol table or narrow provenance through a `&` / `&mut` reborrow of
    /// `efi_managed_network_protocol`.
    pub fn protocol(self: Pin<&Self>) -> *mut efi_managed_network_protocol {
        self.protocol_ptr()
    }

    /// Sets the `efi_simple_network_mode` returned by `GetModeData`.
    pub fn set_mode_data(&self, mode: efi_simple_network_mode) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().snp_mode_data = mode;
    }

    /// Sets the `efi_managed_network_config_data` returned by `GetModeData`.
    pub fn set_config_data(&self, data: efi_managed_network_config_data) {
        crate::resume_pending_trampoline_panic();
        self.state.borrow_mut().mnp_data = data;
    }

    /// Returns a guard over the most recently transmitted packet bytes.
    ///
    /// # Panics
    ///
    /// Drop the returned [`Ref`] before calling mutating accessors or invoking `Transmit` on the
    /// protocol pointer. Overlapping Rust accessor calls panic immediately via [`RefCell`]. Under
    /// `panic = "unwind"`, an overlapping borrow inside `Transmit` is caught at the non-unwinding
    /// `extern` trampoline boundary (returning `EFI_ABORTED`) and resumed on the next accessor
    /// call or when `self` is dropped. Under `panic = "abort"` (for example, Fuchsia target tests
    /// where each test runs in its own process), it aborts immediately.
    pub fn most_recent_tx(&self) -> Ref<'_, [u8]> {
        crate::resume_pending_trampoline_panic();
        Ref::map(self.state.borrow(), |state| state.most_recent_tx.as_slice())
    }

    /// Copies the current MNP configuration and SNP mode data into the output pointers.
    ///
    /// # Safety
    ///
    /// If `mnp_data` and `snp_data` are non-null, they must be properly aligned and valid for
    /// writes of their respective structs without aliasing `self`.
    unsafe fn get_mode(
        &self,
        mnp_data: *mut efi_managed_network_config_data,
        snp_data: *mut efi_simple_network_mode,
    ) -> efi_status {
        if mnp_data.is_null() || snp_data.is_null() {
            return EFI_UNSUPPORTED;
        }

        let state = self.state.borrow();
        // SAFETY: Caller guarantees non-null `mnp_data` and `snp_data` are aligned, valid for
        // writes, and do not alias `self`.
        unsafe {
            mnp_data.write(state.mnp_data);
            snp_data.write(state.snp_mode_data);
        }
        EFI_SUCCESS
    }

    /// No-op stub returning `EFI_SUCCESS`.
    fn configure(&self, _mnp_data: *mut efi_managed_network_config_data) -> efi_status {
        EFI_SUCCESS
    }

    /// Serializes the outgoing packet described by `token` into `most_recent_tx`.
    ///
    /// Per the UEFI MNP specification, a null `DestinationAddress` indicates that the media header
    /// is already present in `FragmentTable` (so `SourceAddress` and `ProtocolType` are ignored
    /// and fragments are copied verbatim). When `DestinationAddress` is non-null and
    /// `SourceAddress` is null, the 6-byte source MAC defaults to `snp_mode_data.CurrentAddress`.
    /// If validation fails (for example, a null `FragmentBuffer` with `FragmentLength > 0`), the
    /// previously captured `most_recent_tx` is preserved.
    ///
    /// # Safety
    ///
    /// - If `token` is non-null, it must be aligned and readable with `Packet.TxData` as the active
    ///   union variant.
    /// - If `Packet.TxData` is non-null, it must be properly aligned for
    ///   `efi_managed_network_transmit_data`, with initialized header fields preceding
    ///   `FragmentTable` and `FragmentCount` initialized `efi_managed_network_fragment_data`
    ///   entries starting at `offset_of!(efi_managed_network_transmit_data, FragmentTable)` within
    ///   a single allocation.
    /// - When `DestinationAddress` is non-null, it must point to at least 6 initialized bytes in a
    ///   single allocation, and a non-null `SourceAddress` must likewise point to at least 6
    ///   initialized bytes in a single allocation.
    /// - Each non-null `FragmentBuffer` with `FragmentLength > 0` must point to `FragmentLength`
    ///   (`<= isize::MAX`) initialized bytes in a single allocation.
    /// - None of `token`, `Packet.TxData` (including its `FragmentCount` fragment entries),
    ///   `DestinationAddress`, `SourceAddress`, or any `FragmentBuffer` may alias `self` or
    ///   `most_recent_tx`'s buffer or be concurrently mutated during the call.
    unsafe fn transmit(&self, token: *mut efi_managed_network_sync_completion_token) -> efi_status {
        if token.is_null() {
            return EFI_UNSUPPORTED;
        }
        // SAFETY: Caller guarantees non-null `token` is aligned, readable, and disjoint from
        // `self`. Check `Event` before reading `Packet.TxData` to preserve short-circuit order.
        let event = unsafe { (*token).Event };
        if event.is_null() {
            return EFI_UNSUPPORTED;
        }
        // SAFETY: Caller guarantees `Packet.TxData` is the active initialized union variant. Keep
        // `tx_data_ptr` raw so provenance spans all `FragmentCount` trailing entries.
        let tx_data_ptr: *const efi_managed_network_transmit_data =
            unsafe { (*token).Packet.TxData };
        if tx_data_ptr.is_null() {
            return EFI_UNSUPPORTED;
        }

        const MAC_ADDR_SIZE: usize = 6;

        // SAFETY: Caller guarantees non-null `tx_data_ptr` is aligned for
        // `efi_managed_network_transmit_data`, disjoint from `self`, and has initialized header
        // fields.
        let (dst_mac, fragment_count) =
            unsafe { ((*tx_data_ptr).DestinationAddress, (*tx_data_ptr).FragmentCount as usize) };

        let mut packet = Vec::new();
        if !dst_mac.is_null() {
            // SAFETY: Caller guarantees `SourceAddress` and `ProtocolType` are initialized when
            // `DestinationAddress` is non-null.
            let (src_mac, protocol_type) =
                unsafe { ((*tx_data_ptr).SourceAddress, (*tx_data_ptr).ProtocolType) };
            let dst_ptr = dst_mac.cast::<u8>();
            // SAFETY: Caller guarantees non-null `DestinationAddress` points to at least
            // `MAC_ADDR_SIZE` (6) initialized bytes in a single allocation.
            let dst_slice = unsafe { core::slice::from_raw_parts(dst_ptr, MAC_ADDR_SIZE) };
            packet.extend_from_slice(dst_slice);

            if src_mac.is_null() {
                packet.extend_from_slice(
                    &self.state.borrow().snp_mode_data.CurrentAddress.addr[..MAC_ADDR_SIZE],
                );
            } else {
                let src_ptr = src_mac.cast::<u8>();
                // SAFETY: Caller guarantees non-null `SourceAddress` points to at least
                // `MAC_ADDR_SIZE` (6) initialized bytes in a single allocation.
                let src_slice = unsafe { core::slice::from_raw_parts(src_ptr, MAC_ADDR_SIZE) };
                packet.extend_from_slice(src_slice);
            }

            packet.extend_from_slice(&protocol_type.to_be_bytes());
        }

        // Compute the trailing fragment table base directly from `tx_data_ptr` so provenance is
        // not narrowed to the 1-element C89 `FragmentTable[1]` array when `FragmentCount > 1`.
        const FRAGMENT_TABLE_OFFSET: usize =
            core::mem::offset_of!(efi_managed_network_transmit_data, FragmentTable);
        if fragment_count > 0 {
            // SAFETY: Caller guarantees `tx_data_ptr` is aligned for
            // `efi_managed_network_transmit_data` (preserving alignment at
            // `FRAGMENT_TABLE_OFFSET`) and points to a single allocation containing
            // `fragment_count` initialized `efi_managed_network_fragment_data` entries.
            let fragment_span = unsafe {
                let frag_base = tx_data_ptr
                    .cast::<u8>()
                    .add(FRAGMENT_TABLE_OFFSET)
                    .cast::<efi_managed_network_fragment_data>();
                core::slice::from_raw_parts(frag_base, fragment_count)
            };
            for f in fragment_span {
                if f.FragmentLength == 0 {
                    continue;
                }
                if f.FragmentBuffer.is_null() {
                    return EFI_INVALID_PARAMETER;
                }
                let frag_ptr = f.FragmentBuffer.cast::<u8>();
                // SAFETY: Caller guarantees non-null `FragmentBuffer` points to `FragmentLength`
                // (`<= isize::MAX`) initialized bytes in a single allocation.
                let frag_slice =
                    unsafe { core::slice::from_raw_parts(frag_ptr, f.FragmentLength as usize) };
                packet.extend_from_slice(frag_slice);
            }
        }

        self.state.borrow_mut().most_recent_tx = packet;
        EFI_SUCCESS
    }

    efiapi_fn! {
        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `FakeManagedNetworkProtocol` (including no concurrent cross-thread access, since
        /// `FakeManagedNetworkProtocol` is `!Sync`). `mnp_data` and `snp_data` must satisfy
        /// [`Self::get_mode`].
        unsafe fn c_get_mode(
            self_ptr: *mut efi_managed_network_protocol,
            mnp_data: *mut efi_managed_network_config_data,
            snp_data: *mut efi_simple_network_mode,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let fake = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees `mnp_data` and `snp_data` satisfy `get_mode`'s `# Safety`
            // preconditions.
            unsafe { fake.get_mode(mnp_data, snp_data) }
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `FakeManagedNetworkProtocol` (including no concurrent cross-thread access, since
        /// `FakeManagedNetworkProtocol` is `!Sync`).
        unsafe fn c_configure(
            self_ptr: *mut efi_managed_network_protocol,
            mnp_data: *mut efi_managed_network_config_data,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let fake = unsafe { Self::from_protocol(self_ptr) };
            fake.configure(mnp_data)
        }

        /// # Safety
        ///
        /// `self_ptr` must satisfy [`ProtocolObject::from_protocol`] for
        /// `FakeManagedNetworkProtocol` (including no concurrent cross-thread access, since
        /// `FakeManagedNetworkProtocol` is `!Sync`). `token` must satisfy [`Self::transmit`].
        unsafe fn c_transmit(
            self_ptr: *mut efi_managed_network_protocol,
            token: *mut efi_managed_network_sync_completion_token,
        ) -> efi_status {
            // SAFETY: Caller guarantees `self_ptr` satisfies `ProtocolObject::from_protocol`.
            let fake = unsafe { Self::from_protocol(self_ptr) };
            // SAFETY: Caller guarantees `token` satisfies `transmit`'s `# Safety` preconditions.
            unsafe { fake.transmit(token) }
        }
    }
}

#[cfg(test)]
mod tests {
    use efi::efi_mac_addr;

    use super::*;

    #[test]
    fn test_get_mode_and_transmit() {
        let mut mode = efi_simple_network_mode::default();
        mode.HwAddressSize = 6;

        let fake = FakeManagedNetworkProtocol::new(mode);
        let protocol = fake.as_ref().protocol();

        // Update config after obtaining `protocol` to verify the cached pointer stays valid.
        let mut config = efi_managed_network_config_data::default();
        config.ReceivedQueueTimeoutValue = 42;
        fake.set_config_data(config);

        // Null output pointers return `EFI_UNSUPPORTED`.
        // SAFETY: `protocol` is valid.
        assert_eq!(EFI_UNSUPPORTED, unsafe {
            ((*protocol).GetModeData.unwrap())(
                protocol,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        });

        let mut out_config = efi_managed_network_config_data::default();
        let mut out_mode = efi_simple_network_mode::default();
        // SAFETY: `protocol`, `out_config`, and `out_mode` are valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).GetModeData.unwrap())(protocol, &mut out_config, &mut out_mode)
        });
        assert_eq!(42, out_config.ReceivedQueueTimeoutValue);
        assert_eq!(6, out_mode.HwAddressSize);

        // Configure returns `EFI_SUCCESS`.
        // SAFETY: `protocol` is valid.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).Configure.unwrap())(protocol, core::ptr::null_mut())
        });

        // Transmit serializes Ethernet header + multiple trailing fragments into `most_recent_tx`.
        #[repr(C)]
        struct TwoFragTxData {
            base: efi_managed_network_transmit_data,
            extra_fragment: efi_managed_network_fragment_data,
        }
        const {
            assert!(
                core::mem::offset_of!(TwoFragTxData, extra_fragment)
                    == core::mem::offset_of!(efi_managed_network_transmit_data, FragmentTable)
                        + core::mem::size_of::<efi_managed_network_fragment_data>()
            );
        }

        let mut dst = efi_mac_addr { addr: [0; 32] };
        dst.addr[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        let mut src = efi_mac_addr { addr: [0; 32] };
        src.addr[..6].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        let mut payload1 = [0xAAu8, 0xBB];
        let mut payload2 = [0xCCu8, 0xDD];
        let mut tx_data = TwoFragTxData {
            base: efi_managed_network_transmit_data::default(),
            extra_fragment: efi_managed_network_fragment_data {
                FragmentLength: payload2.len() as u32,
                FragmentBuffer: payload2.as_mut_ptr().cast(),
            },
        };
        tx_data.base.DestinationAddress = &mut dst;
        tx_data.base.SourceAddress = &mut src;
        tx_data.base.ProtocolType = 0x86DD;
        tx_data.base.DataLength = (payload1.len() + payload2.len()) as u32;
        tx_data.base.HeaderLength = 0;
        tx_data.base.FragmentCount = 2;
        tx_data.base.FragmentTable[0].FragmentLength = payload1.len() as u32;
        tx_data.base.FragmentTable[0].FragmentBuffer = payload1.as_mut_ptr().cast();

        let mut token = efi_managed_network_sync_completion_token::default();
        token.Event = core::ptr::without_provenance_mut(1);
        token.Packet.TxData = (&raw mut tx_data).cast::<efi_managed_network_transmit_data>();

        // SAFETY: `protocol` and `token` (with 2 contiguous trailing fragments) are valid.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Transmit.unwrap())(protocol, &mut token) });
        assert_eq!(
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0x86, 0xDD, 0xAA, 0xBB, 0xCC, 0xDD][..],
            &*fake.most_recent_tx()
        );

        // Failed Transmit with a null non-empty FragmentBuffer must preserve `most_recent_tx`.
        let mut bad_tx = efi_managed_network_transmit_data::default();
        bad_tx.DestinationAddress = &mut dst;
        bad_tx.SourceAddress = &mut src;
        bad_tx.ProtocolType = 0x0800;
        bad_tx.FragmentCount = 1;
        bad_tx.FragmentTable[0].FragmentLength = 4;
        bad_tx.FragmentTable[0].FragmentBuffer = core::ptr::null_mut();
        token.Packet.TxData = &raw mut bad_tx;
        // SAFETY: `protocol` and `token` are valid; null fragment buffer triggers error return.
        assert_eq!(EFI_INVALID_PARAMETER, unsafe {
            ((*protocol).Transmit.unwrap())(protocol, &mut token)
        });
        assert_eq!(
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0x86, 0xDD, 0xAA, 0xBB, 0xCC, 0xDD][..],
            &*fake.most_recent_tx()
        );
    }

    #[test]
    fn test_transmit_null_addresses() {
        let mut mode = efi_simple_network_mode::default();
        mode.CurrentAddress.addr[..6].copy_from_slice(&[0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
        let fake = FakeManagedNetworkProtocol::new(mode);
        let protocol = fake.as_ref().protocol();

        // Null `DestinationAddress` means media header is already embedded in fragments;
        // `SourceAddress` and `ProtocolType` are ignored.
        let mut raw_frame = [0xDEu8, 0xAD, 0xBE, 0xEF];
        let mut tx_data = efi_managed_network_transmit_data::default();
        tx_data.DestinationAddress = core::ptr::null_mut();
        tx_data.SourceAddress = core::ptr::null_mut();
        tx_data.ProtocolType = 0x86DD;
        tx_data.FragmentCount = 1;
        tx_data.FragmentTable[0].FragmentLength = raw_frame.len() as u32;
        tx_data.FragmentTable[0].FragmentBuffer = raw_frame.as_mut_ptr().cast();

        let mut token = efi_managed_network_sync_completion_token::default();
        token.Event = core::ptr::without_provenance_mut(1);
        token.Packet.TxData = &raw mut tx_data;
        // SAFETY: `protocol` and `token` are valid on the current thread.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Transmit.unwrap())(protocol, &mut token) });
        assert_eq!(&[0xDEu8, 0xAD, 0xBE, 0xEF][..], &*fake.most_recent_tx());

        // Non-null `DestinationAddress` with null `SourceAddress` uses `CurrentAddress`.
        let mut dst = efi_mac_addr { addr: [0; 32] };
        dst.addr[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        tx_data.DestinationAddress = &mut dst;
        tx_data.SourceAddress = core::ptr::null_mut();
        tx_data.ProtocolType = 0x0806;
        tx_data.FragmentTable[0].FragmentBuffer = raw_frame.as_mut_ptr().cast();
        token.Packet.TxData = &raw mut tx_data;
        // SAFETY: `protocol` and `token` are valid on the current thread.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Transmit.unwrap())(protocol, &mut token) });
        assert_eq!(
            &[
                1, 2, 3, 4, 5, 6, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x08, 0x06, 0xDE, 0xAD, 0xBE,
                0xEF
            ][..],
            &*fake.most_recent_tx()
        );
    }

    #[test]
    fn test_set_mode_data_and_transmit_validation() {
        let fake = FakeManagedNetworkProtocol::new(efi_simple_network_mode::default());
        let protocol = fake.as_ref().protocol();

        // `set_mode_data` updates both `GetModeData` and null-`SourceAddress` `Transmit`.
        let mut updated_mode = efi_simple_network_mode::default();
        updated_mode.HwAddressSize = 6;
        updated_mode.CurrentAddress.addr[..6]
            .copy_from_slice(&[0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6]);
        fake.set_mode_data(updated_mode);

        let mut out_config = efi_managed_network_config_data::default();
        let mut out_mode = efi_simple_network_mode::default();
        // SAFETY: `protocol`, `out_config`, and `out_mode` are valid on the current thread.
        assert_eq!(EFI_SUCCESS, unsafe {
            ((*protocol).GetModeData.unwrap())(protocol, &mut out_config, &mut out_mode)
        });
        assert_eq!(6, out_mode.HwAddressSize);
        assert_eq!([0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6], out_mode.CurrentAddress.addr[..6]);

        // Null `token`, null `Event`, and null `Packet.TxData` return `EFI_UNSUPPORTED`.
        let mut token = efi_managed_network_sync_completion_token::default();
        // SAFETY: `protocol` and `token` are valid on the current thread; null fields return error.
        unsafe {
            assert_eq!(
                EFI_UNSUPPORTED,
                ((*protocol).Transmit.unwrap())(protocol, core::ptr::null_mut())
            );
            assert_eq!(EFI_UNSUPPORTED, ((*protocol).Transmit.unwrap())(protocol, &mut token));
            token.Event = core::ptr::without_provenance_mut(1);
            assert_eq!(EFI_UNSUPPORTED, ((*protocol).Transmit.unwrap())(protocol, &mut token));
        }

        // Zero-length fragment with null `FragmentBuffer` is skipped without error.
        let mut dst = efi_mac_addr { addr: [0; 32] };
        dst.addr[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        let mut tx_data = efi_managed_network_transmit_data::default();
        tx_data.DestinationAddress = &mut dst;
        tx_data.SourceAddress = core::ptr::null_mut();
        tx_data.ProtocolType = 0x0800;
        tx_data.FragmentCount = 1;
        tx_data.FragmentTable[0].FragmentLength = 0;
        tx_data.FragmentTable[0].FragmentBuffer = core::ptr::null_mut();
        token.Packet.TxData = &raw mut tx_data;
        // SAFETY: `protocol` and `token` are valid on the current thread.
        assert_eq!(EFI_SUCCESS, unsafe { ((*protocol).Transmit.unwrap())(protocol, &mut token) });
        assert_eq!(
            &[1, 2, 3, 4, 5, 6, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x08, 0x00][..],
            &*fake.most_recent_tx()
        );
    }

    #[test]
    #[should_panic(expected = "already")]
    fn test_overlapping_borrow_resumes_on_accessor() {
        let fake = FakeManagedNetworkProtocol::new(efi_simple_network_mode::default());
        let protocol = fake.as_ref().protocol();
        let guard = fake.most_recent_tx();

        let mut tx_data = efi_managed_network_transmit_data::default();
        let mut token = efi_managed_network_sync_completion_token::default();
        token.Event = core::ptr::without_provenance_mut(1);
        token.Packet.TxData = &raw mut tx_data;
        // SAFETY: `protocol` and `token` are valid on the current thread.
        let status = unsafe { ((*protocol).Transmit.unwrap())(protocol, &mut token) };
        #[cfg(panic = "unwind")]
        assert_eq!(efi::EFI_ABORTED, status);
        let _ = status;

        drop(guard);
        let _ = fake.most_recent_tx();
    }
}
