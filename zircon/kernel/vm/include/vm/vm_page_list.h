// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_

#include <align.h>
#include <bits.h>
#include <lib/btree.h>
#include <lib/fit/function.h>
#include <lib/page/size.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <fbl/canary.h>
#include <fbl/intrusive_wavl_tree.h>
#include <fbl/macros.h>
#include <ktl/algorithm.h>
#include <ktl/unique_ptr.h>
#include <vm/page.h>
#include <vm/pmm.h>
#include <vm/vm_constants.h>

class VmPageList;

// RAII helper for representing content in a page list node. This supports being in one of five
// states
//  * Empty       - Contains nothing.
//  * Page p      - Contains a vm_page 'p'. This 'p' is considered owned by this wrapper and
//                  ownership must be transferred out before destruction.
//  * Reference r - Contains a reference 'r' to some content. This 'r' is considered owned by this
//                  wrapper and ownership must be transferred out before destruction.
//  * Marker      - Indicates that whilst not a page, it is also not empty. Markers can be used to
//                  separate the distinction between "there's no page because we've deduped to the
//                  zero page" (a `Marker` is inserted) and "there's no page because our parent
//                  contains the content" (which is represented as `Empty`).
//  * Interval    - Indicates that this page is part of a sparse page interval. An interval will
//                  have a Start sentinel, and an End sentinel, and all offsets that lie between the
//                  two will be empty. If the interval spans a single page, it will be represented
//                  as a Slot sentinel, which is conceptually the same as both a Start and an End
//                  sentinel.
//  * ParentContent - Indicates that there might be content for this slot, but the page list in the
//                    parent must be checked for it. The different between `Empty`, which can also
//                    indicate that the parent must be searched, and `ParentContent` is up to the
//                    specific VMO.
//
// There are certain invariants that the page list tries to maintain at all times. It might not
// always be possible to enforce these as the checks involved might be expensive, however it is
// important that any code that manipulates the page list abide by them, primarily to keep the
// memory occupied by the page list nodes in check.
// 1. Page list nodes cannot be completely empty i.e. they must contain at least one non-empty slot.
// 2. Any intervals in the page list should span a maximal range. In other words, there should not
// be consecutive intervals in the page list which it would have been possible to represent with a
// single interval instead.
class VmPageOrMarker {
 public:
  // A PageType that otherwise holds a null pointer is considered to be Empty.
  VmPageOrMarker() : raw_(kPageType) {}
  ~VmPageOrMarker() { DEBUG_ASSERT(!IsPageOrRef()); }
  VmPageOrMarker(VmPageOrMarker&& other) noexcept : raw_(other.Release()) {}
  VmPageOrMarker(const VmPageOrMarker&) = delete;
  VmPageOrMarker& operator=(const VmPageOrMarker&) = delete;

  // Minimal wrapper around a uint32_t to provide stronger typing in code to prevent accidental
  // mixing of references and other values.
  // Provides a way to query the required alignment of the references and does debug enforcement of
  // this.
  class ReferenceValue {
   public:
    // kAlignBits represents the number of low bits in a reference that must be zero so they can be
    // used for internal metadata. This is declared here for convenience, and is asserted to be in
    // sync with the private VmPageOrMarker::kTypeBits.
    static constexpr int kAlignBits = 3;

    explicit constexpr ReferenceValue(uint32_t raw) : value_(raw) {
      DEBUG_ASSERT((value_ & BIT_MASK32(kAlignBits)) == 0);
    }

    uint32_t value() const { return value_; }

   private:
    uint32_t value_;
  };

  // Returns a reference to the underlying vm_page*. Is only valid to call if `IsPage` is true.
  vm_page* Page() const {
    DEBUG_ASSERT(IsPage());
    // Do not need to mask any bits out of raw_, since Page has 0's for the type anyway.
    static_assert(kPageType == 0);
    return Pmm::Node().IndexToPage(raw_);
  }

  ReferenceValue Reference() const {
    DEBUG_ASSERT(IsReference());
    return ReferenceValue(raw_ & ~BIT_MASK32(ReferenceValue::kAlignBits));
  }

  uint32_t GetMarkerShareCount() const {
    DEBUG_ASSERT(IsMarker());
    return raw_ >> kMarkerShareCountShift;
  }

  bool IsPage() const { return !IsEmpty() && (GetType() == kPageType); }
  bool IsMarker() const { return GetType() == kZeroMarkerType; }
  bool IsEmpty() const {
    // A PageType that otherwise holds a null pointer is considered to be Empty.
    return raw_ == kPageType;
  }
  bool IsReference() const { return GetType() == kReferenceType; }
  bool IsPageOrRef() const { return IsPage() || IsReference(); }
  bool IsInterval() const { return GetType() == kIntervalType; }
  bool IsParentContent() const { return GetType() == kParentContentType; }

  VmPageOrMarker& operator=(VmPageOrMarker&& other) noexcept {
    // Forbid overriding content, as that would leak it.
    DEBUG_ASSERT(!IsPageOrRef());
    raw_ = other.Release();
    return *this;
  }

  bool operator==(const VmPageOrMarker& other) const { return raw_ == other.raw_; }

  bool operator!=(const VmPageOrMarker& other) const { return raw_ != other.raw_; }

  // Interval type full bit allocation, from LSB to MSB:
  // Type: 2b = 11 | SentinelType: 2b | IntervalType: 2b | DirtyState: 2b | Length: 24b
  // note: Length is only valid when the DirtyState is Dirty.

  // Sentinel types that are used to represent a sparse page interval.
  enum class SentinelType : uint32_t {
    // Represents a single page interval.
    Slot = 0,
    // The first page of a multi-page interval.
    Start,
    // The last page of a multi-page interval.
    End,
    NumSentinels,
  };

  // Getters and setters for the interval type.
  bool IsIntervalStart() const {
    return IsInterval() && GetIntervalSentinel() == SentinelType::Start;
  }
  bool IsIntervalEnd() const { return IsInterval() && GetIntervalSentinel() == SentinelType::End; }
  bool IsIntervalSlot() const {
    return IsInterval() && GetIntervalSentinel() == SentinelType::Slot;
  }

 private:
  explicit VmPageOrMarker(uint32_t raw) : raw_(raw) {}

  // The low 3 bits of raw_ are reserved to represent the type, any other data has to fit into
  // the remaining high bits. Note that there is no explicit Empty type, rather a PageType with a
  // zero pointer is used to represent Empty.
  static constexpr uint32_t kTypeBits = 3;
  static constexpr uint32_t kPageType = 0b000;
  static constexpr uint32_t kZeroMarkerType = 0b001;
  static constexpr uint32_t kReferenceType = 0b010;
  static constexpr uint32_t kIntervalType = 0b011;
  static constexpr uint32_t kParentContentType = 0b100;

  static constexpr uint32_t kMarkerShareCountShift = kTypeBits;
  static_assert(kMarkerShareCountShift == kVmPageListTypeBits);

  // Ensure the reference values have alignment such the type bits can be set without overlapping
  // actual ref being stored. Unlike the page type, which does not allow the 0 value to be stored, a
  // ref value of 0 is valid and may be stored.
  static_assert(ReferenceValue::kAlignBits == kTypeBits);

  // In addition to storing the type for an interval, we also need to track the type of interval
  // sentinel: the start, the end, or a single slot marker.
  static constexpr int kIntervalSentinelBits = 2;
  static_assert(static_cast<int>(SentinelType::NumSentinels) <= (1 << kIntervalSentinelBits));
  static constexpr int kIntervalSentinelShift = kTypeBits;
  SentinelType GetIntervalSentinel() const {
    return static_cast<SentinelType>(
        (raw_ & (BIT_MASK(kIntervalSentinelBits) << kIntervalSentinelShift)) >>
        kIntervalSentinelShift);
  }
  uint32_t GetType() const { return raw_ & BIT_MASK(kTypeBits); }

  uint32_t Release() {
    const uint32_t p = raw_;
    raw_ = 0;
    return p;
  }

  uint32_t raw_;

  static_assert(kTypeBits == kVmPageListTypeBits);
  static_assert(kPageType == kVmPageListPageType);
  static_assert(kReferenceType == kVmPageListReferenceType);
  static_assert(kZeroMarkerType == kVmPageListZeroMarkerType);
  static_assert(kIntervalType == kVmPageListIntervalType);
  static_assert(kParentContentType == kVmPageListParentContentType);
};

class VmPageListNode;
// Deletes VmPageListNode's allocated from VmPageListNode::Create. Must not be used with nodes
// created any other way.
struct VmPageListNodeDeleter {
  void operator()(VmPageListNode*);
};

// VmPlnOwner wraps VmPageListNode in a unique_ptr that has single ownership and deletes it using
// VmPageListNodeDeleter when it goes out of scope.
using VmPlnOwner = ktl::unique_ptr<VmPageListNode, VmPageListNodeDeleter>;
class VmPageListNode final {
 public:
  VmPageListNode() = default;
  ~VmPageListNode();

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmPageListNode);

  static constexpr size_t kPageFanOut = kVmPageListFanOut;

  // Creates a new VmPageListNode. Must be deleted using the specified deleter.
  static VmPlnOwner Create();

  static uint64_t end_offset(uint64_t base_offset) {
    DEBUG_ASSERT(NodeOffset(base_offset) == base_offset);
    const uint64_t end = base_offset + (kPageFanOut * kPageSize);
    // By construction the node cannot overflow, but the compiler does not know this. By explicitly
    // telling it some checks can be avoided as the compiler does not have to consider the case
    // where end wrapped.
    if (end <= base_offset) {
      __builtin_unreachable();
    }
    return end;
  }

  // for every page or marker in the node call the passed in function.
  template <typename PTR_TYPE, typename F>
  zx_status_t ForEveryPage(uint64_t base, F func) const {
    return ForEveryPageInRange<PTR_TYPE>(this, base, func, base, end_offset(base));
  }

  // Returns true if there are no pages or references owned by this node. Meant to check whether the
  // node has any resource that needs to be returned.
  bool HasNoPageOrRef() const {
    for (const auto& p : pages_) {
      if (p.IsPageOrRef()) {
        return false;
      }
    }
    return true;
  }

  // Returns true if there are no pages, references or markers owned by this node. Meant to check
  // whether the node has any resource that needs to be returned.
  bool HasNoPageRefOrMarker() const {
    for (const auto& p : pages_) {
      if (p.IsPageOrRef() || p.IsMarker()) {
        return false;
      }
    }
    return true;
  }

  // Converts the supplied offset into a VmPageListNode base offset.
  static uint64_t NodeOffset(uint64_t offset) {
    return ROUNDDOWN(offset, kPageSize * VmPageListNode::kPageFanOut);
  }

  // Converts the supplied offset into a VmPageListNode index.
  static uint64_t NodeIndex(uint64_t offset) {
    return (offset >> kPageShift) % VmPageListNode::kPageFanOut;
  }

 private:
  template <typename PTR_TYPE, typename S, typename F>
  static zx_status_t ForEveryPageInRange(S self, uint64_t base, F func, uint64_t start_offset,
                                         uint64_t end_offset) {
    // Assert that the requested range is sensible and falls within our nodes actual offset range.
    DEBUG_ASSERT(end_offset >= start_offset);
    DEBUG_ASSERT(start_offset >= base);
    DEBUG_ASSERT(end_offset <= VmPageListNode::end_offset(base));
    const size_t start = (start_offset - base) / kPageSize;
    const size_t end = (end_offset - base) / kPageSize;
    for (size_t i = start; i < end; i++) {
      if (!self->pages_[i].IsEmpty()) {
        zx_status_t status = func(PTR_TYPE{&self->pages_[i]}, base + i * kPageSize);
        if (status != ZX_ERR_NEXT) {
          return status;
        }
      }
    }
    return ZX_ERR_NEXT;
  }

  VmPageOrMarker pages_[kPageFanOut];
};

// Underlying BTree representation for VmPageList, mapping node offsets to owned VmPageListNodes.
using VmPageListBtree = btree::BTree<uint64_t, VmPlnOwner>;

// Cursor type for iterating over B-Tree nodes in ascending order. Wraps a B-tree iterator in a
// named, sized type that can be handed to Rust as an opaque value.
//
// Defined here alongside `VmPageListBtree` rather than in vm_page_list_ffi.h. A
// VmPageListBtreeCursor* cannot legally be obtained by casting an iterator*: no
// VmPageListBtreeCursor object exists at that address, and the iterator is not standard-layout in
// any case.
struct VmPageListBtreeCursor {
  VmPageListBtree::iterator iter;
};

// NOTE: The Rust `VmPageList` in vm_page_list.rs is a `#[repr(C)]` mirror of this class. The
// out-of-line members forward to it, and the inline template members below operate directly on
// instances created on either side, so `list_` must remain the sole data member.
class VmPageList final {
 public:
  VmPageList();
  ~VmPageList();

  VmPageList& operator=(VmPageList&& other);
  VmPageList(VmPageList&& other);

  DISALLOW_COPY_AND_ASSIGN_ALLOW_MOVE(VmPageList);

  // walk the page tree, calling the passed in function on every tree node.
  template <typename F>
  zx_status_t ForEveryPage(F per_page_func) const {
    return ForEveryPage<const VmPageOrMarker*>(this, per_page_func);
  }

  // Returns true if the page list does not own any pages or references. Meant to check whether the
  // page list has any resource that needs to be returned.
  bool HasNoPageOrRef() const;

  // Similar to `HasNoPageOrRef` but returns false if there is a marker.
  bool HasNoPageRefOrMarker() const;

  // Allow the implementation to use a one-past-the-end for VmPageListNode offsets.
  static constexpr uint64_t MAX_SIZE =
      ROUNDDOWN(UINT64_MAX, VmPageListNode::kPageFanOut* kPageSize);

 private:
  static uint64_t NodeOffset(uint64_t offset) { return VmPageListNode::NodeOffset(offset); }

  template <typename PTR_TYPE, typename S, typename F>
  static zx_status_t ForEveryPage(S self, F per_page_func) {
    for (auto [node_offset, node] : self->list_) {
      zx_status_t status = node->template ForEveryPage<PTR_TYPE>(node_offset, per_page_func);
      if (status != ZX_ERR_NEXT) {
        if (status == ZX_ERR_STOP) {
          break;
        }
        return status;
      }
    }
    return ZX_OK;
  }

  using NodeList = btree::BTree<uint64_t, VmPlnOwner>;
  NodeList list_;
};

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_PAGE_LIST_H_
