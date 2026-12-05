#!/usr/bin/env python3
"""Builds an image store whose guests run the Penumbra guest agent over the channel (ADR-0092).

Needs debugfs, e2fsck and resize2fs (e2fsprogs) on PATH.
"""

import argparse
import pathlib
import shutil
import subprocess
import sys
import tempfile

AGENT_PATH = "/usr/bin/penumbra_guest_agent"
ROOTFS_BYTES = 16 * 1024 * 1024
AGENT_ROOTFS = "agent-root.ext2"
BOOT_FILES = ("tinyemu.wasm", "linux.json", "bbl64.bin", "kernel-riscv64.bin", "root-riscv64.bin")

# Console input of each image. This BusyBox's init ignores a plain `poweroff`.
SCRIPTS = {
    # The agent edits the host's files: reverses `.bin` files, then upper-cases `.txt` files.
    "agent.json": (
        "penumbra_guest_agent --channel /dev/hvc1 binary uppercase; echo agent-exit-$?\n"
        "poweroff -f\n"
    ),
    # The agent takes the host's clock, then runs nothing else.
    "clock.json": (
        "penumbra_guest_agent --channel /dev/hvc1 --clock /dev/hvc2 noop;"
        " echo agent-exit-$?; echo guest-year-$(date -u +%Y)\n"
        "poweroff -f\n"
    ),
    # Bytes that are not a frame: the run must end.
    "bad-frame.json": (
        "printf '\\377\\377\\377\\377' > /dev/hvc1\n"
        "sleep 5; echo still-$((1+1))-running\n"
        "poweroff -f\n"
    ),
}


def install(rootfs: pathlib.Path, agent: pathlib.Path, work: pathlib.Path) -> None:
    """Grows the root file system and copies the agent into it."""
    shutil.copyfile(agent, work / "agent")
    shutil.copyfile(rootfs, work / "root.ext2")
    with open(work / "root.ext2", "r+b") as image:
        image.truncate(ROOTFS_BYTES)
    # e2fsck returns 1 when it fixed something.
    checked = subprocess.run(["e2fsck", "-fy", "root.ext2"], cwd=work, capture_output=True)
    if checked.returncode > 1:
        sys.exit(f"e2fsck failed: {checked.stdout.decode(errors='replace')}")
    subprocess.run(["resize2fs", "root.ext2"], cwd=work, check=True, capture_output=True)
    commands = f"write agent {AGENT_PATH}\nsif {AGENT_PATH} mode 0100755\n"
    (work / "commands").write_text(commands)
    subprocess.run(
        ["debugfs", "-w", "-f", "commands", "root.ext2"], cwd=work, check=True, capture_output=True
    )
    # debugfs exits with 0 even if a command failed.
    stat = subprocess.run(
        ["debugfs", "-R", f"stat {AGENT_PATH}", "root.ext2"], cwd=work, capture_output=True
    )
    if f"Size: {agent.stat().st_size}".encode() not in stat.stdout:
        sys.exit("the agent was not written into the root file system")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--demo", required=True, type=pathlib.Path, help="the tinyemu-demo build")
    parser.add_argument("--agent", required=True, type=pathlib.Path, help="static riscv64 agent")
    parser.add_argument("--output", required=True, type=pathlib.Path, help="directory to create")
    args = parser.parse_args()

    manifest = pathlib.Path(__file__).resolve().parent / "manifest.py"
    args.output.mkdir(parents=True, exist_ok=True)
    for name in BOOT_FILES:
        (args.output / name).write_bytes((args.demo / name).read_bytes())
    with tempfile.TemporaryDirectory() as temp:
        work = pathlib.Path(temp)
        install(args.demo / "root-riscv64.bin", args.agent, work)
        shutil.copyfile(work / "root.ext2", args.output / AGENT_ROOTFS)
        for name, script in SCRIPTS.items():
            (work / "input").write_text(script, newline="\n")
            subprocess.run(
                [
                    sys.executable, "-I", str(manifest),
                    "--rootfs", AGENT_ROOTFS,
                    "--input", str(work / "input"),
                    "--output", str((args.output / name).resolve()),
                ],
                check=True,
            )


if __name__ == "__main__":
    main()
