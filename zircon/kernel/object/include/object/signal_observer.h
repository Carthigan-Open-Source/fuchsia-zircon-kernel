// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SIGNAL_OBSERVER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SIGNAL_OBSERVER_H_

#include <assert.h>
#include <zircon/syscalls/port.h>
#include <zircon/types.h>

#include <fbl/intrusive_double_list.h>

class OwnedWaitQueue;

// SignalObserver implementations may register to be called when
// a signal becomes active on a particular Dispatcher.
//
// Implementations must be thread compatible, but need not be thread safe.
class SignalObserver : public fbl::DoublyLinkedListable<SignalObserver*> {
 public:
  // The concrete observer type, used to statically dispatch the callbacks below in place of a
  // vtable. The value is packed into the top bits of |options_|, so it must fit in |kTypeMask|.
  enum class Type : uint8_t {
    WaitSignal = 0,
    Port = 1,
    RootJob = 2,
#ifdef UNITTESTS_ENABLED
    // Only used by kernel unit tests (see CallbackSignalObserver below).
    Callback = 3,
#endif
  };

  Type type() const { return static_cast<Type>(options_ >> kTypeShift); }
  const void* handle() const { return handle_; }

  // The three callbacks below switch on |type()| and forward to the concrete observer's
  // OnMatchImpl / OnCancelImpl / MatchesKeyImpl. The implementations deliberately do not reuse
  // the base names so they cannot be mistaken for overrides or shadow the dispatching entry
  // points.

  // Called when the set of active signals matches an expected set.
  //
  // At the time this is called, it is safe to delete this object: the
  // caller will not interact with it again.
  //
  // WARNING: This is called under Dispatcher's lock
  void OnMatch(zx_signals_t signals, OwnedWaitQueue* queue_to_own = nullptr);

  // Called when the registered handle (which refers to a handle to the
  // Dispatcher object) is being destroyed/"closed"/transferred. (The
  // object itself may also be destroyed shortly afterwards.)
  //
  // At the time this is called, it is safe to delete this object: the
  // caller will not interact with it again.
  //
  // WARNING: This is called under Dispatcher's lock
  void OnCancel(zx_signals_t signals);

  // Determine if this observer matches the given port and key.
  //
  // If true, this object will be removed.
  //
  // WARNING: This is called under Dispatcher's lock.
  bool MatchesKey(const void* port, uint64_t key) const;

 protected:
  // Only concrete observer types may construct the base subobject: the callbacks above
  // static_cast |this| to the type named by |type|, so a standalone SignalObserver must not exist.
  explicit SignalObserver(Type type, uint32_t options = 0)
      : options_((static_cast<uint32_t>(type) << kTypeShift) | (options & kOptionsMask)) {
    DEBUG_ASSERT((static_cast<uint32_t>(type) & ~(kTypeMask >> kTypeShift)) == 0);
    DEBUG_ASSERT((options & kTypeMask) == 0);
  }
  ~SignalObserver() = default;

  // Intended for use by derived types like PortSignalObserver that may require
  // per-observer options.
  uint32_t options() const { return options_ & kOptionsMask; }

 private:
  static constexpr uint32_t kTypeShift = 30;
  static constexpr uint32_t kTypeMask = 0x3u << kTypeShift;
  static constexpr uint32_t kOptionsMask = ~kTypeMask;
  static_assert(((ZX_WAIT_ASYNC_TIMESTAMP | ZX_WAIT_ASYNC_EDGE | ZX_WAIT_ASYNC_BOOT_TIMESTAMP) &
                 kTypeMask) == 0);

  // Dispatcher state, guarded by Dispatcher's lock.
  friend class Dispatcher;

  zx_signals_t triggering_signals_{0};
  const uint32_t options_{0};
  const void* handle_{nullptr};
};

#ifdef UNITTESTS_ENABLED
// A SignalObserver for kernel unit tests that forwards each callback to a C function pointer
// together with an opaque context (used by the Rust `statetracker` suite through
// cpp_callback_signal_observer_init). It is defined entirely inline so that SignalObserver's
// static dispatch can reach it without the kernel depending on any test translation unit.
class CallbackSignalObserver final : public SignalObserver {
 public:
  using OnMatchFn = void (*)(const void* ctx, zx_signals_t signals);
  using OnCancelFn = void (*)(const void* ctx, zx_signals_t signals);
  using MatchesKeyFn = bool (*)(const void* ctx, const void* port, uint64_t key);

  CallbackSignalObserver(const void* ctx, OnMatchFn on_match, OnCancelFn on_cancel,
                         MatchesKeyFn matches_key)
      : SignalObserver(SignalObserver::Type::Callback),
        ctx_(ctx),
        on_match_(on_match),
        on_cancel_(on_cancel),
        matches_key_(matches_key) {}

  // Reached through SignalObserver's static dispatch.
  void OnMatchImpl(zx_signals_t signals, OwnedWaitQueue* queue_to_own) { on_match_(ctx_, signals); }
  void OnCancelImpl(zx_signals_t signals) { on_cancel_(ctx_, signals); }
  bool MatchesKeyImpl(const void* port, uint64_t key) const {
    return matches_key_(ctx_, port, key);
  }

 private:
  const void* ctx_;
  OnMatchFn on_match_;
  OnCancelFn on_cancel_;
  MatchesKeyFn matches_key_;
};
#endif  // UNITTESTS_ENABLED

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_SIGNAL_OBSERVER_H_
