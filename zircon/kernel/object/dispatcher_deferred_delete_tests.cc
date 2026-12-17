// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/page/size.h>
#include <lib/unittest/unittest.h>

#include <fbl/recycler.h>
#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <kernel/ffi.h>
#include <ktl/utility.h>
#include <object/dispatcher.h>
#include <object/event_dispatcher.h>
#include <object/handle.h>
#include <object/vm_object_dispatcher.h>
#include <vm/vm_object.h>

#include <ktl/enforce.h>

// Concrete C++ dispatcher classes declare `fbl::Recyclable<Class>` via `DECLARE_DISPATCHER(Class)`
// (and `MemoryStallEventDispatcher` forwards `fbl::Recyclable<MemoryStallEventDispatcher>` to
// `EventDispatcher::fbl_recycle()`) so that dropping the last typed `fbl::RefPtr<Class>` defers
// destruction through `rust_dispatcher_recycle` rather than invoking `delete` synchronously.
//
// These tests drop the last `fbl::RefPtr<VmObjectDispatcher>` inside and outside a
// `DeferredDeleteScope` and observe the VMO's refcount (released by `~VmObjectDispatcher()`) to
// verify when the destructor runs.

static_assert(fbl::internal::has_fbl_recycle_v<VmObjectDispatcher>);
static_assert(fbl::internal::has_fbl_recycle_v<EventDispatcher>);
static_assert(fbl::internal::has_fbl_recycle_v<MemoryStallEventDispatcher>);

// Test-only function in zircon/kernel/vm/vm_object_paged.rs. VMOs are created in Rust; returns an
// owned pointer for `fbl::ImportFromRawPtr`, or null on failure.
extern "C" VmObject* rust_vm_object_paged_test_create(uint64_t size);

namespace {

zx_status_t CreateObservedVmObjectDispatcher(fbl::RefPtr<VmObject>* out_vmo,
                                             KernelHandle<VmObjectDispatcher>* out_handle) {
  fbl::RefPtr<VmObject> vmo = fbl::ImportFromRawPtr(rust_vm_object_paged_test_create(kPageSize));
  if (!vmo) {
    return ZX_ERR_NO_MEMORY;
  }

  fbl::RefPtr<VmObject> vmo_ref = vmo;
  ffi::Uninitialized<KernelHandle<VmObjectDispatcher>> raw_handle;
  zx_status_t status = cpp_vm_object_dispatcher_create(
      fbl::ExportToRawPtr(&vmo_ref), /*raw_ssm=*/nullptr,
      static_cast<uint32_t>(VmObjectDispatcher::InitialMutability::kMutable), &raw_handle);
  if (status != ZX_OK) {
    return status;
  }

  *out_vmo = ktl::move(vmo);
  *out_handle = ktl::move(raw_handle.Get());
  raw_handle.Get().~KernelHandle();
  return ZX_OK;
}

// Drops the last `fbl::RefPtr<VmObjectDispatcher>` while a `DeferredDeleteScope` is active. The
// dispatcher must survive until the scope exits and release its VMO reference by the time it has.
bool DropInScopeDefersToScopeExit() {
  BEGIN_TEST;

  fbl::RefPtr<VmObject> vmo;
  {
    DeferredDeleteScope scope;

    KernelHandle<VmObjectDispatcher> handle;
    ASSERT_EQ(ZX_OK, CreateObservedVmObjectDispatcher(&vmo, &handle));
    ASSERT_EQ(2, vmo->ref_count_debug());

    handle.reset();
    EXPECT_EQ(2, vmo->ref_count_debug());
  }
  EXPECT_EQ(1, vmo->ref_count_debug());

  END_TEST;
}

// Drops the last `fbl::RefPtr<VmObjectDispatcher>` with no `DeferredDeleteScope` active (kernel
// unit tests run outside any entry-point scope). The dispatcher must be destroyed before the drop
// returns.
bool DropWithoutScopeDestroysSynchronously() {
  BEGIN_TEST;

  fbl::RefPtr<VmObject> vmo;
  KernelHandle<VmObjectDispatcher> handle;
  ASSERT_EQ(ZX_OK, CreateObservedVmObjectDispatcher(&vmo, &handle));
  ASSERT_EQ(2, vmo->ref_count_debug());

  handle.reset();
  EXPECT_EQ(1, vmo->ref_count_debug());

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(dispatcher_deferred_delete_tests)
UNITTEST("RefPtr<VmObjectDispatcher> drop in scope", DropInScopeDefersToScopeExit)
UNITTEST("RefPtr<VmObjectDispatcher> drop without scope", DropWithoutScopeDestroysSynchronously)
UNITTEST_END_TESTCASE(dispatcher_deferred_delete_tests, "dispatcher_deferred_delete",
                      "Deferred deletion of Dispatchers through typed C++ RefPtrs")
