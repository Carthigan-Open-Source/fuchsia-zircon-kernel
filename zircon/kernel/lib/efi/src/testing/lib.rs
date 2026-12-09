// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Stubs, fakes, and mock protocol wrappers for UEFI unit testing.

use core::any::Any;
use core::cell::RefCell;
use core::fmt;
use core::marker::{PhantomData, PhantomPinned};
use core::pin::Pin;

mod fake_disk_io;
mod fake_network;
mod mock_protocols;
#[cfg(feature = "std_stdio")]
mod stdio_file_protocol;
mod stub_boot_services;
mod stub_runtime_services;

pub use fake_disk_io::FakeDiskIoProtocol;
pub use fake_network::FakeManagedNetworkProtocol;
pub use mock_protocols::{
    MockSerialIoProtocol, MockServiceBindingProtocol, MockSimpleTextInputProtocol,
    MockSimpleTextOutputProtocol, MockTcp6Protocol,
};
#[cfg(feature = "std_stdio")]
pub use stdio_file_protocol::{CFile, StdioFileProtocol};
pub use stub_boot_services::{MockBootServices, StubBootServices};
pub use stub_runtime_services::{MockRuntimeServices, StubRuntimeServices};

type PanicPayload = Box<dyn Any + Send + 'static>;

std::thread_local! {
    static PENDING_TRAMPOLINE_PANIC: RefCell<Option<PanicPayload>> = const { RefCell::new(None) };
}

/// Fallback value returned across a non-unwinding UEFI `extern` boundary when a trampoline body
/// panics under `panic = "unwind"`.
pub(crate) trait TrampolineFallback {
    fn on_panic() -> Self;
}

impl TrampolineFallback for efi::efi_status {
    fn on_panic() -> Self {
        efi::EFI_ABORTED
    }
}

impl TrampolineFallback for () {
    fn on_panic() -> Self {}
}

/// Runs `f` inside `catch_unwind`, stashing the first panic payload on the current thread and
/// returning `R::on_panic()` so non-unwinding `extern` trampolines never abort the test binary.
pub(crate) fn run_trampoline<R: TrampolineFallback>(f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(ret) => ret,
        Err(payload) => {
            let leftover = PENDING_TRAMPOLINE_PANIC.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot.is_none() {
                    *slot = Some(payload);
                    None
                } else {
                    Some(payload)
                }
            });
            drop(leftover);
            R::on_panic()
        }
    }
}

/// Re-raises any panic stashed by an `efiapi_fn!` trampoline on the current thread.
///
/// Clears the stashed payload without re-raising if the thread is already unwinding, preventing
/// double-panic aborts and cross-test leakage.
pub(crate) fn resume_pending_trampoline_panic() {
    let payload = PENDING_TRAMPOLINE_PANIC.with(|slot| slot.borrow_mut().take());
    if let Some(payload) = payload
        && !std::thread::panicking()
    {
        std::panic::resume_unwind(payload);
    }
}

/// Declares one or more `unsafe extern` functions using the target architecture's UEFI calling
/// convention (`"win64"` on `x86_64`, `"C"` on all other architectures).
///
/// Under `panic = "unwind"`, panics inside the body are caught, stashed per thread, and turned
/// into `TrampolineFallback::on_panic()` (`EFI_ABORTED` for `efi_status`) so the non-unwinding
/// ABI never aborts the test process. Stashed panics resume on the next safe accessor call or when
/// the enclosing [`ProtocolWrapper`] drops.
macro_rules! efiapi_fn {
    ($(
        $(#[$meta:meta])*
        $vis:vis unsafe fn $name:ident($($arg:ident: $arg_ty:ty),* $(,)?) -> $ret:ty $body:block
    )*) => {
        $(
            $(#[$meta])*
            #[cfg(target_arch = "x86_64")]
            $vis unsafe extern "win64" fn $name($($arg: $arg_ty),*) -> $ret {
                crate::run_trampoline(move || -> $ret { $body })
            }

            $(#[$meta])*
            #[cfg(not(target_arch = "x86_64"))]
            $vis unsafe extern "C" fn $name($($arg: $arg_ty),*) -> $ret {
                crate::run_trampoline(move || -> $ret { $body })
            }
        )*
    };
}

pub(crate) use efiapi_fn;

/// Wrapper struct that places the EFI protocol function table at offset 0 of a pinned,
/// `#[repr(C)]` mock or fake object so C ABI trampolines can recover `&T` from `*mut P`.
///
/// Embeds `PhantomData<PhantomPinned>` so enclosing fakes and mocks are `!Unpin` and cannot be
/// moved or mutably borrowed in safe code once heap-pinned in `Pin<Box<T>>`.
#[repr(C)]
pub struct ProtocolWrapper<P, T> {
    /// The underlying EFI protocol function table (must be at offset 0).
    protocol: P,
    _marker: PhantomData<fn() -> *const T>,
    _pinned: PhantomData<PhantomPinned>,
}

impl<P, T> ProtocolWrapper<P, T> {
    /// Creates a new `ProtocolWrapper` wrapping `protocol`.
    pub const fn new(protocol: P) -> Self {
        Self { protocol, _marker: PhantomData, _pinned: PhantomData }
    }
}

impl<P: fmt::Debug, T> fmt::Debug for ProtocolWrapper<P, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtocolWrapper").field("protocol", &self.protocol).finish()
    }
}

impl<P, T> Drop for ProtocolWrapper<P, T> {
    fn drop(&mut self) {
        resume_pending_trampoline_panic();
    }
}

/// Types whose offset-0 field is [`ProtocolWrapper`] in a non-packed `#[repr(C)]` layout.
///
/// # Safety
///
/// Implementors must be non-packed `#[repr(C)]` with their `ProtocolWrapper<P, Self>` field at
/// byte offset 0, must set `WRAPPER_OFFSET` to `core::mem::offset_of!(Self, <wrapper_field>)`,
/// must not manually implement `Unpin` for `Self`, must not override the default
/// [`Self::protocol_ptr`] or [`Self::from_protocol`] methods, and must never form `&mut Self`
/// while any pointer returned by [`Self::protocol_ptr`] is live (all post-construction mutation
/// goes through interior mutability).
pub unsafe trait ProtocolObject<P>: Sized {
    /// Byte offset of the `ProtocolWrapper<P, Self>` field (statically asserted to be `0`).
    const WRAPPER_OFFSET: usize;

    /// Derives a raw protocol pointer from pinned `self` while preserving shared full-`Self`
    /// provenance (including `UnsafeCell` interior mutability) for C ABI trampolines.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns a non-null, `Self`-aligned pointer to the initialized offset-0 protocol table with
    /// intact shared full-`Self` provenance that remains valid across `&self` accessor calls until
    /// `self` is dropped. Callers must not mutate the protocol table through the returned pointer
    /// or narrow its provenance through a `&P` or `&mut P` reborrow.
    fn protocol_ptr(self: Pin<&Self>) -> *mut P {
        const {
            assert!(Self::WRAPPER_OFFSET == 0);
        }
        // `cast_mut()` matches UEFI C function-table signatures (`efi_*_protocol* self`).
        // Trampolines recover `&Self` via `from_protocol` and mutate only through interior
        // mutability (`Cell` / `RefCell`).
        core::ptr::from_ref(self.get_ref()).cast_mut().cast::<P>()
    }

    /// Recovers a shared reference to the enclosing `Self` from a raw `protocol_ptr`.
    ///
    /// # Safety
    ///
    /// `protocol_ptr` must be non-null, aligned for `Self`, and point to the offset-0
    /// `ProtocolWrapper<P, Self>` field of a live, initialized, pinned `Self` with intact
    /// full-`Self` shared provenance (for example, returned by [`Self::protocol_ptr`]). No
    /// `&mut Self` may exist for the duration of `'a`. When `Self` is not `Sync`, no other thread
    /// may concurrently access `Self` for the duration of `'a` (and when `Self` is not `Send`,
    /// calls must occur on the owning thread).
    unsafe fn from_protocol<'a>(protocol_ptr: *mut P) -> &'a Self {
        const {
            assert!(Self::WRAPPER_OFFSET == 0);
        }
        // SAFETY: Implementor guarantees non-packed `#[repr(C)]` layout with
        // `ProtocolWrapper<P, Self>` at offset 0 (asserted above). Caller guarantees
        // `protocol_ptr` is non-null, aligned, points to a live initialized pinned `Self` with
        // intact full-`Self` shared provenance, and has no aliasing `&mut Self` for all of `'a`.
        unsafe { &*protocol_ptr.cast::<Self>() }
    }
}
