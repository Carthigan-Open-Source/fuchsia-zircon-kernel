// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Package zxgen_curry provides a zither backend generating `#![no_std]` Rust
// bindings for direct vDSO dispatch and definitions-only Lean 4 ABI modules
// (`zx.lean` and `zx_syscalls.lean`), for the verified components under //sdk/vx.
package zxgen_curry

import (
	"embed"
	"fmt"
	"math/big"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"text/template"

	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither/backends/rust"
)

//go:embed templates/*
var templates embed.FS

const (
	// The names of the crates against which the generated Rust is written.
	typesCrate = "vx_types"
	vdsoCrate  = "vx_vdso"

	// maxSyscalls bounds the number of dispatch table slots: a trampoline
	// loads its slot with a single `ldr x16, [x16, #imm]`, whose scaled
	// unsigned 12-bit immediate can address at most 4096 8-byte slots.
	maxSyscalls = 4096
)

// Output file names, relative to the output directory.
const (
	typesFile        = "vx_types_gen.rs"
	sysFile          = "vx_sys_gen.rs"
	vdsoFile         = "vx_vdso_gen.rs"
	leanFile         = "zx.lean"
	leanSyscallsFile = "zx_syscalls.lean"
)

// Options configures optional zxgen_curry code-generation settings.
type Options struct {
	// Syscalls is the ordered list of the C names of the syscalls to generate
	// bindings for. If nil, all non-internal syscalls are generated in
	// lexicographic order.
	Syscalls []string

	// LeanNamespace overrides the Lean 4 namespace emitted in zx.lean
	// (default: "Sdk.Vx.Tcb.Zircon.Types").
	LeanNamespace string

	// LeanSyscallsNamespace overrides the Lean 4 namespace emitted in
	// zx_syscalls.lean (default: "Sdk.Vx.Tcb.Zircon.SyscallNumbers").
	LeanSyscallsNamespace string

	// AllowInternalSyscalls permits `@internal` syscalls (not exported by the
	// vDSO) to be selected, for generating Lean TCB ABI descriptors of kernel
	// trap entry points.
	AllowInternalSyscalls bool
}

// Generator provides direct vDSO dispatch bindings for verified components.
type Generator struct {
	fidlgen.Generator

	opts Options
}

// NewGenerator returns a new zxgen_curry generator. The formatter is applied
// to the generated Rust sources. See Options.Syscalls for the meaning of
// `syscalls`.
func NewGenerator(formatter fidlgen.Formatter, syscalls []string) *Generator {
	return NewGeneratorWithOptions(formatter, Options{Syscalls: syscalls})
}

// NewGeneratorWithOptions returns a new zxgen_curry generator with explicit
// options. Unset string fields fall back to their canonical defaults.
func NewGeneratorWithOptions(formatter fidlgen.Formatter, opts Options) *Generator {
	if opts.LeanNamespace == "" {
		opts.LeanNamespace = leanNamespace
	}
	if opts.LeanSyscallsNamespace == "" {
		opts.LeanSyscallsNamespace = leanSyscallsNamespace
	}
	gen := fidlgen.NewGenerator("ZxgenCurryTemplates", templates, formatter, template.FuncMap{
		"PcRelAddr": func(fn, typ, sym string) pcRelAddr { return pcRelAddr{Fn: fn, Type: typ, Sym: sym} },
	})
	return &Generator{Generator: *gen, opts: opts}
}

// pcRelAddr parametrizes the generation of a function computing the
// PC-relative address of a symbol.
type pcRelAddr struct {
	// Fn is the name of the function.
	Fn string
	// Type is the pointer type returned by the function.
	Type string
	// Sym is the name of the symbol.
	Sym string
}

func (gen Generator) DeclOrder() zither.DeclOrder { return zither.SourceDeclOrder }

func (gen Generator) DeclCallback(zither.Decl) {}

func (gen *Generator) Generate(summary zither.LibrarySummary, outputDir string) ([]string, error) {
	abi, err := lowerWithOptions(summary, gen.opts.Syscalls, gen.opts.AllowInternalSyscalls)
	if err != nil {
		return nil, err
	}

	var outputs []string
	for _, f := range []struct {
		name, tmpl string
	}{
		{typesFile, "GenerateVxTypes"},
		{sysFile, "GenerateVxSys"},
		{vdsoFile, "GenerateVxVdso"},
	} {
		output := filepath.Join(outputDir, f.name)
		if err := gen.GenerateFile(output, f.tmpl, abi); err != nil {
			return nil, err
		}
		outputs = append(outputs, output)
	}

	leanOutput := filepath.Join(outputDir, leanFile)
	leanBytes, err := renderLeanSchema(abi, gen.opts.LeanNamespace)
	if err != nil {
		return nil, err
	}
	if err := fidlgen.WriteFileIfChanged(leanOutput, leanBytes); err != nil {
		return nil, err
	}
	outputs = append(outputs, leanOutput)

	leanSyscallsOutput := filepath.Join(outputDir, leanSyscallsFile)
	leanSyscallsBytes := renderLeanSyscallNumbers(abi, gen.opts.LeanSyscallsNamespace)
	if err := fidlgen.WriteFileIfChanged(leanSyscallsOutput, leanSyscallsBytes); err != nil {
		return nil, err
	}
	return append(outputs, leanSyscallsOutput), nil
}

//
// The lowered ABI consumed by the Rust templates and Lean 4 emitter.
//

type loweredABI struct {
	Library string
	Consts  []loweredConst
	Bits    []loweredScalar
	Enums   []loweredScalar
	Aliases []loweredScalar
	Structs []loweredStruct
	// Syscalls is given in dispatch-slot order.
	Syscalls []loweredSyscall
	// SyscallNumbers lists every non-`@vdsocall` kernel syscall in
	// `zx-syscall-numbers.h` order.
	SyscallNumbers []loweredSyscallNumber

	// See Imports().
	imports []string
}

// loweredSyscallNumber pairs a kernel syscall's snake_case name (matching
// `ZX_SYS_<name>` in `zx-syscall-numbers.h`) with its zero-based trap number.
type loweredSyscallNumber struct {
	Name   string
	Number int
}

type loweredConst struct {
	Comments []string
	Name     string
	RustType string
	// AliasType is the lowered type name of the FIDL alias through which this
	// constant was declared (e.g., "ZxSignals"), if any.
	AliasType string
	// Value is a decimal integer string, boolean, or string literal value.
	Value any
	// RustValue is the Rust expression of the value.
	RustValue string
}

// loweredScalar represents a declaration of an integral type: a bits, an
// enum, or a type alias (including that of a handle).
type loweredScalar struct {
	Comments  []string
	IRName    string
	RustName  string
	AliasName string
	// RustType is the Rust type under alias.
	RustType string
	// Members gives the members of a bits or enum, as constants of type
	// RustName.
	Members []loweredConst
}

type loweredStruct struct {
	Comments  []string
	IRName    string
	RustName  string
	AliasName string
	Size      int
	Alignment int
	Fields    []loweredField
}

type loweredField struct {
	Comments []string
	RustName string
	RustType string
	Offset   int
	Size     int
}

type loweredSyscall struct {
	// CName is the vDSO symbol name (e.g., "zx_channel_read").
	CName string
	// ShortSuffix is CName without its "zx_" prefix (e.g., "channel_read").
	ShortSuffix string
	// UpperName is the upper-cased CName (e.g., "ZX_CHANNEL_READ").
	UpperName  string
	Slot       int
	Category   string
	IsVdsoCall bool
	IsConst    bool
	IsTestonly bool
	NoReturn   bool
	Blocking   bool
	RustRet    string
	Params     []loweredParam
}

// RetSuffix gives the Rust return type suffix of the syscall's signature.
func (s loweredSyscall) RetSuffix() string {
	if s.RustRet == "()" {
		return ""
	}
	return " -> " + s.RustRet
}

type loweredParam struct {
	Name     string
	RustType string
	// RegWidth is the AAPCS64 register view of the parameter: "w32" or "x64".
	RegWidth string
	ParamLoc paramLoc
}

// paramLoc gives the AAPCS64 location of a parameter: either the index of
// its general-purpose argument register, or its byte offset within the
// caller's outgoing stack arguments.
type paramLoc struct {
	Kind          string
	IndexOrOffset int
}

// numArgRegs is the number of AAPCS64 general-purpose argument registers.
const numArgRegs = 8

func paramLocOf(index int) paramLoc {
	if index < numArgRegs {
		return paramLoc{Kind: "reg", IndexOrOffset: index}
	}
	// Each stack argument occupies an 8-byte slot.
	return paramLoc{Kind: "stack", IndexOrOffset: 8 * (index - numArgRegs)}
}

// Template accessors.

// Imports gives the sorted names of the declared types referenced by the
// syscall signatures, which are expected to be provided by the types crate.
func (abi loweredABI) Imports() []string { return abi.imports }

func (abi loweredABI) TypesCrate() string { return typesCrate }

func (abi loweredABI) VdsoCrate() string { return vdsoCrate }

// VdsoNames gives the concatenation of all syscall names in slot order.
func (abi loweredABI) VdsoNames() string {
	var names strings.Builder
	for _, s := range abi.Syscalls {
		names.WriteString(s.CName)
	}
	return names.String()
}

// VdsoLens gives the length of each syscall name in slot order.
func (abi loweredABI) VdsoLens() []int {
	var lens []int
	for _, s := range abi.Syscalls {
		lens = append(lens, len(s.CName))
	}
	return lens
}

//
// Lowering.
//

type lowerer struct {
	// The prefixes of the generated type, C type alias, and constant names
	// (e.g., "Zx", "zx_", and "ZX_" for library zx).
	typePrefix  string
	cTypePrefix string
	constPrefix string

	// layouts memoizes the results of structLayout(), keyed by struct name.
	layouts map[string]layout
}

// layout gives the alignment of a struct, if it is representable as a
// `#[repr(C)]` Rust struct.
type layout struct {
	alignment int
	ok        bool
}

func lower(summary zither.LibrarySummary, allowlist []string) (*loweredABI, error) {
	return lowerWithOptions(summary, allowlist, false)
}

func lowerWithOptions(summary zither.LibrarySummary, allowlist []string, allowInternal bool) (*loweredABI, error) {
	lib := strings.Join(summary.Library.Parts(), "_")
	l := lowerer{
		typePrefix:  fidlgen.ToUpperCamelCase(lib),
		cTypePrefix: lib + "_",
		constPrefix: strings.ToUpper(lib) + "_",
		layouts:     make(map[string]layout),
	}
	abi := &loweredABI{
		Library:        summary.Library.String(),
		Consts:         []loweredConst{},
		Bits:           []loweredScalar{},
		Enums:          []loweredScalar{},
		Aliases:        []loweredScalar{},
		Structs:        []loweredStruct{},
		Syscalls:       []loweredSyscall{},
		SyscallNumbers: []loweredSyscallNumber{},
	}

	// Summarize() does not order files; sort them for determinism.
	files := append([]zither.FileSummary(nil), summary.Files...)
	sort.Slice(files, func(i, j int) bool { return files[i].Source < files[j].Source })

	var syscalls []zither.Syscall
	for _, file := range files {
		for _, decl := range file.Decls {
			switch d := decl.AsDecl().(type) {
			case *zither.Const:
				c, err := l.lowerConst(*d)
				if err != nil {
					return nil, err
				}
				abi.Consts = append(abi.Consts, c)
			case *zither.Bits:
				abi.Bits = append(abi.Bits, l.lowerBits(*d))
			case *zither.Enum:
				e, err := l.lowerEnum(*d)
				if err != nil {
					return nil, err
				}
				abi.Enums = append(abi.Enums, e)
			case *zither.Handle:
				// Handles are uint32 values, per `resource_definition`.
				abi.Aliases = append(abi.Aliases, l.scalar(d, "u32"))
			case *zither.Alias:
				if l.representable(d.Value) {
					abi.Aliases = append(abi.Aliases, l.scalar(d, l.rustType(d.Value)))
				}
			case *zither.Struct:
				if s, ok := l.lowerStruct(d); ok {
					abi.Structs = append(abi.Structs, s)
				}
			case *zither.SyscallFamily:
				syscalls = append(syscalls, d.Syscalls...)
			}
		}
	}

	abi.SyscallNumbers = lowerSyscallNumbers(syscalls)

	selected, err := selectSyscalls(syscalls, allowlist, allowInternal)
	if err != nil {
		return nil, err
	}
	imports := make(map[string]struct{})
	for slot, syscall := range selected {
		abi.Syscalls = append(abi.Syscalls, l.lowerSyscall(syscall, slot, imports))
	}
	for name := range imports {
		abi.imports = append(abi.imports, name)
	}
	sort.Strings(abi.imports)
	return abi, nil
}

// lowerSyscallNumbers assigns sequential kernel syscall trap numbers
// (`ZX_SYS_<name>`) to every non-`@vdsocall` syscall, sorted by `Syscall.Name`
// identically to the `kernel` backend's `zx-syscall-numbers.h`.
func lowerSyscallNumbers(syscalls []zither.Syscall) []loweredSyscallNumber {
	sorted := append([]zither.Syscall(nil), syscalls...)
	sort.Slice(sorted, func(i, j int) bool {
		return strings.Compare(sorted[i].Name, sorted[j].Name) < 0
	})
	nums := make([]loweredSyscallNumber, 0, len(sorted))
	for _, sc := range sorted {
		if sc.VdsoCall {
			continue
		}
		nums = append(nums, loweredSyscallNumber{
			Name:   zither.LowerCaseWithUnderscores(sc),
			Number: len(nums),
		})
	}
	return nums
}

// selectSyscalls returns the syscalls named in the allowlist, in that order,
// or all non-internal syscalls in lexicographic order if the allowlist is
// nil.
func selectSyscalls(syscalls []zither.Syscall, allowlist []string, allowInternal bool) ([]zither.Syscall, error) {
	byName := make(map[string]zither.Syscall)
	for _, syscall := range syscalls {
		byName[cName(syscall)] = syscall
	}

	var selected []zither.Syscall
	if allowlist == nil {
		for _, syscall := range syscalls {
			if allowInternal || !syscall.IsInternal() {
				selected = append(selected, syscall)
			}
		}
		sort.Slice(selected, func(i, j int) bool { return cName(selected[i]) < cName(selected[j]) })
	} else {
		seen := make(map[string]struct{})
		for _, name := range allowlist {
			if _, ok := seen[name]; ok {
				return nil, fmt.Errorf("syscall %q is listed more than once", name)
			}
			seen[name] = struct{}{}
			syscall, ok := byName[name]
			if !ok {
				return nil, fmt.Errorf("unknown syscall %q", name)
			}
			// Internal syscalls are not exported by the vDSO.
			if syscall.IsInternal() && !allowInternal {
				return nil, fmt.Errorf("syscall %q is internal", name)
			}
			selected = append(selected, syscall)
		}
	}
	if len(selected) > maxSyscalls {
		return nil, fmt.Errorf("%d syscalls exceed the maximum of %d", len(selected), maxSyscalls)
	}
	return selected, nil
}

func cName(syscall zither.Syscall) string {
	return "zx_" + zither.LowerCaseWithUnderscores(syscall)
}

func (l lowerer) typeName(name fidlgen.Name) string {
	return l.typePrefix + fidlgen.ToUpperCamelCase(name.DeclarationName())
}

func (l lowerer) cTypeName(name fidlgen.Name) string {
	return l.cTypePrefix + fidlgen.ToSnakeCase(name.DeclarationName()) + "_t"
}

// constName prefixes an upper-snake-case name with the library's constant
// prefix, unless it is already so prefixed (e.g., `ZX_PRIORITY_DEFAULT`).
func (l lowerer) constName(name string) string {
	if strings.HasPrefix(name, l.constPrefix) {
		return name
	}
	return l.constPrefix + name
}

// memberConstName gives the name of the constant of a bits or enum member
// (e.g., `ZX_OBJ_TYPE_PROCESS`, or `ZX_RIGHT_DUPLICATE` for `zx/Rights` to
// match `<zircon/rights.h>` and `zx-types`).
func (l lowerer) memberConstName(decl zither.Decl, member zither.Member) string {
	name := zither.UpperCaseWithUnderscores(member)
	if strings.HasPrefix(name, l.constPrefix) {
		return name
	}
	prefix := zither.UpperCaseWithUnderscores(decl)
	if decl.GetName().String() == "zx/Rights" {
		prefix = "RIGHT"
	}
	return l.constName(prefix + "_" + name)
}

func (l lowerer) scalar(decl zither.Decl, rustType string) loweredScalar {
	return loweredScalar{
		Comments:  decl.GetComments(),
		IRName:    decl.GetName().String(),
		RustName:  l.typeName(decl.GetName()),
		AliasName: l.cTypeName(decl.GetName()),
		RustType:  rustType,
	}
}

func (l lowerer) lowerConst(c zither.Const) (loweredConst, error) {
	lowered := loweredConst{
		Comments: c.Comments,
		Name:     l.constName(zither.UpperCaseWithUnderscores(&c)),
	}
	// Built-in FIDL root aliases (such as `byte` or `usize64`) carry
	// unqualified names and fall back to their underlying primitive `c.Type`.
	if c.Alias != "" {
		if name, err := fidlgen.ReadName(c.Alias); err == nil {
			lowered.AliasType = l.typeName(name)
		}
	}
	switch c.Kind {
	case zither.TypeKindBool:
		lowered.RustType = "bool"
		lowered.RustValue = c.Value
		lowered.Value = c.Value == "true"
	case zither.TypeKindString:
		lowered.RustType = "&str"
		lowered.RustValue = strconv.Quote(c.Value)
		lowered.Value = c.Value
	case zither.TypeKindInteger, zither.TypeKindSize, zither.TypeKindBits, zither.TypeKindEnum:
		value, err := integerValue(c.Value)
		if err != nil {
			return loweredConst{}, fmt.Errorf("%s: %w", c.Name, err)
		}
		lowered.Value = value.String()
		switch c.Kind {
		case zither.TypeKindBits:
			lowered.RustType = l.typeName(fidlgen.MustReadName(c.Type))
			lowered.RustValue = fmt.Sprintf("%#x", value)
		case zither.TypeKindEnum:
			lowered.RustType = l.typeName(fidlgen.MustReadName(c.Type))
			lowered.RustValue = value.String()
		default:
			lowered.RustType = rust.ScalarTypeName(fidlgen.PrimitiveSubtype(c.Type))
			// Preserve the original form (e.g., hexadecimal) of literals.
			lowered.RustValue = c.Value
		}
	default:
		return loweredConst{}, fmt.Errorf("%s has unsupported constant kind %s", c.Name, c.Kind)
	}
	return lowered, nil
}

func (l lowerer) lowerBits(b zither.Bits) loweredScalar {
	lowered := l.scalar(&b, rust.ScalarTypeName(b.Subtype))
	for _, m := range b.Members {
		lowered.Members = append(lowered.Members, loweredConst{
			Comments:  m.Comments,
			Name:      l.memberConstName(&b, m),
			RustType:  lowered.RustName,
			Value:     new(big.Int).Lsh(big.NewInt(1), uint(m.Index)).String(),
			RustValue: fmt.Sprintf("1 << %d", m.Index),
		})
	}
	return lowered
}

func (l lowerer) lowerEnum(e zither.Enum) (loweredScalar, error) {
	lowered := l.scalar(&e, rust.ScalarTypeName(e.Subtype))
	for _, m := range e.Members {
		value, err := integerValue(m.Value)
		if err != nil {
			return loweredScalar{}, fmt.Errorf("%s.%s: %w", e.Name, m.Name, err)
		}
		lowered.Members = append(lowered.Members, loweredConst{
			Comments:  m.Comments,
			Name:      l.memberConstName(&e, m),
			RustType:  lowered.RustName,
			Value:     value.String(),
			RustValue: m.Value,
		})
	}
	return lowered, nil
}

// integerValue parses a FIDL integer literal (e.g., "-1", "0x10", "0b101").
func integerValue(literal string) (*big.Int, error) {
	value, ok := new(big.Int).SetString(literal, 0)
	if !ok {
		return nil, fmt.Errorf("malformed integer value %q", literal)
	}
	return value, nil
}

// fieldNameOverrides maps "${struct}.${member}" to the Rust name of the
// field, preserving the name established for it by existing //sdk/vx code.
var fieldNameOverrides = map[string]string{
	"zx/HandleInfo.type": "ty",
}

func (l lowerer) lowerStruct(s *zither.Struct) (loweredStruct, bool) {
	layout := l.structLayout(s)
	if !layout.ok {
		return loweredStruct{}, false
	}
	lowered := loweredStruct{
		Comments:  s.Comments,
		IRName:    s.Name.String(),
		RustName:  l.typeName(s.Name),
		AliasName: l.cTypeName(s.Name),
		Size:      s.Size,
		Alignment: layout.alignment,
	}
	for _, m := range s.Members {
		name, ok := fieldNameOverrides[s.Name.String()+"."+m.Name]
		if !ok {
			name = escapeKeyword(m.Name)
		}
		lowered.Fields = append(lowered.Fields, loweredField{
			Comments: m.Comments,
			RustName: name,
			RustType: l.rustType(m.Type),
			Offset:   m.Offset,
			Size:     m.Type.Size,
		})
	}
	return lowered, true
}

// structLayout determines whether a struct is representable as a
// `#[repr(C)]` Rust struct with the same layout and, if so, its alignment.
//
// This is not the case for every struct summarized by zither: library zx
// does not yet fully model all of the C ABI. In particular,
//   - empty structs (e.g., `ChannelCallArgs`) stand in for C types that
//     cannot yet be expressed in FIDL; and
//   - a struct with a member of a type that zither does not summarize (e.g.,
//     the `PacketUser` union of `PortPacket`, in lieu of an anonymous C
//     union) has that member dropped from its summary.
//
// The latter is detected as a discrepancy between the summarized member
// offsets and struct size and those of the equivalent C layout. Such structs
// are omitted, so that they may be defined by hand alongside the generated
// bindings.
func (l lowerer) structLayout(s *zither.Struct) layout {
	name := s.Name.String()
	if layout, ok := l.layouts[name]; ok {
		return layout
	}

	result := layout{}
	if len(s.Members) > 0 {
		alignment, offset := 1, 0
		ok := true
		for _, m := range s.Members {
			a, representable := l.alignment(m.Type)
			if !representable {
				ok = false
				break
			}
			offset = alignUp(offset, a)
			if offset != m.Offset {
				ok = false
				break
			}
			offset += m.Type.Size
			alignment = max(alignment, a)
		}
		if ok && alignUp(offset, alignment) == s.Size {
			result = layout{alignment: alignment, ok: true}
		}
	}
	l.layouts[name] = result
	return result
}

// alignment gives the C alignment of a type, if it is representable in the
// generated bindings.
func (l lowerer) alignment(desc zither.TypeDescriptor) (int, bool) {
	switch desc.Kind {
	case zither.TypeKindBool, zither.TypeKindInteger, zither.TypeKindSize,
		zither.TypeKindEnum, zither.TypeKindBits, zither.TypeKindHandle:
		return desc.Size, desc.Size > 0
	case zither.TypeKindAlias:
		return l.alignment(desc.Decl.(*zither.Alias).Value)
	case zither.TypeKindStruct:
		layout := l.structLayout(desc.Decl.(*zither.Struct))
		return layout.alignment, layout.ok
	case zither.TypeKindArray:
		return l.alignment(*desc.ElementType)
	case zither.TypeKindStringArray:
		return 1, true
	case zither.TypeKindPointer, zither.TypeKindVoidPointer:
		return 8, true
	default:
		return 0, false
	}
}

func (l lowerer) representable(desc zither.TypeDescriptor) bool {
	_, ok := l.alignment(desc)
	return ok
}

func alignUp(n, alignment int) int {
	return (n + alignment - 1) / alignment * alignment
}

func (l lowerer) rustType(desc zither.TypeDescriptor) string {
	switch desc.Kind {
	case zither.TypeKindBool, zither.TypeKindInteger, zither.TypeKindSize:
		return rust.ScalarTypeName(fidlgen.PrimitiveSubtype(desc.Type))
	case zither.TypeKindEnum, zither.TypeKindBits, zither.TypeKindStruct,
		zither.TypeKindAlias, zither.TypeKindHandle:
		return l.typeName(fidlgen.MustReadName(desc.Type))
	case zither.TypeKindArray:
		return fmt.Sprintf("[%s; %d]", l.rustType(*desc.ElementType), *desc.ElementCount)
	case zither.TypeKindStringArray:
		return fmt.Sprintf("[u8; %d]", *desc.ElementCount)
	case zither.TypeKindPointer, zither.TypeKindVoidPointer:
		mutability := "const"
		if desc.ElementType.Mutable {
			mutability = "mut"
		}
		return fmt.Sprintf("*%s %s", mutability, l.rustType(*desc.ElementType))
	default:
		panic(fmt.Sprintf("unsupported type kind: %v", desc.Kind))
	}
}

// collectTypeNames records the names of the declared types referenced by a
// type.
func (l lowerer) collectTypeNames(desc zither.TypeDescriptor, names map[string]struct{}) {
	switch desc.Kind {
	case zither.TypeKindEnum, zither.TypeKindBits, zither.TypeKindStruct,
		zither.TypeKindAlias, zither.TypeKindHandle:
		names[l.typeName(fidlgen.MustReadName(desc.Type))] = struct{}{}
	case zither.TypeKindArray, zither.TypeKindPointer, zither.TypeKindVoidPointer:
		l.collectTypeNames(*desc.ElementType, names)
	}
}

func (l lowerer) lowerSyscall(syscall zither.Syscall, slot int, imports map[string]struct{}) loweredSyscall {
	name := cName(syscall)
	category := string(syscall.Category)
	if syscall.Category == zither.SyscallCategoryBasic {
		category = "basic"
	}
	lowered := loweredSyscall{
		CName:       name,
		ShortSuffix: strings.TrimPrefix(name, "zx_"),
		UpperName:   strings.ToUpper(name),
		Slot:        slot,
		Category:    category,
		IsVdsoCall:  syscall.VdsoCall,
		IsConst:     syscall.Const,
		IsTestonly:  syscall.Testonly,
		NoReturn:    syscall.NoReturn,
		Blocking:    syscall.Blocking,
		RustRet:     "()",
		Params:      []loweredParam{},
	}
	switch {
	case syscall.NoReturn:
		lowered.RustRet = "!"
	case syscall.ReturnType != nil:
		lowered.RustRet = l.rustType(*syscall.ReturnType)
		l.collectTypeNames(*syscall.ReturnType, imports)
	}

	for i, param := range syscall.Parameters {
		// As in the C ABI, structs and non-inputs are passed by pointer.
		typ := param.Type
		if !typ.Kind.IsPointerLike() && (!param.IsStrictInput() || typ.Kind == zither.TypeKindStruct) {
			elementType := param.Type
			elementType.Mutable = !param.IsStrictInput()
			typ = zither.TypeDescriptor{
				Kind:        zither.TypeKindPointer,
				ElementType: &elementType,
				Size:        8,
			}
		}
		regWidth := "w32"
		if typ.Kind.IsPointerLike() || typ.Size > 4 {
			regWidth = "x64"
		}
		lowered.Params = append(lowered.Params, loweredParam{
			Name:     escapeKeyword(zither.LowerCaseWithUnderscores(param)),
			RustType: l.rustType(typ),
			RegWidth: regWidth,
			ParamLoc: paramLocOf(i),
		})
		l.collectTypeNames(typ, imports)
	}
	return lowered
}

// rustKeywords gives the strict and reserved keywords of Rust 2024.
var rustKeywords = map[string]struct{}{
	"Self": {}, "abstract": {}, "as": {}, "async": {}, "await": {}, "become": {},
	"box": {}, "break": {}, "const": {}, "continue": {}, "crate": {}, "do": {},
	"dyn": {}, "else": {}, "enum": {}, "extern": {}, "false": {}, "final": {},
	"fn": {}, "for": {}, "gen": {}, "if": {}, "impl": {}, "in": {}, "let": {},
	"loop": {}, "macro": {}, "match": {}, "mod": {}, "move": {}, "mut": {},
	"override": {}, "priv": {}, "pub": {}, "ref": {}, "return": {}, "self": {},
	"static": {}, "struct": {}, "super": {}, "trait": {}, "true": {}, "try": {},
	"type": {}, "typeof": {}, "unsafe": {}, "unsized": {}, "use": {},
	"virtual": {}, "where": {}, "while": {}, "yield": {},
}

// escapeKeyword escapes a Rust keyword used as an identifier by appending an
// underscore (e.g., `type` -> `type_`).
func escapeKeyword(name string) string {
	if _, ok := rustKeywords[name]; ok {
		return name + "_"
	}
	return name
}
