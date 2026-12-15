// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_

#include <lib/object-constants.h>
#include <stdint.h>
#include <string.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <fbl/canary.h>
#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_counted_upgradeable.h>
#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <kernel/ffi.h>
#include <kernel/spinlock.h>
#include <ktl/atomic.h>
#include <ktl/type_traits.h>
#include <ktl/unique_ptr.h>
#include <ktl/utility.h>
#include <object/handle.h>

class Dispatcher;

extern "C" {
void cpp_dispatcher_recycle(Dispatcher* disp);
DeferredDeleteNode* cpp_dispatcher_get_delete_node(Dispatcher* disp);
void cpp_dispatcher_destroy_deferred(Dispatcher* disp);

void rust_dispatcher_expose_provenance(const Dispatcher* disp);
void rust_dispatcher_observers_init(void* observers);
void rust_dispatcher_observers_destroy(void* observers);
zx_koid_t rust_dispatcher_get_koid(const Dispatcher* disp);
uint32_t rust_dispatcher_current_handle_count(const Dispatcher* disp);
void rust_dispatcher_on_zero_handles(Dispatcher* disp);
}

template <typename T>
struct DispatchTag;

// We suppress -Winvalid-offsetof because Dispatcher has virtual functions,
// making its subclasses a non-standard-layout class. While offsetof on
// non-standard-layout types is conditionally supported in C++, in our compiler
// and ABI the layout is deterministic, and we must validate the exact byte
// offset of |member| (such as opaque_storage_) for direct pointer arithmetic in Rust FFI.
#define DISPATCHER_VERIFY_MEMBER_OFFSET(Class, member, offset_const)                         \
  _Pragma("GCC diagnostic push")                                                             \
      _Pragma("GCC diagnostic ignored \"-Winvalid-offsetof\"") static_assert(                \
          offsetof(Class, member) == (offset_const), #Class " " #member " offset mismatch"); \
  _Pragma("GCC diagnostic pop")

#define DISPATCHER_VERIFY_OFFSET(Class, offset_const)                                            \
  static_assert(                                                                                 \
      !ktl::is_base_of_v<Dispatcher, Class> || ktl::is_base_of_v<fbl::Recyclable<Class>, Class>, \
      #Class " must inherit fbl::Recyclable<" #Class ">");                                       \
  DISPATCHER_VERIFY_MEMBER_OFFSET(Class, opaque_storage_, offset_const)

#define IMPLEMENT_DISPATCHER_RUST_STATE(Class, destroy_fn) \
  Class::~Class() { destroy_fn(&opaque_storage_); }

// Names the concrete class of a Dispatcher.
//
// The low bits of a kind are the object type of its class, and the bits from
// kDispatcherKindVariantShift up tell apart classes that share an object type (see
// <lib/object-constants.h>). Every Dispatcher stores its kind in its DispatcherKindCanary, where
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

// Returns the object type of Dispatchers of kind |kind|.
constexpr zx_obj_type_t DispatcherKindObjType(DispatcherKind kind) {
  return static_cast<uint8_t>(kind) & kDispatcherKindObjTypeMask;
}

static_assert(kDispatcherKindVariantShift < 8);
static_assert(ZX_OBJ_TYPE_UPPER_BOUND <= (1u << kDispatcherKindVariantShift));
static_assert(kDispatcherKindVariantMemoryStallEvent <= (UINT8_MAX >> kDispatcherKindVariantShift),
              "variant tag exceeds bit width");
static_assert(kDispatcherKindCanaryMagic == (fbl::magic("DISP") & kDispatcherKindCanaryMagicMask));
static_assert(~kDispatcherKindCanaryMagicMask == UINT8_MAX);

// An fbl::Canary that also holds the DispatcherKind of a Dispatcher: the upper three bytes of its
// value are kDispatcherKindCanaryMagic and the low byte is the kind. Like fbl::Canary, it is
// checked by Assert() and on destruction, and zeroed once destroyed.
class DispatcherKindCanary {
 public:
  explicit constexpr DispatcherKindCanary(DispatcherKind kind)
      : value_(kDispatcherKindCanaryMagic | static_cast<uint8_t>(kind)) {}

  ~DispatcherKindCanary() {
    Assert();
    *static_cast<volatile uint32_t*>(&value_) = 0;
  }

  DISALLOW_COPY_ASSIGN_AND_MOVE(DispatcherKindCanary);

  // ZX_ASSERT that the magic part of |value_| is as expected.
  void Assert() const { AssertMagic(*static_cast<const volatile uint32_t*>(&value_)); }

  // Returns the kind held in |value_|, after asserting that the magic part is as expected.
  DispatcherKind kind() const {
    const uint32_t value = value_;
    AssertMagic(value);
    return static_cast<DispatcherKind>(value & ~kDispatcherKindCanaryMagicMask);
  }

 private:
  static void AssertMagic(uint32_t value) {
    ZX_ASSERT_MSG((value & kDispatcherKindCanaryMagicMask) == kDispatcherKindCanaryMagic,
                  "Invalid canary (expt: %06xxx, got: %08x)\n", kDispatcherKindCanaryMagic >> 8u,
                  value);
  }

  uint32_t value_;
};

static_assert(sizeof(DispatcherKindCanary) == sizeof(uint32_t));

#define DECLARE_DISPTAG(T, E)              \
  class T;                                 \
  template <>                              \
  struct DispatchTag<T> {                  \
    static constexpr zx_obj_type_t ID = E; \
  };

DECLARE_DISPTAG(VmObjectDispatcher, ZX_OBJ_TYPE_VMO)

#undef DECLARE_DISPTAG

// Base class for all kernel objects that can be exposed to user-mode via
// the syscall API and referenced by handles.
//
// It implements RefCounted because handles are abstractions to a multiple
// references from user mode or kernel mode that control the lifetime of
// the object.
//
// It implements Recyclable because upon final Release() on the RefPtr
// it might be necessary to implement a destruction pattern that avoids
// deep recursion since the kernel stack is very limited.
//
// Runtime state access (koid, handle count, signals, observers, and lock
// dispatch) lives in Rust (dispatcher.rs), which mirrors this exact 48-byte
// layout. C++ retains construction, destruction, refcounting, and DeferredDeleter.
class Dispatcher : private fbl::RefCountedUpgradeable<Dispatcher>,
                   private fbl::Recyclable<Dispatcher> {
 public:
  using fbl::RefCountedUpgradeable<Dispatcher>::AddRef;
  using fbl::RefCountedUpgradeable<Dispatcher>::Release;
  using fbl::RefCountedUpgradeable<Dispatcher>::Adopt;
  using fbl::RefCountedUpgradeable<Dispatcher>::AddRefMaybeInDestructor;

  virtual ~Dispatcher();

  zx_koid_t get_koid() const { return rust_dispatcher_get_koid(this); }

  // Returns the kind of this dispatcher, which names its concrete class.
  DispatcherKind kind() const { return kind_canary_.kind(); }

  // Returns the object type of this dispatcher, which is the object type of its kind.
  zx_obj_type_t get_type() const { return DispatcherKindObjType(kind()); }

  uint32_t current_handle_count() const { return rust_dispatcher_current_handle_count(this); }

  // Called when the last handle to this dispatcher goes away.
  void on_zero_handles() { rust_dispatcher_on_zero_handles(this); }

 protected:
  // At construction, the object is asserting |signals|. |kind| names the concrete class of the
  // object.
  Dispatcher(DispatcherKind kind, zx_signals_t signals);

  void fbl_recycle();

 private:
  friend class fbl::Recyclable<Dispatcher>;
  friend DeferredDeleteNode* cpp_dispatcher_get_delete_node(Dispatcher* disp);
  friend void cpp_dispatcher_destroy_deferred(Dispatcher* disp);

  // Holds the kind of this dispatcher, and guards against using a corrupt or destroyed one.
  DispatcherKindCanary kind_canary_;

  // Read and mutated directly by Rust (dispatcher.rs).
  [[maybe_unused]] const zx_koid_t koid_;
  [[maybe_unused]] ktl::atomic<uint32_t> handle_count_;
  [[maybe_unused]] ktl::atomic<zx_signals_t> signals_;

  // Opaque storage for Rust's `DoublyLinkedList<*mut SignalObserver>`, initialized and destroyed
  // via `rust_dispatcher_observers_{init,destroy}`.
  OpaqueStorage<kDispatcherObserversSize, kDispatcherObserversAlign> observers_;

  // Singly-linked node used by unified deferred object destruction.
  DeferredDeleteNode delete_node_;
};

// DownCastDispatcher checks if a const Dispatcher* points to a
// dispatcher of a given dispatcher subclass T and, if so, casts the
// pointer to const T*, otherwise it returns nullptr. Must be called
// with a pointer to a valid (non-null) dispatcher.

// const Dispatcher -> const FooDispatcher
template <typename T>
const T* DownCastDispatcher(const Dispatcher* disp) {
  static_assert(ktl::is_const<T>::value, "");
  return (likely(DispatchTag<typename ktl::remove_const<T>::type>::ID == disp->get_type()))
             ? static_cast<const T*>(disp)
             : nullptr;
}

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_DISPATCHER_H_
