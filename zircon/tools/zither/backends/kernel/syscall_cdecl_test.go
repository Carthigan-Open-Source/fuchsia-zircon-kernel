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

func summarizeSyscalls(t *testing.T, fidl string) map[string]zither.Syscall {
	t.Helper()
	wd := t.TempDir()
	ir := fidlgentest.EndToEndTest{T: t}.WithWorkingDirectory(wd).WithExperiment("zx_c_types").Single(fidl)
	summary, err := zither.Summarize(ir, wd, zither.SourceDeclOrder, func(zither.Decl) {})
	if err != nil {
		t.Fatal(err)
	}
	syscalls := make(map[string]zither.Syscall)
	for _, decl := range summary.Files[0].Decls {
		if !decl.IsSyscallFamily() {
			continue
		}
		for _, sc := range decl.AsSyscallFamily().Syscalls {
			syscalls[zither.LowerCaseWithUnderscores(sc)] = sc
		}
	}
	return syscalls
}

func TestRustKernelSyscallSignatures(t *testing.T) {
	syscalls := summarizeSyscalls(t, `
library zx;

type Status = enum : int32 {
    OK = 0;
};

type Subtype = enum : uint32 {
    CHANNEL = 1;
};

resource_definition Handle : uint32 {
    properties {
        subtype Subtype;
    };
};

@transport("Syscall")
closed protocol Example {
    strict NoHandles(struct {
        options uint32;
    }) -> () error Status;

    strict SingleOutHandle(resource struct {
        handle Handle;
        options uint32;
    }) -> (resource struct {
        out Handle;
    }) error Status;

    strict InterleavedOutHandle(resource struct {
        parent Handle;
        options uint32;
    }) -> (resource struct {
        child Handle;
        addr uint64;
    }) error Status;

    strict TwoOutHandles(struct {
        options uint32;
    }) -> (resource struct {
        out0 Handle;
        out1 Handle;
    }) error Status;

    strict OutHandleVector(resource struct {
        handle Handle;
        @out
        handles experimental_pointer<Handle>;
        count uint32;
    }) -> () error Status;

    strict VoidNoOutputs();

    strict NonStatusReturn() -> (@wrapped_return struct {
        value uint64;
    });

    strict VoidWithOutHandle() -> (resource struct {
        out Handle;
    });
};
`)

	type wantSig struct {
		ret    string
		params []string
		inIdx  string
		outIdx string
	}
	cases := map[string]wantSig{
		"example_no_handles": {
			ret:    "Result<(), Status>",
			params: []string{"u32"},
			inIdx:  "[usize; 1] = [0]",
			outIdx: "[usize; 0] = []",
		},
		"example_single_out_handle": {
			ret:    "Result<HandleValue, Status>",
			params: []string{"HandleValue", "u32"},
			inIdx:  "[usize; 2] = [0, 1]",
			outIdx: "[usize; 1] = [2]",
		},
		"example_interleaved_out_handle": {
			ret:    "Result<HandleValue, Status>",
			params: []string{"HandleValue", "u32", "UserOutPtr<u64>"},
			inIdx:  "[usize; 3] = [0, 1, 3]",
			outIdx: "[usize; 1] = [2]",
		},
		"example_two_out_handles": {
			ret:    "Result<(HandleValue, HandleValue), Status>",
			params: []string{"u32"},
			inIdx:  "[usize; 1] = [0]",
			outIdx: "[usize; 2] = [1, 2]",
		},
		"example_out_handle_vector": {
			ret:    "Result<(), Status>",
			params: []string{"HandleValue", "UserOutPtr<zx_handle_t>", "u32"},
			inIdx:  "[usize; 3] = [0, 1, 2]",
			outIdx: "[usize; 0] = []",
		},
		"example_void_no_outputs": {
			ret:    "()",
			params: nil,
			inIdx:  "[usize; 0] = []",
			outIdx: "[usize; 0] = []",
		},
		"example_non_status_return": {
			ret:    "u64",
			params: nil,
			inIdx:  "[usize; 0] = []",
			outIdx: "[usize; 0] = []",
		},
	}

	for name, want := range cases {
		t.Run(name, func(t *testing.T) {
			sc, ok := syscalls[name]
			if !ok {
				t.Fatalf("syscall %q not found in summary", name)
			}
			if got := rustKernelReturnType(sc); got != want.ret {
				t.Errorf("rustKernelReturnType(%s) = %q, want %q", name, got, want.ret)
			}
			var gotParams []string
			for _, p := range rustKernelParameters(sc) {
				gotParams = append(gotParams, rustKernelParameterType(p))
			}
			if diff := cmp.Diff(want.params, gotParams); diff != "" {
				t.Errorf("rustKernelParameters(%s) mismatch (-want +got):\n%s", name, diff)
			}
			if got := rustIndexArray(kernelInIndices(sc)); got != want.inIdx {
				t.Errorf("IN indices(%s) = %q, want %q", name, got, want.inIdx)
			}
			if got := rustIndexArray(kernelOutHandleIndices(sc)); got != want.outIdx {
				t.Errorf("OUT_HANDLES indices(%s) = %q, want %q", name, got, want.outIdx)
			}
		})
	}

	t.Run("inout_singular_handle_uses_zx_handle_t", func(t *testing.T) {
		handleParam := syscalls["example_single_out_handle"].Parameters[0]
		handleParam.Orientation = zither.ParameterOrientationInOut
		if got, want := rustKernelParameterType(handleParam), "UserInOutPtr<zx_handle_t>"; got != want {
			t.Errorf("rustKernelParameterType(inout handle) = %q, want %q", got, want)
		}
	})

	t.Run("void_return_with_out_handle_panics", func(t *testing.T) {
		sc, ok := syscalls["example_void_with_out_handle"]
		if !ok {
			t.Fatal("syscall example_void_with_out_handle not found")
		}
		defer func() {
			if r := recover(); r == nil {
				t.Error("expected panic for void syscall with output handle, got none")
			}
		}()
		_ = rustKernelReturnType(sc)
	})

	t.Run("non_status_return_with_out_handle_panics", func(t *testing.T) {
		sc := syscalls["example_single_out_handle"]
		sc.ReturnType = syscalls["example_non_status_return"].ReturnType
		defer func() {
			if r := recover(); r == nil {
				t.Error("expected panic for non-zx_status_t syscall with output handle, got none")
			}
		}()
		_ = rustKernelReturnType(sc)
	})
}
