//! 移行用ファサード（ADR-0030）。ランタイムモデルの実体は `penumbra_core::runtime_model` にあり、
//! tokio チャネルを含む `Envelope` のみ `store` に置く。

pub use crate::store::Envelope;
pub use penumbra_core::runtime_model::*;
