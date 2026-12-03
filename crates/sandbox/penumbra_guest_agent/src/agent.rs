use penumbra_guest_abi::workspace::{Baseline, LocalTree, TreeError, push, sync};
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

/// Runs each named tool in turn. Before each one the working copy is synced with the host, which
/// reads only what changed there; after each one the changes are pushed.
pub(crate) fn run() -> Result<(), String> {
    let mut tools: Vec<String> = std::env::args().skip(1).collect();
    if tools.is_empty() {
        tools.push("noop".into());
    }
    std::fs::create_dir_all(WORK_DIR).map_err(|e| fail("create /work")(&e))?;

    let stream = VsockStream::connect_with_cid_port(VMADDR_CID_HOST, HOST_PORT)
        .map_err(|e| fail("connect to the host")(&e))?;
    let mut sdk = GuestSdk::new(StreamTransport::new(stream));
    let mut tree = FsTree {
        root: PathBuf::from(WORK_DIR),
    };
    let mut baseline = Baseline::empty("");

    for tool in &tools {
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

/// Restarts the VM, which the host sees as the guest halting cleanly.
pub(crate) fn restart() -> ! {
    rustix::fs::sync();
    let _ = rustix::system::reboot(rustix::system::RebootCommand::Restart);
    // If the restart is refused, leave init: the guest panics and the host reports a failure.
    std::process::exit(1);
}
