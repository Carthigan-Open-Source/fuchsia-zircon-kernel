// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_

#include <lib/object-constants.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <fbl/recycler.h>
#include <kernel/ffi.h>

// Opaque forward declaration of the Rust-owned `Dispatcher` base (defined in
// //zircon/kernel/object/dispatcher.rs). Concrete C++ dispatcher classes embed an offset-0
// `OpaqueStorage` for it via `DECLARE_DISPATCHER(Class)`.
class Dispatcher;

// Names the concrete class of a Dispatcher.
//
// The low bits of a kind are the object type of its class, and the bits from
// kDispatcherKindVariantShift up tell apart classes that share an object type (see
// <lib/object-constants.h>). Every Dispatcher stores its kind in its kind canary, where
// Rust reads it to dispatch on the concrete class, so the Rust DispatcherKind in dispatcher.rs
// lists the same kinds.
// LINT.IfChange(DispatcherKind)
enum class DispatcherKind : uint8_t {
  kProcess = ZX_OBJ_TYPE_PROCESS,
  kThread = ZX_OBJ_TYPE_THREAD,
  kVmObject = ZX_OBJ_TYPE_VMO,
  kChannel = ZX_OBJ_TYPE_CHANNEL,
  kEvent = ZX_OBJ_TYPE_EVENT,
  kPort = ZX_OBJ_TYPE_PORT,
  kInterrupt = ZX_OBJ_TYPE_INTERRUPT,
  kLog = ZX_OBJ_TYPE_LOG,
  kSocket = ZX_OBJ_TYPE_SOCKET,
  kResource = ZX_OBJ_TYPE_RESOURCE,
  kEventPair = ZX_OBJ_TYPE_EVENTPAIR,
  kJob = ZX_OBJ_TYPE_JOB,
  kVmAddressRegion = ZX_OBJ_TYPE_VMAR,
  kFifo = ZX_OBJ_TYPE_FIFO,
  kGuest = ZX_OBJ_TYPE_GUEST,
  kVcpu = ZX_OBJ_TYPE_VCPU,
  kTimer = ZX_OBJ_TYPE_TIMER,
  kIommu = ZX_OBJ_TYPE_IOMMU,
  kBusTransactionInitiator = ZX_OBJ_TYPE_BTI,
  kProfile = ZX_OBJ_TYPE_PROFILE,
  kPinnedMemoryToken = ZX_OBJ_TYPE_PMT,
  kSuspendToken = ZX_OBJ_TYPE_SUSPEND_TOKEN,
  kPager = ZX_OBJ_TYPE_PAGER,
  kException = ZX_OBJ_TYPE_EXCEPTION,
  kClock = ZX_OBJ_TYPE_CLOCK,
  kStream = ZX_OBJ_TYPE_STREAM,
  kMsi = ZX_OBJ_TYPE_MSI,
  kIoBuffer = ZX_OBJ_TYPE_IOB,
  kCounter = ZX_OBJ_TYPE_COUNTER,
  kIoBufferSharedRegion = ZX_OBJ_TYPE_IOB_SHARED_REGION,
  kSampler = ZX_OBJ_TYPE_SAMPLER,
  // A MemoryStallEventDispatcher is an EventDispatcher.
  kMemoryStallEvent = ZX_OBJ_TYPE_EVENT | (uint32_t{kDispatcherKindVariantMemoryStallEvent}
                                           << kDispatcherKindVariantShift),
};
// LINT.ThenChange(//zircon/kernel/object/dispatcher.rs:DispatcherKind)

static_assert(sizeof(DispatcherKind) == sizeof(uint8_t));
static_assert(kDispatcherKindVariantShift < 8);
static_assert(ZX_OBJ_TYPE_UPPER_BOUND <= (1u << kDispatcherKindVariantShift));
static_assert(kDispatcherKindVariantMemoryStallEvent <= (UINT8_MAX >> kDispatcherKindVariantShift),
              "variant tag exceeds bit width");

extern "C" {
// Initializes a Rust `Dispatcher` in place inside a concrete C++ dispatcher's offset-0 storage and
// exposes the enclosing allocation's provenance.
//
// `storage` must be non-null, 8-byte aligned, writable for `kDispatcherStorageSize` bytes at
// offset 0 of a concrete C++ dispatcher allocation matching `kind`, and remain pinned in place
// until `rust_dispatcher_destroy` runs. `kind` must match the enclosing C++ dispatcher class;
// panics if `kind` is not a valid `DispatcherKind` discriminant.
void rust_dispatcher_init(void* storage, uint8_t kind, zx_signals_t signals);

// Destroys a Rust `Dispatcher` in place inside a concrete C++ dispatcher's offset-0 storage.
//
// `storage` must point with exclusive access to a pinned `Dispatcher` initialized by
// `rust_dispatcher_init`, with no active observers or deletion-list links, and must not be
// accessed again after this call.
void rust_dispatcher_destroy(void* storage);

// Increments the intrusive reference count of a live `disp`.
void rust_dispatcher_add_ref(const Dispatcher* disp);

// Decrements the intrusive reference count of `disp`, returning `true` if the count reached zero
// and the caller must recycle `disp` via `rust_dispatcher_recycle`.
//
// `disp` must be non-null, properly aligned, and point to a live, initialized `Dispatcher` that
// remains live until the atomic decrement completes. The caller transfers ownership of one logical
// reference to `disp` and must not access `disp` through that reference afterwards unless this
// call returns `true`, in which case the caller now holds unique ownership (`refcount == 0`) and
// must pass `disp` to `rust_dispatcher_recycle`.
bool rust_dispatcher_release(const Dispatcher* disp);

// Adopts a freshly constructed `disp` into its first `fbl::RefPtr`.
//
// `disp` must have been freshly initialized by `rust_dispatcher_init` and not yet adopted, with no
// concurrent access to its reference count.
void rust_dispatcher_adopt(const Dispatcher* disp);

// Recycles `disp` after its reference count reached zero, enqueuing it onto the current thread's
// `DeferredDeleteScope` (or draining iteratively if no scope is active).
//
// `disp` must point to a live, uniquely owned (`refcount == 0`) offset-0 `Dispatcher` of a
// concrete C++ dispatcher allocation initialized by `rust_dispatcher_init`, with an unqueued
// `delete_node`.
//
// Callers (including C++ code dropping the last `fbl::RefPtr<FooDispatcher>`) must run on an
// initialized `Thread` in blockable thread context (`!arch_blocking_disallowed()`); this function
// panics in all build configurations otherwise, because enqueuing from interrupt context would
// corrupt the interrupted thread's scope. No aliasing Rust references to any installed
// `DeferredDeleteScope` may exist. If no `DeferredDeleteScope` is active on the calling thread,
// interrupts must be enabled (once the scheduler is active on the calling CPU) and no spinlocks,
// `ChainLockTransaction`s, or locks conflicting with concrete dispatcher destructors may be held
// so the synchronous iterative fallback can drain immediately.
void rust_dispatcher_recycle(Dispatcher* disp);

uint32_t rust_dispatcher_current_handle_count(const Dispatcher* disp);
void rust_dispatcher_on_zero_handles(Dispatcher* disp);
}

namespace internal {

// RAII storage for the Rust `Dispatcher` embedded at offset 0 of every concrete C++ dispatcher
// class via `DECLARE_DISPATCHER(Class)`. Constructs the Rust `Dispatcher` first and destroys it
// last.
class DispatcherStorage {
 public:
  DispatcherStorage(DispatcherKind kind, zx_signals_t signals) {
    rust_dispatcher_init(&storage_, static_cast<uint8_t>(kind), signals);
  }
  ~DispatcherStorage() { rust_dispatcher_destroy(&storage_); }

  DispatcherStorage(const DispatcherStorage&) = delete;
  DispatcherStorage& operator=(const DispatcherStorage&) = delete;
  DispatcherStorage(DispatcherStorage&&) = delete;
  DispatcherStorage& operator=(DispatcherStorage&&) = delete;

  Dispatcher* as_dispatcher() {
    static_assert(offsetof(DispatcherStorage, storage_) == 0);
    return reinterpret_cast<Dispatcher*>(&storage_);
  }
  const Dispatcher* as_dispatcher() const {
    static_assert(offsetof(DispatcherStorage, storage_) == 0);
    return reinterpret_cast<const Dispatcher*>(&storage_);
  }

 private:
  OpaqueStorage<kDispatcherStorageSize, kDispatcherStorageAlign> storage_;
};

static_assert(sizeof(DispatcherStorage) == kDispatcherStorageSize);
static_assert(alignof(DispatcherStorage) == kDispatcherStorageAlign);

}  // namespace internal

// Some concrete dispatchers (such as VmObjectDispatcher, IoBufferDispatcher, and
// MemoryStallEventDispatcher) are non-standard-layout because of embedded virtual observers or
// inheritance. While offsetof on non-standard-layout types is conditionally supported in C++, in
// our compiler and ABI the layout is deterministic, and we must validate the exact byte offset of
// |member| for direct pointer arithmetic in Rust FFI.
#define DISPATCHER_VERIFY_MEMBER_OFFSET(Class, member, offset_const)                         \
  _Pragma("GCC diagnostic push")                                                             \
      _Pragma("GCC diagnostic ignored \"-Winvalid-offsetof\"") static_assert(                \
          offsetof(Class, member) == (offset_const), #Class " " #member " offset mismatch"); \
  _Pragma("GCC diagnostic pop")

#define DISPATCHER_VERIFY_OFFSET(Class, offset_const) \
  DISPATCHER_VERIFY_MEMBER_OFFSET(Class, opaque_storage_, offset_const)

// Declares the offset-0 Rust `Dispatcher` storage and forwarding methods on a concrete C++
// dispatcher class. Must appear as the first member declaration of `Class` (which must inherit
// privately or publicly from `fbl::Recyclable<Class>`) so that `dispatcher_storage_` sits at
// offset 0, is constructed first, and is destroyed last.
//
// Dropping the final `fbl::RefPtr<Class>` invokes `fbl_recycle()` -> `rust_dispatcher_recycle()`;
// callers must satisfy the thread, blockable-context, interrupt, and lock preconditions documented
// on `rust_dispatcher_recycle()` above.
#define DECLARE_DISPATCHER(Class)                                                             \
 public:                                                                                      \
  void AddRef() const { rust_dispatcher_add_ref(dispatcher()); }                              \
  bool Release() const __WARN_UNUSED_RESULT { return rust_dispatcher_release(dispatcher()); } \
  void Adopt() const { rust_dispatcher_adopt(dispatcher()); }                                 \
  uint32_t current_handle_count() const {                                                     \
    return rust_dispatcher_current_handle_count(dispatcher());                                \
  }                                                                                           \
  void on_zero_handles() { rust_dispatcher_on_zero_handles(dispatcher()); }                   \
  static Class* FromDispatcher(Dispatcher* disp) { /* NOLINT(bugprone-macro-parentheses) */   \
    DISPATCHER_VERIFY_MEMBER_OFFSET(Class, dispatcher_storage_, 0);                           \
    static_assert(fbl::internal::has_fbl_recycle_v<Class>,                                    \
                  #Class " must inherit from fbl::Recyclable<" #Class ">");                   \
    return reinterpret_cast<Class*>(disp);                                                    \
  }                                                                                           \
                                                                                              \
 protected:                                                                                   \
  void fbl_recycle() { rust_dispatcher_recycle(dispatcher()); }                               \
                                                                                              \
 private:                                                                                     \
  friend class fbl::Recyclable<Class>;                                                        \
  Dispatcher* dispatcher() { return dispatcher_storage_.as_dispatcher(); }                    \
  const Dispatcher* dispatcher() const { return dispatcher_storage_.as_dispatcher(); }        \
  internal::DispatcherStorage dispatcher_storage_;

#define IMPLEMENT_DISPATCHER_RUST_STATE(Class, destroy_fn) \
  Class::~Class() { destroy_fn(&opaque_storage_); }

#define IMPLEMENT_DISPATCHER_DELETE(Class, delete_fn) \
  extern "C" void delete_fn(Dispatcher* disp) { delete Class::FromDispatcher(disp); }

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_
