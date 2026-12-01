//! 上位層とカーネルの間の、安全な OS システム ABI（ADR-0047 / ADR-0055）。
//!
//! glibc を移植するのではなく、Capability ハンドルで資源を指す薄い境界を固定し、
//! カーネルごとにバックエンドだけを入れ替える。
//!
//! | 領域 | トレイト | 内容 |
//! | :-- | :-- | :-- |
//! | メモリ | `MemoryHal` | 匿名メモリ・保護属性の変更・共有メモリオブジェクト |
//! | IPC | `IpcHal` | チャネル・ハンドルの縮小委譲と破棄・メッセージとハンドルの送受信 |
//! | タスク | `TaskHal` | スレッド・アドレス上の待機と起床・時刻 |
//! | デバイス | `DeviceHal` | NIC・表示・入力・署名デバイスの取得と操作（表示・入力の読み取り）・乱数 |
//!
//! - `no_std` + `alloc` で、OS のコードを含まない。`unsafe fn`・生ポインタ・`extern "C"` もない（ADR-0013）。
//! - バックエンド: Linux などのホスト OS は `penumbra_hal::sys_abi::HostPlatform`、
//!   Milestone 5 のマイクロカーネルは `penumbra_hal_microkernel`。
//! - `conformance` 機能: どのバックエンドにも同じ約束を確かめる共通テスト。

#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::AtomicU32;
use core::time::Duration;

#[cfg(feature = "conformance")]
pub mod conformance;
pub mod input;

pub use input::{InputEvent, KeyCode, PointerButton};

// ─── ハンドルと権限 ─────────────────────────────────────────────────────────────

/// カーネルオブジェクト（チャネルの端・共有メモリ・デバイス）を指す不透明なハンドル。
/// 値そのものには意味がなく、それを発行したバックエンドの中でだけ有効。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapHandle(pub u64);

impl fmt::Debug for CapHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CapHandle({})", self.0)
    }
}

/// ハンドルに付いた権限。縮小委譲（`attenuate`）では減らすことしかできない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the four rights are independent flags, as in the capability model"
)]
pub struct CapRights {
    /// 受信する・読む。
    pub read: bool,
    /// 送信する・書く。
    pub write: bool,
    /// 実行する（メモリ）。
    pub execute: bool,
    /// このハンドルを他へ渡す。チャネルについては、ハンドルを添えて送れることも表す。
    pub grant: bool,
}

impl CapRights {
    /// すべての権限。
    pub const ALL: Self = Self {
        read: true,
        write: true,
        execute: true,
        grant: true,
    };
    /// 権限なし。
    pub const NONE: Self = Self {
        read: false,
        write: false,
        execute: false,
        grant: false,
    };
    /// 読み取りだけ。
    pub const READ: Self = Self {
        read: true,
        ..Self::NONE
    };
    /// 読み書きと委譲（チャネルの端の既定）。
    pub const READ_WRITE_GRANT: Self = Self {
        read: true,
        write: true,
        execute: false,
        grant: true,
    };

    /// `other` の権限をすべて含むか。
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.read || !other.read)
            && (self.write || !other.write)
            && (self.execute || !other.execute)
            && (self.grant || !other.grant)
    }

    /// `requested` へ縮小する。`self` に含まれない権限を求めたら `None`（権限は増やせない）。
    #[must_use]
    pub const fn attenuate(self, requested: Self) -> Option<Self> {
        if self.contains(requested) {
            Some(requested)
        } else {
            None
        }
    }
}

/// ABI のすべての操作に共通の失敗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiError {
    /// ハンドルの権限が足りない、または許されない操作。
    PermissionDenied,
    /// ハンドルが存在しない・閉じられた・種類が違う。
    InvalidHandle,
    /// メモリやハンドルを確保できない。
    OutOfMemory,
    /// 今は進められない（キューが満杯・空）。待ってから再試行する。
    WouldBlock,
    /// 相手の端がすべて閉じられた。
    PeerClosed,
    /// ハードウェアの故障・応答なし。
    HardwareFault,
    /// 引数が不正（大きさ 0・範囲外・上限超過など）。
    InvalidArgument,
    /// 受け取り用の領域が小さい。メッセージは取り出されずに残る。
    BufferTooSmall { bytes: usize, handles: usize },
    /// このバックエンドではまだ提供していない。
    NotSupported,
}

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::InvalidHandle => f.write_str("invalid handle"),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::WouldBlock => f.write_str("operation would block"),
            Self::PeerClosed => f.write_str("peer closed"),
            Self::HardwareFault => f.write_str("hardware fault"),
            Self::InvalidArgument => f.write_str("invalid argument"),
            Self::BufferTooSmall { bytes, handles } => write!(
                f,
                "buffer too small: the message needs {bytes} bytes and {handles} handles"
            ),
            Self::NotSupported => f.write_str("not supported by this backend"),
        }
    }
}

impl core::error::Error for AbiError {}

// ─── メモリ ─────────────────────────────────────────────────────────────────────

/// メモリの保護属性。書き込みと実行は同時に許さない（W^X）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryFlags {
    ReadOnly,
    ReadWrite,
    /// JIT・AOT のコード用。実行は Wasmtime の中にとどめる。
    ReadExecute,
    /// DMA 用のキャッシュしない読み書き可能なメモリ。
    DmaUncached,
}

/// 匿名メモリの実体（バックエンドが実装する）。
pub trait AnonymousMemory: Send + Sync + fmt::Debug {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn flags(&self) -> MemoryFlags;
    /// 読み取り（どの保護属性でも読める）。
    fn bytes(&self) -> &[u8];
    /// 書き込み。書き込み可能な属性でなければ `PermissionDenied`。
    fn bytes_mut(&mut self) -> Result<&mut [u8], AbiError>;
    /// 保護属性を変える。内容は保たれる。
    fn set_flags(&mut self, flags: MemoryFlags) -> Result<(), AbiError>;
}

/// 自分だけが使う匿名メモリ。破棄すると解放される。
#[derive(Debug)]
pub struct AnonymousRegion(Box<dyn AnonymousMemory>);

impl AnonymousRegion {
    /// バックエンドの実体を包む。
    #[must_use]
    pub fn new(memory: Box<dyn AnonymousMemory>) -> Self {
        Self(memory)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    #[must_use]
    pub fn flags(&self) -> MemoryFlags {
        self.0.flags()
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    /// # Errors
    /// 書き込み可能な属性でない場合は `PermissionDenied`。
    pub fn bytes_mut(&mut self) -> Result<&mut [u8], AbiError> {
        self.0.bytes_mut()
    }
}

/// 共有メモリの対応付けの実体（バックエンドが実装する）。
///
/// 他のタスクが同時に書き換えうるため、スライスは渡さず、コピーで読み書きする
/// （同時の読み書きでもデータ競合にならないことをバックエンドが保証する）。
pub trait SharedMemory: Send + Sync + fmt::Debug {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn flags(&self) -> MemoryFlags;
    /// `offset` から `out` の長さだけ読む。範囲外は `InvalidArgument`。
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), AbiError>;
    /// `offset` から `data` を書く。書き込みを許されていなければ `PermissionDenied`。
    fn write_at(&self, offset: usize, data: &[u8]) -> Result<(), AbiError>;
}

/// 共有メモリオブジェクトの一部を対応付けたもの。破棄すると対応付けを外す。
#[derive(Debug)]
pub struct SharedMapping(Box<dyn SharedMemory>);

impl SharedMapping {
    #[must_use]
    pub fn new(memory: Box<dyn SharedMemory>) -> Self {
        Self(memory)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    #[must_use]
    pub fn flags(&self) -> MemoryFlags {
        self.0.flags()
    }

    /// # Errors
    /// 範囲外なら `InvalidArgument`。
    pub fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), AbiError> {
        self.0.read_at(offset, out)
    }

    /// # Errors
    /// 範囲外なら `InvalidArgument`、読み取り専用なら `PermissionDenied`。
    pub fn write_at(&self, offset: usize, data: &[u8]) -> Result<(), AbiError> {
        self.0.write_at(offset, data)
    }
}

/// メモリ。
pub trait MemoryHal {
    /// `size` バイトの 0 で埋めた匿名メモリを確保する。
    ///
    /// # Errors
    /// `size` が 0 なら `InvalidArgument`、確保できなければ `OutOfMemory`、
    /// その属性を扱えなければ `NotSupported`。
    fn map_anonymous(&self, size: usize, flags: MemoryFlags) -> Result<AnonymousRegion, AbiError>;

    /// 保護属性を変える。
    ///
    /// # Errors
    /// その属性へ変えられない場合。
    fn protect(&self, region: &mut AnonymousRegion, flags: MemoryFlags) -> Result<(), AbiError> {
        region.0.set_flags(flags)
    }

    /// `size` バイトの共有メモリオブジェクトを作り、すべての権限のハンドルを返す。
    /// 他のタスクへはハンドルを送って共有する（`IpcHal::send_msg`）。
    ///
    /// # Errors
    /// `size` が 0 なら `InvalidArgument`、確保できなければ `OutOfMemory`。
    fn create_shared_object(&self, size: usize) -> Result<CapHandle, AbiError>;

    /// 共有メモリオブジェクト `cap` の `offset` から `size` バイトを対応付ける。
    /// 読むには `read`、`ReadWrite` には `write` の権限が要る。共有メモリは実行できない。
    ///
    /// # Errors
    /// `InvalidHandle`・`PermissionDenied`・範囲外の `InvalidArgument`。
    fn map_shared_object(
        &self,
        cap: CapHandle,
        offset: usize,
        size: usize,
        flags: MemoryFlags,
    ) -> Result<SharedMapping, AbiError>;
}

// ─── IPC ─────────────────────────────────────────────────────────────────────────

/// 受け取ったメッセージの大きさ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received {
    /// `out_bytes` に書いたバイト数。
    pub bytes: usize,
    /// `out_handles` に書いたハンドルの数。
    pub handles: usize,
}

/// メッセージとハンドルの受け渡し。すべてブロックしない。
pub trait IpcHal {
    /// 双方向のチャネルを作り、2 つの端のハンドル（読み書きと委譲の権限）を返す。
    ///
    /// # Errors
    /// ハンドルを確保できなければ `OutOfMemory`。
    fn create_channel(&self) -> Result<(CapHandle, CapHandle), AbiError>;

    /// `cap` と同じオブジェクトを指し、権限を `rights` に絞った新しいハンドルを作る。
    ///
    /// # Errors
    /// `rights` が `cap` の権限を超えるなら `PermissionDenied`。
    fn attenuate_handle(&self, cap: CapHandle, rights: CapRights) -> Result<CapHandle, AbiError>;

    /// ハンドルを閉じる。チャネルの端のハンドルがすべて閉じられると、相手は `PeerClosed` を受け取る。
    ///
    /// # Errors
    /// `InvalidHandle`。
    fn close_handle(&self, cap: CapHandle) -> Result<(), AbiError>;

    /// `endpoint` から `bytes` と `handles` を送る。送るには `write` の権限が、ハンドルを添えるには
    /// `endpoint` と各ハンドルの `grant` の権限が要る。受け手には同じ権限の新しいハンドルが届く。
    ///
    /// # Errors
    /// `PermissionDenied`・`InvalidHandle`・キューが満杯の `WouldBlock`・相手が閉じた `PeerClosed`・
    /// 上限を超えた `InvalidArgument`。
    fn send_msg(
        &self,
        endpoint: CapHandle,
        bytes: &[u8],
        handles: &[CapHandle],
    ) -> Result<(), AbiError>;

    /// `endpoint` に届いた次のメッセージを取り出す。受けるには `read` の権限が要る。
    ///
    /// # Errors
    /// 届いていなければ `WouldBlock`（相手が閉じていて残りもなければ `PeerClosed`）、
    /// 受け取り用の領域が小さければ `BufferTooSmall`（メッセージは残る）。
    fn recv_msg(
        &self,
        endpoint: CapHandle,
        out_bytes: &mut [u8],
        out_handles: &mut [CapHandle],
    ) -> Result<Received, AbiError>;
}

// ─── タスク ───────────────────────────────────────────────────────────────────────

/// `wait_on_address` の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// 起こされた（理由なく起きることもあるので、呼び出し側は条件を確かめ直す）。
    Woken,
    /// 待つ前の値が `expected` と違った。
    ValueChanged,
    /// 時間切れ。
    TimedOut,
}

/// スレッドと同期と時刻。
pub trait TaskHal {
    /// スレッドを起動する。
    ///
    /// # Errors
    /// 作れなければ `OutOfMemory`。
    fn spawn_thread(&self, task: Box<dyn FnOnce() + Send + 'static>) -> Result<(), AbiError>;

    /// `word` が `expected` の間、起こされるか `timeout` まで待つ。
    ///
    /// # Errors
    /// バックエンドが待てない場合。
    fn wait_on_address(
        &self,
        word: &AtomicU32,
        expected: u32,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, AbiError>;

    /// `word` で待っているタスクを最大 `count` 個起こし、起こした数（推定でもよい）を返す。
    ///
    /// # Errors
    /// バックエンドが起こせない場合。
    fn wake_address(&self, word: &AtomicU32, count: u32) -> Result<u32, AbiError>;

    /// 単調増加の時刻（ナノ秒。起点はバックエンドが決める）。
    fn monotonic_now_ns(&self) -> u64;

    /// 壁時計（Unix エポックからのナノ秒）。HLC の物理時刻に使う。
    fn realtime_now_ns(&self) -> u64;
}

// ─── デバイス ─────────────────────────────────────────────────────────────────────

/// 表示面の情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    /// リフレッシュレート（Hz。不明なら 0）。
    pub refresh_hz: u32,
    /// 例: `HDMI-A-1 1920x1080@60 on /dev/dri/card0`。
    pub name: String,
}

/// デバイスの委譲と操作と署名と乱数（ADR-0047 / ADR-0056）。
///
/// デバイスの Capability は起動時に信頼の起点（ホストでは `penumbrad`、マイクロカーネルでは
/// ルートタスク）が渡す。`acquire_*` はそれを独占的に使うハンドル（表示面・入力の読み取り口）に
/// 換える。使用中のデバイスをもう一度取得しようとすると `WouldBlock`。取得したハンドルを
/// すべて閉じると解放される。
///
/// | 操作 | 必要な権限 |
/// | :-- | :-- |
/// | `acquire_display_surface(デバイス)` | `write` |
/// | `display_info(表示面)` | `read` |
/// | `present(表示面)` | `write` |
/// | `acquire_input_device(デバイス)` | `read` |
/// | `poll_input(入力)` | `read` |
pub trait DeviceHal {
    /// NIC の DMA リングを取得する（ユーザー空間ネットワークスタック用）。
    ///
    /// # Errors
    /// `cap` が不正、または未対応。
    fn acquire_nic_dma_ring(&self, cap: CapHandle) -> Result<CapHandle, AbiError>;

    /// 表示デバイスの Capability から、表示面を独占的に取得する。
    ///
    /// # Errors
    /// `cap` が表示デバイスでない（`InvalidHandle`）、権限不足、使用中（`WouldBlock`）、または未対応。
    fn acquire_display_surface(&self, cap: CapHandle) -> Result<CapHandle, AbiError>;

    /// 表示面の大きさと名前。
    ///
    /// # Errors
    /// `surface` が表示面でない、または権限不足。
    fn display_info(&self, surface: CapHandle) -> Result<DisplayInfo, AbiError>;

    /// RGBA8（`[r, g, b, a]`、行の詰め物なし）の `width` x `height` のフレームを表示する。
    /// 表示面より大きい部分は切り詰め、垂直同期を待つことがある。
    ///
    /// # Errors
    /// `rgba` の長さが `width * height * 4` でない（`InvalidArgument`）、権限不足、デバイスの失敗。
    fn present(
        &self,
        surface: CapHandle,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), AbiError>;

    /// 物理入力デバイスの Capability から、入力の読み取り口を独占的に取得する
    /// （`Origin::Human` の起点、ADR-0042）。
    ///
    /// # Errors
    /// `cap` が入力デバイスでない（`InvalidHandle`）、権限不足、使用中（`WouldBlock`）、または未対応。
    fn acquire_input_device(&self, cap: CapHandle) -> Result<CapHandle, AbiError>;

    /// 入力を最大 `timeout` まで待ち、届いたイベントを返す（なければ空）。`None` は無期限に待つ。
    ///
    /// # Errors
    /// `input` が入力の読み取り口でない、権限不足、デバイスの失敗。
    fn poll_input(
        &self,
        input: CapHandle,
        timeout: Option<Duration>,
    ) -> Result<Vec<InputEvent>, AbiError>;

    /// 署名デバイス（TPM など）で 32 バイトのダイジェストに署名し、署名の長さを返す。
    ///
    /// # Errors
    /// `cap` が不正、`out_signature` が小さい、デバイスの失敗、または未対応。
    fn sign_hardware_attestation(
        &self,
        tpm_cap: CapHandle,
        digest: &[u8; 32],
        out_signature: &mut [u8],
    ) -> Result<usize, AbiError>;

    /// 暗号学的に安全な乱数で埋める。
    ///
    /// # Errors
    /// 乱数源が使えない場合は `HardwareFault`。
    fn fill_random(&self, out: &mut [u8]) -> Result<(), AbiError>;
}

/// 4 つの領域をすべて実装したプラットフォーム。
pub trait OsPlatform: MemoryHal + IpcHal + TaskHal + DeviceHal {}

impl<T: MemoryHal + IpcHal + TaskHal + DeviceHal> OsPlatform for T {}
