//! ストレージの Capability（ADR-0047 / ADR-0049）。
//!
//! VFS などのドメインは、ホストのファイルシステムを直接使わず、起動時に渡された
//! `TreeStorage` を通じてだけディスクに触れる。ホストのディレクトリ実装は
//! プラットフォーム境界の内側（`penumbra_hal::storage::HostDirectoryStorage`）にあり、
//! 許可されたディレクトリの配下しか扱わない。マイクロカーネルではブロックデバイスや
//! 共有メモリの Capability を使う実装に置き換わる。
//!
//! パスの検査（`normalize_path`）は純粋関数で、ドメイン側の入力検証とストレージ側の
//! 防御の両方で使う。

use std::fmt;

/// 1 パスの最大バイト長。
pub const MAX_PATH_BYTES: usize = 512;
/// 1 パスの最大ディレクトリ深さ。
pub const MAX_PATH_DEPTH: usize = 32;
/// 読み込み・書き出し対象とする 1 ファイルの最大バイト数。
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// 1 回の読み込みで扱う最大ファイル数。
pub const MAX_LOAD_FILES: usize = 4096;

/// ストレージ内の相対パスを検証し、正規形（`a/b/c.rs`）を返す。
///
/// 拒否するもの: 空文字列、絶対パス（`/`始まり）、バックスラッシュ、ドライブ指定（`C:`）、
/// 空セグメント（`a//b`・末尾 `/`）、`.` / `..`、NUL などの制御文字、長さ・深さ超過。
///
/// # Errors
/// 上記のいずれかに当たる場合。
pub fn normalize_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(format!("path exceeds {MAX_PATH_BYTES} bytes"));
    }
    if raw.starts_with('/') {
        return Err(format!("path '{raw}' must be relative to the mount root"));
    }
    if raw.contains('\\') {
        return Err(format!("path '{raw}' must use '/' as separator"));
    }
    if raw.chars().any(char::is_control) {
        return Err("path must not contain control characters".to_string());
    }

    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() > MAX_PATH_DEPTH {
        return Err(format!("path exceeds depth {MAX_PATH_DEPTH}"));
    }
    for (i, seg) in segments.iter().enumerate() {
        match *seg {
            "" => return Err(format!("path '{raw}' has an empty segment")),
            "." | ".." => return Err(format!("path '{raw}' must not contain '.' or '..'")),
            s if i == 0 && s.len() >= 2 && s.as_bytes()[1] == b':' => {
                return Err(format!("path '{raw}' must not contain a drive prefix"));
            }
            _ => {}
        }
    }
    Ok(raw.to_string())
}

/// 読み込んだファイル群（相対パスと UTF-8 内容、およびスキップしたパス）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadedTree {
    pub files: Vec<(String, String)>,
    pub skipped: Vec<String>,
}

/// ディレクトリツリーを読み書きするストレージの Capability。
///
/// 実装は呼び出し側から渡された `root` が自分に許可された範囲内であることを確かめ、
/// 範囲外なら拒否しなければならない。`cancelled` が `true` を返したら速やかに中断する。
/// 呼び出しはブロックしうる（Effect の実行ではブロッキング用スレッドから呼ぶ）。
pub trait TreeStorage: Send + Sync + fmt::Debug {
    /// `root` 配下の UTF-8 テキストファイルを読み込む。
    ///
    /// # Errors
    /// `root` が許可範囲外・存在しない、読み込みに失敗した、またはキャンセルされた場合。
    fn load_tree(&self, root: &str, cancelled: &dyn Fn() -> bool) -> Result<LoadedTree, String>;

    /// `root` 配下へ書き込みと削除を反映する。1 つでも不正なパスがあれば何も書かない。
    ///
    /// # Errors
    /// `root` が許可範囲外、パスが不正、書き込みに失敗した、またはキャンセルされた場合。
    fn flush_tree(
        &self,
        root: &str,
        writes: &[(String, String)],
        deletes: &[String],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String>;
}
