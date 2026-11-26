// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_H_

#include <assert.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/type_traits.h>
#include <vm/vm_object.h>

class VmObjectPhysical;
extern "C" void cpp_vm_object_physical_free(VmObjectPhysical* vmo);

// VMO representing a physical range of memory
class VmObjectPhysical final : private VmObject {
 public:
  using VmObject::ChildType;

  static zx_status_t Create(paddr_t base, uint64_t size, fbl::RefPtr<VmObjectPhysical>* obj);

  // Reference counting is inherited from the private `VmObject` base, so
  // `fbl::RefPtr<VmObjectPhysical>` and `fbl::RefPtr<VmObject>` share a single reference count.
  using VmObject::AddRef;
  using VmObject::Adopt;
  using VmObject::Release;

  VmObject& vmo() { return *this; }
  const VmObject& vmo() const { return *this; }
  static fbl::RefPtr<VmObject> into_vm_object(fbl::RefPtr<VmObjectPhysical> vmo) {
    if (vmo) {
      return fbl::ImportFromRawPtr(static_cast<VmObject*>(fbl::ExportToRawPtr(&vmo)));
    }
    return nullptr;
  }
  static VmObjectPhysical* FromVmObject(VmObject* vmo) {
    DEBUG_ASSERT(vmo && !vmo->is_paged());
    return static_cast<VmObjectPhysical*>(vmo);
  }
  static const VmObjectPhysical* FromVmObject(const VmObject* vmo) {
    DEBUG_ASSERT(vmo && !vmo->is_paged());
    return static_cast<const VmObjectPhysical*>(vmo);
  }

  Lock<CriticalMutex>* get_lock() const;
  Lock<CriticalMutex>* lock() const TA_RET_CAP(get_lock()) { return get_lock(); }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(get_lock()) { return *get_lock(); }

  VmObject* self_locked() TA_REQ(lock()) TA_ASSERT(self_locked()->lock()) { return this; }

  zx_status_t CreateChildSlice(uint64_t offset, uint64_t size, bool copy_name,
                               fbl::RefPtr<VmObject>* child_vmo)
      // This function reaches into the created child, which confuses analysis.
      TA_NO_THREAD_SAFETY_ANALYSIS;

  ChildType child_type() const { return is_slice() ? ChildType::kSlice : ChildType::kNotChild; }
  bool is_slice() const;
  uint64_t parent_user_id() const;

  uint64_t size_locked() const;

  zx_status_t SetMappingCachePolicy(arch_mmu_flags_t cache_policy);

  static CriticalMutex::ShouldClear ChildListLockAcquire() TA_NO_THREAD_SAFETY_ANALYSIS {
    return VmObject::ChildListLock::Get()->lock().Acquire();
  }
  static void ChildListLockRelease(CriticalMutex::ShouldClear should_clear)
      TA_NO_THREAD_SAFETY_ANALYSIS {
    VmObject::ChildListLock::Get()->lock().Release(should_clear);
  }

  bool has_children_locked() const TA_REQ(VmObject::ChildListLock::Get()) {
    return children_list_len_ != 0;
  }

  // There's no good way to convince the static analysis that the lock() that we hold is
  // also the VmObject::lock() and so we disable analysis to set the cache_policy_.
  void set_cache_policy_locked(uint8_t cache_policy) TA_NO_THREAD_SAFETY_ANALYSIS {
    cache_policy_ = cache_policy;
  }

 private:
  // private constructor (use Create())
  VmObjectPhysical(paddr_t base, uint64_t size, bool is_slice, uint64_t parent_user_id);

  // private destructor, only called from refptr / VmObject::fbl_recycle
  ~VmObjectPhysical();
  friend fbl::RefPtr<VmObjectPhysical>;
  friend class VmObject;
  friend void ::cpp_vm_object_physical_free(VmObjectPhysical* vmo);

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmObjectPhysical);

  // parent pointer FFI helpers
  fbl::RefPtr<VmObjectPhysical> take_parent_locked() TA_REQ(VmObject::ChildListLock::Get());
  void set_parent_locked(fbl::RefPtr<VmObjectPhysical> parent)
      TA_REQ(VmObject::ChildListLock::Get());

  // members
  // LINT.IfChange(VmObjectPhysicalLayout)
  // Opaque storage for the Rust-owned fields of `VmObjectPhysical` (see
  // //zircon/kernel/vm/vm_object_physical.rs): a `KMutex<_, TrackedCriticalMutex>` (matching
  // `Lock<CriticalMutex>`) followed by `size`, `base`, `is_slice` (plus 7 bytes of padding),
  // `parent_user_id`, and `parent` (40 bytes total). Exact size, alignment, and offset parity
  // with the Rust `VmObjectPhysical` are asserted at compile time.
  OpaqueStorage<sizeof(Lock<CriticalMutex>) + 40, alignof(Lock<CriticalMutex>)> opaque_storage_;
  // LINT.ThenChange(//zircon/kernel/vm/vm_object_physical.rs:VmObjectPhysicalLayout)
};

static_assert(!ktl::is_polymorphic_v<VmObjectPhysical>, "VmObjectPhysical must not have a vtable");

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PHYSICAL_H_
