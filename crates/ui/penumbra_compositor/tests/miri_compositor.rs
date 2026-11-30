//! コンポジタの Dirty 追跡・WGSL 契約とフレームスナップショットの Miri 検証。

use penumbra_compositor::frame_snapshot::{FrameSignature, SnapshotError, SnapshotTolerance};
use penumbra_compositor::gpu_compositor::{DirtyFrameTracker, GpuCompositor, RenderedFrame};
use penumbra_core::core_types::Revision;

#[test]
fn miri_compositor_dirty_tracker_and_wgsl_contract() {
    let mut tracker = DirtyFrameTracker::default();
    assert!(tracker.needs_render(Revision(0), 0, (1280, 720)));

    tracker.record_rendered(Revision(0), 0, (1280, 720), 12);
    assert!(!tracker.needs_render(Revision(0), 0, (1280, 720)));
    tracker.record_skipped();
    assert_eq!(tracker.stats().frames_rendered, 1);
    assert_eq!(tracker.stats().frames_skipped_clean, 1);
    assert_eq!(tracker.stats().last_instance_count, 12);

    // リビジョン変化・Shadow フィンガープリント変化・リサイズはいずれも再描画を要求
    assert!(tracker.needs_render(Revision(1), 0, (1280, 720)));
    assert!(tracker.needs_render(Revision(0), 42, (1280, 720)));
    assert!(tracker.needs_render(Revision(0), 0, (800, 600)));

    // WGSL シェーダ契約の検証
    assert!(GpuCompositor::SHADER_WGSL.contains("fn vs_main"));
    assert!(GpuCompositor::SHADER_WGSL.contains("fn fs_main"));
    assert!(GpuCompositor::SHADER_WGSL.contains("ndc_bounds"));
    assert!(GpuCompositor::SHADER_WGSL.contains("layer_tag"));

    // RenderedFrame::pixel_at の境界チェック
    let frame = RenderedFrame {
        width: 2,
        height: 2,
        rgba_pixels: vec![
            10, 20, 30, 255, // (0, 0)
            40, 50, 60, 255, // (1, 0)
            70, 80, 90, 255, // (0, 1)
            100, 110, 120, 255, // (1, 1)
        ],
        instance_count: 1,
        secure_chrome_active: false,
    };
    assert_eq!(frame.pixel_at(0, 0), Some([10, 20, 30, 255]));
    assert_eq!(frame.pixel_at(1, 1), Some([100, 110, 120, 255]));
    assert_eq!(frame.pixel_at(2, 0), None);
    assert_eq!(frame.pixel_at(0, 2), None);
}

#[test]
fn miri_frame_snapshot_grid_averaging_parsing_and_tolerance() {
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            let offset = (y * 4 + x) * 4;
            let color = match (x < 2, y < 2) {
                (true, true) => [255, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 255, 255],
            };
            rgba[offset..offset + 4].copy_from_slice(&color);
        }
    }

    let sig = FrameSignature::from_rgba(4, 4, &rgba, 2, 2).expect("valid signature");
    assert_eq!(sig.cell(0, 0), Some([255, 0, 0, 255]));
    assert_eq!(sig.cell(1, 0), Some([0, 255, 0, 255]));
    assert_eq!(sig.cell(0, 1), Some([0, 0, 255, 255]));
    assert_eq!(sig.cell(1, 1), Some([255, 255, 255, 255]));
    assert_eq!(sig.cell(2, 0), None);

    let text = sig.to_text();
    let expected_text = "# penumbra frame snapshot v1\n\
                         source 4x4\n\
                         grid 2x2\n\
                         ff0000ff 00ff00ff\n\
                         0000ffff ffffffff\n";
    assert_eq!(text, expected_text);

    let parsed = FrameSignature::parse(&text).expect("parse must succeed");
    assert_eq!(parsed, sig);

    // 大文字 hex や CRLF も正常にパースできることを確認
    let uppercase_crlf = "# penumbra frame snapshot v1\r\n\
                          source 4x4\r\n\
                          grid 2x2\r\n\
                          FF0000FF 00FF00FF\r\n\
                          0000FFFF FFFFFFFF\r\n";
    let parsed_upper = FrameSignature::parse(uppercase_crlf).expect("parse uppercase CRLF");
    assert_eq!(parsed_upper, sig);

    let default_tol = SnapshotTolerance::default();

    let diff_self = sig.compare(&parsed, &default_tol);
    assert!(diff_self.passed(&default_tol));
    assert_eq!(diff_self.mismatched_cells.len(), 0);
    assert_eq!(diff_self.max_channel_delta, 0);

    let mut close_sig = sig.clone();
    close_sig.cells[0] = [240, 5, 0, 255];
    let diff_close = sig.compare(&close_sig, &default_tol);
    assert!(diff_close.passed(&default_tol));
    assert_eq!(diff_close.mismatched_cells.len(), 0);
    assert_eq!(diff_close.max_channel_delta, 15);

    let mut over_sig = sig.clone();
    over_sig.cells[0] = [200, 0, 0, 255];
    let diff_over = sig.compare(&over_sig, &default_tol);
    assert_eq!(diff_over.mismatched_cells.len(), 1);
    assert_eq!(diff_over.max_channel_delta, 55);
    assert!(diff_over.passed(&default_tol));

    let mut corrupt_sig = sig.clone();
    corrupt_sig.cells[0] = [100, 0, 0, 255];
    let diff_corrupt = sig.compare(&corrupt_sig, &default_tol);
    assert!(!diff_corrupt.passed(&default_tol));
    assert_eq!(diff_corrupt.max_channel_delta, 155);

    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba[..10], 2, 2),
        Err(SnapshotError::PixelBufferSize {
            expected: 64,
            actual: 10
        })
    ));

    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba, 0, 2),
        Err(SnapshotError::InvalidGrid {
            cols: 0,
            rows: 2,
            width: 4,
            height: 4
        })
    ));
    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba, 5, 2),
        Err(SnapshotError::InvalidGrid {
            cols: 5,
            rows: 2,
            width: 4,
            height: 4
        })
    ));

    assert!(matches!(
        FrameSignature::parse("invalid header line\n"),
        Err(SnapshotError::Parse { line: 1, .. })
    ));
    assert!(matches!(
        FrameSignature::parse("# penumbra frame snapshot v1\nsource invalid\n"),
        Err(SnapshotError::Parse { line: 2, .. })
    ));
    assert!(matches!(
        FrameSignature::parse("# penumbra frame snapshot v1\nsource 4x4\ngrid 2x2\nFF0000FF\n"),
        Err(SnapshotError::Parse { .. })
    ));
}
