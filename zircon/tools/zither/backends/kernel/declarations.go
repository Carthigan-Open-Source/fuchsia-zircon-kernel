// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package kernel

import (
	"fmt"
	"math/big"
	"sort"
	"strconv"
	"strings"

	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
)

// declarationsData holds the macro-assertion entries emitted into
// <lib/syscalls/declarations.inc> to verify that FIDL declarations in library
// zx stay in sync with <zircon/*.h>.
type declarationsData struct {
	Lines []string
}

var int64Min = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 63))

type declSummarizer struct {
	cTypePrefix string
	constPrefix string
	layouts     map[string]declLayout
}

type declLayout struct {
	alignment int
	ok        bool
}

func summarizeDeclarations(summary zither.LibrarySummary) (*declarationsData, error) {
	lib := strings.Join(summary.Library.Parts(), "_")
	s := declSummarizer{
		cTypePrefix: lib + "_",
		constPrefix: strings.ToUpper(lib) + "_",
		layouts:     make(map[string]declLayout),
	}

	files := append([]zither.FileSummary(nil), summary.Files...)
	sort.Slice(files, func(i, j int) bool { return files[i].Source < files[j].Source })

	var lines []string
	for _, file := range files {
		for _, decl := range file.Decls {
			switch d := decl.AsDecl().(type) {
			case *zither.Const:
				line, err := s.constLine(*d)
				if err != nil {
					return nil, err
				}
				lines = append(lines, line)
			case *zither.Bits:
				lines = append(lines, s.intTypeLine(s.cTypeName(d.Name), d.Subtype))
				for _, m := range d.Members {
					val := new(big.Int).Lsh(big.NewInt(1), uint(m.Index))
					lines = append(lines, fmt.Sprintf("ZX_CHECK_UNSIGNED_CONST(/*name=*/%s, /*value=*/%sULL)", s.memberConstName(d, m), val.String()))
				}
			case *zither.Enum:
				lines = append(lines, s.intTypeLine(s.cTypeName(d.Name), d.Subtype))
				signed := s.isSignedSubtype(d.Subtype)
				for _, m := range d.Members {
					val, err := parseInteger(m.Value)
					if err != nil {
						return nil, fmt.Errorf("%s.%s: %w", d.Name, m.Name, err)
					}
					name := s.memberConstName(d, m)
					if signed {
						lines = append(lines, fmt.Sprintf("ZX_CHECK_SIGNED_CONST(/*name=*/%s, /*value=*/%s)", name, fmtSignedCInt(val)))
					} else {
						lines = append(lines, fmt.Sprintf("ZX_CHECK_UNSIGNED_CONST(/*name=*/%s, /*value=*/%sULL)", name, val.String()))
					}
				}
			case *zither.Handle:
				lines = append(lines, fmt.Sprintf("ZX_CHECK_INT_TYPE(/*type=*/%s, /*size=*/4, /*is_signed=*/false)", s.cTypeName(d.Name)))
			case *zither.Alias:
				typeName := s.cTypeName(d.Name)
				if _, ok := s.alignment(d.Value); !ok {
					lines = append(lines, fmt.Sprintf("// Skipped %s (%s): underlying type is not C-layout-representable.", typeName, d.Name))
					continue
				}
				if signed, isInt := s.integralSignedness(d.Value); isInt {
					lines = append(lines, fmt.Sprintf("ZX_CHECK_INT_TYPE(/*type=*/%s, /*size=*/%d, /*is_signed=*/%t)", typeName, d.Value.Size, signed))
				} else {
					lines = append(lines, fmt.Sprintf("ZX_CHECK_TYPE(/*type=*/%s, /*size=*/%d)", typeName, d.Value.Size))
				}
			case *zither.Struct:
				typeName := s.cTypeName(d.Name)
				if len(d.Members) == 0 {
					lines = append(lines, fmt.Sprintf("// Skipped %s (%s): empty placeholder struct.", typeName, d.Name))
					continue
				}
				layout := s.structLayout(d)
				if !layout.ok {
					lines = append(lines, fmt.Sprintf("// Skipped %s (%s): layout does not match a plain C struct.", typeName, d.Name))
					continue
				}
				lines = append(lines, fmt.Sprintf("ZX_CHECK_STRUCT(/*type=*/%s, /*size=*/%d, /*align=*/%d)", typeName, d.Size, layout.alignment))
				for _, m := range d.Members {
					lines = append(lines, fmt.Sprintf("ZX_CHECK_STRUCT_FIELD(/*type=*/%s, /*field=*/%s, /*offset=*/%d, /*size=*/%d)", typeName, m.Name, m.Offset, m.Type.Size))
				}
			}
		}
	}
	return &declarationsData{Lines: lines}, nil
}

func (s declSummarizer) intTypeLine(typeName string, sub fidlgen.PrimitiveSubtype) string {
	size := s.primitiveSize(sub)
	if sub == fidlgen.ZxExperimentalUchar {
		// C `char` signedness is architecture-dependent.
		return fmt.Sprintf("ZX_CHECK_TYPE(/*type=*/%s, /*size=*/%d)", typeName, size)
	}
	return fmt.Sprintf("ZX_CHECK_INT_TYPE(/*type=*/%s, /*size=*/%d, /*is_signed=*/%t)", typeName, size, s.isSignedSubtype(sub))
}

func (s declSummarizer) integralSignedness(desc zither.TypeDescriptor) (signed bool, isInt bool) {
	switch desc.Kind {
	case zither.TypeKindBool, zither.TypeKindSize:
		return false, true
	case zither.TypeKindInteger:
		sub := fidlgen.PrimitiveSubtype(desc.Type)
		if sub == fidlgen.ZxExperimentalUchar {
			return false, false
		}
		return s.isSignedSubtype(sub), true
	case zither.TypeKindBits, zither.TypeKindHandle:
		return false, true
	case zither.TypeKindEnum:
		return s.isSignedSubtype(desc.Decl.(*zither.Enum).Subtype), true
	case zither.TypeKindAlias:
		return s.integralSignedness(desc.Decl.(*zither.Alias).Value)
	default:
		return false, false
	}
}

func (s declSummarizer) cTypeName(name fidlgen.Name) string {
	return s.cTypePrefix + fidlgen.ToSnakeCase(name.DeclarationName()) + "_t"
}

func (s declSummarizer) constName(name string) string {
	if strings.HasPrefix(name, s.constPrefix) {
		return name
	}
	return s.constPrefix + name
}

func (s declSummarizer) memberConstName(decl zither.Decl, member zither.Member) string {
	name := zither.UpperCaseWithUnderscores(member)
	if strings.HasPrefix(name, s.constPrefix) {
		return name
	}
	prefix := zither.UpperCaseWithUnderscores(decl)
	if decl.GetName().String() == "zx/Rights" {
		prefix = "RIGHT"
	}
	return s.constName(prefix + "_" + name)
}

func (s declSummarizer) isSignedSubtype(sub fidlgen.PrimitiveSubtype) bool {
	switch sub {
	case fidlgen.Int8, fidlgen.Int16, fidlgen.Int32, fidlgen.Int64:
		return true
	default:
		return false
	}
}

func (s declSummarizer) primitiveSize(sub fidlgen.PrimitiveSubtype) int {
	switch sub {
	case fidlgen.Bool, fidlgen.Int8, fidlgen.Uint8, fidlgen.ZxExperimentalUchar:
		return 1
	case fidlgen.Int16, fidlgen.Uint16:
		return 2
	case fidlgen.Int32, fidlgen.Uint32:
		return 4
	case fidlgen.Int64, fidlgen.Uint64, fidlgen.ZxExperimentalUsize64, fidlgen.ZxExperimentalUintptr64:
		return 8
	default:
		panic(fmt.Sprintf("unsupported primitive subtype: %s", sub))
	}
}

func (s declSummarizer) constLine(c zither.Const) (string, error) {
	name := s.constName(zither.UpperCaseWithUnderscores(&c))
	switch c.Kind {
	case zither.TypeKindBool:
		val := "false"
		if c.Value == "true" {
			val = "true"
		}
		return fmt.Sprintf("ZX_CHECK_BOOL_CONST(/*name=*/%s, /*value=*/%s)", name, val), nil
	case zither.TypeKindString:
		return fmt.Sprintf("ZX_CHECK_STRING_CONST(/*name=*/%s, /*value=*/%s)", name, strconv.Quote(c.Value)), nil
	case zither.TypeKindInteger, zither.TypeKindSize, zither.TypeKindBits, zither.TypeKindEnum:
		val, err := parseInteger(c.Value)
		if err != nil {
			return "", fmt.Errorf("%s: %w", c.Name, err)
		}
		signed := val.Sign() < 0
		switch c.Kind {
		case zither.TypeKindInteger:
			signed = signed || s.isSignedSubtype(fidlgen.PrimitiveSubtype(c.Type))
		case zither.TypeKindEnum:
			if c.Element != nil {
				if e, ok := c.Element.Decl.(*zither.Enum); ok {
					signed = signed || s.isSignedSubtype(e.Subtype)
				}
			}
		}
		if signed {
			return fmt.Sprintf("ZX_CHECK_SIGNED_CONST(/*name=*/%s, /*value=*/%s)", name, fmtSignedCInt(val)), nil
		}
		return fmt.Sprintf("ZX_CHECK_UNSIGNED_CONST(/*name=*/%s, /*value=*/%sULL)", name, val.String()), nil
	default:
		return "", fmt.Errorf("%s has unsupported constant kind %s", c.Name, c.Kind)
	}
}

func parseInteger(literal string) (*big.Int, error) {
	val, ok := new(big.Int).SetString(literal, 0)
	if !ok {
		return nil, fmt.Errorf("malformed integer value %q", literal)
	}
	return val, nil
}

func fmtSignedCInt(val *big.Int) string {
	if val.Cmp(int64Min) == 0 {
		return "(-9223372036854775807LL - 1LL)"
	}
	return val.String() + "LL"
}

func (s declSummarizer) structLayout(st *zither.Struct) declLayout {
	name := st.Name.String()
	if layout, ok := s.layouts[name]; ok {
		return layout
	}
	var result declLayout
	if len(st.Members) > 0 {
		alignment, offset := 1, 0
		ok := true
		for _, m := range st.Members {
			a, representable := s.alignment(m.Type)
			if !representable {
				ok = false
				break
			}
			offset = alignUpDecl(offset, a)
			if offset != m.Offset {
				ok = false
				break
			}
			offset += m.Type.Size
			alignment = max(alignment, a)
		}
		if ok && alignUpDecl(offset, alignment) == st.Size {
			result = declLayout{alignment: alignment, ok: true}
		}
	}
	s.layouts[name] = result
	return result
}

func (s declSummarizer) alignment(desc zither.TypeDescriptor) (int, bool) {
	switch desc.Kind {
	case zither.TypeKindBool, zither.TypeKindInteger, zither.TypeKindSize,
		zither.TypeKindEnum, zither.TypeKindBits, zither.TypeKindHandle:
		return desc.Size, desc.Size > 0
	case zither.TypeKindAlias:
		return s.alignment(desc.Decl.(*zither.Alias).Value)
	case zither.TypeKindStruct:
		layout := s.structLayout(desc.Decl.(*zither.Struct))
		return layout.alignment, layout.ok
	case zither.TypeKindArray:
		return s.alignment(*desc.ElementType)
	case zither.TypeKindStringArray:
		return 1, true
	case zither.TypeKindPointer, zither.TypeKindVoidPointer:
		return 8, true
	default:
		return 0, false
	}
}

func alignUpDecl(n, alignment int) int {
	return (n + alignment - 1) / alignment * alignment
}
