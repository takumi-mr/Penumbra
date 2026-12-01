//! 画面出力（ADR-0042 / ADR-0056）。
//!
//! - `DisplayOutput`: 出力先の共通の形。`HostPlatform::grant_display` で表示デバイスの Capability になり、
//!   `DeviceHal::present` で使われる。
//! - `KmsDisplay`（Linux）: DRM/KMS。wgpu には `unsafe` なしで DRM に直接描画する手段がないため、
//!   コンポジタがオフスクリーンに描画して読み戻した RGBA8 フレームを、KMS のダムバッファへ
//!   CPU でコピーしてスキャンアウトする。GBM / dma-buf によるゼロコピーは後続の課題。
//! - `MemoryDisplay`: フレームをメモリに残す出力（テスト・ヘッドレス用）。

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

/// 表示されたフレーム（RGBA8 と大きさ）の記録。
type FrameLog = Arc<Mutex<Vec<(Vec<u8>, (u32, u32))>>>;

/// 画面の出力先。
pub trait DisplayOutput {
    /// 出力解像度（ピクセル）。
    fn size(&self) -> (u32, u32);
    /// リフレッシュレート（Hz。不明なら 0）。
    fn refresh_hz(&self) -> u32;
    /// 例: `HDMI-A-1 1920x1080@60 on /dev/dri/card0`。
    fn summary(&self) -> String;
    /// RGBA8 フレームを表示する。出力より大きい部分は切り詰める。
    ///
    /// # Errors
    /// デバイスの失敗。
    fn present(&mut self, rgba: &[u8], size: (u32, u32)) -> io::Result<()>;
}

/// フレームをメモリに残す出力（テスト・ヘッドレス用）。`MemoryDisplayView` から見る。
#[derive(Debug)]
pub struct MemoryDisplay {
    size: (u32, u32),
    frames: FrameLog,
}

/// `MemoryDisplay` に表示されたフレームを見る側。
#[derive(Debug, Clone)]
pub struct MemoryDisplayView {
    frames: FrameLog,
}

impl MemoryDisplay {
    /// `width` x `height` の出力と、表示されたフレームを見る側を作る。
    #[must_use]
    pub fn new(width: u32, height: u32) -> (Self, MemoryDisplayView) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                size: (width, height),
                frames: frames.clone(),
            },
            MemoryDisplayView { frames },
        )
    }
}

impl MemoryDisplayView {
    /// これまでに表示されたフレーム（RGBA8 と大きさ）。
    #[must_use]
    pub fn frames(&self) -> Vec<(Vec<u8>, (u32, u32))> {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DisplayOutput for MemoryDisplay {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn refresh_hz(&self) -> u32 {
        0
    }

    fn summary(&self) -> String {
        format!("memory {}x{}", self.size.0, self.size.1)
    }

    fn present(&mut self, rgba: &[u8], size: (u32, u32)) -> io::Result<()> {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((rgba.to_vec(), size));
        Ok(())
    }
}

/// RGBA8（`[r, g, b, a]`）の画素列を、KMS の `XRGB8888`（リトルエンディアンで
/// `[b, g, r, x]`）へ書き込む。
///
/// `dst_pitch` は出力の 1 行のバイト数（`width * 4` 以上）。大きさが合わない部分は
/// 切り詰め、出力の残りの領域には触れない。
pub fn write_xrgb8888(
    dst: &mut [u8],
    dst_pitch: usize,
    dst_size: (u32, u32),
    src_rgba: &[u8],
    src_size: (u32, u32),
) {
    let width = src_size.0.min(dst_size.0) as usize;
    let height = src_size.1.min(dst_size.1) as usize;
    let src_pitch = src_size.0 as usize * 4;
    for row in 0..height {
        let (Some(src_row), Some(dst_row)) = (
            src_rgba.get(row * src_pitch..row * src_pitch + width * 4),
            dst.get_mut(row * dst_pitch..row * dst_pitch + width * 4),
        ) else {
            break;
        };
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 0xff;
        }
    }
}

#[cfg(all(target_os = "linux", feature = "kms"))]
pub use kms::KmsDisplay;

#[cfg(all(target_os = "linux", feature = "kms"))]
mod kms {
    use super::write_xrgb8888;
    use drm::Device as _;
    use drm::buffer::{Buffer as _, DrmFourcc};
    use drm::control::{
        Device as _, Event, Mode, ModeTypeFlags, PageFlipFlags, connector, crtc, dumbbuffer,
        framebuffer,
    };
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::path::{Path, PathBuf};

    /// DRM デバイス（`/dev/dri/cardN`）。
    #[derive(Debug)]
    struct Card(File);

    impl AsFd for Card {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    impl drm::Device for Card {}
    impl drm::control::Device for Card {}

    /// スキャンアウト用のダムバッファとそのフレームバッファ。
    #[derive(Debug)]
    struct ScanoutBuffer {
        buffer: dumbbuffer::DumbBuffer,
        framebuffer: framebuffer::Handle,
    }

    /// 1 つのコネクタへ全画面を出力する KMS ディスプレイ。
    ///
    /// DRM マスター権限が必要（デスクトップ環境が動いていない仮想コンソールから root で起動する）。
    /// 破棄時に元の CRTC 設定へ戻す。
    pub struct KmsDisplay {
        card: Card,
        path: PathBuf,
        connector: connector::Handle,
        connector_name: String,
        crtc: crtc::Handle,
        mode: Mode,
        buffers: [ScanoutBuffer; 2],
        /// 次に書き込むバッファ（表示中でない方）。
        back: usize,
        flip_pending: bool,
        saved_crtc: crtc::Info,
    }

    impl std::fmt::Debug for KmsDisplay {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("KmsDisplay")
                .field("path", &self.path)
                .field("connector", &self.connector_name)
                .field("mode", &self.mode_summary())
                .finish_non_exhaustive()
        }
    }

    impl KmsDisplay {
        /// `/dev/dri/card*` を順に試し、画面が接続された最初のデバイスを開く。
        ///
        /// # Errors
        /// 使えるデバイスが見つからない場合（各デバイスの失敗理由を含む）。
        pub fn open_first() -> io::Result<Self> {
            let mut cards: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
                .map_err(|e| io::Error::new(e.kind(), format!("cannot list /dev/dri: {e}")))?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("card"))
                })
                .collect();
            cards.sort();
            let mut failures = Vec::new();
            for card in cards {
                match Self::open(&card) {
                    Ok(display) => return Ok(display),
                    Err(e) => failures.push(format!("{}: {e}", card.display())),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no usable DRM device ({})", failures.join("; ")),
            ))
        }

        /// 指定した DRM デバイスを開き、接続中の最初のコネクタへ推奨モードで出力を始める。
        ///
        /// # Errors
        /// デバイスを開けない、接続中のコネクタや使える CRTC がない、または
        /// DRM マスターを取得できない（他の表示サーバーが動いている）場合。
        pub fn open(path: &Path) -> io::Result<Self> {
            let card = Card(OpenOptions::new().read(true).write(true).open(path)?);
            card.acquire_master_lock().map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "cannot become DRM master ({e}); run from a text console with no display server, as root"
                    ),
                )
            })?;

            let resources = card.resource_handles()?;
            let connector = resources
                .connectors()
                .iter()
                .filter_map(|&h| card.get_connector(h, true).ok())
                .find(|c| c.state() == connector::State::Connected && !c.modes().is_empty())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no connected display"))?;
            let mode = *connector
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .unwrap_or(&connector.modes()[0]);
            let crtc = connector
                .encoders()
                .iter()
                .filter_map(|&e| card.get_encoder(e).ok())
                .flat_map(|e| resources.filter_crtcs(e.possible_crtcs()))
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no usable CRTC"))?;
            let saved_crtc = card.get_crtc(crtc)?;

            let (width, height) = mode.size();
            let size = (u32::from(width), u32::from(height));
            let buffers = [
                Self::create_buffer(&card, size)?,
                Self::create_buffer(&card, size)?,
            ];
            card.set_crtc(
                crtc,
                Some(buffers[0].framebuffer),
                (0, 0),
                &[connector.handle()],
                Some(mode),
            )?;

            let connector_name = format!(
                "{}-{}",
                connector.interface().as_str(),
                connector.interface_id()
            );
            Ok(Self {
                card,
                path: path.to_path_buf(),
                connector: connector.handle(),
                connector_name,
                crtc,
                mode,
                buffers,
                back: 1,
                flip_pending: false,
                saved_crtc,
            })
        }

        fn create_buffer(card: &Card, size: (u32, u32)) -> io::Result<ScanoutBuffer> {
            let mut buffer = card.create_dumb_buffer(size, DrmFourcc::Xrgb8888, 32)?;
            {
                // 黒で初期化
                let mut map = card.map_dumb_buffer(&mut buffer)?;
                map.as_mut().fill(0);
            }
            let framebuffer = card.add_framebuffer(&buffer, 24, 32)?;
            Ok(ScanoutBuffer {
                buffer,
                framebuffer,
            })
        }

        /// 出力解像度（ピクセル）。
        #[must_use]
        pub fn size(&self) -> (u32, u32) {
            let (w, h) = self.mode.size();
            (u32::from(w), u32::from(h))
        }

        /// 例: `HDMI-A-1 1920x1080@60`。
        #[must_use]
        pub fn mode_summary(&self) -> String {
            let (w, h) = self.mode.size();
            format!(
                "{} {w}x{h}@{} on {}",
                self.connector_name,
                self.mode.vrefresh(),
                self.path.display()
            )
        }

        /// RGBA8 フレームを表示する。前回のページフリップの完了（垂直同期）を待ってから
        /// 裏バッファへ書き込み、フリップを要求する。
        ///
        /// # Errors
        /// バッファのマップやページフリップに失敗した場合。
        pub fn present(&mut self, rgba: &[u8], size: (u32, u32)) -> io::Result<()> {
            self.wait_for_flip()?;
            let dst_size = self.size();
            let back = &mut self.buffers[self.back];
            let pitch = back.buffer.pitch() as usize;
            {
                let mut map = self.card.map_dumb_buffer(&mut back.buffer)?;
                write_xrgb8888(map.as_mut(), pitch, dst_size, rgba, size);
            }
            self.card
                .page_flip(self.crtc, back.framebuffer, PageFlipFlags::EVENT, None)?;
            self.flip_pending = true;
            self.back = 1 - self.back;
            Ok(())
        }

        fn wait_for_flip(&mut self) -> io::Result<()> {
            while self.flip_pending {
                for event in self.card.receive_events()? {
                    if matches!(event, Event::PageFlip(_)) {
                        self.flip_pending = false;
                    }
                }
            }
            Ok(())
        }
    }

    impl super::DisplayOutput for KmsDisplay {
        fn size(&self) -> (u32, u32) {
            KmsDisplay::size(self)
        }

        fn refresh_hz(&self) -> u32 {
            self.mode.vrefresh()
        }

        fn summary(&self) -> String {
            self.mode_summary()
        }

        fn present(&mut self, rgba: &[u8], size: (u32, u32)) -> io::Result<()> {
            KmsDisplay::present(self, rgba, size)
        }
    }

    impl Drop for KmsDisplay {
        fn drop(&mut self) {
            let _ = self.wait_for_flip();
            // 起動前の表示（コンソール）へ戻す
            let _ = self.card.set_crtc(
                self.crtc,
                self.saved_crtc.framebuffer(),
                self.saved_crtc.position(),
                &[self.connector],
                self.saved_crtc.mode(),
            );
            for scanout in &self.buffers {
                let _ = self.card.destroy_framebuffer(scanout.framebuffer);
            }
            let _ = self.card.release_master_lock();
        }
    }
}
