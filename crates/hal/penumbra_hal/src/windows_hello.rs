//! Windows Hello の鍵で承認に署名する（ADR-0100）。Windows と WSL から使える。
//!
//! Windows PowerShell を**ヘルパープロセス**として起動し、`KeyCredentialManager` を呼ばせる。
//! 署名のたびに、Windows が利用者の本人確認（PIN・指紋・顔）を求める。鍵は固定の名前で
//! Windows 側に残り、次の起動でも同じ鍵を開く（作るときにも本人確認がある）。
//!
//! ヘルパーは起動時に一度だけ生成して使い回す。`penumbrad` の syscall 封鎖（ADR-0040）は
//! あとからの `exec` を禁止するため、[`WindowsHelloHelper::spawn`] は**封鎖より前**に呼ぶ。
//! `spawn` はスレッドを作らない。
//!
//! 本人確認の画面は、Windows にログインしている画面（対話セッション）にだけ出せる。
//!
//! 鍵が TPM にあるかどうかは確かめていない。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, ApprovalSigner, DeviceKind, DevicePublicKey,
    SignerError,
};
use std::ffi::OsStr;
use std::fmt;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// `penumbrad` が使う鍵の名前。
pub const APPROVAL_KEY_NAME: &str = "PenumbraApproval";

const SCRIPT: &str = include_str!("windows_hello.ps1");
/// PowerShell の起動引数に渡す読み込み処理。本体（[`SCRIPT`]）は標準入力の 1 行目で送る。
/// WSL から Windows のプログラムを起動するとき、長いコマンドラインは `Invalid argument` になる。
const BOOTSTRAP: &str = "& ([ScriptBlock]::Create([Text.Encoding]::UTF8.GetString(\
     [Convert]::FromBase64String([Console]::In.ReadLine()))))";
/// ヘルパーの返信の行頭。これ以外の行は読み飛ばす。
const REPLY_PREFIX: &str = "penumbra ";
/// 1 回の要求を待つ時間。ヘルパー内の本人確認の制限（120 秒）より長くする。
const REPLY_TIMEOUT: Duration = Duration::from_secs(150);
/// ヘルパーの出力として受け付ける最大バイト数（1 行）。
const MAX_LINE_BYTES: u64 = 16 * 1024;

/// 起動済みの Windows Hello ヘルパー。
pub struct WindowsHelloHelper {
    child: Child,
    stdin: ChildStdin,
    stdout: Output,
    timeout: Duration,
}

/// ヘルパーの出力。読み取りスレッドは最初の要求で作る（`spawn` は封鎖より前に呼ぶため）。
enum Output {
    Unread(ChildStdout),
    Reading(Receiver<String>),
    Closed,
}

impl WindowsHelloHelper {
    /// Windows PowerShell のヘルパーを起動する。本人確認は求めない。
    ///
    /// # Errors
    /// Windows PowerShell が見つからないか、起動できない場合。
    pub fn spawn() -> Result<Self, SignerError> {
        let program = powershell_path()?;
        let utf16: Vec<u8> = BOOTSTRAP
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let encoded = BASE64.encode(utf16);
        let mut helper = Self::spawn_program(
            &program,
            [
                OsStr::new("-NoLogo"),
                OsStr::new("-NoProfile"),
                OsStr::new("-EncodedCommand"),
                OsStr::new(&encoded),
            ],
            REPLY_TIMEOUT,
        )?;
        helper.send(&BASE64.encode(SCRIPT))?;
        Ok(helper)
    }

    fn send(&mut self, line: &str) -> Result<(), SignerError> {
        writeln!(self.stdin, "{line}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| unavailable(format!("cannot send to the helper: {e}")))
    }

    /// 同じ行プロトコルを話す別のプログラムを起動する（テスト用）。
    ///
    /// # Errors
    /// プログラムを起動できない場合。
    pub fn spawn_program(
        program: &Path,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        timeout: Duration,
    ) -> Result<Self, SignerError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // WSL から起動するとき、Linux 側の作業ディレクトリは Windows のプロセスに渡せない
        if let Some(dir) = program.parent().filter(|d| !d.as_os_str().is_empty()) {
            command.current_dir(dir);
        }
        let mut child = command
            .spawn()
            .map_err(|e| unavailable(format!("{}: {e}", program.display())))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unavailable("the helper has no pipes"));
        };
        Ok(Self {
            child,
            stdin,
            stdout: Output::Unread(stdout),
            timeout,
        })
    }

    /// 鍵 `name` を削除する。
    ///
    /// # Errors
    /// 鍵の名前が不正か、Windows が削除を拒んだ場合（鍵がない場合を含む）。
    pub fn delete_key(&mut self, name: &str) -> Result<(), SignerError> {
        check_name(name)?;
        self.request(&format!("delete {name}")).map(|_| ())
    }

    /// 要求を 1 行送り、成功の返信の値を返す。
    fn request(&mut self, line: &str) -> Result<Vec<String>, SignerError> {
        let reply = self.exchange(line).inspect_err(|_| self.close())?;
        parse_reply(&reply)
    }

    fn exchange(&mut self, line: &str) -> Result<String, SignerError> {
        if let Output::Unread(_) = self.stdout {
            let Output::Unread(stdout) = std::mem::replace(&mut self.stdout, Output::Closed) else {
                return Err(unavailable("the helper is closed"));
            };
            self.stdout = Output::Reading(read_replies(stdout)?);
        }
        if matches!(self.stdout, Output::Reading(_)) {
            self.send(line)?;
        }
        let Output::Reading(replies) = &self.stdout else {
            return Err(unavailable("the helper is closed"));
        };
        replies.recv_timeout(self.timeout).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => unavailable("the helper did not answer in time"),
            mpsc::RecvTimeoutError::Disconnected => unavailable("the helper exited"),
        })
    }

    /// 返信がずれないよう、通信に失敗したヘルパーは使わない。
    fn close(&mut self) {
        self.stdout = Output::Closed;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for WindowsHelloHelper {
    fn drop(&mut self) {
        self.close();
    }
}

impl fmt::Debug for WindowsHelloHelper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WindowsHelloHelper(pid {})", self.child.id())
    }
}

/// Windows Hello の鍵による承認署名器。
pub struct WindowsHelloSigner {
    helper: Mutex<WindowsHelloHelper>,
    name: String,
    public_key: DevicePublicKey,
}

impl WindowsHelloSigner {
    /// 鍵 `name` を開く。鍵がなければ作る（Windows が本人確認を求める）。既存の鍵は置き換えない。
    ///
    /// # Errors
    /// Windows Hello が未設定、利用者が取り消した、またはヘルパーが応答しない場合。
    pub fn open(mut helper: WindowsHelloHelper, name: &str) -> Result<Self, SignerError> {
        check_name(name)?;
        let values = helper.request(&format!("open {name}"))?;
        let [public_key] = values.as_slice() else {
            return Err(unavailable("unexpected reply to 'open'"));
        };
        let public_key = parse_public_key(public_key)?;
        Ok(Self {
            helper: Mutex::new(helper),
            name: name.to_string(),
            public_key,
        })
    }
}

impl fmt::Debug for WindowsHelloSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WindowsHelloSigner({})", self.public_key.device_id())
    }
}

impl ApprovalSigner for WindowsHelloSigner {
    fn kind(&self) -> DeviceKind {
        DeviceKind::WindowsHello
    }

    fn public_key(&self) -> DevicePublicKey {
        self.public_key.clone()
    }

    /// 本人確認が終わるまで呼び出し元のスレッドを止める。
    fn sign(&self, challenge: &ApprovalChallenge) -> Result<ApprovalAttestation, SignerError> {
        let data = BASE64.encode(challenge.signing_bytes());
        let values = self
            .helper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request(&format!("sign {} {data}", self.name))?;
        let [public_key, signature] = values.as_slice() else {
            return Err(unavailable("unexpected reply to 'sign'"));
        };
        if parse_public_key(public_key)? != self.public_key {
            return Err(unavailable(
                "the Windows Hello key was replaced since start-up; restart to enrol the new key",
            ));
        }
        let signature = BASE64
            .decode(signature)
            .map_err(|e| unavailable(format!("signature: {e}")))?;
        Ok(ApprovalAttestation {
            device_id: self.public_key.device_id(),
            signature,
        })
    }
}

fn unavailable(reason: impl Into<String>) -> SignerError {
    SignerError::Unavailable(format!("Windows Hello: {}", reason.into()))
}

/// 鍵の名前は行プロトコルの 1 語になるので、英数字と `-` `_` だけを許す。
fn check_name(name: &str) -> Result<(), SignerError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(unavailable(format!("invalid key name {name:?}")))
    }
}

fn parse_public_key(base64: &str) -> Result<DevicePublicKey, SignerError> {
    let der = BASE64
        .decode(base64)
        .map_err(|e| unavailable(format!("public key: {e}")))?;
    DevicePublicKey::from_rsa_spki_der(&der).map_err(|e| unavailable(e.to_string()))
}

fn parse_reply(reply: &str) -> Result<Vec<String>, SignerError> {
    let (status, rest) = reply.split_once(' ').unwrap_or((reply, ""));
    match status {
        "ok" => Ok(rest.split_whitespace().map(str::to_string).collect()),
        "denied" => Err(SignerError::UserVerificationDenied),
        "error" => Err(unavailable(rest)),
        _ => Err(unavailable("unreadable reply from the helper")),
    }
}

/// ヘルパーの返信行だけを送るスレッドを作る。出力が閉じるか長すぎる行が来たら終わる。
fn read_replies(stdout: ChildStdout) -> Result<Receiver<String>, SignerError> {
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name("windows-hello".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                let read = (&mut reader)
                    .take(MAX_LINE_BYTES)
                    .read_until(b'\n', &mut line);
                if !matches!(read, Ok(n) if n > 0) || line.last() != Some(&b'\n') {
                    return;
                }
                let line = String::from_utf8_lossy(&line);
                if let Some(reply) = line.trim_end().strip_prefix(REPLY_PREFIX) {
                    if send.send(reply.to_string()).is_err() {
                        return;
                    }
                }
            }
        })
        .map_err(|e| unavailable(format!("cannot start the reader thread: {e}")))?;
    Ok(receive)
}

/// Windows PowerShell の絶対パス。Linux では WSL の Windows ドライブを探す。
fn powershell_path() -> Result<PathBuf, SignerError> {
    const RELATIVE: [&str; 4] = ["System32", "WindowsPowerShell", "v1.0", "powershell.exe"];
    let root = if cfg!(windows) {
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
    } else {
        PathBuf::from("/mnt/c/Windows")
    };
    let path = RELATIVE.iter().fold(root, |path, part| path.join(part));
    if path.is_file() {
        Ok(path)
    } else {
        Err(unavailable(format!(
            "{} not found: it needs Windows, or WSL with the Windows drive at /mnt/c",
            path.display()
        )))
    }
}
