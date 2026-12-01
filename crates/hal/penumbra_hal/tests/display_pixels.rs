//! RGBA8 → XRGB8888 変換（ADR-0042）。デバイス不要の純粋テスト（Miri 対象）。

use penumbra_hal::display::write_xrgb8888;

#[test]
fn rgba_is_swizzled_to_little_endian_xrgb() {
    let src = [
        0x11, 0x22, 0x33, 0x00, // 透明でも X は 0xff
        0xaa, 0xbb, 0xcc, 0xff,
    ];
    let mut dst = [0u8; 8];
    write_xrgb8888(&mut dst, 8, (2, 1), &src, (2, 1));
    assert_eq!(dst, [0x33, 0x22, 0x11, 0xff, 0xcc, 0xbb, 0xaa, 0xff]);
}

#[test]
fn row_padding_in_the_destination_is_left_untouched() {
    // 2x2 の画像を pitch 12（1 行 4 バイトの余白）のバッファへ
    let src = [1u8; 16];
    let mut dst = [0x77u8; 24];
    write_xrgb8888(&mut dst, 12, (2, 2), &src, (2, 2));
    for row in 0..2 {
        let line = &dst[row * 12..row * 12 + 12];
        assert_eq!(&line[..8], &[1, 1, 1, 0xff, 1, 1, 1, 0xff]);
        assert_eq!(&line[8..], &[0x77; 4], "padding of row {row}");
    }
}

#[test]
fn larger_source_is_clipped_to_the_destination() {
    // 3x2 の画像を 2x1 の出力へ
    let src: Vec<u8> = (0..24).collect();
    let mut dst = [0u8; 8];
    write_xrgb8888(&mut dst, 8, (2, 1), &src, (3, 2));
    assert_eq!(dst, [2, 1, 0, 0xff, 6, 5, 4, 0xff]);
}

#[test]
fn smaller_source_leaves_the_rest_of_the_destination() {
    let src = [9u8; 4];
    let mut dst = [0u8; 16];
    write_xrgb8888(&mut dst, 8, (2, 2), &src, (1, 1));
    assert_eq!(&dst[..4], &[9, 9, 9, 0xff]);
    assert!(dst[4..].iter().all(|&b| b == 0));
}

#[test]
fn truncated_buffers_do_not_panic() {
    let src = [5u8; 8];
    let mut dst = [0u8; 6];
    write_xrgb8888(&mut dst, 8, (2, 2), &src, (2, 2));
    assert_eq!(dst, [0; 6]);
}
