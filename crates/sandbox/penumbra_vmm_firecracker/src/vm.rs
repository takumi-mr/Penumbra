use crate::api;
use crate::vsock::UnixVsockListener;
use penumbra_microvm::{ConsoleLog, Vm, VmExit, VmmError, VsockListener};
use penumbra_sandbox::BoxFuture;
use serde_json::{Value, json};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);

fn io(e: impl std::fmt::Display) -> VmmError {
    VmmError::Io(e.to_string())
}

/// How Firecracker's exit maps to a [`VmExit`].
///
/// Firecracker exits with status 0 when the guest restarts, and a guest kernel panic with
/// `panic=<seconds>` ends in a restart too. So a clean status alone cannot tell a shutdown from a
/// crash; the panic message on the console does.
fn classify_exit(status: std::process::ExitStatus, console: &ConsoleLog) -> VmExit {
    if !status.success() {
        VmExit::Failed(format!("firecracker exited with {status}"))
    } else if console.contains("Kernel panic - not syncing") {
        VmExit::Failed("the guest kernel panicked".into())
    } else {
        VmExit::Halted
    }
}

#[derive(Debug)]
enum State {
    Created,
    Running,
    Exited(VmExit),
}

/// One Firecracker process and its work directory. Dropping it kills the process and removes
/// the directory.
#[derive(Debug)]
pub(crate) struct FirecrackerVm {
    pub(crate) child: Child,
    pub(crate) dir: PathBuf,
    pub(crate) api_socket: PathBuf,
    /// The vsock base path, when the VM has a vsock device.
    pub(crate) vsock_path: Option<PathBuf>,
    pub(crate) console: ConsoleLog,
    state: State,
}

impl FirecrackerVm {
    pub(crate) fn new(
        child: Child,
        dir: PathBuf,
        api_socket: PathBuf,
        vsock_path: Option<PathBuf>,
        console: ConsoleLog,
    ) -> Self {
        Self {
            child,
            dir,
            api_socket,
            vsock_path,
            console,
            state: State::Created,
        }
    }

    /// One configuration call to the API socket.
    pub(crate) async fn configure(
        &self,
        method: &'static str,
        path: String,
        body: Value,
    ) -> Result<(), VmmError> {
        let socket = self.api_socket.clone();
        tokio::task::spawn_blocking(move || api::request(&socket, method, &path, Some(&body)))
            .await
            .map_err(io)?
    }

    fn mark_exited(&mut self, exit: VmExit) -> VmExit {
        self.state = State::Exited(exit.clone());
        exit
    }
}

impl Drop for FirecrackerVm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Vm for FirecrackerVm {
    fn console(&self) -> ConsoleLog {
        self.console.clone()
    }

    fn listen_vsock(&mut self, port: u32) -> Result<Box<dyn VsockListener>, VmmError> {
        if !matches!(self.state, State::Created) {
            return Err(VmmError::WrongState(
                "vsock ports are opened before the VM starts".into(),
            ));
        }
        let Some(base) = &self.vsock_path else {
            return Err(VmmError::InvalidConfig(
                "this VM has no vsock device".into(),
            ));
        };
        let mut path = base.clone().into_os_string();
        path.push(format!("_{port}"));
        let listener = UnixListener::bind(Path::new(&path)).map_err(io)?;
        listener.set_nonblocking(true).map_err(io)?;
        Ok(Box::new(UnixVsockListener { inner: listener }))
    }

    fn start(&mut self) -> BoxFuture<'_, Result<(), VmmError>> {
        Box::pin(async move {
            if !matches!(self.state, State::Created) {
                return Err(VmmError::WrongState(
                    "a VM starts once, and a stopped VM does not start again".into(),
                ));
            }
            self.configure(
                "PUT",
                "/actions".into(),
                json!({ "action_type": "InstanceStart" }),
            )
            .await?;
            self.state = State::Running;
            Ok(())
        })
    }

    fn wait_exit(&mut self, timeout: Duration) -> BoxFuture<'_, Result<Option<VmExit>, VmmError>> {
        Box::pin(async move {
            if matches!(self.state, State::Created) {
                return Err(VmmError::WrongState("the VM has not started".into()));
            }
            let deadline = Instant::now() + timeout;
            loop {
                if let State::Exited(exit) = &self.state {
                    return Ok(Some(exit.clone()));
                }
                match self.child.try_wait().map_err(io)? {
                    Some(status) => {
                        let exit = classify_exit(status, &self.console);
                        return Ok(Some(self.mark_exited(exit)));
                    }
                    None if Instant::now() >= deadline => return Ok(None),
                    None => tokio::time::sleep(POLL).await,
                }
            }
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, Result<VmExit, VmmError>> {
        Box::pin(async move {
            if let State::Exited(exit) = &self.state {
                return Ok(exit.clone());
            }
            // A kill after the process already ended on its own reports how it ended.
            if let Some(status) = self.child.try_wait().map_err(io)? {
                let exit = classify_exit(status, &self.console);
                return Ok(self.mark_exited(exit));
            }
            self.child.kill().map_err(io)?;
            self.child.wait().map_err(io)?;
            Ok(self.mark_exited(VmExit::Killed))
        })
    }
}
