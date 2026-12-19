// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT
#include "vm/vm_object.h"

#include <ktl/enforce.h>

extern "C" {
void rust_vm_object_recycle(VmObject* vmo);
uint32_t rust_vm_object_num_children(const VmObject* vmo);
}

// The final strong refcount of this VMO has reached zero in blockable thread context (and in
// drain-safe context if no DeferredDeleteScope is active), with `delete_node_` unqueued and full
// enclosing allocation provenance exposed: forward to `rust_vm_object_recycle` (`<VmObject as
// Recyclable>::recycle`), which checks the canary and enqueues `this` onto the current thread's
// deferred deletion queue.
void VmObject::fbl_recycle() { rust_vm_object_recycle(this); }

uint32_t VmObject::num_children() const { return rust_vm_object_num_children(this); }
