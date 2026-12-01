//! 注入される実行環境：時計と乱数源（ADR-0047 / ADR-0048）。
//!
//! 純粋コアは OS の壁時計や乱数を直接読まず、組み立て側から渡された `Environment` を使う。
//! OS の実装（`SystemTime`・`getrandom`）はプラットフォーム境界の内側（`penumbra_hal::env`）にあり、
//! マイクロカーネルでは `TaskHal::realtime_now_ns` と `DeviceHal::fill_random` に置き換わる。
//!
//! このモジュールにある実装（`ManualClock`・`SeededEntropy`）は OS を使わない決定的なもので、
//! テストやシミュレーション専用。`SeededEntropy` は予測可能なので本番の鍵生成に使ってはならない。

use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// 壁時計（Unix エポックからのミリ秒）。トークンの有効期限と HLC の物理時刻に使う。
pub trait Clock: Send + Sync + fmt::Debug {
    fn now_ms(&self) -> u64;
}

/// 暗号学的に安全な乱数源。鍵・nonce・ID に使う。
pub trait Entropy: Send + Sync + fmt::Debug {
    fn fill(&self, out: &mut [u8]);
}

/// 乱数源からランダムな UUID（v4）を作る。
#[must_use]
pub fn random_uuid(entropy: &dyn Entropy) -> Uuid {
    let mut bytes = [0u8; 16];
    entropy.fill(&mut bytes);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// 時計と乱数源の組。
#[derive(Clone)]
pub struct Environment {
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
}

impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment")
            .field("clock", &self.clock)
            .field("entropy", &self.entropy)
            .finish()
    }
}

impl Environment {
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, entropy: Arc<dyn Entropy>) -> Self {
        Self { clock, entropy }
    }

    /// テスト・シミュレーション用の決定的な環境。時計は `start_ms` から手動で進め、
    /// 乱数は `seed` から導く。**本番では使わない**（鍵が予測できる）。
    #[must_use]
    pub fn deterministic(seed: u64, start_ms: u64) -> (Self, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(start_ms));
        let env = Self::new(clock.clone(), Arc::new(SeededEntropy::new(seed)));
        (env, clock)
    }

    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    #[must_use]
    pub fn random_uuid(&self) -> Uuid {
        random_uuid(self.entropy.as_ref())
    }
}

/// 手動で進める時計（テスト用）。
#[derive(Debug)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    #[must_use]
    pub fn new(start_ms: u64) -> Self {
        Self(AtomicU64::new(start_ms))
    }

    pub fn set(&self, now_ms: u64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) {
        self.0.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// シードから SHA-256 のカウンタモードで導く決定的な乱数源（テスト用、予測可能）。
pub struct SeededEntropy {
    seed: u64,
    counter: Mutex<u64>,
}

impl SeededEntropy {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            counter: Mutex::new(0),
        }
    }
}

impl fmt::Debug for SeededEntropy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // シードと内部状態は出力しない（出力すると以降の乱数が予測できる）
        f.debug_struct("SeededEntropy").finish_non_exhaustive()
    }
}

impl Entropy for SeededEntropy {
    fn fill(&self, out: &mut [u8]) {
        let mut counter = self
            .counter
            .lock()
            .expect("entropy counter is never poisoned");
        for chunk in out.chunks_mut(32) {
            let block = Sha256::new()
                .chain_update(self.seed.to_le_bytes())
                .chain_update(counter.to_le_bytes())
                .finalize();
            chunk.copy_from_slice(&block[..chunk.len()]);
            *counter += 1;
        }
    }
}
