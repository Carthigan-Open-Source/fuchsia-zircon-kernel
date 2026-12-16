#!/usr/bin/env fuchsia-vendored-python
# Copyright 2020 The Fuchsia Authors
#
# Use of this source code is governed by a MIT-style
# license that can be found in the LICENSE file or at
# https://opensource.org/licenses/MIT

import argparse
import json
import os
import sys


def escape(syntax):
    """Escapes the characters of an option's syntax that markdown gives meaning."""
    for char in "[]<":
        syntax = syntax.replace(char, "\\" + char)
    return syntax


def generate_doc(option):
    default = ""
    if option["default"] != "":
        default = "**Default:** `%s`\n" % option["default"]
    # Return the multiline string with the values interpolated.
    return """
### {name}={syntax}

{default}
{documentation}
""".format(
        name=option["name"],
        syntax=escape(option["syntax"]),
        default=default,
        documentation=option["documentation"],
    )


def generate_docs(title, options):
    return """
## Options {title}
{options}
""".format(
        title=title,
        options="".join(generate_doc(option) for option in options),
    )


def main():
    parser = argparse.ArgumentParser(description="Produce boot-options.md")
    parser.add_argument(
        "output",
        help="Output file",
        metavar="//docs/gen/boot-options.md",
    )
    parser.add_argument(
        "json",
        help="JSON input file",
        metavar="boot-options.json",
    )
    parser.add_argument(
        "preamble",
        help="Markdown preamble file",
        metavar="preamble.md",
    )
    parser.add_argument(
        "postamble",
        help="Markdown postamble file",
        metavar="postamble.md",
    )
    args = parser.parse_args()

    with open(args.json) as f:
        options = json.load(f)

    with open(args.preamble) as f:
        preamble = f.read()

    with open(args.postamble) as f:
        postamble = f.read()

    text = preamble

    text += generate_docs(
        "common to all machines",
        [option for option in options if "arch" not in option],
    )
    for arch in sorted(
        {option["arch"] for option in options if "arch" in option}
    ):
        text += generate_docs(
            "available only on %s machines" % arch,
            [option for option in options if option.get("arch") == arch],
        )

    text += postamble

    if os.path.exists(args.output):
        with open(args.output) as f:
            if f.read() == text:
                return 0

    with open(args.output, "w") as f:
        f.write(text)

    return 0


if __name__ == "__main__":
    sys.exit(main())
