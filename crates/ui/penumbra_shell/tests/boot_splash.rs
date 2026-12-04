//! 起動画面の表示時間（Miri 検証対象）。

use penumbra_shell::boot::{BOOT_SPLASH_DURATION, BootSplash};
use std::time::{Duration, Instant};

#[test]
fn the_splash_runs_for_its_duration_with_rising_progress() {
    let start = Instant::now();
    let splash = BootSplash::new(start, Duration::from_millis(1000));
    assert!(splash.progress(start).abs() < f32::EPSILON);
    assert!(!splash.is_done(start));

    let mut last = 0.0;
    for ms in [100, 300, 500, 700, 900, 999] {
        let p = splash.progress(start + Duration::from_millis(ms));
        assert!(p > last && p < 1.0, "{ms} ms: {p}");
        last = p;
    }
    let end = start + Duration::from_millis(1000);
    assert!(splash.is_done(end));
    assert!((splash.progress(end) - 1.0).abs() < f32::EPSILON);
    // A clock that seems to go backwards is treated as the start.
    let earlier = start.checked_sub(Duration::from_millis(5)).unwrap_or(start);
    assert!(splash.progress(earlier).abs() < f32::EPSILON);
}

#[test]
fn input_ends_the_splash_at_once() {
    let start = Instant::now();
    let mut splash = BootSplash::new(start, BOOT_SPLASH_DURATION);
    assert!(!splash.is_done(start));
    splash.skip();
    assert!(splash.is_done(start));
    assert!((splash.progress(start) - 1.0).abs() < f32::EPSILON);
}
