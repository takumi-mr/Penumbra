//! Firecracker against real guests (ADR-0067). Linux with `/dev/kvm` only.
//!
//! These tests need a Firecracker binary, a guest kernel and a root disk with Python 3 in it
//! (the Firecracker CI Ubuntu image works). Point `PENUMBRA_FIRECRACKER_DIR` at a directory with:
//!
//! - `firecracker`: the executable
//! - `vmlinux`: the guest kernel
//! - `rootfs.squashfs`: the root disk
//!
//! Without the variable the tests print a note and pass, so ordinary CI is unaffected.

#![cfg(unix)]

use penumbra_microvm::conformance::{self, GuestFixture, GuestProgram};
use penumbra_vmm_firecracker::{FirecrackerConfig, FirecrackerFactory};
use std::path::PathBuf;
use std::sync::Arc;

const ENV: &str = "PENUMBRA_FIRECRACKER_DIR";

/// Boot arguments that run `program` as Python code in the guest's init.
fn boot_args(program: &GuestProgram) -> String {
    let halt = "import os,ctypes;os.sync();ctypes.CDLL(None).reboot(0x1234567)";
    let code = match program {
        GuestProgram::PrintAndHalt(text) => format!("print('{text}',flush=True);{halt}"),
        GuestProgram::Sleep => "import time;time.sleep(600)".to_string(),
        GuestProgram::Crash => "raise SystemExit(1)".to_string(),
        GuestProgram::VsockEcho { port, payload } => format!(
            "import socket;s=socket.socket(socket.AF_VSOCK,socket.SOCK_STREAM);\
             s.connect((2,{port}));s.sendall(b'{payload}');d=s.recv({len});\
             print('ECHO:'+d.decode(),flush=True);{halt}",
            len = payload.len()
        ),
    };
    format!(
        "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/usr/bin/python3 -- -c \"{code}\""
    )
}

fn setup() -> Option<(FirecrackerFactory, GuestFixture)> {
    let Some(dir) = std::env::var_os(ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {ENV} to run the Firecracker tests");
        return None;
    };
    let factory = FirecrackerFactory::new(FirecrackerConfig {
        binary: dir.join("firecracker"),
        work_root: std::env::temp_dir(),
    });
    let fixture = GuestFixture {
        kernel: dir.join("vmlinux"),
        rootfs: dir.join("rootfs.squashfs"),
        boot_args: Arc::new(boot_args),
    };
    Some((factory, fixture))
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn firecracker_passes_the_vmm_conformance_suite() {
    let Some((factory, fixture)) = setup() else {
        return;
    };
    if let Err(e) = conformance::run_all(&factory, &fixture).await {
        panic!("conformance failure: {e}");
    }
}
