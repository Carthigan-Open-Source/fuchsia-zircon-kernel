// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_LAYOUT_H_
#define ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_LAYOUT_H_

#include <stddef.h>
#include <stdint.h>
#include <zircon/types.h>

#include <fbl/canary.h>
#include <fbl/intrusive_container_utils.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/name.h>
#include <fbl/recycler.h>
#include <fbl/ref_counted_upgradeable.h>
#include <ktl/type_traits.h>

#include "vm/vm_object.h"

// Layout contract between the C++ VmObject and its Rust mirror in //zircon/kernel/vm/vm_object.rs.
// bindgen turns this into the vm_object_bindings crate, where Rust asserts its own layout and
// constants against it at compile time.
//
// VmObject is not a standard-layout class, so offsetof on it is only conditionally supported; in
// our compiler and ABI the layout is deterministic, hence the -Winvalid-offsetof suppression.

// Opaque POD storage for VmObject::name_, whose size and alignment depend on WITH_LOCK_DEP
// (32 bytes / align 1 without lockdep; 48 bytes / align 8 with lockdep due to fbl::Name's
// lockdep-instrumented NullLock).
struct VmObjectNameStorage {
  alignas(fbl::Name<ZX_MAX_NAME_LEN, fbl::ThreadSafe::No>) unsigned char bytes[sizeof(
      fbl::Name<ZX_MAX_NAME_LEN, fbl::ThreadSafe::No>)];
};

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"

// LINT.IfChange(VmObjectLayout)
struct VmObjectLayout {
  using ChildListNode = fbl::TaggedDoublyLinkedListable<VmObject*, internal::ChildListTag>;
  using GlobalListNode = fbl::TaggedDoublyLinkedListable<VmObject*, internal::GlobalListTag>;
  using ContainableBases = fbl::ContainableBaseClasses<ChildListNode, GlobalListNode>;
  using RefCountedBase = fbl::RefCountedUpgradeable<VmObject>;

  static constexpr size_t kSize = sizeof(VmObject);
  static constexpr size_t kAlign = alignof(VmObject);

  // Base class subobjects cannot be named directly by offsetof, except via public members such as
  // ContainableBases::contained_nodes_. Pinning contained_nodes_ to offset 0, asserting that
  // Recyclable<VmObject> is empty (EBO), and requiring kCanaryOffset == kContainableBasesSize +
  // kRefCountedSize forces ContainableBases into [0, kContainableBasesSize) and RefCountedBase
  // into [kContainableBasesSize, kCanaryOffset). Within ContainableBases, ChildListNode and
  // GlobalListNode live inside a std::tuple whose element order is standard-library-defined
  // (declaration order in libc++; Rust does not access either node directly yet, and any future
  // Rust access must explicitly verify their relative offsets).
  static constexpr size_t kChildListNodeSize = sizeof(ChildListNode);
  static constexpr size_t kChildListNodeAlign = alignof(ChildListNode);
  static constexpr size_t kGlobalListNodeSize = sizeof(GlobalListNode);
  static constexpr size_t kGlobalListNodeAlign = alignof(GlobalListNode);
  static constexpr size_t kContainableBasesSize = sizeof(ContainableBases);
  static constexpr size_t kRefCountedSize = sizeof(RefCountedBase);
  static constexpr size_t kRefCountedAlign = alignof(RefCountedBase);
  static_assert(ktl::is_empty_v<fbl::Recyclable<VmObject>>);
  static_assert(offsetof(VmObject, contained_nodes_) == 0);
  static_assert(kContainableBasesSize == kChildListNodeSize + kGlobalListNodeSize);
  static_assert(kRefCountedSize == sizeof(int32_t));
  static_assert(kRefCountedAlign == alignof(int32_t));

  static constexpr size_t kCanaryOffset = offsetof(VmObject, canary_);
  static_assert(kCanaryOffset == kContainableBasesSize + kRefCountedSize);

  static constexpr size_t kOptionsOffset = offsetof(VmObject, options_);
  static constexpr size_t kCachePolicyOffset = offsetof(VmObject, cache_policy_);
  static constexpr size_t kMappingListOffset = offsetof(VmObject, mapping_list_);
  static constexpr size_t kChildrenListOffset = offsetof(VmObject, children_list_);
  static constexpr size_t kUserIdOffset = offsetof(VmObject, user_id_);
  static constexpr size_t kMappingListLenOffset = offsetof(VmObject, mapping_list_len_);
  static constexpr size_t kChildrenListLenOffset = offsetof(VmObject, children_list_len_);
  static constexpr size_t kNameOffset = offsetof(VmObject, name_);
  static constexpr size_t kChildObserverOffset = offsetof(VmObject, child_observer_);
  static constexpr size_t kDeferredDeleterOffset = offsetof(VmObject, deferred_deleter_);

  // Member sizes and alignments checked against the Rust VmObject fields.
  static constexpr size_t kCanarySize = sizeof(VmObject::canary_);
  static constexpr size_t kCanaryAlign = alignof(decltype(VmObject::canary_));
  static constexpr size_t kOptionsSize = sizeof(VmObject::options_);
  static constexpr size_t kOptionsAlign = alignof(decltype(VmObject::options_));
  static constexpr size_t kCachePolicySize = sizeof(VmObject::cache_policy_);
  static constexpr size_t kCachePolicyAlign = alignof(decltype(VmObject::cache_policy_));
  static constexpr size_t kMappingListSize = sizeof(VmObject::mapping_list_);
  static constexpr size_t kMappingListAlign = alignof(decltype(VmObject::mapping_list_));
  static constexpr size_t kChildrenListSize = sizeof(VmObject::children_list_);
  static constexpr size_t kChildrenListAlign = alignof(decltype(VmObject::children_list_));
  static constexpr size_t kUserIdSize = sizeof(VmObject::user_id_);
  static constexpr size_t kUserIdAlign = alignof(decltype(VmObject::user_id_));
  static constexpr size_t kMappingListLenSize = sizeof(VmObject::mapping_list_len_);
  static constexpr size_t kMappingListLenAlign = alignof(decltype(VmObject::mapping_list_len_));
  static constexpr size_t kChildrenListLenSize = sizeof(VmObject::children_list_len_);
  static constexpr size_t kChildrenListLenAlign = alignof(decltype(VmObject::children_list_len_));
  static constexpr size_t kNameSize = sizeof(VmObject::name_);
  static constexpr size_t kNameAlign = alignof(decltype(VmObject::name_));
  static constexpr size_t kChildObserverSize = sizeof(decltype(VmObject::child_observer_));
  static constexpr size_t kChildObserverAlign = alignof(decltype(VmObject::child_observer_));
  static constexpr size_t kDeferredDeleterSize = sizeof(VmObject::deferred_deleter_);
  static constexpr size_t kDeferredDeleterAlign = alignof(decltype(VmObject::deferred_deleter_));

  static_assert(sizeof(VmObjectNameStorage) == kNameSize);
  static_assert(alignof(VmObjectNameStorage) == kNameAlign);

  static constexpr uint32_t kMagic = fbl::magic("VMO_");
  static constexpr uint32_t kPaged = VmObject::kPaged;
};
// LINT.ThenChange(
//   //zircon/kernel/vm/include/vm/vm_object.h:VmObjectLayout,
//   //zircon/kernel/vm/vm_object.rs:VmObjectLayout,
// )

#pragma GCC diagnostic pop

#endif  // ZIRCON_KERNEL_VM_INCLUDE_VM_VM_OBJECT_LAYOUT_H_
