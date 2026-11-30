//! VFS とホストディスク間の入出力（`Effect` 実行時のみ呼ばれる・Miri 対象外）。
//!
//! サンドボックス境界:
//! - マウントルートは絶対パスのみ。`canonicalize` で実体パスへ解決してから使う。
//! - ルート配下ではシンボリックリンクを一切たどらない（途中のディレクトリ・対象ファイルとも拒否）。
//! - パス文字列は `path::normalize_path` で `..`・絶対パス・ドライブ指定を事前に排除済み。
//! - 書き込みは同一ディレクトリの一時ファイルへ書いてから `rename` する（部分書き込みを残さない）。

use super::path::normalize_path;
use std::fs;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// 読み込み・書き出し対象とする 1 ファイルの最大バイト数。
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// マウント時に読み込む最大ファイル数。
pub const MAX_LOAD_FILES: usize = 4096;

/// マウント時に読み込んだファイル群。
#[derive(Debug, Default)]
pub(crate) struct LoadedTree {
    pub(crate) files: Vec<(String, String)>,
    pub(crate) skipped: Vec<String>,
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("vfs disk operation cancelled".to_string())
    } else {
        Ok(())
    }
}

/// マウントルートを検証し、シンボリックリンクを解決した実体パスを返す。
fn open_root(root: &str) -> Result<PathBuf, String> {
    let path = Path::new(root);
    if !path.is_absolute() {
        return Err(format!("mount root '{root}' must be an absolute path"));
    }
    let canonical = fs::canonicalize(path).map_err(|e| format!("mount root '{root}': {e}"))?;
    if !canonical.is_dir() {
        return Err(format!("mount root '{root}' is not a directory"));
    }
    Ok(canonical)
}

/// VFS 相対パスをルート配下の実パスへ解決する。途中にシンボリックリンクがあれば拒否する。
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("'{rel}': {e}")),
        }
    }
    Ok(current)
}

/// マウントルート配下の UTF-8 テキストファイルを読み込む。
/// シンボリックリンク・巨大ファイル・非 UTF-8 ファイル・VFS パスとして不正な名前はスキップする。
pub(crate) fn load_tree(root: &str, cancel: &CancellationToken) -> Result<LoadedTree, String> {
    let root = open_root(root)?;
    let mut tree = LoadedTree::default();
    let mut stack: Vec<(PathBuf, String)> = vec![(root, String::new())];

    while let Some((dir, prefix)) = stack.pop() {
        check_cancel(cancel)?;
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
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        if tree.files.len() >= MAX_LOAD_FILES {
                            return Err(format!(
                                "mount root contains more than {MAX_LOAD_FILES} files"
                            ));
                        }
                        tree.files.push((rel, text));
                    }
                    Err(_) => tree.skipped.push(rel),
                }
            }
        }
    }
    tree.files.sort();
    tree.skipped.sort();
    Ok(tree)
}

/// VFS の変更をマウントルート配下へ書き出す。
pub(crate) fn flush_tree(
    root: &str,
    writes: &[(String, String)],
    deletes: &[String],
    cancel: &CancellationToken,
) -> Result<(), String> {
    let root = open_root(root)?;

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
        check_cancel(cancel)?;
        let parent = target
            .parent()
            .ok_or_else(|| format!("'{rel}' has no parent directory"))?;
        fs::create_dir_all(parent).map_err(|e| format!("{rel}: {e}"))?;
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("'{rel}' has no file name"))?;
        let tmp = parent.join(format!(".{file_name}.penumbra-tmp"));
        fs::write(&tmp, content.as_bytes()).map_err(|e| format!("{rel}: {e}"))?;
        fs::rename(&tmp, &target).map_err(|e| format!("{rel}: {e}"))?;
    }
    for target in resolved_deletes {
        check_cancel(cancel)?;
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", target.display())),
        }
    }
    Ok(())
}
