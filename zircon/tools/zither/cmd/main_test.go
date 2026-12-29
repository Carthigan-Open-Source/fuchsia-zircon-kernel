// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/tools/fidl/lib/fidlgen"
	"go.fuchsia.dev/fuchsia/zircon/tools/zither"
)

type fakeGenerator struct {
	outputs []string
}

func (fakeGenerator) DeclOrder() zither.DeclOrder { return zither.SourceDeclOrder }
func (fakeGenerator) DeclCallback(zither.Decl)    {}
func (g fakeGenerator) Generate(zither.LibrarySummary, string) ([]string, error) {
	return slices.Clone(g.outputs), nil
}

func TestExecuteOutputManifestSorted(t *testing.T) {
	cases := []struct {
		name     string
		outputs  []string
		expected []string
	}{
		{
			name:     "unsorted",
			outputs:  []string{"out/z.rs", "out/a.rs", "out/m.rs", "out/lib.rs"},
			expected: []string{"out/a.rs", "out/lib.rs", "out/m.rs", "out/z.rs"},
		},
		{
			name:     "single",
			outputs:  []string{"out/only.h"},
			expected: []string{"out/only.h"},
		},
		{
			name:     "empty",
			outputs:  []string{},
			expected: []string{},
		},
	}

	ir := fidlgen.Root{Name: "example"}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			manifestPath := filepath.Join(tmpDir, "outputs.json")
			gen := fakeGenerator{outputs: tc.outputs}

			if err := execute(context.Background(), gen, ir, tmpDir, tmpDir, manifestPath); err != nil {
				t.Fatalf("execute() failed: %v", err)
			}

			raw, err := os.ReadFile(manifestPath)
			if err != nil {
				t.Fatalf("reading output manifest: %v", err)
			}
			var got []string
			if err := json.Unmarshal(raw, &got); err != nil {
				t.Fatalf("unmarshaling output manifest: %v", err)
			}
			if diff := cmp.Diff(tc.expected, got); diff != "" {
				t.Errorf("output manifest mismatch (-want +got):\n%s", diff)
			}
		})
	}
}

func TestExecuteWithoutOutputManifest(t *testing.T) {
	tmpDir := t.TempDir()
	gen := fakeGenerator{outputs: []string{"out/b.h", "out/a.h"}}
	if err := execute(context.Background(), gen, fidlgen.Root{Name: "example"}, tmpDir, tmpDir, ""); err != nil {
		t.Fatalf("execute() failed: %v", err)
	}
}
