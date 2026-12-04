# penumbra_vmm_firecracker

Firecracker behind the `penumbra_microvm` VMM interface (ADR-0067). Linux with `/dev/kvm` only.

## Running the real-VM tests

The tests in `tests/firecracker.rs` and `tests/microvm_backend.rs` boot real guests. They need
three files in one directory, and run only when `PENUMBRA_FIRECRACKER_DIR` points at it. Without
the variable they pass as skipped. (`tests/api_protocol.rs` needs none of this.)

| File              | What                                            |
| ----------------- | ----------------------------------------------- |
| `firecracker`     | the Firecracker executable                      |
| `vmlinux`         | a guest kernel                                  |
| `rootfs.squashfs` | a root disk with Python 3 at `/usr/bin/python3` |

The guest programs are Python code passed as the init's arguments on the kernel command line.

### Setup used for the first verification (WSL2 Ubuntu, x86_64, `/dev/kvm` present)

```sh
mkdir -p ~/fc/dl ~/fc/img ~/fc/run

# Firecracker v1.18.0, verified against the published checksum
cd ~/fc/dl
curl -sSLO https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-x86_64.tgz
curl -sSLO https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-x86_64.tgz.sha256.txt
sha256sum -c firecracker-v1.18.0-x86_64.tgz.sha256.txt
tar xzf firecracker-v1.18.0-x86_64.tgz

# Guest images from Firecracker's CI bucket (no published checksums)
cd ~/fc/img
curl -sSfLO https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.13/x86_64/vmlinux-6.1.141
curl -sSfLO https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.13/x86_64/ubuntu-24.04.squashfs
sha256sum *
#  b36a4a1b10f33b9cfdcde3d1a787d9c090556a3edb211cd06d1f3f9a6c7e8724  vmlinux-6.1.141
#  2332f3bb101fc8645c6322c7445acd353a51845a33e66b58c711905d685b2aa7  ubuntu-24.04.squashfs

cd ~/fc/run
ln -sf ~/fc/dl/release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64 firecracker
ln -sf ~/fc/img/vmlinux-6.1.141 vmlinux
ln -sf ~/fc/img/ubuntu-24.04.squashfs rootfs.squashfs

PENUMBRA_FIRECRACKER_DIR=~/fc/run cargo test -p penumbra_vmm_firecracker
```

### The guest-agent tests

`tests/workspace_vm.rs` boots a guest with no root disk: an initramfs whose `/init` is
`penumbra_guest_agent`, which edits the host's VFS over vsock (ADR-0068). It also needs the
agent, built for a static target:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p penumbra_guest_agent --target x86_64-unknown-linux-musl --release

PENUMBRA_FIRECRACKER_DIR=~/fc/run PENUMBRA_GUEST_AGENT=target/x86_64-unknown-linux-musl/release/penumbra_guest_agent   cargo test -p penumbra_vmm_firecracker
```

## Running the daemon demo

`penumbrad --microvm-demo` boots a real microVM whose guest agent edits the VFS, shows the
changes held in a `ShadowBranch`, and asks on the terminal before committing them (ADR-0098).
With the files of the setup above:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p penumbra_guest_agent --target x86_64-unknown-linux-musl --release
cargo run -p penumbra_vmm_firecracker --example microvm_image -- \
    --kernel ~/fc/run/vmlinux \
    --agent target/x86_64-unknown-linux-musl/release/penumbra_guest_agent \
    --out ~/fc/agent-store
cargo run -p penumbrad -- --microvm-demo --no-lockdown \
    --firecracker-bin ~/fc/run/firecracker --vm-images ~/fc/agent-store
```

`--no-lockdown` is required: the syscall lockdown forbids starting the VMM. Under WSL2 this
needs `/dev/kvm` inside the distribution.

The images are used only as test inputs and run inside the VM's isolation, but they are not
verified by a signature: pin the hashes above, or build your own images.
