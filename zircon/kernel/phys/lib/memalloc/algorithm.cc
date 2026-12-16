// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "algorithm.h"

#include <lib/fit/result.h>
#include <lib/memalloc/range.h>
#include <lib/zbi-format/memory.h>
#include <zircon/assert.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <initializer_list>
#include <limits>
#include <optional>

namespace memalloc {

constexpr uint64_t kMax = std::numeric_limits<uint64_t>::max();

namespace {

constexpr uint64_t GetLeft(const Range& range) { return range.addr; }

constexpr uint64_t GetRight(const Range& range) {
  return GetLeft(range) + std::min(kMax - GetLeft(range), range.size);
}

// A fixed-size array indexed by Type, normalizing unknown types to kReserved.
template <typename T>
class TypeArray {
 public:
  constexpr T& operator[](Type type) { return values_[Index(type)]; }
  constexpr const T& operator[](Type type) const { return values_[Index(type)]; }

  constexpr auto begin() { return values_.begin(); }
  constexpr auto end() { return values_.end(); }
  constexpr auto begin() const { return values_.begin(); }
  constexpr auto end() const { return values_.end(); }

 private:
  static constexpr size_t Index(Type type) {
    uint64_t type_val = static_cast<uint64_t>(type);
    switch (type_val) {
      case ZBI_MEM_TYPE_RAM:
        return 0;
      case ZBI_MEM_TYPE_PERIPHERAL:
        return 1;
      case kMinAllocatedTypeValue ... kMaxAllocatedTypeValue - 1:
        static_assert(kNumBaseTypes == 3);
        return kNumBaseTypes + static_cast<size_t>(type_val - kMinAllocatedTypeValue);
      case ZBI_MEM_TYPE_RESERVED:
      default:
        // Normalize to kReserved if unknown.
        return 2;
    }
  }

  std::array<T, kNumBaseTypes + kNumAllocatedTypes> values_ = {};
};

// The ActiveRangeScanner.
//
// This object scans unique addresses delimited by the start and endpoints of ranges in a
// RangeStream.  At each address, the ActiveRangeScanner takes into account for which types there
// are active ranges and for which types there aren't.
//
// The `ends_` field is a type-indexed array which holds the endpoints of active ranges.
// If there is no active range of a type, then None is stored at `ends_` for that type.  `ends_` is
// updated at each step to reflect the active range state at the address the ActiveRangeScanner is
// currently on.
//
// For example, suppose we had the following input ranges:
//
// [ kFreeRam ]
// [   kFreeRam  ]
//       [ kReserved ]
//
// Then we lower to the unique addresses[1] delimited by the ranges as so:
//
// |     |       |   |
//
// And then at each step we track the set of active range types.  Like so:
//
// Step 1)
//
// |     |       |   |
// ^
// Active: kFreeRam
//
// Step 2)
//
// |     |       |   |
//       ^
//       Active: kFreeRam, kReserved
//
// Step 3)
//
// |     |       |   |
//               ^
//               Active: kReserved
//
// Step 4)
//
// |     |       |   |
//                   ^
//                   Active: None
//
// [1] Not entirely all unique addresses-- only the largest valued end between active ranges of the
// same type is tracked.
class ActiveRangeScanner {
 public:
  explicit ActiveRangeScanner(RangeStream ranges) : ranges_(ranges) { Advance(); }

  // Advance the sweep line to the next address.
  //
  // The set of active range types may change, so we expire ranges ending at that address and
  // activate all non-empty ranges starting at it. Returns std::nullopt once all ranges have
  // been swept.
  std::optional<uint64_t> Step() {
    // First we get the earliest end point from the list of active ends, store it in `next_end`.
    std::optional<uint64_t> next_end;
    for (std::optional<uint64_t> end : ends_) {
      if (end) {
        next_end = next_end ? std::min(*next_end, *end) : end;
      }
    }

    // Then peek at the output of the RangeStream to get the next start, store it in `next_start`.
    const std::optional<uint64_t> next_start =
        next_ ? std::make_optional(GetLeft(*next_)) : std::nullopt;
    if (!next_end && !next_start) {
      return std::nullopt;
    }

    // Let `next_addr` be the minimum start or endpoint which has yet to be yielded.
    const uint64_t next_addr = std::min(next_end.value_or(kMax), next_start.value_or(kMax));

    // If we picked and endpoint, be sure to clear it from the list of endpoints.
    for (std::optional<uint64_t>& end : ends_) {
      if (end == next_addr) {
        end = std::nullopt;
      }
    }

    // Drain all the starts of ranges in the RangeStream which are also at `next_addr` and update
    // `ends_`.
    while (next_ && GetLeft(*next_) == next_addr) {
      const uint64_t end = GetRight(*next_);
      ZX_DEBUG_ASSERT(next_addr < end);
      std::optional<uint64_t> active_end = ends_[next_->type];
      ends_[next_->type] = active_end ? std::max(*active_end, end) : end;
      Advance();
    }

    return next_addr;
  }

  bool IsActive(Type type) const { return ends_[type].has_value(); }

  // Gives the active range type with the highest relative precedence,
  // std::nullopt if there are no active ranges, or fit::failed if
  // * two different allocated types are active
  // * both an allocated type and one of kReserved or kPeripheral are active.
  fit::result<fit::failed, std::optional<Type>> DominantType() const {
    // First look through the base types in reverse-order of precedence (so
    // "last wins").
    std::optional<Type> active_base;
    for (Type type : {Type::kFreeRam, Type::kPeripheral, Type::kReserved}) {
      if (IsActive(type)) {
        active_base = type;
      }
    }

    std::optional<Type> active_allocated;
    for (uint64_t i = kMinAllocatedTypeValue; i < kMaxAllocatedTypeValue; ++i) {
      Type type = static_cast<Type>(i);
      if (IsActive(type)) {
        // If there is a non-kFreeRam base type or another allocated type
        // active, that's an error.
        if ((active_base && *active_base != Type::kFreeRam) || active_allocated) {
          return fit::failed();
        }
        active_allocated = type;
      }
    }

    // Give an active allocated type precedence, as we now know that it can only
    // carve out subranges of active free RAM.
    if (active_allocated) {
      return fit::ok(*active_allocated);
    }
    if (active_base) {
      return fit::ok(*active_base);
    }
    return fit::ok(std::nullopt);
  }

 private:
  void Advance() {
    do {
      next_ = ranges_();
    } while (next_ && GetLeft(*next_) == GetRight(*next_));
  }

  RangeStream ranges_;
  const Range* next_ = nullptr;
  TypeArray<std::optional<uint64_t>> ends_;
};

}  // namespace

const Range* RangeStream::operator()() {
  static constexpr auto at_end = [](const auto& ctx) { return ctx.it_ == ctx.ranges_.end(); };

  // Dereferencing a std::span iterator returns a reference.
  constexpr auto to_ptr = [](auto it) -> const Range* { return &(*it); };

  // We want to take the lexicographic minimum among the ranges currently
  // pointed to by the context.
  auto state_it =
      std::min_element(state_.begin(), state_.end(), [](const auto& ctx_a, const auto& ctx_b) {
        // Take any non-'end' iterator to be strictly less than any 'end' one.
        if (at_end(ctx_a)) {
          return false;
        }
        if (at_end(ctx_b)) {
          return !at_end(ctx_a);
        }
        return *ctx_a.it_ < *ctx_b.it_;
      });
  if (state_it == state_.end() || at_end(*state_it)) {
    return nullptr;
  }
  return to_ptr(state_it->it_++);
}

fit::result<fit::failed> FindNormalizedRamRanges(RangeStream ranges, RangeCallback cb) {
  return FindNormalizedRanges(
      ranges, [&cb](const Range& range) { return range.type != Type::kFreeRam || cb(range); });
}

fit::result<fit::failed> FindNormalizedRanges(RangeStream ranges, RangeCallback cb) {
  // The strategy is to step through each range endpoint with the ActiveRangeScanner.  We prepare a
  // pending range, assigning a start address and type.  When a step changes the dominant active
  // type, we yield the pending range.  Then as soon as we find a new dominant type, we prepare a
  // new pending range and continue.

  ActiveRangeScanner scanner(ranges);

  // These variables track our pending range.
  std::optional<Type> current_type;
  uint64_t current_start = 0;

  while (std::optional<uint64_t> addr = scanner.Step()) {
    // Save the new dominant type to `next_type`.
    fit::result<fit::failed, std::optional<Type>> result = scanner.DominantType();
    if (result.is_error()) {
      return result.take_error();
    }
    std::optional<Type> next_type = result.value();

    // The dominant type hasn't changed.
    if (next_type == current_type) {
      continue;
    }

    // The dominant type has changed, so yield our pending range.
    if (current_type) {
      ZX_DEBUG_ASSERT(current_start < *addr);
      if (!cb({.addr = current_start, .size = *addr - current_start, .type = *current_type})) {
        return fit::ok();
      }
    }

    // Start the new pending range.
    current_start = *addr;
    current_type = next_type;
  }

  // There should be no active ranges tracked now, normalized or otherwise.
  ZX_DEBUG_ASSERT(!current_type);
  ZX_DEBUG_ASSERT(scanner.DominantType().is_ok());
  ZX_DEBUG_ASSERT(!scanner.DominantType().value());
  return fit::ok();
}

}  // namespace memalloc
