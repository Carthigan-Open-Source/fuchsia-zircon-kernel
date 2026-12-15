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
  // until this object's Rust `rehome_children_on_destroy` unlinks it. Guarded by the Rust-owned
  // singleton `VmObject::ChildListLock`.
  VmObjectPaged* parent_ = nullptr;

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
