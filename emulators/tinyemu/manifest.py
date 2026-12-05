#!/usr/bin/env python3
"""Writes the image manifest (ADR-0102) of a demo guest for TinyEMU."""

import argparse
import json
import pathlib


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rootfs", required=True, help="name of the root disk in the image store")
    parser.add_argument("--input", required=True, type=pathlib.Path, help="console input to type")
    parser.add_argument("--output", required=True, type=pathlib.Path)
    args = parser.parse_args()

    manifest = {
        "arch": "riscv64",
        "firmware": "bbl64.bin",
        "kernel": "kernel-riscv64.bin",
        "rootfs": args.rootfs,
        "boot_args": "console=hvc0 root=/dev/vda rw",
        "memory_mib": 128,
        # The prompt of the demo guest's shell.
        "console_script": {"after": "~ # ", "input": args.input.read_text()},
    }
    args.output.write_text(json.dumps(manifest, indent=2) + "\n", newline="\n")


if __name__ == "__main__":
    main()
