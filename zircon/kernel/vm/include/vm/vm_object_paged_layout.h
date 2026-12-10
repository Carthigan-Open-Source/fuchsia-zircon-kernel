// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_LAYOUT_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_LAYOUT_H_

#include <stddef.h>

#include <fbl/recycler.h>
#include <ktl/type_traits.h>
#include <vm/vm_object.h>
#include <vm/vm_object_paged.h>

// Layout contract between the C++ VmObjectPaged and its Rust mirror in
// //zircon/kernel/vm/vm_object_paged.rs. bindgen turns this into the vm_object_paged_bindings
// crate, where Rust asserts its own layout and constants against it at compile time.
//
// VmObjectPaged is not a standard-layout class, so offsetof on it is only conditionally supported;
// in our compiler and ABI the layout is deterministic, hence the -Winvalid-offsetof suppression.

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"

// LINT.IfChange(VmObjectPagedLayout)
struct VmObjectPagedLayout {
  static constexpr size_t kSize = sizeof(VmObjectPaged);
  static constexpr size_t kAlign = alignof(VmObjectPaged);

  // VmObjectPaged privately inherits VmObject non-virtually at offset 0. Pinning VmObject's
  // offset-0 `contained_nodes_` member to offset 0 in VmObjectPaged and asserting that the first
  // VmObjectPaged member begins at sizeof(VmObject) guarantees VmObject occupies [0, kVmoSize)
  // without tail-padding reuse.
  static constexpr size_t kVmoSize = sizeof(VmObject);
  static constexpr size_t kVmoAlign = alignof(VmObject);
  static_assert(ktl::is_empty_v<fbl::Recyclable<VmObjectPaged>>);
  static_assert(offsetof(VmObject, contained_nodes_) == 0);
  static_assert(offsetof(VmObjectPaged, contained_nodes_) == 0,
                "VmObject base subobject must be at offset 0 of VmObjectPaged");
  static_assert(offsetof(VmObjectPaged, reference_list_node_state_) == kVmoSize);

  static constexpr size_t kReferenceListNodeStateOffset =
      offsetof(VmObjectPaged, reference_list_node_state_);
  static constexpr size_t kReferenceListOffset = offsetof(VmObjectPaged, reference_list_);
  // `parent_` is the Rust `parent` field, a `KCell<Option<NonNull<VmObjectPaged>>, _>`.
  static constexpr size_t kParentOffset = offsetof(VmObjectPaged, parent_);
  static constexpr size_t kCowPagesOffset = offsetof(VmObjectPaged, cow_pages_);
  static constexpr size_t kCowRangeOffset = offsetof(VmObjectPaged, cow_range_);
  static constexpr size_t kUserStreamSizeOffset = offsetof(VmObjectPaged, user_stream_size_);

  // Member sizes and alignments checked against the Rust VmObjectPaged fields.
  static constexpr size_t kReferenceListNodeStateSize =
      sizeof(VmObjectPaged::reference_list_node_state_);
  static constexpr size_t kReferenceListNodeStateAlign =
      alignof(decltype(VmObjectPaged::reference_list_node_state_));
  static constexpr size_t kReferenceListSize = sizeof(VmObjectPaged::reference_list_);
  static constexpr size_t kReferenceListAlign = alignof(decltype(VmObjectPaged::reference_list_));
  static constexpr size_t kParentSize = sizeof(decltype(VmObjectPaged::parent_));
  static constexpr size_t kParentAlign = alignof(decltype(VmObjectPaged::parent_));
  static constexpr size_t kCowPagesSize = sizeof(VmObjectPaged::cow_pages_);
  static constexpr size_t kCowPagesAlign = alignof(decltype(VmObjectPaged::cow_pages_));
  static constexpr size_t kCowRangeSize = sizeof(VmObjectPaged::cow_range_);
  static constexpr size_t kCowRangeAlign = alignof(decltype(VmObjectPaged::cow_range_));
  static constexpr size_t kUserStreamSizeSize = sizeof(VmObjectPaged::user_stream_size_);
  static constexpr size_t kUserStreamSizeAlign =
      alignof(decltype(VmObjectPaged::user_stream_size_));
};
// LINT.ThenChange(
//   //zircon/kernel/vm/include/vm/vm_object_paged.h:VmObjectPagedLayout,
//   //zircon/kernel/vm/vm_object_paged.rs:VmObjectPagedLayout,
// )

#pragma GCC diagnostic pop

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_PAGED_LAYOUT_H_
