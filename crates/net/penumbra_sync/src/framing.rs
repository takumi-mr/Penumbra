//! gRPC と同じ長さ接頭辞付きフレーム（ADR-0045）。純粋ロジック。
//!
//! `[圧縮フラグ 1 バイト][メッセージ長 u32 ビッグエンディアン][Protobuf メッセージ]`。
//! 圧縮は使わず、フラグが 0 以外のフレームと上限を超える長さは読み込む前に拒否する。

use thiserror::Error;

/// フレームヘッダの長さ。
pub const HEADER_LEN: usize = 5;

/// 1 メッセージの既定の上限（16 MiB）。
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// フレームの不正。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("compressed frames are not supported (flag {0})")]
    Compressed(u8),
    #[error("frame of {len} bytes exceeds the {max}-byte limit")]
    TooLarge { len: usize, max: usize },
    #[error("malformed protobuf message: {0}")]
    Decode(String),
}

/// メッセージをフレームに符号化する。
///
/// # Panics
/// メッセージが 4 GiB 以上の場合（送信側の上限は呼び出し元で確認する）。
#[must_use]
pub fn encode<M: prost::Message>(message: &M) -> Vec<u8> {
    let payload = message.encode_to_vec();
    let len = u32::try_from(payload.len()).expect("sync messages are far below 4 GiB");
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.push(0);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// ヘッダからメッセージ長を取り出す。圧縮フレームと上限超過を拒否する。
///
/// # Errors
/// 圧縮フラグが立っている、または長さが `max` を超える場合。
pub fn payload_len(header: [u8; HEADER_LEN], max: usize) -> Result<usize, FrameError> {
    if header[0] != 0 {
        return Err(FrameError::Compressed(header[0]));
    }
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max {
        return Err(FrameError::TooLarge { len, max });
    }
    Ok(len)
}

/// メッセージ本体を復号する。
///
/// # Errors
/// Protobuf として不正な場合。
pub fn decode<M: prost::Message + Default>(payload: &[u8]) -> Result<M, FrameError> {
    M::decode(payload).map_err(|e| FrameError::Decode(e.to_string()))
}
