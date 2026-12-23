// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package kernel

import (
	"bytes"
	"fmt"
	"strings"
	"text/template"

	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither/backends/c"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither/backends/rust"
)

const syscallCDeclTemplate = `
{{ $lastParamIndex := LastParameterIndex . }}
{{ Macro . }}(
	{{ Name . }}, {{ ReturnType .}}, {{ Attributes .}}, {{ len .Parameters }},
	(
{{- range $i, $param := .Parameters }}
	{{- Name $param }}{{ if ne $i $lastParamIndex }},{{ end }}
{{- end -}}
    ),
	(
{{- if .Parameters }}
{{- range $i, $param := .Parameters }}
	{{- ParameterType $param }} {{ Name $param }}{{ if ne $i $lastParamIndex }},{{ end }}
{{- end -}}
{{- else }}
	void
{{- end -}}
	))
`

// SyscallCDecl generates a macro-friendly representation of the syscall,
// minor variations of which are used across generated syscall-related
// sources.
func SyscallCDecl(syscall zither.Syscall, macroName func(zither.Syscall) string) string {
	tmpl := template.New("SyscallCDeclTemplate").Funcs(template.FuncMap{
		"Attributes": cDeclAttributes,
		"LastParameterIndex": func(syscall zither.Syscall) int {
			return len(syscall.Parameters) - 1
		},
		"Macro":         macroName,
		"Name":          zither.LowerCaseWithUnderscores,
		"ReturnType":    cDeclReturnType,
		"ParameterType": cDeclParameterType,
	})
	template.Must(tmpl.Parse(syscallCDeclTemplate))
	buf := new(bytes.Buffer)
	if err := tmpl.Execute(buf, syscall); err != nil {
		panic(err)
	}
	return string(buf.Bytes())
}

func cDeclAttributes(syscall zither.Syscall) string {
	var attrs []string
	// Declare all declarations as extern "C" to reduce churn as we convert implementations to Rust.
	attrs = append(attrs, "_ZX_SYSCALL_EXTERN_C")
	if syscall.Const {
		attrs = append(attrs, "__CONST")
	}
	if syscall.NoReturn {
		attrs = append(attrs, "__NO_RETURN")
	}
	if len(attrs) == 0 {
		return "/* no attributes */"
	}
	return strings.Join(attrs, " ")
}

func cDeclMacro(syscall zither.Syscall) string {
	if syscall.VdsoCall {
		return "VDSO_SYSCALL"
	}
	if syscall.Category == zither.SyscallCategoryInternal {
		return "INTERNAL_SYSCALL"
	}
	if syscall.Blocking {
		return "BLOCKING_SYSCALL"
	}
	return "KERNEL_SYSCALL"
}

func passedAsPointer(param zither.SyscallParameter) bool {
	if !param.IsStrictInput() {
		return true
	}
	kind := param.Type.Kind
	// Structs are always passed as pointers.
	return kind.IsPointerLike() || kind == zither.TypeKindStruct
}

func cDeclParameterType(param zither.SyscallParameter) string {
	kind := param.Type.Kind

	typ := c.DescribeType(param.Type).Type
	if passedAsPointer(param) {
		if !kind.IsPointerLike() {
			typ += "*"
		}
		if param.IsStrictInput() {
			typ = "const " + typ
		}
	}

	annotation := ""
	switch kind {
	// Handle and handle pointers have a related set of annotations informing
	// static analysis.
	case zither.TypeKindHandle, zither.TypeKindPointer:
		if kind == zither.TypeKindPointer && param.Type.ElementType.Kind != zither.TypeKindHandle {
			break
		}
		action := "use"
		if param.HasTag(zither.ParameterTagReleasedHandle) {
			action = "release"
		} else if param.IsStrictOutput() {
			action = "acquire"
		}
		label := "Fuchsia"
		if param.HasTag(zither.ParameterTagUncheckedHandle) {
			label = "FuchsiaUnchecked"
		}
		annotation = fmt.Sprintf("_ZX_SYSCALL_ANNO(%s_handle(%q))", action, label)
	}
	if annotation != "" {
		typ = annotation + " " + typ
	}

	return typ
}

func cDeclReturnType(syscall zither.Syscall) string {
	if syscall.ReturnType == nil {
		return "void"
	}
	return c.DescribeType(*syscall.ReturnType).Type
}

func rustKernelParameterType(param zither.SyscallParameter) string {
	kind := param.Type.Kind
	typ := rust.DescribeType(param.Type, rust.CaseStyleSyscall)
	if passedAsPointer(param) {
		isPointer := kind.IsPointerLike()
		elementType := typ
		if kind == zither.TypeKindVoidPointer {
			elementType = "u8"
		} else if isPointer {
			elementType = rust.DescribeType(*param.Type.ElementType, rust.CaseStyleSyscall)
		}

		switch param.Orientation {
		case zither.ParameterOrientationIn:
			typ = fmt.Sprintf("UserInPtr<%s>", elementType)
		case zither.ParameterOrientationOut:
			// Singular output handles are returned by value instead (see
			// rustKernelParameters).
			typ = fmt.Sprintf("UserOutPtr<%s>", elementType)
		case zither.ParameterOrientationInOut:
			typ = fmt.Sprintf("UserInOutPtr<%s>", elementType)
		}
	} else if kind == zither.TypeKindHandle {
		typ = "HandleValue"
	}
	return typ
}

func rustKernelReturnType(syscall zither.Syscall) string {
	typ := "()"
	if syscall.ReturnType != nil {
		typ = rust.DescribeType(*syscall.ReturnType, rust.CaseStyleSyscall)
	}
	if typ == "zx_status_t" {
		// Output handles are returned by value on success.
		switch n := len(kernelOutHandleIndices(syscall)); n {
		case 0:
			return "Result<(), Status>"
		case 1:
			return "Result<HandleValue, Status>"
		default:
			return fmt.Sprintf("Result<(%s), Status>", strings.TrimSuffix(strings.Repeat("HandleValue, ", n), ", "))
		}
	}
	if len(kernelOutHandleIndices(syscall)) != 0 {
		panic(fmt.Sprintf("syscall %s has output handles but does not return zx_status_t", syscall.Name))
	}
	return typ
}

// Whether the parameter represents a singular, handle out parameter (that is,
// not part of an array of handle out parameters). The kernel implementation
// returns these by value rather than taking them as parameters.
func isUserOutHandle(param zither.SyscallParameter) bool {
	return param.IsStrictOutput() && param.Type.Kind == zither.TypeKindHandle && !param.HasTag(zither.ParameterTagDecayedFromVector)
}

// Returns the parameters that the kernel implementation of the syscall takes,
// that is, all but its singular output handles.
func rustKernelParameters(syscall zither.Syscall) []zither.SyscallParameter {
	var params []zither.SyscallParameter
	for _, param := range syscall.Parameters {
		if !isUserOutHandle(param) {
			params = append(params, param)
		}
	}
	return params
}

// Returns the argument register indices of the parameters that the kernel
// implementation of the syscall takes.
func kernelInIndices(syscall zither.Syscall) []int {
	var indices []int
	for i, param := range syscall.Parameters {
		if !isUserOutHandle(param) {
			indices = append(indices, i)
		}
	}
	return indices
}

// Returns the argument register indices of the user pointers to which the
// syscall's output handles are copied.
func kernelOutHandleIndices(syscall zither.Syscall) []int {
	var indices []int
	for i, param := range syscall.Parameters {
		if isUserOutHandle(param) {
			indices = append(indices, i)
		}
	}
	return indices
}

// Formats `indices` as the type and value of a Rust `[usize; N]` constant.
func rustIndexArray(indices []int) string {
	var values []string
	for _, i := range indices {
		values = append(values, fmt.Sprint(i))
	}
	return fmt.Sprintf("[usize; %d] = [%s]", len(indices), strings.Join(values, ", "))
}
