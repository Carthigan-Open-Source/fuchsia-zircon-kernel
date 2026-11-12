// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_aspace.h"

#include <assert.h>
#include <lib/boot-options/boot-options.h>
#include <lib/counters.h>
#include <lib/crypto/global_prng.h>
#include <lib/crypto/prng.h>
#include <lib/ktrace.h>
#include <lib/lazy_init/lazy_init.h>
#include <lib/page/size.h>
#include <lib/zircon-internal/macros.h>
#include <stdlib.h>
#include <trace.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <arch/kernel_aspace.h>
#include <fbl/alloc_checker.h>
#include <fbl/intrusive_double_list.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/algorithm.h>
#include <vm/vm.h>
#include <vm/vm_address_region.h>

#include "vm_priv.h"

#include <ktl/enforce.h>

static_assert(sizeof(fbl::RefPtr<VmMapping>) == sizeof(VmMapping*));
static_assert(alignof(fbl::RefPtr<VmMapping>) == alignof(VmMapping*));
static_assert(sizeof(fbl::RefPtr<VmAddressRegion>) == sizeof(VmAddressRegion*));
static_assert(alignof(fbl::RefPtr<VmAddressRegion>) == alignof(VmAddressRegion*));

#define LOCAL_TRACE VM_GLOBAL_TRACE(0)

#define GUEST_PHYSICAL_ASPACE_BASE 0UL
#define GUEST_PHYSICAL_ASPACE_SIZE (1UL << MMU_GUEST_SIZE_SHIFT)

// pointer to a singleton kernel address space
VmAspace* VmAspace::kernel_aspace_ = nullptr;

// singleton list of all aspaces in the system.
fbl::DoublyLinkedList<VmAspace*> VmAspace::aspaces_list_ = {};

namespace {

KCOUNTER(vm_aspace_accessed_harvests_performed, "vm.aspace.accessed_harvest.performed")
KCOUNTER(vm_aspace_accessed_harvests_skipped, "vm.aspace.accessed_harvest.skipped")

// the singleton kernel address space
lazy_init::LazyInit<VmAspace, lazy_init::CheckType::None, lazy_init::Destructor::Disabled>
    g_kernel_aspace;

// simple test routines
// Returns true if the base + size is valid for the given |type|.
inline bool is_valid_for_type(vaddr_t base, size_t size, VmAspace::Type type) {
  if (base + size < base) {
    return false;
  }

  vaddr_t min = 0;
  vaddr_t max = 0;
  switch (type) {
    case VmAspace::Type::User:
      min = USER_ASPACE_BASE;
      max = USER_ASPACE_BASE + USER_ASPACE_SIZE;
      break;
    case VmAspace::Type::Kernel:
      min = KERNEL_ASPACE_BASE;
      max = KERNEL_ASPACE_BASE + KERNEL_ASPACE_SIZE;
      break;
    case VmAspace::Type::LowKernel:
      min = 0;
      max = USER_ASPACE_BASE + USER_ASPACE_SIZE;
      break;
    case VmAspace::Type::GuestPhysical:
      min = GUEST_PHYSICAL_ASPACE_BASE;
      max = GUEST_PHYSICAL_ASPACE_BASE + GUEST_PHYSICAL_ASPACE_SIZE;
      break;
    default:
      panic("Invalid aspace type");
  }
  return base >= min && base + size <= max;
}

arch_mmu_flags_t arch_aspace_flags_from_type(VmAspace::Type type) {
  bool is_high_kernel = type == VmAspace::Type::Kernel;
  bool is_guest = type == VmAspace::Type::GuestPhysical;
  return (is_high_kernel ? ARCH_ASPACE_FLAG_KERNEL : 0u) | (is_guest ? ARCH_ASPACE_FLAG_GUEST : 0u);
}

}  // namespace

// Called once at boot to initialize the singleton kernel address
// space. Thread safety analysis is disabled since we don't need to
// lock yet.
void VmAspace::KernelAspaceInitPreHeap() TA_NO_THREAD_SAFETY_ANALYSIS {
  g_kernel_aspace.Initialize(KERNEL_ASPACE_BASE, KERNEL_ASPACE_SIZE, VmAspace::Type::Kernel,
                             CreateAslrConfig(VmAspace::Type::Kernel), "kernel");

  g_kernel_aspace->Adopt();

  *rust_vm_aspace_state_root_vmar(&g_kernel_aspace->opaque_storage_) =
      fbl::AdoptRef(rust_vm_address_region_kernel_root_init(&g_kernel_aspace.Get()));

  zx_status_t status = g_kernel_aspace->Init(ShareOpt::None);
  ASSERT(status == ZX_OK);

  // save a pointer to the singleton kernel address space
  VmAspace::kernel_aspace_ = &g_kernel_aspace.Get();
  aspaces_list_.push_front(kernel_aspace_);
}

__NO_INLINE VmAspace::VmAspace(vaddr_t base, size_t size, Type type, const AslrConfig& aslr_config,
                               const char* name) {
  rust_vm_aspace_state_init(&canary_storage_, &opaque_storage_, base, size, type, &aslr_config,
                            name, arch_aspace_flags_from_type(type));

  LTRACEF("%p '%s'\n", this, this->name());
}

zx_status_t VmAspace::Init(ShareOpt share_opt) {
  AssertCanary();

  LTRACEF("%p '%s'\n", this, name());

  // initialize the architecturally specific part
  zx_status_t status;
  if (share_opt == ShareOpt::Shared) {
    status = arch_aspace().InitShared();
  } else if (share_opt == ShareOpt::Restricted) {
    status = arch_aspace().InitRestricted();
  } else {
    status = arch_aspace().Init();
  }
  if (status != ZX_OK) {
    return status;
  }

  InitializeAslr();

  Guard<CriticalMutex> region_guard{region_lock()};
  Guard<CriticalMutex> guard{lock()};

  if (likely(!root_vmar_locked())) {
    return VmAddressRegion::CreateRootLocked(*this, VMAR_FLAG_CAN_MAP_SPECIFIC,
                                             &root_vmar_locked());
  }
  return ZX_OK;
}

fbl::RefPtr<VmAspace> VmAspace::CreateUnified(VmAspace* shared, VmAspace* restricted,
                                              const char* name) {
  const VmAspace::Type type = VmAspace::Type::User;
  fbl::AllocChecker ac;
  // Unified aspaces are initialized with a base and size of 0 to signify that they do not manage
  // any mappings themselves. It also provides an extra layer of security in that any operation on
  // a unified aspace will fail to do a range check.
  auto aspace = fbl::AdoptRef(new (&ac) VmAspace(0, 0, type, CreateAslrConfig(type), name));
  if (!ac.check()) {
    return nullptr;
  }

  // Initialize the arch specific component to our address space.
  zx_status_t status =
      aspace->arch_aspace().InitUnified(shared->arch_aspace(), restricted->arch_aspace());
  if (status != ZX_OK) {
    status = aspace->Destroy();
    DEBUG_ASSERT(status == ZX_OK);
    return nullptr;
  }

  // Add it to the global list.
  {
    Guard<Mutex> guard{AspaceListLock::Get()};
    aspaces_list_.push_back(aspace.get());
  }

  return aspace;
}

fbl::RefPtr<VmAspace> VmAspace::Create(vaddr_t base, size_t size, Type type, const char* name,
                                       ShareOpt share_opt) {
  LTRACEF("type %u, name '%s'\n", static_cast<uint>(type), name);

  if (!is_valid_for_type(base, size, type)) {
    return nullptr;
  }

  fbl::AllocChecker ac;
  auto aspace = fbl::AdoptRef(new (&ac) VmAspace(base, size, type, CreateAslrConfig(type), name));
  if (!ac.check()) {
    return nullptr;
  }

  // initialize the arch specific component to our address space
  zx_status_t status = aspace->Init(share_opt);
  if (status != ZX_OK) {
    status = aspace->Destroy();
    DEBUG_ASSERT(status == ZX_OK);
    return nullptr;
  }

  // add it to the global list
  {
    Guard<Mutex> guard{AspaceListLock::Get()};
    aspaces_list_.push_back(aspace.get());
  }

  // return a ref pointer to the aspace
  return aspace;
}

fbl::RefPtr<VmAspace> VmAspace::Create(Type type, const char* name) {
  vaddr_t base;
  size_t size;
  switch (type) {
    case Type::User:
      base = USER_ASPACE_BASE;
      size = USER_ASPACE_SIZE;
      break;
    case Type::Kernel:
      base = KERNEL_ASPACE_BASE;
      size = KERNEL_ASPACE_SIZE;
      break;
    case Type::LowKernel:
      base = 0;
      size = USER_ASPACE_BASE + USER_ASPACE_SIZE;
      break;
    case Type::GuestPhysical:
      base = GUEST_PHYSICAL_ASPACE_BASE;
      size = GUEST_PHYSICAL_ASPACE_SIZE;
      break;
    default:
      panic("Invalid aspace type");
  }

  return Create(base, size, type, name, ShareOpt::None);
}

VmAspace::~VmAspace() {
  AssertCanary();
  LTRACEF("%p '%s'\n", this, name());

  // pop it out of the global aspace list
  {
    Guard<Mutex> guard{AspaceListLock::Get()};
    if (this->InContainer()) {
      aspaces_list_.erase(*this);
    }
  }

  // we have to have already been destroyed before freeing
  DEBUG_ASSERT(rust_vm_aspace_state_aspace_destroyed(&opaque_storage_));

  // destroy the arch portion of the aspace
  // TODO(teisenbe): Move this to Destroy().  Currently can't move since
  // ProcessDispatcher calls Destroy() from the context of a thread in the
  // aspace and HarvestAllUserPageTables assumes the arch_aspace is valid if
  // the aspace is in the global list.
  zx_status_t status = arch_aspace().Destroy();
  DEBUG_ASSERT(status == ZX_OK);

  DEBUG_ASSERT(!IsHighMemoryPriority());

  // The Rust state does not drop the vDSO mapping and the root VMAR, so release them before it is
  // destroyed.
  rust_vm_aspace_state_vdso_code_mapping(&opaque_storage_)->reset();
  rust_vm_aspace_state_root_vmar(&opaque_storage_)->reset();
  rust_vm_aspace_destruct(&canary_storage_, &opaque_storage_);
}

fbl::RefPtr<VmAddressRegion> VmAspace::RootVmar() {
  return fbl::ImportFromRawPtr(rust_vm_aspace_root_vmar(this));
}

zx_status_t VmAspace::Destroy() {
  AssertCanary();
  LTRACEF("%p '%s'\n", this, name());

  Guard<CriticalMutex> region_guard{region_lock()};
  Guard<CriticalMutex> guard{lock()};

  // Don't let a vDSO mapping prevent destroying a VMAR
  // when the whole process is being destroyed.
  vdso_code_mapping_locked().reset();

  // tear down and free all of the regions in our address space
  if (root_vmar_locked()) {
    AssertHeld(root_vmar_locked()->region_lock_ref());
    AssertHeld(root_vmar_locked()->lock_ref());
    zx_status_t status = root_vmar_locked()->DestroyLocked();
    if (status != ZX_OK && status != ZX_ERR_BAD_STATE) {
      return status;
    }
  }
  set_aspace_destroyed_locked();

  root_vmar_locked().reset();

  // Now that we've removed all mappings we can put the arch aspace into a sort of read-only mode.
  //
  // TODO(https://fxbug.dev/42159319): Once https://fxbug.dev/42159319 is resolved, this call (and
  // the DisableUpdates feature) can be removed.
  arch_aspace().DisableUpdates();

  return ZX_OK;
}

bool VmAspace::is_destroyed() const { return rust_vm_aspace_is_destroyed(this); }

zx_status_t VmAspace::AllocPhysical(const char* name, size_t size, void** ptr, uint8_t align_pow2,
                                    paddr_t paddr, uint vmm_flags,
                                    arch_mmu_flags_t arch_mmu_flags) {
  return rust_vm_aspace_alloc_physical(this, name, size, ptr, align_pow2, paddr, vmm_flags,
                                       arch_mmu_flags);
}

fbl::RefPtr<VmAddressRegionOrMapping> VmAspace::FindRegion(vaddr_t va) {
  return fbl::ImportFromRawPtr(rust_vm_aspace_find_region(this, va));
}

zx_status_t VmAspace::PageFault(vaddr_t va, uint flags) {
  return rust_vm_aspace_page_fault(this, va, flags);
}

zx_status_t VmAspace::SoftFault(vaddr_t va, uint flags) {
  return rust_vm_aspace_soft_fault(this, va, flags);
}

zx_status_t VmAspace::SoftFaultInRange(vaddr_t va, uint flags, size_t len) {
  return rust_vm_aspace_soft_fault_in_range(this, va, flags, len);
}

zx_status_t VmAspace::AccessedFault(vaddr_t va) { return rust_vm_aspace_accessed_fault(this, va); }

void VmAspace::Dump(bool verbose) const { rust_vm_aspace_dump(this, verbose); }

void VmAspace::DumpAllAspaces(bool verbose) {
  Guard<Mutex> guard{AspaceListLock::Get()};

  for (const auto& a : aspaces_list_) {
    a.Dump(verbose);
  }
}

VmAspace::AslrConfig VmAspace::CreateAslrConfig(Type type) {
  // As documented in //docs/gen/boot-options.md.
  static constexpr uint8_t kMaxAslrEntropy = 36;

  VmAspace::AslrConfig config = {};

  config.enabled = type == Type::User && !BootOptions::Get()->aslr_disabled;
  if (config.enabled) {
    config.entropy_bits = ktl::min(BootOptions::Get()->aslr_entropy_bits, kMaxAslrEntropy);
    config.compact_entropy_bits = 0;
  }

  crypto::global_prng::GetInstance()->Draw(config.seed, sizeof(config.seed));

  return config;
}

void VmAspace::InitializeAslr() {
  static_assert(sizeof(AslrConfig::seed) == crypto::Prng::kMinEntropy);
  aslr_prng().AddEntropy(aslr_seed(), sizeof(AslrConfig::seed));
}

uintptr_t VmAspace::vdso_code_address() const { return rust_vm_aspace_vdso_code_address(this); }

void VmAspace::DropAllUserPageTables() {
  Guard<Mutex> guard{AspaceListLock::Get()};

  for (auto& a : aspaces_list_) {
    a.DropUserPageTables();
  }
}

void VmAspace::DropUserPageTables() { rust_vm_aspace_drop_user_page_tables(this); }

void VmAspace::HarvestAllUserAccessedBits(NonTerminalAction non_terminal_action,
                                          TerminalAction terminal_action) {
  VM_KTRACE_DURATION(2, "VmAspace::HarvestAllUserAccessedBits");
  Guard<Mutex> guard{AspaceListLock::Get()};

  for (auto& a : aspaces_list_) {
    if (a.is_user() && a.size() > 0) {
      // Forbid PT reclamation and accessed bit harvesting on high priority aspaces.
      if (a.IsHighMemoryPriority()) {
        continue;
      }
      // The arch_aspace is only destroyed in the VmAspace destructor *after* the aspace is removed
      // from the aspaces list. As we presently hold the AspaceListLock::Get() we know that this
      // destructor has not completed, and so the arch_aspace has not been destroyed. Even if the
      // actual VmAspace has been destroyed, it is still completely safe to walk to the hardware
      // page tables, there just will not be anything there.
      // First we always check ActiveSinceLastCheck (even if we could separately infer that we have
      // to do a harvest) in order to clear the state from it.
      bool harvest = true;
      if (a.arch_aspace().AccessedSinceLastCheck(
              terminal_action == TerminalAction::UpdateAgeAndHarvest ? true : false)) {
        // The aspace has been accessed since some kind of harvest last happened, so we must do a
        // new one. Reset our counter of how many pt reclamations we've done based on what kind scan
        // this is.
        if (non_terminal_action == NonTerminalAction::FreeUnaccessed) {
          // This is set to one since we haven't yet performed the harvest, and so if next time the
          // call to ActiveSinceLastCheck() returns false, then it will be true that one harvest has
          // been done since last active. Alternative if next time ActiveSinceLastCheck() returns
          // true, then we'll just re-set this back to 1 again.
          a.pt_harvest_since_active_locked() = 1;
        } else {
          a.pt_harvest_since_active_locked() = 0;
        }
      } else if (non_terminal_action == NonTerminalAction::FreeUnaccessed &&
                 a.pt_harvest_since_active_locked() < 2) {
        // The aspace hasn't been active, but we haven't yet performed two successive pt
        // reclamations. Since the first pt reclamation only removes accessed information, the
        // second is needed to actually do the reclamation.
        a.pt_harvest_since_active_locked()++;
      } else {
        // Either this is not a request to harvest pt information, or enough pt harvesting has been
        // done, and so we can skip as the aspace should now be at a fixed point with no new
        // information.
        harvest = false;
      }
      if (harvest) {
        [[maybe_unused]] zx_status_t result = a.arch_aspace().HarvestAccessed(
            a.base(), a.size() / kPageSize, non_terminal_action, terminal_action);
        DEBUG_ASSERT(result == ZX_OK);
        vm_aspace_accessed_harvests_performed.Add(1);
      } else {
        vm_aspace_accessed_harvests_skipped.Add(1);
      }
    }
  }
}
