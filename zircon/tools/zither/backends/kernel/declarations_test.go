// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package kernel

import (
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgentest"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
)

func TestSummarizeDeclarations(t *testing.T) {
	wd := t.TempDir()
	ir := fidlgentest.EndToEndTest{T: t}.WithWorkingDirectory(wd).WithExperiment("zx_c_types").Single(`
library zx;

alias Status = int32;
alias Time = int64;
alias Vaddr = uintptr64;
alias CharAlias = uchar;

type ObjType = strict enum : uint32 {
    NONE = 0;
    CHANNEL = 4;
};

resource_definition Handle : uint32 {
    properties {
        subtype ObjType;
    };
};

type Rights = strict bits : uint32 {
    DUPLICATE = 0x1;
    TRANSFER = 0x2;
};

const ERR_INTERNAL Status = -1;
const TIME_INFINITE_PAST Time = -0x8000000000000000;
const ZX_PRIORITY_DEFAULT int32 = 16;
const RIGHTS_BASIC Rights = Rights.DUPLICATE | Rights.TRANSFER;
const ENABLED bool = true;
const LABEL string = "zx";

type HandleInfo = resource struct {
    handle Handle;
    type ObjType;
    rights Rights;
    unused uint32;
};

type EmptyPlaceholder = struct {};

type PacketUser = strict union {
    1: u64 array<uint64, 4>;
};

type PortPacket = struct {
    key uint64;
    user PacketUser;
};

alias BadAlias = PortPacket;
`)

	summary, err := zither.Summarize(ir, wd, zither.SourceDeclOrder, func(zither.Decl) {})
	if err != nil {
		t.Fatal(err)
	}
	decls, err := summarizeDeclarations(*summary)
	if err != nil {
		t.Fatal(err)
	}

	expected := []string{
		"ZX_CHECK_INT_TYPE(/*type=*/zx_status_t, /*size=*/4, /*is_signed=*/true)",
		"ZX_CHECK_INT_TYPE(/*type=*/zx_time_t, /*size=*/8, /*is_signed=*/true)",
		"ZX_CHECK_INT_TYPE(/*type=*/zx_vaddr_t, /*size=*/8, /*is_signed=*/false)",
		"ZX_CHECK_TYPE(/*type=*/zx_char_alias_t, /*size=*/1)",
		"ZX_CHECK_INT_TYPE(/*type=*/zx_obj_type_t, /*size=*/4, /*is_signed=*/false)",
		"ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_OBJ_TYPE_NONE, /*value=*/0ULL)",
		"ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_OBJ_TYPE_CHANNEL, /*value=*/4ULL)",
		"ZX_CHECK_INT_TYPE(/*type=*/zx_handle_t, /*size=*/4, /*is_signed=*/false)",
		"ZX_CHECK_INT_TYPE(/*type=*/zx_rights_t, /*size=*/4, /*is_signed=*/false)",
		"ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHT_DUPLICATE, /*value=*/1ULL)",
		"ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHT_TRANSFER, /*value=*/2ULL)",
		"ZX_CHECK_SIGNED_CONST(/*name=*/ZX_ERR_INTERNAL, /*value=*/-1LL)",
		"ZX_CHECK_SIGNED_CONST(/*name=*/ZX_TIME_INFINITE_PAST, /*value=*/(-9223372036854775807LL - 1LL))",
		"ZX_CHECK_SIGNED_CONST(/*name=*/ZX_PRIORITY_DEFAULT, /*value=*/16LL)",
		"ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHTS_BASIC, /*value=*/3ULL)",
		"ZX_CHECK_BOOL_CONST(/*name=*/ZX_ENABLED, /*value=*/true)",
		`ZX_CHECK_STRING_CONST(/*name=*/ZX_LABEL, /*value=*/"zx")`,
		"ZX_CHECK_STRUCT(/*type=*/zx_handle_info_t, /*size=*/16, /*align=*/4)",
		"ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/handle, /*offset=*/0, /*size=*/4)",
		"ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/type, /*offset=*/4, /*size=*/4)",
		"ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/rights, /*offset=*/8, /*size=*/4)",
		"ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/unused, /*offset=*/12, /*size=*/4)",
		"// Skipped zx_empty_placeholder_t (zx/EmptyPlaceholder): empty placeholder struct.",
		"// Skipped zx_port_packet_t (zx/PortPacket): layout does not match a plain C struct.",
		"// Skipped zx_bad_alias_t (zx/BadAlias): underlying type is not C-layout-representable.",
	}
	if diff := cmp.Diff(expected, decls.Lines); diff != "" {
		t.Errorf("unexpected declarations.inc lines (-want +got):\n%s", diff)
	}
}
