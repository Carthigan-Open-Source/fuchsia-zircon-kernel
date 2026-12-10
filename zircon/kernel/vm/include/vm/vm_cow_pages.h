// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_

#include <assert.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/enum_bits.h>
#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/type_traits.h>
#include <vm/page_source.h>
#include <vm/vm.h>
#include <vm/vm_object.h>

// Forward declare this so VmCowPages helpers can accept pointers.
class VmObjectPaged;

enum class VmCowPagesOptions : uint32_t {
  // Externally-usable flags:
  kNone = 0u,
  kUserPagerBackedRoot = (1u << 0),
  kPageSourceRoot = (1u << 1),

  // With this clear, zeroing a page tries to decommit the page.  With this set, zeroing never
  // decommits the page.  Currently this is only set for contiguous VMOs.
  //
  // TODO(dustingreen): Once we're happy with the reliability of page borrowing, we should be able
  // to relax this restriction.  We may still need to flush zeroes to RAM during reclaim to mitigate
  // a hypothetical client incorrectly assuming that cache-clean status will remain intact while
  // pages aren't pinned, but that mitigation should be sufficient (even assuming such a client) to
  // allow implicit decommit when zeroing or when zero scanning, as long as no clients are doing DMA
  // to/from contiguous while not pinned.
  kCannotDecommitZeroPages = (1u << 2),

  // Bit 3 is reserved for a flag that is internal to the implementation (vm_cow_pages/mod.rs).
};
FBL_ENABLE_ENUM_BITS(VmCowPagesOptions)

// The Rust `VmCowRange` in vm_cow_pages/mod.rs is a `#[repr(C)]` layout-compatible mirror
// of this struct. Do not change its size or layout without updating both sides.
struct VmCowRange {
  uint64_t offset;
  uint64_t len;

  constexpr VmCowRange() : offset(0), len(0) {}
  constexpr VmCowRange(uint64_t offset, uint64_t len) : offset(offset), len(len) {}
};

class VmCowPages;

// Size and alignment of the lock of the Rust `VmCowPages` (vm_cow_pages/mod.rs), which C++ uses
// as `Lock<CriticalMutex>`. Rust asserts both values.
constexpr size_t kVmCowPagesLockSize = sizeof(Lock<CriticalMutex>);
constexpr size_t kVmCowPagesLockAlign = alignof(Lock<CriticalMutex>);

// Size and alignment of the reference count at the start of the Rust `VmCowPages`
// (vm_cow_pages/mod.rs), which C++ uses as `fbl::RefCountedUpgradeable<VmCowPages>`. Rust asserts
// both values.
constexpr size_t kVmCowPagesRefCountedSize = sizeof(fbl::RefCountedUpgradeable<VmCowPages>);
constexpr size_t kVmCowPagesRefCountedAlign = alignof(fbl::RefCountedUpgradeable<VmCowPages>);

// Implements a copy-on-write hierarchy of pages in a VmPageList.
// VmCowPages have a life cycle where they start in an Init state to allow them to have
// initialization finished outside the constructor. A VmCowPages in the Init state may be
// destructed, although it is not allowed to have any pages put in it.
// Once transitioned to the Alive state the VmCowPages may generally be used, and must be
// explicitly transitioned to the Dead state prior to being destructed. The explicit transition
// ensures that a VmCowPages does not own any pages whilst in its destructor, and hence while the
// object is unreachable due to having a ref count of 0.
//
// The VmCowPages is implemented in Rust (vm_cow_pages/mod.rs). This class is the C++ view of it:
// C++ only uses the reference count at its start directly, and reaches everything else through the
// methods below.
class VmCowPages final : public fbl::RefCountedUpgradeable<VmCowPages>,
                         public fbl::Recyclable<VmCowPages> {
 public:
  Lock<CriticalMutex>* lock() const;
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(lock()) { return *lock(); }

  uint64_t lock_order() const;

  class DeferredOps;

  // Returns the size in bytes of this cow pages range. This will always be a multiple of the page
  // size.
  uint64_t size_locked() const TA_REQ(lock());

  // TODO(https://github.com/rust-lang/rust/issues/163911): The options()-derived predicates below
  // (through can_root_source_evict()) are deliberately C++ inlines over options() rather than
  // forwarders to Rust: rustc currently omits `zeroext` on `extern "C"` bool returns on x86-64, so
  // a bit-0 flag test can reach C++ with bits 1..7 of %al set and read as true.

  // Returns whether this cow pages node is ultimately backed by a user pager to fulfill initial
  // content, and not zero pages.  Contiguous VMOs have page_source_ set, but are not pager backed
  // in this sense.
  //
  // This should only be used to report to user mode whether a VMO is user-pager backed, not for any
  // other purpose.
  bool is_root_source_user_pager_backed() const {
    return !!(options() & VmCowPagesOptions::kUserPagerBackedRoot);
  }

  bool has_no_children_locked() const TA_REQ(lock());

  // Dumps this node and all of its descendants in a preorder traversal.
  void DebugDumpTree() const TA_EXCL(lock());

  // Returns the parent of this cow pages, may be null. Generally the parent should never be
  // directly accessed externally, but this exposed specifically for tests.
  fbl::RefPtr<VmCowPages> DebugGetParent() const TA_EXCL(lock());

 private:
  VmCowPages() = delete;
  ~VmCowPages() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmCowPages);

  friend class fbl::Recyclable<VmCowPages>;
  void fbl_recycle();

  VmCowPagesOptions options() const;
};

static_assert(ktl::is_standard_layout_v<VmCowPages>);
static_assert(ktl::is_empty_v<fbl::Recyclable<VmCowPages>>);
// The reference count is the only state of a VmCowPages that C++ lays out.
static_assert(sizeof(VmCowPages) == kVmCowPagesRefCountedSize);

// Helper object for finishing VmCowPages operations that must occur after the lock is dropped. This
// is necessary due to some operations being externally locked. It is expected that this object is
// stack allocated using the __UNINITIALIZED tag in a sequence like this:
//
//     __UNINITIALIZED VmCowPages::DeferredOps deferred(cow_object_);
//     Guard<CriticalMutex> guard{cow_object_->lock()};
//     cow_object_->DoOperationLocked(&deferred);
//
// The destruction order will then allow |deferred| to perform its actions after |guard| is
// destructed and the lock is dropped.
// This class it not thread safe.
class VmCowPages::DeferredOps {
 public:
  // Construct a DeferredOps for the given VmCowPages. Must be constructed, and deconstructed,
  // without the lock held. It is the callers responsibility to ensure the pointer remains valid
  // over the lifetime of the object.
  explicit DeferredOps(VmCowPages* self) TA_EXCL(self->lock());
  ~DeferredOps();

  DeferredOps(const DeferredOps&) = delete;
  DeferredOps(DeferredOps&&) = delete;
  DeferredOps& operator=(const DeferredOps&) = delete;
  DeferredOps& operator=(DeferredOps&&) = delete;

 private:
#if defined(LOCK_DEP_ENABLED_FEATURE_LEVEL) && LOCK_DEP_ENABLED_FEATURE_LEVEL >= 2
  [[maybe_unused]] OpaqueStorage<128, 8> storage_{};
#else
  [[maybe_unused]] OpaqueStorage<88, 8> storage_{};
#endif
};

extern "C" {
void rust_vm_cow_pages_recycle(VmCowPages* cow);
__PURE Lock<CriticalMutex>* rust_vm_cow_pages_lock(const VmCowPages* cow);
void rust_vm_cow_pages_debug_dump_tree(const VmCowPages* cow);
__PURE uint32_t rust_vm_cow_pages_options(const VmCowPages* cow);
__PURE uint64_t rust_vm_cow_pages_size_locked(const VmCowPages* cow);
__PURE bool rust_vm_cow_pages_has_no_children_locked(const VmCowPages* cow);
void rust_vm_cow_pages_deferred_ops_init(VmCowPages::DeferredOps* ops, VmCowPages* cow);
void rust_vm_cow_pages_deferred_ops_destroy(VmCowPages::DeferredOps* ops);
__PURE uint64_t rust_vm_cow_pages_lock_order(const VmCowPages* cow);
VmCowPages* rust_vm_cow_pages_debug_get_parent(const VmCowPages* cow);
}

inline void VmCowPages::fbl_recycle() { rust_vm_cow_pages_recycle(this); }
inline Lock<CriticalMutex>* VmCowPages::lock() const { return rust_vm_cow_pages_lock(this); }
inline VmCowPagesOptions VmCowPages::options() const {
  return static_cast<VmCowPagesOptions>(rust_vm_cow_pages_options(this));
}
inline void VmCowPages::DebugDumpTree() const { rust_vm_cow_pages_debug_dump_tree(this); }
inline uint64_t VmCowPages::size_locked() const { return rust_vm_cow_pages_size_locked(this); }
inline bool VmCowPages::has_no_children_locked() const {
  return rust_vm_cow_pages_has_no_children_locked(this);
}
inline VmCowPages::DeferredOps::DeferredOps(VmCowPages* self) {
  DEBUG_ASSERT(self);
  rust_vm_cow_pages_deferred_ops_init(this, self);
}
inline VmCowPages::DeferredOps::~DeferredOps() { rust_vm_cow_pages_deferred_ops_destroy(this); }
inline uint64_t VmCowPages::lock_order() const { return rust_vm_cow_pages_lock_order(this); }
inline fbl::RefPtr<VmCowPages> VmCowPages::DebugGetParent() const {
  return fbl::ImportFromRawPtr(rust_vm_cow_pages_debug_get_parent(this));
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
