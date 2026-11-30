//! Penumbra の最小 HAL 層（設計書 part1 §3 第1層、ADR-0041）。
//!
//! ハードウェアに近い処理をこのクレートに閉じ込め、上位層（ストア・MCP・UI）は
//! `penumbra_capability` の抽象（`ApprovalSigner` など）だけに依存する。
//!
//! 現在の提供物:
//! - `signer::SoftwareSigner`: メモリ上の P-256 鍵による承認署名器（開発・テスト専用）。
//!
//! 予定（後続 PR）:
//! - TPM 2.0 / Windows Hello / Apple Secure Enclave による本人確認付き署名器。
//! - Milestone 5 のカーネル境界（DMA リングバッファ・Capability IPC・NIC DMA）。

pub mod signer;
