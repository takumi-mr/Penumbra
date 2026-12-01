//! `penumbrad --sync-listen` / `--sync-connect`（ADR-0053）のエンドツーエンドテスト。
//!
//! ビルド済みの `penumbrad` をクラウドとエッジの 2 プロセスとして既定の封鎖下で起動し、
//! エッジがマウントしたディレクトリの内容がクラウドのレプリカへ届くこと、
//! エッジを再起動しても同じ身元で再接続して同期が続くことを確かめる。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "penumbra-it-sync-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(std::fs::canonicalize(&dir).expect("canonical"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn command(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penumbrad"));
    cmd.args(args)
        .env("RUST_LOG", "penumbrad=info,penumbra_sync=warn")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// `--sync-fingerprint` で身元を作り、フィンガープリントを返す。
fn fingerprint(identity: &Path) -> String {
    let out = command(&[
        "--sync-identity",
        identity.to_str().expect("utf-8 path"),
        "--sync-fingerprint",
    ])
    .output()
    .expect("run penumbrad");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fp = stdout
        .lines()
        .last()
        .expect("a fingerprint line")
        .trim()
        .to_string();
    assert_eq!(fp.len(), 64, "{stdout}");
    fp
}

/// 標準出力を 1 行ずつ読む子プロセス。終了時に kill する。
struct Node {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Node {
    fn spawn(args: &[&str]) -> Self {
        let mut child = command(args).spawn().expect("spawn penumbrad");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    /// `pred` を満たす行が出るまで待ち、その行を返す。既に読んだ行も対象にする
    /// （表示の順序はタスクの進み方で前後するため）。
    fn wait_for(&mut self, what: &str, pred: impl Fn(&str) -> bool) -> String {
        if let Some(line) = self.seen.iter().find(|l| pred(l)) {
            return line.clone();
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Ok(line) = self.lines.recv_timeout(left) {
                self.seen.push(line.clone());
                if pred(&line) {
                    return line;
                }
                continue;
            }
            let _ = self.child.kill();
            let stderr = self
                .child
                .stderr
                .take()
                .map(|mut e| {
                    let mut s = String::new();
                    let _ = std::io::Read::read_to_string(&mut e, &mut s);
                    s
                })
                .unwrap_or_default();
            panic!(
                "timed out waiting for {what}\n--- stdout ---\n{}\n--- stderr ---\n{stderr}",
                self.seen.join("\n")
            );
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn edge_and_cloud_processes_replicate_the_vfs_and_reconnect() {
    let dir = TempDir::new();
    let edge_id = dir.0.join("edge.id");
    let cloud_id = dir.0.join("cloud.id");
    let root = dir.0.join("workspace");
    std::fs::create_dir_all(root.join("src")).expect("workspace");
    std::fs::write(root.join("README.md"), "# replicated\n").expect("file");
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("file");

    let edge_fp = fingerprint(&edge_id);
    let cloud_fp = fingerprint(&cloud_id);
    // 2 回目は同じ身元を読み込む
    assert_eq!(fingerprint(&edge_id), edge_fp);

    let mut cloud = Node::spawn(&[
        "--sync-listen",
        "127.0.0.1:0",
        "--sync-identity",
        cloud_id.to_str().expect("utf-8"),
        "--sync-peer",
        &edge_fp,
    ]);
    let listening = cloud.wait_for("the cloud to listen", |l| l.contains("sync listening on "));
    let addr = listening.rsplit(' ').next().expect("address").to_string();

    let edge_args = [
        "--sync-connect",
        addr.as_str(),
        "--sync-identity",
        edge_id.to_str().expect("utf-8"),
        "--sync-peer",
        cloud_fp.as_str(),
        "--vfs-root",
        root.to_str().expect("utf-8"),
    ];
    let mut edge = Node::spawn(&edge_args);
    edge.wait_for("the edge to connect", |l| {
        l.contains("sync link Connected") && l.contains("sessions=1")
    });
    edge.wait_for("the edge to load the workspace", |l| l.contains("files=2"));
    cloud.wait_for("the replica to receive the files", |l| {
        l.contains("vfs revision=") && l.contains("files=2")
    });

    // エッジを止めて起動し直すと、同じ身元で再接続してスナップショットから同期し直す
    drop(edge);
    let mut edge = Node::spawn(&edge_args);
    edge.wait_for("the restarted edge to connect", |l| {
        l.contains("sync link Connected")
    });
    cloud.wait_for("the cloud to accept the restarted edge", |l| {
        l.contains("sync link Connected") && l.contains("sessions=2")
    });
}

#[test]
#[cfg_attr(miri, ignore = "spawns the penumbrad binary")]
fn sync_modes_require_an_identity_and_a_pinned_peer() {
    let dir = TempDir::new();
    let run = |args: &[&str]| {
        let out = command(args).output().expect("run penumbrad");
        assert!(!out.status.success(), "must fail: {args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let identity = dir.0.join("node.id");
    let identity = identity.to_str().expect("utf-8");

    assert!(run(&["--sync-listen", "127.0.0.1:0"]).contains("--sync-identity <file> is required"));
    assert!(
        run(&["--sync-listen", "127.0.0.1:0", "--sync-identity", identity])
            .contains("--sync-peer <fingerprint> is required")
    );
    assert!(
        run(&[
            "--sync-listen",
            "127.0.0.1:0",
            "--sync-identity",
            identity,
            "--sync-peer",
            "not-a-fingerprint"
        ])
        .contains("--sync-peer")
    );
    assert!(run(&["--sync-listen", "localhost:4433"]).contains("use an IP address and port"));
    assert!(
        run(&[
            "--sync-listen",
            "127.0.0.1:0",
            "--sync-connect",
            "127.0.0.1:1"
        ])
        .contains("use only one of")
    );
}
