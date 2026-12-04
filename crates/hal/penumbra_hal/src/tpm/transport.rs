//! TPM へコマンドを送る経路。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

/// 応答の上限。この署名器が使うコマンドの応答はこれより十分小さい。
const MAX_RESPONSE_BYTES: usize = 4096;
/// 応答の先頭（tag・size・responseCode）。
const HEADER_BYTES: usize = 10;

/// コマンドを 1 つ送り、応答を受け取る。
pub trait TpmTransport: Send {
    /// # Errors
    /// 送受信できないか、応答の長さがおかしい場合。
    fn transact(&mut self, command: &[u8]) -> io::Result<Vec<u8>>;
}

/// Linux の TPM デバイス。`/dev/tpmrm0`（カーネルのリソースマネージャ）を使う。
#[derive(Debug)]
pub struct DeviceTransport(File);

impl DeviceTransport {
    /// デバイスを開く。syscall 封鎖（ADR-0040）より前に呼ぶ。
    ///
    /// # Errors
    /// デバイスがないか、権限がない（通常は `tss` グループが必要）場合。
    pub fn open(path: &Path) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map(Self)
    }
}

impl TpmTransport for DeviceTransport {
    fn transact(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
        // デバイスは 1 回の write を 1 つのコマンドとして扱い、1 回の read で応答全体を返す
        if self.0.write(command)? != command.len() {
            return Err(io::Error::other(
                "the TPM device took only part of a command",
            ));
        }
        let mut response = vec![0; MAX_RESPONSE_BYTES];
        let n = self.0.read(&mut response)?;
        response.truncate(n);
        if declared_size(&response) != Some(n) {
            return Err(invalid("truncated TPM response"));
        }
        Ok(response)
    }
}

/// コマンドと応答をそのまま流すバイトストリーム（swtpm のソケットなど）。
#[derive(Debug)]
pub struct StreamTransport<S>(pub S);

impl<S: Read + Write + Send> TpmTransport for StreamTransport<S> {
    fn transact(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
        self.0.write_all(command)?;
        self.0.flush()?;
        let mut response = vec![0; HEADER_BYTES];
        self.0.read_exact(&mut response)?;
        let size = declared_size(&response)
            .filter(|size| (HEADER_BYTES..=MAX_RESPONSE_BYTES).contains(size))
            .ok_or_else(|| invalid("implausible TPM response size"))?;
        response.resize(size, 0);
        self.0.read_exact(&mut response[HEADER_BYTES..])?;
        Ok(response)
    }
}

fn declared_size(response: &[u8]) -> Option<usize> {
    let size = response.get(2..6)?;
    usize::try_from(u32::from_be_bytes([size[0], size[1], size[2], size[3]])).ok()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
