//! Penumbra の最小 HAL 層（設計書 part1 §3 第1層、ADR-0041 / ADR-0042）。
//!
//! ハードウェアに近い処理をこのクレートに閉じ込め、上位層は HAL が定義する
//! バックエンド非依存の型（`InputEvent` など）や `penumbra_capability` の抽象
//! （`ApprovalSigner`）だけに依存する。
//!
//! 現在の提供物:
//! - `signer::SoftwareSigner`: メモリ上の P-256 鍵による承認署名器（開発・テスト専用）。
//! - `secure_enclave::SecureEnclaveSigner`: Apple Secure Enclave の鍵と本人確認による署名器（macOS、ADR-0096）。
//! - `windows_hello::WindowsHelloSigner`: Windows Hello の鍵と本人確認による署名器（Windows と WSL、ADR-0100）。
//! - `tpm::TpmSigner`: TPM 2.0 の鍵と PIN による署名器（Linux、ADR-0101）。
//! - `display::KmsDisplay`: DRM/KMS ダムバッファへの全画面出力（Linux）。
//! - `input::EvdevSource`: 純 Rust の evdev による物理入力（Linux、ADR-0056）。
//! - `boot`: PID 1 の疑似ファイルシステムのマウントと電源オフ（Linux、ADR-0046）。
//! - `hypervisor`: ハードウェア仮想化の検出と、開いたデバイスの Capability としての受け渡し（ADR-0065）。macOS と Windows は検出だけ（ADR-0097）。
//! - `env`: OS の壁時計と乱数源（`Environment` の本番実装、ADR-0048）。
//! - `storage::HostDirectoryStorage`: 許可したホストディレクトリだけを扱うストレージ（ADR-0049）。
//! - `secret`: ノードの身元などの秘密を所有者だけが読めるファイルに保存する（ADR-0053）。
//! - `sys_abi::HostPlatform`: `penumbra_sys_abi`（メモリ・IPC・タスク・デバイス）のホスト OS 実装（ADR-0055）。
//!
//! 予定（後続 PR）:
//! - Milestone 5 のカーネル境界（DMA リングバッファ・Capability IPC・NIC DMA）。

pub mod boot;
pub mod display;
pub mod env;
pub mod hypervisor;
pub mod input;
pub mod secret;
#[cfg(target_os = "macos")]
pub mod secure_enclave;
pub mod signer;
pub mod storage;
pub mod sys_abi;
#[cfg(target_os = "linux")]
pub mod tpm;
pub mod windows_hello;
