//! 5x7 のビットマップ文字で文字列を描く。
//!
//! コンポジタは四角形しか描けないため、文字はグリフの画素を四角形で組む（横に続く画素は 1 つに
//! まとめる）。大文字・数字・よく使う記号だけを持ち、小文字は大文字として描く。持たない文字は空白になる。
//! 外部のフォントやラスタライザに依存しない。

use crate::layout_engine::LayoutRect;
use crate::scene_ir::{LAYER_MAIN, QuadInstance, SceneFrame};

/// グリフの幅（画素）。
pub const GLYPH_COLUMNS: u8 = 5;
/// グリフの高さ（画素）。
pub const GLYPH_ROWS: u8 = 7;

/// 下端の状態表示の高さ（px）。
pub const STATUS_BAR_HEIGHT: f32 = 28.0;
/// 下端の状態表示の背景色。
pub const STATUS_BAR_BACKGROUND: [f32; 4] = [0.10, 0.12, 0.17, 1.0];
/// 下端の状態表示の文字色。
pub const STATUS_BAR_TEXT: [f32; 4] = [0.80, 0.84, 0.90, 1.0];

/// 5x7 のグリフ。各行の下位 5 ビットが左から右の画素。
#[must_use]
#[rustfmt::skip]
pub fn glyph(c: char) -> Option<[u8; 7]> {
    Some(match c.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b00100, 0b01000],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        '/' => [0b00000, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '#' => [0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        '&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        '\'' => [0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        '?' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        '>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        '<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        '%' => [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
        '*' => [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000],
        _ => return None,
    })
}

/// 文字の大きさと間隔。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    /// グリフの 1 画素の大きさ（px）。
    pub pixel: f32,
    /// 文字の間の空き（グリフの画素数）。
    pub letter_spacing: u8,
}

impl TextStyle {
    /// 画面の UI 用（1 画素 2px、間隔 1 画素。1 文字 12px）。
    pub const UI: Self = Self {
        pixel: 2.0,
        letter_spacing: 1,
    };

    /// 1 文字ぶんの送り幅（px）。
    #[must_use]
    pub fn advance(self) -> f32 {
        f32::from(GLYPH_COLUMNS + self.letter_spacing) * self.pixel
    }

    /// 1 行の高さ（px）。
    #[must_use]
    pub fn line_height(self) -> f32 {
        f32::from(GLYPH_ROWS) * self.pixel
    }

    /// 文字列の幅（px）。末尾の文字間は含めない。
    #[must_use]
    pub fn width(self, text: &str) -> f32 {
        let n = text.chars().count();
        if n == 0 {
            return 0.0;
        }
        let n = u16::try_from(n).map_or(f32::from(u16::MAX), f32::from);
        n * self.advance() - f32::from(self.letter_spacing) * self.pixel
    }

    /// 幅 `max_width` に収まる文字数。
    #[must_use]
    pub fn max_chars(self, max_width: f32) -> usize {
        let mut n = 0_usize;
        let mut width = f32::from(GLYPH_COLUMNS) * self.pixel;
        while width <= max_width && n < usize::from(u16::MAX) {
            n += 1;
            width += self.advance();
        }
        n
    }
}

/// 幅に収まらない文字列を切り詰め、末尾を `..` にする。
#[must_use]
pub fn fit(text: &str, style: TextStyle, max_width: f32) -> String {
    let max = style.max_chars(max_width);
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max < 3 {
        return text.chars().take(max).collect();
    }
    let mut out: String = text.chars().take(max - 2).collect();
    out.push_str("..");
    out
}

/// 単語の境目で `max_lines` 行までに折り返す。収まらない分は最終行を [`fit`] で切り詰める。
#[must_use]
pub fn wrap(text: &str, style: TextStyle, max_width: f32, max_lines: usize) -> Vec<String> {
    if max_lines <= 1 {
        return vec![fit(text, style, max_width)];
    }
    let max = style.max_chars(max_width);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let candidate_len = if current.is_empty() {
            word.chars().count()
        } else {
            current.chars().count() + 1 + word.chars().count()
        };
        if candidate_len <= max || current.is_empty() {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
            continue;
        }
        lines.push(std::mem::take(&mut current));
        current.push_str(word);
        if lines.len() + 1 == max_lines {
            // 最終行：残りをすべて連ねて切り詰める
            for rest in words.by_ref() {
                current.push(' ');
                current.push_str(rest);
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines.truncate(max_lines.max(1));
    lines
        .into_iter()
        .map(|l| fit(&l, style, max_width))
        .collect()
}

/// 文字列を描く四角形を `out` に足す。`(x, y)` は 1 文字目の左上（px）。
pub fn push_text(
    out: &mut Vec<QuadInstance>,
    text: &str,
    (x, y): (f32, f32),
    style: TextStyle,
    color: [f32; 4],
    (layer_tag, flags): (u32, u32),
    (viewport_width, viewport_height): (f32, f32),
) {
    let pixel = style.pixel;
    let mut left = x;
    for c in text.chars() {
        if let Some(rows) = glyph(c) {
            for (row, bits) in (0_u8..).zip(rows) {
                let top = y + f32::from(row) * pixel;
                let on = |col: u8| bits & (1 << (GLYPH_COLUMNS - 1 - col)) != 0;
                let mut col = 0_u8;
                while col < GLYPH_COLUMNS {
                    if !on(col) {
                        col += 1;
                        continue;
                    }
                    let start = col;
                    while col < GLYPH_COLUMNS && on(col) {
                        col += 1;
                    }
                    let rect = LayoutRect {
                        x: left + f32::from(start) * pixel,
                        y: top,
                        width: f32::from(col - start) * pixel,
                        height: pixel,
                    };
                    out.push(QuadInstance {
                        ndc_bounds: rect.to_ndc(viewport_width, viewport_height),
                        color,
                        layer_tag,
                        flags,
                        border_width_px: 0.0,
                        corner_radius_px: 0.0,
                    });
                }
            }
        }
        left += style.advance();
    }
}

/// 承認枠に出す、承認の対象を示す文言。
#[must_use]
pub fn approval_target_text(app_title: &str) -> String {
    format!("REQUESTED BY {app_title}")
}

impl SceneFrame {
    /// 画面の下端に 1 行の状態表示（Layer 0）を足す。Layer 1・2 はその上に重なる。
    ///
    /// `Secure Chrome` の承認待ち（`secure_chrome_injected`）の間は何も足さない。承認枠に隠れるうえ、
    /// アプリに由来する文字を承認枠の際に出さないため。
    pub fn add_status_line(&mut self, text: &str) {
        if self.diff_summary.secure_chrome_injected {
            return;
        }
        let (w, h) = (self.viewport_width, self.viewport_height);
        let viewport = (w, h);
        let bar = LayoutRect {
            x: 0.0,
            y: (h - STATUS_BAR_HEIGHT).max(0.0),
            width: w,
            height: STATUS_BAR_HEIGHT.min(h),
        };
        let main = &mut self.buckets.main_layer;
        main.push(QuadInstance {
            ndc_bounds: bar.to_ndc(w, h),
            color: STATUS_BAR_BACKGROUND,
            layer_tag: LAYER_MAIN,
            flags: 0,
            border_width_px: 0.0,
            corner_radius_px: 0.0,
        });
        let style = TextStyle::UI;
        let padding = 12.0;
        let line = fit(text, style, w - 2.0 * padding);
        let y = bar.y + ((bar.height - style.line_height()) / 2.0).round();
        push_text(
            main,
            &line,
            (padding, y),
            style,
            STATUS_BAR_TEXT,
            (LAYER_MAIN, 0),
            viewport,
        );
        self.rebuild_instances();
    }

    /// 承認枠（`Secure Chrome`）の中、承認ボタンの行の下に、承認の対象を示す 1 行を足す。
    ///
    /// 文字はカーネルが決めたもの（[`approval_target_text`]。アプリの名前はアプリ自身ではなく、
    /// アプリを登録する側が付ける）だけを渡すこと。警告枠が最後に描かれる順序は保つ。
    pub fn add_approval_target(&mut self, gate: LayoutRect, text: &str) {
        const PADDING: f32 = 16.0;
        const BUTTON_ROW: f32 = 40.0;
        if !self.diff_summary.secure_chrome_injected {
            return;
        }
        let style = TextStyle::UI;
        let line = fit(text, style, gate.width - 2.0 * PADDING);
        let mut quads = Vec::new();
        push_text(
            &mut quads,
            &line,
            (gate.x + PADDING, gate.y + PADDING + BUTTON_ROW + 12.0),
            style,
            crate::scene_ir::SECURE_CHROME_TEXT,
            (crate::scene_ir::LAYER_SECURE_CHROME, 0),
            (self.viewport_width, self.viewport_height),
        );
        // 外周の警告枠（最後の 4 枚）の手前に入れる
        let layer = &mut self.buckets.secure_chrome_layer;
        let at = layer.len().saturating_sub(4);
        layer.splice(at..at, quads);
        self.rebuild_instances();
    }

    /// `buckets` から `instances`（Layer 0 → 1 → 2 の順）を作り直す。
    pub(crate) fn rebuild_instances(&mut self) {
        let b = &self.buckets;
        let mut instances = Vec::with_capacity(
            b.main_layer.len() + b.shadow_diff_layer.len() + b.secure_chrome_layer.len(),
        );
        instances.extend_from_slice(&b.main_layer);
        instances.extend_from_slice(&b.shadow_diff_layer);
        instances.extend_from_slice(&b.secure_chrome_layer);
        self.instances = instances;
    }
}
