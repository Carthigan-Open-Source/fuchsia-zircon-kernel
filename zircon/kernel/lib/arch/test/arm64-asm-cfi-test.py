#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors
#
# Use of this source code is governed by a MIT-style
# license that can be found in the LICENSE file or at
# https://opensource.org/licenses/MIT

import argparse
import json
import pathlib
import re
import subprocess
import sys
from collections.abc import Sequence

_EXPECTED_CALL_USED_GPRS = frozenset(range(0, 18))
_EXPECTED_CALL_USED_FPRS = frozenset(range(0, 8)) | frozenset(range(16, 32))

_FDE_HEADER_RE = re.compile(
    r"^[0-9a-f]+\s+[0-9a-f]+\s+[0-9a-f]+\s+FDE\s+cie=[0-9a-f]+\s+"
    r"pc=([0-9a-f]+)\.\.\.([0-9a-f]+)"
)
_UNDEF_GPR_RE = re.compile(r"\b[WX](\d+)=undefined\b")
_UNDEF_FPR_RE = re.compile(r"\b[BHSDQV](\d+)=undefined\b")
_SCS_X18_RE = re.compile(
    r"DW_CFA_val_expression:\s+[WX]18\s+DW_OP_breg18\s+[WX]18-8\b"
)
_SCS_X30_RE = re.compile(
    r"DW_CFA_expression:\s+[WX]30\s+DW_OP_breg18\s+[WX]18-8\b"
)


def _split_fdes(dump: str) -> Sequence[tuple[int, str]]:
    fdes = []
    current_size = None
    current_lines = []
    for line in dump.splitlines():
        if (match := _FDE_HEADER_RE.match(line)) is not None:
            if current_size is not None:
                fdes.append((current_size, "\n".join(current_lines)))
            current_size = int(match.group(2), 16) - int(match.group(1), 16)
            current_lines = [line]
        elif line and not line[0].isspace():
            # llvm-dwarfdump indents FDE body lines, so any non-indented line
            # (such as a CIE or section header) ends the current FDE.
            if current_size is not None:
                fdes.append((current_size, "\n".join(current_lines)))
                current_size = None
                current_lines = []
        elif current_size is not None:
            current_lines.append(line)
    if current_size is not None:
        fdes.append((current_size, "\n".join(current_lines)))
    return tuple(fdes)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--objfile",
        type=pathlib.Path,
        help="Path to the compiled object file",
        required=True,
    )
    parser.add_argument(
        "--depfile",
        type=pathlib.Path,
        required=True,
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        help="Output file (success stamp)",
        required=True,
    )
    parser.add_argument(
        "--expect-scs",
        action="store_true",
        help="Expect shadow-call-stack instrumentation and CFI in TestShadowCallSp",
    )
    parser.add_argument("readelf", help="llvm-readelf binary")
    parser.add_argument("dwarfdump", help="llvm-dwarfdump binary")
    args = parser.parse_args()

    args.depfile.write_text(f"{args.output}: {args.objfile}\n")

    [elf_data] = json.loads(
        subprocess.check_output(
            (
                args.readelf,
                "--elf-output-style=JSON",
                "--symbols",
                str(args.objfile),
            ),
            text=True,
        )
    )
    symbols = {
        entry["Symbol"]["Name"]["Name"]: entry["Symbol"]
        for entry in elf_data["Symbols"]
    }
    call_used_size = symbols["TestCallUsed"]["Size"]
    # When shadow-call-stack is enabled, TestShadowCallSp emits str + ldr + ret
    # (12 bytes) instead of just ret (4 bytes).
    scs_size = symbols["TestShadowCallSp"]["Size"]
    expected_scs_size = 12 if args.expect_scs else 4
    assert (
        scs_size == expected_scs_size
    ), f"Expected TestShadowCallSp size {expected_scs_size}, got {scs_size}"

    # Verify both .eh_frame and .debug_frame parse without errors.
    dump_proc = subprocess.run(
        (
            args.dwarfdump,
            "--eh-frame",
            "--debug-frame",
            str(args.objfile),
        ),
        check=True,
        capture_output=True,
        text=True,
    )
    assert (
        not dump_proc.stderr
    ), f"llvm-dwarfdump reported errors:\n{dump_proc.stderr}"

    fdes = _split_fdes(dump_proc.stdout)
    assert (
        len(fdes) == 2
    ), f"Expected 2 FDEs, found {len(fdes)}:\n{dump_proc.stdout}"

    # FDEs are emitted in assembly definition order: TestCallUsed, then
    # TestShadowCallSp.
    (fde0_size, call_used_fde), (fde1_size, scs_fde) = fdes
    assert (
        fde0_size == call_used_size
    ), f"TestCallUsed FDE size {fde0_size} != symbol size {call_used_size}"
    assert (
        fde1_size == scs_size
    ), f"TestShadowCallSp FDE size {fde1_size} != symbol size {scs_size}"

    actual_gprs = frozenset(
        int(m) for m in _UNDEF_GPR_RE.findall(call_used_fde)
    )
    actual_fprs = frozenset(
        int(m) for m in _UNDEF_FPR_RE.findall(call_used_fde)
    )
    assert (
        actual_gprs == _EXPECTED_CALL_USED_GPRS
    ), f"Unexpected call-used GPRs: {sorted(actual_gprs)}"
    assert (
        actual_fprs == _EXPECTED_CALL_USED_FPRS
    ), f"Unexpected call-used FPRs: {sorted(actual_fprs)}"

    if args.expect_scs:
        assert _SCS_X18_RE.search(
            scs_fde
        ), f"Missing x18 DW_CFA_val_expression in FDE:\n{scs_fde}"
        assert _SCS_X30_RE.search(
            scs_fde
        ), f"Missing x30 DW_CFA_expression in FDE:\n{scs_fde}"

    args.output.write_text("OK\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
