use penumbra_guest_abi::workspace::{LocalTree, TreeError, pull, push};
use penumbra_guest_abi::{GuestSdk, StreamTransport};
use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use vsock::{VMADDR_CID_HOST, VsockStream};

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
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) -> Result<(), TreeError> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| TreeError(format!("{}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| TreeError(e.to_string()))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| TreeError(e.to_string()))?;
            if kind.is_dir() {
                Self::walk(&path, root, out)?;
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| TreeError(e.to_string()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let content = std::fs::read_to_string(&path)
                    .map_err(|e| TreeError(format!("{}: {e}", path.display())))?;
                out.insert(rel, content);
            }
        }
        Ok(())
    }
}

impl LocalTree for FsTree {
    fn list(&self) -> Result<BTreeMap<String, String>, TreeError> {
        let mut out = BTreeMap::new();
        Self::walk(&self.root, &self.root, &mut out)?;
        Ok(out)
    }

    fn write(&mut self, path: &str, content: &str) -> Result<(), TreeError> {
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
    match name {
        // Leaves the files as they are: a push must then send nothing.
        "noop" => Ok(()),
        // Upper-cases `.txt` files, deletes `.tmp` files, and writes an index of the rest.
        "uppercase" => {
            let files = tree.list().map_err(|e| e.to_string())?;
            let mut kept = Vec::new();
            for (path, content) in &files {
                if has_extension(path, "tmp") {
                    tree.remove(path).map_err(|e| e.to_string())?;
                    continue;
                }
                if has_extension(path, "txt") {
                    tree.write(path, &content.to_uppercase())
                        .map_err(|e| e.to_string())?;
                }
                kept.push(path.clone());
            }
            tree.write("INDEX.md", &format!("{}\n", kept.join("\n")))
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

pub(crate) fn run() -> Result<(), String> {
    let tool = std::env::args().nth(1).unwrap_or_else(|| "noop".into());
    std::fs::create_dir_all(WORK_DIR).map_err(|e| fail("create /work")(&e))?;

    let stream = VsockStream::connect_with_cid_port(VMADDR_CID_HOST, HOST_PORT)
        .map_err(|e| fail("connect to the host")(&e))?;
    let mut sdk = GuestSdk::new(StreamTransport::new(stream));
    let mut tree = FsTree {
        root: PathBuf::from(WORK_DIR),
    };

    let baseline = pull(&mut sdk, &mut tree, "").map_err(|e| fail("pull")(&e))?;
    println!("PULL files={}", baseline.len());
    run_tool(&tool, &mut tree)?;
    let report = push(&mut sdk, &tree, &baseline).map_err(|e| fail("push")(&e))?;
    println!(
        "PUSH created={} updated={} deleted={} rejected={}",
        report.created.len(),
        report.updated.len(),
        report.deleted.len(),
        report.rejected.len()
    );
    for r in &report.rejected {
        println!("REJECTED {} code={} {}", r.path, r.code, r.message);
    }
    if report.is_clean() {
        Ok(())
    } else {
        Err("the host rejected some files".into())
    }
}

/// Restarts the VM, which the host sees as the guest halting cleanly.
pub(crate) fn restart() -> ! {
    rustix::fs::sync();
    let _ = rustix::system::reboot(rustix::system::RebootCommand::Restart);
    // If the restart is refused, leave init: the guest panics and the host reports a failure.
    std::process::exit(1);
}
