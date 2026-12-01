//! KMS モードの封鎖ポリシー（`LockdownPolicy::display_session`、ADR-0043）の下で
//! GPU コンポジタが初期化・描画できることを確かめる。
//!
//! 封鎖はプロセス単位で取り消せないため、このバイナリは自分自身を子プロセスとして起動し、
//! 子の中で封鎖してから Vulkan を読み込んで 1 フレーム描画する（`harness = false`）。
//! 親（未封鎖）で GPU アダプタが見つからない環境ではスキップする。

fn main() {
    if cfg!(miri) {
        println!("kms_lockdown_render: skipped under Miri (needs a GPU driver)");
        return;
    }
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    println!("kms_lockdown_render: Linux-only test skipped on this platform");
}

#[cfg(target_os = "linux")]
mod linux {
    use penumbra_capability::CapabilityAuthority;
    use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
    use penumbra_demo::WorkspaceDomain;
    use penumbra_lockdown::{LandlockState, LockdownMode, LockdownPolicy, SeccompState, apply};
    use penumbra_store::OsCoreStore;
    use std::io::ErrorKind;
    use std::process::Command;
    use std::sync::Arc;

    const CHILD_ENV: &str = "PENUMBRA_KMS_LOCKDOWN_CHILD";
    const SUCCESS: &str = "rendered under the display_session lockdown";

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    pub(super) fn main() {
        if std::env::var_os(CHILD_ENV).is_some() {
            child();
            return;
        }

        // 対照：未封鎖で GPU アダプタがなければ、この環境では検証できない
        match runtime().block_on(GpuCompositor::new_headless()) {
            Ok(_) => {}
            Err(CompositorError::NoAdapterAvailable) => {
                println!("kms_lockdown_render: skipped (no wgpu adapter available)");
                return;
            }
            Err(e) => panic!("compositor init failed without lockdown: {e}"),
        }

        let out = Command::new(std::env::current_exe().expect("current exe"))
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains(SUCCESS),
            "child failed ({}):\n{stdout}\n{stderr}",
            out.status
        );
        println!("test compositor_renders_under_display_session_lockdown ... ok");
    }

    fn child() {
        // 1. Vulkan を読み込む前に（単一スレッドのうちに）封鎖する
        let report = apply(&LockdownPolicy::display_session(LockdownMode::BestEffort))
            .expect("apply display_session lockdown");
        assert!(
            matches!(
                report.landlock,
                LandlockState::FullyEnforced | LandlockState::PartiallyEnforced
            ),
            "Landlock must be enforced on the test kernel: {report}"
        );
        assert_eq!(report.seccomp, SeccompState::Enforced, "{report}");

        // 2. 許可していないパスは読めない
        for path in ["/etc/passwd", "/etc/hostname", "/proc/self/environ"] {
            let err = std::fs::read(path).expect_err(path);
            assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{path}: {err}");
        }
        if let Some(home) = std::env::var_os("HOME") {
            let err = std::fs::read_dir(&home).expect_err("home");
            assert_eq!(err.kind(), ErrorKind::PermissionDenied, "home: {err}");
        }

        // 3. 封鎖下で Vulkan ドライバを読み込み、ストアの状態を描画できる
        let rt = runtime();
        rt.block_on(async {
            let mut compositor = GpuCompositor::new_headless()
                .await
                .expect("compositor init under lockdown");
            let authority = Arc::new(CapabilityAuthority::new_ephemeral(
                "kernel",
                penumbra_hal::env::system(),
            ));
            let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(authority, 1, 64);
            let frame = compositor
                .render_from_read_view(&store.read_view(), 320, 200, true)
                .await
                .expect("render under lockdown")
                .expect("forced render produces a frame");
            assert_eq!((frame.width, frame.height), (320, 200));
            assert_eq!(frame.rgba_pixels.len(), 320 * 200 * 4);
            assert!(frame.instance_count > 0);
            store.shutdown().await;
            let _ = handle.await;
        });
        println!("{SUCCESS}");
    }
}
