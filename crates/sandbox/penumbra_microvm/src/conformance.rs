//! The conformance suite every [`VmmFactory`] must pass (ADR-0067).
//!
//! This is what makes a VMM replaceable: the external Firecracker process and a future in-process,
//! pure-safe-Rust VMM are held to the same behaviour here, not to each other's implementation.
//!
//! The suite boots real guests. The caller supplies a [`GuestFixture`]: a kernel and root disk,
//! and a function that turns a [`GuestProgram`] into the boot arguments that make the guest run
//! it. (How a program is expressed on a kernel command line is a property of the guest image,
//! not of the VMM.)

use crate::vmm::{DiskSpec, VmConfig, VmExit, VmmError, VmmFactory};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const BOOT_TIMEOUT: Duration = Duration::from_secs(60);

/// What the guest should do once it boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestProgram {
    /// Print the text on the serial console, then shut down.
    PrintAndHalt(String),
    /// Run until stopped.
    Sleep,
    /// Fail at once, so that the guest's init exits and the guest kernel panics.
    Crash,
    /// Connect to the host on `port`, send `payload`, read the same number of bytes back, print
    /// `ECHO:` and what came back on the console, then shut down.
    VsockEcho { port: u32, payload: String },
}

/// Turns a program into kernel boot arguments for this guest image.
pub type BootArgsFn = Arc<dyn Fn(&GuestProgram) -> String + Send + Sync>;

/// A guest image the suite can boot.
#[derive(Clone)]
pub struct GuestFixture {
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub boot_args: BootArgsFn,
}

impl std::fmt::Debug for GuestFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFixture")
            .field("kernel", &self.kernel)
            .field("rootfs", &self.rootfs)
            .finish_non_exhaustive()
    }
}

impl GuestFixture {
    /// A one-vCPU configuration that runs `program`.
    #[must_use]
    pub fn config(&self, program: &GuestProgram) -> VmConfig {
        VmConfig {
            vcpus: 1,
            memory_mib: 256,
            kernel: self.kernel.clone(),
            boot_args: (self.boot_args)(program),
            initrd: None,
            root_disk: Some(DiskSpec {
                id: "rootfs".into(),
                path: self.rootfs.clone(),
                read_only: true,
            }),
            extra_disks: Vec::new(),
            vsock: true,
        }
    }
}

type Check = Result<(), String>;

fn ensure(condition: bool, what: &str) -> Check {
    if condition {
        Ok(())
    } else {
        Err(what.to_string())
    }
}

fn err<E: std::fmt::Display>(context: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{context}: {e}")
}

/// Runs every check, stopping at the first failure. The error names the check.
///
/// # Errors
/// A description of the first violated requirement.
pub async fn run_all(factory: &dyn VmmFactory, fixture: &GuestFixture) -> Check {
    halts_and_logs(factory, fixture)
        .await
        .map_err(|e| format!("halts_and_logs: {e}"))?;
    kill_stops_a_running_guest(factory, fixture)
        .await
        .map_err(|e| format!("kill_stops_a_running_guest: {e}"))?;
    a_vm_starts_once_and_listens_before_start(factory, fixture)
        .await
        .map_err(|e| format!("a_vm_starts_once_and_listens_before_start: {e}"))?;
    bad_configurations_are_rejected(factory, fixture)
        .await
        .map_err(|e| format!("bad_configurations_are_rejected: {e}"))?;
    vsock_round_trip(factory, fixture)
        .await
        .map_err(|e| format!("vsock_round_trip: {e}"))?;
    a_crashed_guest_is_not_reported_as_halted(factory, fixture)
        .await
        .map_err(|e| format!("a_crashed_guest_is_not_reported_as_halted: {e}"))?;
    Ok(())
}

/// A guest that prints and shuts down: the output is captured and the exit is `Halted`.
///
/// # Errors
/// If the VMM does not boot the guest, capture its console, or report the exit.
pub async fn halts_and_logs(factory: &dyn VmmFactory, fixture: &GuestFixture) -> Check {
    let marker = "CONFORMANCE-HALT-OK";
    let mut vm = factory
        .create(fixture.config(&GuestProgram::PrintAndHalt(marker.into())))
        .await
        .map_err(err("create"))?;
    vm.start().await.map_err(err("start"))?;
    let console = vm.console();
    ensure(
        console.wait_for(marker, BOOT_TIMEOUT).await,
        &format!(
            "the console never showed the marker; it showed: {}",
            console.snapshot()
        ),
    )?;
    let exit = vm.wait_exit(BOOT_TIMEOUT).await.map_err(err("wait_exit"))?;
    ensure(
        exit == Some(VmExit::Halted),
        &format!("expected Halted, got {exit:?}"),
    )
}

/// `kill` stops a running guest, and is idempotent.
///
/// # Errors
/// If the guest is not running before the kill, or the exit is not `Killed`.
pub async fn kill_stops_a_running_guest(factory: &dyn VmmFactory, fixture: &GuestFixture) -> Check {
    let mut vm = factory
        .create(fixture.config(&GuestProgram::Sleep))
        .await
        .map_err(err("create"))?;
    vm.start().await.map_err(err("start"))?;
    let still = vm
        .wait_exit(Duration::from_millis(500))
        .await
        .map_err(err("wait_exit"))?;
    ensure(
        still.is_none(),
        &format!("the guest exited on its own: {still:?}"),
    )?;
    let exit = vm.kill().await.map_err(err("kill"))?;
    ensure(
        exit == VmExit::Killed,
        &format!("expected Killed, got {exit:?}"),
    )?;
    let after = vm
        .wait_exit(Duration::from_secs(5))
        .await
        .map_err(err("wait_exit"))?;
    ensure(
        after == Some(VmExit::Killed),
        &format!("after a kill, wait_exit gave {after:?}"),
    )?;
    let again = vm.kill().await.map_err(err("second kill"))?;
    ensure(
        again == VmExit::Killed,
        "a second kill must report the same exit",
    )
}

/// A VM starts once; vsock ports are opened before the start, not after.
///
/// # Errors
/// If a second start, or a listen after the start, is accepted.
pub async fn a_vm_starts_once_and_listens_before_start(
    factory: &dyn VmmFactory,
    fixture: &GuestFixture,
) -> Check {
    let mut vm = factory
        .create(fixture.config(&GuestProgram::Sleep))
        .await
        .map_err(err("create"))?;
    vm.start().await.map_err(err("start"))?;
    let second = vm.start().await;
    ensure(
        matches!(second, Err(VmmError::WrongState(_))),
        &format!("a second start must be WrongState, got {second:?}"),
    )?;
    let late = vm.listen_vsock(7000);
    ensure(
        matches!(late, Err(VmmError::WrongState(_))),
        &format!(
            "listen after start must be WrongState, got {:?}",
            late.map(|_| ())
        ),
    )?;
    vm.kill().await.map_err(err("kill"))?;
    let restart = vm.start().await;
    ensure(
        matches!(restart, Err(VmmError::WrongState(_))),
        "a stopped VM must not start again",
    )
}

/// Bad configurations fail at `create` with a typed error, not later and not by hanging.
///
/// # Errors
/// If a bad configuration is accepted.
pub async fn bad_configurations_are_rejected(
    factory: &dyn VmmFactory,
    fixture: &GuestFixture,
) -> Check {
    let good = fixture.config(&GuestProgram::Sleep);

    let mut missing_kernel = good.clone();
    missing_kernel.kernel = PathBuf::from("/definitely/not/a/kernel");
    ensure(
        factory.create(missing_kernel).await.is_err(),
        "a missing kernel must be rejected",
    )?;

    let mut missing_disk = good.clone();
    if let Some(disk) = missing_disk.root_disk.as_mut() {
        disk.path = PathBuf::from("/definitely/not/a/disk");
    }
    ensure(
        factory.create(missing_disk).await.is_err(),
        "a missing root disk must be rejected",
    )?;

    let mut no_cpus = good.clone();
    no_cpus.vcpus = 0;
    ensure(
        matches!(
            factory.create(no_cpus).await,
            Err(VmmError::InvalidConfig(_))
        ),
        "zero vCPUs must be InvalidConfig",
    )?;

    let mut duplicate = good.clone();
    duplicate.extra_disks.extend(good.root_disk.clone());
    ensure(
        matches!(
            factory.create(duplicate).await,
            Err(VmmError::InvalidConfig(_))
        ),
        "a duplicate disk id must be InvalidConfig",
    )?;

    let mut nothing_to_boot = good.clone();
    nothing_to_boot.root_disk = None;
    nothing_to_boot.initrd = None;
    ensure(
        matches!(
            factory.create(nothing_to_boot).await,
            Err(VmmError::InvalidConfig(_))
        ),
        "a VM with no root disk and no initrd must be InvalidConfig",
    )?;

    let mut missing_initrd = good.clone();
    missing_initrd.initrd = Some(PathBuf::from("/definitely/not/an/initrd"));
    ensure(
        factory.create(missing_initrd).await.is_err(),
        "a missing initrd must be rejected",
    )?;

    let mut no_vsock = good;
    no_vsock.vsock = false;
    let mut vm = factory
        .create(no_vsock)
        .await
        .map_err(err("create without vsock"))?;
    ensure(
        matches!(vm.listen_vsock(7000), Err(VmmError::InvalidConfig(_))),
        "listening on a VM without vsock must be InvalidConfig",
    )
}

/// A guest-initiated vsock connection reaches the host listener and carries bytes both ways.
///
/// # Errors
/// If the guest cannot reach the listener, or the bytes do not come back.
pub async fn vsock_round_trip(factory: &dyn VmmFactory, fixture: &GuestFixture) -> Check {
    let port = 5005;
    let payload = "penumbra-vsock-payload";
    let mut vm = factory
        .create(fixture.config(&GuestProgram::VsockEcho {
            port,
            payload: payload.into(),
        }))
        .await
        .map_err(err("create"))?;
    let mut listener = vm.listen_vsock(port).map_err(err("listen_vsock"))?;
    vm.start().await.map_err(err("start"))?;

    let expected = payload.len();
    let echoed = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let mut stream = listener
            .accept(BOOT_TIMEOUT)
            .map_err(|e| e.to_string())?
            .ok_or("the guest never connected")?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; expected];
        stream.read_exact(&mut buf).map_err(|e| e.to_string())?;
        stream.write_all(&buf).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        Ok(buf)
    })
    .await
    .map_err(err("host task"))??;
    ensure(
        echoed == payload.as_bytes(),
        "the host received different bytes than the guest sent",
    )?;

    let console = vm.console();
    let line = format!("ECHO:{payload}");
    ensure(
        console.wait_for(&line, BOOT_TIMEOUT).await,
        &format!(
            "the guest did not get the bytes back; console: {}",
            console.snapshot()
        ),
    )?;
    let exit = vm.wait_exit(BOOT_TIMEOUT).await.map_err(err("wait_exit"))?;
    ensure(
        exit == Some(VmExit::Halted),
        &format!("expected Halted, got {exit:?}"),
    )
}

/// A guest that crashes ends as `Failed`, not `Halted`: a crash must not look like a shutdown.
///
/// # Errors
/// If the exit is `Halted` or `Killed`, or the VM is still running.
pub async fn a_crashed_guest_is_not_reported_as_halted(
    factory: &dyn VmmFactory,
    fixture: &GuestFixture,
) -> Check {
    let mut vm = factory
        .create(fixture.config(&GuestProgram::Crash))
        .await
        .map_err(err("create"))?;
    vm.start().await.map_err(err("start"))?;
    let exit = vm.wait_exit(BOOT_TIMEOUT).await.map_err(err("wait_exit"))?;
    ensure(
        matches!(exit, Some(VmExit::Failed(_))),
        &format!("expected Failed for a crashed guest, got {exit:?}"),
    )
}
