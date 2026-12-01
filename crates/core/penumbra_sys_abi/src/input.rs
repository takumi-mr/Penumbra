//! 物理入力のイベント（ADR-0042 / ADR-0056）。
//!
//! 入力デバイスの Capability（`DeviceHal::acquire_input_device`）から読むイベントで、
//! バックエンド（evdev・マイクロカーネルの入力ドライバ）に依存しない。
//! 物理デバイスからしか届かないので、シェルはこれだけを `Origin::Human` の操作として扱う。

use alloc::string::String;

/// Linux の evdev キーコード（`linux/input-event-codes.h`）。どのバックエンドでも同じ値を使う。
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
    /// 相対移動（マウス・タッチパッド）。単位はデバイスの移動量（加速は適用しない）。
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
