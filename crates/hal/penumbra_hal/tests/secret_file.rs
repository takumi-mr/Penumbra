//! `penumbra_hal::secret`（ADR-0053）のテスト。実ファイルシステムを使うため Miri では実行しない。

use penumbra_hal::secret::load_or_create;
use std::path::PathBuf;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("penumbra-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn creates_once_then_loads_the_same_secret() {
    let dir = TempDir::new();
    let path = dir.0.join("node.id");

    let (first, created) = load_or_create(&path, || Ok(b"secret-1".to_vec())).unwrap();
    assert!(created);
    assert_eq!(first, b"secret-1");

    let (second, created) =
        load_or_create(&path, || panic!("must not regenerate an existing secret")).unwrap();
    assert!(!created);
    assert_eq!(second, b"secret-1");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn a_failed_generation_writes_nothing() {
    let dir = TempDir::new();
    let path = dir.0.join("node.id");
    let err = load_or_create(&path, || Err("no entropy".to_string())).unwrap_err();
    assert!(err.to_string().contains("no entropy"), "{err}");
    assert!(!path.exists());
}

#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn oversized_or_non_file_secrets_are_rejected() {
    let dir = TempDir::new();
    assert!(load_or_create(&dir.0, || Ok(Vec::new())).is_err());

    let big = dir.0.join("big.id");
    std::fs::write(&big, vec![0u8; 70 * 1024]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(load_or_create(&big, || Ok(Vec::new())).is_err());
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "uses the host filesystem")]
fn a_secret_readable_by_other_users_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let path = dir.0.join("node.id");
    std::fs::write(&path, b"leaked").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = load_or_create(&path, || Ok(Vec::new())).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(err.to_string().contains("chmod 600"), "{err}");
}
