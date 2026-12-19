// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package zxgen_curry

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgentest"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither/backends/kernel"
)

// The common preamble of the test libraries.
const preamble = `
library zx;

alias Status = int32;

type ObjType = strict enum : uint32 {
    NONE = 0;
    CHANNEL = 4;
};

resource_definition Handle : uint32 {
    properties {
        subtype ObjType;
    };
};
`

func summarize(t *testing.T, fidl string) zither.LibrarySummary {
	t.Helper()
	wd := t.TempDir()
	ir := fidlgentest.EndToEndTest{T: t}.WithWorkingDirectory(wd).WithExperiment("zx_c_types").Single(preamble + fidl)
	summary, err := zither.Summarize(ir, wd, zither.SourceDeclOrder, func(zither.Decl) {})
	if err != nil {
		t.Fatal(err)
	}
	return *summary
}

func mustLower(t *testing.T, fidl string, allowlist []string) *loweredABI {
	t.Helper()
	abi, err := lower(summarize(t, fidl), allowlist)
	if err != nil {
		t.Fatal(err)
	}
	return abi
}

func syscallNames(abi *loweredABI) []string {
	var names []string
	for i, s := range abi.Syscalls {
		if s.Slot != i {
			panic("syscalls not in slot order")
		}
		names = append(names, s.CName)
	}
	return names
}

const selectionLibrary = `
@transport("Syscall")
@no_protocol_prefix
closed protocol Handlefuncs {
    strict HandleClose(resource struct {
        handle Handle;
    }) -> () error Status;
};

@transport("Syscall")
closed protocol Channel {
    strict Write(resource struct {
        handle Handle;
    }) -> () error Status;

    @internal
    strict WriteInternal();
};

@transport("Syscall")
@no_protocol_prefix
closed protocol Misc {
    strict Nanosleep(struct {
        deadline int64;
    }) -> () error Status;
};
`

func TestDefaultSyscallSelection(t *testing.T) {
	abi := mustLower(t, selectionLibrary, nil)
	expected := []string{"zx_channel_write", "zx_handle_close", "zx_nanosleep"}
	if diff := cmp.Diff(expected, syscallNames(abi)); diff != "" {
		t.Error(diff)
	}
}

func TestSyscallAllowlist(t *testing.T) {
	summary := summarize(t, selectionLibrary)

	allowlist := []string{"zx_nanosleep", "zx_handle_close"}
	abi, err := lower(summary, allowlist)
	if err != nil {
		t.Fatal(err)
	}
	if diff := cmp.Diff(allowlist, syscallNames(abi)); diff != "" {
		t.Error(diff)
	}

	for _, tc := range []struct {
		allowlist []string
		err       string
	}{
		{[]string{"zx_handle_close", "zx_handle_close"}, `syscall "zx_handle_close" is listed more than once`},
		{[]string{"zx_handle_open"}, `unknown syscall "zx_handle_open"`},
		{[]string{"zx_channel_write_internal"}, `syscall "zx_channel_write_internal" is internal`},
	} {
		if _, err := lower(summary, tc.allowlist); err == nil || err.Error() != tc.err {
			t.Errorf("%v: expected error %q; got %v", tc.allowlist, tc.err, err)
		}
	}

	// An empty, non-nil allowlist selects no syscalls.
	abi, err = lower(summary, []string{})
	if err != nil {
		t.Fatal(err)
	}
	if len(abi.Syscalls) != 0 {
		t.Errorf("expected no syscalls; got %v", syscallNames(abi))
	}
}

func TestSyscallParameters(t *testing.T) {
	abi := mustLower(t, `
@transport("Syscall")
@no_protocol_prefix
closed protocol Misc {
    strict ManyParams(resource struct {
        a0 uint32;
        a1 uint64;
        a2 Handle;
        a3 bool;
        a4 int8;
        a5 usize64;
        a6 Status;
        a7 uint16;
        a8 uint32;
        type uint64;
        @out
        out uint32;
    }) -> () error Status;

    strict Vectors(resource struct {
        @voidptr
        @size32
        bytes vector<byte>;
        @release
        handles vector<Handle>;
        @inout
        @voidptr
        buffer experimental_pointer<byte>;
    }) -> (struct {
        actual uint32;
    }) error Status;
};
`, nil)

	reg := func(i int) paramLoc { return paramLoc{Kind: "reg", IndexOrOffset: i} }
	stack := func(offset int) paramLoc { return paramLoc{Kind: "stack", IndexOrOffset: offset} }
	expected := [][]loweredParam{
		{
			{Name: "a0", RustType: "u32", RegWidth: "w32", ParamLoc: reg(0)},
			{Name: "a1", RustType: "u64", RegWidth: "x64", ParamLoc: reg(1)},
			{Name: "a2", RustType: "ZxHandle", RegWidth: "w32", ParamLoc: reg(2)},
			{Name: "a3", RustType: "bool", RegWidth: "w32", ParamLoc: reg(3)},
			{Name: "a4", RustType: "i8", RegWidth: "w32", ParamLoc: reg(4)},
			{Name: "a5", RustType: "usize", RegWidth: "x64", ParamLoc: reg(5)},
			{Name: "a6", RustType: "ZxStatus", RegWidth: "w32", ParamLoc: reg(6)},
			{Name: "a7", RustType: "u16", RegWidth: "w32", ParamLoc: reg(7)},
			{Name: "a8", RustType: "u32", RegWidth: "w32", ParamLoc: stack(0)},
			{Name: "type_", RustType: "u64", RegWidth: "x64", ParamLoc: stack(8)},
			{Name: "out", RustType: "*mut u32", RegWidth: "x64", ParamLoc: stack(16)},
		},
		{
			{Name: "bytes", RustType: "*const u8", RegWidth: "x64", ParamLoc: reg(0)},
			{Name: "num_bytes", RustType: "u32", RegWidth: "w32", ParamLoc: reg(1)},
			{Name: "handles", RustType: "*const ZxHandle", RegWidth: "x64", ParamLoc: reg(2)},
			{Name: "num_handles", RustType: "usize", RegWidth: "x64", ParamLoc: reg(3)},
			{Name: "buffer", RustType: "*mut u8", RegWidth: "x64", ParamLoc: reg(4)},
			{Name: "actual", RustType: "*mut u32", RegWidth: "x64", ParamLoc: reg(5)},
		},
	}
	var actual [][]loweredParam
	for _, s := range abi.Syscalls {
		actual = append(actual, s.Params)
	}
	if diff := cmp.Diff(expected, actual); diff != "" {
		t.Error(diff)
	}
	if diff := cmp.Diff([]string{"ZxHandle", "ZxStatus"}, abi.Imports()); diff != "" {
		t.Error(diff)
	}
}

func TestSyscallReturnsAndAttributes(t *testing.T) {
	abi := mustLower(t, `
alias Time = int64;

type StringView = struct {
    c_str experimental_pointer<uchar>;
    length usize64;
};

@transport("Syscall")
closed protocol Clock {
    @vdsocall
    strict GetMonotonic() -> (@wrapped_return struct {
        time Time;
    });
};

@transport("Syscall")
closed protocol Process {
    @noreturn
    strict Exit(struct {
        retcode int64;
    });
};

@transport("Syscall")
closed protocol System {
    @const
    @vdsocall
    strict GetVersionString() -> (StringView);

    @blocking
    strict Block() -> () error Status;

    @next
    strict Next();

    @testonly
    @test_category1
    strict Test1();
};
`, nil)

	expected := []loweredSyscall{
		{
			CName:       "zx_clock_get_monotonic",
			ShortSuffix: "clock_get_monotonic",
			UpperName:   "ZX_CLOCK_GET_MONOTONIC",
			Slot:        0,
			Category:    "basic",
			IsVdsoCall:  true,
			RustRet:     "ZxTime",
			Params:      []loweredParam{},
		},
		{
			CName:       "zx_process_exit",
			ShortSuffix: "process_exit",
			UpperName:   "ZX_PROCESS_EXIT",
			Slot:        1,
			Category:    "basic",
			NoReturn:    true,
			RustRet:     "!",
			Params: []loweredParam{
				{Name: "retcode", RustType: "i64", RegWidth: "x64", ParamLoc: paramLoc{Kind: "reg"}},
			},
		},
		{
			CName:       "zx_system_block",
			ShortSuffix: "system_block",
			UpperName:   "ZX_SYSTEM_BLOCK",
			Slot:        2,
			Category:    "basic",
			Blocking:    true,
			RustRet:     "ZxStatus",
			Params:      []loweredParam{},
		},
		{
			CName:       "zx_system_get_version_string",
			ShortSuffix: "system_get_version_string",
			UpperName:   "ZX_SYSTEM_GET_VERSION_STRING",
			Slot:        3,
			Category:    "basic",
			IsVdsoCall:  true,
			IsConst:     true,
			RustRet:     "ZxStringView",
			Params:      []loweredParam{},
		},
		{
			CName:       "zx_system_next",
			ShortSuffix: "system_next",
			UpperName:   "ZX_SYSTEM_NEXT",
			Slot:        4,
			Category:    "next",
			RustRet:     "()",
			Params:      []loweredParam{},
		},
		{
			CName:       "zx_system_test1",
			ShortSuffix: "system_test1",
			UpperName:   "ZX_SYSTEM_TEST1",
			Slot:        5,
			Category:    "test_category1",
			IsTestonly:  true,
			RustRet:     "()",
			Params:      []loweredParam{},
		},
	}
	if diff := cmp.Diff(expected, abi.Syscalls); diff != "" {
		t.Error(diff)
	}
	if diff := cmp.Diff([]string{"ZxStatus", "ZxStringView", "ZxTime"}, abi.Imports()); diff != "" {
		t.Error(diff)
	}
}

func TestTypesAndConstants(t *testing.T) {
	abi := mustLower(t, `
/// Rights.
type Rights = strict bits : uint32 {
    DUPLICATE = 0x1;
    TRANSFER = 0x2;
};

type ProfileInfoType = strict enum {
    ZX_PROFILE_INFO_SCHEDULER = 1;
};

alias Vaddr = uintptr64;

const ERR_INTERNAL Status = -1;
const ZX_PRIORITY_DEFAULT int32 = 16;
const MAX_LEN usize64 = 0x100;
const RIGHTS_BASIC Rights = Rights.TRANSFER | Rights.DUPLICATE;
const CHANNEL ObjType = ObjType.CHANNEL;
const ENABLED bool = true;
const NAME string = "zx";
`, []string{})

	expectedAliases := []loweredScalar{
		{IRName: "zx/Status", RustName: "ZxStatus", AliasName: "zx_status_t", RustType: "i32"},
		{IRName: "zx/Handle", RustName: "ZxHandle", AliasName: "zx_handle_t", RustType: "u32"},
		{IRName: "zx/Vaddr", RustName: "ZxVaddr", AliasName: "zx_vaddr_t", RustType: "usize"},
	}
	if diff := cmp.Diff(expectedAliases, abi.Aliases); diff != "" {
		t.Error(diff)
	}

	expectedBits := []loweredScalar{
		{
			Comments:  []string{" Rights."},
			IRName:    "zx/Rights",
			RustName:  "ZxRights",
			AliasName: "zx_rights_t",
			RustType:  "u32",
			Members: []loweredConst{
				{Name: "ZX_RIGHT_DUPLICATE", RustType: "ZxRights", Value: "1", RustValue: "1 << 0"},
				{Name: "ZX_RIGHT_TRANSFER", RustType: "ZxRights", Value: "2", RustValue: "1 << 1"},
			},
		},
	}
	if diff := cmp.Diff(expectedBits, abi.Bits); diff != "" {
		t.Error(diff)
	}

	expectedEnums := []loweredScalar{
		{
			IRName:    "zx/ObjType",
			RustName:  "ZxObjType",
			AliasName: "zx_obj_type_t",
			RustType:  "u32",
			Members: []loweredConst{
				{Name: "ZX_OBJ_TYPE_NONE", RustType: "ZxObjType", Value: "0", RustValue: "0"},
				{Name: "ZX_OBJ_TYPE_CHANNEL", RustType: "ZxObjType", Value: "4", RustValue: "4"},
			},
		},
		{
			IRName:    "zx/ProfileInfoType",
			RustName:  "ZxProfileInfoType",
			AliasName: "zx_profile_info_type_t",
			RustType:  "u32",
			Members: []loweredConst{
				{Name: "ZX_PROFILE_INFO_SCHEDULER", RustType: "ZxProfileInfoType", Value: "1", RustValue: "1"},
			},
		},
	}
	if diff := cmp.Diff(expectedEnums, abi.Enums); diff != "" {
		t.Error(diff)
	}

	expectedConsts := []loweredConst{
		{Name: "ZX_ERR_INTERNAL", RustType: "i32", AliasType: "ZxStatus", Value: "-1", RustValue: "-1"},
		{Name: "ZX_PRIORITY_DEFAULT", RustType: "i32", Value: "16", RustValue: "16"},
		{Name: "ZX_MAX_LEN", RustType: "usize", Value: "256", RustValue: "0x100"},
		{Name: "ZX_RIGHTS_BASIC", RustType: "ZxRights", Value: "3", RustValue: "0x3"},
		{Name: "ZX_CHANNEL", RustType: "ZxObjType", Value: "4", RustValue: "4"},
		{Name: "ZX_ENABLED", RustType: "bool", Value: true, RustValue: "true"},
		{Name: "ZX_NAME", RustType: "&str", Value: "zx", RustValue: `"zx"`},
	}
	if diff := cmp.Diff(expectedConsts, abi.Consts); diff != "" {
		t.Error(diff)
	}
}

func TestStructs(t *testing.T) {
	abi := mustLower(t, `
type Mixed = struct {
    a uint8;
    b uint64;
    c uint16;
};

type Nested = struct {
    mixed Mixed;
    flag bool;
};

type Arrays = struct {
    bytes array<uint8, 3>;
    words array<uint32, 2>;
    name string_array<5>;
};

type Iovec = struct {
    @voidptr
    buffer experimental_pointer<byte>;
    capacity usize64;
};

type HandleInfo = resource struct {
    handle Handle;
    type ObjType;
    rights uint32;
};

type HandleDisposition = resource struct {
    handle Handle;
    type ObjType;
};

// Empty structs stand in for C types not yet expressible in FIDL.
type ChannelCallArgs = resource struct {};

// The union member is not summarized by zither.
type PacketUser = strict union {
    1: u64 array<uint64, 4>;
};

type PortPacket = struct {
    key uint64;
    user PacketUser;
    signal uint64;
};

// Structs containing unrepresentable structs are themselves unrepresentable.
type Packets = struct {
    packet PortPacket;
};
`, []string{})

	expected := []loweredStruct{
		{
			IRName: "zx/Mixed", RustName: "ZxMixed", AliasName: "zx_mixed_t", Size: 24, Alignment: 8,
			Fields: []loweredField{
				{RustName: "a", RustType: "u8", Offset: 0, Size: 1},
				{RustName: "b", RustType: "u64", Offset: 8, Size: 8},
				{RustName: "c", RustType: "u16", Offset: 16, Size: 2},
			},
		},
		{
			IRName: "zx/Nested", RustName: "ZxNested", AliasName: "zx_nested_t", Size: 32, Alignment: 8,
			Fields: []loweredField{
				{RustName: "mixed", RustType: "ZxMixed", Offset: 0, Size: 24},
				{RustName: "flag", RustType: "bool", Offset: 24, Size: 1},
			},
		},
		{
			IRName: "zx/Arrays", RustName: "ZxArrays", AliasName: "zx_arrays_t", Size: 20, Alignment: 4,
			Fields: []loweredField{
				{RustName: "bytes", RustType: "[u8; 3]", Offset: 0, Size: 3},
				{RustName: "words", RustType: "[u32; 2]", Offset: 4, Size: 8},
				{RustName: "name", RustType: "[u8; 5]", Offset: 12, Size: 5},
			},
		},
		{
			IRName: "zx/Iovec", RustName: "ZxIovec", AliasName: "zx_iovec_t", Size: 16, Alignment: 8,
			Fields: []loweredField{
				{RustName: "buffer", RustType: "*const u8", Offset: 0, Size: 8},
				{RustName: "capacity", RustType: "usize", Offset: 8, Size: 8},
			},
		},
		{
			IRName: "zx/HandleInfo", RustName: "ZxHandleInfo", AliasName: "zx_handle_info_t", Size: 12, Alignment: 4,
			Fields: []loweredField{
				{RustName: "handle", RustType: "ZxHandle", Offset: 0, Size: 4},
				{RustName: "ty", RustType: "ZxObjType", Offset: 4, Size: 4},
				{RustName: "rights", RustType: "u32", Offset: 8, Size: 4},
			},
		},
		{
			IRName: "zx/HandleDisposition", RustName: "ZxHandleDisposition", AliasName: "zx_handle_disposition_t", Size: 8, Alignment: 4,
			Fields: []loweredField{
				{RustName: "handle", RustType: "ZxHandle", Offset: 0, Size: 4},
				{RustName: "type_", RustType: "ZxObjType", Offset: 4, Size: 4},
			},
		},
	}
	if diff := cmp.Diff(expected, abi.Structs); diff != "" {
		t.Error(diff)
	}
}

func TestGenerate(t *testing.T) {
	summary := summarize(t, selectionLibrary+`
type HandleInfo = resource struct {
    handle Handle;
    type ObjType;
};
`)

	generate := func() map[string][]byte {
		outputDir := t.TempDir()
		gen := NewGenerator(fidlgen.NewFormatter(""), nil)
		outputs, err := gen.Generate(summary, outputDir)
		if err != nil {
			t.Fatal(err)
		}
		expected := []string{typesFile, sysFile, vdsoFile, leanFile, leanSyscallsFile}
		var actual []string
		contents := make(map[string][]byte)
		for _, output := range outputs {
			rel, err := filepath.Rel(outputDir, output)
			if err != nil {
				t.Fatal(err)
			}
			actual = append(actual, rel)
			if contents[rel], err = os.ReadFile(output); err != nil {
				t.Fatal(err)
			}
		}
		if diff := cmp.Diff(expected, actual); diff != "" {
			t.Fatal(diff)
		}
		return contents
	}

	first, second := generate(), generate()
	for name, contents := range first {
		if !bytes.Equal(contents, second[name]) {
			t.Errorf("%s is not deterministic", name)
		}
		if bytes.Contains(contents, []byte("PAGE_SIZE")) {
			t.Errorf("%s hard-codes a page size", name)
		}
	}

	for _, expected := range []string{
		"#[curry::stable]\n#[repr(C)]",
		"pub struct ZxHandleInfo {",
		"pub ty: ZxObjType,",
		"const _: () = assert!(core::mem::offset_of!(ZxHandleInfo, ty) == 4);",
	} {
		if !strings.Contains(string(first[typesFile]), expected) {
			t.Errorf("%s does not contain %q", typesFile, expected)
		}
	}
	for _, expected := range []string{
		"pub use vx_types::*;",
		"pub fn zx_handle_close(handle: ZxHandle) -> ZxStatus;",
		"pub fn zx_nanosleep(deadline: i64) -> ZxStatus;",
	} {
		if !strings.Contains(string(first[sysFile]), expected) {
			t.Errorf("%s does not contain %q", sysFile, expected)
		}
	}
	for _, expected := range []string{
		"pub const VDSO_DISPATCH_COUNT: usize = 3;",
		"pub const SLOT_ZX_NANOSLEEP: usize = 2;",
		`pub static CURRY_VDSO_NAMES: [u8; 43] = *b"zx_channel_writezx_handle_closezx_nanosleep";`,
		"pub static CURRY_VDSO_LENS: [u8; 3] = [16, 15, 12];",
		"pub unsafe fn call_handle_close(&self, handle: ZxHandle) -> ZxStatus {",
		`core::mem::transmute::<usize, unsafe extern "C" fn(ZxHandle) -> ZxStatus>(self.zx_handle_close)(handle)`,
		"off = const SLOT_ZX_HANDLE_CLOSE * SLOT_SIZE,",
	} {
		if !strings.Contains(string(first[vdsoFile]), expected) {
			t.Errorf("%s does not contain %q", vdsoFile, expected)
		}
	}
	for _, expected := range []string{
		"module",
		"namespace Sdk.Vx.Tcb.Zircon.Types",
		"@[expose] public section",
		"deriving DecidableEq, BEq",
		`def libraryName : String := "zx"`,
		"abbrev ZxStatus := BitVec 32",
		"abbrev ZxHandle := BitVec 32",
		"abbrev ZxObjType := BitVec 32",
		"def ZX_OBJ_TYPE_NONE : ZxObjType := BitVec.ofNat 32 0",
		"def ZX_OBJ_TYPE_CHANNEL : ZxObjType := BitVec.ofNat 32 4",
		"def ZX_HANDLE_INFO_SIZE : Nat := 8",
		"def ZX_HANDLE_INFO_ALIGN : Nat := 4",
		"def ZX_HANDLE_INFO_HANDLE_OFFSET : Nat := 0",
		"def ZX_HANDLE_INFO_HANDLE_SIZE : Nat := 4",
		"def ZX_HANDLE_INFO_TY_OFFSET : Nat := 4",
		"def ZX_HANDLE_INFO_TY_SIZE : Nat := 4",
		`def structAbis : List StructAbi := [`,
		`{ irName := "zx/HandleInfo", rustName := "ZxHandleInfo", aliasName := "zx_handle_info_t", size := 8, alignment := 4, fields := [{ rustName := "handle", rustType := "ZxHandle", offset := 0, size := 4 }, { rustName := "ty", rustType := "ZxObjType", offset := 4, size := 4 }] }`,
		`def abi_zx_handle_close : SyscallAbi :=`,
		`{ cName := "zx_handle_close", shortSuffix := "handle_close", upperName := "ZX_HANDLE_CLOSE", slot := 1, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }`,
		"def syscallCount : Nat := 3",
		"\nend\n\nend Sdk.Vx.Tcb.Zircon.Types",
	} {
		if !strings.Contains(string(first[leanFile]), expected) {
			t.Errorf("%s does not contain %q:\n%s", leanFile, expected, first[leanFile])
		}
	}
	if strings.Contains(string(first[leanFile]), "Repr") {
		t.Errorf("%s unexpectedly derives Repr:\n%s", leanFile, first[leanFile])
	}
	for _, expected := range []string{
		"module",
		"namespace Sdk.Vx.Tcb.Zircon.SyscallNumbers",
		"@[expose] public section",
		"def ZX_SYS_channel_write : Nat := 0",
		"def ZX_SYS_channel_write_internal : Nat := 1",
		"def ZX_SYS_handle_close : Nat := 2",
		"def ZX_SYS_nanosleep : Nat := 3",
		"def ZX_SYS_COUNT : Nat := 4",
		`("channel_write", ZX_SYS_channel_write)`,
		"\nend\n\nend Sdk.Vx.Tcb.Zircon.SyscallNumbers",
	} {
		if !strings.Contains(string(first[leanSyscallsFile]), expected) {
			t.Errorf("%s does not contain %q:\n%s", leanSyscallsFile, expected, first[leanSyscallsFile])
		}
	}
}

func TestGenerateWithoutSyscalls(t *testing.T) {
	summary := summarize(t, "")
	gen := NewGenerator(fidlgen.NewFormatter(""), nil)
	outputDir := t.TempDir()
	if _, err := gen.Generate(summary, outputDir); err != nil {
		t.Fatal(err)
	}
	vdso, err := os.ReadFile(filepath.Join(outputDir, vdsoFile))
	if err != nil {
		t.Fatal(err)
	}
	for _, expected := range []string{
		"pub const VDSO_DISPATCH_COUNT: usize = 0;",
		`pub static CURRY_VDSO_NAMES: [u8; 0] = *b"";`,
		"pub static CURRY_VDSO_LENS: [u8; 0] = [];",
	} {
		if !strings.Contains(string(vdso), expected) {
			t.Errorf("%s does not contain %q", vdsoFile, expected)
		}
	}
	if strings.Contains(string(vdso), "use vx_types") {
		t.Errorf("%s unexpectedly imports from vx_types", vdsoFile)
	}
	schema, err := os.ReadFile(filepath.Join(outputDir, leanFile))
	if err != nil {
		t.Fatal(err)
	}
	for _, expected := range []string{
		"def structAbis : List StructAbi := []",
		"def syscallCount : Nat := 0",
		"def syscallAbis : List SyscallAbi := []",
		"def syscallNames : List String := []",
	} {
		if !strings.Contains(string(schema), expected) {
			t.Errorf("%s does not contain %q", leanFile, expected)
		}
	}
}

func TestLeanSchemaConstants(t *testing.T) {
	abi := mustLower(t, `
alias Signals = uint32;
alias Time = int64;
alias MonoTime = Time;
alias Flag = bool;
alias Bytes16 = array<uint8, 16>;

type Pair = struct {
    a uint32;
    b uint32;
};
alias PairAlias = Pair;

type Rights = strict bits : uint32 {
    DUPLICATE = 0x1;
    TRANSFER = 0x2;
};

type SignedKind = strict enum : int32 {
    NEG = -2;
    ZERO = 0;
};

const OK Status = 0;
const ERR_INTERNAL Status = -1;
const SIGNAL_READABLE Signals = 0x1;
const TIME_INFINITE Time = 0x7fffffffffffffff;
const TIME_INFINITE_PAST MonoTime = -0x8000000000000000;
const FEATURE_ON Flag = true;
const VMO_RESIZABLE uint32 = 0x2;
const PRIORITY_DEFAULT int32 = -4;
const MAX_LEN usize64 = 0x100;
const RIGHTS_BASIC Rights = Rights.TRANSFER | Rights.DUPLICATE;
const ENABLED bool = true;
const NAME string = "zx";
`, []string{})

	schemaBytes, err := renderLeanSchema(abi, "")
	if err != nil {
		t.Fatal(err)
	}
	schema := string(schemaBytes)
	for _, expected := range []string{
		"namespace Sdk.Vx.Tcb.Zircon.Types",
		"abbrev ZxSignals := BitVec 32",
		"abbrev ZxTime := BitVec 64",
		"abbrev ZxMonoTime := BitVec 64",
		"abbrev ZxFlag := Bool",
		"abbrev ZxRights := BitVec 32",
		"abbrev ZxSignedKind := BitVec 32",
		"def ZX_OK : ZxStatus := BitVec.ofNat 32 0",
		"def ZX_ERR_INTERNAL : ZxStatus := BitVec.ofInt 32 (-1)",
		"def ZX_SIGNAL_READABLE : ZxSignals := BitVec.ofNat 32 1",
		"def ZX_TIME_INFINITE : ZxTime := BitVec.ofNat 64 9223372036854775807",
		"def ZX_TIME_INFINITE_PAST : ZxMonoTime := BitVec.ofInt 64 (-9223372036854775808)",
		"def ZX_FEATURE_ON : ZxFlag := true",
		"def ZX_VMO_RESIZABLE : BitVec 32 := BitVec.ofNat 32 2",
		"def ZX_PRIORITY_DEFAULT : Int := (-4)",
		"def ZX_MAX_LEN : Nat := 256",
		"def ZX_RIGHTS_BASIC : ZxRights := BitVec.ofNat 32 3",
		"def ZX_ENABLED : Bool := true",
		`def ZX_NAME : String := "zx"`,
		"def ZX_RIGHT_NONE : ZxRights := BitVec.ofNat 32 0",
		"def ZX_RIGHT_DUPLICATE : ZxRights := BitVec.ofNat 32 1",
		"def hasRights (rights required : ZxRights) : Bool :=",
		"def ZX_SIGNED_KIND_NEG : ZxSignedKind := BitVec.ofInt 32 (-2)",
		"def ZX_SIGNED_KIND_ZERO : ZxSignedKind := BitVec.ofNat 32 0",
		"end Sdk.Vx.Tcb.Zircon.Types",
	} {
		if !strings.Contains(schema, expected) {
			t.Errorf("zx.lean missing %q:\n%s", expected, schema)
		}
	}

	for _, unexpected := range []string{
		"abbrev ZxBytes16",
		"abbrev ZxPairAlias",
	} {
		if strings.Contains(schema, unexpected) {
			t.Errorf("zx.lean unexpectedly emitted non-scalar alias %q:\n%s", unexpected, schema)
		}
	}

	overflowABI := &loweredABI{
		Library: "zx",
		Consts: []loweredConst{
			{Name: "ZX_OVERFLOW_U32", RustType: "u32", Value: "4294967296"},
		},
	}
	if _, err := renderLeanSchema(overflowABI, ""); err == nil {
		t.Error("expected out-of-range u32 constant to fail")
	}

	statusAlias := []loweredScalar{
		{IRName: "zx/Status", RustName: "ZxStatus", AliasName: "zx_status_t", RustType: "i32"},
	}
	for _, badVal := range []string{"2147483648", "-2147483649"} {
		signedOverflowABI := &loweredABI{
			Library: "zx",
			Aliases: statusAlias,
			Consts: []loweredConst{
				{Name: "ZX_BAD_I32", RustType: "i32", AliasType: "ZxStatus", Value: badVal},
			},
		}
		if _, err := renderLeanSchema(signedOverflowABI, ""); err == nil {
			t.Errorf("expected out-of-range signed i32 constant %s to fail", badVal)
		}
	}
	maxI32ABI := &loweredABI{
		Library: "zx",
		Aliases: statusAlias,
		Consts: []loweredConst{
			{Name: "ZX_MAX_I32", RustType: "i32", AliasType: "ZxStatus", Value: "2147483647"},
		},
	}
	if _, err := renderLeanSchema(maxI32ABI, ""); err != nil {
		t.Errorf("expected max signed i32 constant to succeed, got: %v", err)
	}
}

func TestLeanNamespacesAndSyscallNumbers(t *testing.T) {
	summary := summarize(t, `
@transport("Syscall")
closed protocol Clock {
    @vdsocall
    strict GetMonotonic();
};
@transport("Syscall")
closed protocol Misc {
    strict Beta();
    @internal
    strict AlphaInternal();
};
`)
	outputDir := t.TempDir()
	gen := NewGeneratorWithOptions(fidlgen.NewFormatter(""), Options{
		Syscalls:              []string{"zx_misc_beta"},
		LeanNamespace:         "Custom.Abi",
		LeanSyscallsNamespace: "Custom.Numbers",
	})
	if _, err := gen.Generate(summary, outputDir); err != nil {
		t.Fatal(err)
	}
	schema, err := os.ReadFile(filepath.Join(outputDir, leanFile))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(schema), "namespace Custom.Abi") || !strings.Contains(string(schema), "end Custom.Abi") {
		t.Errorf("unexpected schema namespace:\n%s", schema)
	}
	nums, err := os.ReadFile(filepath.Join(outputDir, leanSyscallsFile))
	if err != nil {
		t.Fatal(err)
	}
	numsStr := string(nums)
	for _, expected := range []string{
		"namespace Custom.Numbers",
		"def ZX_SYS_misc_alpha_internal : Nat := 0",
		"def ZX_SYS_misc_beta : Nat := 1",
		"def ZX_SYS_COUNT : Nat := 2",
		"end Custom.Numbers",
	} {
		if !strings.Contains(numsStr, expected) {
			t.Errorf("%s missing %q:\n%s", leanSyscallsFile, expected, numsStr)
		}
	}
	if strings.Contains(numsStr, "clock_get_monotonic") {
		t.Errorf("%s unexpectedly includes @vdsocall entry:\n%s", leanSyscallsFile, numsStr)
	}

	internalDir := t.TempDir()
	internalGen := NewGeneratorWithOptions(fidlgen.NewFormatter(""), Options{
		Syscalls:              []string{"zx_misc_beta", "zx_misc_alpha_internal"},
		AllowInternalSyscalls: true,
	})
	if _, err := internalGen.Generate(summary, internalDir); err != nil {
		t.Fatal(err)
	}
	internalSchema, err := os.ReadFile(filepath.Join(internalDir, leanFile))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(internalSchema), `cName := "zx_misc_alpha_internal"`) ||
		!strings.Contains(string(internalSchema), "category := .internal") {
		t.Errorf("expected internal syscall descriptor in schema:\n%s", internalSchema)
	}
}

func TestSyscallNumbersMatchKernelBackend(t *testing.T) {
	summary := summarize(t, `
@transport("Syscall")
closed protocol Clock {
    @vdsocall
    strict GetMonotonic();
    @internal
    strict GetMonotonicViaKernel();
};
@transport("Syscall")
closed protocol Channel {
    strict Write();
    strict Create();
    @blocking
    strict Call();
};
@transport("Syscall")
closed protocol Syscall {
    @next
    strict Next();
    @testonly
    @test_category1
    strict Test1();
    @testonly
    @test_category2
    strict Test2();
};
`)
	noFmt := fidlgen.NewFormatter("")
	kernelDir := t.TempDir()
	if _, err := kernel.NewGenerator(noFmt, noFmt).Generate(summary, kernelDir); err != nil {
		t.Fatalf("kernel backend generate failed: %v", err)
	}
	headerBytes, err := os.ReadFile(filepath.Join(kernelDir, "lib", "syscalls", "zx-syscall-numbers.h"))
	if err != nil {
		t.Fatal(err)
	}
	var kernelEntries []string
	for _, line := range strings.Split(string(headerBytes), "\n") {
		fields := strings.Fields(line)
		if len(fields) == 3 && fields[0] == "#define" && strings.HasPrefix(fields[1], "ZX_SYS_") {
			kernelEntries = append(kernelEntries, fields[1]+"="+fields[2])
		}
	}

	curryDir := t.TempDir()
	if _, err := NewGenerator(noFmt, nil).Generate(summary, curryDir); err != nil {
		t.Fatalf("zxgen_curry backend generate failed: %v", err)
	}
	leanBytes, err := os.ReadFile(filepath.Join(curryDir, leanSyscallsFile))
	if err != nil {
		t.Fatal(err)
	}
	var curryEntries []string
	for _, line := range strings.Split(string(leanBytes), "\n") {
		fields := strings.Fields(line)
		if len(fields) == 6 && fields[0] == "def" && strings.HasPrefix(fields[1], "ZX_SYS_") &&
			fields[2] == ":" && fields[3] == "Nat" && fields[4] == ":=" {
			curryEntries = append(curryEntries, fields[1]+"="+fields[5])
		}
	}

	if diff := cmp.Diff(kernelEntries, curryEntries); diff != "" {
		t.Errorf("ZX_SYS_* numbers diverged from kernel backend (-kernel +zxgen_curry):\n%s", diff)
	}
	if len(kernelEntries) == 0 {
		t.Fatalf("expected non-empty ZX_SYS_* output from kernel backend:\n%s", headerBytes)
	}
}
