// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/page/size.h>
#include <lib/unittest/unittest.h>

#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <vm/vm_object.h>

#include <ktl/enforce.h>

// Dropping the last C++ fbl::RefPtr<VmObject> calls VmObject::fbl_recycle() ->
// rust_vm_object_recycle() (<VmObject as Recyclable>::recycle), which defers destruction to any
// active DeferredDeleteScope (or destroys synchronously when no scope is active). These tests
// drop a child VMO through fbl::RefPtr<VmObject> and observe parent_vmo->num_children() to verify
// when the child destructor actually runs.

// Test-only functions in zircon/kernel/vm/vm_object_paged.rs. VMOs are created in Rust; each of
// these returns an owned pointer, or null on failure.
extern "C" {
VmObject* rust_vm_object_paged_test_create(uint64_t size);
VmObject* rust_vm_object_paged_test_create_clone(const VmObject* parent, uint64_t size);
}

namespace {

// Drops the last reference to a child VMO through fbl::RefPtr<VmObject> while a
// DeferredDeleteScope is active. The child must stay linked under |parent_vmo| until the scope
// exits and be destroyed by the time the scope has unwound.
bool DropInScopeDefersToScopeExit() {
  BEGIN_TEST;

  fbl::RefPtr<VmObject> parent_vmo =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create(kPageSize));
  ASSERT_NONNULL(parent_vmo);
  ASSERT_EQ(0u, parent_vmo->num_children());

  {
    DeferredDeleteScope scope;

    fbl::RefPtr<VmObject> child =
        fbl::ImportFromRawPtr(rust_vm_object_paged_test_create_clone(parent_vmo.get(), kPageSize));
    ASSERT_NONNULL(child);
    ASSERT_EQ(1u, parent_vmo->num_children());

    child.reset();
    EXPECT_EQ(1u, parent_vmo->num_children());
  }

  EXPECT_EQ(0u, parent_vmo->num_children());

  END_TEST;
}

// Drops the last reference to a child VMO through fbl::RefPtr<VmObject> with no
// DeferredDeleteScope active (kernel unit tests run outside any entry-point scope). The child must
// be destroyed synchronously before reset() returns.
bool DropWithoutScopeDestroysSynchronously() {
  BEGIN_TEST;

  fbl::RefPtr<VmObject> parent_vmo =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create(kPageSize));
  ASSERT_NONNULL(parent_vmo);
  ASSERT_EQ(0u, parent_vmo->num_children());

  fbl::RefPtr<VmObject> child =
      fbl::ImportFromRawPtr(rust_vm_object_paged_test_create_clone(parent_vmo.get(), kPageSize));
  ASSERT_NONNULL(child);
  ASSERT_EQ(1u, parent_vmo->num_children());

  child.reset();
  EXPECT_EQ(0u, parent_vmo->num_children());

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(vm_object_deferred_delete_tests)
UNITTEST("RefPtr<VmObject> drop in scope", DropInScopeDefersToScopeExit)
UNITTEST("RefPtr<VmObject> drop without scope", DropWithoutScopeDestroysSynchronously)
UNITTEST_END_TESTCASE(vm_object_deferred_delete_tests, "vm_object_deferred_delete",
                      "Deferred deletion of VmObjects through C++ RefPtr<VmObject>")
