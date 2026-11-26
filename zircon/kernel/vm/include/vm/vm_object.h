// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_H_

#include <lib/fit/function.h>
#include <lib/page/size.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <stdint.h>
#include <zircon/types.h>

#include <arch/aspace.h>
#include <fbl/array.h>
#include <fbl/canary.h>
#include <fbl/enum_bits.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/intrusive_single_list.h>
#include <fbl/macros.h>
#include <fbl/name.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_counted_upgradeable.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <ktl/type_traits.h>
#include <ktl/utility.h>
#include <vm/attribution.h>
#include <vm/page.h>
#include <vm/vm.h>
#include <vm/vm_mapping_observer.h>
#include <vm/vm_page_list.h>

class VmMapping;
class VmObjectPaged;
class VmObjectPhysical;
class VmAspace;
class VmObject;

class VmObjectChildObserver {
 public:
  // Called anytime a VMO has zero children. This call is synchronized with
  // |VmObject::SetChildObserver|, but is not otherwise synchronized with other VMO operations
  // such as creating additional children. As such it is the users responsibility to synchronize
  // with child creation.
  virtual void OnZeroChild() = 0;
};

// Typesafe enum for resizability arguments.
enum class Resizability {
  Resizable,
  NonResizable,
};

// Argument which specifies the required snapshot semantics for the clone.
enum class SnapshotType {
  // All pages must appear as if a snapshot is performed at the moment of the clone.
  Full,
  // Only pages already modified in the hierarchy need to appear as if a snapshot is performed at
  // the moment of the clone.
  Modified,
  // No pages need to be initially snapshot, but they must have a snapshot taken if written.
  OnWrite,
};

// Argument that specifies the context in which we are supplying pages.
enum class SupplyOptions : uint8_t {
  PagerSupply,
  TransferData,
  PhysicalPageProvider,
};

namespace internal {
struct ChildListTag {};
}  // namespace internal

extern "C" Lock<CriticalMutex>* rust_vm_deferred_deleter_lock();

// Helper for opting a VmObject into a deferred deletion strategy that allows for object chains to
// be deleted without causing unbounded recursion due to dropping refptrs in destructors.
class VmDeferredDeleter {
 public:
  VmDeferredDeleter() = default;
  ~VmDeferredDeleter() = default;
  DISALLOW_COPY_ASSIGN_AND_MOVE(VmDeferredDeleter);

  // Drops the refptr to the given VmObject by either placing it on the deferred delete list for
  // another thread already running deferred delete to drop, or dropping it itself.
  // This can be used to avoid unbounded recursion when dropping chained refptrs, as found in
  // vmo parent_ refs.
  static void DoDeferredDelete(fbl::RefPtr<VmObject> vmo);

 private:
  struct ListTraits {
    static fbl::SinglyLinkedListNodeState<fbl::RefPtr<VmObject>>& node_state(VmObject& vmo);
  };

  // Mutex that protects the global delete list. Owned and initialized in Rust during early boot
  // (`vm_object.rs`) and shared with C++ via `rust_vm_deferred_deleter_lock()`.
  static Lock<CriticalMutex>* DeferredDeleteLock() { return rust_vm_deferred_deleter_lock(); }

  static fbl::SinglyLinkedListCustomTraits<fbl::RefPtr<VmObject>, ListTraits> delete_list_
      TA_GUARDED(DeferredDeleteLock());

  static bool running_delete_ TA_GUARDED(DeferredDeleteLock());

  using DeferredDeleteState = fbl::SinglyLinkedListNodeState<fbl::RefPtr<VmObject>>;
  DeferredDeleteState deferred_delete_state_ TA_GUARDED(DeferredDeleteLock());
};

enum class VmObjectReadWriteOptions : uint8_t {
  None = 0,

  // If set, attempts to read past the end of a VMO will not cause a failure and only copy the
  // existing bytes instead (i.e. the requested length will be trimmed to the actual VMO size).
  TrimLength = (1 << 0),
};
FBL_ENABLE_ENUM_BITS(VmObjectReadWriteOptions)

extern "C" void cpp_vm_object_free(VmObject* vmo);
extern "C" void* cpp_vm_object_child_list_lock();
extern "C" void cpp_vm_object_copy_name_locked(VmObject* dst, const VmObject* src);
extern "C" void rust_vm_object_expose_provenance(void* vmo);
extern "C" {
using VmObjectForEachCallback = zx_status_t (*)(VmObject* vmo, void* ctx);
zx_status_t rust_vm_object_for_each(VmObjectForEachCallback cb, void* ctx);
}

// Common VMO base class privately inherited (at offset 0, non-virtually) by `VmObjectPaged` and
// `VmObjectPhysical`; public methods dispatch on `is_paged()`.
//
// Invariant: every `VmObject` is the private base subobject of a live `VmObjectPaged` if
// `is_paged()`, and of a live `VmObjectPhysical` otherwise. `FromVmObject()`, `fbl_recycle()`,
// and the Rust downcasts rely on this, which is why the constructor and destructor are private
// (only the two final derived classes are friends).
//
// Can be created without mapping and used as a container of data, or mappable
// into an address space via VmAddressRegion::CreateVmMapping
// LINT.IfChange
// NOLINTNEXTLINE(misc-multiple-inheritance)
class VmObject : public fbl::ContainableBaseClasses<
                     fbl::TaggedDoublyLinkedListable<VmObject*, internal::ChildListTag>>,
                 public fbl::RefCountedUpgradeable<VmObject>,
                 public fbl::Recyclable<VmObject> {
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_layout.h:VmObjectLayout,
  //   //zircon/kernel/vm/vm_object.rs:VmObjectLayout,
  // )
 public:
  // public API
  Lock<CriticalMutex>* lock() const;
  Lock<CriticalMutex>& lock_ref() const;

  uint64_t size_locked() const TA_REQ(lock());
  uint64_t size() const TA_EXCL(lock()) {
    Guard<CriticalMutex> guard{lock()};
    return size_locked();
  }

  // Returns true if the object is backed by RAM and this object can be cast to a VmObjectPaged, if
  // false this is a VmObjectPhysical.
  bool is_paged() const { return options_ & kPaged; }
  uint32_t options() const { return options_; }

  using AttributionCounts = struct vm::AttributionCounts;

  // Returns the number of physical bytes currently attributed to a range of this VMO.
  // The range is `[offset_bytes, offset_bytes+len_bytes)`.
  AttributionCounts GetAttributedMemoryInRange(uint64_t offset_bytes, uint64_t len_bytes) const;

  // Returns the number of physical bytes currently attributed to this VMO.
  AttributionCounts GetAttributedMemory() const {
    return GetAttributedMemoryInRange(0, UINT64_MAX);
  }

  // read/write operators against kernel pointers only
  // May block on user pager requests and must be called without locks held.
  zx_status_t Read(void* ptr, uint64_t offset, size_t len);
  zx_status_t Write(const void* ptr, uint64_t offset, size_t len);

  // Callback type for VmObjectPaged::Lookup().
  using LookupFunction =
      fit::inline_function<zx_status_t(uint64_t offset, paddr_t pa), 4 * sizeof(void*)>;

  // Callback type for VmObjectPaged::WriteUser().
  using OnWriteBytesTransferredCallback = fit::inline_function<void(uint64_t offset, size_t len)>;

  // Callback type for VmObjectPaged::EnumerateDirtyRanges().
  using DirtyRangeEnumerateFunction = fit::inline_function<zx_status_t(
      uint64_t range_offset, uint64_t range_len, bool range_is_zero)>;

  // Hint type for VmObjectPaged::HintRange().
  enum EvictionHint {
    DontNeed,
    AlwaysNeed,
  };

  // The associated VmObjectDispatcher will set an observer to notify user mode.
  void SetChildObserver(VmObjectChildObserver* child_observer);

  bool is_child_observer_valid() const {
    Guard<Mutex> guard{ChildObserverLock::Get()};
    return child_observer_ != nullptr;
  }

  // Returns a null-terminated name, or the empty string if set_name() has not
  // been called.
  void get_name(char* out_name, size_t len) const TA_EXCL(lock());
  void get_name_locked(char* out_name, size_t len) const TA_REQ(lock());

  // Sets the name of the object. May truncate internally. |len| is the size
  // of the buffer pointed to by |name|.
  zx_status_t set_name(const char* name, size_t len) TA_EXCL(lock());

  // Returns a user ID associated with this VMO, or zero.
  // Used to hold a zircon koid for Dispatcher-wrapped VMOs.
  uint64_t user_id() const;

  // Returns the parent's user_id() if this VMO has a parent,
  // otherwise returns zero.
  uint64_t parent_user_id() const;

  // Sets the value returned by |user_id()|. May only be called once.
  void set_user_id(uint64_t user_id);

  // Returns the maximum possible size of a VMO.
  static size_t max_size() { return MAX_SIZE; }

  // Returns the number of lookup steps that might be done by operations on this VMO. This would
  // typically be the depth of a parent chain and represent how many parents might need to be
  // traversed to find a page.
  // What this returns is imprecise and not well defined, and so is for debug / diagnostic usage
  // only.
  uint32_t DebugLookupDepth() const;

  // Cache maintenance operation type for VmObjectPaged::CacheOp().
  enum class CacheOpType { Invalidate, Clean, CleanInvalidate, Sync };

  arch_mmu_flags_t GetMappingCachePolicyLocked() const TA_REQ(lock()) { return cache_policy_; }
  arch_mmu_flags_t GetMappingCachePolicy() const {
    Guard<CriticalMutex> guard{lock()};
    return GetMappingCachePolicyLocked();
  }

  // Extend this enum when new child types are supported with zx_vmo_create_child().
  // All SNAPSHOT* types are reported as kCowClone, because they all implement CoW semantics, albeit
  // in different ways to provide different guarantees.
  enum ChildType { kNotChild, kCowClone, kSlice, kReference };
  ChildType child_type() const;

  // Attempt to add a new mapping to the mapping list of this object. Can fail with
  // ZX_ERR_OUT_OF_MEMORY.
  zx_status_t AddMappingLocked(VmMapping* r) TA_REQ(lock());
  void RemoveMappingLocked(VmMapping* r) TA_REQ(lock());
  uint32_t num_mappings() const;
  uint32_t num_mappings_locked() const TA_REQ(lock()) { return mapping_list_len_; }

  // Returns true if this VMO is mapped into any VmAspace whose is_user()
  // returns true.
  bool IsMappedByUser() const;

  // Returns an estimate of the number of unique VmAspaces that this object
  // is mapped into.
  uint32_t share_count() const;

  // Adds a child to this VMO and returns true if the dispatcher which matches
  // user_id should be notified about the first child being added.
  bool AddChildLocked(VmObject* child) TA_REQ(ChildListLock::Get());
  bool AddChild(VmObject* child) TA_EXCL(ChildListLock::Get());

  // Removes the child |child| from this VMO and notifies the child observer if the new child count
  // is zero. The |guard| must be this VMO's lock.
  void RemoveChild(VmObject* child, Guard<CriticalMutex>::Adoptable adopt);

  // Drops |c| from the child list without going through the full removal
  // process. ::RemoveChild is probably what you want here.
  void DropChildLocked(VmObject* c) TA_REQ(ChildListLock::Get());

  uint32_t num_children() const;

  // Helper to round to the VMO size multiple (which is kPageSize) without overflowing.
  static zx_status_t RoundSize(uint64_t size, uint64_t* out_size) {
    *out_size = RoundUpPageSize(size);
    if (*out_size < size) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    return ZX_OK;
  }

  // Calls the provided |func(const VmObject&)| on every VMO in the system,
  // from oldest to newest. Stops if |func| returns an error, returning the
  // error value.
  //
  // Requires post-LK_INIT_LEVEL_EARLIEST boot phase and holds the Rust-owned
  // global VMO list lock (`AllVmosList::lock`) across all invocations; see
  // ForEachRef for callback rules.
  template <typename T>
  static zx_status_t ForEach(T func) {
    return ForEachRef([&func](VmObject* vmo) { return func(static_cast<const VmObject&>(*vmo)); });
  }

  // Same as ForEach but passes VmObject*.
  //
  // Must be called after LK_INIT_LEVEL_EARLIEST in blockable thread context
  // without holding `AllVmosList::lock` or any lock ordered after it. |func|
  // must not re-enter `AllVmosList::lock`, must not call AddRef (yielded VMOs
  // may have refcount 0 while entering destruction), and must not drop an
  // upgraded RefPtr before ForEachRef returns.
  template <typename T>
  static zx_status_t ForEachRef(T func) {
    auto cb = [](VmObject* vmo, void* ctx) -> zx_status_t {
      auto& f = *static_cast<T*>(ctx);
      return f(vmo);
    };
    return rust_vm_object_for_each(cb, &func);
  }

  // If this VMO has any mappings, return the maximal range spanning all the mappings.
  ktl::optional<ktl::pair<uint64_t, uint64_t>> GetMaximalMappedRange() const;

  // Different operations that RangeChangeUpdate* can perform against any VmMappings that are found.
  enum class RangeChangeOp {
    Unmap,
    // Specialized case of Unmap where the caller is stating that it knows that any pages that might
    // need to be unmapped are all read instances of the shared zero page.
    UnmapZeroPage,
    // Unmap, harvest accessed bit & update the page queues.
    UnmapAndHarvest,
    RemoveWrite,
    // Unpin is not a 'real' operation in that it does not cause any actions, and is simply used as
    // a mechanism to allow the VmCowPages to trigger a search for any kernel mappings that are
    // still referencing an unpinned page.
    DebugUnpin,
  };
  // Apply the specified operation to all mappings in the given range. The provided offset and len
  // must both be page aligned.
  void RangeChangeUpdateMappingsLocked(uint64_t offset, uint64_t len, RangeChangeOp op)
      TA_REQ(lock());

  // Mappings are keyed in the btree primarily by their offset, however as there can be
  // multiple mappings starting at the same base offset the address of the mapping object is used
  // as a tiebreaker.
  struct MappingKey {
    uint64_t object_offset;
    VmMapping* mapping;
    bool operator<(const MappingKey& a) const {
      if (object_offset != a.object_offset) {
        return object_offset < a.object_offset;
      }
      return mapping < a.mapping;
    }
    bool operator==(const MappingKey& a) const {
      return object_offset == a.object_offset && mapping == a.mapping;
    }
  };
  using MappingTree =
      btree::BTree<MappingKey, VmMapping*, VmMappingObserver, btree::GlobalSlabAllocator,
                   btree::DefaultTypeTraits<VmMapping*>, 512>;

 private:
  // Only constructed as the private base subobject of a VmObjectPaged (with kPaged set) or a
  // VmObjectPhysical (with kPaged clear); see the invariant above.
  explicit VmObject(uint32_t options);

  // Private destructor; runs as the base subobject destructor of the derived subtype, whose
  // deletion is driven by `fbl_recycle()`.
  ~VmObject();
  // Deletes the enclosing VmObjectPaged or VmObjectPhysical. This must stay equivalent to
  // `cpp_vm_object_paged_free` and `cpp_vm_object_physical_free` (and to the plain `delete` done by
  // `fbl::RefPtr<VmObjectPaged>` / `fbl::RefPtr<VmObjectPhysical>`), which destroy the concrete
  // type directly. Kept out of line so that the (cold) last-reference path does not bloat every
  // RefPtr<VmObject> release site, in C++ or (via cross-language LTO) in Rust.
  [[gnu::noinline]] void fbl_recycle();
  friend class fbl::Recyclable<VmObject>;
  friend void ::cpp_vm_object_free(VmObject*);
  friend void* ::cpp_vm_object_child_list_lock();
  friend void ::cpp_vm_object_copy_name_locked(VmObject*, const VmObject*);
  friend class VmDeferredDeleter;
  friend class VmObjectPaged;
  friend class VmObjectPhysical;
  // The Rust `VmObject` mirrors this layout (see vm_object_layout.h).
  friend struct VmObjectLayout;

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmObject);

  // Adds or removes this VMO from the Rust-owned global VMO list (`AllVmosList`). Both acquire
  // `AllVmosList::lock` (ordered before `lock()`, `ChildListLock`, and `ChildObserverLock`) and
  // must be called in blockable thread context without holding any of those locks.
  void AddToGlobalList();
  void RemoveFromGlobalList();

  // Performs the requested cache op against a physical address range. The requested physical range
  // must be accessible via the physmap.
  static void CacheOpPhys(paddr_t pa, uint64_t length, CacheOpType op,
                          ArchVmICacheConsistencyManager& cm);

  // magic value
  // LINT.IfChange(VmObjectLayout)
  fbl::Canary<fbl::magic("VMO_")> canary_;

  // Options is extended by the embedding subtypes (see `VmObjectPaged::k*`). VmObject only defines
  // one bit:
  static constexpr uint32_t kPaged = (1u << 0);
  const uint32_t options_;

  // Cache policy to use for mappings.
  arch_mmu_flags_t cache_policy_ TA_GUARDED(lock()) = ARCH_MMU_FLAG_CACHED;

  // list of every mapping
  MappingTree mapping_list_;

  // list of every child. Usage of this lock happens on VmObject creation/deletion in situations
  // where we are also either manipulating the heap and/or the AllVmosList lock. As such this lock
  // does not end up receiving any contention, due to both being an infrequent operation and already
  // effectively serialized by the aforementioned other global locks.
  // This lock is expected to be acquired after the VMO lock.
  DECLARE_SINGLETON_CRITICAL_MUTEX(ChildListLock);
  fbl::TaggedDoublyLinkedList<VmObject*, internal::ChildListTag> children_list_
      TA_GUARDED(ChildListLock::Get());

  // The user_id_ is semi-const in that it is set once, before the VMO becomes publicly visible, by
  // the dispatcher layer. While the dispatcher setting the ID and querying it is trivially
  // synchronized by the dispatcher, other parts of the VMO code (mostly debug related) may racily
  // inspect this ID before it gets set and so to avoid technical undefined behavior use a relaxed
  // atomic.
  RelaxedAtomic<uint64_t> user_id_ = 0;

  uint32_t mapping_list_len_ TA_GUARDED(lock()) = 0;
  uint32_t children_list_len_ TA_GUARDED(ChildListLock::Get()) = 0;

  // The user-friendly VMO name. For debug purposes only. That
  // is, there is no mechanism to get access to a VMO via this name.
  fbl::Name<ZX_MAX_NAME_LEN, fbl::ThreadSafe::No> name_ TA_GUARDED(lock());

  static constexpr uint64_t MAX_SIZE = VmPageList::MAX_SIZE;
  // Ensure that MAX_SIZE + kPageSize doesn't overflow so no VmObjects
  // need to worry about overflow for loop bounds.
  static_assert(MAX_SIZE <= RoundDownPageSize(UINT64_MAX) - kPageSize);
  static_assert(MAX_SIZE % kPageSize == 0);

  // Usage of this lock happens on VmObject creation/deletion in situations where we are also either
  // manipulating the heap and/or the AllVmosList lock. As such this lock does not end up receiving
  // any contention, due to both being an infrequent operation and already effectively serialized by
  // the aforementioned other global locks.
  // This lock is expected to be acquired before the VMO lock.
  DECLARE_SINGLETON_MUTEX(ChildObserverLock);

  // This member, if not null, is used to signal the user facing Dispatcher.
  VmObjectChildObserver* child_observer_ TA_GUARDED(ChildObserverLock::Get()) = nullptr;

  VmDeferredDeleter deferred_deleter_;

  // Node for the Rust-owned global VMO list (`AllVmosList` in //zircon/kernel/vm/vm_object.rs),
  // initialized and destroyed in Rust.
  [[maybe_unused]] OpaqueStorage<2 * sizeof(void*), alignof(void*)> global_list_node_;
  // LINT.ThenChange(
  //   //zircon/kernel/vm/include/vm/vm_object_layout.h:VmObjectLayout,
  //   //zircon/kernel/vm/vm_object.rs:VmObjectLayout,
  // )
};

static_assert(!ktl::is_polymorphic_v<VmObject>, "VmObject must not have a vtable");

namespace internal {
template <typename T>
struct VmObjectTypeTag;
template <>
struct VmObjectTypeTag<VmObjectPaged> {
  static constexpr bool PAGED = true;
};
template <>
struct VmObjectTypeTag<VmObjectPhysical> {
  static constexpr bool PAGED = false;
};
}  // namespace internal

template <typename T>
fbl::RefPtr<T> DownCastVmObject(fbl::RefPtr<VmObject> vmo) {
  if (vmo && likely(internal::VmObjectTypeTag<T>::PAGED == vmo->is_paged())) {
    return fbl::ImportFromRawPtr(T::FromVmObject(fbl::ExportToRawPtr(&vmo)));
  }
  return nullptr;
}

template <typename T>
inline T* DownCastVmObject(VmObject* vmo) {
  if (vmo && likely(internal::VmObjectTypeTag<T>::PAGED == vmo->is_paged())) {
    return T::FromVmObject(vmo);
  }
  return nullptr;
}

template <typename T>
inline const T* DownCastVmObject(const VmObject* vmo) {
  if (vmo && likely(internal::VmObjectTypeTag<T>::PAGED == vmo->is_paged())) {
    return T::FromVmObject(vmo);
  }
  return nullptr;
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_H_
