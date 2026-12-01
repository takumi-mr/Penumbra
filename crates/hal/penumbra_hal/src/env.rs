//! OS の壁時計と乱数源（ADR-0047 / ADR-0048）。
//!
//! 純粋コアの `penumbra_capability::env::{Clock, Entropy}` の本番実装。マイクロカーネルでは
//! `TaskHal::realtime_now_ns` と `DeviceHal::fill_random` に置き換わる。

use penumbra_capability::env::{Clock, Entropy, Environment};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// OS の壁時計（Unix エポックからのミリ秒）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// OS の暗号学的乱数源（Linux では `getrandom(2)`）。
#[derive(Debug, Default, Clone, Copy)]
pub struct OsEntropy;

impl Entropy for OsEntropy {
    fn fill(&self, out: &mut [u8]) {
        // 乱数源が使えない環境では鍵も ID も安全に作れないため、続行しない
        getrandom::getrandom(out).expect("the OS random source is unavailable");
    }
}

/// OS の時計と乱数源からなる本番用の環境。
#[must_use]
pub fn system() -> Environment {
    Environment::new(Arc::new(SystemClock), Arc::new(OsEntropy))
}
