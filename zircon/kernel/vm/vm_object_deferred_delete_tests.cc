// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/page/size.h>
#include <lib/unittest/unittest.h>

#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <ktl/utility.h>
#include <vm/vm_object.h>
#include <vm/vm_object_paged.h>

#include <ktl/enforce.h>

// VmObjectPaged inherits privately from VmObject and publicly from
// fbl::Recyclable<VmObjectPaged>, forwarding fbl_recycle() to VmObject::fbl_recycle() ->
// rust_vm_object_recycle() (<VmObject as Recyclable>::recycle). Without that forwarding, dropping
// the last typed fbl::RefPtr<VmObjectPaged> would destroy the object immediately instead of
// deferring to the active DeferredDeleteScope. These tests drop a child VMO through both
// fbl::RefPtr<VmObject> and fbl::RefPtr<VmObjectPaged> and observe parent_vmo->num_children()
// to verify when the child destructor actually runs.

// Test-only functions in zircon/kernel/vm/vm_object_paged.rs. VMOs are created in Rust; each of
// these returns an owned pointer, or null on failure.
extern "C" {
VmObjectPaged* rust_vm_object_paged_test_create(uint64_t size);
VmObject* rust_vm_object_paged_test_create_clone(const VmObjectPaged* parent, uint64_t size);
}

namespace {

template <typename RefType>
fbl::RefPtr<RefType> ConvertChildRef(fbl::RefPtr<VmObject> child);

template <>
fbl::RefPtr<VmObject> ConvertChildRef<VmObject>(fbl::RefPtr<VmObject> child) {
  return child;
}

template <>
fbl::RefPtr<VmObjectPaged> ConvertChildRef<VmObjectPaged>(fbl::RefPtr<VmObject> child) {
  if (VmObjectPaged* paged = DownCastVmObject<VmObjectPaged>(child.get())) {
    (void)fbl::ExportToRawPtr(&child);
    return fbl::ImportFromRawPtr(paged);
  }
  return nullptr;
}

// Drops the last reference to a child VmObjectPaged through fbl::RefPtr<RefType> while a
// DeferredDeleteScope is active. The child must stay linked under |parent| until the scope exits
// and be destroyed by the time the scope has unwound.
template <typename RefType>
bool DropInScopeDefersToScopeExit() {
  BEGIN_TEST;

  fbl::RefPtr<VmObjectPaged> parent =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create(kPageSize));
  ASSERT_NONNULL(parent);
  fbl::RefPtr<VmObject> parent_vmo = VmObjectPaged::into_vm_object(parent);
  ASSERT_EQ(0u, parent_vmo->num_children());

  {
    DeferredDeleteScope scope;

    fbl::RefPtr<VmObject> child_vmo =
        fbl::ImportFromRawPtr(rust_vm_object_paged_test_create_clone(parent.get(), kPageSize));
    ASSERT_NONNULL(child_vmo);
    fbl::RefPtr<RefType> child = ConvertChildRef<RefType>(ktl::move(child_vmo));
    ASSERT_NONNULL(child);
    ASSERT_EQ(1u, parent_vmo->num_children());

    child.reset();
    EXPECT_EQ(1u, parent_vmo->num_children());
  }

  EXPECT_EQ(0u, parent_vmo->num_children());

  END_TEST;
}

// Drops the last reference to a child VmObjectPaged through fbl::RefPtr<RefType> with no
// DeferredDeleteScope active (kernel unit tests run outside any entry-point scope). The child must
// be destroyed synchronously before reset() returns.
template <typename RefType>
bool DropWithoutScopeDestroysSynchronously() {
  BEGIN_TEST;

  fbl::RefPtr<VmObjectPaged> parent =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create(kPageSize));
  ASSERT_NONNULL(parent);
  fbl::RefPtr<VmObject> parent_vmo = VmObjectPaged::into_vm_object(parent);
  ASSERT_EQ(0u, parent_vmo->num_children());

  fbl::RefPtr<VmObject> child_vmo =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create_clone(parent.get(), kPageSize));
  ASSERT_NONNULL(child_vmo);
  fbl::RefPtr<RefType> child = ConvertChildRef<RefType>(ktl::move(child_vmo));
  ASSERT_NONNULL(child);
  ASSERT_EQ(1u, parent_vmo->num_children());

  child.reset();
  EXPECT_EQ(0u, parent_vmo->num_children());

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(vm_object_deferred_delete_tests)
UNITTEST("RefPtr<VmObject> drop in scope", DropInScopeDefersToScopeExit<VmObject>)
UNITTEST("RefPtr<VmObjectPaged> drop in scope", DropInScopeDefersToScopeExit<VmObjectPaged>)
UNITTEST("RefPtr<VmObject> drop without scope", DropWithoutScopeDestroysSynchronously<VmObject>)
UNITTEST("RefPtr<VmObjectPaged> drop without scope",
         DropWithoutScopeDestroysSynchronously<VmObjectPaged>)
UNITTEST_END_TESTCASE(vm_object_deferred_delete_tests, "vm_object_deferred_delete",
                      "Deferred deletion of VmObjects through typed C++ RefPtrs")
