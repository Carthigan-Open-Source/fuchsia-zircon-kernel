// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_

#include <assert.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/array.h>
#include <fbl/canary.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/mutex.h>
#include <kernel/range_check.h>
#include <ktl/type_traits.h>
#include <vm/pmm.h>
#include <vm/stream_size_manager.h>
#include <vm/vm.h>
#include <vm/vm_cow_pages.h>
#include <vm/vm_object.h>

// the main VM object type, based on a copy-on-write set of pages.
// LINT.IfChange
// NOLINTNEXTLINE(misc-multiple-inheritance)
class VmObjectPaged final : private VmObject, public fbl::Recyclable<VmObjectPaged> {
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
  //   //zircon/kernel/vm/vm_object_paged.rs:VmObjectPagedLayout,
  // )
 public:
  // |VmObject::options_| bitmask is extended with:
  static constexpr uint32_t kResizable = (1u << 1);
  static constexpr uint32_t kContiguous = (1u << 2);
  static constexpr uint32_t kSlice = (1u << 3);
  static constexpr uint32_t kDiscardable = (1u << 4);
  static constexpr uint32_t kAlwaysPinned = (1u << 5);
  static constexpr uint32_t kReference = (1u << 6);
  static constexpr uint32_t kCanBlockOnPageRequests = (1u << 31);

  // Reference counting is inherited from the private `VmObject` base, so
  // `fbl::RefPtr<VmObjectPaged>` and `fbl::RefPtr<VmObject>` share a single reference count.
  using VmObject::AddRef;
  using VmObject::AddRefMaybeInDestructor;
  using VmObject::Adopt;
  using VmObject::ref_count_debug;
  using VmObject::Release;

  static fbl::RefPtr<VmObject> into_vm_object(fbl::RefPtr<VmObjectPaged> vmo) {
    if (vmo) {
      return fbl::ImportFromRawPtr(static_cast<VmObject*>(fbl::ExportToRawPtr(&vmo)));
    }
    return nullptr;
  }
  static VmObjectPaged* FromVmObject(VmObject* vmo) {
    DEBUG_ASSERT(vmo && vmo->is_paged());
    return static_cast<VmObjectPaged*>(vmo);
  }
  static const VmObjectPaged* FromVmObject(const VmObject* vmo) {
    DEBUG_ASSERT(vmo && vmo->is_paged());
    return static_cast<const VmObjectPaged*>(vmo);
  }

  Lock<CriticalMutex>* lock() const TA_RET_CAP(cow_pages_->lock_ref()) {
    return cow_pages_->lock();
  }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(cow_pages_->lock_ref()) {
    return cow_pages_->lock_ref();
  }
  uint64_t lock_order() const { return cow_pages_->lock_order(); }

  VmObject* self_locked() TA_REQ(lock()) TA_ASSERT(self_locked()->lock()) { return this; }
  const VmObject* self_locked() const TA_REQ(lock()) TA_ASSERT(self_locked()->lock()) {
    return this;
  }

  // Returns true if the object is backed by a contiguous range of physical
  // memory.
  bool is_contiguous() const { return (options_ & kContiguous); }

 private:
  // Allocated, constructed and destroyed in Rust (vm_object_paged.rs): `VmObjectPaged::create*`
  // construct it, and `VmObjectPaged::destroy_deferred` destroys it after `fbl_recycle` enqueues
  // the VMO.
  VmObjectPaged() = delete;
  ~VmObjectPaged() = delete;
  friend class fbl::Recyclable<VmObjectPaged>;
  void fbl_recycle() { VmObject::fbl_recycle(); }
  // The Rust `VmObjectPaged` mirrors this layout (see vm_object_paged_layout.h).
  friend struct VmObjectPagedLayout;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmObjectPaged);

  // Translate a range in this VmObject to a VmCowRange in |cow_pages_|.
  //
  // The translated range might extend beyond the end of the cow_pages_ object. This function will
  // return |ktl::nullopt| if the translated range might have included pages in cow_pages_ that
  // should not be referenced by this VmObject (e.g., if this VmObject is a slice reference).
  ktl::optional<VmCowRange> GetCowRange(uint64_t offset, uint64_t len) const {
    if (likely(InRange(offset, len, cow_range_.len))) {
      return VmCowRange(offset + cow_range_.offset, len);
    }
    return ktl::nullopt;
  }

  // This is a debug only state that is used to simplify assertions and validations around blocking
  // on page requests. If false no operations on this VMO will ever fill out the PageRequest
  // that is passed in, and will never block in ops like Commit that say they might block. This
  // creates a carve-out that is necessary as kernel internals need to call VMO operations that
  // might block on VMOs that they know won't block, and not have assertions spuriously trip. This
  // acts as the union of user pager backed VMOs, as well as VMOs that might wait on internal kernel
  // page sources.
  bool can_block_on_page_requests() const { return options_ & kCanBlockOnPageRequests; }

  // LINT.IfChange(VmObjectPagedLayout)
  using ReferenceListNodeState = fbl::DoublyLinkedListNodeState<VmObjectPaged*>;
  struct ReferenceListTraits {
    static ReferenceListNodeState& node_state(VmObjectPaged& vmo) {
      return vmo.reference_list_node_state_;
    }
  };
  friend struct ReferenceListTraits;
  ReferenceListNodeState reference_list_node_state_;
  using ReferenceList = fbl::DoublyLinkedListCustomTraits<VmObjectPaged*, ReferenceListTraits>;

  // list of every reference child
  ReferenceList reference_list_ TA_GUARDED(lock());

  // parent pointer (may be null). This is a raw pointer as we have no need to hold our parent alive
  // once they want to go away. While non-null, this object is linked in the parent's child list
  // until this object's Rust `rehome_children_on_destroy` unlinks it.
  VmObjectPaged* parent_ TA_GUARDED(VmObject::ChildListLock::Get()) = nullptr;

  const fbl::RefPtr<VmCowPages> cow_pages_;

  // The range in |cow_pages_| that this VmObject references.
  //
  // This range can be less than the whole VmCowPage for a slice reference.
  const VmCowRange cow_range_;

  // A user supplied stream size that can be queried. By itself this has no semantic meaning and is
  // only read and used specifically when requested by the user. See Rust
  // VmObjectPaged::set_user_stream_size().
  fbl::RefPtr<StreamSizeManager> user_stream_size_ TA_GUARDED(lock());
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
  //   //zircon/kernel/vm/vm_object_paged.rs:VmObjectPagedLayout,
  // )
};

static_assert(!ktl::is_polymorphic_v<VmObjectPaged>, "VmObjectPaged must not have a vtable");

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_H_
