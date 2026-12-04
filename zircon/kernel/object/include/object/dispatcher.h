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
#include <fbl/intrusive_double_list.h>
#include <fbl/macros.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_counted_upgradeable.h>
#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <kernel/lockdep.h>
#include <kernel/mutex.h>
#include <kernel/spinlock.h>
#include <ktl/type_traits.h>
#include <ktl/unique_ptr.h>
#include <ktl/utility.h>
#include <object/handle.h>
#include <object/signal_observer.h>

class Dispatcher;
class PortDispatcher;

extern "C" {
void cpp_dispatcher_on_zero_handles(Dispatcher* disp);
void cpp_dispatcher_clear_signals(Dispatcher* disp, zx_signals_t signals);
void* cpp_dispatcher_get_ref_counted(const Dispatcher* disp);
zx_koid_t cpp_dispatcher_get_koid(const Dispatcher* disp);
void cpp_dispatcher_recycle(Dispatcher* disp);
DeferredDeleteNode* cpp_dispatcher_get_delete_node(Dispatcher* disp);
void cpp_dispatcher_destroy_deferred(Dispatcher* disp);
zx_status_t cpp_dispatcher_add_observer(Dispatcher* dispatcher, SignalObserver* observer,
                                        const void* handle, zx_signals_t signals);
bool cpp_dispatcher_remove_observer(Dispatcher* dispatcher, SignalObserver* observer,
                                    zx_signals_t* out_signals);
zx_status_t cpp_dispatcher_get_name(const Dispatcher* disp, char out_name[ZX_MAX_NAME_LEN]);
zx_status_t cpp_dispatcher_set_name(Dispatcher* disp, const char* name, size_t len);
uint32_t cpp_dispatcher_current_handle_count(const Dispatcher* disp);
void cpp_dispatcher_increment_handle_count(Dispatcher* disp);
bool cpp_dispatcher_decrement_handle_count(Dispatcher* disp);
bool cpp_dispatcher_is_waitable(const Dispatcher* disp);
void cpp_dispatcher_cancel(Dispatcher* disp, const void* handle);
bool cpp_dispatcher_cancel_by_key(Dispatcher* disp, const void* handle, const void* port,
                                  uint64_t key);
zx_signals_t cpp_dispatcher_poll_signals(const Dispatcher* disp);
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

#define IMPLEMENT_DISPATCHER_RUST_STATE(Class, get_lock_fn, destroy_fn) \
  Class::~Class() { destroy_fn(&opaque_storage_); }                     \
  Lock<CriticalMutex>* Class::get_lock() const { return get_lock_fn(&opaque_storage_); }

#define DECLARE_PEERED_DISPATCHER_RUST_PROTOS(Class, prefix)                    \
  extern "C" {                                                                  \
  zx_koid_t prefix##_get_related_koid(const Class* disp);                       \
  zx_status_t prefix##_user_signal_self(const Class* disp, uint32_t clear_mask, \
                                        uint32_t set_mask);                     \
  zx_status_t prefix##_user_signal_peer(const Class* disp, uint32_t clear_mask, \
                                        uint32_t set_mask);                     \
  void prefix##_on_zero_handles(const Class* disp);                             \
  }

#define DECLARE_PEERED_DISPATCHER_RUST_METHODS(prefix, waitable)                       \
  zx_koid_t get_related_koid() const final { return prefix##_get_related_koid(this); } \
  bool is_waitable() const final { return waitable; }                                  \
  zx_status_t user_signal_self(uint32_t clear_mask, uint32_t set_mask) final {         \
    return prefix##_user_signal_self(this, clear_mask, set_mask);                      \
  }                                                                                    \
  zx_status_t user_signal_peer(uint32_t clear_mask, uint32_t set_mask) final {         \
    return prefix##_user_signal_peer(this, clear_mask, set_mask);                      \
  }                                                                                    \
  void on_zero_handles() final { prefix##_on_zero_handles(this); }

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

extern "C" {
void cpp_dispatcher_update_state(Dispatcher* disp, zx_signals_t clear_mask, zx_signals_t set_mask,
                                 zx_signals_t strobe_mask);
void cpp_dispatcher_update_state_locked(Dispatcher* disp, zx_signals_t clear_mask,
                                        zx_signals_t set_mask, zx_signals_t strobe_mask);
zx_signals_t cpp_dispatcher_raise_signals_locked(Dispatcher* disp, zx_signals_t signals);
void cpp_dispatcher_notify_observers_locked(Dispatcher* disp, zx_signals_t signals,
                                            void* queue_to_own);
zx_signals_t cpp_dispatcher_signals_state_locked(const Dispatcher* disp);
zx_koid_t cpp_dispatcher_get_related_koid(const Dispatcher* disp);
zx_status_t cpp_dispatcher_user_signal_self(Dispatcher* disp, uint32_t clear_mask,
                                            uint32_t set_mask);
zx_status_t cpp_dispatcher_user_signal_peer(Dispatcher* disp, uint32_t clear_mask,
                                            uint32_t set_mask);
zx_status_t cpp_dispatcher_make_port_observer(Dispatcher* disp, uint32_t options,
                                              const void* handle, zx_signals_t signals,
                                              uint64_t key, PortDispatcher* port);
}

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
class Dispatcher : private fbl::RefCountedUpgradeable<Dispatcher>,
                   private fbl::Recyclable<Dispatcher> {
 public:
  using fbl::RefCountedUpgradeable<Dispatcher>::AddRef;
  using fbl::RefCountedUpgradeable<Dispatcher>::Release;
  using fbl::RefCountedUpgradeable<Dispatcher>::Adopt;
  using fbl::RefCountedUpgradeable<Dispatcher>::AddRefMaybeInDestructor;

  void* get_ref_counted_base() const {
    return const_cast<fbl::RefCountedUpgradeable<Dispatcher>*>(
        static_cast<const fbl::RefCountedUpgradeable<Dispatcher>*>(this));
  }

  virtual ~Dispatcher();

  zx_koid_t get_koid() const { return koid_; }

  // Returns the kind of this dispatcher, which names its concrete class.
  DispatcherKind kind() const { return kind_canary_.kind(); }

  // Returns the object type of this dispatcher, which is the object type of its kind.
  zx_obj_type_t get_type() const { return DispatcherKindObjType(kind()); }

  void increment_handle_count() {
    // As this function does not return anything actionable, not even something implicit like "you
    // now have the lock", there are no correct assumptions the caller can make about orderings
    // of this increment and any other memory access. As such it can just be relaxed.
    handle_count_.fetch_add(1, ktl::memory_order_relaxed);
  }

  // Returns true exactly when the handle count goes to zero.
  bool decrement_handle_count() {
    if (handle_count_.fetch_sub(1, ktl::memory_order_release) == 1u) {
      // The decrement operation above synchronizes with the fence below.  This ensures that changes
      // to the object prior to its handle count reaching 0 will be visible to the thread that
      // ultimately drops the count to 0.  This is similar to what's done in
      // |fbl::RefCountedInternal|.
      ktl::atomic_thread_fence(ktl::memory_order_acquire);
      return true;
    }
    return false;
  }

  uint32_t current_handle_count() const {
    // Requesting the count is fundamentally racy with other users of the dispatcher. A typical
    // reference count implementation might place an acquire here for the scenario where you then
    // run an object destructor without acquiring any locks. As a handle count is not a refcount
    // and a low handle count does not imply any ownership of the dispatcher (which has its own
    // refcount), this can just be relaxed.
    return handle_count_.load(ktl::memory_order_relaxed);
  }

  enum class TriggerMode : uint32_t {
    Level = 0,
    Edge,
  };

  // Add a observer which will be triggered when any |signal| becomes active
  // or cancelled when |handle| is destroyed.
  //
  // |observer| must be non-null, and |is_waitable| must report true.
  //
  // Be sure to |RemoveObserver| before the Dispatcher is destroyed.
  //
  // If |trigger_mode| is set to Edge, the signal state is not checked
  // on entry and the observer is only triggered if a signal subsequently
  // becomes active.
  zx_status_t AddObserver(SignalObserver* observer, const void* handle, zx_signals_t signals,
                          TriggerMode trigger_mode = TriggerMode::Level);

  // Makes a port observer which will be triggered when any |signals| are asserted
  // or canceled when |key| is canceled or |handle| is closed.
  //
  // Requires that a read lock is held on the handle table containing |handle|.
  //
  // |port| must be non-null.
  //
  // If |options| does not contain ZX_WAIT_ASYNC_EDGE, the signal state is checked on entry
  // and the observer may be triggered immediately.
  zx_status_t MakePortObserver(uint32_t options, const Handle* handle, zx_signals_t signals,
                               uint64_t key, PortDispatcher* port);

  // Remove an observer.
  //
  // Returns true if the method removed |observer|, otherwise returns false. If
  // provided, |signals| will be given the current state of the dispatcher's
  // signals when the observer was removed.
  //
  // This method may return false if the observer was never added or has already been removed in
  // preparation for its destruction.
  //
  // It is an error to call this method with an observer that's observing some other Dispatcher.
  //
  // May only be called when |is_waitable| reports true.
  bool RemoveObserver(SignalObserver* observer, zx_signals_t* signals = nullptr);

  // Cancel observers of this object's state (e.g., waits on the object).
  // Should be called when a handle to this dispatcher is being destroyed.
  //
  // May only be called when |is_waitable| reports true.
  void Cancel(const void* handle);

  // Like Cancel() but issued via zx_port_cancel().
  //
  // Returns true if an observer was canceled.
  //
  // May only be called when |is_waitable| reports true.
  bool CancelByKey(const void* handle, const void* port, uint64_t key);

  static zx_status_t UserSignalSelfSolo(Dispatcher* dispatcher, uint32_t clear_mask,
                                        uint32_t set_mask, zx_signals_t extra_signals);

  // Interface for derived classes.

  virtual zx_status_t user_signal_self(uint32_t clear_mask, uint32_t set_mask) = 0;
  virtual zx_status_t user_signal_peer(uint32_t clear_mask, uint32_t set_mask) = 0;

  virtual void on_zero_handles() {}

  virtual zx_koid_t get_related_koid() const = 0;
  virtual bool is_waitable() const = 0;

  // get_name() will return a null-terminated name of ZX_MAX_NAME_LEN - 1 or fewer
  // characters in |out_name|.
  // Returns ZX_ERR_WRONG_TYPE for object types that don't have ZX_PROP_NAME.
  [[nodiscard]] virtual zx_status_t get_name(char (&out_name)[ZX_MAX_NAME_LEN]) const {
    return ZX_ERR_WRONG_TYPE;
  }

  // set_name() will truncate to ZX_MAX_NAME_LEN - 1 and ensure there is a
  // terminating null.
  // Returns ZX_ERR_WRONG_TYPE for object types that don't have ZX_PROP_NAME.
  [[nodiscard]] virtual zx_status_t set_name(const char* name, size_t len) {
    return ZX_ERR_WRONG_TYPE;
  }

  // Poll the currently active signals on this object.
  //
  // By the time the result of the function is inspected, the signals may have already
  // changed. Typically should only be used for tests or logging.
  zx_signals_t PollSignals() const TA_EXCL(get_lock());

 protected:
  // At construction, the object is asserting |signals|. |kind| names the concrete class of the
  // object.
  Dispatcher(DispatcherKind kind, zx_signals_t signals);

  // Update this object's signal state and notify matching observers.
  //
  // Clear the signals specified by |clear|, set the signals specified by |set|, then invoke each
  // observer that's waiting on one or more of the signals in |set| or |strobe|.
  //
  // Note, clearing a signal or setting a signal that was already set will not cause an observer to
  // be notified.
  //
  // May only be called when |is_waitable| reports true.
  void UpdateState(zx_signals_t clear, zx_signals_t set, zx_signals_t strobe = 0)
      TA_EXCL(get_lock());
  void UpdateStateLocked(zx_signals_t clear, zx_signals_t set, zx_signals_t strobe = 0)
      TA_REQ(get_lock());

  // Clear the signals specified by |signals|.
  void ClearSignals(zx_signals_t signals) {
    signals_.fetch_and(~signals, ktl::memory_order_acq_rel);
  }

  // Raise (set) signals specified by |signals| without notifying observers.
  //
  // Returns the old value.
  zx_signals_t RaiseSignalsLocked(zx_signals_t signals) TA_REQ(get_lock()) {
    return signals_.fetch_or(signals, ktl::memory_order_acq_rel);
  }

  // Notify the observers waiting on one or more |signals|.
  //
  // unlike UpdateState and UpdateStateLocked, this method does not modify the stored signal state.
  // |queue_to_own| is an opaque pointer to a Rust OwnedWaitQueue, or nullptr.
  void NotifyObserversLocked(zx_signals_t signals, void* queue_to_own) TA_REQ(get_lock());

  // Returns the stored signal state.
  zx_signals_t GetSignalsStateLocked() const TA_REQ(get_lock()) {
    return signals_.load(ktl::memory_order_acquire);
  }

  // This lock protects most, but not all, of Dispatcher's state as well as some of the state of
  // types derived from Dispatcher.
  //
  // One purpose of this lock is to maintain the following |observers_| and |signals_| invariant:
  //
  //   * When not held, there must be no |observers_| matching any of the active |signals_|.
  //
  // Note, there is one operation on |signals_| that may be performed without holding this lock,
  // clearing (i.e. deasserting) signals.  See the comment at |signals_|.
  virtual Lock<CriticalMutex>* get_lock() const = 0;

  void fbl_recycle();

 private:
  friend class fbl::Recyclable<Dispatcher>;
  friend DeferredDeleteNode* cpp_dispatcher_get_delete_node(Dispatcher* disp);
  friend void cpp_dispatcher_destroy_deferred(Dispatcher* disp);
  friend void cpp_dispatcher_clear_signals(Dispatcher* disp, zx_signals_t signals);
  friend void cpp_dispatcher_update_state(Dispatcher* disp, zx_signals_t clear_mask,
                                          zx_signals_t set_mask, zx_signals_t strobe_mask);
  friend void cpp_dispatcher_update_state_locked(Dispatcher* disp, zx_signals_t clear_mask,
                                                 zx_signals_t set_mask, zx_signals_t strobe_mask);
  friend zx_signals_t cpp_dispatcher_raise_signals_locked(Dispatcher* disp, zx_signals_t signals);
  friend void cpp_dispatcher_notify_observers_locked(Dispatcher* disp, zx_signals_t signals,
                                                     void* queue_to_own);
  friend zx_signals_t cpp_dispatcher_signals_state_locked(const Dispatcher* disp);

  // Holds the kind of this dispatcher, and guards against using a corrupt or destroyed one.
  DispatcherKindCanary kind_canary_;

  const zx_koid_t koid_;
  ktl::atomic<uint32_t> handle_count_;

  // |signals_| is the set of currently active signals.
  //
  // There are several high-level operations in which the signal state is accessed.  Some of these
  // operations require holding |get_lock()| and some do not.  See the comment at |get_lock()|.
  //
  // 1. Adding, removing, or canceling an observer - These operations involve access to both
  // signals_ and observers_ and must be performed while holding get_lock().
  //
  // 2. Updating signal state - This is a composite operation consisting of two sub-operations:
  //
  //    a. Clearing signals - Because no observer may be triggered by deasserting (clearing) a
  //    signal, it is not necessary to hold |get_lock()| while clearing.  Simply clearing signals
  //    does not need to access observers_.
  //
  //    b. Raising (setting) signals and notifying matched observers - This operation must appear
  //    atomic to and cannot overlap with any of the operations in #1 above.  |get_lock()| must be
  //    held for the duration of this operation.
  //
  // Regardless of whether the operation requires holding |get_lock()| or not, access to this field
  // should use acquire/release memory ordering.  That is, use memory_order_acquire for read,
  // memory_order_release for write, and memory_order_acq_rel for read-modify-write.  To understand
  // why it's important to use acquire/release, consider the following (contrived) example:
  //
  //   RelaxedAtomic<bool> ready;
  //
  //   void T1() {
  //     // Wait for T2 to clear the signals.
  //     while (d.PollSignals() & kMask) {
  //     }
  //     // Now that we've seen there are no signals we can be confident that ready is true.
  //     ASSERT(ready.load());
  //   }
  //
  //   void T2() {
  //     ready.store(true);
  //     d.ClearSignals(kMask);
  //   }
  //
  // In the example above, T1's ASSERT may fire if PollSignals or ClearSignals were to use relaxed
  // memory order for accessing signals_.
  ktl::atomic<zx_signals_t> signals_;

  // List of observers watching for changes in signals on this dispatcher.
  fbl::DoublyLinkedList<SignalObserver*> observers_ TA_GUARDED(get_lock());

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
