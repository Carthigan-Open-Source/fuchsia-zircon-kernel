// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package kernel

import (
	"embed"
	"path/filepath"
	"sort"
	"strings"
	"text/template"

	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither/backends/rust"
)

//go:embed templates/*
var templates embed.FS

// Kernel sources, given by its include path. Each file has a corresponding
// template named "Generate-${file basename}".
var includePaths = []string{
	filepath.Join("lib", "syscalls", "category.inc"),
	filepath.Join("lib", "syscalls", "declarations.inc"),
	filepath.Join("lib", "syscalls", "kernel_wrappers.rs"),
	filepath.Join("lib", "syscalls", "syscall_numbers.rs"),
	filepath.Join("lib", "syscalls", "syscall_sigs.rs"),
	filepath.Join("lib", "syscalls", "syscalls.inc"),
	filepath.Join("lib", "syscalls", "zx-syscall-numbers.h"),
}

// Generator is the kernel backend generator. It emits both C++ (.inc and .h)
// and Rust (.rs) sources, each through its own formatter.
type Generator struct {
	// Generates the C++ sources.
	cpp *fidlgen.Generator

	// Generates the Rust sources.
	rust *fidlgen.Generator
}

// NewGenerator creates a kernel backend generator. `cppFormatter` formats the
// C++ outputs (.inc and .h files) and `rustFormatter` formats the Rust
// outputs. (`cppFormatter` is spelled `formatter` by the zither GN and Bazel
// backend specifications, where it is the only formatter of other backends.)
func NewGenerator(cppFormatter, rustFormatter fidlgen.Formatter) *Generator {
	funcs := template.FuncMap{
		"LowerCaseWithUnderscores": zither.LowerCaseWithUnderscores,
		"UpperCaseWithUnderscores": zither.UpperCaseWithUnderscores,
		"Increment":                func(n int) int { return n + 1 },
		"IsUserOutHandle":          isUserOutHandle,
		"RustKernelParameterType":  rustKernelParameterType,
		"RustKernelReturnType":     rustKernelReturnType,
		"RustName":                 rust.LowerCaseWithUnderscores,
		"SyscallIncDecl": func(syscall zither.Syscall) string {
			return SyscallCDecl(syscall, cDeclMacro)
		},
		"UserOutHandles": userOutHandles,
	}
	cppGen := fidlgen.NewGenerator("ZirconKernelCppTemplates", templates, cppFormatter, funcs)
	rustGen := fidlgen.NewGenerator("ZirconKernelRustTemplates", templates, rustFormatter, funcs)
	return &Generator{cpp: cppGen, rust: rustGen}
}

func (gen Generator) DeclOrder() zither.DeclOrder { return zither.SourceDeclOrder }

func (gen Generator) DeclCallback(zither.Decl) {}

func (gen *Generator) Generate(summary zither.LibrarySummary, outputDir string) ([]string, error) {
	var syscalls []zither.Syscall
	for _, summary := range summary.Files {
		for _, decl := range summary.Decls {
			if !decl.IsSyscallFamily() {
				continue
			}
			for _, syscall := range decl.AsSyscallFamily().Syscalls {
				syscalls = append(syscalls, syscall)
			}
		}
	}
	sort.Slice(syscalls, func(i, j int) bool {
		return strings.Compare(syscalls[i].Name, syscalls[j].Name) < 0
	})

	decls, err := summarizeDeclarations(summary)
	if err != nil {
		return nil, err
	}

	var outputs []string
	for _, file := range includePaths {
		output := filepath.Join(outputDir, file)
		templateName := "Generate-" + filepath.Base(file)
		g := gen.cpp
		if filepath.Ext(file) == ".rs" {
			g = gen.rust
		}
		var data any = syscalls
		if filepath.Base(file) == "declarations.inc" {
			data = decls
		}
		if err := g.GenerateFile(output, templateName, data); err != nil {
			return nil, err
		}
		outputs = append(outputs, output)
	}
	return outputs, nil
}

//
// Template functions.
//

// Whether the parameter represents a singular, handle out parameter (that is,
// not part of an array of handle out parameters).
func isUserOutHandle(param zither.SyscallParameter) bool {
	return param.IsStrictOutput() && param.Type.Kind == zither.TypeKindHandle && !param.HasTag(zither.ParameterTagDecayedFromVector)
}

// Returns the list of user out handles.
func userOutHandles(syscall zither.Syscall) []zither.SyscallParameter {
	var outHandles []zither.SyscallParameter
	for _, param := range syscall.Parameters {
		if isUserOutHandle(param) {
			outHandles = append(outHandles, param)
		}
	}
	return outHandles
}
