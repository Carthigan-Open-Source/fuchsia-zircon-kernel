// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/unittest/unittest.h>

#include <fbl/alloc_checker.h>
#include <fbl/recycler.h>
#include <fbl/ref_ptr.h>
#include <kernel/deferred_deleter.h>
#include <object/dispatcher.h>
#include <object/event_dispatcher.h>

#include <ktl/enforce.h>

// Dispatcher subclasses forward fbl::Recyclable<Derived> to Dispatcher::fbl_recycle() so that
// dropping the last typed fbl::RefPtr<Derived> defers destruction exactly like dropping an
// fbl::RefPtr<Dispatcher> does. Without the forwarding, fbl::RefPtr<Derived> would not find
// fbl::Recyclable<Derived> and would `delete` the object on the spot. These tests drop the last
// reference through each static type and check when the destructor actually runs.

namespace {

// An EventDispatcher whose destruction is observable. It forwards fbl::Recyclable the same way
// every production Dispatcher subclass does.
class ObservedEventDispatcher final : public EventDispatcher,
                                      public fbl::Recyclable<ObservedEventDispatcher> {
 public:
  explicit ObservedEventDispatcher(bool* destroyed) : destroyed_(destroyed) {}
  ~ObservedEventDispatcher() final { *destroyed_ = true; }

 private:
  friend class fbl::Recyclable<ObservedEventDispatcher>;
  void fbl_recycle() { Dispatcher::fbl_recycle(); }

  bool* const destroyed_;
};

// Drops the last reference to an ObservedEventDispatcher through an fbl::RefPtr<RefType> while a
// DeferredDeleteScope is active. The object must survive until the scope exits and be destroyed
// by the time it has.
template <typename RefType>
bool DropInScopeDefersToScopeExit() {
  BEGIN_TEST;

  bool destroyed = false;
  {
    DeferredDeleteScope scope;

    fbl::AllocChecker ac;
    fbl::RefPtr<RefType> ref =
        fbl::AdoptRef<RefType>(new (&ac) ObservedEventDispatcher(&destroyed));
    ASSERT_TRUE(ac.check());

    ref.reset();
    EXPECT_FALSE(destroyed);
  }
  EXPECT_TRUE(destroyed);

  END_TEST;
}

// Drops the last reference to an ObservedEventDispatcher through an fbl::RefPtr<RefType> with no
// DeferredDeleteScope active (kernel unit tests run outside any entry-point scope). The object
// must be destroyed before the drop returns.
template <typename RefType>
bool DropWithoutScopeDestroysSynchronously() {
  BEGIN_TEST;

  bool destroyed = false;

  fbl::AllocChecker ac;
  fbl::RefPtr<RefType> ref = fbl::AdoptRef<RefType>(new (&ac) ObservedEventDispatcher(&destroyed));
  ASSERT_TRUE(ac.check());

  ref.reset();
  EXPECT_TRUE(destroyed);

  END_TEST;
}

}  // namespace

UNITTEST_START_TESTCASE(dispatcher_deferred_delete_tests)
UNITTEST("RefPtr<Dispatcher> drop in scope", DropInScopeDefersToScopeExit<Dispatcher>)
UNITTEST("RefPtr<EventDispatcher> drop in scope", DropInScopeDefersToScopeExit<EventDispatcher>)
UNITTEST("RefPtr<most-derived> drop in scope",
         DropInScopeDefersToScopeExit<ObservedEventDispatcher>)
UNITTEST("RefPtr<Dispatcher> drop without scope", DropWithoutScopeDestroysSynchronously<Dispatcher>)
UNITTEST("RefPtr<EventDispatcher> drop without scope",
         DropWithoutScopeDestroysSynchronously<EventDispatcher>)
UNITTEST("RefPtr<most-derived> drop without scope",
         DropWithoutScopeDestroysSynchronously<ObservedEventDispatcher>)
UNITTEST_END_TESTCASE(dispatcher_deferred_delete_tests, "dispatcher_deferred_delete",
                      "Deferred deletion of Dispatchers through typed C++ RefPtrs")
