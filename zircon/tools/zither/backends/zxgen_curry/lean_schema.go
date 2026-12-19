// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package zxgen_curry

import (
	"fmt"
	"math/big"
	"strconv"
	"strings"
)

// Default Lean 4 namespaces emitted in zx.lean and zx_syscalls.lean for the VX
// Zircon TCB (`//sdk/vx/tcb/zircon/types`).
const (
	leanNamespace         = "Sdk.Vx.Tcb.Zircon.Types"
	leanSyscallsNamespace = "Sdk.Vx.Tcb.Zircon.SyscallNumbers"
)

type scalarPrimInfo struct {
	bitWidth  int
	signed    bool
	isBool    bool
	isNatSize bool
}

func primInfoOfRustScalar(rustType string) (scalarPrimInfo, bool) {
	switch rustType {
	case "bool":
		return scalarPrimInfo{bitWidth: 1, signed: false, isBool: true}, true
	case "i8":
		return scalarPrimInfo{bitWidth: 8, signed: true}, true
	case "u8":
		return scalarPrimInfo{bitWidth: 8, signed: false}, true
	case "i16":
		return scalarPrimInfo{bitWidth: 16, signed: true}, true
	case "u16":
		return scalarPrimInfo{bitWidth: 16, signed: false}, true
	case "i32":
		return scalarPrimInfo{bitWidth: 32, signed: true}, true
	case "u32":
		return scalarPrimInfo{bitWidth: 32, signed: false}, true
	case "i64", "isize":
		return scalarPrimInfo{bitWidth: 64, signed: true}, true
	case "u64", "usize":
		return scalarPrimInfo{bitWidth: 64, signed: false, isNatSize: true}, true
	default:
		return scalarPrimInfo{}, false
	}
}

func parseConstBigInt(name string, raw any) (*big.Int, error) {
	s, ok := raw.(string)
	if !ok {
		return nil, fmt.Errorf("constant %s: expected integer string, got %T", name, raw)
	}
	n, ok := new(big.Int).SetString(s, 10)
	if !ok {
		return nil, fmt.Errorf("constant %s: malformed decimal integer %q", name, s)
	}
	return n, nil
}

func checkBitVecRange(name string, val *big.Int, bitWidth int, signed bool) error {
	if !signed {
		upper := new(big.Int).Lsh(big.NewInt(1), uint(bitWidth))
		if val.Sign() < 0 || val.Cmp(upper) >= 0 {
			return fmt.Errorf("constant %s: unsigned value %s out of %d-bit range", name, val.String(), bitWidth)
		}
		return nil
	}
	half := new(big.Int).Lsh(big.NewInt(1), uint(bitWidth-1))
	lower := new(big.Int).Neg(half)
	if val.Cmp(lower) < 0 || val.Cmp(half) >= 0 {
		return fmt.Errorf("constant %s: signed value %s out of %d-bit range", name, val.String(), bitWidth)
	}
	return nil
}

func fmtLeanInt(n *big.Int) string {
	if n.Sign() < 0 {
		return "(" + n.String() + ")"
	}
	return n.String()
}

func fmtLeanBitVecExpr(name string, typeName string, val *big.Int, info scalarPrimInfo) (string, error) {
	if err := checkBitVecRange(name, val, info.bitWidth, info.signed); err != nil {
		return "", err
	}
	if val.Sign() < 0 {
		return fmt.Sprintf("def %s : %s := BitVec.ofInt %d %s", name, typeName, info.bitWidth, fmtLeanInt(val)), nil
	}
	return fmt.Sprintf("def %s : %s := BitVec.ofNat %d %s", name, typeName, info.bitWidth, val.String()), nil
}

func fmtLeanBool(b bool) string {
	if b {
		return "true"
	}
	return "false"
}

func fmtLeanRegWidth(w string) (string, error) {
	switch w {
	case "w32":
		return ".w32", nil
	case "x64":
		return ".x64", nil
	default:
		return "", fmt.Errorf("unsupported reg_width %q", w)
	}
}

func fmtLeanParamLoc(loc paramLoc) (string, error) {
	switch loc.Kind {
	case "reg":
		return fmt.Sprintf(".reg %d", loc.IndexOrOffset), nil
	case "stack":
		return fmt.Sprintf(".stack %d", loc.IndexOrOffset), nil
	default:
		return "", fmt.Errorf("unsupported param_loc kind %q", loc.Kind)
	}
}

func fmtLeanCategory(cat string) (string, error) {
	switch cat {
	case "", "basic":
		return ".basic", nil
	case "internal":
		return ".internal", nil
	case "next":
		return ".next", nil
	case "test_category1":
		return ".testCategory1", nil
	case "test_category2":
		return ".testCategory2", nil
	default:
		return "", fmt.Errorf("unsupported syscall category %q", cat)
	}
}

func structConstPrefix(s loweredStruct) string {
	return strings.ToUpper(strings.TrimSuffix(s.AliasName, "_t"))
}

func structFieldConstStem(s loweredStruct, f loweredField) string {
	fieldName := strings.TrimSuffix(f.RustName, "_")
	return structConstPrefix(s) + "_" + strings.ToUpper(fieldName)
}

func renderLeanSchema(abi *loweredABI, ns string) ([]byte, error) {
	if ns == "" {
		ns = leanNamespace
	}
	bitsByRust := make(map[string]loweredScalar, len(abi.Bits))
	for _, b := range abi.Bits {
		bitsByRust[b.RustName] = b
	}
	enumsByRust := make(map[string]loweredScalar, len(abi.Enums))
	for _, e := range abi.Enums {
		enumsByRust[e.RustName] = e
	}
	aliasesByRust := make(map[string]loweredScalar, len(abi.Aliases))
	for _, a := range abi.Aliases {
		aliasesByRust[a.RustName] = a
	}

	definedConsts := make(map[string]bool, len(abi.Consts))
	for _, c := range abi.Consts {
		definedConsts[c.Name] = true
	}

	resolveScalarPrim := func(rustType string) (scalarPrimInfo, bool) {
		cur := rustType
		for range len(abi.Aliases) + 2 {
			if info, ok := primInfoOfRustScalar(cur); ok {
				return info, true
			}
			if a, ok := aliasesByRust[cur]; ok {
				cur = a.RustType
				continue
			}
			if b, ok := bitsByRust[cur]; ok {
				cur = b.RustType
				continue
			}
			if e, ok := enumsByRust[cur]; ok {
				cur = e.RustType
				continue
			}
			return scalarPrimInfo{}, false
		}
		return scalarPrimInfo{}, false
	}

	emitScalarAbbrev := func(s loweredScalar) (string, error) {
		info, ok := resolveScalarPrim(s.RustType)
		if !ok {
			return "", fmt.Errorf("type %s has unsupported underlying type %q", s.IRName, s.RustType)
		}
		if info.isBool {
			return fmt.Sprintf("abbrev %s := Bool", s.RustName), nil
		}
		return fmt.Sprintf("abbrev %s := BitVec %d", s.RustName, info.bitWidth), nil
	}

	emitTopConst := func(c loweredConst) (string, error) {
		if c.RustType == "bool" {
			b, ok := c.Value.(bool)
			if !ok {
				return "", fmt.Errorf("constant %s: expected bool value, got %T", c.Name, c.Value)
			}
			boolType := "Bool"
			if c.AliasType != "" {
				if a, ok := aliasesByRust[c.AliasType]; ok {
					if info, ok := resolveScalarPrim(a.RustType); ok && info.isBool {
						boolType = a.RustName
					}
				}
			}
			return fmt.Sprintf("def %s : %s := %s", c.Name, boolType, fmtLeanBool(b)), nil
		}
		if c.RustType == "&str" {
			s, ok := c.Value.(string)
			if !ok {
				return "", fmt.Errorf("constant %s: expected string value, got %T", c.Name, c.Value)
			}
			return fmt.Sprintf("def %s : String := %s", c.Name, strconv.Quote(s)), nil
		}

		val, err := parseConstBigInt(c.Name, c.Value)
		if err != nil {
			return "", err
		}

		if b, ok := bitsByRust[c.RustType]; ok {
			info, ok := resolveScalarPrim(b.RustType)
			if !ok || info.isBool {
				return "", fmt.Errorf("bits %s has unsupported underlying type %q", b.IRName, b.RustType)
			}
			return fmtLeanBitVecExpr(c.Name, b.RustName, val, info)
		}
		if e, ok := enumsByRust[c.RustType]; ok {
			info, ok := resolveScalarPrim(e.RustType)
			if !ok || info.isBool {
				return "", fmt.Errorf("enum %s has unsupported underlying type %q", e.IRName, e.RustType)
			}
			return fmtLeanBitVecExpr(c.Name, e.RustName, val, info)
		}

		// Constants declared through a FIDL scalar alias (such as `Result`,
		// `Status`, `Signals`, `VmOption`, `Time`, `Koid`, `PacketType`,
		// `RsrcFlags`, `RsrcSystemBase`, or `SystemEventType`) keep their
		// fixed-width `Zx*` `BitVec` type.
		if c.AliasType != "" {
			if a, ok := aliasesByRust[c.AliasType]; ok {
				info, ok := resolveScalarPrim(a.RustType)
				if !ok || info.isBool {
					return "", fmt.Errorf("alias %s has unsupported underlying type %q", a.IRName, a.RustType)
				}
				return fmtLeanBitVecExpr(c.Name, a.RustName, val, info)
			}
		}

		if info, ok := resolveScalarPrim(c.RustType); ok && !info.isBool {
			// Unaliased 64-bit unsigned and `usize` constants in `zx` represent
			// byte/handle/item capacity bounds (`ZX_CHANNEL_MAX_MSG_BYTES`,
			// `ZX_MAX_NAME_LEN`, `ZX_CPU_SET_MAX_CPUS`, etc.) consumed as `Nat`
			// lengths; fixed-width 8/16/32-bit unsigned constants (`uint32`
			// C-header flags, options, property IDs, and `ZX_HANDLE_INVALID`)
			// retain their exact `BitVec <width>` type with checked bounds.
			if info.isNatSize {
				if val.Sign() < 0 {
					return "", fmt.Errorf("constant %s: negative unsigned value %s", c.Name, val.String())
				}
				return fmt.Sprintf("def %s : Nat := %s", c.Name, val.String()), nil
			}
			if info.signed {
				return fmt.Sprintf("def %s : Int := %s", c.Name, fmtLeanInt(val)), nil
			}
			return fmtLeanBitVecExpr(c.Name, fmt.Sprintf("BitVec %d", info.bitWidth), val, info)
		}
		return "", fmt.Errorf("constant %s has unsupported Rust type %q", c.Name, c.RustType)
	}

	var out strings.Builder
	lines := []string{
		"/-",
		"Copyright 2026 The Fuchsia Authors. All rights reserved.",
		"Use of this source code is governed by a BSD-style license that can be",
		"found in the LICENSE file.",
		"-/",
		"",
		fmt.Sprintf("-- DO NOT EDIT. Generated from FIDL library %s by zither, a Fuchsia", abi.Library),
		"-- platform tool.",
		"-- Definitions only (zero theorems, zero tactics) -- safe for `role = \"trusted\"`.",
		"",
		"module",
		"",
		fmt.Sprintf("namespace %s", ns),
		"",
		"@[expose] public section",
		"",
		fmt.Sprintf("def libraryName : String := %s", strconv.Quote(abi.Library)),
		"",
		"/-- AAPCS64 parameter register width (`w0..w7` vs `x0..x7`). -/",
		"inductive RegWidth where",
		"  | w32",
		"  | x64",
		"  deriving DecidableEq, BEq",
		"",
		"/-- AAPCS64 argument passing location (`x0..x7` for `0..7`, caller stack `[sp + off]` for `>= 8`). -/",
		"inductive ParamLoc where",
		"  | reg (index : Nat)",
		"  | stack (byteOffset : Nat)",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Declarative C-ABI parameter descriptor for one Zircon syscall argument. -/",
		"structure ParamAbi where",
		"  name : String",
		"  rustType : String",
		"  width : RegWidth",
		"  loc : ParamLoc",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Declarative C-ABI field descriptor for a representable Zircon struct. -/",
		"structure StructFieldAbi where",
		"  rustName : String",
		"  rustType : String",
		"  offset : Nat",
		"  size : Nat",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Declarative C-ABI layout descriptor for a representable Zircon struct. -/",
		"structure StructAbi where",
		"  irName : String",
		"  rustName : String",
		"  aliasName : String",
		"  size : Nat",
		"  alignment : Nat",
		"  fields : List StructFieldAbi",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Syscall ABI category matching `zither`'s `SyscallCategory`. -/",
		"inductive SyscallCategory where",
		"  | basic",
		"  | internal",
		"  | next",
		"  | testCategory1",
		"  | testCategory2",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Declarative Zircon vDSO syscall ABI descriptor generated from `zx.fidl.json`. -/",
		"structure SyscallAbi where",
		"  cName : String",
		"  shortSuffix : String",
		"  upperName : String",
		"  slot : Nat",
		"  params : List ParamAbi",
		"  rustRet : String",
		"  category : SyscallCategory",
		"  isVdsocall : Bool",
		"  isConst : Bool",
		"  isTestonly : Bool",
		"  noreturn : Bool",
		"  blocking : Bool",
		"  deriving DecidableEq, BEq",
		"",
		"/-- Convert a signed Zircon status integer to two's-complement `BitVec 32`. -/",
		"def zxErrOfInt (n : Int) : BitVec 32 :=",
		"  BitVec.ofInt 32 n",
		"",
	}

	var scalarAliases []loweredScalar
	for _, a := range abi.Aliases {
		if _, ok := resolveScalarPrim(a.RustType); ok {
			scalarAliases = append(scalarAliases, a)
		}
	}
	if len(scalarAliases)+len(abi.Bits)+len(abi.Enums) > 0 {
		lines = append(lines, "/-! ## Scalar, Bits, and Enum Type Aliases -/", "")
		for _, a := range scalarAliases {
			line, err := emitScalarAbbrev(a)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		for _, b := range abi.Bits {
			line, err := emitScalarAbbrev(b)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		for _, e := range abi.Enums {
			line, err := emitScalarAbbrev(e)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		lines = append(lines, "")
	}

	if len(abi.Consts) > 0 {
		lines = append(lines, "/-! ## Constants (`const_declarations`) -/", "")
		for _, c := range abi.Consts {
			line, err := emitTopConst(c)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		lines = append(lines, "")
	}

	for _, b := range abi.Bits {
		info, ok := resolveScalarPrim(b.RustType)
		if !ok || info.isBool {
			return nil, fmt.Errorf("bits %s has unsupported underlying type %q", b.IRName, b.RustType)
		}
		members := b.Members
		if b.IRName == "zx/Rights" && !definedConsts["ZX_RIGHT_NONE"] {
			hasRightNone := false
			for _, m := range members {
				if m.Name == "ZX_RIGHT_NONE" {
					hasRightNone = true
					break
				}
			}
			if !hasRightNone {
				members = append([]loweredConst{{
					Name:     "ZX_RIGHT_NONE",
					RustType: b.RustName,
					Value:    "0",
				}}, members...)
			}
		}
		if len(members) == 0 && b.IRName != "zx/Rights" {
			continue
		}
		lines = append(lines, fmt.Sprintf("/-! ## Bits (`%s`) -/", b.IRName), "")
		for _, m := range members {
			val, err := parseConstBigInt(m.Name, m.Value)
			if err != nil {
				return nil, err
			}
			line, err := fmtLeanBitVecExpr(m.Name, b.RustName, val, info)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		if b.IRName == "zx/Rights" {
			lines = append(lines,
				"",
				"/-- Returns `true` iff `rights` contains all bits in `required`. -/",
				fmt.Sprintf("def hasRights (rights required : %s) : Bool :=", b.RustName),
				"  (rights &&& required) == required",
			)
		}
		lines = append(lines, "")
	}

	for _, e := range abi.Enums {
		if len(e.Members) == 0 {
			continue
		}
		info, ok := resolveScalarPrim(e.RustType)
		if !ok || info.isBool {
			return nil, fmt.Errorf("enum %s has unsupported underlying type %q", e.IRName, e.RustType)
		}
		lines = append(lines, fmt.Sprintf("/-! ## Enum (`%s`) -/", e.IRName), "")
		for _, m := range e.Members {
			val, err := parseConstBigInt(m.Name, m.Value)
			if err != nil {
				return nil, err
			}
			line, err := fmtLeanBitVecExpr(m.Name, e.RustName, val, info)
			if err != nil {
				return nil, err
			}
			lines = append(lines, line)
		}
		lines = append(lines, "")
	}

	if len(abi.Structs) > 0 {
		lines = append(lines, "/-! ## ABI Struct Layouts (Sizes, Alignments, and Field Offsets/Sizes) -/", "")
		structEntries := make([]string, 0, len(abi.Structs))
		for _, s := range abi.Structs {
			prefix := structConstPrefix(s)
			lines = append(lines,
				fmt.Sprintf("def %s_SIZE : Nat := %d", prefix, s.Size),
				fmt.Sprintf("def %s_ALIGN : Nat := %d", prefix, s.Alignment),
			)
			fieldEntries := make([]string, 0, len(s.Fields))
			for _, f := range s.Fields {
				stem := structFieldConstStem(s, f)
				lines = append(lines,
					fmt.Sprintf("def %s_OFFSET : Nat := %d", stem, f.Offset),
					fmt.Sprintf("def %s_SIZE : Nat := %d", stem, f.Size),
				)
				fieldEntries = append(fieldEntries, fmt.Sprintf(
					"{ rustName := %s, rustType := %s, offset := %d, size := %d }",
					strconv.Quote(f.RustName),
					strconv.Quote(f.RustType),
					f.Offset,
					f.Size,
				))
			}
			structEntries = append(structEntries, fmt.Sprintf(
				"  { irName := %s, rustName := %s, aliasName := %s, size := %d, alignment := %d, fields := [%s] }",
				strconv.Quote(s.IRName),
				strconv.Quote(s.RustName),
				strconv.Quote(s.AliasName),
				s.Size,
				s.Alignment,
				strings.Join(fieldEntries, ", "),
			))
		}
		lines = append(lines,
			"",
			"def structAbis : List StructAbi := [",
			strings.Join(structEntries, ",\n"),
			"]",
			"",
		)
	} else {
		lines = append(lines, "def structAbis : List StructAbi := []", "")
	}

	if len(abi.Syscalls) > 0 {
		lines = append(lines, "/-! ## Allowlisted Syscall ABI Descriptors (in dispatch-slot order) -/", "")
		for _, sc := range abi.Syscalls {
			paramStrs := make([]string, 0, len(sc.Params))
			for _, p := range sc.Params {
				w, err := fmtLeanRegWidth(p.RegWidth)
				if err != nil {
					return nil, fmt.Errorf("%s.%s: %w", sc.CName, p.Name, err)
				}
				loc, err := fmtLeanParamLoc(p.ParamLoc)
				if err != nil {
					return nil, fmt.Errorf("%s.%s: %w", sc.CName, p.Name, err)
				}
				paramStrs = append(paramStrs, fmt.Sprintf(
					"{ name := %s, rustType := %s, width := %s, loc := %s }",
					strconv.Quote(p.Name),
					strconv.Quote(p.RustType),
					w,
					loc,
				))
			}
			cat, err := fmtLeanCategory(sc.Category)
			if err != nil {
				return nil, fmt.Errorf("%s: %w", sc.CName, err)
			}
			lines = append(lines,
				fmt.Sprintf("def abi_%s : SyscallAbi :=", sc.CName),
				fmt.Sprintf("  { cName := %s, shortSuffix := %s, upperName := %s, slot := %d, params := [%s], rustRet := %s, category := %s, isVdsocall := %s, isConst := %s, isTestonly := %s, noreturn := %s, blocking := %s }",
					strconv.Quote(sc.CName),
					strconv.Quote(sc.ShortSuffix),
					strconv.Quote(sc.UpperName),
					sc.Slot,
					strings.Join(paramStrs, ", "),
					strconv.Quote(sc.RustRet),
					cat,
					fmtLeanBool(sc.IsVdsoCall),
					fmtLeanBool(sc.IsConst),
					fmtLeanBool(sc.IsTestonly),
					fmtLeanBool(sc.NoReturn),
					fmtLeanBool(sc.Blocking),
				),
			)
		}
		lines = append(lines, "")
	}

	lines = append(lines, fmt.Sprintf("def syscallCount : Nat := %d", len(abi.Syscalls)), "")
	if len(abi.Syscalls) == 0 {
		lines = append(lines,
			"def syscallAbis : List SyscallAbi := []",
			"",
			"def syscallNames : List String := []",
		)
	} else {
		abiEntries := make([]string, 0, len(abi.Syscalls))
		nameEntries := make([]string, 0, len(abi.Syscalls))
		for _, sc := range abi.Syscalls {
			abiEntries = append(abiEntries, "  abi_"+sc.CName)
			nameEntries = append(nameEntries, "  "+strconv.Quote(sc.CName))
		}
		lines = append(lines,
			"def syscallAbis : List SyscallAbi := [",
			strings.Join(abiEntries, ",\n"),
			"]",
			"",
			"def syscallNames : List String := [",
			strings.Join(nameEntries, ",\n"),
			"]",
		)
	}
	lines = append(lines, "", "end", "", fmt.Sprintf("end %s", ns), "")

	out.WriteString(strings.Join(lines, "\n"))
	return []byte(out.String()), nil
}

// renderLeanSyscallNumbers emits a standalone definitions-only Lean 4 module
// (`zx_syscalls.lean`) containing every kernel trap syscall number
// (`ZX_SYS_<name>`) and `ZX_SYS_COUNT`, matching `zx-syscall-numbers.h`.
func renderLeanSyscallNumbers(abi *loweredABI, ns string) []byte {
	if ns == "" {
		ns = leanSyscallsNamespace
	}
	lines := []string{
		"/-",
		"Copyright 2026 The Fuchsia Authors. All rights reserved.",
		"Use of this source code is governed by a BSD-style license that can be",
		"found in the LICENSE file.",
		"-/",
		"",
		fmt.Sprintf("-- DO NOT EDIT. Generated from FIDL library %s by zither, a Fuchsia", abi.Library),
		"-- platform tool.",
		"-- Definitions only (zero theorems, zero tactics) -- safe for `role = \"trusted\"`.",
		"",
		"module",
		"",
		fmt.Sprintf("namespace %s", ns),
		"",
		"@[expose] public section",
		"",
		"/-! ## Kernel Syscall Trap Numbers (`zx-syscall-numbers.h`) -/",
		"",
	}

	for _, sc := range abi.SyscallNumbers {
		lines = append(lines, fmt.Sprintf("def ZX_SYS_%s : Nat := %d", sc.Name, sc.Number))
	}
	lines = append(lines,
		"",
		"/-- Total number of kernel syscall trap numbers (`0..ZX_SYS_COUNT - 1`). -/",
		fmt.Sprintf("def ZX_SYS_COUNT : Nat := %d", len(abi.SyscallNumbers)),
		"",
	)

	if len(abi.SyscallNumbers) == 0 {
		lines = append(lines, "def syscallNumbers : List (String × Nat) := []")
	} else {
		entries := make([]string, 0, len(abi.SyscallNumbers))
		for _, sc := range abi.SyscallNumbers {
			entries = append(entries, fmt.Sprintf("  (%s, ZX_SYS_%s)", strconv.Quote(sc.Name), sc.Name))
		}
		lines = append(lines,
			"/-- Ordered `(name, number)` table matching `zx-syscall-numbers.h`. -/",
			"def syscallNumbers : List (String × Nat) := [",
			strings.Join(entries, ",\n"),
			"]",
		)
	}

	lines = append(lines, "", "end", "", fmt.Sprintf("end %s", ns), "")
	return []byte(strings.Join(lines, "\n"))
}
