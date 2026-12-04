//! The driver against a stand-in for vfkit (ADR-0099): its command line, console, exit mapping
//! and refusals. Real VMs are in `vfkit_vm.rs`.

#![cfg(unix)]

use penumbra_microvm::{DiskSpec, Vm, VmConfig, VmExit, VmmError, VmmFactory};
use penumbra_vmm_vfkit::{VfkitConfig, VfkitFactory};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(10);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pvk-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create");
        Self(path)
    }

    /// A configuration whose "kernel" tells the stand-in what to do.
    fn config(&self, mode: &str) -> VmConfig {
        let kernel = self.0.join("kernel");
        let initrd = self.0.join("initrd");
        std::fs::write(&kernel, format!("{mode}\n")).expect("kernel");
        std::fs::write(&initrd, "initrd").expect("initrd");
        VmConfig {
            vcpus: 2,
            memory_mib: 256,
            kernel,
            boot_args: "console=hvc0 panic=1 -- noop".into(),
            initrd: Some(initrd),
            root_disk: None,
            extra_disks: Vec::new(),
            vsock: true,
        }
    }

    fn factory(&self) -> VfkitFactory {
        VfkitFactory::new(VfkitConfig {
            binary: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-vfkit.sh"),
            work_root: self.0.join("w"),
        })
    }

    async fn vm(&self, mode: &str) -> Box<dyn Vm> {
        self.factory()
            .create(self.config(mode))
            .await
            .expect("create")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn the_command_line_names_the_kernel_the_console_and_each_port() {
    let dir = Dir::new();
    let mut vm = dir.vm("args").await;
    let _listener = vm.listen_vsock(1024).expect("listen");
    vm.start().await.expect("start");
    assert_eq!(
        vm.wait_exit(LONG).await.expect("wait"),
        Some(VmExit::Halted)
    );
    let args = vm.console().snapshot();
    let lines: Vec<&str> = args.lines().collect();
    assert_eq!(&lines[..4], ["--cpus", "2", "--memory", "256"]);
    assert!(
        lines.iter().any(|l| l.starts_with("linux,kernel=")
            && l.ends_with(",cmdline=\"console=hvc0 panic=1 -- noop\"")),
        "{args}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("virtio-vsock,port=1024,socketURL=")
                && l.ends_with("/v1024.sock,listen")),
        "{args}"
    );
    assert!(!args.contains("virtio-blk") && !args.contains("virtio-net"));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_power_off_halts_and_a_vmm_error_fails_with_its_message() {
    let dir = Dir::new();
    let mut vm = dir.vm("halt").await;
    vm.start().await.expect("start");
    assert_eq!(
        vm.wait_exit(LONG).await.expect("wait"),
        Some(VmExit::Halted)
    );
    assert!(vm.console().contains("bye"));

    let mut vm = dir.vm("fail").await;
    vm.start().await.expect("start");
    match vm.wait_exit(LONG).await.expect("wait") {
        Some(VmExit::Failed(why)) => assert!(why.contains("boom from the fake"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_panicked_guest_is_stopped_and_reported_as_failed() {
    let dir = Dir::new();
    let mut vm = dir.vm("panic").await;
    vm.start().await.expect("start");
    // The stand-in would keep running for 30 s, as a restarting guest does.
    let exit = vm.wait_exit(LONG).await.expect("wait");
    assert_eq!(
        exit,
        Some(VmExit::Failed("the guest kernel panicked".into()))
    );
    assert_eq!(Some(vm.kill().await.expect("kill")), exit);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn kill_stops_a_running_vm_and_is_idempotent() {
    let dir = Dir::new();
    let mut vm = dir.vm("run").await;
    vm.start().await.expect("start");
    assert_eq!(
        vm.wait_exit(Duration::from_millis(200))
            .await
            .expect("wait"),
        None
    );
    assert_eq!(vm.kill().await.expect("kill"), VmExit::Killed);
    assert_eq!(vm.kill().await.expect("again"), VmExit::Killed);
    assert!(matches!(vm.start().await, Err(VmmError::WrongState(_))));
    assert!(matches!(vm.listen_vsock(1), Err(VmmError::WrongState(_))));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn dropping_a_vm_removes_its_directory() {
    let dir = Dir::new();
    let mut vm = dir.vm("run").await;
    vm.start().await.expect("start");
    let work = dir.0.join("w");
    assert_eq!(std::fs::read_dir(&work).expect("work").count(), 1);
    drop(vm);
    assert_eq!(std::fs::read_dir(&work).expect("work").count(), 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "touches files")]
async fn disks_and_values_that_could_add_options_are_refused() {
    let dir = Dir::new();
    let factory = dir.factory();
    let base = dir.config("halt");

    let mut with_disk = base.clone();
    with_disk.root_disk = Some(DiskSpec {
        id: "rootfs".into(),
        path: base.kernel.clone(),
        read_only: true,
    });
    let mut comma = base.clone();
    comma.boot_args = "console=hvc0,x".into();
    let mut quote = base.clone();
    quote.boot_args = "console=hvc0\" x".into();
    let comma_dir = dir.0.join("a,b");
    std::fs::create_dir_all(&comma_dir).expect("create");
    std::fs::write(comma_dir.join("kernel"), "halt").expect("kernel");
    let mut comma_path = base.clone();
    comma_path.kernel = comma_dir.join("kernel");
    let mut no_initrd = base.clone();
    no_initrd.initrd = None;
    let mut no_cpu = base.clone();
    no_cpu.vcpus = 0;

    for bad in [with_disk, comma, quote, comma_path, no_initrd, no_cpu] {
        match factory.create(bad.clone()).await {
            Err(VmmError::InvalidConfig(_)) => {}
            other => panic!("{bad:?}: {other:?}"),
        }
    }

    let mut vm = factory
        .create(VmConfig {
            vsock: false,
            ..base
        })
        .await
        .expect("create");
    assert!(matches!(
        vm.listen_vsock(1024),
        Err(VmmError::InvalidConfig(_))
    ));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "touches files")]
async fn a_missing_binary_is_unavailable() {
    let dir = Dir::new();
    let factory = VfkitFactory::new(VfkitConfig {
        binary: dir.0.join("no-such-vfkit"),
        work_root: dir.0.join("w"),
    });
    assert!(matches!(
        factory.create(dir.config("halt")).await,
        Err(VmmError::Unavailable(_))
    ));
}
