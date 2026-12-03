#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors
#
# Use of this source code is governed by a MIT-style
# license that can be found in the LICENSE file or at
# https://opensource.org/licenses/MIT

import argparse
import json
import pathlib
import struct
import subprocess
import sys
from collections.abc import Mapping, Sequence

_VBAR_SIZE = 0x800
_VBAR_ENTRY_SIZE = 0x80
_INSN_SIZE = 4
_WORDS_PER_ENTRY = _VBAR_ENTRY_SIZE // _INSN_SIZE

_BRK_0 = 0xD4200000
_NOP = 0xD503201F
_RET = 0xD65F03C0

_SLOT_SPECS = (
    ("sync_current_sp_el0", 0x000),
    ("irq_current_sp_el0", 0x080),
    ("fiq_current_sp_el0", 0x100),
    ("serror_current_sp_el0", 0x180),
    ("sync_current_sp_elx", 0x200),
    ("irq_current_sp_elx", 0x280),
    ("fiq_current_sp_elx", 0x300),
    ("serror_current_sp_elx", 0x380),
    ("sync_lower_a64", 0x400),
    ("irq_lower_a64", 0x480),
    ("fiq_lower_a64", 0x500),
    ("serror_lower_a64", 0x580),
    ("sync_lower_a32", 0x600),
    ("irq_lower_a32", 0x680),
    ("fiq_lower_a32", 0x700),
    ("serror_lower_a32", 0x780),
)


def _movz_x0(imm16: int) -> int:
    return 0xD2800000 | (imm16 << 5)


def _extract_section_words(
    obj_bytes: bytes,
    sections: Mapping[str, Mapping[str, object]],
    section_name: str,
) -> Sequence[int]:
    sec = sections[section_name]
    offset = int(sec["Offset"])
    size = int(sec["Size"])
    assert (
        size == _VBAR_SIZE
    ), f"{section_name}: expected {_VBAR_SIZE:#x} bytes, got {size:#x}"
    raw = obj_bytes[offset : offset + size]
    return struct.unpack(f"<{_VBAR_SIZE // _INSN_SIZE}I", raw)


def _check_slot_words(
    slot_name: str, actual: Sequence[int], prefix: Sequence[int]
):
    expected = tuple(prefix) + (_BRK_0,) * (_WORDS_PER_ENTRY - len(prefix))
    assert tuple(actual) == expected, (
        f"{slot_name}: expected {tuple(hex(w) for w in expected[:4])}..., "
        f"got {tuple(hex(w) for w in actual[:4])}..."
    )


def _verify_default_table(
    symbols: Mapping[str, Mapping[str, object]], words: Sequence[int]
):
    table_sym = symbols["test_default_table"]
    assert table_sym["Size"] == _VBAR_SIZE, f"table size: {table_sym['Size']}"
    base = int(table_sym["Value"])
    for suffix, offset in _SLOT_SPECS:
        name = f"test_default_table_{suffix}"
        sym = symbols[name]
        assert int(sym["Value"]) == base + offset, f"{name}: bad address"
        assert sym["Size"] == _INSN_SIZE, f"{name}: size {sym['Size']} != 4"
        start_word = offset // _INSN_SIZE
        _check_slot_words(
            name,
            words[start_word : start_word + _WORDS_PER_ENTRY],
            (_BRK_0,),
        )


def _verify_sparse_table(
    symbols: Mapping[str, Mapping[str, object]], words: Sequence[int]
):
    table_sym = symbols["test_sparse_table"]
    assert table_sym["Size"] == _VBAR_SIZE, f"table size: {table_sym['Size']}"
    base = int(table_sym["Value"])

    custom_slots = {
        "sync_current_sp_elx": (8, (_movz_x0(0x1200), _RET)),
        "irq_current_sp_elx": (128, (_NOP,) * 31 + (_RET,)),
        "serror_current_sp_elx": (8, (_movz_x0(0x1380), _RET)),
        "sync_lower_a64": (0, ()),
        "irq_lower_a64": (8, (_movz_x0(0x1480), _RET)),
        "serror_lower_a64": (8, (_movz_x0(0x1580), _RET)),
    }

    for suffix, offset in _SLOT_SPECS:
        name = f"test_sparse_table_{suffix}"
        sym = symbols[name]
        assert int(sym["Value"]) == base + offset, f"{name}: bad address"
        if suffix in custom_slots:
            expected_size, expected_prefix = custom_slots[suffix]
        else:
            expected_size = 8
            expected_prefix = (_movz_x0(offset), _RET)
        assert (
            sym["Size"] == expected_size
        ), f"{name}: expected size {expected_size:#x}, got {sym['Size']:#x}"
        start_word = offset // _INSN_SIZE
        _check_slot_words(
            name,
            words[start_word : start_word + _WORDS_PER_ENTRY],
            expected_prefix,
        )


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
    parser.add_argument("readelf", help="llvm-readelf binary")
    args = parser.parse_args()

    args.depfile.write_text(f"{args.output}: {args.objfile}\n")

    [elf_data] = json.loads(
        subprocess.check_output(
            (
                args.readelf,
                "--elf-output-style=JSON",
                "--sections",
                "--symbols",
                str(args.objfile),
            ),
            text=True,
        )
    )
    sections = {
        entry["Section"]["Name"]["Name"]: entry["Section"]
        for entry in elf_data["Sections"]
    }
    symbols = {
        entry["Symbol"]["Name"]["Name"]: entry["Symbol"]
        for entry in elf_data["Symbols"]
    }
    obj_bytes = args.objfile.read_bytes()

    default_words = _extract_section_words(
        obj_bytes, sections, ".text.vbar_table.test_default_table"
    )
    _verify_default_table(symbols, default_words)

    sparse_words = _extract_section_words(
        obj_bytes, sections, ".text.vbar_table.test_sparse_table"
    )
    _verify_sparse_table(symbols, sparse_words)

    args.output.write_text("OK\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
