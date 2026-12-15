// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_

#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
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

 private:
  VmCowPages() = delete;
  ~VmCowPages() = delete;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmCowPages);

  friend class fbl::Recyclable<VmCowPages>;
  void fbl_recycle();
};

static_assert(ktl::is_standard_layout_v<VmCowPages>);
static_assert(ktl::is_empty_v<fbl::Recyclable<VmCowPages>>);
// The reference count is the only state of a VmCowPages that C++ lays out.
static_assert(sizeof(VmCowPages) == kVmCowPagesRefCountedSize);

extern "C" {
void rust_vm_cow_pages_recycle(VmCowPages* cow);
__PURE Lock<CriticalMutex>* rust_vm_cow_pages_lock(const VmCowPages* cow);
}

inline void VmCowPages::fbl_recycle() { rust_vm_cow_pages_recycle(this); }
inline Lock<CriticalMutex>* VmCowPages::lock() const { return rust_vm_cow_pages_lock(this); }

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_COW_PAGES_H_
