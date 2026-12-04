//! 起動画面を GPU で実際に描画し、ロゴ・進捗バー・背景の画素を確かめる。

use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
use penumbra_scene::boot_screen::boot_screen_frame;

#[tokio::test]
#[cfg_attr(miri, ignore = "requires wgpu GPU/driver unsupported under Miri")]
async fn the_boot_screen_renders_a_logo_and_a_progress_bar() {
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => return,
        Err(err) => panic!("unexpected wgpu headless initialization error: {err}"),
    };
    // 640x360: the logo is centred at (320, 144), the bar spans x 239..401 at y 274..278.
    let frame = boot_screen_frame(640, 360, 0.5).unwrap();
    let out = compositor.render_scene_headless(&frame).await.unwrap();
    assert_eq!((out.width, out.height), (640, 360));
    assert!(!out.secure_chrome_active);

    let px = |x, y| out.pixel_at(x, y).unwrap();
    let background = px(4, 4);
    assert!(background[0] < 40 && background[2] < 50, "{background:?}");
    let lit = px(290, 144);
    assert!(
        lit[0] > 200 && lit[1] > 150,
        "the lit side of the logo: {lit:?}"
    );
    let shaded = px(340, 136);
    assert!(
        shaded[0] < 60,
        "the shadow disc covers the right side: {shaded:?}"
    );
    let filled = px(260, 275);
    assert!(filled[0] > 180, "the filled half of the bar: {filled:?}");
    let empty = px(380, 275);
    assert!(
        empty[0] > background[0] && empty[0] < 90,
        "the empty half: {empty:?}"
    );
}
