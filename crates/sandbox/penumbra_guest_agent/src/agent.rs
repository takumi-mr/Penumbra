use penumbra_guest_abi::workspace::{Baseline, LocalTree, TreeError, push, sync};
use penumbra_guest_abi::{GuestSdk, StreamTransport};
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use rustix::time::{ClockId, Timespec, clock_settime};
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use vsock::{VMADDR_CID_HOST, VsockStream};

/// Where the host is and what to run.
pub(crate) struct Options {
    /// A device that carries the guest ABI (the emulator tier), instead of `virtio-vsock`.
    pub(crate) channel: Option<PathBuf>,
    /// A device that serves the host's clock (the emulator tier, ADR-0103).
    pub(crate) clock: Option<PathBuf>,
    /// Power the machine off when done, instead of restarting it: some VMMs only stop then
    /// (vfkit, ADR-0099).
    pub(crate) power_off: bool,
    tools: Vec<String>,
}

impl Options {
    pub(crate) fn from_args(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut channel = None;
        let mut clock = None;
        let mut power_off = false;
        let mut tools = Vec::new();
        while let Some(arg) = args.next() {
            if arg == "--channel" {
                channel = Some(PathBuf::from(args.next().ok_or("--channel needs a path")?));
            } else if arg == "--clock" {
                clock = Some(PathBuf::from(args.next().ok_or("--clock needs a path")?));
            } else if arg == "--poweroff" {
                power_off = true;
            } else {
                tools.push(arg);
            }
        }
        if tools.is_empty() {
            tools.push("noop".into());
        }
        Ok(Self {
            channel,
            clock,
            power_off,
            tools,
        })
    }
}

/// Opens the channel device as a transparent byte stream: no echo, no line editing, no newline
/// translation.
fn open_channel(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| fail("open the channel")(&e))?;
    let mut mode = tcgetattr(&file).map_err(|e| fail("read the channel's mode")(&e))?;
    mode.make_raw();
    tcsetattr(&file, OptionalActions::Now, &mode)
        .map_err(|e| fail("set the channel to raw mode")(&e))?;
    Ok(file)
}

/// Sets the guest's clock to the host's, asking the clock console for it
/// (`emulators/tinyemu/penumbra_clock.c`).
fn set_clock(device: &Path) -> Result<(), String> {
    let mut console = open_channel(device)?;
    console
        .write_all(&[1])
        .map_err(|e| fail("ask for the time")(&e))?;
    let mut reply = [0_u8; 8];
    console
        .read_exact(&mut reply)
        .map_err(|e| fail("read the time")(&e))?;
    let now_ms = u64::from_le_bytes(reply);
    let now = Timespec {
        tv_sec: i64::try_from(now_ms / 1000).map_err(|e| fail("read the time")(&e))?,
        tv_nsec: i64::from(u32::try_from(now_ms % 1000).unwrap_or(0)) * 1_000_000,
    };
    clock_settime(ClockId::Realtime, now).map_err(|e| fail("set the clock")(&e))
}

/// The host serves the guest ABI on this vsock port (`penumbra_microvm::GUEST_ABI_PORT`).
const HOST_PORT: u32 = 1024;
const WORK_DIR: &str = "/work";

fn fail(context: &str) -> impl FnOnce(&dyn Display) -> String + '_ {
    move |e| format!("{context}: {e}")
}

/// The working copy on the guest's own file system.
struct FsTree {
    root: PathBuf,
}

impl FsTree {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, u64>) -> Result<(), TreeError> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| TreeError(format!("{}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| TreeError(e.to_string()))?;
            let path = entry.path();
            // Symbolic links and special files are not part of the working copy.
            let kind = entry.file_type().map_err(|e| TreeError(e.to_string()))?;
            if kind.is_dir() {
                Self::walk(&path, root, out)?;
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| TreeError(e.to_string()))?
                    .to_str()
                    .ok_or_else(|| TreeError(format!("{}: the name is not UTF-8", path.display())))?
                    .to_string();
                let size = entry
                    .metadata()
                    .map_err(|e| TreeError(format!("{}: {e}", path.display())))?
                    .len();
                out.insert(rel, size);
            }
        }
        Ok(())
    }
}

impl LocalTree for FsTree {
    fn list(&self) -> Result<BTreeMap<String, u64>, TreeError> {
        let mut out = BTreeMap::new();
        Self::walk(&self.root, &self.root, &mut out)?;
        Ok(out)
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, TreeError> {
        let full = self.root.join(path);
        std::fs::read(&full).map_err(|e| TreeError(format!("{}: {e}", full.display())))
    }

    fn write(&mut self, path: &str, content: &[u8]) -> Result<(), TreeError> {
        let full = self.root.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| TreeError(format!("{}: {e}", parent.display())))?;
        }
        std::fs::write(&full, content).map_err(|e| TreeError(format!("{}: {e}", full.display())))
    }

    fn remove(&mut self, path: &str) -> Result<(), TreeError> {
        let full = self.root.join(path);
        std::fs::remove_file(&full).map_err(|e| TreeError(format!("{}: {e}", full.display())))
    }
}

fn has_extension(path: &str, extension: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// The tools this agent can run on the working copy.
fn run_tool(name: &str, tree: &mut FsTree) -> Result<(), String> {
    let err = |e: TreeError| e.to_string();
    match name {
        // Leaves the files as they are: a push must then send nothing.
        "noop" => Ok(()),
        // Upper-cases `.txt` files, deletes `.tmp` files, and writes an index of the rest.
        "uppercase" => {
            let files = tree.list().map_err(err)?;
            let mut kept = Vec::new();
            for path in files.keys() {
                if has_extension(path, "tmp") {
                    tree.remove(path).map_err(err)?;
                    continue;
                }
                if has_extension(path, "txt") {
                    let content = tree.read(path).map_err(err)?;
                    if let Ok(text) = String::from_utf8(content) {
                        tree.write(path, text.to_uppercase().as_bytes())
                            .map_err(err)?;
                    }
                }
                kept.push(path.clone());
            }
            tree.write("INDEX.md", format!("{}\n", kept.join("\n")).as_bytes())
                .map_err(err)
        }
        // Reverses the bytes of every `.bin` file, and writes `bytes.bin` with every byte value,
        // which is not UTF-8: exercises the binary path both ways.
        "binary" => {
            let files = tree.list().map_err(err)?;
            for path in files.keys().filter(|p| has_extension(p, "bin")) {
                let mut content = tree.read(path).map_err(err)?;
                content.reverse();
                tree.write(path, &content).map_err(err)?;
            }
            let all: Vec<u8> = (0..=255).collect();
            tree.write("bytes.bin", &all).map_err(err)
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

/// Connects to the host and runs the tools.
pub(crate) fn run(options: &Options) -> Result<(), String> {
    std::fs::create_dir_all(WORK_DIR).map_err(|e| fail("create /work")(&e))?;
    // A first sync knows nothing about files that are already there, and would push them.
    if std::fs::read_dir(WORK_DIR)
        .map_err(|e| fail("read /work")(&e))?
        .next()
        .is_some()
    {
        return Err(format!("the working copy {WORK_DIR} is not empty"));
    }
    if let Some(path) = &options.clock {
        set_clock(path)?;
    }
    if let Some(path) = &options.channel {
        run_tools(open_channel(path)?, &options.tools)
    } else {
        let stream = VsockStream::connect_with_cid_port(VMADDR_CID_HOST, HOST_PORT)
            .map_err(|e| fail("connect to the host")(&e))?;
        run_tools(stream, &options.tools)
    }
}

/// Runs each named tool in turn. Before each one the working copy is synced with the host, which
/// reads only what changed there; after each one the changes are pushed.
fn run_tools(stream: impl Read + Write, tools: &[String]) -> Result<(), String> {
    let mut sdk = GuestSdk::new(StreamTransport::new(stream));
    let mut tree = FsTree {
        root: PathBuf::from(WORK_DIR),
    };
    let mut baseline = Baseline::empty("");

    for tool in tools {
        let synced = sync(&mut sdk, &mut tree, &mut baseline).map_err(|e| fail("sync")(&e))?;
        println!(
            "SYNC files={} fetched={} removed={} kept_local={}",
            baseline.len(),
            synced.fetched.len(),
            synced.removed.len(),
            synced.kept_local.len()
        );
        run_tool(tool, &mut tree)?;
        let report = push(&mut sdk, &tree, &mut baseline).map_err(|e| fail("push")(&e))?;
        println!(
            "PUSH tool={tool} created={} updated={} deleted={} rejected={}",
            report.created.len(),
            report.updated.len(),
            report.deleted.len(),
            report.rejected.len()
        );
        for r in &report.rejected {
            println!("REJECTED {} code={} {}", r.path, r.code, r.message);
        }
        if !report.is_clean() {
            return Err("the host rejected some files".into());
        }
    }
    Ok(())
}

/// Restarts the VM, or powers it off, which the host sees as the guest halting cleanly.
pub(crate) fn stop_machine(power_off: bool) -> ! {
    rustix::fs::sync();
    let command = if power_off {
        rustix::system::RebootCommand::PowerOff
    } else {
        rustix::system::RebootCommand::Restart
    };
    let _ = rustix::system::reboot(command);
    // If it is refused, leave init: the guest panics and the host reports a failure.
    std::process::exit(1);
}
