//! 秘密鍵などを保存するファイル（ADR-0047 / ADR-0053）。
//!
//! ノードの身元（同期の TLS 証明書と秘密鍵）のように、再起動をまたいで同じ値を使う必要がある
//! 秘密を 1 つのファイルに保存する。
//! - 作成は `create_new`（既存ファイルを上書きしない）で、Unix では所有者だけが読み書きできる 0600 にする。
//! - 読み込み時、Unix ではグループ・その他に権限があるファイルを拒否する（ssh の秘密鍵と同じ扱い）。
//!   Windows ではユーザープロファイル配下の既定の ACL に任せる。

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

/// 1 ファイルの上限（身元のような小さな秘密を想定）。
pub const MAX_SECRET_BYTES: u64 = 64 * 1024;

/// 利用者ごとの Penumbra の秘密を置くディレクトリ（`$XDG_CONFIG_HOME/penumbra`、なければ
/// `~/.config/penumbra`）を、所有者だけが使える権限で作って返す。
///
/// # Errors
/// どちらの環境変数もないか、ディレクトリを作れない場合。
#[cfg(unix)]
pub fn user_directory() -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    let directory = base.join("penumbra");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    Ok(directory)
}

/// `path` の秘密を読み込む。なければ `generate` で作って保存する。
/// 戻り値の `bool` は新しく作ったかどうか。
///
/// # Errors
/// 読み書きに失敗した、他のユーザーが読めるファイルだった、大きすぎた、または `generate` が失敗した場合。
pub fn load_or_create(
    path: &Path,
    generate: impl FnOnce() -> Result<Vec<u8>, String>,
) -> io::Result<(Vec<u8>, bool)> {
    match fs::File::open(path) {
        Ok(file) => read_private(file, path).map(|bytes| (bytes, false)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let bytes = generate().map_err(io::Error::other)?;
            write_new_private(path, &bytes)?;
            Ok((bytes, true))
        }
        Err(e) => Err(e),
    }
}

fn read_private(mut file: fs::File, path: &Path) -> io::Result<Vec<u8>> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is accessible by other users (mode {mode:o}); run `chmod 600` on it",
                    path.display()
                ),
            ));
        }
    }
    if meta.len() > MAX_SECRET_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds {MAX_SECRET_BYTES} bytes", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}
