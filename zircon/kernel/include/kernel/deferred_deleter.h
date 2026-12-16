// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_DEFERRED_DELETER_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_DEFERRED_DELETER_H_

#include <stddef.h>
#include <stdint.h>

#include <kernel/ffi.h>

class DeferredDeleteNode;
class Dispatcher;

// DeferredDeleteNode and DeferredDeleteScope are implemented in Rust
// (zircon/kernel/kernel/deferred_deleter.rs). The C++ classes below only reserve OpaqueStorage for
// their allocations when embedded in C++ objects or placed on the stack in C++ functions,
// forwarding lifecycle operations to these entry points.
extern "C" {

void rust_deferred_delete_node_init(void* storage);
void rust_deferred_delete_node_destroy(void* storage);
void rust_deferred_delete_scope_enter(void* storage);
void rust_deferred_delete_scope_leave(void* storage);
void rust_deferred_delete_enqueue_dispatcher(Dispatcher* disp, DeferredDeleteNode* node);

}  // extern "C"

// Singly-linked list node embedded in reference-counted kernel objects (such as Dispatcher and
// VmObject) whose destruction is deferred until the kernel stack unwinds to a kernel entry point.
//
// Invariant: Must be unqueued (not currently linked in any DeferredDeleteScope, with no live scope
// pointers referencing storage_, and in the unqueued sentinel state in debug builds) when
// destroyed, upholding rust_deferred_delete_node_destroy's preconditions.
class DeferredDeleteNode {
 public:
  DeferredDeleteNode() { rust_deferred_delete_node_init(&storage_); }
  ~DeferredDeleteNode() { rust_deferred_delete_node_destroy(&storage_); }

  DeferredDeleteNode(const DeferredDeleteNode&) = delete;
  DeferredDeleteNode& operator=(const DeferredDeleteNode&) = delete;
  DeferredDeleteNode(DeferredDeleteNode&&) = delete;
  DeferredDeleteNode& operator=(DeferredDeleteNode&&) = delete;

 private:
  static constexpr size_t kStorageSize = sizeof(uintptr_t);
  static constexpr size_t kStorageAlign = alignof(uintptr_t);

  OpaqueStorage<kStorageSize, kStorageAlign> storage_;
};

static_assert(sizeof(DeferredDeleteNode) == sizeof(uintptr_t));
static_assert(alignof(DeferredDeleteNode) == alignof(uintptr_t));

// Stack-allocated deferred-destruction scope installed at kernel entry points. (The syscall path
// instead uses a root scope embedded in Thread; see enter_syscall_root() in deferred_deleter.rs.)
//
// When the outermost scope on the current thread unwinds, any objects queued for deferred
// destruction (including objects transitively dropped by their destructors) are iteratively
// destroyed in FIFO order. Nested scopes are no-ops so destruction always occurs at the outermost
// entry-point frame.
//
// Invariants:
// - Must be constructed on the stack of an initialized Thread in blockable thread context
//   (!arch_blocking_disallowed()), and must remain live, unmodified, and unaliased until its
//   destructor completes. A function that never returns (such as ThreadDispatcher::StartRoutine)
//   must bound the scope with a block that ends before it disables interrupts or leaves the kernel
//   stack; the one exception is a thread that exits underneath the scope, where thread exit drains
//   and detaches it.
// - Must be destroyed on the same thread in blockable thread context
//   (!arch_blocking_disallowed()). Whenever queued objects may be present, interrupts must be
//   enabled (once the scheduler is active on the current CPU) and no spinlocks,
//   ChainLockTransactions, or locks conflicting with queued object destructors may be held.
class DeferredDeleteScope {
 public:
  DeferredDeleteScope() { rust_deferred_delete_scope_enter(&storage_); }
  ~DeferredDeleteScope() { rust_deferred_delete_scope_leave(&storage_); }

  DeferredDeleteScope(const DeferredDeleteScope&) = delete;
  DeferredDeleteScope& operator=(const DeferredDeleteScope&) = delete;
  DeferredDeleteScope(DeferredDeleteScope&&) = delete;
  DeferredDeleteScope& operator=(DeferredDeleteScope&&) = delete;

 private:
  static constexpr size_t kStorageSize = 2 * sizeof(uintptr_t);
  static constexpr size_t kStorageAlign = alignof(uintptr_t);

  OpaqueStorage<kStorageSize, kStorageAlign> storage_;
};

static_assert(sizeof(DeferredDeleteScope) == 2 * sizeof(uintptr_t));
static_assert(alignof(DeferredDeleteScope) == alignof(uintptr_t));

// Entry point for enqueuing reference-counted objects onto the current thread's deferred
// destruction queue.
//
// Callers must run on an initialized Thread in blockable thread context
// (!arch_blocking_disallowed()); EnqueueDispatcher panics in all build configurations otherwise,
// because enqueuing from interrupt context would corrupt the interrupted thread's scope. If no
// DeferredDeleteScope is active on the current thread when EnqueueDispatcher is called, interrupts
// must be enabled (once the scheduler is active on the current CPU) and no spinlocks,
// ChainLockTransactions, or locks conflicting with the object's destructor may be held so the
// synchronous iterative fallback can drain immediately.
class DeferredDeleter {
 public:
  // |disp| must be the Dispatcher base-subobject pointer (|this| in Dispatcher::fbl_recycle()) of
  // an object allocated with a new-expression whose reference count has reached zero, and |node|
  // its embedded, unqueued DeferredDeleteNode. Ownership of both passes to the deferred deletion
  // queue, which destroys the object with |delete disp| through the virtual ~Dispatcher.
  static void EnqueueDispatcher(Dispatcher* disp, DeferredDeleteNode* node) {
    rust_deferred_delete_enqueue_dispatcher(disp, node);
  }
};

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_DEFERRED_DELETER_H_
