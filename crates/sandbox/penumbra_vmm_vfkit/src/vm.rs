use crate::factory::path_value;
use crate::vsock::UnixVsockListener;
use penumbra_microvm::{ConsoleLog, Vm, VmConfig, VmExit, VmmError, VsockListener};
use penumbra_sandbox::BoxFuture;
use std::fs::File;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
/// The longest Unix socket path the system accepts (macOS: `sun_path` of 104 bytes).
const MAX_SOCKET_PATH: usize = 103;
/// The guest's console is a file that vfkit writes without limit. A guest that fills it past
/// this size is stopped.
pub const CONSOLE_FILE_LIMIT: u64 = 64 * 1024 * 1024;
const PANIC: &str = "Kernel panic - not syncing";

fn io(e: impl std::fmt::Display) -> VmmError {
    VmmError::Io(e.to_string())
}

/// Copies what vfkit appends to the console file into the console log.
#[derive(Debug)]
struct Tail {
    stop: Arc<AtomicBool>,
    size: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Tail {
    fn start(path: PathBuf, log: ConsoleLog) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let size = Arc::new(AtomicU64::new(0));
        let thread = {
            let (stop, size) = (stop.clone(), size.clone());
            std::thread::spawn(move || {
                let mut file = None;
                let mut buf = [0u8; 4096];
                loop {
                    // Read the flag first, so that what was written before it is still copied.
                    let last = stop.load(Ordering::Acquire);
                    if file.is_none() {
                        file = File::open(&path).ok();
                    }
                    if let Some(open) = &mut file {
                        while let Ok(n @ 1..) = open.read(&mut buf) {
                            log.push(&buf[..n]);
                            let total = size.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                            if total > CONSOLE_FILE_LIMIT {
                                return;
                            }
                        }
                    }
                    if last {
                        return;
                    }
                    std::thread::sleep(POLL);
                }
            })
        };
        Self {
            stop,
            size,
            thread: Some(thread),
        }
    }

    fn over_limit(&self) -> bool {
        self.size.load(Ordering::Relaxed) > CONSOLE_FILE_LIMIT
    }

    /// Copies the rest of the file and ends the thread.
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
struct Process {
    child: Child,
    tail: Tail,
    /// What vfkit itself printed.
    vmm_log: ConsoleLog,
}

#[derive(Debug)]
enum State {
    Created,
    Running(Process),
    Exited(VmExit),
}

/// One vfkit VM and its work directory. Dropping it kills the process and removes the directory.
#[derive(Debug)]
pub(crate) struct VfkitVm {
    binary: PathBuf,
    config: VmConfig,
    dir: PathBuf,
    ports: Vec<(u32, PathBuf)>,
    console: ConsoleLog,
    state: State,
}

/// The end of what vfkit printed, for an error message.
fn tail_of(log: &ConsoleLog) -> String {
    let text = log.snapshot();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

/// vfkit exits with status 0 when the guest powers off. A panic is checked first: a guest that
/// panicked did not shut down, whatever happened to the process afterwards.
fn classify_exit(
    status: std::process::ExitStatus,
    console: &ConsoleLog,
    vmm_log: &ConsoleLog,
) -> VmExit {
    if console.contains(PANIC) {
        VmExit::Failed("the guest kernel panicked".into())
    } else if status.success() {
        VmExit::Halted
    } else {
        VmExit::Failed(format!("vfkit exited with {status}: {}", tail_of(vmm_log)))
    }
}

fn drain(mut source: impl Read + Send + 'static, log: ConsoleLog) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = source.read(&mut buf) {
            log.push(&buf[..n]);
        }
    });
}

fn stop(process: &mut Process) -> Result<std::process::ExitStatus, VmmError> {
    process.child.kill().map_err(io)?;
    let status = process.child.wait().map_err(io)?;
    process.tail.finish();
    Ok(status)
}

impl VfkitVm {
    pub(crate) fn new(binary: PathBuf, config: VmConfig, dir: PathBuf) -> Self {
        Self {
            binary,
            config,
            dir,
            ports: Vec::new(),
            console: ConsoleLog::new(),
            state: State::Created,
        }
    }

    fn command(&self, console_file: &Path) -> Result<Command, VmmError> {
        let kernel = path_value("kernel", &self.config.kernel)?;
        let initrd = self
            .config
            .initrd
            .as_deref()
            .ok_or_else(|| VmmError::InvalidConfig("a VM needs an initrd".into()))?;
        let initrd = path_value("initrd", initrd)?;
        let mut command = Command::new(&self.binary);
        command
            .arg("--cpus")
            .arg(self.config.vcpus.to_string())
            .arg("--memory")
            .arg(self.config.memory_mib.to_string())
            .arg("--bootloader")
            .arg(format!(
                "linux,kernel={kernel},initrd={initrd},cmdline=\"{}\"",
                self.config.boot_args
            ))
            .arg("--device")
            .arg(format!(
                "virtio-serial,logFilePath={}",
                path_value("console file", console_file)?
            ));
        for (port, socket) in &self.ports {
            command.arg("--device").arg(format!(
                "virtio-vsock,port={port},socketURL={},listen",
                path_value("socket", socket)?
            ));
        }
        // The VMM gets no environment: it needs nothing from the host's.
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    fn launch(&mut self) -> Result<(), VmmError> {
        let console_file = self.dir.join("console.log");
        let mut child = self
            .command(&console_file)?
            .spawn()
            .map_err(|e| VmmError::Launch(e.to_string()))?;
        let vmm_log = ConsoleLog::new();
        if let Some(out) = child.stdout.take() {
            drain(out, vmm_log.clone());
        }
        if let Some(err) = child.stderr.take() {
            drain(err, vmm_log.clone());
        }
        self.state = State::Running(Process {
            child,
            tail: Tail::start(console_file, self.console.clone()),
            vmm_log,
        });
        Ok(())
    }

    /// How the VM stopped, if it did. A guest that panicked or flooded its console is stopped
    /// here.
    fn poll_exit(&mut self) -> Result<Option<VmExit>, VmmError> {
        let console = self.console.clone();
        let process = match &mut self.state {
            State::Created => return Err(VmmError::WrongState("the VM has not started".into())),
            State::Exited(exit) => return Ok(Some(exit.clone())),
            State::Running(process) => process,
        };
        let exit = if let Some(status) = process.child.try_wait().map_err(io)? {
            process.tail.finish();
            classify_exit(status, &console, &process.vmm_log)
        } else if console.contains(PANIC) {
            stop(process)?;
            VmExit::Failed("the guest kernel panicked".into())
        } else if process.tail.over_limit() {
            stop(process)?;
            VmExit::Failed("the guest wrote too much to its console".into())
        } else {
            return Ok(None);
        };
        self.state = State::Exited(exit.clone());
        Ok(Some(exit))
    }
}

impl Drop for VfkitVm {
    fn drop(&mut self) {
        if let State::Running(process) = &mut self.state {
            let _ = stop(process);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Vm for VfkitVm {
    fn console(&self) -> ConsoleLog {
        self.console.clone()
    }

    fn listen_vsock(&mut self, port: u32) -> Result<Box<dyn VsockListener>, VmmError> {
        if !matches!(self.state, State::Created) {
            return Err(VmmError::WrongState(
                "vsock ports are opened before the VM starts".into(),
            ));
        }
        if !self.config.vsock {
            return Err(VmmError::InvalidConfig(
                "this VM has no vsock device".into(),
            ));
        }
        let path = self.dir.join(format!("v{port}.sock"));
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(VmmError::InvalidConfig(format!(
                "the socket path {} is longer than {MAX_SOCKET_PATH} bytes: use a shorter \
                 work directory",
                path.display()
            )));
        }
        let listener = UnixListener::bind(&path).map_err(io)?;
        listener.set_nonblocking(true).map_err(io)?;
        self.ports.push((port, path));
        Ok(Box::new(UnixVsockListener { inner: listener }))
    }

    fn start(&mut self) -> BoxFuture<'_, Result<(), VmmError>> {
        Box::pin(async move {
            if !matches!(self.state, State::Created) {
                return Err(VmmError::WrongState(
                    "a VM starts once, and a stopped VM does not start again".into(),
                ));
            }
            self.launch()
        })
    }

    fn wait_exit(&mut self, timeout: Duration) -> BoxFuture<'_, Result<Option<VmExit>, VmmError>> {
        Box::pin(async move {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(exit) = self.poll_exit()? {
                    return Ok(Some(exit));
                }
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(POLL).await;
            }
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, Result<VmExit, VmmError>> {
        Box::pin(async move {
            let exit = match &mut self.state {
                State::Exited(exit) => return Ok(exit.clone()),
                State::Created => VmExit::Killed,
                // A kill after the VM already stopped on its own reports how it stopped.
                State::Running(_) => {
                    if let Some(exit) = self.poll_exit()? {
                        return Ok(exit);
                    }
                    if let State::Running(process) = &mut self.state {
                        stop(process)?;
                    }
                    VmExit::Killed
                }
            };
            self.state = State::Exited(exit.clone());
            Ok(exit)
        })
    }
}
