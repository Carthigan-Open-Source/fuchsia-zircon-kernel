// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_

#include <assert.h>
#include <lib/crypto/prng.h>
#include <zircon/types.h>

#include <arch/aspace.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/intrusive_wavl_tree.h>
#include <fbl/macros.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <vm/arch_vm_aspace.h>
#include <vm/attribution.h>
#include <vm/vm.h>
#include <vm/vm_constants.h>

class VmAddressRegion;
class VmMapping;
class VmAddressRegionOrMapping;

class VmObject;

class VmAspace;
extern "C" void cpp_vm_aspace_free(VmAspace* aspace);
extern "C" void cpp_vm_aspace_change_high_priority_count_locked(VmAspace* aspace, int64_t delta);
extern "C" void cpp_vm_aspace_kernel_aspace_init_pre_heap();
extern "C" void* cpp_vm_aspace_state(VmAspace* aspace);
extern "C" void* cpp_vm_aspace_canary(VmAspace* aspace);

// Layout of the Rust `VmAspaceState` (vm_aspace.rs), which owns the C++ objects below at these
// offsets. The aspace lock comes first; then come the Rust-defined fields
// (kVmAspaceStateRustHeadSize bytes), the region lock, the PRNG, the arch aspace and one more
// Rust-defined pointer. Rust asserts every value.
constexpr size_t kVmAspaceStateLockSize = sizeof(Lock<CriticalMutex>);
constexpr size_t kVmAspaceStateLockAlign = alignof(Lock<CriticalMutex>);
constexpr size_t kVmAspaceStateLockOffset = 0;
constexpr size_t kVmAspaceStateRegionLockOffset =
    kVmAspaceStateLockOffset + kVmAspaceStateLockSize + kVmAspaceStateRustHeadSize;
constexpr size_t kVmAspaceStateAlign = alignof(crypto::Prng);
constexpr size_t kVmAspaceStateAslrPrngOffset =
    (kVmAspaceStateRegionLockOffset + kVmAspaceStateLockSize + kVmAspaceStateAlign - 1) /
    kVmAspaceStateAlign * kVmAspaceStateAlign;
constexpr size_t kVmAspaceStateArchAspaceOffset =
    kVmAspaceStateAslrPrngOffset + sizeof(crypto::Prng);
constexpr size_t kVmAspaceStateRustTailOffset =
    kVmAspaceStateArchAspaceOffset + sizeof(ArchVmAspace);
constexpr size_t kVmAspaceStateSize =
    (kVmAspaceStateRustTailOffset + sizeof(void*) + kVmAspaceStateAlign - 1) / kVmAspaceStateAlign *
    kVmAspaceStateAlign;
static_assert(kVmAspaceStateRegionLockOffset % kVmAspaceStateLockAlign == 0);
static_assert(kVmAspaceStateArchAspaceOffset % alignof(ArchVmAspace) == 0);
static_assert(kVmAspaceStateRustTailOffset % alignof(void*) == 0);

class VmAspace : public fbl::DoublyLinkedListable<VmAspace*>, public fbl::RefCounted<VmAspace> {
 public:
  enum class Type : uint8_t {
    User = 0,
    Kernel,
    // You probably do not want to use LOW_KERNEL. It is primarily used for SMP bootstrap or EFI
    // to allow mappings of very low memory using the standard VMM subsystem.
    LowKernel,
    // Used to construct an address space representing hypervisor guest memory.
    GuestPhysical,
  };

  // Create an address space of the type specified in |type| with name |name|.
  //
  // Although reference counted, the returned VmAspace must be explicitly destroyed via Destroy.
  //
  // Returns null on failure (e.g. due to resource starvation).
  static fbl::RefPtr<VmAspace> Create(Type type, const char* name);

  // Create an address space of the type specified in |type| with name |name|.
  //
  // The returned aspace will start at |base| and span |size|.
  //
  // If |share_opt| is ShareOpt::Shared, we're creating a shared address space, and the underlying
  // ArchVmAspace will be initialized using the `InitShared` method instead of the normal
  // `Init` method.
  //
  // If |share_opt| is ShareOpt::Restricted, we're creating a restricted address space, and the
  // underlying ArchVmAspace will be initialized using the `InitRestricted` method.
  //
  // Although reference counted, the returned VmAspace must be explicitly destroyed via Destroy.
  //
  // Returns null on failure (e.g. due to resource starvation).
  enum class ShareOpt {
    None,
    Restricted,
    Shared,
  };
  static fbl::RefPtr<VmAspace> Create(vaddr_t base, size_t size, Type type, const char* name,
                                      ShareOpt share_opt);

  // Create a unified address space that consists of the given constituent address spaces.
  //
  // The passed in address spaces must meet the following criteria:
  // 1. They must manage non-overlapping regions.
  // 2. The shared VmAspace must have been created with the shared argument set to true.
  //
  // Although reference counted, the returned VmAspace must be explicitly destroyed via Destroy.
  // Note that it must be Destroy()'d before the shared and restricted VmAspaces; Destroy()'ing the
  // constituent VmAspaces before Destroy()'ing this one will trigger asserts.
  //
  // Returns null on failure (e.g. due to resource starvation).
  static fbl::RefPtr<VmAspace> CreateUnified(VmAspace* shared, VmAspace* restricted,
                                             const char* name);

  // Destroy this address space.
  //
  // Destroy does not free this object, but rather allows it to be freed when the last retaining
  // RefPtr is destroyed.
  zx_status_t Destroy();

  // simple accessors
  vaddr_t base() const;
  size_t size() const;
  const char* name() const;
  ArchVmAspace& arch_aspace() {
    return *state_member<ArchVmAspace>(kVmAspaceStateArchAspaceOffset);
  }
  bool is_user() const;

  // Get the root VMAR (briefly acquires the aspace lock)
  // May return nullptr if the aspace has been destroyed or is not yet initialized.
  fbl::RefPtr<VmAddressRegion> RootVmar();

  // Returns true if the address space has been destroyed.
  bool is_destroyed() const;

  // accessor for singleton kernel address space
  static VmAspace* kernel_aspace() { return kernel_aspace_; }

  // set the per thread aspace pointer to this
  void AttachToThread(Thread* t);

  void Dump(bool verbose) const;
  void DumpLocked(bool verbose) const TA_REQ(region_lock()) TA_REQ(lock());

  static void DropAllUserPageTables();
  void DropUserPageTables();

  static void DumpAllAspaces(bool verbose);

  // Harvests all accessed information across all user mappings and updates any page age
  // information for terminal mappings, and potentially harvests page tables depending on the
  // passed in action. This requires holding the aspaces_list_lock_ over the entire duration and
  // whilst not a commonly used lock this function should still only be called infrequently to
  // avoid monopolizing the lock.
  using NonTerminalAction = ArchVmAspace::NonTerminalAction;
  using TerminalAction = ArchVmAspace::TerminalAction;
  static void HarvestAllUserAccessedBits(NonTerminalAction non_terminal_action,
                                         TerminalAction terminal_action);

  // A collection of memory usage counts.
  struct vm_usage_t {
    // A count of bytes covered by VmMapping ranges.
    size_t mapped_bytes = 0;

    // For the fields below, a byte is considered committed if a VmMapping covers a range of a
    // VmObject that contains that byte's page, and the page has physical memory allocated to it.

    // A count of committed bytes that are only mapped into this address space and are not shared
    // between VMOs via copy-on-write.
    size_t private_bytes = 0;

    // A count of committed bytes that are mapped into this and at least one other address space, or
    // are shared between VMOs via copy-on-write (even if the VMOs are both mapped into this address
    // space).
    size_t shared_bytes = 0;

    // A number that estimates the fraction of shared_bytes that this address space is responsible
    // for keeping alive.
    //
    // An estimate of:
    //   For each shared, committed page:
    //   share_factor = (number of VMOs sharing this page) *
    //                  (number of address spaces mapping this page)
    //   scaled_shared_bytes += kPageSize / share_factor
    //
    // This number is strictly smaller than shared_bytes.
    vm::FractionalBytes scaled_shared_bytes{0};
  };

  // Counts memory usage under the VmAspace.
  zx_status_t GetMemoryUsage(vm_usage_t* usage);

  // Generates a soft fault against this aspace. This is similar to a PageFault except:
  //  * This aspace may not currently be active and this does not have to be called from the
  //    hardware exception handler.
  //  * May be invoked spuriously in situations where the hardware mappings would have prevented a
  //    real PageFault from occurring.
  // May block on page requests and must be called without locks held.
  zx_status_t SoftFault(vaddr_t va, uint flags);
  // Similar to SoftFault, but additionally takes a length indicating that the range of [va, va+len)
  // is expected to be accessed with |flags| after resolving this fault. The aspace can take this
  // range as a hint to attempt to preemptively avoid future faults.
  // There are no alignment restrictions on |va| or |len|, although it is assumed that |len| is
  // greater than zero.
  zx_status_t SoftFaultInRange(vaddr_t va, uint flags, size_t len);

  // Generates an accessed flag fault against this aspace. This is a specialized version of
  // SoftFault that will only resolve a potential missing access flag and nothing else.
  zx_status_t AccessedFault(vaddr_t va);

  // Page fault routine. Should only be called by the hypervisor or by Thread::Current::Fault.
  zx_status_t PageFault(vaddr_t va, uint flags);

  // Convenience method for traversing the tree of VMARs to find the deepest
  // VMAR in the tree that includes *va*.
  // Returns nullptr if the aspace has been destroyed or is not yet initialized.
  fbl::RefPtr<VmAddressRegionOrMapping> FindRegion(vaddr_t va);

  // For region creation routines
  static const uint VMM_FLAG_VALLOC_SPECIFIC = (1u << 0);  // allocate at specific address
  static const uint VMM_FLAG_COMMIT = (1u << 1);  // commit memory up front (no demand paging)

  // legacy functions to assist in the transition to VMARs
  // These all assume a flat VMAR structure in which all VMOs are mapped
  // as children of the root.  They will all assert if used on user aspaces
  // TODO(teisenbe): remove uses of these in favor of new VMAR interfaces
  zx_status_t AllocPhysical(const char* name, size_t size, void** ptr, uint8_t align_pow2,
                            paddr_t paddr, uint vmm_flags, arch_mmu_flags_t arch_mmu_flags);
  zx_status_t AllocContiguous(const char* name, size_t size, void** ptr, uint8_t align_pow2,
                              uint vmm_flags, arch_mmu_flags_t arch_mmu_flags);
  zx_status_t FreeRegion(vaddr_t va);

  // Internal use function for mapping VMOs.  Do not use.  This is exposed in
  // the public API purely for tests.
  zx_status_t MapObjectInternal(fbl::RefPtr<VmObject> vmo, const char* name, uint64_t offset,
                                size_t size, void** ptr, uint8_t align_pow2, uint vmm_flags,
                                arch_mmu_flags_t arch_mmu_flags);

  uintptr_t vdso_base_address() const;
  uintptr_t vdso_code_address() const;

  // Returns whether this aspace is currently set to be a high memory priority.
  bool IsHighMemoryPriority() const;

 protected:
  // Share the aspace lock with VmAddressRegion/VmMapping so they can serialize
  // changes to the aspace.
  friend class VmAddressRegionOrMapping;
  friend class VmAddressRegion;
  Lock<CriticalMutex>* lock() const {
    return state_member<Lock<CriticalMutex>>(kVmAspaceStateLockOffset);
  }
  Lock<CriticalMutex>& lock_ref() const TA_RET_CAP(lock()) { return *lock(); }
  Lock<CriticalMutex>* region_lock() const {
    return state_member<Lock<CriticalMutex>>(kVmAspaceStateRegionLockOffset);
  }
  Lock<CriticalMutex>& region_lock_ref() const TA_RET_CAP(region_lock()) { return *region_lock(); }

 private:
  friend lazy_init::Access;

  // Represents the ALSR configuration for a VmAspace. This is grouped in a struct so it can be
  // conveniently grouped together as it is const over the lifetime of a VmAspace.
  struct AslrConfig {
    bool enabled;
    uint8_t entropy_bits;
    uint8_t compact_entropy_bits;
    // We record the PRNG seed to enable reproducible debugging.
    uint8_t seed[crypto::Prng::kMinEntropy];
  };

  // can only be constructed via factory or LazyInit
  VmAspace(vaddr_t base, size_t size, Type type, const AslrConfig& aslr_config, const char* name);

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmAspace);

  // private destructor that can only be used from the ref ptr
  ~VmAspace();
  friend fbl::RefPtr<VmAspace>;
  friend void ::cpp_vm_aspace_free(VmAspace* aspace);
  friend void ::cpp_vm_aspace_change_high_priority_count_locked(VmAspace* aspace, int64_t delta);
  friend void* ::cpp_vm_aspace_state(VmAspace* aspace);
  friend void* ::cpp_vm_aspace_canary(VmAspace* aspace);

  // complete initialization, may fail in OOM cases
  zx_status_t Init(ShareOpt share_opt);

  void InitializeAslr();

  static AslrConfig CreateAslrConfig(Type type);

  // Increments or decrements the priority count of this aspace. The high priority count is used to
  // control active page table reclamation, and applies to the whole aspace. The count is never
  // allowed to go negative and so callers must only subtract what they have already added. Further,
  // callers are required to remove any additions before the aspace is destroyed.
  void ChangeHighPriorityCountLocked(int64_t delta) TA_REQ(lock());

  // Returns whether this aspace is a guest physical address space.
  // TODO(https://fxbug.dev/42054461): Rationalize usage of `is_user` and `is_guest_physical`.
  bool is_guest_physical() const;

  using ArchUnmapOptions = ArchVmAspaceInterface::ArchUnmapOptions;

  fbl::RefPtr<VmAddressRegion> RootVmarLocked() TA_REQ(lock());

  // Internal helper for resolving page faults. Takes an aligned va.
  zx_status_t PageFaultInternal(vaddr_t va, uint flags, size_t additional_pages);

  void AssertCanary() const;
  Type type() const;
  bool aspace_destroyed_locked() const TA_REQ(lock());
  void set_aspace_destroyed_locked() TA_REQ(lock());
  const uint8_t* aslr_seed() const;
  fbl::RefPtr<VmAddressRegion>& root_vmar_locked() TA_REQ(lock());
  const fbl::RefPtr<VmAddressRegion>& root_vmar_locked() const TA_REQ(lock());
  VmMapping*& last_fault_locked() TA_REQ(lock());
  fbl::RefPtr<VmMapping>& vdso_code_mapping_locked() TA_REQ(lock());
  const fbl::RefPtr<VmMapping>& vdso_code_mapping_locked() const TA_REQ(lock());

  // Rust canary, first so that it fills the hole after the reference count.
  OpaqueStorage<kVmAspaceCanarySize, kVmAspaceCanaryAlign> canary_storage_;
  OpaqueStorage<kVmAspaceStateSize, kVmAspaceStateAlign> opaque_storage_;

  // Returns the C++ object that the Rust state holds at `offset`.
  template <typename T>
  T* state_member(size_t offset) const {
    return reinterpret_cast<T*>(const_cast<ktl::byte*>(opaque_storage_.bytes) + offset);
  }

  crypto::Prng& aslr_prng() { return *state_member<crypto::Prng>(kVmAspaceStateAslrPrngOffset); }

  DECLARE_SINGLETON_MUTEX(AspaceListLock);
  static fbl::DoublyLinkedList<VmAspace*> aspaces_list_ TA_GUARDED(AspaceListLock::Get());
  uint8_t& pt_harvest_since_active_locked() TA_REQ(AspaceListLock::Get());

  // initialization routines need to construct the singleton kernel address space
  // at a particular points in the bootup process
  static void KernelAspaceInitPreHeap();
  static VmAspace* kernel_aspace_;
  friend void ::cpp_vm_aspace_kernel_aspace_init_pre_heap();
};

extern "C" {
void rust_vm_aspace_state_init(void* canary_storage, void* storage, vaddr_t base, size_t size,
                               VmAspace::Type type, const void* aslr_config, const char* name,
                               uint8_t arch_flags);
void rust_vm_aspace_destruct(void* canary_storage, void* storage);
bool rust_vm_aspace_state_aspace_destroyed(void* storage);
fbl::RefPtr<VmAddressRegion>* rust_vm_aspace_state_root_vmar(void* storage);
fbl::RefPtr<VmMapping>* rust_vm_aspace_state_vdso_code_mapping(void* storage);
void rust_vm_aspace_assert_canary(const VmAspace* aspace);
vaddr_t rust_vm_aspace_base(const VmAspace* aspace);
size_t rust_vm_aspace_size(const VmAspace* aspace);
const char* rust_vm_aspace_name(const VmAspace* aspace);
VmAspace::Type rust_vm_aspace_type(const VmAspace* aspace);
bool rust_vm_aspace_is_user(const VmAspace* aspace);
const uint8_t* rust_vm_aspace_aslr_seed(const VmAspace* aspace);
bool rust_vm_aspace_aspace_destroyed_locked(const VmAspace* aspace);
void rust_vm_aspace_set_aspace_destroyed_locked(VmAspace* aspace);
uint8_t* rust_vm_aspace_pt_harvest_since_active_locked(VmAspace* aspace);
bool rust_vm_aspace_is_high_memory_priority(const VmAspace* aspace);
int64_t rust_vm_aspace_high_priority_count_fetch_add(const VmAspace* aspace, int64_t delta);
fbl::RefPtr<VmAddressRegion>* rust_vm_aspace_root_vmar_ptr_locked(const VmAspace* aspace);
VmMapping** rust_vm_aspace_last_fault_ptr_locked(VmAspace* aspace);
fbl::RefPtr<VmMapping>* rust_vm_aspace_vdso_code_mapping_ptr_locked(const VmAspace* aspace);
bool rust_vm_aspace_is_guest_physical(const VmAspace* aspace);
}

inline vaddr_t VmAspace::base() const { return rust_vm_aspace_base(this); }
inline size_t VmAspace::size() const { return rust_vm_aspace_size(this); }
inline const char* VmAspace::name() const { return rust_vm_aspace_name(this); }
inline bool VmAspace::is_user() const { return rust_vm_aspace_is_user(this); }
inline VmMapping*& VmAspace::last_fault_locked() {
  return *rust_vm_aspace_last_fault_ptr_locked(this);
}
inline fbl::RefPtr<VmMapping>& VmAspace::vdso_code_mapping_locked() {
  return *rust_vm_aspace_vdso_code_mapping_ptr_locked(this);
}
inline const fbl::RefPtr<VmMapping>& VmAspace::vdso_code_mapping_locked() const {
  return *rust_vm_aspace_vdso_code_mapping_ptr_locked(this);
}
inline bool VmAspace::is_guest_physical() const { return rust_vm_aspace_is_guest_physical(this); }
inline void VmAspace::AssertCanary() const { rust_vm_aspace_assert_canary(this); }
inline VmAspace::Type VmAspace::type() const { return rust_vm_aspace_type(this); }
inline bool VmAspace::aspace_destroyed_locked() const {
  return rust_vm_aspace_aspace_destroyed_locked(this);
}
inline void VmAspace::set_aspace_destroyed_locked() {
  rust_vm_aspace_set_aspace_destroyed_locked(this);
}
inline uint8_t& VmAspace::pt_harvest_since_active_locked() {
  return *rust_vm_aspace_pt_harvest_since_active_locked(this);
}
inline const uint8_t* VmAspace::aslr_seed() const { return rust_vm_aspace_aslr_seed(this); }
inline fbl::RefPtr<VmAddressRegion>& VmAspace::root_vmar_locked() {
  return *rust_vm_aspace_root_vmar_ptr_locked(this);
}
inline const fbl::RefPtr<VmAddressRegion>& VmAspace::root_vmar_locked() const {
  return *rust_vm_aspace_root_vmar_ptr_locked(this);
}

inline bool VmAspace::IsHighMemoryPriority() const {
  return rust_vm_aspace_is_high_memory_priority(this);
}

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_
