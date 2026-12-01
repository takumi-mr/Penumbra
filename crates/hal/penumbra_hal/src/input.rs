//! 物理入力デバイス（ADR-0042 / ADR-0056）。
//!
//! イベントの型は `penumbra_sys_abi::input` にあり、ここでは供給元（`InputSource`）を実装する。
//! - `EvdevSource`（Linux）: `/dev/input/event*` を純 Rust の evdev で直接読む。udev も netlink も使わず、
//!   ホットプラグは `/dev/input` の再走査で追う。ポインタの加速はしない（デバイスの移動量のまま）。
//! - `ScriptedInput`: 決めたイベントを流す供給元（テスト・ヘッドレス用）。
//!
//! 供給元は `HostPlatform::grant_input` で入力デバイスの Capability になり、
//! `DeviceHal::poll_input` で読まれる。ここで生成されるイベントは物理デバイス由来であり、
//! シェルはこれだけを `Origin::Human` の操作として扱う（AI やアプリは合成できない）。

pub use penumbra_sys_abi::input::{InputEvent, KeyCode, PointerButton};

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// 物理入力の供給元。
pub trait InputSource {
    /// 入力を最大 `timeout` まで待ち、届いたイベントを返す（なければ空）。
    /// `None` は無期限に待つ。
    ///
    /// # Errors
    /// デバイスの読み取りに失敗した場合。
    fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<InputEvent>>;
}

// ─── ScriptedInput ───────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Script {
    queue: Mutex<VecDeque<InputEvent>>,
    ready: Condvar,
}

/// 決めたイベントを流す入力の供給元（テスト・ヘッドレス用）。`ScriptedInputFeed` から入れる。
#[derive(Debug)]
pub struct ScriptedInput {
    script: Arc<Script>,
}

/// `ScriptedInput` へイベントを入れる側。
#[derive(Debug, Clone)]
pub struct ScriptedInputFeed {
    script: Arc<Script>,
}

impl ScriptedInput {
    /// 供給元と、イベントを入れる側を作る。
    #[must_use]
    pub fn new() -> (Self, ScriptedInputFeed) {
        let script = Arc::new(Script::default());
        (
            Self {
                script: script.clone(),
            },
            ScriptedInputFeed { script },
        )
    }
}

impl ScriptedInputFeed {
    /// イベントを入れ、待っている読み手を起こす。
    pub fn push(&self, events: impl IntoIterator<Item = InputEvent>) {
        self.script
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(events);
        self.script.ready.notify_all();
    }
}

impl InputSource for ScriptedInput {
    fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<InputEvent>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut queue = self
            .script
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if !queue.is_empty() {
                return Ok(queue.drain(..).collect());
            }
            queue = match deadline {
                None => self
                    .script
                    .ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(Vec::new());
                    }
                    self.script
                        .ready
                        .wait_timeout(queue, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

// ─── evdev ───────────────────────────────────────────────────────────────────

#[cfg(all(target_os = "linux", feature = "kms"))]
pub use evdev_backend::EvdevSource;

#[cfg(all(target_os = "linux", feature = "kms"))]
mod evdev_backend {
    use super::{InputEvent, InputSource, KeyCode, PointerButton};
    use evdev::{AbsoluteAxisCode, EventType, RelativeAxisCode, SynchronizationCode};
    use std::collections::VecDeque;
    use std::io;
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// 入力デバイスを置くディレクトリ。これ以外のパスは開かない。
    const INPUT_DIR: &str = "/dev/input";
    /// 新しいデバイスを探す間隔。
    const RESCAN_INTERVAL: Duration = Duration::from_secs(1);
    /// `BTN_*` のコード範囲（`BTN_MISC`..`KEY_OK` と `BTN_TRIGGER_HAPPY`..）。
    fn is_button(code: u16) -> bool {
        (0x100..0x160).contains(&code) || (0x2c0..0x300).contains(&code)
    }

    /// 絶対軸の範囲。
    #[derive(Debug, Clone, Copy)]
    struct AxisRange {
        min: i32,
        max: i32,
    }

    impl AxisRange {
        fn normalize(self, value: i32) -> f64 {
            let span = f64::from(self.max) - f64::from(self.min);
            if span <= 0.0 {
                return 0.0;
            }
            ((f64::from(value) - f64::from(self.min)) / span).clamp(0.0, 1.0)
        }
    }

    /// 開いている 1 つのデバイスと、1 フレーム（`SYN_REPORT` まで）の途中の状態。
    struct Tracked {
        path: PathBuf,
        name: String,
        device: evdev::Device,
        abs: Option<(AxisRange, AxisRange)>,
        abs_pos: (i32, i32),
        abs_moved: bool,
        rel: (i32, i32),
        buttons_and_keys: Vec<InputEvent>,
    }

    impl Tracked {
        fn open(path: &Path) -> io::Result<Self> {
            let device = evdev::Device::open(path)?;
            device.set_nonblocking(true)?;
            let name = device.name().unwrap_or("unnamed input device").to_string();
            let abs = device
                .supported_absolute_axes()
                .filter(|axes| {
                    axes.contains(AbsoluteAxisCode::ABS_X) && axes.contains(AbsoluteAxisCode::ABS_Y)
                })
                .and_then(|_| {
                    let mut x = None;
                    let mut y = None;
                    for (axis, info) in device.get_absinfo().ok()? {
                        let range = AxisRange {
                            min: info.minimum(),
                            max: info.maximum(),
                        };
                        if axis == AbsoluteAxisCode::ABS_X {
                            x = Some(range);
                        } else if axis == AbsoluteAxisCode::ABS_Y {
                            y = Some(range);
                        }
                    }
                    Some((x?, y?))
                });
            Ok(Self {
                path: path.to_path_buf(),
                name,
                device,
                abs,
                abs_pos: (0, 0),
                abs_moved: false,
                rel: (0, 0),
                buttons_and_keys: Vec::new(),
            })
        }

        /// 入力に関係のあるデバイス（キー・ボタン・相対軸・X/Y の絶対軸を持つもの）か。
        fn is_input(&self) -> bool {
            self.device.supported_keys().is_some()
                || self.device.supported_relative_axes().is_some()
                || self.abs.is_some()
        }

        /// 届いているイベントを読み、`SYN_REPORT` ごとにまとめて `out` へ出す。
        /// デバイスが外れていたら `Err`。
        fn read(&mut self, out: &mut Vec<InputEvent>) -> io::Result<()> {
            let events: Vec<evdev::InputEvent> = match self.device.fetch_events() {
                Ok(events) => events.collect(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            };
            for event in events {
                let (ty, code, value) = (event.event_type(), event.code(), event.value());
                if ty == EventType::RELATIVE {
                    if code == RelativeAxisCode::REL_X.0 {
                        self.rel.0 += value;
                    } else if code == RelativeAxisCode::REL_Y.0 {
                        self.rel.1 += value;
                    }
                } else if ty == EventType::ABSOLUTE && self.abs.is_some() {
                    if code == AbsoluteAxisCode::ABS_X.0 {
                        self.abs_pos.0 = value;
                        self.abs_moved = true;
                    } else if code == AbsoluteAxisCode::ABS_Y.0 {
                        self.abs_pos.1 = value;
                        self.abs_moved = true;
                    }
                } else if ty == EventType::KEY && value != 2 {
                    // 2 はキーリピート（物理的な押下ではない）
                    let pressed = value == 1;
                    self.buttons_and_keys.push(if is_button(code) {
                        InputEvent::PointerButton {
                            button: PointerButton::from_evdev_code(u32::from(code)),
                            pressed,
                        }
                    } else {
                        InputEvent::Key {
                            key: KeyCode(u32::from(code)),
                            pressed,
                        }
                    });
                } else if ty == EventType::SYNCHRONIZATION
                    && code == SynchronizationCode::SYN_REPORT.0
                {
                    self.flush(out);
                }
            }
            Ok(())
        }

        /// 1 フレーム分を、移動 → ボタン・キーの順に出す（クリック位置が移動後になるように）。
        fn flush(&mut self, out: &mut Vec<InputEvent>) {
            if self.rel != (0, 0) {
                out.push(InputEvent::PointerMotion {
                    dx: f64::from(self.rel.0),
                    dy: f64::from(self.rel.1),
                });
                self.rel = (0, 0);
            }
            if let (true, Some((x, y))) = (self.abs_moved, self.abs) {
                out.push(InputEvent::PointerMotionAbsolute {
                    x: x.normalize(self.abs_pos.0),
                    y: y.normalize(self.abs_pos.1),
                });
                self.abs_moved = false;
            }
            out.append(&mut self.buttons_and_keys);
        }
    }

    /// evdev による物理入力。
    pub struct EvdevSource {
        devices: Vec<Tracked>,
        /// ホットプラグのために再走査するディレクトリ（`open_paths` では `None`）。
        scan_dir: Option<PathBuf>,
        last_scan: Instant,
        pending: VecDeque<InputEvent>,
    }

    impl std::fmt::Debug for EvdevSource {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("EvdevSource")
                .field(
                    "devices",
                    &self.devices.iter().map(|d| &d.name).collect::<Vec<_>>(),
                )
                .field("scan_dir", &self.scan_dir)
                .finish_non_exhaustive()
        }
    }

    impl EvdevSource {
        /// `/dev/input` の入力デバイスをすべて開き、新しく挿されたものも追う。
        /// 読めないデバイス（権限なし）は飛ばす。
        ///
        /// # Errors
        /// `/dev/input` を一覧できない場合。
        pub fn open_all() -> io::Result<Self> {
            let mut source = Self {
                devices: Vec::new(),
                scan_dir: Some(PathBuf::from(INPUT_DIR)),
                last_scan: Instant::now(),
                pending: VecDeque::new(),
            };
            source.rescan()?;
            Ok(source)
        }

        /// 指定したデバイスノード（`/dev/input/eventN`）だけを開く。再走査はしない。
        ///
        /// # Errors
        /// `/dev/input/` の外のパス、または開けないデバイスがある場合。
        pub fn open_paths(paths: &[PathBuf]) -> io::Result<Self> {
            let mut source = Self {
                devices: Vec::new(),
                scan_dir: None,
                last_scan: Instant::now(),
                pending: VecDeque::new(),
            };
            for path in paths {
                if !path.starts_with(INPUT_DIR) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("{} is not an input device node", path.display()),
                    ));
                }
                let tracked = Tracked::open(path)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
                source.pending.push_back(InputEvent::DeviceAdded {
                    name: tracked.name.clone(),
                });
                source.devices.push(tracked);
            }
            Ok(source)
        }

        /// まだ開いていない `event*` を開く。
        fn rescan(&mut self) -> io::Result<()> {
            let Some(dir) = &self.scan_dir else {
                return Ok(());
            };
            let mut nodes: Vec<PathBuf> = std::fs::read_dir(dir)?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("event"))
                })
                .filter(|p| !self.devices.iter().any(|d| &d.path == p))
                .collect();
            nodes.sort();
            for node in nodes {
                // 権限のないデバイスや、入力に関係のないデバイスは飛ばす
                if let Ok(tracked) = Tracked::open(&node)
                    && tracked.is_input()
                {
                    self.pending.push_back(InputEvent::DeviceAdded {
                        name: tracked.name.clone(),
                    });
                    self.devices.push(tracked);
                }
            }
            self.last_scan = Instant::now();
            Ok(())
        }
    }

    impl InputSource for EvdevSource {
        fn poll_events(&mut self, timeout: Option<Duration>) -> io::Result<Vec<InputEvent>> {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};

            if self.scan_dir.is_some() && self.last_scan.elapsed() >= RESCAN_INTERVAL {
                self.rescan()?;
            }
            if !self.pending.is_empty() {
                return Ok(self.pending.drain(..).collect());
            }

            // 再走査を遅らせないよう、待ち時間は再走査の間隔までにする
            let wait = match (timeout, self.scan_dir.is_some()) {
                (Some(t), true) => Some(t.min(RESCAN_INTERVAL)),
                (None, true) => Some(RESCAN_INTERVAL),
                (t, false) => t,
            };
            let wait = wait
                .map(|t| {
                    Timespec::try_from(t).map_err(|_| io::Error::other("poll timeout overflow"))
                })
                .transpose()?;
            let ready: Vec<bool> = {
                let fds: Vec<_> = self.devices.iter().map(|d| d.device.as_fd()).collect();
                let mut polls: Vec<PollFd<'_>> = fds
                    .iter()
                    .map(|fd| PollFd::new(fd, PollFlags::IN))
                    .collect();
                match poll(&mut polls, wait.as_ref()) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => return Ok(Vec::new()),
                    Err(e) => return Err(e.into()),
                }
                polls.iter().map(|p| !p.revents().is_empty()).collect()
            };

            let mut events = Vec::new();
            let mut removed = Vec::new();
            for (index, (device, ready)) in self.devices.iter_mut().zip(ready).enumerate() {
                if ready && device.read(&mut events).is_err() {
                    removed.push(index);
                }
            }
            for index in removed.into_iter().rev() {
                let gone = self.devices.remove(index);
                events.push(InputEvent::DeviceRemoved { name: gone.name });
            }
            Ok(events)
        }
    }
}
