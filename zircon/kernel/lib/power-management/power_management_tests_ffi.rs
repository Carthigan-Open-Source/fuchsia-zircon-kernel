// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Test-only C FFI bindings bridging [`FakePowerLevelController`] into C++ `PowerDomain`.

use fbl::RefPtr;
use zx_status::Status;

use super::energy_model::CppPowerLevelController;
use super::power_level_controller::{PowerLevelController, PowerLevelUpdateRequest};
use super::power_management_tests::FakePowerLevelController;

/// Releases a strong reference to [`FakePowerLevelController`] previously exported via
/// `RefPtr::into_raw`.
///
/// # Safety
///
/// The caller must ensure that if `controller` is non-null, it was produced by `RefPtr::into_raw`
/// on a `RefPtr<FakePowerLevelController>`, transferring ownership of one strong reference back to
/// this function, and that the caller does not access or release that reference after this call.
// SAFETY: `rust_fake_power_level_controller_release` is globally unique in the kernel binary and
// matches the `extern "C"` declaration in `power_management_tests_ffi.cc`.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn rust_fake_power_level_controller_release(
    controller: *const FakePowerLevelController,
) {
    if !controller.is_null() {
        // SAFETY: `controller` is non-null, and by this function's `# Safety` contract it was
        // produced by `RefPtr::into_raw` on a `RefPtr<FakePowerLevelController>` with ownership of
        // one strong reference transferred here.
        unsafe {
            drop(RefPtr::from_raw(controller));
        }
    }
}

/// Posts a pending power level update request to `controller`, writing the resulting CPU
/// reschedule mask into `*out_cpu_mask` (which may be uninitialized on entry and is only written
/// to on `Ok(())`).
// SAFETY: `rust_fake_power_level_controller_post` is globally unique in the kernel binary and
// matches the `extern "C"` declaration in `power_management_tests_ffi.cc`.
#[unsafe(no_mangle)]
pub(super) extern "C" fn rust_fake_power_level_controller_post(
    controller: &FakePowerLevelController,
    request: &PowerLevelUpdateRequest,
    out_cpu_mask: &mut u32,
) -> Result<(), Status> {
    *out_cpu_mask = controller.post(request)?;
    Ok(())
}

/// Returns the ID of `controller`.
// SAFETY: `rust_fake_power_level_controller_id` is globally unique in the kernel binary and
// matches the `extern "C"` declaration in `power_management_tests_ffi.cc`.
#[unsafe(no_mangle)]
pub(super) extern "C" fn rust_fake_power_level_controller_id(
    controller: &FakePowerLevelController,
) -> u64 {
    controller.id()
}

unsafe extern "C" {
    /// Creates a C++ `power_management::PowerLevelController` bridge owning `inner`, returning a
    /// raw pointer exported via `fbl::ExportToRawPtr` or null on allocation failure.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `inner` is a non-null pointer produced by `RefPtr::into_raw` on
    /// a `RefPtr<FakePowerLevelController>`, transferring ownership of one strong reference to
    /// this function. The caller must not access or release that transferred reference after this
    /// call.
    ///
    /// This function unconditionally consumes ownership of `inner`:
    ///
    /// - On allocation failure, it releases `inner` via
    ///   [`rust_fake_power_level_controller_release`] and returns null.
    /// - On success, it returns a non-null `*mut CppPowerLevelController` exported via
    ///   `fbl::ExportToRawPtr` with an owned strong reference count of 1 (whose C++ destructor
    ///   releases `inner` via [`rust_fake_power_level_controller_release`]).
    // `FakePowerLevelController` contains Rust-only `KMutex` and `Option` fields, which triggers
    // `improper_ctypes`, but `FakePowerLevelController` is `Sized` (so `*const` is a thin data
    // pointer) and C++ forward-declares `RustFakePowerLevelController` as an incomplete opaque
    // struct without inspecting its layout or dereferencing it.
    #[expect(improper_ctypes)]
    pub(super) fn cpp_power_level_controller_create_fake_for_test(
        inner: *const FakePowerLevelController,
    ) -> *mut CppPowerLevelController;
}
