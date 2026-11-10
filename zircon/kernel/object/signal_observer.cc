// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <zircon/compiler.h>

#include <object/port_dispatcher.h>
#include <object/root_job_observer.h>
#include <object/signal_observer.h>
#include <object/wait_signal_observer.h>

#include <ktl/enforce.h>

void SignalObserver::OnMatch(zx_signals_t signals, OwnedWaitQueue* queue_to_own) {
  switch (type()) {
    case Type::WaitSignal:
      static_cast<WaitSignalObserver*>(this)->OnMatchImpl(signals, queue_to_own);
      break;
    case Type::Port:
      static_cast<PortSignalObserver*>(this)->OnMatchImpl(signals, queue_to_own);
      break;
    case Type::RootJob:
      static_cast<RootJobSignalObserver*>(this)->OnMatchImpl(signals, queue_to_own);
      break;
#ifdef UNITTESTS_ENABLED
    case Type::Callback:
      static_cast<CallbackSignalObserver*>(this)->OnMatchImpl(signals, queue_to_own);
      break;
#endif
    default:
      __UNREACHABLE;
  }
}

void SignalObserver::OnCancel(zx_signals_t signals) {
  switch (type()) {
    case Type::WaitSignal:
      static_cast<WaitSignalObserver*>(this)->OnCancelImpl(signals);
      break;
    case Type::Port:
      static_cast<PortSignalObserver*>(this)->OnCancelImpl(signals);
      break;
    case Type::RootJob:
      static_cast<RootJobSignalObserver*>(this)->OnCancelImpl(signals);
      break;
#ifdef UNITTESTS_ENABLED
    case Type::Callback:
      static_cast<CallbackSignalObserver*>(this)->OnCancelImpl(signals);
      break;
#endif
    default:
      __UNREACHABLE;
  }
}

bool SignalObserver::MatchesKey(const void* port, uint64_t key) const {
  // Only port observers carry a (port, key) identity; every other observer type never matches.
  switch (type()) {
    case Type::Port:
      return static_cast<const PortSignalObserver*>(this)->MatchesKeyImpl(port, key);
#ifdef UNITTESTS_ENABLED
    case Type::Callback:
      return static_cast<const CallbackSignalObserver*>(this)->MatchesKeyImpl(port, key);
#endif
    case Type::WaitSignal:
    case Type::RootJob:
      return false;
    default:
      __UNREACHABLE;
  }
}
