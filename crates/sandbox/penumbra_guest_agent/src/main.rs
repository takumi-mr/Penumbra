//! A guest-side agent for microVMs (ADR-0068).
//!
//! It runs as the guest's init. It connects to the host over `virtio-vsock`, **pulls** the host's
//! VFS into a local working copy, runs a tool on the files, **pushes** the changes back through
//! the guest ABI, and restarts the VM. Every change reaches the host as its own checked call and
//! lands in a `ShadowBranch`; the agent holds no capability, only a connection.
//!
//! The tools are the arguments after `--` on the kernel command line, run in turn; before each one
//! the working copy is synced, reading only what changed on the host. These are small tools
//! for exercising the path end to end; real tools are ordinary programs run between a pull and a
//! push.

#[cfg(target_os = "linux")]
mod agent;

#[cfg(target_os = "linux")]
fn main() {
    match agent::run() {
        Ok(()) => agent::restart(),
        Err(e) => {
            // Exiting init makes the guest kernel panic, which the host reports as a failure.
            eprintln!("penumbra_guest_agent: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("penumbra_guest_agent runs only inside a Linux guest");
    std::process::exit(1);
}
