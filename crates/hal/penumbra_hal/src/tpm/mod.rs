//! TPM 2.0 の鍵と PIN で承認に署名する（Linux、ADR-0101）。
//!
//! TPM のコマンドをこのモジュールで直接組み立てる（C ライブラリは使わない）。
//!
//! - 署名鍵は、所有者階層のストレージ鍵（SRK）の子として TPM の中で作る。秘密鍵は TPM の外に
//!   平文では出ない。TPM が暗号化した鍵ブロブを `0600` のファイルに保存し、次の起動でも使う。
//! - 署名のたびに PIN が必要で、誤りは TPM の辞書攻撃防御が数える。
//! - SRK は決まったテンプレートから毎回作り直して使い終わったら閉じる。TPM には何も永続化せず、
//!   所有者階層の設定も変えない。

mod pin;
mod session;
mod transport;
mod wire;

pub use pin::{MAX_PIN_BYTES, MIN_PIN_BYTES, Pin, PinPrompt, TerminalPinPrompt};
pub use transport::{DeviceTransport, StreamTransport, TpmTransport};

use crate::secret;
use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, ApprovalSigner, DeviceKind, DevicePublicKey,
    SignerError,
};
use session::{ATTR_DECRYPT, Session, sha256};
use std::fmt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use wire::{Reader, Writer};
use zeroize::Zeroizing;

/// 鍵ファイルの先頭。
const KEY_FILE_MAGIC: &[u8] = b"penumbra-tpm-key/1\n";
/// TPM が「もう一度」と答えたときに送り直す回数。
const MAX_RETRIES: u32 = 5;

const RC_YIELDED: u32 = 0x908;
const RC_TESTING: u32 = 0x90A;
const RC_LOCKOUT: u32 = 0x921;
const RC_RETRY: u32 = 0x922;
const RC_AUTH_FAIL: u32 = 0x08E;
const RC_BAD_AUTH: u32 = 0x0A2;

/// TPM の操作の失敗。
#[derive(Debug)]
enum Error {
    /// TPM が返した応答コード。
    Tpm {
        code: u32,
        command: u32,
    },
    Other(String),
}

impl Error {
    /// 引数やセッションの番号を除いた応答コード。
    fn base_code(&self) -> Option<u32> {
        match self {
            Self::Tpm { code, .. } if code & 0x80 != 0 => Some(code & 0xBF),
            Self::Tpm { code, .. } => Some(*code),
            Self::Other(_) => None,
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<Error> for SignerError {
    fn from(error: Error) -> Self {
        let reason = match error {
            Error::Tpm {
                code: RC_LOCKOUT, ..
            } => "locked out after too many wrong PINs; wait for the TPM to recover".to_string(),
            Error::Tpm { code, command } => {
                format!("command {command:#05x} failed with response code {code:#05x}")
            }
            Error::Other(reason) => reason,
        };
        unavailable(reason)
    }
}

fn unavailable(reason: impl Into<String>) -> SignerError {
    SignerError::Unavailable(format!("TPM: {}", reason.into()))
}

fn malformed() -> Error {
    Error::Other("malformed response".to_string())
}

/// 読み込んだ鍵。
struct Loaded {
    handle: u32,
    name: Vec<u8>,
}

/// ストレージ鍵（SRK）。
struct Storage {
    key: Loaded,
    point: [u8; 65],
}

struct Tpm(Box<dyn TpmTransport>);

impl Tpm {
    /// コマンドを送り、成功した応答の本体（ヘッダの後）を返す。
    fn run(&mut self, tag: u16, code: u32, body: &[u8]) -> Result<Vec<u8>, Error> {
        let size = u32::try_from(body.len() + 10).map_err(|_| malformed())?;
        let command = Writer::default().u16(tag).u32(size).u32(code).bytes(body).0;
        let mut retries = 0;
        loop {
            let response = self
                .0
                .transact(&command)
                .map_err(|e| Error::Other(e.to_string()))?;
            let mut reader = Reader(&response);
            let (_tag, _size, status) = (reader.u16(), reader.u32(), reader.u32());
            match status.ok_or_else(malformed)? {
                0 => return Ok(reader.0.to_vec()),
                RC_RETRY | RC_YIELDED | RC_TESTING if retries < MAX_RETRIES => {
                    retries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                status => {
                    return Err(Error::Tpm {
                        code: status,
                        command: code,
                    });
                }
            }
        }
    }

    /// 空の認可値（パスワードセッション）で `handle` を使う。戻り値は応答のハンドル列と引数。
    fn with_empty_auth(
        &mut self,
        code: u32,
        handle: u32,
        parameters: &[u8],
        response_handles: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let auth = Writer::default()
            .u32(wire::RS_PW)
            .tpm2b(&[])
            .u8(0)
            .tpm2b(&[])
            .0;
        let body = command_body(handle, &auth, parameters)?;
        let response = self.run(wire::ST_SESSIONS, code, &body)?;
        let mut reader = Reader(&response);
        let handles = reader.bytes(response_handles * 4).ok_or_else(malformed)?;
        let parameters = sized_parameters(&mut reader)?;
        Ok((handles.to_vec(), parameters.to_vec()))
    }

    /// SRK でソルトしたセッションで `target` を認可してコマンドを実行する。
    /// `attributes` に `ATTR_DECRYPT` があれば、先頭の引数を暗号化して送る。
    fn with_session(
        &mut self,
        code: u32,
        storage: &Storage,
        target: &Loaded,
        auth_value: &[u8],
        attributes: u8,
        mut parameters: Zeroizing<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let session = self.start_session(storage, auth_value, attributes)?;
        let result = (|| {
            if attributes & ATTR_DECRYPT != 0 {
                session.encrypt_first_parameter(&mut parameters)?;
            }
            let auth = session.authorization(code, &target.name, &parameters);
            let body = command_body(target.handle, &auth, &parameters)?;
            let response = self.run(wire::ST_SESSIONS, code, &body)?;
            let mut reader = Reader(&response);
            let parameters = sized_parameters(&mut reader)?;
            let nonce = reader.tpm2b().ok_or_else(malformed)?;
            let attributes = reader.u8().ok_or_else(malformed)?;
            let mac = reader.tpm2b().ok_or_else(malformed)?;
            if !session.verify_response(code, parameters, nonce, attributes, mac) {
                return Err(Error::Other(
                    "the response is not authenticated by the session".to_string(),
                ));
            }
            Ok(parameters.to_vec())
        })();
        if result.is_err() {
            // 失敗したコマンドのセッションは TPM に残る
            self.flush(session.handle);
        }
        result
    }

    fn start_session(
        &mut self,
        storage: &Storage,
        auth_value: &[u8],
        attributes: u8,
    ) -> Result<Session, Error> {
        let (encrypted_salt, salt) = session::ecdh_salt(&storage.point)?;
        let nonce_caller = session::random32()?;
        let body = Writer::default()
            .u32(storage.key.handle)
            .u32(wire::RH_NULL)
            .bytes(&session::start_parameters(&nonce_caller, &encrypted_salt))
            .0;
        let response = self.run(wire::ST_NO_SESSIONS, wire::CC_START_AUTH_SESSION, &body)?;
        let mut reader = Reader(&response);
        let handle = reader.u32().ok_or_else(malformed)?;
        let nonce_tpm = reader.tpm2b().ok_or_else(malformed)?;
        Ok(Session::new(
            handle,
            &salt,
            nonce_caller,
            nonce_tpm,
            auth_value,
            attributes,
        ))
    }

    /// 一時オブジェクトやセッションを閉じる。失敗しても続ける（リソースマネージャは
    /// デバイスを閉じるときに片付ける）。
    fn flush(&mut self, handle: u32) {
        let body = handle.to_be_bytes();
        let _ = self.run(wire::ST_NO_SESSIONS, wire::CC_FLUSH_CONTEXT, &body);
    }

    /// SRK を作り、`use_storage` の後で閉じる。
    fn with_storage<T>(
        &mut self,
        use_storage: impl FnOnce(&mut Self, &Storage) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let template = wire::with_empty_point(wire::storage_template());
        let (handles, parameters) = self.with_empty_auth(
            wire::CC_CREATE_PRIMARY,
            wire::RH_OWNER,
            &creation_parameters(&[], &template),
            1,
        )?;
        let handle = Reader(&handles).u32().ok_or_else(malformed)?;
        let result = (|| {
            let public = Reader(&parameters).tpm2b().ok_or_else(malformed)?;
            let point =
                wire::public_point(public, &wire::storage_template()).ok_or_else(malformed)?;
            let storage = Storage {
                key: Loaded {
                    handle,
                    name: name_of(public),
                },
                point,
            };
            use_storage(self, &storage)
        })();
        self.flush(handle);
        result
    }

    /// PIN を認可値にした署名鍵を作る。
    fn create_key(&mut self, pin: &Pin) -> Result<KeyFile, Error> {
        self.with_storage(|tpm, storage| {
            let template = wire::with_empty_point(wire::signing_template());
            let parameters = Zeroizing::new(creation_parameters(pin.bytes(), &template));
            let created = tpm.with_session(
                wire::CC_CREATE,
                storage,
                &storage.key,
                &[],
                ATTR_DECRYPT,
                parameters,
            )?;
            let mut reader = Reader(&created);
            let private = reader.tpm2b().ok_or_else(malformed)?;
            let public = reader.tpm2b().ok_or_else(malformed)?;
            Ok(KeyFile {
                storage_name: storage.key.name.clone(),
                public: public.to_vec(),
                private: private.to_vec(),
            })
        })
    }

    /// SRK の下に `key` を読み込み、`use_key` の後で閉じる。
    fn with_key<T>(
        &mut self,
        key: &KeyFile,
        use_key: impl FnOnce(&mut Self, &Storage, &Loaded) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.with_storage(|tpm, storage| {
            if storage.key.name != key.storage_name {
                return Err(Error::Other(
                    "the key file was made under another storage key (another TPM, or the TPM \
                     was cleared)"
                        .to_string(),
                ));
            }
            let parameters = Writer::default().tpm2b(&key.private).tpm2b(&key.public).0;
            let (handles, _) =
                tpm.with_empty_auth(wire::CC_LOAD, storage.key.handle, &parameters, 1)?;
            let loaded = Loaded {
                handle: Reader(&handles).u32().ok_or_else(malformed)?,
                name: name_of(&key.public),
            };
            let result = use_key(tpm, storage, &loaded);
            tpm.flush(loaded.handle);
            result
        })
    }

    /// `digest` に ECDSA P-256 で署名する（r ‖ s の 64 バイト）。
    fn sign(&mut self, key: &KeyFile, pin: &Pin, digest: &[u8; 32]) -> Result<Vec<u8>, Error> {
        self.with_key(key, |tpm, storage, loaded| {
            let parameters = Writer::default()
                .tpm2b(digest)
                .u16(wire::ALG_ECDSA)
                .u16(wire::ALG_SHA256)
                // 制限のない鍵なので、ハッシュの出所の証明（ticket）は空
                .u16(wire::ST_HASHCHECK)
                .u32(wire::RH_NULL)
                .tpm2b(&[])
                .0;
            let response = tpm.with_session(
                wire::CC_SIGN,
                storage,
                loaded,
                pin.bytes(),
                0,
                Zeroizing::new(parameters),
            )?;
            let mut reader = Reader(&response);
            if (reader.u16(), reader.u16()) != (Some(wire::ALG_ECDSA), Some(wire::ALG_SHA256)) {
                return Err(malformed());
            }
            let r = reader
                .tpm2b()
                .and_then(wire::fixed32)
                .ok_or_else(malformed)?;
            let s = reader
                .tpm2b()
                .and_then(wire::fixed32)
                .ok_or_else(malformed)?;
            Ok([r, s].concat())
        })
    }
}

fn command_body(handle: u32, auth: &[u8], parameters: &[u8]) -> Result<Vec<u8>, Error> {
    let auth_size = u32::try_from(auth.len()).map_err(|_| malformed())?;
    Ok(Writer::default()
        .u32(handle)
        .u32(auth_size)
        .bytes(auth)
        .bytes(parameters)
        .0)
}

fn sized_parameters<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], Error> {
    let size = reader.u32().ok_or_else(malformed)?;
    usize::try_from(size)
        .ok()
        .and_then(|size| reader.bytes(size))
        .ok_or_else(malformed)
}

/// `TPM2_CreatePrimary` と `TPM2_Create` の引数。先頭は認可値を含む `inSensitive`。
fn creation_parameters(auth_value: &[u8], public: &[u8]) -> Vec<u8> {
    let sensitive = Zeroizing::new(Writer::default().tpm2b(auth_value).tpm2b(&[]).0);
    Writer::default()
        .tpm2b(&sensitive)
        .tpm2b(public)
        .tpm2b(&[])
        .u32(0)
        .0
}

fn name_of(public: &[u8]) -> Vec<u8> {
    Writer::default()
        .u16(wire::ALG_SHA256)
        .bytes(&sha256(&[public]))
        .0
}

/// 鍵ファイルの内容。
struct KeyFile {
    /// この鍵を包んでいる SRK の名前。別の TPM の鍵を取り違えないよう、起動時に照合する。
    storage_name: Vec<u8>,
    public: Vec<u8>,
    /// TPM が SRK で暗号化した秘密部分。
    private: Vec<u8>,
}

impl KeyFile {
    fn encode(&self) -> Vec<u8> {
        Writer::default()
            .bytes(KEY_FILE_MAGIC)
            .tpm2b(&self.storage_name)
            .tpm2b(&self.public)
            .tpm2b(&self.private)
            .0
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader(bytes.strip_prefix(KEY_FILE_MAGIC)?);
        let key = Self {
            storage_name: reader.tpm2b()?.to_vec(),
            public: reader.tpm2b()?.to_vec(),
            private: reader.tpm2b()?.to_vec(),
        };
        reader.0.is_empty().then_some(key)
    }

    fn public_key(&self) -> Option<DevicePublicKey> {
        let point = wire::public_point(&self.public, &wire::signing_template())?;
        DevicePublicKey::from_sec1_bytes(&point).ok()
    }
}

/// TPM 2.0 の鍵による承認署名器。
pub struct TpmSigner {
    tpm: Mutex<Tpm>,
    key: KeyFile,
    public_key: DevicePublicKey,
    prompt: Box<dyn PinPrompt>,
    created: bool,
}

impl TpmSigner {
    /// `key_file` の鍵を開く。ファイルがなければ、PIN を尋ねて鍵を作り、`0600` で保存する。
    /// 既存のファイルは書き換えない。syscall 封鎖（ADR-0040）より前に呼ぶ。
    ///
    /// # Errors
    /// TPM が使えない、鍵ファイルが読めないか別の TPM のもの、または PIN の入力が取り消された場合。
    pub fn open(
        transport: Box<dyn TpmTransport>,
        key_file: &Path,
        prompt: Box<dyn PinPrompt>,
    ) -> Result<Self, SignerError> {
        let mut tpm = Tpm(transport);
        let mut failure = None;
        let loaded = secret::load_or_create(key_file, || {
            let created = prompt
                .new_pin()
                .and_then(|pin| tpm.create_key(&pin).map_err(SignerError::from));
            created.map(|key| key.encode()).map_err(|e| {
                let message = e.to_string();
                failure = Some(e);
                message
            })
        });
        let (bytes, created) = loaded.map_err(|e| {
            failure
                .take()
                .unwrap_or_else(|| unavailable(format!("{}: {e}", key_file.display())))
        })?;
        let key = KeyFile::decode(&bytes)
            .ok_or_else(|| unavailable(format!("{} is not a key file", key_file.display())))?;
        let public_key = key
            .public_key()
            .ok_or_else(|| unavailable("the key file does not hold a P-256 signing key"))?;
        // 鍵がこの TPM で読み込めることを、承認の時ではなく起動時に確かめる
        tpm.with_key(&key, |_, _, _| Ok(()))?;
        Ok(Self {
            tpm: Mutex::new(tpm),
            key,
            public_key,
            prompt,
            created,
        })
    }

    /// `open` が鍵を新しく作ったか。
    #[must_use]
    pub fn created_key(&self) -> bool {
        self.created
    }
}

impl fmt::Debug for TpmSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TpmSigner({})", self.public_key.device_id())
    }
}

impl ApprovalSigner for TpmSigner {
    fn kind(&self) -> DeviceKind {
        DeviceKind::Tpm
    }

    fn public_key(&self) -> DevicePublicKey {
        self.public_key.clone()
    }

    /// PIN を尋ね、入力が終わるまで呼び出し元のスレッドを止める。PIN の誤りは再試行しない。
    fn sign(&self, challenge: &ApprovalChallenge) -> Result<ApprovalAttestation, SignerError> {
        let mut tpm = self.tpm.lock().unwrap_or_else(PoisonError::into_inner);
        let pin = self.prompt.approval_pin(challenge)?;
        let digest = sha256(&[&challenge.signing_bytes()]);
        let signature = tpm.sign(&self.key, &pin, &digest).map_err(|e| {
            let wrong_pin = matches!(e, Error::Tpm { command, .. } if command == wire::CC_SIGN)
                && matches!(e.base_code(), Some(RC_AUTH_FAIL | RC_BAD_AUTH));
            if wrong_pin {
                SignerError::UserVerificationDenied
            } else {
                e.into()
            }
        })?;
        Ok(ApprovalAttestation {
            device_id: self.public_key.device_id(),
            signature,
        })
    }
}
