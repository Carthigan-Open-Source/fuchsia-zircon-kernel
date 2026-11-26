// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_HYPERVISOR_H_
#define ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_HYPERVISOR_H_

#include <lib/object-constants.h>
#include <lib/zx/result.h>
#include <zircon/syscalls/hypervisor.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <arch/arm64/hypervisor/el2_state.h>
#include <bitmap/raw-bitmap.h>
#include <bitmap/storage.h>
#include <hypervisor/aspace.h>
#include <hypervisor/interrupt_tracker.h>
#include <hypervisor/page.h>
#include <hypervisor/trap_map.h>
#include <kernel/auto_preempt_disabler.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/unique_ptr.h>

static constexpr uint8_t kNumGroups = 2;
// See CoreLink GIC-400, Section 2.3.2 PPIs.
static constexpr uint32_t kMaintenanceVector = 25;
static constexpr uint32_t kTimerVector = 27;
static constexpr uint16_t kNumInterrupts = 256;
static_assert(kMaintenanceVector < kNumInterrupts, "Maintenance vector is out of range");
static_assert(kTimerVector < kNumInterrupts, "Timer vector is out of range");

typedef struct zx_port_packet zx_port_packet_t;
enum class InterruptState : uint8_t;
class VpidAllocator;

extern "C" {
// TODO(https://fxbug.dev/572853263): Remove once vcpu.cc is ported to Rust.
zx_status_t rust_vpid_allocator_try_alloc(VpidAllocator* allocator, uint16_t* out);
zx_status_t rust_vpid_allocator_free(VpidAllocator* allocator, uint16_t vpid);
}  // extern "C"

// Allocates the VPIDs of a guest's VCPUs.
//
// This is a facade over the Rust `VpidAllocator` in arch/arm64/hypervisor/guest.rs, which is stored
// in place in `storage_`.
class VpidAllocator {
 public:
  VpidAllocator() = delete;
  ~VpidAllocator() = delete;

  // The Rust `VpidAllocator` is pinned in place in `storage_`, so it must never be copied or moved.
  VpidAllocator(const VpidAllocator&) = delete;
  VpidAllocator(VpidAllocator&&) = delete;
  VpidAllocator& operator=(const VpidAllocator&) = delete;
  VpidAllocator& operator=(VpidAllocator&&) = delete;

  zx::result<uint16_t> TryAlloc() {
    uint16_t vpid = 0;
    if (zx_status_t status = rust_vpid_allocator_try_alloc(this, &vpid); status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(vpid);
  }
  zx::result<> Free(uint16_t vpid) { return zx::make_result(rust_vpid_allocator_free(this, vpid)); }

 private:
  // The number of `usize` words in the Rust bitmap, which holds a bit for each VPID in
  // [0, Guest::kMaxGuestVcpus). The size and alignment of `VpidAllocator` are asserted against the
  // Rust type in arch/arm64/hypervisor/guest.rs.
  static constexpr size_t kBitmapWords = 1;

  // The Rust `VpidAllocator` holds a lockdep-tracked `Mutex` (prefixed by a lock class ID when
  // lockdep is enabled), a `usize` search hint, and a bitmap of a `usize` size and `kBitmapWords`
  // `usize` words.
  static constexpr size_t kStorageSize =
      kLockClassIdSize + sizeof(Mutex) + sizeof(size_t) + ((1 + kBitmapWords) * sizeof(size_t));

  [[maybe_unused]] OpaqueStorage<kStorageSize, 8> storage_{};
};

static_assert(alignof(VpidAllocator) == 8);

// Represents a guest within the hypervisor.
//
// This is a layout-compatible view of the Rust `Guest` in arch/arm64/hypervisor/guest.rs, which
// creates and destroys guests. As Rust may hold a shared reference to the guest concurrently, C++
// must only mutate it through Rust exports that take shared references (e.g. the
// `GuestPhysicalAspace`, `TrapMap` and `VpidAllocator` facade methods).
class Guest {
 public:
  // Maximum VCPUs per guest.
  static constexpr size_t kMaxGuestVcpus = 8;

  Guest() = delete;
  Guest(const Guest&) = delete;
  Guest(Guest&&) = delete;
  Guest& operator=(const Guest&) = delete;
  Guest& operator=(Guest&&) = delete;

  ~Guest() = delete;

  hypervisor::GuestPhysicalAspace& AddressSpace() { return gpa_; }
  hypervisor::TrapMap& Traps() { return traps_; }

  zx::result<uint16_t> AllocVpid() { return vpid_allocator_.TryAlloc(); }
  zx::result<> FreeVpid(uint16_t id) { return vpid_allocator_.Free(id); }

 private:
  [[maybe_unused]] uint16_t vmid_;
  hypervisor::GuestPhysicalAspace gpa_;
  hypervisor::TrapMap traps_;
  VpidAllocator vpid_allocator_;
};

// Stores the state of the GICH across VM exits.
class GichState {
 public:
  GichState();

  bool Pending() { return interrupt_tracker_.Pending(); }
  bool Pop(uint32_t* vector) { return interrupt_tracker_.Pop(vector); }
  zx::result<> Interrupt(uint32_t vector) { return interrupt_tracker_.Interrupt(vector); }
  void Cancel() { interrupt_tracker_.Cancel(); }

  bool IsUsingListRegister() const { return !lr_tracker_.Scan(0, kNumInterrupts, false); }
  bool InListRegister(uint32_t vector) { return lr_tracker_.GetOne(vector); }
  void TrackAllListRegisters(IchState* ich_state);

 private:
  // Tracks pending interrupts.
  hypervisor::InterruptTracker<kNumInterrupts> interrupt_tracker_;

  // Tracks interrupts in list registers.
  bitmap::RawBitmapGeneric<bitmap::FixedStorage<kNumInterrupts>> lr_tracker_;
};

// TODO(https://fxbug.dev/572853263): Remove this FFI shim once GichState and vcpu.cc are ported
// to Rust.
extern "C" {

bool cpp_gich_state_is_using_list_register(const GichState* gich_state);

}  // extern "C"

// A guard-like object that loads a GICH within a given scope.
class AutoGich {
 public:
  // Constructing an AutoGich disables interrupts, disables preemption, and
  // marks the calling thread as not being allowed to block (in order to catch
  // programming errors).  Destroying restores those previous states.
  AutoGich(IchState* ich_state, bool pending);
  ~AutoGich();

 private:
  AutoPreemptDisabler apd_{AutoPreemptDisabler::Defer};
  IchState* ich_state_;
  interrupt_saved_state_t int_state_;
};

// Represents a virtual CPU within a guest.
class Vcpu {
 public:
  static zx::result<ktl::unique_ptr<Vcpu>> Create(Guest& guest, zx_vaddr_t entry);
  ~Vcpu();

  Vcpu(Vcpu&&) = delete;
  Vcpu& operator=(Vcpu&&) = delete;
  Vcpu(const Vcpu&) = delete;
  Vcpu& operator=(const Vcpu&) = delete;

  zx::result<> Enter(zx_port_packet_t& packet);
  void Kick();
  zx::result<> Interrupt(uint32_t vector);
  zx::result<> ReadState(zx_vcpu_state_t& state) const;
  zx::result<> WriteState(const zx_vcpu_state_t& state);
  zx::result<> WriteState(const zx_vcpu_io_t& io_state) { return zx::error(ZX_ERR_INVALID_ARGS); }

  zx_info_vcpu_t GetInfo() const;

 private:
  Vcpu(Guest& guest, uint16_t vpid, Thread* thread);

  void Migrate(Thread* thread, Thread::MigrateStage stage)
      TA_REQ(chainlock_transaction_token, thread->get_lock());

  // See the comment on `Vcpu::thread_is_our_thread` in arch/x86/hypervisor/vcpu.rs
  // for why it is OK to disable static analysis here.
  bool ThreadIsOurThread(Thread* thread) const TA_NO_THREAD_SAFETY_ANALYSIS {
    // TODO(https://fxbug.dev/355287217): Remove workaround for const/volatile qualified atomic_ref.
    return thread == ktl::atomic_ref<Thread*>{const_cast<Vcpu*>(this)->thread_}.load(
                         ktl::memory_order_relaxed);
  }

  void InterruptCpu();

  Guest& guest_;
  const uint16_t vpid_;
  cpu_num_t last_cpu_ TA_GUARDED(thread_->get_lock());

  // |thread_| will be set to nullptr when the thread exits during the Exiting
  // stage of our migration function callback.
  Thread* thread_ TA_GUARDED(Thread::get_list_lock());
  ktl::atomic<bool> kicked_ = false;
  // Allocate El2State in its own page-aligned page.
  hypervisor::PagePtr<El2State> el2_state_;
  GichState gich_state_;
  uint64_t hcr_;
};

#endif  // ZIRCON_KERNEL_ARCH_ARM64_INCLUDE_ARCH_HYPERVISOR_H_
