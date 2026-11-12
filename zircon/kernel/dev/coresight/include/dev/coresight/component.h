// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_DEV_CORESIGHT_INCLUDE_DEV_CORESIGHT_COMPONENT_H_
#define ZIRCON_KERNEL_DEV_CORESIGHT_INCLUDE_DEV_CORESIGHT_COMPONENT_H_

#include <zircon/assert.h>

#include <cstddef>
#include <cstdint>
#include <string_view>
#include <utility>

#include <hwreg/bitfields.h>
#include <hwreg/mmio.h>

extern "C" {
const char* rust_coresight_class_id_to_string(uint8_t raw_classid, size_t* out_len);
uint16_t rust_coresight_get_designer(const uint32_t* base);
}

namespace coresight {

// Typically components are 4KiB in size; the spec permits them to be larger.
constexpr size_t kMinimumComponentSize = 4096;

// Device architecture constants for ARM-designed components.
namespace arm {

// DEVARCH.ARCHITECT.
constexpr uint16_t kArchitect = 0x23b;

// DEVARCH.ARCHID values.
namespace archid {

constexpr uint16_t kCti = 0x1a14;
constexpr uint16_t kEtm3 = 0x3a13;
constexpr uint16_t kEtm4 = 0x4a13;
constexpr uint16_t kPmu2 = 0x1a16;
constexpr uint16_t kPmu3 = 0x2a16;
constexpr uint16_t kRomTable = 0x0af7;
constexpr uint16_t kCoreDebugInterface8_0A = 0x6a15;
constexpr uint16_t kCoreDebugInterface8_1A = 0x7a15;
constexpr uint16_t kCoreDebugInterface8_2A = 0x8a15;

}  // namespace archid

}  // namespace arm

// [CS] B2.2.1
// The first component identification register (CIDR1).
struct ComponentIdRegister : public hwreg::RegisterBase<ComponentIdRegister, uint32_t> {
  enum class Class : uint8_t {
    kGenericVerification = 0x0,
    k0x1RomTable = 0x1,
    kCoreSight = 0x9,
    kPeripheralTestBlock = 0xb,
    kGenericIp = 0xe,
    kNonStandard = 0xf,  // For older components without standardized registers.
  };
  DEF_RSVDZ_FIELD(31, 8);
  // Should conventionally be called |class| to match the spec, but that is a
  // C++ keyword.
  DEF_ENUM_FIELD(Class, 7, 4, classid);
  DEF_FIELD(3, 0, prmbl_1);

  static auto Get() { return hwreg::RegisterAddr<ComponentIdRegister>(0xff4); }
};

inline std::string_view ToString(ComponentIdRegister::Class classid) {
  size_t len = 0;
  const char* ptr = rust_coresight_class_id_to_string(std::to_underlying(classid), &len);
  return std::string_view(ptr, len);
}

// [CS] B2.2.2
// JEDEC ID of the designer.
inline uint16_t GetDesigner(hwreg::RegisterMmio io) {
  return rust_coresight_get_designer(reinterpret_cast<const uint32_t*>(io.base()));
}

// B2.3.3
// Used to determine whether two components have an affinity with one another
// (e.g., if both correspond to the same CPU).
//
// This 64-bit register is actually an amalgamation of the two device affinity
// registers, DEVAFF0 and DEVAFF1. We combine them as, in practice, the
// resulting value is typically that of the 64-bit MPIDR register of the
// associated CPU.
struct DeviceAffinityRegister : public hwreg::RegisterBase<DeviceAffinityRegister, uint64_t> {
  static auto Get() { return hwreg::RegisterAddr<ComponentIdRegister>(0xfa8); }
};

// [CS] B2.3.4
// Identifies the architect and architecture of a CoreSight component
// (DEVARCH).
struct DeviceArchRegister : public hwreg::RegisterBase<DeviceArchRegister, uint32_t> {
  DEF_FIELD(31, 21, architect);
  DEF_BIT(20, present);
  DEF_FIELD(19, 16, revision);
  DEF_FIELD(15, 0, archid);

  static auto Get() { return hwreg::RegisterAddr<DeviceArchRegister>(0xfbc); }
};

}  // namespace coresight

#endif  // ZIRCON_KERNEL_DEV_CORESIGHT_INCLUDE_DEV_CORESIGHT_COMPONENT_H_
