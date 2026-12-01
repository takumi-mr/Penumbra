//! 証明書ピン留めによる相互 TLS（ADR-0045）。
//!
//! 各ノードは自己署名証明書（`NodeIdentity`）を持ち、相手の証明書の SHA-256
//! フィンガープリントを設定で受け取る。CA や証明書チェーン、ホスト名は使わず、
//! 「相手の証明書がピン留めしたものと一致し、その鍵でハンドシェイクに署名したか」だけを確かめる。
//! ハンドシェイク署名の検証は rustls（ring）の標準実装を使う。TLS 1.3 のみ。

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;
use thiserror::Error;

/// QUIC の ALPN。
pub const ALPN: &[u8] = b"penumbra-sync/1";

/// 証明書のサーバー名（検証には使わないが TLS の要件として送る）。
pub const SERVER_NAME: &str = "penumbra-sync";

/// 保存した身元の先頭（形式と版）。
const IDENTITY_MAGIC: &[u8] = b"PNID\x01";

/// TLS 設定の失敗。
#[derive(Debug, Error)]
pub enum TlsError {
    #[error("certificate generation failed: {0}")]
    CertificateGeneration(String),
    #[error("TLS configuration failed: {0}")]
    Config(String),
}

/// 証明書の SHA-256 フィンガープリント。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    #[must_use]
    pub fn of(cert: &CertificateDer<'_>) -> Self {
        Self(Sha256::digest(cert.as_ref()).into())
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Fingerprint {
    type Err = String;

    /// 64 桁の 16 進数（`Display` の形式）。`:` 区切りも受け付ける。
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex: String = s.chars().filter(|c| *c != ':').collect();
        if hex.len() != 64 || !hex.is_ascii() {
            return Err(format!(
                "a fingerprint is 64 hex digits (got {} characters)",
                hex.len()
            ));
        }
        let mut bytes = [0u8; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|_| format!("'{s}' is not a hex fingerprint"))?;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// ノードの TLS 身元（自己署名証明書と秘密鍵）。
pub struct NodeIdentity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

impl fmt::Debug for NodeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 秘密鍵は出力しない
        f.debug_struct("NodeIdentity")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl Clone for NodeIdentity {
    fn clone(&self) -> Self {
        Self {
            cert: self.cert.clone(),
            key: self.key.clone_key(),
        }
    }
}

impl NodeIdentity {
    /// 新しい自己署名証明書（ECDSA P-256）を生成する。
    ///
    /// # Errors
    /// 鍵や証明書の生成に失敗した場合。
    pub fn generate() -> Result<Self, TlsError> {
        let certified = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
            .map_err(|e| TlsError::CertificateGeneration(e.to_string()))?;
        Ok(Self {
            cert: certified.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
        })
    }

    /// DER 形式の証明書と PKCS#8 秘密鍵から読み込む（永続化した身元の再利用）。
    #[must_use]
    pub fn from_der(cert: Vec<u8>, pkcs8_key: Vec<u8>) -> Self {
        Self {
            cert: CertificateDer::from(cert),
            key: PrivatePkcs8KeyDer::from(pkcs8_key),
        }
    }

    /// 保存用の形式にする（ADR-0053）: `PNID` `1`、証明書の長さ（u32 BE）、証明書 DER、PKCS#8 秘密鍵 DER。
    /// 秘密鍵を含むので、所有者だけが読めるファイルに保存する（`penumbra_hal::secret`）。
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let cert = self.cert.as_ref();
        let key = self.key.secret_pkcs8_der();
        let len = u32::try_from(cert.len()).expect("a certificate is far smaller than 4 GiB");
        let mut out = Vec::with_capacity(IDENTITY_MAGIC.len() + 4 + cert.len() + key.len());
        out.extend_from_slice(IDENTITY_MAGIC);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(cert);
        out.extend_from_slice(key);
        out
    }

    /// `to_bytes` の形式から読み込み、証明書と秘密鍵が TLS で使える組であることを確かめる。
    ///
    /// # Errors
    /// 形式が違う、または証明書と秘密鍵が対にならない場合。
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TlsError> {
        let invalid = |why: &str| TlsError::Config(format!("invalid node identity: {why}"));
        let rest = bytes
            .strip_prefix(IDENTITY_MAGIC)
            .ok_or_else(|| invalid("unknown format"))?;
        let (len, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("truncated"))?;
        let len = usize::try_from(u32::from_be_bytes(*len)).map_err(|_| invalid("too large"))?;
        if rest.len() <= len {
            return Err(invalid("truncated"));
        }
        let (cert, key) = rest.split_at(len);
        let identity = Self::from_der(cert.to_vec(), key.to_vec());
        // 自分自身をピン留めした設定を組み立てて、鍵と証明書の対応を検証する
        server_config(&identity, identity.fingerprint())?;
        Ok(identity)
    }

    /// 相手に設定してもらうフィンガープリント。
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.cert)
    }

    #[must_use]
    pub fn certificate_der(&self) -> &[u8] {
        self.cert.as_ref()
    }

    fn chain_and_key(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (
            vec![self.cert.clone()],
            PrivateKeyDer::Pkcs8(self.key.clone_key()),
        )
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn check_pin(end_entity: &CertificateDer<'_>, pinned: Fingerprint) -> Result<(), rustls::Error> {
    if Fingerprint::of(end_entity) == pinned {
        Ok(())
    } else {
        Err(rustls::Error::InvalidCertificate(
            CertificateError::ApplicationVerificationFailure,
        ))
    }
}

/// サーバー証明書がピン留めしたフィンガープリントと一致するかだけを確かめる検証器。
#[derive(Debug)]
struct PinnedServerVerifier {
    pinned: Fingerprint,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        check_pin(end_entity, self.pinned).map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// クライアント証明書を必須とし、ピン留めしたフィンガープリントと一致するかを確かめる検証器。
#[derive(Debug)]
struct PinnedClientVerifier {
    pinned: Fingerprint,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for PinnedClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        check_pin(end_entity, self.pinned).map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 接続する側（エッジ）の QUIC 設定。サーバー（クラウド）の証明書を `peer` でピン留めする。
///
/// # Errors
/// TLS 設定の組み立てに失敗した場合。
pub fn client_config(
    identity: &NodeIdentity,
    peer: Fingerprint,
) -> Result<quinn::ClientConfig, TlsError> {
    let provider = provider();
    let (chain, key) = identity.chain_and_key();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TlsError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier {
            pinned: peer,
            provider,
        }))
        .with_client_auth_cert(chain, key)
        .map_err(|e| TlsError::Config(e.to_string()))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic = QuicClientConfig::try_from(tls).map_err(|e| TlsError::Config(e.to_string()))?;
    Ok(quinn::ClientConfig::new(Arc::new(quic)))
}

/// 待ち受ける側（クラウド）の QUIC 設定。クライアント（エッジ）の証明書を `peer` でピン留めする。
///
/// # Errors
/// TLS 設定の組み立てに失敗した場合。
pub fn server_config(
    identity: &NodeIdentity,
    peer: Fingerprint,
) -> Result<quinn::ServerConfig, TlsError> {
    let provider = provider();
    let (chain, key) = identity.chain_and_key();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TlsError::Config(e.to_string()))?
        .with_client_cert_verifier(Arc::new(PinnedClientVerifier {
            pinned: peer,
            provider,
        }))
        .with_single_cert(chain, key)
        .map_err(|e| TlsError::Config(e.to_string()))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic = QuicServerConfig::try_from(tls).map_err(|e| TlsError::Config(e.to_string()))?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(quic)))
}
