//! 起動画面（ブートスプラッシュ）のシーン。
//!
//! GPU に依存しない純粋関数で、コンポジタが描ける四角形（角丸を含む）だけで組み立てる。
//! 日食をかたどったロゴ（光の円盤と、それに重なる影の円盤）、5x7 のビットマップで組んだ
//! 「PENUMBRA」の文字、進捗バーを描く。すべて Layer 0 に置き、`Secure Chrome`（Layer 2）には触れない。

use crate::layout_engine::LayoutRect;
use crate::scene_ir::{
    LAYER_MAIN, LayerBuckets, QuadInstance, SceneDiffSummary, SceneError, SceneFrame,
};

/// 起動画面に表示する文字列。
pub const BOOT_WORDMARK: &str = "PENUMBRA";

/// 背景色。コンポジタのクリア色と同じで、ロゴの影の円盤にも使う。
pub const BOOT_BACKGROUND: [f32; 4] = [0.06, 0.08, 0.11, 1.0];
/// ロゴの光の円盤の色。
pub const BOOT_LIGHT: [f32; 4] = [0.98, 0.80, 0.45, 1.0];
/// 文字の色。
pub const BOOT_TEXT: [f32; 4] = [0.86, 0.89, 0.94, 1.0];
/// 進捗バーの溝の色。
pub const BOOT_TRACK: [f32; 4] = [1.0, 1.0, 1.0, 0.10];
/// 進捗バーの塗りの色。
pub const BOOT_PROGRESS: [f32; 4] = [0.98, 0.80, 0.45, 0.90];

const HALO: [[f32; 4]; 2] = [[0.98, 0.80, 0.45, 0.06], [0.98, 0.80, 0.45, 0.12]];
const GLYPH_COLUMNS: u8 = 5;
const LETTER_SPACING: u8 = 2;

/// 5x7 のグリフ。各行の下位 5 ビットが左から右の画素。
fn glyph(c: char) -> Option<[u8; 7]> {
    Some(match c {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        _ => return None,
    })
}

struct Canvas {
    width: f32,
    height: f32,
    quads: Vec<QuadInstance>,
}

impl Canvas {
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: [f32; 4], corner_radius_px: f32) {
        let rect = LayoutRect {
            x,
            y,
            width: w,
            height: h,
        };
        self.quads.push(QuadInstance {
            ndc_bounds: rect.to_ndc(self.width, self.height),
            color,
            layer_tag: LAYER_MAIN,
            flags: 0,
            border_width_px: 0.0,
            corner_radius_px,
        });
    }

    /// 中心と半径で円を描く（角丸の半径を辺の半分にした正方形）。
    fn disc(&mut self, cx: f32, cy: f32, r: f32, color: [f32; 4]) {
        self.rect(cx - r, cy - r, 2.0 * r, 2.0 * r, color, r);
    }

    /// 文字列を中央揃えで描く。横に続く画素は 1 つの四角形にまとめる。
    fn text(&mut self, text: &str, center_x: f32, top: f32, pixel: f32, color: [f32; 4]) {
        let mut units = 0.0_f32;
        for (i, _) in text.chars().enumerate() {
            if i > 0 {
                units += f32::from(LETTER_SPACING);
            }
            units += f32::from(GLYPH_COLUMNS);
        }
        let mut left = center_x - units * pixel / 2.0;
        for c in text.chars() {
            if let Some(rows) = glyph(c) {
                for (row, bits) in (0_u8..).zip(rows) {
                    let y = top + f32::from(row) * pixel;
                    let mut col = 0_u8;
                    while col < GLYPH_COLUMNS {
                        let on = |col: u8| bits & (1 << (GLYPH_COLUMNS - 1 - col)) != 0;
                        if !on(col) {
                            col += 1;
                            continue;
                        }
                        let start = col;
                        while col < GLYPH_COLUMNS && on(col) {
                            col += 1;
                        }
                        let x = left + f32::from(start) * pixel;
                        let w = f32::from(col - start) * pixel;
                        self.rect(x, y, w, pixel, color, 0.0);
                    }
                }
            }
            left += f32::from(GLYPH_COLUMNS + LETTER_SPACING) * pixel;
        }
    }
}

/// 起動画面の 1 フレームを作る。`progress` は 0.0〜1.0（範囲外は丸め、NaN は 0）。
///
/// # Errors
/// 幅か高さが 0、または 65535 を超える場合は [`SceneError::InvalidViewport`]。
pub fn boot_screen_frame(width: u32, height: u32, progress: f32) -> Result<SceneFrame, SceneError> {
    let invalid = || SceneError::InvalidViewport {
        width: width.to_string(),
        height: height.to_string(),
    };
    if width == 0 || height == 0 {
        return Err(invalid());
    }
    let w = u16::try_from(width).map(f32::from).map_err(|_| invalid())?;
    let h = u16::try_from(height)
        .map(f32::from)
        .map_err(|_| invalid())?;
    let progress = if progress.is_nan() {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    };

    let unit = w.min(h);
    let mut canvas = Canvas {
        width: w,
        height: h,
        quads: Vec::new(),
    };

    // ロゴ：光の円盤に影の円盤が右上から重なり、三日月と淡い半影が残る
    let (cx, cy) = (w / 2.0, h * 0.40);
    let r = unit * 0.11;
    canvas.disc(cx, cy, r * 1.55, HALO[0]);
    canvas.disc(cx, cy, r * 1.25, HALO[1]);
    canvas.disc(cx, cy, r, BOOT_LIGHT);
    canvas.disc(cx + r * 0.38, cy - r * 0.18, r * 0.92, BOOT_BACKGROUND);

    // 文字
    let pixel = (unit * 0.011).round().max(2.0);
    canvas.text(BOOT_WORDMARK, w / 2.0, h * 0.62, pixel, BOOT_TEXT);

    // 進捗バー
    let bar_w = unit * 0.45;
    let bar_h = (unit * 0.008).round().max(4.0);
    let (bar_x, bar_y) = ((w - bar_w) / 2.0, h * 0.76);
    canvas.rect(bar_x, bar_y, bar_w, bar_h, BOOT_TRACK, bar_h / 2.0);
    if progress > 0.0 {
        let fill = bar_w * progress;
        canvas.rect(
            bar_x,
            bar_y,
            fill,
            bar_h,
            BOOT_PROGRESS,
            (bar_h / 2.0).min(fill / 2.0),
        );
    }

    let instances = canvas.quads;
    Ok(SceneFrame {
        viewport_width: w,
        viewport_height: h,
        buckets: LayerBuckets {
            main_layer: instances.clone(),
            ..LayerBuckets::default()
        },
        instances,
        diff_summary: SceneDiffSummary::default(),
    })
}
