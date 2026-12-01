//! 物理入力デバイス（ADR-0042）。
//!
//! バックエンドに依存しない `InputEvent` と `InputSource` を定義する。現在の実装は
//! libinput（`LibinputSource`、Linux のみ）。将来は純 Rust の evdev バックエンドを
//! 同じ trait で追加し、段階的に置き換える。
//!
//! ここで生成されるイベントは物理デバイス由来であり、シェルはこれだけを
//! `Origin::Human` の操作として扱う（AI やアプリは合成できない）。

use std::io;
use std::time::Duration;

/// Linux の evdev キーコード（`linux/input-event-codes.h`）。libinput と evdev の
/// どちらのバックエンドでも同じ値になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCode(pub u32);

impl KeyCode {
    pub const ESC: Self = Self(1);
    pub const Q: Self = Self(16);
    pub const Y: Self = Self(21);
    pub const P: Self = Self(25);
    pub const ENTER: Self = Self(28);
    pub const A: Self = Self(30);
    pub const N: Self = Self(49);
    pub const KP_ENTER: Self = Self(96);
}

/// ポインタのボタン。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    /// その他のボタン（evdev の `BTN_*` コード）。
    Other(u32),
}

impl PointerButton {
    /// evdev の `BTN_*` コードから変換する。
    #[must_use]
    pub fn from_evdev_code(code: u32) -> Self {
        match code {
            0x110 => Self::Left,
            0x111 => Self::Right,
            0x112 => Self::Middle,
            other => Self::Other(other),
        }
    }
}

/// バックエンドに依存しない入力イベント。
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// 相対移動（マウス・タッチパッド）。単位はバックエンドが加速を適用した後のピクセル相当。
    PointerMotion {
        dx: f64,
        dy: f64,
    },
    /// 絶対位置（タブレット・タッチスクリーン・仮想マシンのポインタ）。各軸 `0.0..=1.0` に正規化。
    PointerMotionAbsolute {
        x: f64,
        y: f64,
    },
    PointerButton {
        button: PointerButton,
        pressed: bool,
    },
    Key {
        key: KeyCode,
        pressed: bool,
    },
    DeviceAdded {
        name: String,
    },
    DeviceRemoved {
        name: String,
    },
}

/// 物理入力の供給元。
pub trait InputSource {
    /// 入力を最大 `timeout` まで待ち、届いたイベントを返す（なければ空）。
    /// `None` は無期限に待つ。
    ///
    /// # Errors
    /// デバイスの読み取りに失敗した場合。
    fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<InputEvent>>;
}

#[cfg(all(target_os = "linux", feature = "kms"))]
pub use libinput_backend::LibinputSource;

#[cfg(all(target_os = "linux", feature = "kms"))]
mod libinput_backend {
    use super::{InputEvent, InputSource, KeyCode, PointerButton};
    use input::event::keyboard::{KeyState, KeyboardEventTrait};
    use input::event::pointer::{ButtonState, PointerEvent};
    use input::event::{DeviceEvent, EventTrait, KeyboardEvent};
    use input::{Event, Libinput, LibinputInterface};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// 正規化した絶対座標の分解能（libinput に渡す仮想的な幅）。
    const ABSOLUTE_RESOLUTION: u32 = 1 << 20;

    /// libinput がデバイスを開くときのコールバック。`/dev/input/` 配下以外は開かない。
    struct DeviceOpener;

    impl LibinputInterface for DeviceOpener {
        fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
            if !path.starts_with("/dev/input/") {
                return Err(-libc::EACCES);
            }
            let access = flags & libc::O_ACCMODE;
            OpenOptions::new()
                .read(access == libc::O_RDONLY || access == libc::O_RDWR)
                .write(access == libc::O_WRONLY || access == libc::O_RDWR)
                .custom_flags(flags & !libc::O_ACCMODE)
                .open(path)
                .map(|file: File| file.into())
                .map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))
        }

        fn close_restricted(&mut self, fd: OwnedFd) {
            drop(File::from(fd));
        }
    }

    /// libinput による物理入力。
    pub struct LibinputSource {
        context: Libinput,
    }

    impl std::fmt::Debug for LibinputSource {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("LibinputSource").finish_non_exhaustive()
        }
    }

    impl LibinputSource {
        /// udev 経由で `seat`（通常 `seat0`）の全入力デバイスを開く。ホットプラグに追従する。
        ///
        /// # Errors
        /// udev に seat を割り当てられない場合。
        pub fn open_seat(seat: &str) -> io::Result<Self> {
            let mut context = Libinput::new_with_udev(DeviceOpener);
            context.udev_assign_seat(seat).map_err(|()| {
                io::Error::other(format!("libinput: cannot assign udev seat '{seat}'"))
            })?;
            Ok(Self { context })
        }

        /// 指定したデバイスノード（`/dev/input/eventN`）だけを開く。udev を使わない。
        ///
        /// # Errors
        /// いずれかのデバイスを開けない場合。
        pub fn open_paths(paths: &[PathBuf]) -> io::Result<Self> {
            let mut context = Libinput::new_from_path(DeviceOpener);
            for path in paths {
                let path_str = path.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "non UTF-8 device path")
                })?;
                context.path_add_device(path_str).ok_or_else(|| {
                    io::Error::other(format!("libinput: cannot open {}", path.display()))
                })?;
            }
            Ok(Self { context })
        }

        fn translate(event: Event) -> Option<InputEvent> {
            match event {
                Event::Device(DeviceEvent::Added(e)) => Some(InputEvent::DeviceAdded {
                    name: e.device().name().to_string(),
                }),
                Event::Device(DeviceEvent::Removed(e)) => Some(InputEvent::DeviceRemoved {
                    name: e.device().name().to_string(),
                }),
                Event::Pointer(PointerEvent::Motion(e)) => Some(InputEvent::PointerMotion {
                    dx: e.dx(),
                    dy: e.dy(),
                }),
                Event::Pointer(PointerEvent::MotionAbsolute(e)) => {
                    let scale = f64::from(ABSOLUTE_RESOLUTION);
                    Some(InputEvent::PointerMotionAbsolute {
                        x: e.absolute_x_transformed(ABSOLUTE_RESOLUTION) / scale,
                        y: e.absolute_y_transformed(ABSOLUTE_RESOLUTION) / scale,
                    })
                }
                Event::Pointer(PointerEvent::Button(e)) => Some(InputEvent::PointerButton {
                    button: PointerButton::from_evdev_code(e.button()),
                    pressed: e.button_state() == ButtonState::Pressed,
                }),
                Event::Keyboard(KeyboardEvent::Key(e)) => Some(InputEvent::Key {
                    key: KeyCode(e.key()),
                    pressed: e.key_state() == KeyState::Pressed,
                }),
                _ => None,
            }
        }
    }

    impl InputSource for LibinputSource {
        fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<InputEvent>> {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            // libinput は起動時のデバイス追加などを内部キューに溜めるため、先に取り出す
            self.context.dispatch()?;
            let mut events: Vec<InputEvent> =
                self.context.by_ref().filter_map(Self::translate).collect();
            if !events.is_empty() {
                return Ok(events);
            }

            let timeout = timeout
                .map(|t| {
                    Timespec::try_from(t).map_err(|_| io::Error::other("poll timeout overflow"))
                })
                .transpose()?;
            let fd = self.context.as_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => return Ok(Vec::new()),
                Err(e) => return Err(e.into()),
            }
            self.context.dispatch()?;
            events.extend(self.context.by_ref().filter_map(Self::translate));
            Ok(events)
        }
    }
}
