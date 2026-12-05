//! TPM の署名器を swtpm（ソフトウェアの TPM 2.0）で確かめる（ADR-0101）。
//!
//! `PENUMBRA_SWTPM` に swtpm の実行ファイルを指定して実行する。指定がなければ何もせず成功する。
//!
//! ```text
//! PENUMBRA_SWTPM=$(command -v swtpm) cargo test -p penumbra_hal --test tpm_swtpm
//! ```

#![cfg(target_os = "linux")]

use penumbra_capability::attestation::{
    ApprovalChallenge, ApprovalSigner, DeviceKind, DeviceRegistry, SignerError,
};
use penumbra_hal::tpm::{Pin, PinPrompt, StreamTransport, TpmSigner, TpmTransport};
use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PIN: &str = "correct-horse-7";
const WRONG: &str = "wrong-pin-000";

/// 起動した swtpm と、その作業ディレクトリ。
struct Swtpm {
    child: Child,
    dir: PathBuf,
}

impl Swtpm {
    fn start() -> Option<Self> {
        let binary = std::env::var_os("PENUMBRA_SWTPM")?;
        // Unix ソケットのパスは短くする
        let dir = std::env::temp_dir().join(format!("pn-tpm-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("state")).expect("state directory");
        let child = Command::new(binary)
            .args(["socket", "--tpm2", "--flags", "not-need-init,startup-clear"])
            .arg("--tpmstate")
            .arg(format!("dir={}", dir.join("state").display()))
            .arg("--server")
            .arg(format!(
                "type=unixio,path={}",
                dir.join("tpm.sock").display()
            ))
            .stdout(Stdio::null())
            .spawn()
            .expect("start swtpm");
        Some(Self { child, dir })
    }

    fn transport(&self) -> StreamTransport<UnixStream> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match UnixStream::connect(self.dir.join("tpm.sock")) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(30)))
                        .expect("timeout");
                    return StreamTransport(stream);
                }
                Err(e) => assert!(Instant::now() < deadline, "swtpm does not listen: {e}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn key_file(&self) -> PathBuf {
        self.dir.join("approval.key")
    }

    fn open(&self, pins: &Pins) -> Result<TpmSigner, SignerError> {
        TpmSigner::open(
            Box::new(self.transport()),
            &self.key_file(),
            Box::new(pins.clone()),
        )
    }
}

impl Drop for Swtpm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 順に答える PIN。なくなったら取り消す。
#[derive(Clone, Default)]
struct Pins(Arc<Mutex<VecDeque<&'static str>>>);

impl Pins {
    fn of(pins: &[&'static str]) -> Self {
        Self(Arc::new(Mutex::new(pins.iter().copied().collect())))
    }

    fn next(&self) -> Result<Pin, SignerError> {
        let pin = self.0.lock().expect("lock").pop_front();
        Pin::new(pin.ok_or(SignerError::UserVerificationDenied)?.into())
    }
}

impl PinPrompt for Pins {
    fn new_pin(&self) -> Result<Pin, SignerError> {
        self.next()
    }

    fn approval_pin(&self, _: &ApprovalChallenge) -> Result<Pin, SignerError> {
        self.next()
    }
}

/// やり取りを記録し、必要なら署名の応答を 1 ビット壊す経路。
struct Tap {
    inner: StreamTransport<UnixStream>,
    traffic: Arc<Mutex<Vec<u8>>>,
    corrupt_signature: bool,
}

impl TpmTransport for Tap {
    fn transact(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
        let mut response = self.inner.transact(command)?;
        // TPM2_Sign（0x15d）の成功応答の、署名の値を壊す
        if self.corrupt_signature && command[6..10] == [0, 0, 1, 0x5d] && response[6..10] == [0; 4]
        {
            response[24] ^= 1;
        }
        let mut traffic = self.traffic.lock().expect("lock");
        traffic.extend_from_slice(command);
        traffic.extend_from_slice(&response);
        Ok(response)
    }
}

fn tapped(tpm: &Swtpm, pins: &Pins, corrupt_signature: bool) -> (TpmSigner, Arc<Mutex<Vec<u8>>>) {
    let traffic = Arc::new(Mutex::new(Vec::new()));
    let tap = Tap {
        inner: tpm.transport(),
        traffic: traffic.clone(),
        corrupt_signature,
    };
    let signer =
        TpmSigner::open(Box::new(tap), &tpm.key_file(), Box::new(pins.clone())).expect("open");
    (signer, traffic)
}

fn challenge(nonce: u128) -> ApprovalChallenge {
    ApprovalChallenge {
        branch_id: Uuid::from_u128(1),
        effect_id: Uuid::from_u128(2),
        base_revision: 3,
        approver_user_id: "alice".to_string(),
        nonce: Uuid::from_u128(nonce),
        summary: "Publish release".to_string(),
        payload_digest: [9; 32],
    }
}

fn sign_and_verify(signer: &TpmSigner, nonce: u128) {
    let mut devices = DeviceRegistry::new();
    devices.register_signer("alice", signer).expect("register");
    let attestation = signer.sign(&challenge(nonce)).expect("sign");
    let device = devices
        .verify(&challenge(nonce), &attestation)
        .expect("verify");
    assert_eq!(device.kind, DeviceKind::Tpm);
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn a_created_key_signs_and_is_reopened_from_its_file() {
    let Some(tpm) = Swtpm::start() else { return };
    let pins = Pins::of(&[PIN, PIN, PIN]);
    let (signer, traffic) = tapped(&tpm, &pins, false);
    assert!(signer.created_key());
    // 一時オブジェクトを閉じ忘れると、リソースマネージャのない TPM はすぐに一杯になる
    for nonce in 0..8 {
        pins.0.lock().expect("lock").push_back(PIN);
        sign_and_verify(&signer, nonce);
    }
    // PIN は作成でも署名でも平文では流れない
    let traffic = traffic.lock().expect("lock");
    assert!(!traffic.windows(PIN.len()).any(|w| w == PIN.as_bytes()));
    let first = signer.device_id();
    drop(signer);

    // 開き直すときは PIN を尋ねない
    let reopened = tpm.open(&Pins::of(&[PIN])).expect("reopen");
    assert!(!reopened.created_key());
    assert_eq!(reopened.device_id(), first);
    sign_and_verify(&reopened, 100);

    let mode = std::fs::metadata(tpm.key_file())
        .expect("key file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn a_wrong_or_missing_pin_does_not_sign() {
    let Some(tpm) = Swtpm::start() else { return };
    let signer = tpm.open(&Pins::of(&[PIN, WRONG, PIN])).expect("create");
    assert_eq!(
        signer.sign(&challenge(1)),
        Err(SignerError::UserVerificationDenied)
    );
    // 誤りの後も、正しい PIN で署名できる
    sign_and_verify(&signer, 2);
    // 取り消し
    assert_eq!(
        signer.sign(&challenge(3)),
        Err(SignerError::UserVerificationDenied)
    );
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn repeated_wrong_pins_lock_the_tpm() {
    let Some(tpm) = Swtpm::start() else { return };
    let mut pins = vec![PIN];
    pins.extend([WRONG; 40]);
    pins.push(PIN);
    let pins = Pins::of(&pins);
    let signer = tpm.open(&pins).expect("create");
    let locked = (0..40).find_map(|n| match signer.sign(&challenge(n)) {
        Err(SignerError::UserVerificationDenied) => None,
        other => Some(other),
    });
    assert!(
        matches!(&locked, Some(Err(SignerError::Unavailable(r))) if r.contains("locked out")),
        "{locked:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn creating_a_key_can_be_cancelled_without_leaving_a_file() {
    let Some(tpm) = Swtpm::start() else { return };
    assert_eq!(
        tpm.open(&Pins::default()).err(),
        Some(SignerError::UserVerificationDenied)
    );
    assert!(!tpm.key_file().exists());
    assert!(Pin::new(b"short".to_vec()).is_err());
    assert!(Pin::new(vec![b'a'; 33]).is_err());
    assert!(Pin::new(b"nul\0inside".to_vec()).is_err());
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn a_tampered_response_is_rejected() {
    let Some(tpm) = Swtpm::start() else { return };
    let (signer, _) = tapped(&tpm, &Pins::of(&[PIN, PIN]), true);
    let result = signer.sign(&challenge(1));
    assert!(
        matches!(&result, Err(SignerError::Unavailable(r)) if r.contains("not authenticated")),
        "{result:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "talks to a swtpm process")]
fn a_key_file_from_another_tpm_or_damaged_is_refused() {
    let Some(first) = Swtpm::start() else { return };
    let Some(second) = Swtpm::start() else { return };
    drop(first.open(&Pins::of(&[PIN])).expect("create"));
    std::fs::copy(first.key_file(), second.key_file()).expect("copy");
    let refused = second.open(&Pins::default());
    assert!(
        matches!(&refused, Err(SignerError::Unavailable(r)) if r.contains("another storage key")),
        "{refused:?}"
    );

    truncate(&first.key_file());
    let refused = first.open(&Pins::default());
    assert!(
        matches!(&refused, Err(SignerError::Unavailable(r)) if r.contains("not a key file")),
        "{refused:?}"
    );
}

fn truncate(path: &Path) {
    let bytes = std::fs::read(path).expect("read");
    std::fs::write(path, &bytes[..bytes.len() - 1]).expect("write");
}
