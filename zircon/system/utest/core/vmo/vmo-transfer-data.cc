// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/maybe-standalone-test/maybe-standalone.h>
#include <lib/zx/bti.h>
#include <lib/zx/iommu.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/iommu.h>
#include <zircon/types.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <thread>
#include <vector>

#include <zxtest/zxtest.h>

#include "helpers.h"

namespace {

constexpr uint32_t kChildTypes[] = {
    ZX_VMO_CHILD_SNAPSHOT,
    ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE,

    // TODO(https://fxbug.dev/42074633): Add ZX_VMO_CHILD_SNAPSHOT_MODIFIED to
    // this list.
};

constexpr uint64_t kPageCount = 5;

template <char Fill>
void CreateVmoWithCharFill(zx::vmo& vmo) {
  const std::span fill_data = vmo_test::TestFillPages<kPageCount, static_cast<uint8_t>(Fill)>();
  ASSERT_OK(zx::vmo::create(fill_data.size_bytes(), 0, &vmo));
  ASSERT_OK(vmo.write(fill_data.data(), 0, fill_data.size_bytes()));
}

TEST(VmoTransferDataTestCase, DestroyedParentWithNonZeroOffset) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kChildSize = kPageSize * 3;
  const uint64_t kChildOffset = kPageSize;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination of the transfer.
  // In this test case, the source VMO is offset from the parent VMO by kChildOffset, and the
  // parent is subsequently deleted. This will allow us to test the case where we have to
  // `TakePages` from a source VMO with non-zero list_skew_.
  zx::vmo parent_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(parent_vmo));
  zx::vmo src_vmo;
  ASSERT_OK(parent_vmo.create_child(ZX_VMO_CHILD_SNAPSHOT, kChildOffset, kChildSize, &src_vmo));
  parent_vmo.reset();
  zx::vmo dst_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(dst_vmo));

  // Verify that the transfer from source still works.
  ASSERT_OK(dst_vmo.transfer_data(0, 0, kChildSize, &src_vmo, 0));

  // Verify that the src VMO has been zeroed out.
  ASSERT_OK(src_vmo.read(got.data(), 0, kChildSize));
  memset(expected.data(), 0, kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kChildSize);

  // Verify that the dst VMO correctly received the transferred data.
  ASSERT_OK(dst_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 's', kChildSize);
  memset(&expected[kChildSize], 'd', kSize - kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
}

TEST(VmoTransferDataTestCase, SnapshotChildSrc) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kChildSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  for (auto child_of_src : {true, false}) {
    for (auto child_type : kChildTypes) {
      // Create VMOs to act as the source and destination VMOs for a transfer.
      zx::vmo parent_vmo;
      if (child_type == ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE) {
        // If the child type is SNAPSHOT_AT_LEAST_ON_WRITE, we need the parent VMO to be pager
        // backed, as children of this type are upgraded to pure snapshots for anonymous VMOs.
        zx::pager pager;
        zx::port port;
        ASSERT_OK(zx::pager::create(0, &pager));
        ASSERT_OK(zx::port::create(0, &port));
        ASSERT_OK(zx_pager_create_vmo(pager.get(), 0, port.get(), 0, kSize,
                                      parent_vmo.reset_and_get_address()));

        // Presupply pages to the pager backed VMO so that we don't need to wait for a request.
        zx::vmo aux_vmo;
        ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(aux_vmo));
        ASSERT_OK(pager.supply_pages(parent_vmo, 0, kSize, aux_vmo, 0));
      } else {
        // If the child type is a pure snapshot, create an anonymous VMO.
        ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(parent_vmo));
      }
      zx::vmo src_vmo;
      ASSERT_OK(parent_vmo.create_child(child_type, 0, kChildSize, &src_vmo));

      zx::vmo src_child_vmo;
      if (child_of_src) {
        // If making a child of the source we must populate part of the clone range, otherwise
        // the child can get hung off the common parent without needing to be a CoW child of
        // ourselves.
        memset(expected.data(), 's', kChildSize);
        EXPECT_OK(src_vmo.write(expected.data(), 0, kPageSize));
        EXPECT_OK(src_vmo.create_child(child_type, 0, kChildSize, &src_child_vmo));
      }

      zx::vmo dst_vmo;
      ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(dst_vmo));

      // Verify that transferring data from a snapshot child works.
      ASSERT_OK(dst_vmo.transfer_data(0, 0, kChildSize, &src_vmo, 0));

      // Verify that the src VMO has been zeroed out.
      ASSERT_OK(src_vmo.read(got.data(), 0, kChildSize));
      memset(expected.data(), 0, kChildSize);
      EXPECT_BYTES_EQ(got.data(), expected.data(), kChildSize);

      // Verify that the parent of the src VMO is unaffected.
      ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
      memset(expected.data(), 's', kSize);
      EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

      // Verify that the dst VMO correctly received the transferred data.
      ASSERT_OK(dst_vmo.read(got.data(), 0, kSize));
      memset(expected.data(), 's', kChildSize);
      memset(&expected[kChildSize], 'd', kSize - kChildSize);
      EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
    }
  }
}

TEST(VmoTransferDataTestCase, SnapshotChildDst) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kChildSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  for (auto child_of_dst : {true, false}) {
    for (auto child_type : kChildTypes) {
      // Create VMOs to act as the source and destination VMOs for a transfer.
      zx::vmo src_vmo;
      ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(src_vmo));
      zx::vmo parent_vmo;
      if (child_type == ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE) {
        // If the child type is SNAPSHOT_AT_LEAST_ON_WRITE, we need the parent VMO to be pager
        // backed, as children of this type are upgraded to pure snapshots for anonymous VMOs.
        zx::pager pager;
        zx::port port;
        ASSERT_OK(zx::pager::create(0, &pager));
        ASSERT_OK(zx::port::create(0, &port));
        ASSERT_OK(zx_pager_create_vmo(pager.get(), 0, port.get(), 0, kSize,
                                      parent_vmo.reset_and_get_address()));

        // Presupply pages to the pager backed VMO so that we don't need to wait for a request.
        zx::vmo aux_vmo;
        ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(aux_vmo));
        ASSERT_OK(pager.supply_pages(parent_vmo, 0, kSize, aux_vmo, 0));
      } else {
        // If the child type is a pure snapshot, create an anonymous VMO.
        ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(parent_vmo));
      }
      zx::vmo dst_vmo;
      ASSERT_OK(parent_vmo.create_child(child_type, 0, kChildSize, &dst_vmo));

      zx::vmo dst_child_vmo;
      if (child_of_dst) {
        // If making a child of the destination we must populate part of the clone range, otherwise
        // the child can get hung off the common parent without needing to be a CoW child of
        // ourselves.
        memset(expected.data(), 's', kChildSize);
        EXPECT_OK(dst_vmo.write(expected.data(), 0, kPageSize));
        EXPECT_OK(dst_vmo.create_child(child_type, 0, kChildSize, &dst_child_vmo));
      }

      // Verify that transferring data to a snapshot child works.
      ASSERT_OK(dst_vmo.transfer_data(0, 0, kChildSize, &src_vmo, 0));

      // Verify that the destination has the transferred contents.
      ASSERT_OK(dst_vmo.read(got.data(), 0, kChildSize));
      memset(expected.data(), 's', kChildSize);
      EXPECT_BYTES_EQ(got.data(), expected.data(), kChildSize);

      // Verify that the src vmo was zeroed out in the transfer range.
      ASSERT_OK(src_vmo.read(got.data(), 0, kSize));
      memset(expected.data(), 0, kChildSize);
      memset(&expected[kChildSize], 's', kSize - kChildSize);
      EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

      // Verify that the parent of the destination remained unchanged.
      memset(expected.data(), 'd', kSize);
      ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
      EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
    }
  }
}

TEST(VmoTransferDataTestCase, ChildSliceDst) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kChildSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo src_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(src_vmo));
  zx::vmo parent_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(parent_vmo));
  zx::vmo dst_vmo;
  ASSERT_OK(parent_vmo.create_child(ZX_VMO_CHILD_SLICE, 0, kChildSize, &dst_vmo));

  // Verify that transferring data to a VMO that is a child slice works.
  ASSERT_OK(dst_vmo.transfer_data(0, 0, kChildSize, &src_vmo, 0));

  ASSERT_OK(src_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kChildSize);
  memset(&expected[kChildSize], 's', kSize - kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 's', kChildSize);
  memset(&expected[kChildSize], 'd', kSize - kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(dst_vmo.read(got.data(), 0, kChildSize));
  memset(expected.data(), 's', kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kChildSize);
}

TEST(VmoTransferDataTestCase, ChildSliceSrc) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kChildSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo parent_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(parent_vmo));
  zx::vmo src_vmo;
  ASSERT_OK(parent_vmo.create_child(ZX_VMO_CHILD_SLICE, 0, kChildSize, &src_vmo));
  zx::vmo dst_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(dst_vmo));

  // Verify that transferring data from a VMO that is a child slice works.
  ASSERT_OK(dst_vmo.transfer_data(0, 0, kChildSize, &src_vmo, 0));

  ASSERT_OK(src_vmo.read(got.data(), 0, kChildSize));
  memset(expected.data(), 0, kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kChildSize);

  ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kChildSize);
  memset(&expected[kChildSize], 's', kSize - kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(dst_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 's', kChildSize);
  memset(&expected[kChildSize], 'd', kSize - kChildSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
}

TEST(VmoTransferDataTestCase, ReferenceChildSrc) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kTransferSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo parent_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(parent_vmo));
  zx::vmo src_vmo;
  ASSERT_OK(parent_vmo.create_child(ZX_VMO_CHILD_REFERENCE, 0, 0, &src_vmo));
  zx::vmo dst_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(dst_vmo));

  // Verify that transferring data from a VMO that is a reference child works.
  ASSERT_OK(dst_vmo.transfer_data(0, 0, kTransferSize, &src_vmo, 0));

  ASSERT_OK(src_vmo.read(got.data(), 0, kTransferSize));
  memset(expected.data(), 0, kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kTransferSize);

  ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kTransferSize);
  memset(&expected[kTransferSize], 's', kSize - kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(dst_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 's', kTransferSize);
  memset(&expected[kTransferSize], 'd', kSize - kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
}

TEST(VmoTransferDataTestCase, ReferenceChildDst) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kTransferSize = kPageSize * 3;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo src_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(src_vmo));
  zx::vmo parent_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(parent_vmo));
  zx::vmo dst_vmo;
  ASSERT_OK(parent_vmo.create_child(ZX_VMO_CHILD_REFERENCE, 0, 0, &dst_vmo));

  // Verify that transferring data to a VMO that is a reference child works.
  ASSERT_OK(dst_vmo.transfer_data(0, 0, kTransferSize, &src_vmo, 0));

  ASSERT_OK(src_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kTransferSize);
  memset(&expected[kTransferSize], 's', kSize - kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(parent_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 's', kTransferSize);
  memset(&expected[kTransferSize], 'd', kSize - kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  ASSERT_OK(dst_vmo.read(got.data(), 0, kTransferSize));
  memset(expected.data(), 's', kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kTransferSize);
}

TEST(VmoTransferDataTestCase, SameSrcAndDst) {
  // Verify that passing the same VMO as the source and destination succeeds.
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kTransferSize = kPageSize * 3;
  const uint64_t kTransferOffset = kPageSize * 2;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(vmo));

  ASSERT_OK(vmo.transfer_data(0, kTransferOffset, kTransferSize, &vmo, 0));

  ASSERT_OK(vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kTransferOffset);
  memset(&expected[kTransferOffset], 's', kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
}

TEST(VmoTransferDataTestCase, Basic) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;
  const uint64_t kTransferSize = kPageSize * 3;
  const uint64_t kTransferOffset = kPageSize * 2;
  std::vector<char> got(kSize), expected(kSize);

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo src_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'s'>(src_vmo));
  zx::vmo dst_vmo;
  ASSERT_NO_FATAL_FAILURE(CreateVmoWithCharFill<'d'>(dst_vmo));

  // Verify the happy case works by transfer the first three pages of the
  // original VMO into the last three pages of the destination VMO.
  ASSERT_OK(dst_vmo.transfer_data(0, kTransferOffset, kTransferSize, &src_vmo, 0));

  // Validate that the destination VMO retains its original contents for the first two pages and
  // contains the transferred data for the last three pages.
  ASSERT_OK(dst_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 'd', kTransferOffset);
  memset(&expected[kTransferOffset], 's', kTransferSize);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);

  // Validate that the transferred pages were zeroed out in the source VMO.
  ASSERT_OK(src_vmo.read(got.data(), 0, kSize));
  memset(expected.data(), 0, kTransferSize);
  memset(&expected[kTransferSize], 's', kTransferOffset);
  EXPECT_BYTES_EQ(got.data(), expected.data(), kSize);
}

TEST(VmoTransferDataTestCase, InvalidInputs) {
  const uint64_t kPageSize = zx_system_get_page_size();
  const uint64_t kSize = kPageSize * kPageCount;

  // Create VMOs to act as the source and destination VMOs for a transfer.
  zx::vmo src_vmo;
  ASSERT_OK(zx::vmo::create(kSize, 0, &src_vmo));
  zx::vmo dst_vmo;
  ASSERT_OK(zx::vmo::create(kSize, 0, &dst_vmo));

  // Verify that a bad handle as the source or destination VMO fails.
  zx::vmo invalid_vmo;
  EXPECT_EQ(ZX_ERR_BAD_HANDLE, dst_vmo.transfer_data(0, kPageSize, kPageSize, &invalid_vmo, 0));
  EXPECT_EQ(ZX_ERR_BAD_HANDLE, invalid_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));

  // Verify that passing non-zero options fails.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, dst_vmo.transfer_data(1, kPageSize - 1, kPageSize, &src_vmo, 0));

  // Verify that non-page aligned offsets/lengths fail.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, dst_vmo.transfer_data(0, kPageSize - 1, kPageSize, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, dst_vmo.transfer_data(0, kPageSize, kPageSize - 1, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            dst_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, kPageSize - 1));

  // Verify that not having the appropriate rights on the source and destination fails.
  // 1. Src with no rights fails.
  // 2. Src with only read right fails.
  // 3. Src with only write right fails.
  // 4. Dst with no rights fails.
  zx::vmo src_no_rights;
  ASSERT_OK(
      zx_handle_duplicate(src_vmo.get(), ZX_RIGHT_NONE, src_no_rights.reset_and_get_address()));
  EXPECT_EQ(ZX_ERR_ACCESS_DENIED,
            dst_vmo.transfer_data(0, kPageSize, kPageSize, &src_no_rights, 0));
  zx::vmo src_no_write;
  ASSERT_OK(
      zx_handle_duplicate(src_vmo.get(), ZX_RIGHT_READ, src_no_write.reset_and_get_address()));
  EXPECT_EQ(ZX_ERR_ACCESS_DENIED, dst_vmo.transfer_data(0, kPageSize, kPageSize, &src_no_write, 0));
  zx::vmo src_no_read;
  ASSERT_OK(
      zx_handle_duplicate(src_vmo.get(), ZX_RIGHT_WRITE, src_no_read.reset_and_get_address()));
  EXPECT_EQ(ZX_ERR_ACCESS_DENIED, dst_vmo.transfer_data(0, kPageSize, kPageSize, &src_no_read, 0));
  zx::vmo dst_no_rights;
  ASSERT_OK(
      zx_handle_duplicate(dst_vmo.get(), ZX_RIGHT_NONE, dst_no_rights.reset_and_get_address()));
  EXPECT_EQ(ZX_ERR_ACCESS_DENIED,
            dst_no_rights.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));

  // Verify that a pager-backed source or destination VMO fails.
  zx::pager pager;
  ASSERT_OK(zx::pager::create(0, &pager));
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));
  zx::vmo pager_backed_vmo;
  ASSERT_OK(pager.create_vmo(0, port, 1, kSize, &pager_backed_vmo));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED,
            dst_vmo.transfer_data(0, kPageSize, kPageSize, &pager_backed_vmo, 0));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED,
            pager_backed_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));

  // Verify that providing an invalid range to the source VMO fails.
  EXPECT_EQ(ZX_ERR_OUT_OF_RANGE, dst_vmo.transfer_data(0, kPageSize, 6 * kPageSize, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_OUT_OF_RANGE,
            dst_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 6 * kPageSize));

  // Verify that providing an invalid range to the destination VMO fails.
  EXPECT_EQ(ZX_ERR_OUT_OF_RANGE,
            dst_vmo.transfer_data(0, kPageSize * 6, kPageSize, &src_vmo, 3 * kPageSize));

  // Verify that providing a non-cached VMO as either the destination or the source fails.
  for (uint32_t policy : {
           ZX_CACHE_POLICY_UNCACHED,
           ZX_CACHE_POLICY_UNCACHED_DEVICE,
           ZX_CACHE_POLICY_WRITE_COMBINING,
       }) {
    zx::vmo uncached_vmo;
    ASSERT_OK(zx::vmo::create(kSize, 0, &uncached_vmo));
    ASSERT_OK(uncached_vmo.set_cache_policy(policy));
    EXPECT_EQ(ZX_ERR_BAD_STATE, uncached_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));
    EXPECT_EQ(ZX_ERR_BAD_STATE, dst_vmo.transfer_data(0, kPageSize, kPageSize, &uncached_vmo, 0));
  }

  // Verify that providing a physical, contiguous, or pinned VMO as either the destination or the
  // source fails.
  zx::unowned_resource system_resource = maybe_standalone::GetSystemResource();
  if (!system_resource->is_valid()) {
    printf("System resource not available, skipping\n");
    return;
  }

  zx::result<zx::resource> result =
      maybe_standalone::GetSystemResourceWithBase(system_resource, ZX_RSRC_SYSTEM_IOMMU_BASE);
  ASSERT_OK(result.status_value());
  zx::resource iommu_resource = std::move(result.value());

  zx::result res = vmo_test::GetTestPhysVmo(kSize);
  ASSERT_OK(res.status_value());
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED,
            res.value().vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED,
            dst_vmo.transfer_data(0, kPageSize, kPageSize, &res.value().vmo, 0));

  zx::iommu iommu;
  zx::bti bti;
  zx_iommu_desc_stub_t desc;
  auto final_bti_check = vmo_test::CreateDeferredBtiCheck(bti);

  ASSERT_OK(zx::iommu::create(iommu_resource, ZX_IOMMU_TYPE_STUB, &desc, sizeof(desc), &iommu));
  bti = vmo_test::CreateNamedBti(iommu, 0, 0xdeadbeef, "VmoTestCase::TransferData");

  zx::vmo contig_vmo;
  ASSERT_OK(zx::vmo::create_contiguous(bti, kSize, 0, &contig_vmo));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, contig_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, dst_vmo.transfer_data(0, kPageSize, kPageSize, &contig_vmo, 0));

  zx::vmo pinned_vmo;
  ASSERT_OK(zx::vmo::create(kSize, 0, &pinned_vmo));
  zx_paddr_t paddrs[kPageCount];
  zx::pmt pmt;
  ASSERT_OK(bti.pin(ZX_BTI_PERM_READ, pinned_vmo, 0, kSize, paddrs, kPageCount, &pmt));
  EXPECT_EQ(ZX_ERR_BAD_STATE, pinned_vmo.transfer_data(0, kPageSize, kPageSize, &src_vmo, 0));
  EXPECT_EQ(ZX_ERR_BAD_STATE, dst_vmo.transfer_data(0, kPageSize, kPageSize, &pinned_vmo, 0));
  ASSERT_OK(pmt.unpin());
}

// This is regression testing whether the kernel is resilient to the parent of a src VMO going
// away mid transfer. The scenario its testing is where some pages are processed from the parent,
// and then the whole operation needs to block due to memory pressure. While it is blocked the
// parent is able to be closed, and then when the operation resumes there is no parent, and pages
// should be taken directly from the VMO, who now owns the pages.
TEST(VmoTransferDataTestCase, RacyDropParent) {
  const size_t kVmoSize = zx_system_get_page_size() * 1024;

  zx::vmo src_vmo;
  ASSERT_OK(zx::vmo::create(kVmoSize, 0, &src_vmo));
  for (size_t i = 0; i < kVmoSize; i += zx_system_get_page_size()) {
    uint64_t data = 42;
    EXPECT_OK(src_vmo.write(&data, i, sizeof(data)));
  }

  zx::vmo dst_vmo;
  ASSERT_OK(zx::vmo::create(kVmoSize, 0, &dst_vmo));

  zx::vmo child_vmo;
  ASSERT_OK(src_vmo.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, kVmoSize, &child_vmo));

  // Prepare the thread that will close the parent.
  std::thread close_thread([&src_vmo] {
    // This deadline is somewhat arbitrary but seems to make this test fail reliably enough when
    // handling of a parent going away mid transfer is not supported.
    zx_nanosleep(zx_deadline_after(100));
    src_vmo.reset();
  });

  // Do the transfer
  EXPECT_OK(dst_vmo.transfer_data(0, 0, kVmoSize, &child_vmo, 0));
  close_thread.join();
}

// Test that transferring data from an 'empty' (i.e. zeroed) vmo overwrites content in a hidden
// parent.
TEST(VmoTransferDataTestCase, EmptyOverwritesParentContent) {
  // Create a VMO with some non-zero content that will become the parent.
  zx::vmo dst_parent;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &dst_parent));
  uint64_t data = 42;
  EXPECT_OK(dst_parent.write(&data, 0, sizeof(data)));

  // Clone the parent into a destination. This VMO itself references the parent content via
  // copy-on-write.
  zx::vmo dst_vmo;
  ASSERT_OK(dst_parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size(), &dst_vmo));

  EXPECT_OK(dst_vmo.read(&data, 0, sizeof(data)));
  EXPECT_EQ(data, 42u);

  // Create an empty vmo, which is implicitly zero, to transfer data from.
  zx::vmo src_vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &src_vmo));

  EXPECT_OK(dst_vmo.transfer_data(0, 0, zx_system_get_page_size(), &src_vmo, 0));

  // The destination should have been zeroed and no longer see the parent content.
  EXPECT_OK(dst_vmo.read(&data, 0, sizeof(data)));
  EXPECT_EQ(data, 0u);
}

enum class PendingUnmapRaceKind {
  // Anonymous SNAPSHOT tree where src overwrites ParentContent slots via handle_add_page_result().
  kAnonOverwrite,
  // Anonymous SNAPSHOT tree where src has a gap on [0, kTargetPages) via
  // ReleaseOwnedPagesRangeLocked().
  kAnonGap,
  // Pager-backed SNAPSHOT_MODIFIED tree (R -> H -> {sib, c3, dst}) where closing sib frees H's
  // pages without acquiring page_source_lock or dst->lock().
  kPagerClone,
};

// Test that SupplyPagesLocked unmaps dst's hardware mappings before decrementing hidden ancestor
// share counts. Otherwise a concurrent sibling operation can free H's pages to the PMM while dst
// still holds live read-only PTEs pointing at them.
void RunSupplyPagesPendingUnmapUafRace(PendingUnmapRaceKind kind) {
  const size_t page_size = zx_system_get_page_size();
  const size_t words_per_page = page_size / sizeof(uint32_t);
  constexpr size_t kTargetPages = 128;
  constexpr size_t kPadPages = 4096;
  constexpr size_t kTotalPages = kTargetPages + kPadPages;
  constexpr uint32_t kSentinel = 0x11111111;
  constexpr uint32_t kSrcVal = 0x22222222;
  constexpr uint32_t kUnrelated = 0xdeadbeef;
  const uint32_t expected_after = kind == PendingUnmapRaceKind::kAnonGap ? 0u : kSrcVal;

  zx::pager pager;
  zx::port port;
  if (kind == PendingUnmapRaceKind::kPagerClone) {
    ASSERT_OK(zx::pager::create(0, &pager));
    ASSERT_OK(zx::port::create(0, &port));
  }

  for (vmo_test::TestLimiter limiter(8, zx::sec(15)); !limiter.Finished(); limiter.next()) {
    zx::vmo root, dst, sib, c3, src, unrelated;
    if (kind == PendingUnmapRaceKind::kPagerClone) {
      ASSERT_OK(pager.create_vmo(0, port, 0, kTotalPages * page_size, &root));
      {
        zx::vmo aux;
        ASSERT_OK(zx::vmo::create(kTotalPages * page_size, 0, &aux));
        ASSERT_OK(pager.supply_pages(root, 0, kTotalPages * page_size, aux, 0));
      }
      ASSERT_OK(
          root.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, kTotalPages * page_size, &dst));
      for (size_t i = 0; i <= kTargetPages; ++i) {
        vmo_test::VmoWrite(dst, kSentinel, i * page_size);
      }
      // Create c3 first at [kTargetPages, kTargetPages+1) so hidden parent H holds page
      // kTargetPages and has children [c3, dst]. Then create sib at [0, kTargetPages) so H has
      // [sib, c3, dst]: sib's right sibling is c3 (not dst), so closing sib frees H's
      // [0, kTargetPages) pages without acquiring dst->lock() or page_source_lock.
      ASSERT_OK(dst.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, kTargetPages * page_size,
                                 page_size, &c3));
      ASSERT_OK(
          dst.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, kTargetPages * page_size, &sib));
    } else {
      ASSERT_OK(zx::vmo::create(kTotalPages * page_size, 0, &dst));
      for (size_t i = 0; i < kTargetPages; ++i) {
        vmo_test::VmoWrite(dst, kSentinel, i * page_size);
      }
      ASSERT_OK(dst.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, kTargetPages * page_size, &sib));
    }

    // Pre-fault dst's read-only hardware PTEs pointing to hidden parent H's physical pages.
    vmo_test::Mapping dst_map;
    ASSERT_OK(dst_map.Init(dst, kTargetPages * page_size));
    const volatile uint32_t* dst_ptr = dst_map.ptr();
    for (size_t i = 0; i < kTargetPages; ++i) {
      ASSERT_EQ(kSentinel, dst_ptr[i * words_per_page]);
    }

    // Commit non-zero padding pages in src to widen the SupplyPagesLocked loop window.
    // For kAnonGap, leave [0, kTargetPages) empty to exercise ReleaseOwnedPagesRangeLocked().
    ASSERT_OK(zx::vmo::create(kTotalPages * page_size, 0, &src));
    {
      vmo_test::Mapping src_map;
      ASSERT_OK(src_map.Init(src, kTotalPages * page_size));
      const size_t start_page = kind == PendingUnmapRaceKind::kAnonGap ? kTargetPages : 0;
      for (size_t i = start_page; i < kTotalPages; ++i) {
        src_map.ptr()[i * words_per_page] = kSrcVal;
      }
    }

    ASSERT_OK(zx::vmo::create(kTargetPages * 2 * page_size, 0, &unrelated));

    std::atomic<bool> done{false};
    std::thread transfer_thread([&] {
      EXPECT_OK(dst.transfer_data(0, 0, kTotalPages * page_size, &src, 0));
      done.store(true, std::memory_order_release);
    });
    auto join_transfer = fit::defer([&] { transfer_thread.join(); });

    // Wait for transfer_thread to drop H's share_count (1 -> 0) on sib's range.
    while (!done.load(std::memory_order_acquire) &&
           vmo_test::VmoPopulatedBytes(sib) < kTargetPages * page_size) {
      std::this_thread::yield();
    }

    // Free H's pages while transfer_thread is still inserting the trailing pad pages.
    if (kind == PendingUnmapRaceKind::kPagerClone) {
      sib.reset();
    } else {
      ASSERT_OK(sib.op_range(ZX_VMO_OP_ZERO, 0, kTargetPages * page_size, nullptr, 0));
    }

    // Reclaim freed pages into an unrelated VMO and check for UAF reads via dst's mapping.
    for (size_t i = 0; i < kTargetPages * 2 && !done.load(std::memory_order_acquire); ++i) {
      vmo_test::VmoWrite(unrelated, kUnrelated, i * page_size);
    }
    for (size_t i = 0; i < kTargetPages; ++i) {
      const uint32_t val = dst_ptr[i * words_per_page];
      ASSERT_TRUE(val == kSentinel || val == expected_after,
                  "dst[%zu] read 0x%08x from an unrelated VMO's page mid-transfer", i, val);
    }
  }
}

TEST(VmoTransferDataTestCase, SupplyPagesPendingUnmapUafRace) {
  ASSERT_NO_FATAL_FAILURE(RunSupplyPagesPendingUnmapUafRace(PendingUnmapRaceKind::kAnonOverwrite));
}

TEST(VmoTransferDataTestCase, SupplyPagesGapPendingUnmapUafRace) {
  ASSERT_NO_FATAL_FAILURE(RunSupplyPagesPendingUnmapUafRace(PendingUnmapRaceKind::kAnonGap));
}

TEST(VmoTransferDataTestCase, SupplyPagesPagerClonePendingUnmapUafRace) {
  ASSERT_NO_FATAL_FAILURE(RunSupplyPagesPendingUnmapUafRace(PendingUnmapRaceKind::kPagerClone));
}

}  // namespace
