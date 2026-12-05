//! `HostDirectoryStorage`（ADR-0049）の境界テスト。
//! 許可ディレクトリの外・シンボリックリンク経由の脱出・不正パスを拒否し、正常な読み書きができることを確かめる。
//! 実ファイルシステムを使うため Miri では実行しない。

use penumbra_capability::storage::{ImageStorage, TreeStorage};
use penumbra_hal::storage::{HostDirectoryStorage, HostImageStorage};
use std::path::{Path, PathBuf};

/// テスト終了時に削除される一時ディレクトリ。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("penumbra-hal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(std::fs::canonicalize(&dir).expect("canonicalize temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn root(&self) -> String {
        self.0.to_string_lossy().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn never() -> bool {
    false
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn loads_and_flushes_inside_the_granted_directory() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/a.txt"), "A\n").unwrap();
    std::fs::write(dir.path().join("bin.dat"), [0xff_u8, 0x00]).unwrap();
    let storage = HostDirectoryStorage::new(dir.path()).unwrap();

    let tree = storage.load_tree(&dir.root(), &never).unwrap();
    assert_eq!(
        tree.files,
        vec![
            ("bin.dat".into(), vec![0xff_u8, 0x00]),
            ("sub/a.txt".into(), b"A\n".to_vec()),
        ]
    );
    assert_eq!(tree.skipped, Vec::<String>::new());

    storage
        .flush_tree(
            &dir.root(),
            &[
                ("new/b.txt".into(), b"B\n".to_vec()),
                ("new/raw.bin".into(), vec![0x89, 0x50, 0x4e, 0x47, 0xff]),
            ],
            &["sub/a.txt".into()],
            &never,
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new/b.txt")).unwrap(),
        "B\n"
    );
    assert_eq!(
        std::fs::read(dir.path().join("new/raw.bin")).unwrap(),
        vec![0x89, 0x50, 0x4e, 0x47, 0xff]
    );
    assert!(!dir.path().join("sub/a.txt").exists());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn a_subdirectory_of_the_grant_can_be_used_as_a_root() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("project")).unwrap();
    std::fs::write(dir.path().join("project/x.txt"), "x").unwrap();
    let storage = HostDirectoryStorage::new(dir.path()).unwrap();

    let root = dir.path().join("project").to_string_lossy().to_string();
    let tree = storage.load_tree(&root, &never).unwrap();
    assert_eq!(tree.files, vec![("x.txt".into(), b"x".to_vec())]);
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn roots_outside_the_grant_or_relative_are_rejected() {
    let granted = TempDir::new();
    let other = TempDir::new();
    std::fs::write(other.path().join("secret.txt"), "s").unwrap();
    let storage = HostDirectoryStorage::new(granted.path()).unwrap();

    let err = storage.load_tree(&other.root(), &never).unwrap_err();
    assert!(err.contains("outside the granted"), "{err}");
    let err = storage
        .flush_tree(
            &other.root(),
            &[("p.txt".into(), b"p".to_vec())],
            &[],
            &never,
        )
        .unwrap_err();
    assert!(err.contains("outside the granted"), "{err}");
    assert!(!other.path().join("p.txt").exists());

    // `..` で許可ディレクトリの外へ出るルートも、実体パスで判定して拒否する
    let dotdot = granted
        .path()
        .join("..")
        .join(other.path().file_name().unwrap());
    let err = storage
        .load_tree(&dotdot.to_string_lossy(), &never)
        .unwrap_err();
    assert!(err.contains("outside the granted"), "{err}");

    let err = storage.load_tree("relative/dir", &never).unwrap_err();
    assert!(err.contains("absolute"), "{err}");
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn a_symlinked_root_pointing_outside_the_grant_is_rejected() {
    let granted = TempDir::new();
    let outside = TempDir::new();
    let link = granted.path().join("escape");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(outside.path(), &link).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(outside.path(), &link).is_ok();
    if !linked {
        eprintln!("skipping: symlinks are not permitted here");
        return;
    }
    let storage = HostDirectoryStorage::new(granted.path()).unwrap();

    let err = storage
        .flush_tree(
            &link.to_string_lossy(),
            &[("pwned.txt".into(), b"x".to_vec())],
            &[],
            &never,
        )
        .unwrap_err();
    assert!(err.contains("outside the granted"), "{err}");
    assert!(!outside.path().join("pwned.txt").exists());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn an_invalid_path_aborts_the_whole_flush() {
    let dir = TempDir::new();
    let storage = HostDirectoryStorage::new(dir.path()).unwrap();

    let err = storage
        .flush_tree(
            &dir.root(),
            &[
                ("ok.txt".into(), b"ok".to_vec()),
                ("../escape.txt".into(), b"x".to_vec()),
            ],
            &[],
            &never,
        )
        .unwrap_err();
    assert!(err.contains(".."), "{err}");
    // 先に全パスを検証するため、正しいパスも書かれない
    assert!(!dir.path().join("ok.txt").exists());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn a_cancelled_operation_stops() {
    let dir = TempDir::new();
    let storage = HostDirectoryStorage::new(dir.path()).unwrap();
    let err = storage.load_tree(&dir.root(), &|| true).unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn granting_a_missing_directory_fails() {
    let dir = TempDir::new();
    assert!(HostDirectoryStorage::new(dir.path().join("missing")).is_err());
    std::fs::write(dir.path().join("file"), "f").unwrap();
    assert!(HostDirectoryStorage::new(dir.path().join("file")).is_err());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn an_image_store_reads_plain_files_piece_by_piece() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("disk.img"), b"0123456789").unwrap();
    let images = HostImageStorage::new(dir.path()).unwrap();

    let file = images.open_image("disk.img").unwrap();
    assert_eq!(file.size(), 10);
    let mut buf = [0_u8; 4];
    file.read_at(6, &mut buf).unwrap();
    assert_eq!(&buf, b"6789");
    file.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"0123");
    assert!(file.read_at(7, &mut buf).is_err());
    assert!(file.read_at(u64::MAX, &mut buf).is_err());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn an_image_store_opens_nothing_outside_its_directory() {
    let dir = TempDir::new();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub").join("inner"), "x").unwrap();
    let images = HostImageStorage::new(dir.path()).unwrap();
    for name in [
        "",
        "..",
        "sub",
        "sub/inner",
        "sub\\inner",
        "/etc/passwd",
        "missing",
    ] {
        assert!(images.open_image(name).is_err(), "{name}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            dir.path().join("sub").join("inner"),
            dir.path().join("link"),
        )
        .unwrap();
        assert!(images.open_image("link").is_err());
    }
    assert!(HostImageStorage::new(dir.path().join("missing")).is_err());
}
