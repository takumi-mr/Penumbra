//! Interop with the real `git` binary: a pack we write must pass `git fsck --strict`, and a
//! delta-compressed pack that `git pack-objects` writes must read back to the same objects.
//!
//! These tests need `git` on `PATH` and skip themselves when it is missing.

use penumbra_git::object::{
    CommitData, ObjectKind, RawObject, Signature, TreeEntry, encode_tree, mode,
};
use penumbra_git::pack::{read_pack, write_pack};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A fresh directory under the target directory (not the system temp directory).
fn scratch(name: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
        .args(["-c", "core.autocrlf=false", "-c", "gc.auto=0"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git output is UTF-8")
}

fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().expect("git output");
    writer.join().expect("writer thread");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn sig(time: i64) -> Signature {
    Signature {
        name: "T".into(),
        email: "t@example.com".into(),
        time,
        zone: "+0000".into(),
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns the git binary")]
fn a_pack_we_write_passes_git_fsck() {
    if !git_available() {
        eprintln!("git is not installed; skipping");
        return;
    }
    // Names that exercise Git's tree ordering: a.txt < a/ < a0, and a nested directory.
    let blob = |data: &[u8]| RawObject::new(ObjectKind::Blob, data.to_vec());
    let (readme, a_txt, a_b, a0) = (blob(b"# hi\n"), blob(b"x"), blob(b"y"), blob(b"z"));
    let entry = |mode, name: &str, id| TreeEntry {
        mode,
        name: name.as_bytes().to_vec(),
        id,
    };
    let sub = RawObject::new(
        ObjectKind::Tree,
        encode_tree(&[entry(mode::FILE, "b.txt", a_b.id())]),
    );
    let root = RawObject::new(
        ObjectKind::Tree,
        encode_tree(&[
            entry(mode::FILE, "a0", a0.id()),
            entry(mode::TREE, "a", sub.id()),
            entry(mode::FILE, "a.txt", a_txt.id()),
            entry(mode::FILE, "README.md", readme.id()),
        ]),
    );
    let first = CommitData {
        tree: root.id(),
        parents: vec![],
        author: sig(1_700_000_000),
        committer: sig(1_700_000_000),
        message: b"first\n".to_vec(),
    }
    .to_object();
    let second = CommitData {
        tree: root.id(),
        parents: vec![first.id()],
        author: sig(1_700_000_100),
        committer: sig(1_700_000_100),
        message: b"second\n\nTrailer: value\n".to_vec(),
    }
    .to_object();
    let objects = vec![readme, a_txt, a_b, a0, sub, root, first, second.clone()];
    let pack = write_pack(&objects).expect("write pack");

    let dir = scratch("export");
    git(&dir, &["init", "-q", "."]);
    git_stdin(&dir, &["unpack-objects", "-q", "--strict"], &pack);
    git(
        &dir,
        &["update-ref", "refs/heads/main", &second.id().to_hex()],
    );
    git(&dir, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(git(&dir, &["rev-list", "--count", "main"]).trim(), "2");
    assert_eq!(
        git(&dir, &["ls-tree", "--name-only", "main"])
            .lines()
            .collect::<Vec<_>>(),
        ["README.md", "a.txt", "a", "a0"]
    );
    // `index-pack` is the other consumer of a pack: it must accept the bytes and the checksum.
    git_stdin(&dir, &["index-pack", "--stdin", "--strict"], &pack);
}

#[test]
#[cfg_attr(miri, ignore = "spawns the git binary")]
fn a_delta_compressed_pack_from_git_reads_back_to_the_same_objects() {
    if !git_available() {
        eprintln!("git is not installed; skipping");
        return;
    }
    let dir = scratch("import");
    git(&dir, &["init", "-q", "."]);
    // Many similar versions of a large file, so `repack` stores most of them as deltas.
    let mut lines: Vec<String> = (0..2000)
        .map(|i| format!("line {i} of the file\n"))
        .collect();
    for version in 0..6 {
        lines[version * 300] = format!("edited in version {version}\n");
        std::fs::write(dir.join("big.txt"), lines.concat()).expect("write file");
        std::fs::create_dir_all(dir.join("sub")).expect("mkdir");
        std::fs::write(dir.join("sub/n.txt"), format!("{version}\n")).expect("write file");
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", &format!("v{version}")]);
    }
    git(&dir, &["repack", "-adf", "-q", "--depth=50", "--window=50"]);

    let ids = git(&dir, &["rev-list", "--objects", "HEAD"]);
    let wanted: std::collections::BTreeSet<String> = ids
        .lines()
        .map(|l| l.split(' ').next().expect("id").to_string())
        .collect();
    for flag in ["--delta-base-offset", "--no-delta-base-offset"] {
        let pack = git_stdin(
            &dir,
            &["pack-objects", "--stdout", flag],
            ids.lines()
                .map(|l| l.split(' ').next().expect("id"))
                .collect::<Vec<_>>()
                .join("\n")
                .as_bytes(),
        );
        let objects = read_pack(&pack, &|_| None).expect("read pack from git");
        let got: std::collections::BTreeSet<String> =
            objects.iter().map(|o| o.id().to_hex()).collect();
        assert_eq!(got, wanted, "{flag}: every object reads back to its id");
    }
}
