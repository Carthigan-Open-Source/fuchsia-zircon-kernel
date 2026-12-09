// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <assert.h>
#include <lib/fit/defer.h>
#include <lib/maybe-standalone-test/maybe-standalone.h>
#include <lib/zx/bti.h>
#include <lib/zx/iommu.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>
#include <lib/zx/stream.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <limits.h>
#include <zircon/syscalls/iommu.h>

#include <cstdint>
#include <span>
#include <vector>

#include <zxtest/zxtest.h>

#include "helpers.h"

namespace vmo_test {

bool AllSameVal(uint8_t *ptr, size_t len, uint8_t val) {
  for (size_t i = 0; i < len; i++) {
    if (ptr[i] != val) {
      return false;
    }
  }
  return true;
}

TEST(VmoZeroTestCase, UnalignedSubPage) {
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  Mapping mapping;
  EXPECT_OK(mapping.Init(vmo, zx_system_get_page_size()));
  uint8_t *ptr = mapping.bytes();

  memset(ptr, 0xff, zx_system_get_page_size());

  // zero a few words in the middle of the page.
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, 42, 91, NULL, 0));

  EXPECT_TRUE(AllSameVal(ptr, 42, 0xff));
  EXPECT_TRUE(AllSameVal(ptr + 42, 91, 0));
  EXPECT_TRUE(AllSameVal(ptr + 42 + 91, zx_system_get_page_size() - 42 - 91, 0xff));
}

TEST(VmoZeroTestCase, UnalignedCommitted) {
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &vmo));

  Mapping mapping;
  EXPECT_OK(mapping.Init(vmo, zx_system_get_page_size() * 2));
  uint8_t *ptr = mapping.bytes();

  memset(ptr, 0xff, zx_system_get_page_size() * 2);

  // zero across both page boundaries
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size() / 2, zx_system_get_page_size(),
                         NULL, 0));

  EXPECT_TRUE(AllSameVal(ptr, zx_system_get_page_size() / 2, 0xff));
  EXPECT_TRUE(AllSameVal(ptr + zx_system_get_page_size() / 2, zx_system_get_page_size(), 0));
  EXPECT_TRUE(AllSameVal(ptr + zx_system_get_page_size() + zx_system_get_page_size() / 2,
                         zx_system_get_page_size() / 2, 0xff));
}

TEST(VmoZeroTestCase, UnalignedUnCommitted) {
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &vmo));

  EXPECT_EQ(0, VmoPopulatedBytes(vmo));

  // zero across both page boundaries. As these are already known zero pages this should not reuslt
  // in any pages being committed.
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size() / 2, zx_system_get_page_size(),
                         NULL, 0));

  EXPECT_EQ(0, VmoPopulatedBytes(vmo));
}

TEST(VmoZeroTestCase, DecommitMiddle) {
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 3, 0, &vmo));

  Mapping mapping;
  EXPECT_OK(mapping.Init(vmo, zx_system_get_page_size() * 3));
  uint8_t *ptr = mapping.bytes();

  memset(ptr, 0xff, zx_system_get_page_size() * 3);
  EXPECT_EQ(zx_system_get_page_size() * 3, VmoPopulatedBytes(vmo));

  // zero across all three pages. This should decommit the middle one.
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size() / 2,
                         zx_system_get_page_size() * 2, NULL, 0));

  // Only two pages should be committed
  EXPECT_EQ(zx_system_get_page_size() * 2, VmoPopulatedBytes(vmo));
}

TEST(VmoZeroTestCase, SliceUnalignedSubPage) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 4, 0, &parent));

  // Leave parent pages 0 and 1 untouched (zero) while filling the slice's pages (parent pages 2
  // and 3). Zeroing part of a page through a slice must act on the slice's own page regardless of
  // the parent page at the same slice-relative offset.
  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize * 2, kPageSize * 2, &slice));

  Mapping mapping;
  ASSERT_OK(mapping.Init(slice, kPageSize * 2));
  uint8_t *ptr = mapping.bytes();
  memset(ptr, 0xff, kPageSize * 2);

  EXPECT_OK(slice.op_range(ZX_VMO_OP_ZERO, 0, 91, nullptr, 0));
  EXPECT_OK(slice.op_range(ZX_VMO_OP_ZERO, kPageSize + 42, 91, nullptr, 0));

  EXPECT_TRUE(AllSameVal(ptr, 91, 0));
  EXPECT_TRUE(AllSameVal(ptr + 91, kPageSize - 91, 0xff));
  EXPECT_TRUE(AllSameVal(ptr + kPageSize, 42, 0xff));
  EXPECT_TRUE(AllSameVal(ptr + kPageSize + 42, 91, 0));
  EXPECT_TRUE(AllSameVal(ptr + kPageSize + 42 + 91, kPageSize - 42 - 91, 0xff));
}

TEST(VmoZeroTestCase, SliceUnalignedCrossPage) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 6, 0, &parent));

  zx::vmo s1;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, kPageSize * 5, &s1));
  zx::vmo s2;
  ASSERT_OK(s1.create_child(ZX_VMO_CHILD_SLICE, kPageSize * 2, kPageSize * 3, &s2));

  Mapping mapping;
  ASSERT_OK(mapping.Init(s2, kPageSize * 3));
  uint8_t *ptr = mapping.bytes();
  memset(ptr, 0xff, kPageSize * 3);
  ASSERT_EQ(kPageSize * 3, VmoPopulatedBytes(parent));

  // Zero across the head partial page, full middle page, and tail partial page of the nested slice.
  EXPECT_OK(s2.op_range(ZX_VMO_OP_ZERO, kPageSize / 2, kPageSize * 2, nullptr, 0));

  // The middle page should be decommitted while head and tail pages remain committed.
  EXPECT_EQ(kPageSize * 2, VmoPopulatedBytes(parent));

  EXPECT_TRUE(AllSameVal(ptr, kPageSize / 2, 0xff));
  EXPECT_TRUE(AllSameVal(ptr + (kPageSize / 2), kPageSize * 2, 0));
  EXPECT_TRUE(AllSameVal(ptr + (kPageSize * 2) + (kPageSize / 2), kPageSize / 2, 0xff));
}

TEST(VmoZeroTestCase, SliceUnalignedUnCommitted) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 4, 0, &parent));

  // Populate parent pages 0 and 1, leaving the slice's pages (parent pages 2 and 3) uncommitted.
  const std::span fill = TestFillPages<2, 0xff>();
  ASSERT_OK(parent.write(fill.data(), 0, fill.size_bytes()));
  ASSERT_EQ(kPageSize * 2, VmoPopulatedBytes(parent));

  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize * 2, kPageSize * 2, &slice));

  // Zeroing uncommitted pages through the slice must not commit new pages even though the parent
  // pages at the same slice-relative offsets are committed and non-zero.
  EXPECT_OK(slice.op_range(ZX_VMO_OP_ZERO, kPageSize / 2, kPageSize, nullptr, 0));
  EXPECT_EQ(kPageSize * 2, VmoPopulatedBytes(parent));
}

TEST(VmoZeroTestCase, SliceUnalignedOutOfRange) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 3, 0, &parent));

  const std::span fill = TestFillPages<3, 0xff>();
  ASSERT_OK(parent.write(fill.data(), 0, fill.size_bytes()));

  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, kPageSize, &slice));
  zx::vmo empty;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, 0, &empty));

  EXPECT_STATUS(slice.op_range(ZX_VMO_OP_ZERO, kPageSize, 91, nullptr, 0), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(slice.op_range(ZX_VMO_OP_ZERO, kPageSize + 42, 91, nullptr, 0),
                ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(slice.op_range(ZX_VMO_OP_ZERO, kPageSize - 16, 32, nullptr, 0),
                ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(slice.op_range(ZX_VMO_OP_ZERO, UINT64_MAX - 91, 42, nullptr, 0),
                ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(empty.op_range(ZX_VMO_OP_ZERO, 0, 91, nullptr, 0), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(empty.op_range(ZX_VMO_OP_ZERO, 42, 91, nullptr, 0), ZX_ERR_OUT_OF_RANGE);

  // Parent pages outside the slice must remain untouched.
  std::vector<uint8_t> page(kPageSize);
  ASSERT_OK(parent.read(page.data(), 0, kPageSize));
  EXPECT_TRUE(AllSameVal(page.data(), kPageSize, 0xff));
  ASSERT_OK(parent.read(page.data(), kPageSize * 2, kPageSize));
  EXPECT_TRUE(AllSameVal(page.data(), kPageSize, 0xff));
}

TEST(VmoZeroTestCase, SliceUnalignedSetStreamSize) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 3, 0, &parent));

  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, kPageSize * 2, &slice));

  const std::span fill = TestFillPages<2, 0xff>();
  std::vector<uint8_t> buf(kPageSize * 2);

  // Shrink to an unaligned stream size while parent page 0 is untouched.
  ASSERT_OK(slice.write(fill.data(), 0, fill.size_bytes()));
  ASSERT_OK(slice.set_stream_size(100));
  ASSERT_OK(slice.read(buf.data(), 0, buf.size()));
  EXPECT_TRUE(AllSameVal(buf.data(), 100, 0xff));
  EXPECT_TRUE(AllSameVal(buf.data() + 100, (kPageSize * 2) - 100, 0));

  // Refill and grow stream size from 100 to 200; bytes from min(old, new) to VMO end must be zero.
  ASSERT_OK(slice.write(fill.data(), 0, fill.size_bytes()));
  ASSERT_OK(slice.set_stream_size(200));
  ASSERT_OK(slice.read(buf.data(), 0, buf.size()));
  EXPECT_TRUE(AllSameVal(buf.data(), 100, 0xff));
  EXPECT_TRUE(AllSameVal(buf.data() + 100, (kPageSize * 2) - 100, 0));
}

TEST(VmoZeroTestCase, SliceUnalignedStreamWrite) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::vmo parent;
  ASSERT_OK(zx::vmo::create(kPageSize * 2, 0, &parent));

  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, kPageSize, &slice));
  ASSERT_OK(slice.set_stream_size(0));

  const std::span fill = TestFillPages<1, 0xff>();
  ASSERT_OK(slice.write(fill.data(), 0, fill.size_bytes()));

  zx::stream stream;
  ASSERT_OK(zx::stream::create(ZX_STREAM_MODE_WRITE, slice, 0, &stream));

  uint8_t val = 0xaa;
  zx_iovec_t vec = {
      .buffer = &val,
      .capacity = sizeof(val),
  };
  size_t actual = 0;
  ASSERT_OK(stream.writev_at(0, 64, &vec, 1, &actual));
  ASSERT_EQ(1u, actual);

  std::vector<uint8_t> buf(kPageSize);
  ASSERT_OK(slice.read(buf.data(), 0, buf.size()));
  EXPECT_TRUE(AllSameVal(buf.data(), 64, 0));
  EXPECT_EQ(0xaa, buf[64]);
  EXPECT_TRUE(AllSameVal(buf.data() + 65, kPageSize - 65, 0xff));
}

TEST(VmoZeroTestCase, SliceUnalignedPagerZeroInterval) {
  const size_t kPageSize = zx_system_get_page_size();
  zx::pager pager;
  zx::port port;
  ASSERT_OK(zx::pager::create(0, &pager));
  ASSERT_OK(zx::port::create(0, &port));

  zx::vmo parent;
  ASSERT_OK(pager.create_vmo(0, port, 0, kPageSize * 2, &parent));

  // Create a zero interval on parent page 0 and supply non-zero content on parent page 1.
  ASSERT_OK(parent.op_range(ZX_VMO_OP_ZERO, 0, kPageSize, nullptr, 0));

  zx::vmo aux;
  ASSERT_OK(zx::vmo::create(kPageSize, 0, &aux));
  const std::span fill = TestFillPages<1, 0xff>();
  ASSERT_OK(aux.write(fill.data(), 0, fill.size_bytes()));
  ASSERT_OK(pager.supply_pages(parent, kPageSize, kPageSize, aux, 0));

  zx::vmo slice;
  ASSERT_OK(parent.create_child(ZX_VMO_CHILD_SLICE, kPageSize, kPageSize, &slice));

  // Zeroing part of the slice's supplied page must not be skipped due to the parent's zero
  // interval at offset 0.
  EXPECT_OK(slice.op_range(ZX_VMO_OP_ZERO, 42, 91, nullptr, 0));

  std::vector<uint8_t> buf(kPageSize);
  ASSERT_OK(slice.read(buf.data(), 0, buf.size()));
  EXPECT_TRUE(AllSameVal(buf.data(), 42, 0xff));
  EXPECT_TRUE(AllSameVal(buf.data() + 42, 91, 0));
  EXPECT_TRUE(AllSameVal(buf.data() + 42 + 91, kPageSize - 42 - 91, 0xff));
}

TEST(VmoZeroTestCase, Contiguous) {
  zx::unowned_resource system_resource = maybe_standalone::GetSystemResource();
  if (!system_resource->is_valid()) {
    printf("System resource not available, skipping\n");
    return;
  }

  zx::result<zx::resource> result =
      maybe_standalone::GetSystemResourceWithBase(system_resource, ZX_RSRC_SYSTEM_IOMMU_BASE);
  ASSERT_OK(result.status_value());
  zx::resource iommu_resource = std::move(result.value());

  zx::iommu iommu;
  zx::bti bti;
  auto final_bti_check = vmo_test::CreateDeferredBtiCheck(bti);

  zx_iommu_desc_stub_t desc;
  EXPECT_OK(zx::iommu::create(iommu_resource, ZX_IOMMU_TYPE_STUB, &desc, sizeof(desc), &iommu));
  bti = vmo_test::CreateNamedBti(iommu, 0, 0xdeadbeef, "VmoZero Contiguous");

  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create_contiguous(bti, zx_system_get_page_size() * 2, 0, &vmo));
  EXPECT_EQ(zx_system_get_page_size() * 2, VmoPopulatedBytes(vmo));

  // Pin momentarily to retrieve the physical address
  zx_paddr_t phys_addr;
  {
    zx::pmt pmt;
    EXPECT_OK(bti.pin(ZX_BTI_PERM_WRITE | ZX_BTI_CONTIGUOUS, vmo, 0, zx_system_get_page_size() * 2,
                      &phys_addr, 1, &pmt));
    pmt.unpin();
  }

  Mapping mapping;
  EXPECT_OK(mapping.Init(vmo, zx_system_get_page_size() * 2));
  uint8_t *ptr = mapping.bytes();
  memset(ptr, 0xff, zx_system_get_page_size() * 2);

  // Zero a page. should not cause decommit as our VMO must remain contiguous.
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), NULL, 0));
  EXPECT_EQ(zx_system_get_page_size() * 2, VmoPopulatedBytes(vmo));

  EXPECT_TRUE(AllSameVal(ptr, zx_system_get_page_size(), 0));
  EXPECT_TRUE(AllSameVal(ptr + zx_system_get_page_size(), zx_system_get_page_size(), 0xff));

  // Pin again to make sure physical contiguity was preserved.
  zx_paddr_t phys_addr2;
  {
    zx::pmt pmt;
    EXPECT_OK(bti.pin(ZX_BTI_PERM_WRITE | ZX_BTI_CONTIGUOUS, vmo, 0, zx_system_get_page_size() * 2,
                      &phys_addr2, 1, &pmt));
    pmt.unpin();
  }
  EXPECT_EQ(phys_addr, phys_addr2);
}

TEST(VmoZeroTestCase, ContentInParentAndChild) {
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  zx::vmo child;
  // Create a child of both pages, and then just fork the first 1
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 2, &child));
  VmoWrite(child, 2, 0);

  // As page 2 is still CoW with the parent page 1 cannot be decommitted as it would then see old
  // parent data.
  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), NULL, 0));

  VmoCheck(child, 0, 0);
}

TEST(VmoZeroTestCase, EmptyCowChildren) {
  // Create a parent VMO and commit the first page by writing to it.
  //
  // Expected attribution:
  //  Page 0 shared 1 time
  //  Page 1 shared 0 times (zero page in parent)
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  // Create a SNAPSHOT child.
  //
  // Parent and child share attribution now.
  // Expected attribution:
  //  Page 0 shared 2 times (both)
  //  Page 1 shared 0 times (zero page in both)
  zx::vmo child;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 2, &child));
  VmoCheck(child, 1, 0);  // Validate child contents.
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child));

  // Zero the child.
  //
  // Should not change total pages committed, but the child now sees the zero page.
  // Expected attribution:
  //  Page 0 shared 1 time (parent, zero page in child)
  //  Page 1 shared 0 times (zero page in both)
  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), nullptr, 0));
  VmoCheck(child, 0, 0);
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(0, VmoPopulatedBytes(child));

  // Now zero the parent.
  //
  // Parent now also sees the zero page, dropping committed.
  // Expected attribution:
  //  Page 0 shared 0 times (zero page in both)
  //  Page 1 shared 0 times (zero page in both)
  EXPECT_OK(parent.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), nullptr, 0));
  VmoCheck(parent, 0, 0);
  EXPECT_EQ(0, VmoPopulatedBytes(parent));
  EXPECT_EQ(0, VmoPopulatedBytes(child));
}

TEST(VmoZeroTestCase, MergeZeroChildren) {
  // Create a parent VMO and commit the first page by writing to it.
  //
  // Expected attribution:
  //  Page 0 shared 1 time
  //  Page 1 shared 0 times (zero page in parent)
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  // Create a SNAPSHOT child.
  //
  // Parent and child share attribution now.
  // Expected attribution:
  //  Page 0 shared 2 times (both)
  //  Page 1 shared 0 times (zero page in both)
  zx::vmo child;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size(), &child));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child));

  // Zero the parent.
  //
  // Committed page should move to the child and the parent sees the zero page.
  // Expected attribution:
  //  Page 0 shared 1 time (child, zero page in parent)
  //  Page 1 shared 0 times (zero page in both)
  EXPECT_OK(parent.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), nullptr, 0));
  EXPECT_EQ(0, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));

  // Close the child. Other parts of the system may temporarily keep the child alive,
  // so we must poll until it has closed.
  //
  // Page should cease being committed and not move to the parent.
  // Expected attribution:
  //  Page 0 shared 0 times (zero page in parent)
  //  Page 1 shared 0 times (zero page in parent)
  child.reset();
  ASSERT_TRUE(PollVmoPopulatedBytes(parent, 0));
}

// Tests that after merging a child with its hidden parent that child pages are correctly preserved
// and do not get replaced by hidden parents pages.
TEST(VmoZeroTestCase, AllocateAfterMerge) {
  // Create a parent VMO and commit pages by writing to them.
  //
  // Expected attribution:
  //  Page 0 shared 1 time
  //  Page 1 shared 1 time
  zx::vmo parent;
  InitPageTaggedVmo(2, &parent);

  // Create a SNAPSHOT child.
  //
  // Parent and child share attribution now.
  // Expected attribution:
  //  Page 0 shared 2 times (both)
  //  Page 1 shared 2 times (both)
  zx::vmo child;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 2, &child));
  VmoCheck(child, 1, 0);
  VmoCheck(child, 2, zx_system_get_page_size());
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));

  // Zero first page of the child.
  //
  // This doesn't change number of pages committed as the parent is still using it.
  // Expected attribution:
  //  Page 0 shared 1 times (parent, zero page in child)
  //  Page 1 shared 2 times (both)
  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), nullptr, 0));
  EXPECT_EQ(3 * zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child));

  // Close the parent to make the merge happen. Other parts of the system may temporarily
  // keep the child alive, so we must poll until it has closed.
  //
  // Child should still see the zero page for page #0, and only have page #1 attributed.
  // Expected attribution:
  //  Page 0 shared 0 times (zero page in child)
  //  Page 1 shared 1 times (child)
  parent.reset();
  ASSERT_TRUE(PollVmoPopulatedBytes(child, zx_system_get_page_size()));
  VmoCheck(child, 0, 0);
  VmoCheck(child, 2, zx_system_get_page_size());
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));

  // Write to a different byte in child's zero page to ensure we can't uncover parent's old data.
  // Expected attribution:
  //  Page 0 shared 1 times (child)
  //  Page 1 shared 1 times (child)
  VmoWrite(child, 1, 64);
  VmoCheck(child, 0, 0);
  EXPECT_EQ(2 * zx_system_get_page_size(), VmoPopulatedBytes(child));
}

// Similar to AllocateAfterMerge, but with multiple children and more complex sharing.
TEST(VmoZeroTestCase, AllocateAfterMergeMultipleChildren) {
  // Create a parent VMO and commit pages by writing to them.
  //
  // Expected attribution:
  //  Page 0 shared 1 time
  //  Page 1 shared 1 time
  //  Page 2 shared 1 time
  zx::vmo parent;
  InitPageTaggedVmo(3, &parent);

  // Create a SNAPSHOT child.
  //
  // Parent and child share attribution now.
  // Expected attribution:
  //  Page 0 shared 2 times (both)
  //  Page 1 shared 2 times (both)
  //  Page 2 shared 2 times (both)
  zx::vmo child1;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 3, &child1));
  EXPECT_EQ(3 * zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(3 * zx_system_get_page_size() / 2, VmoPopulatedBytes(child1));

  // Zero a page in the parent before creating the next child.
  //
  // This migrates the committed page to the first child.  The common hidden parent sees the zero
  // page. Expected attribution:
  //  Page 0 shared 1 times (child1, zero page in parent)
  //  Page 1 shared 2 times (both)
  //  Page 2 shared 2 times (both)
  EXPECT_OK(parent.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), nullptr, 0));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(2 * zx_system_get_page_size(), VmoPopulatedBytes(child1));

  // Create another SNAPSHOT child.
  //
  // All share attribution now.
  // Expected attribution:
  //  Page 0 shared 1 times (child1, zero page in others)
  //  Page 1 shared 3 times (all)
  //  Page 2 shared 3 times (all)
  zx::vmo child2;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 3, &child2));
  EXPECT_EQ(2 * zx_system_get_page_size() / 3, VmoPopulatedBytes(parent));
  EXPECT_EQ(5 * zx_system_get_page_size() / 3, VmoPopulatedBytes(child1));
  EXPECT_EQ(2 * zx_system_get_page_size() / 3, VmoPopulatedBytes(child2));

  // Zero the middle page of child1.
  //
  // Child1 now sees the zero page here instead of sharing with the others.
  // This leaves the number of comitted pages the same.
  // Expected attribution:
  //  Page 0 shared 1 times (child1, zero page in others)
  //  Page 1 shared 2 times (parent and child2, zero page in child1)
  //  Page 2 shared 3 times (all)
  EXPECT_OK(child1.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size(), zx_system_get_page_size(),
                            nullptr, 0));
  EXPECT_EQ(5 * zx_system_get_page_size() / 6, VmoPopulatedBytes(parent));
  EXPECT_EQ(4 * zx_system_get_page_size() / 3, VmoPopulatedBytes(child1));
  EXPECT_EQ(5 * zx_system_get_page_size() / 6, VmoPopulatedBytes(child2));

  // Validate page states.
  VmoCheck(parent, 0, 0);
  VmoCheck(parent, 2, zx_system_get_page_size());
  VmoCheck(parent, 3, zx_system_get_page_size() * 2);
  VmoCheck(child1, 1, 0);
  VmoCheck(child1, 0, zx_system_get_page_size());
  VmoCheck(child1, 3, zx_system_get_page_size() * 2);
  VmoCheck(child2, 0, 0);
  VmoCheck(child2, 2, zx_system_get_page_size());
  VmoCheck(child2, 3, zx_system_get_page_size() * 2);

  // Close the first child.
  //
  // Child1's zero page should be discarded and not overwrite the forked version,
  // and the page we zeroed in the parent should also not get overridden.
  // In other words, parent and child2 should be unaffected.
  // Expected attribution:
  //  Page 0 shared 0 times (zero page in all remaining)
  //  Page 1 shared 2 times (all remaining)
  //  Page 2 shared 2 times (all remaining)
  child1.reset();
  VmoCheck(parent, 0, 0);
  VmoCheck(parent, 2, zx_system_get_page_size());
  VmoCheck(parent, 3, zx_system_get_page_size() * 2);
  VmoCheck(child2, 0, 0);
  VmoCheck(child2, 2, zx_system_get_page_size());
  VmoCheck(child2, 3, zx_system_get_page_size() * 2);
  // The reset of child1 may be ongoing due to another part of the system temporarily holding a
  // reference, so poll the committed bytes individually until we know things are stable before
  // continuing.
  EXPECT_TRUE(PollVmoPopulatedBytes(parent, zx_system_get_page_size()));
  EXPECT_TRUE(PollVmoPopulatedBytes(child2, zx_system_get_page_size()));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child2));

  // Write to a different byte in parent's zero page to ensure we can't uncover child1's old data.
  // Expected attribution:
  //  Page 0 shared 1 times (parent)
  //  Page 1 shared 2 times (both)
  //  Page 2 shared 2 times (both)
  VmoWrite(parent, 1, 64);
  VmoCheck(parent, 0, 0);
  EXPECT_EQ(2 * zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child2));

  // Fork the middle page that child1 zeroed and ensure we CoW the correct underlying page.
  // Expected attribution:
  //  Page 0 shared 1 times (parent)
  //  Page 1 shared 0 times (parent and child2 have unique copies)
  //  Page 2 shared 2 times (both)
  VmoWrite(child2, 5, zx_system_get_page_size() + 64);
  VmoCheck(child2, 2, zx_system_get_page_size());
  VmoCheck(parent, 0, zx_system_get_page_size() + 64);
  VmoCheck(parent, 2, zx_system_get_page_size());
  EXPECT_EQ(5 * zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(3 * zx_system_get_page_size() / 2, VmoPopulatedBytes(child2));
}

TEST(VmoZeroTestCase, WriteCowParent) {
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  zx::vmo child;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 2, &child));

  // Parent should have the page currently attributed to it.
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child));

  // Write to the parent to perform a COW copy.
  VmoCheck(parent, 1, 0);
  VmoWrite(parent, 2, 0);

  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));

  // Zero the child. This should decommit the child page.
  VmoCheck(child, 1, 0);
  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), NULL, 0));
  VmoCheck(child, 0, 0);
  VmoCheck(parent, 2, 0);
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(0, VmoPopulatedBytes(child));

  // Close the parent. No pages should get merged.
  parent.reset();
  VmoCheck(child, 0, 0);
  ASSERT_TRUE(PollVmoPopulatedBytes(child, 0));

  // Write to a different byte in child's zero page to ensure we can't uncover parent's old data.
  // Expected attribution:
  //  Page 0 shared 1 times (child)
  //  Page 1 shared 1 times (child)
  VmoWrite(child, 1, 64);
  VmoCheck(child, 0, 0);
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));
}

TEST(VmoZeroTestCase, ChildZeroThenWrite) {
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  zx::vmo child;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 2, &child));

  // Parent should have the page currently attributed to it.
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child));

  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), NULL, 0));

  // Page attribution should be unchanged.
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(0, VmoPopulatedBytes(child));

  // Write to the child, should cause a new page allocation.
  VmoWrite(child, 1, 0);

  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size(), VmoPopulatedBytes(child));

  // Reset the parent. The two committed pages should be different, and the parents page should be
  // dropped.
  parent.reset();
  ASSERT_TRUE(PollVmoPopulatedBytes(child, zx_system_get_page_size()));
}

TEST(VmoZeroTestCase, Nested) {
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &parent));
  VmoWrite(parent, 1, 0);

  // Create two children.
  zx::vmo child1, child2;
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size(), &child1));
  EXPECT_OK(parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size(), &child2));

  // Should have 1 page total attributed to the parent.
  EXPECT_EQ(zx_system_get_page_size() / 3, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 3, VmoPopulatedBytes(child1));
  EXPECT_EQ(zx_system_get_page_size() / 3, VmoPopulatedBytes(child2));

  // Zero the parent, this will insert a zero page into the parent and only the 2 children
  // will be able to see the forked page.
  EXPECT_OK(parent.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size(), NULL, 0));

  EXPECT_EQ(0, VmoPopulatedBytes(parent));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child1));
  EXPECT_EQ(zx_system_get_page_size() / 2, VmoPopulatedBytes(child2));
}

TEST(VmoZeroTestCase, ZeroLengths) {
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, 0, 0, NULL, 0));
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, 10, 0, NULL, 0));
  EXPECT_OK(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size(), 0, NULL, 0));
  EXPECT_STATUS(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size() + 1, 0, nullptr, 0),
                ZX_ERR_OUT_OF_RANGE);
}

// Test that the traversal to a hidden parent with no content correctly handles
// the inability to fall back to its pager-backed parent.
//
// This is a regression test for https://fxbug.dev/458734268.
TEST(VmoZeroTestcase, ZeroHiddenNoContent) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  zx::pager pager;
  ASSERT_OK(zx::pager::create(0, &pager));

  zx::vmo pager_vmo;
  ASSERT_OK(pager.create_vmo(0, port, 0, 1 * zx_system_get_page_size(), &pager_vmo));

  zx::vmo a;
  ASSERT_OK(
      pager_vmo.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, 2 * zx_system_get_page_size(), &a));

  zx::vmo b;
  ASSERT_OK(a.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, 2 * zx_system_get_page_size(), &b));

  EXPECT_OK(b.op_range(ZX_VMO_OP_ZERO, 0, 2 * zx_system_get_page_size(), nullptr, 0));
}

// Test that we handle free pages correctly when both decomitting and allocating new pages in a
// single zero operation.
TEST(VmoZeroTestcase, ZeroFreesAndAllocates) {
  zx::vmo parent;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 3, 0, &parent));

  // Commit the second page with non-zero data so that we have to fork it later.
  VmoWrite(parent, 1, zx_system_get_page_size());

  // Create two levels of children so we are forced to fork a page when inserting a marker later.
  zx::vmo intermediate;
  EXPECT_OK(
      parent.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 3, &intermediate));
  zx::vmo child;
  EXPECT_OK(
      intermediate.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 3, &child));

  // Commit the first page in the child so we have something to decommit later.
  VmoWrite(child, 1, 0);

  // Now zero the child. The first page gets decommitted, and potentially used to fulfill the page
  // allocation involved in forking the second page into the intermediate.
  EXPECT_OK(child.op_range(ZX_VMO_OP_ZERO, 0, zx_system_get_page_size() * 2, NULL, 0));
}

// Tests that if a hidden parent ends up with markers then when its children perform resize
// operations markers that are still visible to the sibling are not removed from the parent.
TEST(VmoZeroTestCase, ResizeOverHiddenMarkers) {
  zx::vmo vmo;

  ASSERT_OK(zx::vmo::create(zx_system_get_page_size() * 4, ZX_VMO_RESIZABLE, &vmo));

  // Commit the second last page with non-zero data so we can place a marker over it in a child
  // later.
  VmoWrite(vmo, 1, zx_system_get_page_size() * 2);

  // Create an intermediate hidden parent, this ensures that when the child is resized the pages in
  // the range cannot simply be freed, as there is still a child of the root that needs them.
  zx::vmo intermediate;
  ASSERT_OK(
      vmo.create_child(ZX_VMO_CHILD_SNAPSHOT, 0, zx_system_get_page_size() * 4, &intermediate));

  // Now zero that second last page slot. As our parent has a page here a marker has to get inserted
  // to prevent seeing back to the parent. We explicitly do not zero the first or last page as in
  // those cases the parent limits could be updated instead.
  ASSERT_OK(vmo.op_range(ZX_VMO_OP_ZERO, zx_system_get_page_size() * 2, zx_system_get_page_size(),
                         nullptr, 0));

  // Create a sibling over this zero page.
  zx::vmo sibling;
  ASSERT_OK(vmo.create_child(ZX_VMO_CHILD_SNAPSHOT, zx_system_get_page_size() * 2,
                             zx_system_get_page_size(), &sibling));

  // The sibling should see the zeros.
  ASSERT_NO_FATAL_FAILURE(VmoCheck(sibling, 0, 0));

  // Finally resize the VMO such that only our sibling sees the range in the parent that contains
  // that zero marker. In doing this resize the marker should not be freed.
  ASSERT_OK(vmo.set_size(zx_system_get_page_size()));

  // Check that the sibling still correctly sees zero.
  ASSERT_NO_FATAL_FAILURE(VmoCheck(sibling, 0, 0));

  // Writing to the sibling should commit a fresh zero page due to the marker, and should not
  // attempt to refork the page from the root.
  VmoWrite(sibling, 1, 0);
}

namespace {

// Helper for testing that merging hidden parent H1 into hidden child H2 (holding Marker(1)) never
// overwrites H2's marker or leaves a stale Marker(0) in H1 after `detach_s1(s1)` causes s1 to stop
// referencing H1's zero marker.
template <typename DetachFn>
void TestHiddenMergeStaleZeroMarkerUaf(DetachFn detach_s1) {
  const size_t page_size = zx_system_get_page_size();
  constexpr uint32_t kRoot = 0x99999999;
  constexpr uint32_t kSentinel = 0x11223344;
  constexpr uint32_t kChild = 0x55555555;
  constexpr uint32_t kUnrelated = 0xdeadbeef;

  zx::pager pager;
  zx::port port;
  zx::vmo root, aux, s0, s1, c1, c2, unrelated;
  ASSERT_OK(zx::pager::create(0, &pager));
  ASSERT_OK(zx::port::create(0, &port));
  ASSERT_OK(pager.create_vmo(0, port, 0, page_size, &root));
  ASSERT_OK(zx::vmo::create(page_size, 0, &aux));
  VmoWrite(aux, kRoot);
  ASSERT_OK(pager.supply_pages(root, 0, page_size, aux, 0));

  ASSERT_OK(root.create_child(ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE, 0, page_size, &s0));
  VmoWrite(s0, kSentinel);
  ASSERT_OK(s0.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, page_size, &s1));

  Mapping s0_map;
  ASSERT_OK(s0_map.Init(s0, page_size));
  const volatile uint32_t *s0_ptr = s0_map.ptr();
  ASSERT_EQ(kSentinel, *s0_ptr);

  // Drop s1's share on s0's page and build H2(Marker(1)) -> {c1, c2}.
  ASSERT_OK(s1.op_range(ZX_VMO_OP_ZERO, 0, page_size, nullptr, 0));
  ASSERT_OK(s1.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, page_size, &c1));
  VmoWrite(c1, kSentinel);
  ASSERT_OK(c1.op_range(ZX_VMO_OP_ZERO, 0, page_size, nullptr, 0));
  ASSERT_OK(c1.create_child(ZX_VMO_CHILD_SNAPSHOT_MODIFIED, 0, page_size, &c2));

  // Cause s1 to stop referencing H1's zero marker, then close s1 to merge H1 into H2.
  ASSERT_NO_FATAL_FAILURE(detach_s1(s1, page_size));
  s1.reset();

  // Write c1 to fork H2's marker; capture c2 leak, live PTE alias, and s0.read() fallthrough.
  VmoWrite(c1, kSentinel);
  const uint32_t c2_val = VmoRead(c2);
  VmoWrite(c2, kChild);
  const uint32_t aliased = *s0_ptr;
  const uint32_t s0_val = VmoRead(s0);
  c2.reset();

  // Reclaim the freed page via an unrelated VMO (256 pages covers the 64-page cache + refill).
  constexpr size_t kUnrelatedPages = 256;
  ASSERT_OK(zx::vmo::create(kUnrelatedPages * page_size, 0, &unrelated));
  for (size_t i = 0; i < kUnrelatedPages && *s0_ptr != kUnrelated; ++i) {
    VmoWrite(unrelated, kUnrelated, i * page_size);
  }
  const uint32_t observed = *s0_ptr;

  EXPECT_EQ(0u, c2_val, "c2 leaked 0x%08x", c2_val);
  EXPECT_EQ(kSentinel, aliased, "s0 map mutated to 0x%08x", aliased);
  EXPECT_EQ(kSentinel, s0_val, "s0.read returned 0x%08x", s0_val);
  ASSERT_EQ(kSentinel, observed, "s0 map read 0x%08x after unrelated VMO write", observed);
}

}  // namespace

TEST(VmoZeroTestCase, HiddenMergeStaleZeroMarkerUaf) {
  TestHiddenMergeStaleZeroMarkerUaf([](zx::vmo &s1, size_t page_size) {
    ASSERT_OK(s1.op_range(ZX_VMO_OP_ZERO, 0, page_size, nullptr, 0));
  });
}

TEST(VmoZeroTestCase, HiddenMergeCommitStaleZeroMarkerUaf) {
  TestHiddenMergeStaleZeroMarkerUaf([](zx::vmo &s1, size_t page_size) {
    ASSERT_OK(s1.op_range(ZX_VMO_OP_COMMIT, 0, page_size, nullptr, 0));
  });
}

TEST(VmoZeroTestCase, HiddenMergeTransferDataStaleZeroMarkerUaf) {
  TestHiddenMergeStaleZeroMarkerUaf([](zx::vmo &s1, size_t page_size) {
    zx::vmo src;
    ASSERT_OK(zx::vmo::create(page_size, 0, &src));
    VmoWrite(src, 0xabcdef01);
    ASSERT_OK(s1.transfer_data(0, 0, page_size, &src, 0));
  });
}

TEST(VmoZeroTestCase, Uncached) {
  const size_t kPageSize = zx_system_get_page_size();
  const std::span fill = TestFillPages<2, 0xff>();

  for (uint32_t policy : {
           ZX_CACHE_POLICY_UNCACHED,
           ZX_CACHE_POLICY_UNCACHED_DEVICE,
           ZX_CACHE_POLICY_WRITE_COMBINING,
       }) {
    zx::vmo uncommitted;
    ASSERT_OK(zx::vmo::create(kPageSize * 2, 0, &uncommitted));
    ASSERT_OK(uncommitted.set_cache_policy(policy));
    EXPECT_STATUS(uncommitted.op_range(ZX_VMO_OP_ZERO, 0, 0, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(uncommitted.op_range(ZX_VMO_OP_ZERO, 0, 16, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(uncommitted.op_range(ZX_VMO_OP_ZERO, 0, kPageSize, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(uncommitted.op_range(ZX_VMO_OP_ZERO, 0, kPageSize + 16, nullptr, 0),
                  ZX_ERR_BAD_STATE);
    EXPECT_EQ(0u, VmoPopulatedBytes(uncommitted));

    zx::vmo committed;
    ASSERT_OK(zx::vmo::create(kPageSize * 2, 0, &committed));
    ASSERT_OK(committed.write(fill.data(), 0, fill.size_bytes()));
    ASSERT_EQ(kPageSize * 2, VmoPopulatedBytes(committed));
    ASSERT_OK(committed.set_cache_policy(policy));
    EXPECT_STATUS(committed.op_range(ZX_VMO_OP_ZERO, 0, 0, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(committed.op_range(ZX_VMO_OP_ZERO, 0, 16, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(committed.op_range(ZX_VMO_OP_ZERO, 0, kPageSize, nullptr, 0), ZX_ERR_BAD_STATE);
    EXPECT_STATUS(committed.op_range(ZX_VMO_OP_ZERO, 0, kPageSize + 16, nullptr, 0),
                  ZX_ERR_BAD_STATE);
    EXPECT_EQ(kPageSize * 2, VmoPopulatedBytes(committed));
  }
}

}  // namespace vmo_test
