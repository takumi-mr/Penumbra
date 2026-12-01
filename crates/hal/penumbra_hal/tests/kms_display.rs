//! 実機の DRM/KMS 出力（ADR-0042）。
//!
//! DRM マスター権限と接続済みのディスプレイが必要なため、`PENUMBRA_TEST_KMS_CARD` に
//! デバイス（例: `/dev/dri/card0`）を指定したときだけ実行する。表示サーバーの動いていない
//! 仮想コンソールから root で:
//!
//! ```text
//! sudo PENUMBRA_TEST_KMS_CARD=/dev/dri/card0 cargo test -p penumbra_hal --test kms_display -- --nocapture
//! ```
//!
//! 画面が赤 → 緑 → 青 → 元のコンソールの順に切り替われば成功。

#![cfg(all(target_os = "linux", feature = "kms"))]

use penumbra_hal::display::KmsDisplay;
use std::path::PathBuf;
use std::time::Duration;

#[test]
#[cfg_attr(miri, ignore = "needs a DRM device")]
fn kms_display_flips_full_screen_frames_and_restores_the_console() {
    let Some(card) = std::env::var_os("PENUMBRA_TEST_KMS_CARD").map(PathBuf::from) else {
        eprintln!("skipping: set PENUMBRA_TEST_KMS_CARD=/dev/dri/cardN to run on real hardware");
        return;
    };
    let mut display = KmsDisplay::open(&card).expect("open KMS display");
    let (width, height) = display.size();
    assert!(width > 0 && height > 0);
    eprintln!("KMS output: {}", display.mode_summary());

    for color in [[0xff, 0, 0, 0xff], [0, 0xff, 0, 0xff], [0, 0, 0xff, 0xff]] {
        let frame: Vec<u8> = color
            .iter()
            .copied()
            .cycle()
            .take((width * height * 4) as usize)
            .collect();
        // 2 回ずつ表示して、ダブルバッファの両方とページフリップ完了待ちを通す
        display.present(&frame, (width, height)).expect("present");
        display.present(&frame, (width, height)).expect("present");
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(display);
}
