//! 起動画面のシーン（純粋関数、Miri 検証対象）。

use penumbra_scene::boot_screen::{
    BOOT_BACKGROUND, BOOT_LIGHT, BOOT_PROGRESS, BOOT_TEXT, BOOT_TRACK, boot_screen_frame,
};
use penumbra_scene::{LAYER_MAIN, QuadInstance, SceneError};

fn with_color(quads: &[QuadInstance], color: [f32; 4]) -> Vec<&QuadInstance> {
    // Compared bit for bit: the scene copies the constants unchanged.
    let bits = color.map(f32::to_bits);
    quads
        .iter()
        .filter(|q| q.color.map(f32::to_bits) == bits)
        .collect()
}

fn ndc_width(q: &QuadInstance) -> f32 {
    q.ndc_bounds[2] - q.ndc_bounds[0]
}

#[test]
fn the_boot_screen_uses_only_the_main_layer_and_stays_on_screen() {
    for (w, h) in [(640, 360), (1920, 1080), (360, 800)] {
        let frame = boot_screen_frame(w, h, 0.5).unwrap();
        assert_ne!(frame.instances.len(), 0);
        assert_eq!(frame.buckets.main_layer, frame.instances);
        assert_eq!(frame.buckets.secure_chrome_layer.len(), 0);
        assert!(!frame.diff_summary.secure_chrome_injected);
        for q in &frame.instances {
            assert_eq!(q.layer_tag, LAYER_MAIN, "{w}x{h}");
            assert_eq!(q.flags, 0, "no interactive or kernel flags");
            for v in q.ndc_bounds {
                assert!(v.is_finite() && (-1.0..=1.0).contains(&v), "{w}x{h}: {q:?}");
            }
        }
    }
}

#[test]
fn the_boot_screen_has_a_logo_a_wordmark_and_a_progress_bar() {
    let frame = boot_screen_frame(1280, 720, 0.25).unwrap();
    let quads = &frame.instances;
    assert_eq!(with_color(quads, BOOT_LIGHT).len(), 1, "the light disc");
    assert_eq!(
        with_color(quads, BOOT_BACKGROUND).len(),
        1,
        "the shadow disc"
    );
    // "PENUMBRA": 8 letters of at least 7 rows each, horizontal runs merged.
    let text = with_color(quads, BOOT_TEXT);
    assert!(text.len() >= 8 * 7, "{}", text.len());
    assert_eq!(with_color(quads, BOOT_TRACK).len(), 1);
    assert_eq!(with_color(quads, BOOT_PROGRESS).len(), 1);
}

#[test]
fn a_tiny_viewport_still_gives_a_finite_frame() {
    // Parts may fall outside a 1x1 screen; the GPU clips them.
    let frame = boot_screen_frame(1, 1, 0.5).unwrap();
    assert!(
        frame
            .instances
            .iter()
            .all(|q| q.ndc_bounds.iter().all(|v| v.is_finite()))
    );
}

#[test]
fn the_progress_bar_follows_the_progress() {
    let track_and_fill = |progress: f32| {
        let frame = boot_screen_frame(800, 600, progress).unwrap();
        let track = ndc_width(with_color(&frame.instances, BOOT_TRACK)[0]);
        let fill = with_color(&frame.instances, BOOT_PROGRESS)
            .first()
            .map_or(0.0, |q| ndc_width(q));
        (track, fill)
    };
    let (track, fill) = track_and_fill(0.5);
    assert!((fill / track - 0.5).abs() < 1e-4);
    let (track, fill) = track_and_fill(1.0);
    assert!((fill - track).abs() < 1e-4);
    // Out of range and NaN are clamped; no fill at 0.
    for progress in [0.0, -3.0, f32::NAN] {
        assert!(
            track_and_fill(progress).1.abs() < f32::EPSILON,
            "{progress}"
        );
    }
    let (track, fill) = track_and_fill(7.0);
    assert!((fill - track).abs() < 1e-4);
}

#[test]
fn an_impossible_viewport_is_refused() {
    for (w, h) in [(0, 600), (800, 0), (70_000, 600), (800, 70_000)] {
        assert!(matches!(
            boot_screen_frame(w, h, 0.5),
            Err(SceneError::InvalidViewport { .. })
        ));
    }
}
