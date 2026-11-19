// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_

#include <lib/crypto/prng.h>
#include <zircon/types.h>

#include <arch/aspace.h>
#include <fbl/macros.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <vm/arch_vm_aspace.h>
#include <vm/vm.h>
#include <vm/vm_constants.h>

class VmAddressRegion;
class VmAddressRegionOrMapping;

class VmAspace;
extern "C" void cpp_vm_aspace_free(VmAspace* aspace);
extern "C" void* cpp_vm_aspace_state(VmAspace* aspace);
extern "C" void* cpp_vm_aspace_canary(VmAspace* aspace);
extern "C" VmAspace* cpp_vm_aspace_new(vaddr_t base, size_t size, uint8_t type, const char* name,
                                       size_t name_len);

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

class VmAspace : public fbl::RefCounted<VmAspace> {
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

  // Destroy this address space.
  //
  // Destroy does not free this object, but rather allows it to be freed when the last retaining
  // RefPtr is destroyed.
  zx_status_t Destroy();

  // simple accessors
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
  static VmAspace* kernel_aspace();

  // Convenience method for traversing the tree of VMARs to find the deepest
  // VMAR in the tree that includes *va*.
  // Returns nullptr if the aspace has been destroyed or is not yet initialized.
  fbl::RefPtr<VmAddressRegionOrMapping> FindRegion(vaddr_t va);

  // legacy functions to assist in the transition to VMARs
  // These all assume a flat VMAR structure in which all VMOs are mapped
  // as children of the root.  They will all assert if used on user aspaces
  // TODO(teisenbe): remove uses of these in favor of new VMAR interfaces
  zx_status_t AllocPhysical(const char* name, size_t size, void** ptr, uint8_t align_pow2,
                            paddr_t paddr, uint vmm_flags, arch_mmu_flags_t arch_mmu_flags);

 protected:
  // Share the aspace lock with VmAddressRegion/VmMapping so they can serialize
  // changes to the aspace.
  friend class VmAddressRegionOrMapping;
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

  // can only be constructed via cpp_vm_aspace_new or cpp_vm_aspace_construct
  VmAspace(vaddr_t base, size_t size, Type type, const char* name, size_t name_len);

  DISALLOW_COPY_ASSIGN_AND_MOVE(VmAspace);

  // private destructor that can only be used from the ref ptr
  ~VmAspace();
  friend fbl::RefPtr<VmAspace>;
  friend void ::cpp_vm_aspace_free(VmAspace* aspace);
  friend void* ::cpp_vm_aspace_state(VmAspace* aspace);
  friend void* ::cpp_vm_aspace_canary(VmAspace* aspace);
  friend VmAspace* ::cpp_vm_aspace_new(vaddr_t base, size_t size, uint8_t type, const char* name,
                                       size_t name_len);

  // Rust canary, first so that it fills the hole after the reference count.
  OpaqueStorage<kVmAspaceCanarySize, kVmAspaceCanaryAlign> canary_storage_;
  OpaqueStorage<kVmAspaceStateSize, kVmAspaceStateAlign> opaque_storage_;

  // Returns the C++ object that the Rust state holds at `offset`.
  template <typename T>
  T* state_member(size_t offset) const {
    return reinterpret_cast<T*>(const_cast<ktl::byte*>(opaque_storage_.bytes) + offset);
  }
};

extern "C" {
void rust_vm_aspace_state_init(void* canary_storage, void* storage, vaddr_t base, size_t size,
                               VmAspace::Type type, const char* name, size_t name_len);
VmAspace* rust_vm_aspace_create(VmAspace::Type type, const char* name);
VmAspace* rust_vm_aspace_create_with_opts(vaddr_t base, size_t size, VmAspace::Type type,
                                          const char* name, VmAspace::ShareOpt share_opt);
void rust_vm_aspace_destruct(VmAspace* aspace);
zx_status_t rust_vm_aspace_destroy(VmAspace* aspace);
VmAspace* rust_vm_aspace_kernel_aspace();
const char* rust_vm_aspace_name(const VmAspace* aspace);
bool rust_vm_aspace_is_user(const VmAspace* aspace);
zx_status_t rust_vm_aspace_alloc_physical(VmAspace* aspace, const char* name, size_t size,
                                          void** ptr, uint8_t align_pow2, paddr_t paddr,
                                          uint vmm_flags, arch_mmu_flags_t arch_mmu_flags);
VmAddressRegionOrMapping* rust_vm_aspace_find_region(VmAspace* aspace, vaddr_t va);
bool rust_vm_aspace_is_destroyed(const VmAspace* aspace);
VmAddressRegion* rust_vm_aspace_root_vmar(VmAspace* aspace);
}

inline const char* VmAspace::name() const { return rust_vm_aspace_name(this); }
inline bool VmAspace::is_user() const { return rust_vm_aspace_is_user(this); }
inline VmAspace* VmAspace::kernel_aspace() { return rust_vm_aspace_kernel_aspace(); }

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_ASPACE_H_
