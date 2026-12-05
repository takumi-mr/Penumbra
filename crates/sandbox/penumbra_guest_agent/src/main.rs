//! A guest-side agent (ADR-0068, ADR-0092).
//!
//! It connects to the host, **pulls** the host's VFS into a local working copy, runs a tool on the
//! files and **pushes** the changes back through the guest ABI. Every change reaches the host as
//! its own checked call and lands in a `ShadowBranch`; the agent holds no capability, only a
//! connection.
//!
//! - In a microVM it runs as the guest's init, connects over `virtio-vsock` and restarts the VM
//!   when it is done (with `--poweroff`, powers it off, for VMMs that need that). The tools are the arguments after `--` on the kernel command line.
//! - On the emulator tier it is an ordinary program, run as `penumbra_guest_agent --channel
//!   /dev/hvc1 <tool>...`; it exits with a status when it is done. With `--clock /dev/hvc2` it
//!   first sets the guest's clock to the host's (ADR-0103).
//!
//! The tools run in turn; before each one the working copy is synced, reading only what changed on
//! the host. These are small tools
//! for exercising the path end to end; real tools are ordinary programs run between a pull and a
//! push.

#[cfg(target_os = "linux")]
mod agent;

#[cfg(target_os = "linux")]
fn main() {
    let result = agent::Options::from_args(std::env::args().skip(1))
        .and_then(|options| agent::run(&options).map(|()| options));
    match result {
        // As init of a microVM, finishing means stopping the VM.
        Ok(options) if options.channel.is_none() => agent::stop_machine(options.power_off),
        Ok(_) => {}
        Err(e) => {
            // In a microVM, exiting init makes the guest kernel panic, which the host reports as
            // a failure.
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
