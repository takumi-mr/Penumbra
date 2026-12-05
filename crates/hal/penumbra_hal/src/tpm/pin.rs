//! TPM の鍵の PIN の入力。TPM には本人確認の画面がないので、`penumbrad` の端末で受け取る。

use penumbra_capability::attestation::{ApprovalChallenge, SignerError};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use zeroize::Zeroizing;

/// PIN の最短の長さ（バイト）。
pub const MIN_PIN_BYTES: usize = 6;
/// PIN の最長の長さ。鍵の認可値は名前ハッシュ（SHA-256）の長さまで。
pub const MAX_PIN_BYTES: usize = 32;

/// TPM の鍵の PIN。破棄するときに消去し、表示しない。
pub struct Pin(Zeroizing<Vec<u8>>);

impl Pin {
    /// # Errors
    /// 長さが 6〜32 バイトでないか、NUL を含む場合。
    pub fn new(bytes: Vec<u8>) -> Result<Self, SignerError> {
        let bytes = Zeroizing::new(bytes);
        if !(MIN_PIN_BYTES..=MAX_PIN_BYTES).contains(&bytes.len()) || bytes.contains(&0) {
            return Err(SignerError::Unavailable(format!(
                "the PIN must be {MIN_PIN_BYTES} to {MAX_PIN_BYTES} bytes long"
            )));
        }
        Ok(Self(bytes))
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin(..)")
    }
}

/// PIN を利用者に尋ねる。
pub trait PinPrompt: Send + Sync {
    /// 新しい鍵に設定する PIN。
    ///
    /// # Errors
    /// 取り消されたか、入力が受け付けられない場合。
    fn new_pin(&self) -> Result<Pin, SignerError>;

    /// `challenge` の承認に署名するための PIN。何を承認するかを示して尋ねる。
    ///
    /// # Errors
    /// 取り消された場合は `SignerError::UserVerificationDenied`。
    fn approval_pin(&self, challenge: &ApprovalChallenge) -> Result<Pin, SignerError>;
}

/// 制御端末（`/dev/tty`）で、表示せずに PIN を読む。
#[derive(Debug)]
pub struct TerminalPinPrompt(File);

impl TerminalPinPrompt {
    /// 制御端末を開く。syscall 封鎖（ADR-0040）より前に呼ぶ。
    ///
    /// # Errors
    /// 制御端末がない（端末から起動していない）場合。
    pub fn open() -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map(Self)
    }

    /// `message` を表示して 1 行読む。空行と入力の終わりは取り消し。
    fn ask(&self, message: &str) -> Result<Zeroizing<Vec<u8>>, SignerError> {
        let line = self
            .read_hidden(message)
            .map_err(|e| SignerError::Unavailable(format!("terminal: {e}")))?;
        match line {
            Some(line) if !line.is_empty() => Ok(line),
            _ => Err(SignerError::UserVerificationDenied),
        }
    }

    fn read_hidden(&self, message: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let mut tty = &self.0;
        let original = tcgetattr(tty)?;
        let mut hidden = original.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        // Flush: 先に打ち込まれていた入力を PIN として読まない
        tcsetattr(tty, OptionalActions::Flush, &hidden)?;
        let line = (|| {
            tty.write_all(message.as_bytes())?;
            let mut line = Zeroizing::new(Vec::with_capacity(MAX_PIN_BYTES + 1));
            let mut byte = [0u8];
            loop {
                if tty.read(&mut byte)? == 0 {
                    return Ok(None);
                }
                if byte[0] == b'\n' {
                    return Ok(Some(line));
                }
                // 長すぎる入力は行末まで読み捨て、長さの検査で拒否する
                if line.len() <= MAX_PIN_BYTES {
                    line.push(byte[0]);
                }
            }
        })();
        let restored = tcsetattr(tty, OptionalActions::Now, &original);
        tty.write_all(b"\n")?;
        restored?;
        line
    }
}

impl PinPrompt for TerminalPinPrompt {
    fn new_pin(&self) -> Result<Pin, SignerError> {
        let first = self.ask(&format!(
            "New PIN for the TPM approval key ({MIN_PIN_BYTES}-{MAX_PIN_BYTES} bytes, empty to cancel): "
        ))?;
        let second = self.ask("Repeat the PIN: ")?;
        if *first != *second {
            return Err(SignerError::Unavailable(
                "the PINs do not match".to_string(),
            ));
        }
        Pin::new(first.to_vec())
    }

    fn approval_pin(&self, challenge: &ApprovalChallenge) -> Result<Pin, SignerError> {
        // 要約は AI が作った文字列を含みうるので、端末の制御文字を取り除く
        let summary: String = challenge
            .summary
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let line = self.ask(&format!(
            "\nApprove as '{}': {summary}\nTPM PIN (empty to cancel): ",
            challenge.approver_user_id
        ))?;
        Pin::new(line.to_vec()).map_err(|_| SignerError::UserVerificationDenied)
    }
}
