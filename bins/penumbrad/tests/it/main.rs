//! `penumbrad` のクロスクレート統合テスト（単一バイナリ、ADR-0034 / ADR-0037）。
//!
//! テストバイナリごとに wgpu / wasmtime / hyper をリンクし直すコストを避けるため、
//! 1 本のバイナリにまとめている。個々のクレート内で完結するテストは各クレートの `tests/` に置く。

mod core_integration;
mod emulator_guest;
mod lockdown;
mod runtime_edge_cases;
#[cfg(feature = "sync")]
mod sync;
