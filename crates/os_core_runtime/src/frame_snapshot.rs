//! ヘッドレス GPU フレーム回帰テスト用の粗グリッド・テキストスナップショット。
//!
//! RGBA8 フレームを `grid_cols x grid_rows` のセルへ分割し、各セルの平均色を
//! `RRGGBBAA` の 16 進トークンとして保存する。セル平均により、GPU ドライバ
//! （ハードウェア / lavapipe / WARP）間の 1px 単位のエッジ差やハッチング位相差を吸収しつつ、
//! レイアウト・配色・レイヤー合成の退行を検出する。外部クレートや `unsafe` は使わない。

use crate::gpu_compositor::RenderedFrame;
use std::fmt::Write as _;
use thiserror::Error;

/// スナップショットファイルの先頭行（フォーマット識別子）。
pub const FRAME_SNAPSHOT_HEADER: &str = "# penumbra frame snapshot v1";

/// スナップショットの生成・解析で発生するエラー。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    #[error("invalid grid {cols}x{rows} for a {width}x{height} frame")]
    InvalidGrid {
        cols: u32,
        rows: u32,
        width: u32,
        height: u32,
    },
    #[error("pixel buffer has {actual} bytes, expected {expected}")]
    PixelBufferSize { expected: usize, actual: usize },
    #[error("snapshot parse error at line {line}: {reason}")]
    Parse { line: usize, reason: String },
}

/// 比較時の許容誤差。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotTolerance {
    /// セル平均色の 1 チャネルあたりの許容差。
    pub per_channel: u8,
    /// `per_channel` を超えてもよいセル数の上限。
    pub max_mismatched_cells: usize,
    /// どのセルでも超えてはならない絶対上限（レイヤー欠落など大きな退行の検出用）。
    pub hard_limit: u8,
}

impl Default for SnapshotTolerance {
    fn default() -> Self {
        Self {
            per_channel: 24,
            max_mismatched_cells: 4,
            hard_limit: 64,
        }
    }
}

/// 許容差を超えた 1 セルの情報。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMismatch {
    pub col: u32,
    pub row: u32,
    pub expected: [u8; 4],
    pub actual: [u8; 4],
    pub max_delta: u8,
}

/// 2 つのスナップショットの比較結果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotDiff {
    /// グリッドまたは元解像度が一致しない場合の説明。
    pub dimension_mismatch: Option<String>,
    /// `per_channel` を超えたセル。
    pub mismatched_cells: Vec<CellMismatch>,
    /// 全セル中で最大のチャネル差。
    pub max_channel_delta: u8,
}

impl SnapshotDiff {
    /// 許容誤差内に収まっているか判定する。
    pub fn passed(&self, tolerance: &SnapshotTolerance) -> bool {
        self.dimension_mismatch.is_none()
            && self.mismatched_cells.len() <= tolerance.max_mismatched_cells
            && self.max_channel_delta <= tolerance.hard_limit
    }

    /// 人間が読める差分サマリー（先頭 `limit` セル分）。
    pub fn summary(&self, limit: usize) -> String {
        if let Some(reason) = &self.dimension_mismatch {
            return format!("dimension mismatch: {reason}");
        }
        let mut out = format!(
            "{} cell(s) over tolerance, max channel delta {}",
            self.mismatched_cells.len(),
            self.max_channel_delta
        );
        for m in self.mismatched_cells.iter().take(limit) {
            let _ = write!(
                out,
                "\n  cell ({}, {}): expected {} actual {} (delta {})",
                m.col,
                m.row,
                hex_token(m.expected),
                hex_token(m.actual),
                m.max_delta
            );
        }
        out
    }
}

/// RGBA8 フレームの粗グリッド平均色シグネチャ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSignature {
    pub source_width: u32,
    pub source_height: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    /// 行優先（row-major）のセル平均色。
    pub cells: Vec<[u8; 4]>,
}

impl FrameSignature {
    /// RGBA8 ピクセル列から粗グリッドのシグネチャを計算する。
    /// セル `(c, r)` は `x in [c*W/cols, (c+1)*W/cols)`, `y in [r*H/rows, (r+1)*H/rows)` を覆う。
    pub fn from_rgba(
        width: u32,
        height: u32,
        rgba: &[u8],
        grid_cols: u32,
        grid_rows: u32,
    ) -> Result<Self, SnapshotError> {
        if grid_cols == 0 || grid_rows == 0 || grid_cols > width || grid_rows > height {
            return Err(SnapshotError::InvalidGrid {
                cols: grid_cols,
                rows: grid_rows,
                width,
                height,
            });
        }
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() != expected {
            return Err(SnapshotError::PixelBufferSize {
                expected,
                actual: rgba.len(),
            });
        }

        let w = u64::from(width);
        let h = u64::from(height);
        let cols = u64::from(grid_cols);
        let rows = u64::from(grid_rows);
        let mut cells = Vec::with_capacity((grid_cols as usize) * (grid_rows as usize));

        for r in 0..rows {
            let y0 = r * h / rows;
            let y1 = (r + 1) * h / rows;
            for c in 0..cols {
                let x0 = c * w / cols;
                let x1 = (c + 1) * w / cols;
                let mut sums = [0_u64; 4];
                for y in y0..y1 {
                    let row_base = y * w;
                    for x in x0..x1 {
                        let idx = ((row_base + x) * 4) as usize;
                        for (ch, sum) in sums.iter_mut().enumerate() {
                            *sum += u64::from(rgba[idx + ch]);
                        }
                    }
                }
                let n = (x1 - x0) * (y1 - y0);
                let mut avg = [0_u8; 4];
                for (dst, sum) in avg.iter_mut().zip(sums) {
                    // 四捨五入した平均（n >= 1 は grid <= 解像度の検証で保証済み）
                    *dst = u8::try_from((sum + n / 2) / n).unwrap_or(u8::MAX);
                }
                cells.push(avg);
            }
        }

        Ok(Self {
            source_width: width,
            source_height: height,
            grid_cols,
            grid_rows,
            cells,
        })
    }

    /// `GpuCompositor` のヘッドレス描画結果からシグネチャを計算する。
    pub fn from_frame(
        frame: &RenderedFrame,
        grid_cols: u32,
        grid_rows: u32,
    ) -> Result<Self, SnapshotError> {
        Self::from_rgba(
            frame.width,
            frame.height,
            &frame.rgba_pixels,
            grid_cols,
            grid_rows,
        )
    }

    /// セル `(col, row)` の平均色。
    pub fn cell(&self, col: u32, row: u32) -> Option<[u8; 4]> {
        if col >= self.grid_cols || row >= self.grid_rows {
            return None;
        }
        self.cells
            .get((row as usize) * (self.grid_cols as usize) + col as usize)
            .copied()
    }

    /// 差分レビューしやすい LF 区切りテキストへ直列化する。
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(FRAME_SNAPSHOT_HEADER);
        out.push('\n');
        let _ = writeln!(out, "source {}x{}", self.source_width, self.source_height);
        let _ = writeln!(out, "grid {}x{}", self.grid_cols, self.grid_rows);
        for row in self.cells.chunks(self.grid_cols as usize) {
            let tokens: Vec<String> = row.iter().map(|c| hex_token(*c)).collect();
            out.push_str(&tokens.join(" "));
            out.push('\n');
        }
        out
    }

    /// `to_text` 形式を解析する（CRLF も許容）。
    pub fn parse(text: &str) -> Result<Self, SnapshotError> {
        let mut lines = text.lines().map(|l| l.trim_end_matches('\r')).enumerate();

        let parse_err = |line: usize, reason: &str| SnapshotError::Parse {
            line: line + 1,
            reason: reason.to_string(),
        };

        match lines.next() {
            Some((_, l)) if l == FRAME_SNAPSHOT_HEADER => {}
            Some((i, _)) => return Err(parse_err(i, "missing snapshot header")),
            None => return Err(parse_err(0, "empty snapshot")),
        }

        let (source_width, source_height) = match lines.next() {
            Some((i, l)) => {
                parse_dims(l, "source").ok_or_else(|| parse_err(i, "bad source line"))?
            }
            None => return Err(parse_err(1, "missing source line")),
        };
        let (grid_cols, grid_rows) = match lines.next() {
            Some((i, l)) => parse_dims(l, "grid").ok_or_else(|| parse_err(i, "bad grid line"))?,
            None => return Err(parse_err(2, "missing grid line")),
        };
        if grid_cols == 0 || grid_rows == 0 {
            return Err(parse_err(2, "grid must be non-zero"));
        }

        let mut cells = Vec::with_capacity((grid_cols as usize) * (grid_rows as usize));
        let mut row_count = 0_u32;
        for (i, line) in lines {
            if line.trim().is_empty() {
                continue;
            }
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.len() != grid_cols as usize {
                return Err(parse_err(
                    i,
                    &format!("expected {grid_cols} cells, found {}", tokens.len()),
                ));
            }
            for tok in tokens {
                cells.push(parse_hex_token(tok).ok_or_else(|| parse_err(i, "bad hex cell"))?);
            }
            row_count += 1;
        }
        if row_count != grid_rows {
            return Err(parse_err(
                3,
                &format!("expected {grid_rows} rows, found {row_count}"),
            ));
        }

        Ok(Self {
            source_width,
            source_height,
            grid_cols,
            grid_rows,
            cells,
        })
    }

    /// `self` を期待値（golden）として `actual` と比較する。
    pub fn compare(&self, actual: &Self, tolerance: &SnapshotTolerance) -> SnapshotDiff {
        if (self.source_width, self.source_height) != (actual.source_width, actual.source_height)
            || (self.grid_cols, self.grid_rows) != (actual.grid_cols, actual.grid_rows)
        {
            return SnapshotDiff {
                dimension_mismatch: Some(format!(
                    "expected source {}x{} grid {}x{}, actual source {}x{} grid {}x{}",
                    self.source_width,
                    self.source_height,
                    self.grid_cols,
                    self.grid_rows,
                    actual.source_width,
                    actual.source_height,
                    actual.grid_cols,
                    actual.grid_rows
                )),
                ..SnapshotDiff::default()
            };
        }

        let mut diff = SnapshotDiff::default();
        for (idx, (exp, act)) in self.cells.iter().zip(&actual.cells).enumerate() {
            let max_delta = exp
                .iter()
                .zip(act)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            diff.max_channel_delta = diff.max_channel_delta.max(max_delta);
            if max_delta > tolerance.per_channel {
                let idx = idx as u32;
                diff.mismatched_cells.push(CellMismatch {
                    col: idx % self.grid_cols,
                    row: idx / self.grid_cols,
                    expected: *exp,
                    actual: *act,
                    max_delta,
                });
            }
        }
        diff
    }
}

fn hex_token(c: [u8; 4]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
}

fn parse_hex_token(tok: &str) -> Option<[u8; 4]> {
    if tok.len() != 8 || !tok.is_ascii() {
        return None;
    }
    let mut out = [0_u8; 4];
    for (i, dst) in out.iter_mut().enumerate() {
        *dst = u8::from_str_radix(tok.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn parse_dims(line: &str, key: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix(key)?.strip_prefix(' ')?;
    let (w, h) = rest.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}
