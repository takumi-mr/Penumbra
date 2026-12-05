//! ホストのディレクトリを使うストレージ（ADR-0047 / ADR-0049）。
//!
//! `penumbra_capability::storage::TreeStorage` の Linux / Windows / macOS 向け実装。
//! 起動時に許可したディレクトリ（`granted`）の配下だけを扱う。
//!
//! サンドボックス境界:
//! - ルートは絶対パスのみ。`canonicalize` で実体パスへ解決し、許可ディレクトリの配下であることを確かめる。
//! - ルート配下ではシンボリックリンクを一切たどらない（途中のディレクトリ・対象ファイルとも拒否）。
//! - 相対パスは `normalize_path` で `..`・絶対パス・ドライブ指定を事前に排除する。
//! - 書き込みは同一ディレクトリの一時ファイルへ書いてから `rename` する（部分書き込みを残さない）。

use penumbra_capability::storage::{
    ImageFile, ImageStorage, LoadedTree, MAX_FILE_BYTES, MAX_LOAD_FILES, TreeStorage,
    normalize_path, validate_image_name,
};
use std::fs;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// 起動時の引数で指定されたファイル（サンドボックスのモジュールなど）を `max_bytes` まで読み込む。
/// 封鎖の前に呼ぶ。
///
/// # Errors
/// 開けない・通常ファイルでない・`max_bytes` を超える場合。
pub fn read_startup_file(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    // FIFO などを開くと止まるため、開く前に種類を確かめる
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    // 読み込み中に伸びても上限を超えて確保しない
    io::Read::read_to_end(
        &mut io::Read::take(fs::File::open(path)?, max_bytes.saturating_add(1)),
        &mut bytes,
    )?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is larger than {max_bytes} bytes", path.display()),
        ));
    }
    Ok(bytes)
}

/// ホストのディレクトリをゲストイメージの置き場にする（読み取り専用、ADR-0102）。
/// 置き場の直下の通常ファイルだけを開き、シンボリックリンクはたどらない。
#[derive(Debug, Clone)]
pub struct HostImageStorage {
    directory: PathBuf,
}

impl HostImageStorage {
    /// `directory` の直下のファイルだけを開くイメージ置き場を作る。
    ///
    /// # Errors
    /// `directory` が存在しないかディレクトリでない場合。
    pub fn new(directory: impl AsRef<Path>) -> io::Result<Self> {
        let directory = HostDirectoryStorage::new(directory)?.granted;
        Ok(Self { directory })
    }
}

#[derive(Debug)]
struct HostImageFile {
    file: Mutex<fs::File>,
    size: u64,
}

impl ImageFile for HostImageFile {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        let end = offset.checked_add(buf.len() as u64);
        if end.is_none_or(|end| end > self.size) {
            return Err("read past the end of the image file".to_string());
        }
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        file.seek(io::SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(buf))
            .map_err(|e| format!("cannot read the image file: {e}"))
    }
}

impl ImageStorage for HostImageStorage {
    fn open_image(&self, name: &str) -> Result<Box<dyn ImageFile>, String> {
        validate_image_name(name)?;
        let path = self.directory.join(name);
        let failed = |e: io::Error| format!("image file '{name}': {e}");
        // FIFO などを開くと止まるため、開く前に種類を確かめる（リンクはたどらない）
        if !fs::symlink_metadata(&path).map_err(failed)?.is_file() {
            return Err(format!("image file '{name}' is not a regular file"));
        }
        let file = fs::File::open(&path).map_err(failed)?;
        let size = file.metadata().map_err(failed)?.len();
        Ok(Box::new(HostImageFile {
            file: Mutex::new(file),
            size,
        }))
    }
}

/// 許可したホストディレクトリの配下だけを読み書きするストレージ。
#[derive(Debug, Clone)]
pub struct HostDirectoryStorage {
    granted: PathBuf,
}

impl HostDirectoryStorage {
    /// `granted`（その配下を含む）だけを扱うストレージを作る。
    ///
    /// # Errors
    /// `granted` が存在しないかディレクトリでない場合。
    pub fn new(granted: impl AsRef<Path>) -> io::Result<Self> {
        let granted = fs::canonicalize(granted)?;
        if !granted.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a directory", granted.display()),
            ));
        }
        Ok(Self { granted })
    }

    /// 許可しているディレクトリ（実体パス）。
    #[must_use]
    pub fn granted(&self) -> &Path {
        &self.granted
    }

    /// ルートを検証し、シンボリックリンクを解決した実体パスを返す。許可範囲外は拒否する。
    fn open_root(&self, root: &str) -> Result<PathBuf, String> {
        let path = Path::new(root);
        if !path.is_absolute() {
            return Err(format!("mount root '{root}' must be an absolute path"));
        }
        let canonical = fs::canonicalize(path).map_err(|e| format!("mount root '{root}': {e}"))?;
        if !canonical.starts_with(&self.granted) {
            return Err(format!(
                "mount root '{root}' is outside the granted storage directory"
            ));
        }
        if !canonical.is_dir() {
            return Err(format!("mount root '{root}' is not a directory"));
        }
        Ok(canonical)
    }
}

fn check_cancel(cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        Err("storage operation cancelled".to_string())
    } else {
        Ok(())
    }
}

/// 相対パスをルート配下の実パスへ解決する。途中にシンボリックリンクがあれば拒否する。
fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = normalize_path(rel)?;
    let segments: Vec<&str> = rel.split('/').collect();
    let mut current = root.to_path_buf();
    for (i, seg) in segments.iter().enumerate() {
        current.push(seg);
        let is_last = i + 1 == segments.len();
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "'{rel}' traverses a symbolic link; refusing to follow"
                ));
            }
            Ok(meta) if !is_last && !meta.is_dir() => {
                return Err(format!("'{rel}': a parent component is not a directory"));
            }
            Ok(meta) if is_last && meta.is_dir() => {
                return Err(format!("'{rel}' is a directory"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("'{rel}': {e}")),
        }
    }
    Ok(current)
}

impl TreeStorage for HostDirectoryStorage {
    /// シンボリックリンク・巨大ファイル・パスとして不正な名前はスキップする。バイナリファイルはそのまま読み込む。
    fn load_tree(&self, root: &str, cancelled: &dyn Fn() -> bool) -> Result<LoadedTree, String> {
        let root = self.open_root(root)?;
        let mut tree = LoadedTree::default();
        let mut stack: Vec<(PathBuf, String)> = vec![(root, String::new())];

        while let Some((dir, prefix)) = stack.pop() {
            check_cancel(cancelled)?;
            let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    tree.skipped.push(format!("{prefix}<non-utf8 name>"));
                    continue;
                };
                let rel = format!("{prefix}{name}");
                if normalize_path(&rel).is_err() {
                    tree.skipped.push(rel);
                    continue;
                }
                let file_type = entry.file_type().map_err(|e| format!("{rel}: {e}"))?;
                if file_type.is_symlink() {
                    tree.skipped.push(rel);
                } else if file_type.is_dir() {
                    stack.push((entry.path(), format!("{rel}/")));
                } else if file_type.is_file() {
                    let len = entry.metadata().map_err(|e| format!("{rel}: {e}"))?.len();
                    if len > MAX_FILE_BYTES {
                        tree.skipped.push(rel);
                        continue;
                    }
                    let bytes = fs::read(entry.path()).map_err(|e| format!("{rel}: {e}"))?;
                    if tree.files.len() >= MAX_LOAD_FILES {
                        return Err(format!(
                            "mount root contains more than {MAX_LOAD_FILES} files"
                        ));
                    }
                    tree.files.push((rel, bytes));
                }
            }
        }
        tree.files.sort();
        tree.skipped.sort();
        Ok(tree)
    }

    fn flush_tree(
        &self,
        root: &str,
        writes: &[(String, Vec<u8>)],
        deletes: &[String],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let root = self.open_root(root)?;

        // すべてのパスを先に検証し、1つでも不正なら何も書かない
        let mut resolved_writes = Vec::with_capacity(writes.len());
        for (rel, content) in writes {
            if content.len() as u64 > MAX_FILE_BYTES {
                return Err(format!("'{rel}' exceeds {MAX_FILE_BYTES} bytes"));
            }
            resolved_writes.push((resolve(&root, rel)?, rel, content));
        }
        let mut resolved_deletes = Vec::with_capacity(deletes.len());
        for rel in deletes {
            resolved_deletes.push(resolve(&root, rel)?);
        }

        for (target, rel, content) in resolved_writes {
            check_cancel(cancelled)?;
            let parent = target
                .parent()
                .ok_or_else(|| format!("'{rel}' has no parent directory"))?;
            fs::create_dir_all(parent).map_err(|e| format!("{rel}: {e}"))?;
            let file_name = target
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("'{rel}' has no file name"))?;
            let tmp = parent.join(format!(".{file_name}.penumbra-tmp"));
            fs::write(&tmp, content).map_err(|e| format!("{rel}: {e}"))?;
            fs::rename(&tmp, &target).map_err(|e| format!("{rel}: {e}"))?;
        }
        for target in resolved_deletes {
            check_cancel(cancelled)?;
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", target.display())),
            }
        }
        Ok(())
    }
}
