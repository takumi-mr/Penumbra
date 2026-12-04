#!/usr/bin/env python3
"""Packs a RISC-V boot loader, kernel and disk into the image format of penumbra_emu.c."""

import argparse
import pathlib
import struct

MAGIC = b"PNMBRTE1"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bios", required=True, type=pathlib.Path)
    parser.add_argument("--kernel", required=True, type=pathlib.Path)
    parser.add_argument("--rootfs", type=pathlib.Path)
    parser.add_argument("--cmdline", default="console=hvc0 root=/dev/vda rw")
    parser.add_argument("--ram-mib", type=int, default=128)
    parser.add_argument("--expect", default="", help="output to wait for before typing")
    parser.add_argument("--input", type=pathlib.Path, help="console input to type")
    parser.add_argument("--output", required=True, type=pathlib.Path)
    args = parser.parse_args()

    sections = [
        args.bios.read_bytes(),
        args.kernel.read_bytes(),
        args.rootfs.read_bytes() if args.rootfs else b"",
        args.cmdline.encode(),
        args.expect.encode(),
        args.input.read_bytes() if args.input else b"",
    ]
    header = MAGIC + struct.pack("<7I", args.ram_mib, *(len(s) for s in sections))
    args.output.write_bytes(header + b"".join(sections))


if __name__ == "__main__":
    main()
