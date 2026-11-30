//! `os_core_runtime` のクロスクレート統合テスト（単一バイナリ、ADR-0034）。
//!
//! テストバイナリごとに wgpu / wasmtime / hyper をリンクし直すコストを避けるため、
//! 1 本のバイナリにまとめている。個々のクレート内で完結するテストは各クレートの `tests/` に置く。

mod core_integration;
mod l7_gateway_pure;
mod l7_gateway_runtime;
mod miri_core;
mod runtime_edge_cases;
