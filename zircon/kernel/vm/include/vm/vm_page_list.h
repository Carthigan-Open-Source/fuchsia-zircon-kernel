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
//                  `ReleasePage` must be called to give up ownership.
//  * Reference r - Contains a reference 'r' to some content. This 'r' is considered owned by this
//                  wrapper and `ReleaseReference` must be called to give up ownership.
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

  // If this is a page, moves the underlying vm_page* out and returns it. After this IsPage will
  // be false and IsEmpty will be true.
  [[nodiscard]] vm_page* ReleasePage() {
    DEBUG_ASSERT(IsPage());
    // Do not need to mask any bits out of the Release since Page has 0's for the type
    // anyway.
    static_assert(kPageType == 0);
    return Pmm::Node().IndexToPage(Release());
  }

  [[nodiscard]] ReferenceValue ReleaseReference() {
    DEBUG_ASSERT(IsReference());
    return ReferenceValue(Release() & ~BIT_MASK32(ReferenceValue::kAlignBits));
  }

  // Changes the content from a reference to a page and returns the original reference.
  [[nodiscard]] VmPageOrMarker::ReferenceValue SwapReferenceForPage(vm_page_t* p) {
    DEBUG_ASSERT(p);

    VmPageOrMarker::ReferenceValue ref = ReleaseReference();
    *this = VmPageOrMarker::Page(p);

    return ref;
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

  // A PageType that otherwise holds a null pointer is considered to be Empty.
  static VmPageOrMarker Empty() { return VmPageOrMarker{kPageType}; }

  [[nodiscard]] static VmPageOrMarker Page(vm_page* p) {
    // Ensure the pmm page-to-index has enough zero bits.
    static_assert(kTypeBits <= PmmNode::kIndexZeroBits);
    static_assert(kPmmNodeIndexZeroBits == PmmNode::kIndexZeroBits);
    // A null page is incorrect for two reasons
    // 1. It's a violation of the API of this method
    // 2. A null page cannot be represented internally as this is used to represent Empty
    DEBUG_ASSERT(p);
    const uint32_t raw = Pmm::Node().PageToIndex(p);
    // Getting zero in |raw| means that |p| lives on the stack or the heap. This is not supported.
    DEBUG_ASSERT(raw != 0u);
    // A pointer should be aligned by definition, and hence the low bits should always be zero, but
    // assert this anyway just in case kTypeBits is increased or someone passed an invalid pointer.
    DEBUG_ASSERT((raw & BIT_MASK32(kTypeBits)) == 0);
    return VmPageOrMarker{raw | kPageType};
  }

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
  zx_status_t ForEveryPage(uint64_t base, F func) {
    return ForEveryPageInRange<PTR_TYPE>(this, base, func, base, end_offset(base));
  }

  // for every page or marker in the node call the passed in function.
  template <typename PTR_TYPE, typename F>
  zx_status_t ForEveryPage(uint64_t base, F func) const {
    return ForEveryPageInRange<PTR_TYPE>(this, base, func, base, end_offset(base));
  }

  // for every page or marker in the node in the range call the passed in function. The range is
  // assumed to be within the nodes object range.
  template <typename PTR_TYPE, typename F>
  zx_status_t ForEveryPageInRange(uint64_t base, F func, uint64_t start_offset,
                                  uint64_t end_offset) {
    return ForEveryPageInRange<PTR_TYPE>(this, base, func, start_offset, end_offset);
  }

  // A node is empty if it contains no pages, page interval sentinels, references, or markers.
  bool IsEmpty() const {
    for (const auto& p : pages_) {
      if (!p.IsEmpty()) {
        return false;
      }
    }
    return true;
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

  // Returns true if there are no interval sentinels owned by this node.
  bool HasNoIntervalSentinel() const {
    for (const auto& p : pages_) {
      if (p.IsInterval()) {
        return false;
      }
    }
    return true;
  }

  template <typename F>
  void MergeRangeOnto(uint64_t base, uint64_t other_base, F migrate_fn, VmPageListNode& other,
                      uint64_t start_offset, uint64_t end_offset, uint64_t other_start_offset) {
    DEBUG_ASSERT(other_start_offset >= other_base);
    DEBUG_ASSERT(other_start_offset + (end_offset - start_offset) <=
                 VmPageListNode::end_offset(other_base));
    ForEveryPageInRange<VmPageOrMarker*>(
        base,
        [&](VmPageOrMarker* slot, uint64_t offset) {
          const uint64_t other_offset = offset - start_offset + other_start_offset;
          DEBUG_ASSERT(NodeOffset(other_offset) == other_base);
          migrate_fn(slot, &other.pages_[NodeIndex(other_offset)], other_offset);
          return ZX_ERR_NEXT;
        },
        start_offset, end_offset);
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

  // Release and call free_content_fn on every item in the page list. Gives free_content_fn
  // ownership of the content. After calling this method, all slots in the page list are empty.
  template <typename T>
  void RemoveAllContent(T free_content_fn) {
    // per page get a reference to the page pointer inside the page list node
    auto per_page_func = [&free_content_fn](VmPageOrMarker* p, uint64_t offset) {
      free_content_fn(ktl::move(*p));
      *p = VmPageOrMarker::Empty();
      return ZX_ERR_NEXT;
    };

    // walk the tree in order, freeing all the pages on every node
    ForEveryPage<VmPageOrMarker*>(this, per_page_func);

    // empty the tree
    Clear();
  }

  // Clears the tree of any remaining slots, leaving it in the initially allocated state. It is an
  // error, and will trigger a panic, for any of the slots to hold pages or references, as clearing
  // them would otherwise result in a memory leak.
  void Clear() { list_.clear(); }

  // Returns true if there are no pages, references, markers, or intervals in the page list.
  bool IsEmpty() const { return list_.is_empty(); }

  // Returns true if the page list does not own any pages or references. Meant to check whether the
  // page list has any resource that needs to be returned.
  bool HasNoPageOrRef() const;

  // Similar to `HasNoPageOrRef` but returns false if there is a marker.
  bool HasNoPageRefOrMarker() const;

  // Merges the pages in the specified range in |this| onto the |other| with |offset| in this
  // mapping to the offset of 0 in |other|.
  //
  // For any offset in |this| that is not empty then the given |migrate_fn| is called with a
  // reference to |this| and the corresponding slot in |other| and has the signature of:
  // void migrate_fn(VmPageOrMarker* this_slot, VmPageOrMarker* other_slot, uint64_t other_offset);
  //
  // If this returns |true| then migrate_fn was called on everything in range of |offset| to
  // |end_offset|. If false is returned then merging did not complete due to inability to allocates
  // nodes in |other|. The partial merge is not rolled back and is up to the caller to deal with.
  template <typename F>
  bool MergeRangeOnto(F migrate_fn, VmPageList& other, uint64_t offset, uint64_t end_offset) {
    // Iterate the range in this we are merging.
    for (auto iter = list_.lower_bound(NodeOffset(offset)); iter && (*iter).first < end_offset;) {
      auto [node_obj_offset, node] = *iter;

      DEBUG_ASSERT(node->HasNoIntervalSentinel());
      // Calculate start and end in |node|
      uint64_t node_start_off = ktl::max(node_obj_offset, offset);
      const uint64_t node_end_off =
          ktl::min(VmPageListNode::end_offset(node_obj_offset), end_offset);

      // If offset is not a multiple of kNodeSize then items in this node will need to be split
      // across two different nodes in other.
      while (node_start_off < node_end_off) {
        // Translate the start in |node| to an offset in |other|
        const uint64_t other_start_off = node_start_off - offset;

        // Find the node in |other| that contains the start address.
        const uint64_t other_obj_offset = NodeOffset(other_start_off);
        auto cur_other = other.list_.lower_bound(other_obj_offset);

        // Allocate a new node if none was found.
        if (!cur_other || (*cur_other).first != other_obj_offset) {
          fbl::AllocChecker ac;
          VmPlnOwner pl = VmPageListNode::Create();
          if (!pl) {
            return false;
          }
          cur_other = other.list_.insert(cur_other, other_obj_offset, ktl::move(pl));
          if (!cur_other) {
            return false;
          }
        }
        VmPageListNode* cur_other_node = (*cur_other).second;

        // Cap the range to the end of |cur_other|, which could be less than length of the range in
        // |node|.
        const uint64_t other_end_off =
            ktl::min(VmPageListNode::end_offset(other_obj_offset), node_end_off - offset);

        const uint64_t len = other_end_off - other_start_off;

        node->MergeRangeOnto(node_obj_offset, other_obj_offset, migrate_fn, *cur_other_node,
                             node_start_off, node_start_off + len, other_start_off);

        // If either nothing was transferred, or all existing content was removed, then remove
        // |cur_other|.
        if (cur_other_node->IsEmpty()) {
          other.list_.erase(cur_other);
        }

        node_start_off += len;
      }
      // If all the content was moved out of |node| then remove it. |node| could still have content
      // if |migrate_fn| chose to leave it, or if the range being processed only partially covered
      // |node|.
      if (node->IsEmpty()) {
        iter = list_.erase(iter);
      } else {
        iter++;
      }
    }
    return true;
  }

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
