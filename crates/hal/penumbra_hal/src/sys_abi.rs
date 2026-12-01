//! `penumbra_sys_abi` のホスト OS 実装（ADR-0047 / ADR-0055）。
//!
//! Milestone 3〜4 のバックエンド。上位層はまだこれを直接使わず（tokio・rayon・std はそのまま）、
//! ABI の形と約束を実際の OS で確かめ、Milestone 5 のマイクロカーネル実装と差し替えられるようにする。
//!
//! | 領域 | 実装 |
//! | :-- | :-- |
//! | 匿名メモリ・保護属性 | `memmap2` の匿名マッピング（`mmap` / `mprotect`、Windows は `VirtualAlloc` / `VirtualProtect`） |
//! | ハンドル | プロセス内のハンドル表。Linux の fd は開いたモード以上に絞れないため、権限は表で管理する |
//! | チャネル・共有メモリ | Linux: `SOCK_SEQPACKET` のソケットと `memfd`。ハンドルは `SCM_RIGHTS` で別プロセスへも渡せる（ADR-0057）。ほかの OS と Miri: プロセス内のキューとメモリ |
//! | 最初の接続 | Linux: `listen_unix` / `accept_unix` / `connect_unix`（名前付き Unix ソケット） |
//! | 待機・起床 | Linux は `futex`（`rustix`）、ほかの OS はアドレスごとの条件変数 |
//! | 時刻 | `Instant` / `SystemTime` |
//! | 乱数 | `getrandom` |
//! | 表示・入力デバイス | `grant_display` / `grant_input` で渡された出力・供給元（KMS・evdev・テスト用）を Capability にする（ADR-0056） |
//! | NIC・TPM 署名 | 未対応（`NotSupported`） |

use crate::display::DisplayOutput;
use crate::input::InputSource;
use penumbra_sys_abi::{
    AbiError, AnonymousMemory, AnonymousRegion, CapHandle, CapRights, DeviceHal, DisplayInfo,
    InputEvent, IpcHal, MemoryFlags, MemoryHal, Received, SharedMapping, SharedMemory, TaskHal,
    WaitOutcome,
};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 1 メッセージのバイト数の上限。
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// 1 メッセージに添えられるハンドルの上限。
pub const MAX_MESSAGE_HANDLES: usize = 64;
/// チャネルの片方向に溜められるメッセージの上限。
pub const QUEUE_CAPACITY: usize = 256;
/// 共有メモリオブジェクト 1 つの上限。
pub const MAX_SHARED_OBJECT_BYTES: usize = 256 * 1024 * 1024;

#[cfg(all(target_os = "linux", not(miri)))]
mod kernel;
#[cfg(all(target_os = "linux", not(miri)))]
pub use kernel::{PeerCredentials, UnixEndpointListener};

/// カーネルのチャネルで送ったプロセス内オブジェクトの預かり所（引換券 → オブジェクト）。
#[cfg(all(target_os = "linux", not(miri)))]
fn local_in_flight() -> &'static Mutex<std::collections::HashMap<u128, Entry>> {
    static IN_FLIGHT: OnceLock<Mutex<std::collections::HashMap<u128, Entry>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Mutex::default)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // 毒されたロックの中身（表・キュー）は一貫した状態のまま残るので、そのまま使う
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ─── ハンドル表 ─────────────────────────────────────────────────────────────────

/// チャネルの片側が開いていることを表す印。この側を指すハンドル（送信中のものを含む）が持つ。
#[derive(Debug)]
struct Side;

struct Message {
    bytes: Vec<u8>,
    handles: Vec<Entry>,
}

struct Channel {
    /// `queues[i]` は側 `i` が受け取るメッセージ。
    queues: [Mutex<VecDeque<Message>>; 2],
    /// 各側を指すハンドルがまだあるか。
    presence: [Weak<Side>; 2],
}

#[derive(Clone)]
struct EndpointRef {
    channel: Arc<Channel>,
    side: usize,
    _presence: Arc<Side>,
}

/// 共有メモリオブジェクト。同時に読み書きされても競合しないよう、1 バイトずつアトミックに扱う。
struct SharedObject {
    bytes: Box<[AtomicU8]>,
}

/// デバイスを独占的に使っている印。取得したハンドル（とその縮小版）が持ち、すべて閉じると解放される。
#[derive(Debug)]
struct Lease;

/// 独占的に取得できるデバイス。
struct Exclusive<T: ?Sized> {
    holder: Mutex<Weak<Lease>>,
    device: Mutex<Box<T>>,
}

impl<T: ?Sized> Exclusive<T> {
    fn new(device: Box<T>) -> Self {
        Self {
            holder: Mutex::new(Weak::new()),
            device: Mutex::new(device),
        }
    }

    /// 使用中でなければ印を作って返す。
    fn lease(&self) -> Result<Arc<Lease>, AbiError> {
        let mut holder = lock(&self.holder);
        if holder.strong_count() > 0 {
            return Err(AbiError::WouldBlock);
        }
        let lease = Arc::new(Lease);
        *holder = Arc::downgrade(&lease);
        Ok(lease)
    }
}

type DisplayDevice = Exclusive<dyn DisplayOutput + Send>;
type InputDevice = Exclusive<dyn InputSource + Send>;

/// 取得したデバイス（表示面・入力の読み取り口）。
struct Acquired<T: ?Sized> {
    device: Arc<Exclusive<T>>,
    /// 取得している間だけデバイスを独占する印。
    lease: Arc<Lease>,
}

impl<T: ?Sized> Clone for Acquired<T> {
    fn clone(&self) -> Self {
        Self {
            device: self.device.clone(),
            lease: self.lease.clone(),
        }
    }
}

#[derive(Clone)]
enum Object {
    Endpoint(EndpointRef),
    #[cfg_attr(
        all(target_os = "linux", not(miri)),
        allow(dead_code, reason = "Linux uses memfd outside Miri")
    )]
    Shared(Arc<SharedObject>),
    /// カーネルのソケットによるチャネルの端（別プロセスへ渡せる）。
    #[cfg(all(target_os = "linux", not(miri)))]
    Socket(Arc<kernel::Socket>),
    /// `memfd` による共有メモリ（別プロセスへ渡せる）。
    #[cfg(all(target_os = "linux", not(miri)))]
    MemFd(Arc<kernel::MemFd>),
    Display(Arc<DisplayDevice>),
    Surface(Acquired<dyn DisplayOutput + Send>),
    Input(Arc<InputDevice>),
    InputReader(Acquired<dyn InputSource + Send>),
}

#[derive(Clone)]
struct Entry {
    object: Object,
    rights: CapRights,
}

#[derive(Default)]
struct HandleTable {
    next: u64,
    entries: BTreeMap<u64, Entry>,
}

impl HandleTable {
    fn insert(&mut self, entry: Entry) -> CapHandle {
        // 0 は使わない（未初期化の値と区別する）
        self.next += 1;
        self.entries.insert(self.next, entry);
        CapHandle(self.next)
    }

    fn get(&self, handle: CapHandle) -> Result<&Entry, AbiError> {
        self.entries.get(&handle.0).ok_or(AbiError::InvalidHandle)
    }
}

/// ホスト OS 上の `penumbra_sys_abi` の実装。ハンドルはこのインスタンスの中でだけ有効。
#[derive(Default)]
pub struct HostPlatform {
    handles: Mutex<HandleTable>,
}

impl fmt::Debug for HostPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostPlatform")
            .field("open_handles", &lock(&self.handles).entries.len())
            .finish()
    }
}

impl HostPlatform {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 表示デバイスの Capability を作る（信頼の起点だけが呼ぶ。ABI の外）。
    /// 起動時に開いた出力（`KmsDisplay` など）を渡し、返ったハンドルを使う側へ委譲する。
    pub fn grant_display(&self, output: Box<dyn DisplayOutput + Send>) -> CapHandle {
        lock(&self.handles).insert(Entry {
            object: Object::Display(Arc::new(Exclusive::new(output))),
            rights: CapRights::READ_WRITE_GRANT,
        })
    }

    /// 物理入力デバイスの Capability を作る（信頼の起点だけが呼ぶ。ABI の外）。
    /// ここから読んだイベントだけが `Origin::Human` の起点になる。
    pub fn grant_input(&self, source: Box<dyn InputSource + Send>) -> CapHandle {
        lock(&self.handles).insert(Entry {
            object: Object::Input(Arc::new(Exclusive::new(source))),
            rights: CapRights {
                read: true,
                grant: true,
                ..CapRights::NONE
            },
        })
    }

    /// 共有メモリオブジェクトの実体を作る（Linux は `memfd`、ほかはプロセス内）。
    #[cfg_attr(
        not(all(target_os = "linux", not(miri))),
        allow(
            clippy::unnecessary_wraps,
            reason = "fails only with the Linux kernel objects"
        )
    )]
    fn new_shared_object(size: usize) -> Result<Object, AbiError> {
        #[cfg(all(target_os = "linux", not(miri)))]
        {
            Ok(Object::MemFd(Arc::new(kernel::create_memfd(size)?)))
        }
        #[cfg(not(all(target_os = "linux", not(miri))))]
        {
            Ok(Object::Shared(Arc::new(SharedObject {
                bytes: (0..size).map(|_| AtomicU8::new(0)).collect(),
            })))
        }
    }

    /// `path` に名前付き Unix ソケットで待ち受ける（別プロセスとの最初の接続、ADR-0057）。
    ///
    /// # Errors
    /// パスが使えない（使用中・長すぎる）、または権限がない場合。
    #[cfg(all(target_os = "linux", not(miri)))]
    pub fn listen_unix(&self, path: &std::path::Path) -> Result<UnixEndpointListener, AbiError> {
        kernel::listen(path)
    }

    /// `listener` への次の接続を最大 `timeout` まで待ち、チャネルの端のハンドル（読み書きと委譲）と
    /// 相手の資格情報を返す。時間切れは `WouldBlock`。
    ///
    /// # Errors
    /// 時間切れ、または受け付けに失敗した場合。
    #[cfg(all(target_os = "linux", not(miri)))]
    pub fn accept_unix(
        &self,
        listener: &UnixEndpointListener,
        timeout: Option<Duration>,
    ) -> Result<(CapHandle, PeerCredentials), AbiError> {
        let (socket, credentials) = listener.accept(timeout)?;
        let handle = lock(&self.handles).insert(Entry {
            object: Object::Socket(Arc::new(socket)),
            rights: CapRights::READ_WRITE_GRANT,
        });
        Ok((handle, credentials))
    }

    /// `path` で待ち受けているプロセスへ接続し、チャネルの端のハンドル（読み書きと委譲）を返す。
    ///
    /// # Errors
    /// 待ち受けがない（`PeerClosed`）、または権限がない場合。
    #[cfg(all(target_os = "linux", not(miri)))]
    pub fn connect_unix(&self, path: &std::path::Path) -> Result<CapHandle, AbiError> {
        let socket = kernel::connect(path)?;
        Ok(lock(&self.handles).insert(Entry {
            object: Object::Socket(Arc::new(socket)),
            rights: CapRights::READ_WRITE_GRANT,
        }))
    }

    /// ハンドルの指すオブジェクトと権限（表の外で使えるよう複製する）。
    fn object(&self, handle: CapHandle) -> Result<(Object, CapRights), AbiError> {
        let table = lock(&self.handles);
        let entry = table.get(handle)?;
        Ok((entry.object.clone(), entry.rights))
    }

    /// 取得したデバイスを表すハンドルを作る。権限は元の Capability と同じ（実行は除く）。
    fn insert_acquired(&self, object: Object, rights: CapRights) -> CapHandle {
        lock(&self.handles).insert(Entry {
            object,
            rights: CapRights {
                execute: false,
                ..rights
            },
        })
    }

    /// カーネルのソケットによるチャネルの端か。
    fn is_kernel_endpoint(object: &Object) -> bool {
        #[cfg(all(target_os = "linux", not(miri)))]
        if matches!(object, Object::Socket(_)) {
            return true;
        }
        let _ = object;
        false
    }

    /// プロセス内のチャネル（Linux 以外と Miri）。
    #[cfg_attr(
        all(target_os = "linux", not(miri)),
        allow(dead_code, reason = "Linux uses kernel sockets outside Miri")
    )]
    fn create_in_process_channel(&self) -> (CapHandle, CapHandle) {
        let (first, second) = (Arc::new(Side), Arc::new(Side));
        let channel = Arc::new(Channel {
            queues: [Mutex::default(), Mutex::default()],
            presence: [Arc::downgrade(&first), Arc::downgrade(&second)],
        });
        let mut table = lock(&self.handles);
        let mut end = |side, presence| {
            table.insert(Entry {
                object: Object::Endpoint(EndpointRef {
                    channel: channel.clone(),
                    side,
                    _presence: presence,
                }),
                rights: CapRights::READ_WRITE_GRANT,
            })
        };
        let a = end(0, first);
        let b = end(1, second);
        (a, b)
    }

    fn endpoint(&self, handle: CapHandle) -> Result<(EndpointRef, CapRights), AbiError> {
        let table = lock(&self.handles);
        match table.get(handle)? {
            Entry {
                object: Object::Endpoint(endpoint),
                rights,
            } => Ok((endpoint.clone(), *rights)),
            _ => Err(AbiError::InvalidHandle),
        }
    }
}

// ─── メモリ ─────────────────────────────────────────────────────────────────────

enum Mapping {
    Writable(memmap2::MmapMut),
    Fixed(memmap2::Mmap),
    /// 保護属性の変更に失敗して失われた。
    Lost,
}

struct HostAnonymous {
    mapping: Mapping,
    flags: MemoryFlags,
}

impl fmt::Debug for HostAnonymous {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostAnonymous")
            .field("len", &self.len())
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

fn fault(_: std::io::Error) -> AbiError {
    AbiError::HardwareFault
}

impl AnonymousMemory for HostAnonymous {
    fn len(&self) -> usize {
        self.bytes().len()
    }

    fn flags(&self) -> MemoryFlags {
        self.flags
    }

    fn bytes(&self) -> &[u8] {
        match &self.mapping {
            Mapping::Writable(m) => m,
            Mapping::Fixed(m) => m,
            Mapping::Lost => &[],
        }
    }

    fn bytes_mut(&mut self) -> Result<&mut [u8], AbiError> {
        match &mut self.mapping {
            Mapping::Writable(m) if self.flags == MemoryFlags::ReadWrite => Ok(m),
            _ => Err(AbiError::PermissionDenied),
        }
    }

    fn set_flags(&mut self, flags: MemoryFlags) -> Result<(), AbiError> {
        if flags == MemoryFlags::DmaUncached {
            return Err(AbiError::NotSupported);
        }
        if flags == self.flags {
            return Ok(());
        }
        // 書き込み可能な形に戻してから目的の属性にする（W^X：書き込みと実行は同時に許さない）
        let writable = match std::mem::replace(&mut self.mapping, Mapping::Lost) {
            Mapping::Writable(m) => m,
            Mapping::Fixed(m) => m.make_mut().map_err(fault)?,
            Mapping::Lost => return Err(AbiError::HardwareFault),
        };
        self.mapping = match flags {
            MemoryFlags::ReadWrite => Mapping::Writable(writable),
            MemoryFlags::ReadOnly => Mapping::Fixed(writable.make_read_only().map_err(fault)?),
            MemoryFlags::ReadExecute => Mapping::Fixed(writable.make_exec().map_err(fault)?),
            MemoryFlags::DmaUncached => unreachable!("rejected above"),
        };
        self.flags = flags;
        Ok(())
    }
}

/// 共有メモリの実体。
#[derive(Clone)]
enum SharedBacking {
    /// プロセス内（1 バイトずつアトミック）。
    Atomic(Arc<SharedObject>),
    /// `memfd`（`pread` / `pwrite`）。
    #[cfg(all(target_os = "linux", not(miri)))]
    MemFd(Arc<kernel::MemFd>),
}

impl SharedBacking {
    fn len(&self) -> usize {
        match self {
            Self::Atomic(object) => object.bytes.len(),
            #[cfg(all(target_os = "linux", not(miri)))]
            Self::MemFd(memfd) => memfd.len(),
        }
    }

    #[cfg_attr(
        not(all(target_os = "linux", not(miri))),
        allow(
            clippy::unnecessary_wraps,
            reason = "fails only with the Linux kernel objects"
        )
    )]
    fn read(&self, at: usize, out: &mut [u8]) -> Result<(), AbiError> {
        match self {
            Self::Atomic(object) => {
                let window = &object.bytes[at..at + out.len()];
                for (dst, src) in out.iter_mut().zip(window) {
                    *dst = src.load(Ordering::Relaxed);
                }
                Ok(())
            }
            #[cfg(all(target_os = "linux", not(miri)))]
            Self::MemFd(memfd) => memfd.read_at(at, out),
        }
    }

    #[cfg_attr(
        not(all(target_os = "linux", not(miri))),
        allow(
            clippy::unnecessary_wraps,
            reason = "fails only with the Linux kernel objects"
        )
    )]
    fn write(&self, at: usize, data: &[u8]) -> Result<(), AbiError> {
        match self {
            Self::Atomic(object) => {
                for (dst, &src) in object.bytes[at..at + data.len()].iter().zip(data) {
                    dst.store(src, Ordering::Relaxed);
                }
                Ok(())
            }
            #[cfg(all(target_os = "linux", not(miri)))]
            Self::MemFd(memfd) => memfd.write_at(at, data),
        }
    }
}

struct HostSharedMapping {
    backing: SharedBacking,
    offset: usize,
    len: usize,
    flags: MemoryFlags,
}

impl fmt::Debug for HostSharedMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostSharedMapping")
            .field("offset", &self.offset)
            .field("len", &self.len)
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

impl HostSharedMapping {
    /// 対応付けの中の `offset` から `len` バイトが範囲内なら、オブジェクトの中の位置を返す。
    fn locate(&self, offset: usize, len: usize) -> Result<usize, AbiError> {
        let end = offset.checked_add(len).ok_or(AbiError::InvalidArgument)?;
        if end > self.len {
            return Err(AbiError::InvalidArgument);
        }
        Ok(self.offset + offset)
    }
}

impl SharedMemory for HostSharedMapping {
    fn len(&self) -> usize {
        self.len
    }

    fn flags(&self) -> MemoryFlags {
        self.flags
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), AbiError> {
        let at = self.locate(offset, out.len())?;
        self.backing.read(at, out)
    }

    fn write_at(&self, offset: usize, data: &[u8]) -> Result<(), AbiError> {
        if self.flags != MemoryFlags::ReadWrite {
            return Err(AbiError::PermissionDenied);
        }
        let at = self.locate(offset, data.len())?;
        self.backing.write(at, data)
    }
}

impl MemoryHal for HostPlatform {
    fn map_anonymous(&self, size: usize, flags: MemoryFlags) -> Result<AnonymousRegion, AbiError> {
        if size == 0 {
            return Err(AbiError::InvalidArgument);
        }
        if flags == MemoryFlags::DmaUncached {
            return Err(AbiError::NotSupported);
        }
        let mapping = memmap2::MmapMut::map_anon(size).map_err(|_| AbiError::OutOfMemory)?;
        let mut memory = HostAnonymous {
            mapping: Mapping::Writable(mapping),
            flags: MemoryFlags::ReadWrite,
        };
        memory.set_flags(flags)?;
        Ok(AnonymousRegion::new(Box::new(memory)))
    }

    fn create_shared_object(&self, size: usize) -> Result<CapHandle, AbiError> {
        if size == 0 {
            return Err(AbiError::InvalidArgument);
        }
        if size > MAX_SHARED_OBJECT_BYTES {
            return Err(AbiError::OutOfMemory);
        }
        let object = Self::new_shared_object(size)?;
        Ok(lock(&self.handles).insert(Entry {
            object,
            // 共有メモリは実行できない
            rights: CapRights {
                execute: false,
                ..CapRights::ALL
            },
        }))
    }

    fn map_shared_object(
        &self,
        cap: CapHandle,
        offset: usize,
        size: usize,
        flags: MemoryFlags,
    ) -> Result<SharedMapping, AbiError> {
        let (backing, rights) = match lock(&self.handles).get(cap)? {
            Entry {
                object: Object::Shared(object),
                rights,
            } => (SharedBacking::Atomic(object.clone()), *rights),
            #[cfg(all(target_os = "linux", not(miri)))]
            Entry {
                object: Object::MemFd(memfd),
                rights,
            } => (SharedBacking::MemFd(memfd.clone()), *rights),
            _ => return Err(AbiError::InvalidHandle),
        };
        let needed = match flags {
            MemoryFlags::ReadOnly => CapRights::READ,
            MemoryFlags::ReadWrite => CapRights {
                read: true,
                write: true,
                ..CapRights::NONE
            },
            MemoryFlags::ReadExecute => return Err(AbiError::PermissionDenied),
            MemoryFlags::DmaUncached => return Err(AbiError::NotSupported),
        };
        if !rights.contains(needed) {
            return Err(AbiError::PermissionDenied);
        }
        let end = offset.checked_add(size).ok_or(AbiError::InvalidArgument)?;
        if size == 0 || end > backing.len() {
            return Err(AbiError::InvalidArgument);
        }
        Ok(SharedMapping::new(Box::new(HostSharedMapping {
            backing,
            offset,
            len: size,
            flags,
        })))
    }
}

// ─── IPC ─────────────────────────────────────────────────────────────────────────

impl IpcHal for HostPlatform {
    fn create_channel(&self) -> Result<(CapHandle, CapHandle), AbiError> {
        #[cfg(all(target_os = "linux", not(miri)))]
        {
            let (a, b) = kernel::socket_pair()?;
            let mut table = lock(&self.handles);
            let mut end = |socket| {
                table.insert(Entry {
                    object: Object::Socket(Arc::new(socket)),
                    rights: CapRights::READ_WRITE_GRANT,
                })
            };
            let a = end(a);
            let b = end(b);
            Ok((a, b))
        }
        #[cfg(not(all(target_os = "linux", not(miri))))]
        Ok(self.create_in_process_channel())
    }

    fn attenuate_handle(&self, cap: CapHandle, rights: CapRights) -> Result<CapHandle, AbiError> {
        let mut table = lock(&self.handles);
        let entry = table.get(cap)?;
        let narrowed = entry
            .rights
            .attenuate(rights)
            .ok_or(AbiError::PermissionDenied)?;
        let object = entry.object.clone();
        Ok(table.insert(Entry {
            object,
            rights: narrowed,
        }))
    }

    fn close_handle(&self, cap: CapHandle) -> Result<(), AbiError> {
        lock(&self.handles)
            .entries
            .remove(&cap.0)
            .map(drop)
            .ok_or(AbiError::InvalidHandle)
    }

    fn send_msg(
        &self,
        endpoint: CapHandle,
        bytes: &[u8],
        handles: &[CapHandle],
    ) -> Result<(), AbiError> {
        if bytes.len() > MAX_MESSAGE_BYTES || handles.len() > MAX_MESSAGE_HANDLES {
            return Err(AbiError::InvalidArgument);
        }
        let (target, attached) = {
            let table = lock(&self.handles);
            let entry = table.get(endpoint)?;
            let (target, rights) = (entry.object.clone(), entry.rights);
            if !matches!(target, Object::Endpoint(_)) && !Self::is_kernel_endpoint(&target) {
                return Err(AbiError::InvalidHandle);
            }
            if !rights.write || (!handles.is_empty() && !rights.grant) {
                return Err(AbiError::PermissionDenied);
            }
            let mut attached = Vec::with_capacity(handles.len());
            for &handle in handles {
                let entry = table.get(handle)?;
                if !entry.rights.grant {
                    return Err(AbiError::PermissionDenied);
                }
                attached.push(entry.clone());
            }
            (target, attached)
        };
        #[cfg(all(target_os = "linux", not(miri)))]
        if let Object::Socket(socket) = &target {
            // プロセス内だけのオブジェクト（デバイスなど）は預けて引換券で送る
            let mut tokens = Vec::new();
            let mut wires = Vec::with_capacity(attached.len());
            for entry in attached {
                let rights = entry.rights;
                let wire = match entry.object {
                    Object::Socket(socket) => kernel::Wire::Socket(socket),
                    Object::MemFd(memfd) => kernel::Wire::Shared(memfd),
                    _ => {
                        let mut token = [0u8; 16];
                        self.fill_random(&mut token)?;
                        let token = u128::from_le_bytes(token);
                        lock(local_in_flight()).insert(token, entry);
                        tokens.push(token);
                        kernel::Wire::Local(token)
                    }
                };
                wires.push((wire, rights));
            }
            let sent = kernel::send(socket, bytes, &wires);
            if sent.is_err() {
                // 届かなかったメッセージの預かり物は引き取る
                let mut in_flight = lock(local_in_flight());
                for token in tokens {
                    in_flight.remove(&token);
                }
            }
            return sent;
        }
        let Object::Endpoint(target) = target else {
            return Err(AbiError::InvalidHandle);
        };
        let peer = 1 - target.side;
        if target.channel.presence[peer].strong_count() == 0 {
            return Err(AbiError::PeerClosed);
        }
        let mut queue = lock(&target.channel.queues[peer]);
        if queue.len() >= QUEUE_CAPACITY {
            return Err(AbiError::WouldBlock);
        }
        queue.push_back(Message {
            bytes: bytes.to_vec(),
            handles: attached,
        });
        Ok(())
    }

    fn recv_msg(
        &self,
        endpoint: CapHandle,
        out_bytes: &mut [u8],
        out_handles: &mut [CapHandle],
    ) -> Result<Received, AbiError> {
        #[cfg(all(target_os = "linux", not(miri)))]
        if let (Object::Socket(socket), rights) = self.object(endpoint)? {
            if !rights.read {
                return Err(AbiError::PermissionDenied);
            }
            let incoming = kernel::recv(&socket, out_bytes, out_handles.len())?;
            // 引換券は先にまとめて引き換える（ほかのプロセスの券・使用済みの券は受け入れない）
            let mut entries = Vec::with_capacity(incoming.handles.len());
            let mut redeem_failed = false;
            {
                let mut in_flight = lock(local_in_flight());
                for (wire, rights) in incoming.handles {
                    let object = match wire {
                        kernel::Wire::Socket(socket) => Object::Socket(socket),
                        kernel::Wire::Shared(memfd) => Object::MemFd(memfd),
                        kernel::Wire::Local(token) => {
                            let Some(entry) = in_flight.remove(&token) else {
                                redeem_failed = true;
                                continue;
                            };
                            entry.object
                        }
                    };
                    entries.push(Entry { object, rights });
                }
            }
            if redeem_failed {
                return Err(AbiError::InvalidArgument);
            }
            let mut table = lock(&self.handles);
            let count = entries.len();
            for (slot, entry) in out_handles.iter_mut().zip(entries) {
                *slot = table.insert(entry);
            }
            return Ok(Received {
                bytes: incoming.bytes,
                handles: count,
            });
        }
        let (source, rights) = self.endpoint(endpoint)?;
        if !rights.read {
            return Err(AbiError::PermissionDenied);
        }
        // ロックの順序はキュー → ハンドル表（送信は表を放してからキューを取る）
        let mut queue = lock(&source.channel.queues[source.side]);
        let Some(next) = queue.front() else {
            let peer = 1 - source.side;
            return Err(if source.channel.presence[peer].strong_count() == 0 {
                AbiError::PeerClosed
            } else {
                AbiError::WouldBlock
            });
        };
        if next.bytes.len() > out_bytes.len() || next.handles.len() > out_handles.len() {
            return Err(AbiError::BufferTooSmall {
                bytes: next.bytes.len(),
                handles: next.handles.len(),
            });
        }
        let message = queue.pop_front().expect("checked above");
        drop(queue);
        out_bytes[..message.bytes.len()].copy_from_slice(&message.bytes);
        let mut table = lock(&self.handles);
        for (slot, entry) in out_handles.iter_mut().zip(message.handles.iter()) {
            *slot = table.insert(entry.clone());
        }
        Ok(Received {
            bytes: message.bytes.len(),
            handles: message.handles.len(),
        })
    }
}

// ─── タスク ───────────────────────────────────────────────────────────────────────

fn process_start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn saturating_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(target_os = "linux")]
mod wait {
    use super::{AbiError, AtomicU32, Duration, WaitOutcome};
    use rustix::io::Errno;
    use rustix::thread::futex;

    pub(super) fn wait(
        word: &AtomicU32,
        expected: u32,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, AbiError> {
        let timeout = timeout.map(|t| futex::Timespec {
            tv_sec: i64::try_from(t.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(t.subsec_nanos()),
        });
        match futex::wait(word, futex::Flags::PRIVATE, expected, timeout.as_ref()) {
            // 割り込み（EINTR）も「起こされた」として返す。呼び出し側は値を確かめ直す
            Ok(()) | Err(Errno::INTR) => Ok(WaitOutcome::Woken),
            Err(Errno::AGAIN) => Ok(WaitOutcome::ValueChanged),
            Err(Errno::TIMEDOUT) => Ok(WaitOutcome::TimedOut),
            Err(_) => Err(AbiError::HardwareFault),
        }
    }

    pub(super) fn wake(word: &AtomicU32, count: u32) -> Result<u32, AbiError> {
        futex::wake(word, futex::Flags::PRIVATE, count)
            .map(|woken| u32::try_from(woken).unwrap_or(u32::MAX))
            .map_err(|_| AbiError::HardwareFault)
    }
}

/// Linux 以外：アドレスごとの世代番号と条件変数で futex と同じ約束を守る。
#[cfg(not(target_os = "linux"))]
mod wait {
    use super::{AbiError, AtomicU32, Duration, WaitOutcome, lock};
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
    use std::time::Instant;

    #[derive(Default)]
    struct Parker {
        /// (世代, 待っている数)
        state: Mutex<(u64, u32)>,
        condvar: Condvar,
    }

    fn parker(word: &AtomicU32) -> Arc<Parker> {
        static PARKERS: OnceLock<Mutex<HashMap<usize, Arc<Parker>>>> = OnceLock::new();
        // アドレスを鍵にするだけで、参照外しはしない
        let key = std::ptr::from_ref(word) as usize;
        lock(PARKERS.get_or_init(Mutex::default))
            .entry(key)
            .or_default()
            .clone()
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "same signature as the futex backend, which can fail"
    )]
    pub(super) fn wait(
        word: &AtomicU32,
        expected: u32,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, AbiError> {
        let parker = parker(word);
        let mut state = lock(&parker.state);
        // 起こす側は値を変えてから同じロックを取るので、ここで確かめれば取りこぼさない
        if word.load(std::sync::atomic::Ordering::SeqCst) != expected {
            return Ok(WaitOutcome::ValueChanged);
        }
        let generation = state.0;
        state.1 += 1;
        let deadline = timeout.map(|t| Instant::now() + t);
        let outcome = loop {
            if state.0 != generation {
                break WaitOutcome::Woken;
            }
            match deadline {
                None => {
                    state = parker
                        .condvar
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break WaitOutcome::TimedOut;
                    }
                    state = parker
                        .condvar
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        };
        state.1 -= 1;
        Ok(outcome)
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "same signature as the futex backend, which can fail"
    )]
    pub(super) fn wake(word: &AtomicU32, count: u32) -> Result<u32, AbiError> {
        let parker = parker(word);
        let mut state = lock(&parker.state);
        state.0 = state.0.wrapping_add(1);
        let waiting = state.1;
        drop(state);
        // 待っている全員を起こす（futex と同じく、余分に起きた側は値を確かめ直す）
        parker.condvar.notify_all();
        Ok(waiting.min(count))
    }
}

impl TaskHal for HostPlatform {
    fn spawn_thread(&self, task: Box<dyn FnOnce() + Send + 'static>) -> Result<(), AbiError> {
        std::thread::Builder::new()
            .name("penumbra-abi-task".into())
            .spawn(task)
            .map(drop)
            .map_err(|_| AbiError::OutOfMemory)
    }

    fn wait_on_address(
        &self,
        word: &AtomicU32,
        expected: u32,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, AbiError> {
        wait::wait(word, expected, timeout)
    }

    fn wake_address(&self, word: &AtomicU32, count: u32) -> Result<u32, AbiError> {
        wait::wake(word, count)
    }

    fn monotonic_now_ns(&self) -> u64 {
        saturating_ns(process_start().elapsed())
    }

    fn realtime_now_ns(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, saturating_ns)
    }
}

// ─── デバイス ─────────────────────────────────────────────────────────────────────

impl DeviceHal for HostPlatform {
    fn acquire_nic_dma_ring(&self, _cap: CapHandle) -> Result<CapHandle, AbiError> {
        // AF_XDP / VFIO は `feat/userspace-net-stack` で
        Err(AbiError::NotSupported)
    }

    fn acquire_display_surface(&self, cap: CapHandle) -> Result<CapHandle, AbiError> {
        let (Object::Display(device), rights) = self.object(cap)? else {
            return Err(AbiError::InvalidHandle);
        };
        if !rights.write {
            return Err(AbiError::PermissionDenied);
        }
        let lease = device.lease()?;
        Ok(self.insert_acquired(Object::Surface(Acquired { device, lease }), rights))
    }

    fn display_info(&self, surface: CapHandle) -> Result<DisplayInfo, AbiError> {
        let (Object::Surface(surface), rights) = self.object(surface)? else {
            return Err(AbiError::InvalidHandle);
        };
        if !rights.read {
            return Err(AbiError::PermissionDenied);
        }
        let output = lock(&surface.device.device);
        let (width, height) = output.size();
        Ok(DisplayInfo {
            width,
            height,
            refresh_hz: output.refresh_hz(),
            name: output.summary(),
        })
    }

    fn present(
        &self,
        surface: CapHandle,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), AbiError> {
        let (Object::Surface(surface), rights) = self.object(surface)? else {
            return Err(AbiError::InvalidHandle);
        };
        if !rights.write {
            return Err(AbiError::PermissionDenied);
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(AbiError::InvalidArgument)?;
        if rgba.len() != expected {
            return Err(AbiError::InvalidArgument);
        }
        lock(&surface.device.device)
            .present(rgba, (width, height))
            .map_err(fault)
    }

    fn acquire_input_device(&self, cap: CapHandle) -> Result<CapHandle, AbiError> {
        let (Object::Input(device), rights) = self.object(cap)? else {
            return Err(AbiError::InvalidHandle);
        };
        if !rights.read {
            return Err(AbiError::PermissionDenied);
        }
        let lease = device.lease()?;
        Ok(self.insert_acquired(Object::InputReader(Acquired { device, lease }), rights))
    }

    fn poll_input(
        &self,
        input: CapHandle,
        timeout: Option<Duration>,
    ) -> Result<Vec<InputEvent>, AbiError> {
        let (Object::InputReader(reader), rights) = self.object(input)? else {
            return Err(AbiError::InvalidHandle);
        };
        if !rights.read {
            return Err(AbiError::PermissionDenied);
        }
        lock(&reader.device.device)
            .poll_events(timeout)
            .map_err(fault)
    }

    fn sign_hardware_attestation(
        &self,
        _tpm_cap: CapHandle,
        _digest: &[u8; 32],
        _out_signature: &mut [u8],
    ) -> Result<usize, AbiError> {
        // TPM 2.0 は `feat/hal-tpm-signer` で
        Err(AbiError::NotSupported)
    }

    fn fill_random(&self, out: &mut [u8]) -> Result<(), AbiError> {
        getrandom::getrandom(out).map_err(|_| AbiError::HardwareFault)
    }
}
