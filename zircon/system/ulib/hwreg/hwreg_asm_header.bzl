# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for generating an assembly-compatible header using hwreg."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

visibility([
    "//build/bazel/rules/tests/hwreg_asm_header",
    "//src/firmware/phys/linuxboot-runtime/...",
    "//zircon/...",
])

_HWREG_LABEL = Label("//zircon/system/ulib/hwreg")

def _hwreg_asm_header_gen_impl(ctx):
    output_name = ctx.attr.output_name
    out = ctx.actions.declare_file(ctx.label.name + "/" + output_name)

    args = ctx.actions.args()
    args.add(out)
    args.add(output_name)

    ctx.actions.run(
        outputs = [out],
        executable = ctx.executable.tool,
        arguments = [args],
        mnemonic = "HwregAsmHeader",
        progress_message = "Generating hwreg assembly header %{label}",
    )

    return [DefaultInfo(files = depset([out]))]

_hwreg_asm_header_gen = rule(
    doc = "Runs a host hwreg generator binary to produce an assembly header.",
    implementation = _hwreg_asm_header_gen_impl,
    attrs = {
        "output_name": attr.string(
            doc = "Relative #include path of the generated header file.",
            mandatory = True,
        ),
        "tool": attr.label(
            doc = "Host generator executable compiled from hwreg_asm_header sources.",
            executable = True,
            mandatory = True,
            cfg = "exec",
        ),
    },
)

def _validate_output_name(output_name):
    if not output_name:
        fail("hwreg_asm_header `output_name` must not be empty.")
    if output_name.startswith("/") or output_name.endswith("/"):
        fail("hwreg_asm_header `output_name` must be a relative file path without leading or trailing '/': got %r" % output_name)
    if "\\" in output_name:
        fail("hwreg_asm_header `output_name` must use '/' separators: got %r" % output_name)
    segments = output_name.split("/")
    if "" in segments or "." in segments or ".." in segments:
        fail("hwreg_asm_header `output_name` must be a normalized relative path: got %r" % output_name)

def _hwreg_asm_header_impl(
        name,
        visibility,
        output_name,
        srcs,
        deps,
        defines,
        includes,
        tags,
        testonly,
        target_compatible_with,
        **kwargs):
    _validate_output_name(output_name)

    inner_tags = ["manual"]
    if tags:
        inner_tags = tags if "manual" in tags else tags + ["manual"]

    tool_name = name + ".tool"
    gen_name = name + ".gen"

    private_kwargs = {
        "tags": inner_tags,
        "testonly": testonly,
        "visibility": ["//visibility:private"],
    }

    # Build the generator binary as a host executable and run it with cfg="exec".
    fx_cc_binary(
        name = tool_name,
        srcs = srcs,
        deps = [_HWREG_LABEL] + deps,
        defines = defines,
        includes = includes,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        **({k: v for k, v in kwargs.items() if v != None} | private_kwargs)
    )

    _hwreg_asm_header_gen(
        name = gen_name,
        tool = ":" + tool_name,
        output_name = output_name,
        target_compatible_with = target_compatible_with,
        **private_kwargs
    )

    fx_cc_library(
        name = name,
        hdrs = [":" + gen_name],
        strip_include_prefix = gen_name,
        tags = tags,
        testonly = testonly,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )

hwreg_asm_header = macro(
    doc = """Generates a C/assembly header from C++ hwreg bitfield definitions.

    Builds a host C++ executable from `srcs` (linked against `//zircon/system/ulib/hwreg`
    and any additional `deps`, `defines`, and `includes`), executes it at build
    time to generate `<output_name>`, and exposes that header via a C++ library target
    that consumers can depend on and `#include <output_name>`.
    """,
    implementation = _hwreg_asm_header_impl,
    inherit_attrs = "common",
    attrs = {
        "defines": attr.string_list(
            doc = "Preprocessor defines for the host generator binary only.",
        ),
        "deps": attr.label_list(
            doc = "Additional C++ dependencies for the host generator binary (`//zircon/system/ulib/hwreg` is added automatically).",
            default = [],
        ),
        "includes": attr.string_list(
            doc = "Package-relative include directories for the host generator binary.",
        ),
        "output_name": attr.string(
            doc = "Relative #include path for the generated header (for example, `lib/arch/asm.h`).",
            mandatory = True,
            configurable = False,
        ),
        "srcs": attr.label_list(
            doc = "C++ source files implementing the host generator tool.",
            allow_files = True,
            mandatory = True,
        ),
    },
)
