// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_LIB_ARCH_INCLUDE_LIB_ARCH_RISCV64_FEATURE_H_
#define ZIRCON_KERNEL_LIB_ARCH_INCLUDE_LIB_ARCH_RISCV64_FEATURE_H_

#include <zircon/assert.h>

#include <cstddef>
#include <cstdint>
#include <string_view>
#include <type_traits>

namespace arch {

// An enumeration of RISC-V features.
//
// This is not intended to be exhaustive, but rather to include the features
// that the kernel currently depends on.
//
// Values should not be prescribed manually and are intended to automatically
// increment from 0.
enum class RiscvFeature {
  // Extension for supervisor based timer
  kSstc,

  // SuperVisor extension for Page-Based Memory Types
  kSvpbmt,

  // The standard V extension for vector support
  kVector,

  // Cache-Block Management Operations
  kZicbom,

  // Cache-Block Zero Operations
  kZicboz,

  // Counter CSRs are accessible
  kZicntr,

  // Not a real feature, but a bookend that allows us to calculate the largest
  // underlying enum value.
  kMax,

  // No values should appear after kMax.
};

// The Rust `libarch::riscv64::RiscvFeature` enum uses these discriminants as
// bit indices in `RiscvFeatures::bits_`, so pin them to catch accidental shifts.
static_assert(static_cast<size_t>(RiscvFeature::kSstc) == 0);
static_assert(static_cast<size_t>(RiscvFeature::kSvpbmt) == 1);
static_assert(static_cast<size_t>(RiscvFeature::kVector) == 2);
static_assert(static_cast<size_t>(RiscvFeature::kZicbom) == 3);
static_assert(static_cast<size_t>(RiscvFeature::kZicboz) == 4);
static_assert(static_cast<size_t>(RiscvFeature::kZicntr) == 5);
static_assert(static_cast<size_t>(RiscvFeature::kMax) == 6);
static_assert(static_cast<size_t>(RiscvFeature::kMax) <= 64);

// A simple container abstraction around the set of RISC-V features.
//
// The layout is mirrored directly by `libarch::riscv64::RiscvFeatures` in
// `//zircon/kernel/lib/arch/src/riscv64/feature.rs`.
class RiscvFeatures {
 public:
  // Whether a given feature is supported.
  constexpr bool operator[](RiscvFeature feature) const {
    ZX_DEBUG_ASSERT(static_cast<size_t>(feature) < static_cast<size_t>(RiscvFeature::kMax));
    return (bits_ & (uint64_t{1} << static_cast<size_t>(feature))) != 0;
  }

  constexpr RiscvFeatures& operator&=(const RiscvFeatures& other) {
    bits_ &= other.bits_;
    cbom_size_ = (cbom_size_ < other.cbom_size_) ? cbom_size_ : other.cbom_size_;
    cboz_size_ = (cboz_size_ < other.cboz_size_) ? cboz_size_ : other.cboz_size_;
    return *this;
  }

  // Sets support for a given feature.
  constexpr RiscvFeatures& Set(RiscvFeature feature, bool supported = true) {
    ZX_DEBUG_ASSERT(static_cast<size_t>(feature) < static_cast<size_t>(RiscvFeature::kMax));
    const uint64_t mask = uint64_t{1} << static_cast<size_t>(feature);
    if (supported) {
      bits_ |= mask;
    } else {
      bits_ &= ~mask;
    }
    return *this;
  }

  // Sets all features referenced in an ISA string.
  RiscvFeatures& SetMany(std::string_view isa_string);

  constexpr uint16_t cbom_size() const { return cbom_size_; }
  constexpr uint16_t cboz_size() const { return cboz_size_; }

  RiscvFeatures& SetCbomSize(uint16_t size) {
    ZX_DEBUG_ASSERT((*this)[RiscvFeature::kZicbom]);
    cbom_size_ = size;
    return *this;
  }

  RiscvFeatures& SetCbozSize(uint16_t size) {
    ZX_DEBUG_ASSERT((*this)[RiscvFeature::kZicboz]);
    cboz_size_ = size;
    return *this;
  }

 private:
  uint64_t bits_ = 0;
  uint16_t cbom_size_ = 0;
  uint16_t cboz_size_ = 0;
};
static_assert(std::is_standard_layout_v<RiscvFeatures>);
static_assert(std::is_trivially_copyable_v<RiscvFeatures>);
static_assert(sizeof(RiscvFeatures) == 16);
static_assert(alignof(RiscvFeatures) == 8);

}  // namespace arch

#endif  // ZIRCON_KERNEL_LIB_ARCH_INCLUDE_LIB_ARCH_RISCV64_FEATURE_H_
