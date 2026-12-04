# penumbra_vmm_vfkit

[vfkit](https://github.com/crc-org/vfkit) (Apple's Virtualization.framework) behind the
`penumbra_microvm` VMM interface ([ADR-0099](../../../docs/adr/0099-vfkit-driver-for-the-microvm-tier-on-macos.md)).
macOS only for real VMs. Verified on an Intel Mac with macOS 15 and vfkit 0.6.4.

The driver has not passed the VMM conformance suite, and does not attach disks yet.

## Setup

Three files are needed. The kernel and the agent are built on x86_64 Linux (WSL2 works) and
copied to the Mac.

| File      | How                                                                                         |
| --------- | ------------------------------------------------------------------------------------------- |
| `vfkit`   | from the [releases](https://github.com/crc-org/vfkit/releases); check the published SHA-256 |
| `bzImage` | `task guest-kernel` (needs Nix) writes `result-guest-kernel/bzImage`                        |
| agent     | `cargo build -p penumbra_guest_agent --target x86_64-unknown-linux-musl --release`          |

Releases of vfkit are signed with the virtualization entitlement, so no further signing is needed:

```sh
# vfkit 0.6.4
curl -sSfLO https://github.com/crc-org/vfkit/releases/download/v0.6.4/vfkit
echo "0ed83fc8ca7aa708598835480dba1362406aa7cd1dab3b27464eb76327d9652d  vfkit" | shasum -a 256 -c -
chmod +x vfkit
```

## Running the daemon demo

On the Mac, in the repository, with `vfkit`, `bzImage` and the agent in `~/vk`:

```sh
cargo run -p penumbra_vmm_firecracker --example microvm_image -- \
    --kernel ~/vk/bzImage --agent ~/vk/penumbra_guest_agent --out ~/vk/store
cargo run -p penumbrad -- --microvm-demo --no-lockdown \
    --vfkit-bin ~/vk/vfkit --vm-images ~/vk/store
```

## Tests

`tests/fake_vfkit.rs` runs the driver against a stand-in script, on any Unix. `tests/vfkit_vm.rs`
boots real VMs on a Mac, and passes as skipped without these variables. `PENUMBRA_VFKIT_DIR`
holds `vfkit` and the kernel under the name `vmlinux`:

```sh
PENUMBRA_VFKIT_DIR=~/vk-test PENUMBRA_GUEST_AGENT=~/vk/penumbra_guest_agent \
    cargo test -p penumbra_vmm_vfkit -- --test-threads=1
```
