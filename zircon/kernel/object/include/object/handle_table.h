// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_HANDLE_TABLE_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_HANDLE_TABLE_H_

#include <lib/object-constants.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <kernel/ffi.h>

extern "C" {
void rust_handle_table_init(void* storage);
void rust_handle_table_destroy(void* storage);
zx_status_t rust_handle_table_clean(void* storage);
}

// A HandleTable is the data structure which stores the Handles
// associated with one or more ProcessDispatchers.
class HandleTable {
 public:
  HandleTable() { rust_handle_table_init(&storage_); }
  ~HandleTable() { rust_handle_table_destroy(&storage_); }

  HandleTable(const HandleTable&) = delete;
  HandleTable(HandleTable&&) = delete;

  HandleTable& operator=(const HandleTable&) = delete;
  HandleTable& operator=(HandleTable&&) = delete;

  // Called when all the containing ProcessDispatchers have transitioned to the Dead state.
  void Clean() { rust_handle_table_clean(&storage_); }

 private:
  // Backing storage for the Rust `HandleTable` (see handle_table.rs), which owns all of the
  // state; this class is only a thin wrapper around it.
  OpaqueStorage<kHandleTableStorageSize, kHandleTableStorageAlign> storage_;
};

static_assert(sizeof(HandleTable) == kHandleTableStorageSize);
static_assert(alignof(HandleTable) == kHandleTableStorageAlign);

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_HANDLE_TABLE_H_
