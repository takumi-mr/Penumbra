//! ボタンの名前と下端の状態表示を GPU で実際に描画して確かめる。

use penumbra_capability::CapabilityAuthority;
use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor, RenderedFrame};
use penumbra_demo::WorkspaceDomain;
use penumbra_scene::text::STATUS_BAR_HEIGHT;
use penumbra_store::OsCoreStore;
use std::sync::Arc;

/// 矩形の中で、ほぼ白い（文字の）画素の数。
fn bright_pixels(frame: &RenderedFrame, x0: u32, y0: u32, w: u32, h: u32) -> usize {
    (y0..y0 + h)
        .flat_map(|y| (x0..x0 + w).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            frame
                .pixel_at(x, y)
                .is_some_and(|p| p[0] > 200 && p[1] > 200 && p[2] > 200)
        })
        .count()
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires wgpu GPU/driver unsupported under Miri")]
async fn labels_and_the_status_line_are_drawn_and_redrawn_on_change() {
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => return,
        Err(err) => panic!("unexpected wgpu headless initialization error: {err}"),
    };
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(authority, 1, 64);
    let view = store.read_view();
    let (w, h) = (1280, 720);

    let plain = compositor
        .render_from_read_view(&view, w, h, true)
        .await
        .unwrap()
        .expect("forced render");
    // The first button carries its name in light text.
    let button = compositor
        .layout_engine()
        .node_rect("btn:workspace.inspect_summary")
        .unwrap()
        .rect;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (bx, by, bw, bh) = (
        button.x as u32,
        button.y as u32,
        button.width as u32,
        button.height as u32,
    );
    assert!(
        bright_pixels(&plain, bx, by, bw, bh) > 50,
        "the button label"
    );
    let bar_top = h - STATUS_BAR_HEIGHT as u32;
    assert_eq!(
        bright_pixels(&plain, 0, bar_top, w, h - bar_top),
        0,
        "no status line yet"
    );

    // Nothing changed: the frame is skipped.
    assert!(
        compositor
            .render_from_read_view(&view, w, h, false)
            .await
            .unwrap()
            .is_none()
    );
    // A new status line alone triggers a redraw.
    compositor.set_status_line(Some("Ready | Rev 0".to_string()));
    assert!(compositor.check_needs_render(&view, w, h));
    let with_status = compositor
        .render_from_read_view(&view, w, h, false)
        .await
        .unwrap()
        .expect("the status line changed");
    let bar = with_status.pixel_at(w - 4, h - 4).unwrap();
    let background = plain.pixel_at(w - 4, h - 4).unwrap();
    assert_ne!(bar, background, "the status bar background");
    let status_text = with_status
        .rgba_pixels
        .chunks(4)
        .skip((bar_top * w) as usize)
        .filter(|p| p[0] > 150 && p[1] > 150)
        .count();
    assert!(status_text > 50, "the status text: {status_text}");
    // The same line again does not redraw.
    compositor.set_status_line(Some("Ready | Rev 0".to_string()));
    assert!(!compositor.check_needs_render(&view, w, h));

    store.shutdown().await;
    let _ = handle.await;
}
