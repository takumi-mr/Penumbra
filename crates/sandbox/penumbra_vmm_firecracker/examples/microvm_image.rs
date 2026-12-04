//! Makes the image store for `penumbrad --microvm-demo` (ADR-0098): a directory with the guest
//! kernel as `vmlinux`, and `initrd.cpio` with the guest agent as `/init`.
//!
//! ```text
//! cargo run -p penumbra_vmm_firecracker --example microvm_image -- \
//!     --kernel <vmlinux> --agent <static penumbra_guest_agent> --out <directory>
//! ```

use penumbra_microvm::initramfs::initramfs;
use std::path::PathBuf;

const USAGE: &str = "usage: microvm_image --kernel <vmlinux> --agent <agent> --out <directory>";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let path = |flag: &str| {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| PathBuf::from(&pair[1]))
            .ok_or(USAGE)
    };
    let (kernel, agent, out) = (path("--kernel")?, path("--agent")?, path("--out")?);

    let program = std::fs::read(&agent).map_err(|e| format!("{}: {e}", agent.display()))?;
    let archive = initramfs(&program).ok_or("the agent is too large for an initramfs")?;
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    // A kernel from the Nix store is read-only, and so is a copy of it: replace, not overwrite.
    let _ = std::fs::remove_file(out.join("vmlinux"));
    std::fs::copy(&kernel, out.join("vmlinux"))
        .map_err(|e| format!("{}: {e}", kernel.display()))?;
    std::fs::write(out.join("initrd.cpio"), archive)?;
    println!(
        "image store written to {} (vmlinux, initrd.cpio)",
        out.display()
    );
    Ok(())
}
