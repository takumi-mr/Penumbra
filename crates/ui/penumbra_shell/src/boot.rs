//! 起動画面の表示時間の管理。描く内容は `penumbra_scene::boot_screen`。
//!
//! 起動画面は決まった時間だけ表示し、その間の進捗バーは時間に沿って進む（起動処理の実際の
//! 進み具合ではない）。キーかクリックで飛ばせ、その入力はミニアプリへは渡さない。

use std::time::{Duration, Instant};

/// 起動画面を表示する時間。
pub const BOOT_SPLASH_DURATION: Duration = Duration::from_millis(1500);

/// 表示中の起動画面。
#[derive(Debug, Clone, Copy)]
pub struct BootSplash {
    started: Instant,
    duration: Duration,
    skipped: bool,
}

impl BootSplash {
    #[must_use]
    pub fn new(started: Instant, duration: Duration) -> Self {
        Self {
            started,
            duration,
            skipped: false,
        }
    }

    /// 進捗バーの値（0.0〜1.0）。終わりに向けて減速する。
    #[must_use]
    pub fn progress(&self, now: Instant) -> f32 {
        if self.is_done(now) {
            return 1.0;
        }
        let t =
            now.saturating_duration_since(self.started).as_secs_f32() / self.duration.as_secs_f32();
        let t = t.clamp(0.0, 1.0);
        1.0 - (1.0 - t) * (1.0 - t)
    }

    /// 表示を終えてよいか。
    #[must_use]
    pub fn is_done(&self, now: Instant) -> bool {
        self.skipped || now.saturating_duration_since(self.started) >= self.duration
    }

    /// 利用者の入力で表示を打ち切る。
    pub fn skip(&mut self) {
        self.skipped = true;
    }
}
