//! TPM の署名器を実機で確かめる。一時ディレクトリに確認用の鍵を作り、終わったら削除する。
//! TPM には何も永続化せず、TPM の設定も変えない。
//!
//! ```text
//! cargo run -p penumbra_hal --no-default-features --example tpm_check
//! cargo run -p penumbra_hal --no-default-features --example tpm_check -- --self-test
//! ```
//!
//! 引数なしでは、端末で PIN を決め、その PIN を入力して 2 回署名する。`--self-test` は
//! 乱数の PIN を内部で使い、入力を求めない。PIN をわざと誤ることはしない。

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use penumbra_hal::tpm::{DeviceTransport, PinPrompt, TerminalPinPrompt, TpmSigner};
    use std::path::Path;

    let prompt: Box<dyn PinPrompt> = if std::env::args().any(|a| a == "--self-test") {
        Box::new(linux::RandomPin::generate().map_err(|e| e.to_string())?)
    } else {
        Box::new(TerminalPinPrompt::open()?)
    };
    let dir = std::env::temp_dir().join(format!("penumbra-tpm-check-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let transport = DeviceTransport::open(Path::new("/dev/tpmrm0"))?;
    let checked = TpmSigner::open(Box::new(transport), &dir.join("check.key"), prompt)
        .map_err(Into::into)
        .and_then(|signer| linux::sign_twice(&signer));
    std::fs::remove_dir_all(&dir)?;
    println!("deleted the check key");
    checked
}

#[cfg(target_os = "linux")]
mod linux {
    use penumbra_capability::attestation::{
        ApprovalChallenge, ApprovalSigner, DeviceRegistry, SignerError,
    };
    use penumbra_hal::tpm::{Pin, PinPrompt, TpmSigner};
    use uuid::Uuid;

    pub(super) struct RandomPin(String);

    impl RandomPin {
        pub(super) fn generate() -> Result<Self, getrandom::Error> {
            let mut bytes = [0u8; 8];
            getrandom::getrandom(&mut bytes)?;
            Ok(Self(format!("{:016x}", u64::from_le_bytes(bytes))))
        }
    }

    impl PinPrompt for RandomPin {
        fn new_pin(&self) -> Result<Pin, SignerError> {
            Pin::new(self.0.clone().into_bytes())
        }

        fn approval_pin(&self, _: &ApprovalChallenge) -> Result<Pin, SignerError> {
            self.new_pin()
        }
    }

    pub(super) fn sign_twice(signer: &TpmSigner) -> Result<(), Box<dyn std::error::Error>> {
        println!("created a key in the TPM: device {}", signer.device_id());
        let mut devices = DeviceRegistry::new();
        devices.register_signer("human", signer)?;
        for attempt in 1..=2_u128 {
            let challenge = ApprovalChallenge {
                branch_id: Uuid::from_u128(1),
                effect_id: Uuid::from_u128(2),
                base_revision: 0,
                approver_user_id: "human".to_string(),
                nonce: Uuid::from_u128(attempt),
                summary: format!("TPM check, signature {attempt} of 2"),
                payload_digest: ApprovalChallenge::payload_digest(&[b"check"]),
            };
            let attestation = signer.sign(&challenge)?;
            devices.verify(&challenge, &attestation)?;
            println!("OK: signature {attempt} verifies against the registered key");
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("tpm_check runs on Linux only");
}
