//! VFS パスの正規化と検証（純粋関数・Miri 検査対象）。
//!
//! VFS 内のパスは常にマウントルートからの相対パスで、区切り文字は `/` のみ。
//! ディスク書き出し時のパストラバーサル（`..`・絶対パス・ドライブ指定・NUL）を
//! ここで構造的に排除する。シンボリックリンク経由の脱出は `disk.rs` で検査する。

/// 1 パスの最大バイト長。
pub const MAX_PATH_BYTES: usize = 512;
/// 1 パスの最大ディレクトリ深さ。
pub const MAX_PATH_DEPTH: usize = 32;

/// VFS 相対パスを検証し、正規形（`a/b/c.rs`）を返す。
///
/// 拒否するもの: 空文字列、絶対パス（`/`始まり）、バックスラッシュ、ドライブ指定（`C:`）、
/// 空セグメント（`a//b`・末尾 `/`）、`.` / `..`、NUL などの制御文字、長さ・深さ超過。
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
