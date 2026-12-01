//! KMS モードのソフトウェアカーソル（ADR-0042）。
//!
//! 画面出力はフレームを CPU でコピーしてから表示するため、コピー済みの RGBA8 バッファに
//! 矢印カーソルを上書きする。ハードウェアカーソルプレーンを使う必要がなく、どのドライバでも動く。

/// 矢印カーソルのビットマップ（`#` = 黒の縁、`.` = 白の塗り、空白 = 透過）。
const ARROW: [&str; 17] = [
    "#",
    "##",
    "#.#",
    "#..#",
    "#...#",
    "#....#",
    "#.....#",
    "#......#",
    "#.......#",
    "#........#",
    "#.....#####",
    "#..#..#",
    "#.# #..#",
    "##  #..#",
    "#    #..#",
    "     #..#",
    "      ##",
];

/// `rgba`（`size` の RGBA8 フレーム）の `at` を先端として矢印カーソルを描く。画面外は描かない。
pub fn draw_cursor(rgba: &mut [u8], size: (u32, u32), at: (f32, f32)) {
    let (width, height) = (i64::from(size.0), i64::from(size.1));
    let (ox, oy) = (at.0.floor() as i64, at.1.floor() as i64);
    for (dy, row) in ARROW.iter().enumerate() {
        for (dx, cell) in row.bytes().enumerate() {
            let color = match cell {
                b'#' => [0, 0, 0, 0xff],
                b'.' => [0xff, 0xff, 0xff, 0xff],
                _ => continue,
            };
            let (x, y) = (ox + dx as i64, oy + dy as i64);
            if x < 0 || y < 0 || x >= width || y >= height {
                continue;
            }
            let idx = ((y * width + x) * 4) as usize;
            if let Some(pixel) = rgba.get_mut(idx..idx + 4) {
                pixel.copy_from_slice(&color);
            }
        }
    }
}
