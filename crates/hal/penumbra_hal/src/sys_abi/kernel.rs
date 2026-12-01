//! Linux のカーネルオブジェクトによるチャネルと共有メモリ（ADR-0057）。
//!
//! - チャネル: `AF_UNIX` / `SOCK_SEQPACKET` のソケット（メッセージの境界を保つ）。
//!   ハンドルはファイル記述子として `SCM_RIGHTS` で運ぶので、別のプロセスへもそのまま渡せる。
//! - 共有メモリ: 大きさを封印した `memfd`。`mmap` は `unsafe` を要するため使わず、
//!   `pread` / `pwrite` のコピーで読み書きする（同時の読み書きでもデータ競合にならない）。
//!
//! メッセージの形式: `[ハンドル数 u16 LE][(種類 u8, 権限 u8) × ハンドル数][トークン 16 バイト × プロセス内オブジェクトの数][本文]`。
//! プロセス内だけのオブジェクト（デバイスなど）は記述子にできないため、送り手のプロセスの表に預けた
//! 一度きりの乱数トークンで運ぶ。同じプロセスの受け手だけが引き換えられる。
//! 受け手は送り手を信頼しない：ヘッダの数と受け取った記述子の数、記述子の種類（`fstat`）を照合し、
//! 共有メモリの大きさは `fstat` から取る。権限はヘッダで運ぶが、Linux の記述子は開いたモード以上に
//! 絞れないため、プロセスをまたぐと助言にとどまる（隔離は Milestone 5 のカーネルで）。

use super::{AbiError, CapRights, MAX_MESSAGE_BYTES, MAX_MESSAGE_HANDLES};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{FileType, MemfdFlags, SealFlags};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
};
use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const KIND_ENDPOINT: u8 = 1;
const KIND_SHARED: u8 = 2;
const KIND_LOCAL: u8 = 3;
const TOKEN_BYTES: usize = 16;

fn errno(e: Errno) -> AbiError {
    match e {
        Errno::AGAIN => AbiError::WouldBlock,
        Errno::PIPE | Errno::CONNRESET | Errno::NOTCONN => AbiError::PeerClosed,
        Errno::NOMEM | Errno::NOBUFS | Errno::MFILE | Errno::NFILE => AbiError::OutOfMemory,
        Errno::MSGSIZE | Errno::INVAL => AbiError::InvalidArgument,
        Errno::BADF => AbiError::InvalidHandle,
        _ => AbiError::HardwareFault,
    }
}

fn rights_to_bits(rights: CapRights) -> u8 {
    u8::from(rights.read)
        | u8::from(rights.write) << 1
        | u8::from(rights.execute) << 2
        | u8::from(rights.grant) << 3
}

fn rights_from_bits(bits: u8) -> CapRights {
    CapRights {
        read: bits & 1 != 0,
        write: bits & 2 != 0,
        execute: bits & 4 != 0,
        grant: bits & 8 != 0,
    }
}

// ─── チャネル ─────────────────────────────────────────────────────────────────

/// チャネルの端（`SOCK_SEQPACKET` のソケット）。
#[derive(Debug)]
pub(super) struct Socket {
    fd: OwnedFd,
    /// 覗いてから受け取るまでの間に、別のスレッドに割り込まれないようにする。
    recv_lock: Mutex<()>,
}

impl Socket {
    fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            recv_lock: Mutex::new(()),
        }
    }
}

/// メッセージで運ぶカーネルオブジェクト。
#[derive(Debug, Clone)]
pub(super) enum Wire {
    Socket(Arc<Socket>),
    Shared(Arc<MemFd>),
    /// 送り手のプロセスに預けたオブジェクトの引換券。
    Local(u128),
}

impl Wire {
    fn kind(&self) -> u8 {
        match self {
            Self::Socket(_) => KIND_ENDPOINT,
            Self::Shared(_) => KIND_SHARED,
            Self::Local(_) => KIND_LOCAL,
        }
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Self::Socket(socket) => Some(socket.fd.as_fd()),
            Self::Shared(memfd) => Some(memfd.fd.as_fd()),
            Self::Local(_) => None,
        }
    }
}

/// 両端のソケットを作る（どちらもノンブロッキング）。
pub(super) fn socket_pair() -> Result<(Socket, Socket), AbiError> {
    let (a, b) = rustix::net::socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(errno)?;
    Ok((Socket::new(a), Socket::new(b)))
}

/// `bytes` と `attached`（オブジェクトと、受け手に付ける権限）を送る。
pub(super) fn send(
    socket: &Socket,
    bytes: &[u8],
    attached: &[(Wire, CapRights)],
) -> Result<(), AbiError> {
    let count = u16::try_from(attached.len()).map_err(|_| AbiError::InvalidArgument)?;
    let mut header = Vec::with_capacity(2 + attached.len() * 2);
    header.extend_from_slice(&count.to_le_bytes());
    for (object, rights) in attached {
        header.push(object.kind());
        header.push(rights_to_bits(*rights));
    }
    for (object, _) in attached {
        if let Wire::Local(token) = object {
            header.extend_from_slice(&token.to_le_bytes());
        }
    }
    let fds: Vec<BorrowedFd<'_>> = attached
        .iter()
        .filter_map(|(object, _)| object.fd())
        .collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_MESSAGE_HANDLES))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(AbiError::InvalidArgument);
    }
    rustix::net::sendmsg(
        &socket.fd,
        &[IoSlice::new(&header), IoSlice::new(bytes)],
        &mut control,
        SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
    )
    .map_err(errno)?;
    Ok(())
}

/// 受け取ったメッセージ。
pub(super) struct Incoming {
    pub(super) bytes: usize,
    pub(super) handles: Vec<(Wire, CapRights)>,
}

/// 次のメッセージを受け取る。受け取り用の領域が足りなければ取り出さずに `BufferTooSmall`。
pub(super) fn recv(
    socket: &Socket,
    out_bytes: &mut [u8],
    max_handles: usize,
) -> Result<Incoming, AbiError> {
    let _exclusive = socket
        .recv_lock
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    // 1. 覗いて全体の長さとヘッダを知る（記述子は受け取らない）
    let (_, length) = rustix::net::recv(
        &socket.fd,
        &mut [0u8; 0][..],
        RecvFlags::PEEK | RecvFlags::TRUNC | RecvFlags::DONTWAIT,
    )
    .map_err(errno)?;
    if length == 0 {
        // メッセージは必ずヘッダを持つので、長さ 0 は相手のすべての端が閉じたこと
        return Err(AbiError::PeerClosed);
    }
    let mut buffer = vec![0u8; length];
    rustix::net::recv(
        &socket.fd,
        &mut buffer[..],
        RecvFlags::PEEK | RecvFlags::DONTWAIT,
    )
    .map_err(errno)?;
    let (kinds, tokens, body_start) = parse_header(&buffer)?;
    let body = length - body_start;
    if body > out_bytes.len() || kinds.len() > max_handles {
        return Err(AbiError::BufferTooSmall {
            bytes: body,
            handles: kinds.len(),
        });
    }

    // 2. 本当に受け取る（記述子も）
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_MESSAGE_HANDLES))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = rustix::net::recvmsg(
        &socket.fd,
        &mut [IoSliceMut::new(&mut buffer)],
        &mut control,
        RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
    )
    .map_err(errno)?;
    let mut fds: Vec<OwnedFd> = Vec::new();
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = message {
            fds.extend(rights);
        }
    }
    if received.bytes != length
        || received
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
        || fds.len() != kinds.len() - tokens.len()
    {
        // 受け取った記述子は `fds` と一緒に閉じる
        return Err(AbiError::InvalidArgument);
    }

    let mut handles = Vec::with_capacity(kinds.len());
    let mut fds = fds.into_iter();
    let mut tokens = tokens.into_iter();
    for (kind, rights) in kinds {
        if kind == KIND_LOCAL {
            let token = tokens.next().ok_or(AbiError::InvalidArgument)?;
            handles.push((Wire::Local(token), rights));
            continue;
        }
        let fd = fds.next().ok_or(AbiError::InvalidArgument)?;
        let stat = rustix::fs::fstat(&fd).map_err(errno)?;
        let file_type = FileType::from_raw_mode(stat.st_mode);
        let object = match (kind, file_type) {
            (KIND_ENDPOINT, FileType::Socket) => Wire::Socket(Arc::new(Socket::new(fd))),
            (KIND_SHARED, FileType::RegularFile) => {
                let len = usize::try_from(stat.st_size).map_err(|_| AbiError::InvalidArgument)?;
                Wire::Shared(Arc::new(MemFd { fd, len }))
            }
            // 申告と違う種類の記述子は受け入れない
            _ => return Err(AbiError::InvalidArgument),
        };
        handles.push((object, rights));
    }
    // 受け取ったソケットの端はノンブロッキングにする
    for (object, _) in &handles {
        if let Wire::Socket(socket) = object {
            rustix::io::ioctl_fionbio(&socket.fd, true).map_err(errno)?;
        }
    }
    out_bytes[..body].copy_from_slice(&buffer[body_start..]);
    Ok(Incoming {
        bytes: body,
        handles,
    })
}

/// 読んだヘッダ：各ハンドルの（種類, 権限）、プロセス内オブジェクトのトークン、本文の開始位置。
type Header = (Vec<(u8, CapRights)>, Vec<u128>, usize);

/// ヘッダを読む。
fn parse_header(message: &[u8]) -> Result<Header, AbiError> {
    let count_bytes: [u8; 2] = message
        .get(..2)
        .and_then(|b| b.try_into().ok())
        .ok_or(AbiError::InvalidArgument)?;
    let count = usize::from(u16::from_le_bytes(count_bytes));
    if count > MAX_MESSAGE_HANDLES {
        return Err(AbiError::InvalidArgument);
    }
    let table = message
        .get(2..2 + count * 2)
        .ok_or(AbiError::InvalidArgument)?;
    let kinds: Vec<(u8, CapRights)> = table
        .chunks_exact(2)
        .map(|pair| (pair[0], rights_from_bits(pair[1])))
        .collect();
    let locals = kinds.iter().filter(|(kind, _)| *kind == KIND_LOCAL).count();
    let tokens_start = 2 + count * 2;
    let tokens = message
        .get(tokens_start..tokens_start + locals * TOKEN_BYTES)
        .ok_or(AbiError::InvalidArgument)?
        .chunks_exact(TOKEN_BYTES)
        .map(|chunk| u128::from_le_bytes(chunk.try_into().expect("16 bytes")))
        .collect();
    let body_start = tokens_start + locals * TOKEN_BYTES;
    if message.len() - body_start > MAX_MESSAGE_BYTES {
        return Err(AbiError::InvalidArgument);
    }
    Ok((kinds, tokens, body_start))
}

// ─── 共有メモリ ───────────────────────────────────────────────────────────────

/// 共有メモリオブジェクト（`memfd`）。
#[derive(Debug)]
pub(super) struct MemFd {
    fd: OwnedFd,
    len: usize,
}

impl MemFd {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// `offset` から `out` を埋める。
    pub(super) fn read_at(&self, mut offset: usize, mut out: &mut [u8]) -> Result<(), AbiError> {
        while !out.is_empty() {
            let read = rustix::io::pread(&self.fd, &mut *out, offset as u64).map_err(errno)?;
            if read == 0 {
                return Err(AbiError::InvalidArgument);
            }
            offset += read;
            out = &mut out[read..];
        }
        Ok(())
    }

    /// `offset` から `data` を書く。
    pub(super) fn write_at(&self, mut offset: usize, mut data: &[u8]) -> Result<(), AbiError> {
        while !data.is_empty() {
            let written = rustix::io::pwrite(&self.fd, data, offset as u64).map_err(errno)?;
            if written == 0 {
                return Err(AbiError::HardwareFault);
            }
            offset += written;
            data = &data[written..];
        }
        Ok(())
    }
}

/// `size` バイトの共有メモリを作り、大きさを封印する（相手が縮めたり伸ばしたりできない）。
pub(super) fn create_memfd(size: usize) -> Result<MemFd, AbiError> {
    let fd = rustix::fs::memfd_create(
        "penumbra-shared",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .map_err(errno)?;
    rustix::fs::ftruncate(&fd, size as u64).map_err(errno)?;
    rustix::fs::fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)
        .map_err(errno)?;
    Ok(MemFd { fd, len: size })
}

// ─── 最初の接続（名前付き Unix ソケット） ─────────────────────────────────────

/// 接続してきたプロセスの資格情報（カーネルが報告する）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// 名前付き Unix ソケットの待ち受け。破棄するとソケットのファイルを消す。
#[derive(Debug)]
pub struct UnixEndpointListener {
    fd: OwnedFd,
    path: PathBuf,
}

pub(super) fn listen(path: &Path) -> Result<UnixEndpointListener, AbiError> {
    let address = SocketAddrUnix::new(path).map_err(|_| AbiError::InvalidArgument)?;
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(errno)?;
    rustix::net::bind(&fd, &address).map_err(|e| match e {
        Errno::ADDRINUSE => AbiError::InvalidArgument,
        Errno::ACCESS | Errno::PERM => AbiError::PermissionDenied,
        other => errno(other),
    })?;
    rustix::net::listen(&fd, 16).map_err(errno)?;
    Ok(UnixEndpointListener {
        fd,
        path: path.to_path_buf(),
    })
}

impl UnixEndpointListener {
    /// 待ち受けているパス。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 次の接続を最大 `timeout` まで待つ。時間切れは `WouldBlock`。
    pub(super) fn accept(
        &self,
        timeout: Option<Duration>,
    ) -> Result<(Socket, PeerCredentials), AbiError> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let timeout = timeout
            .map(|t| Timespec::try_from(t).map_err(|_| AbiError::InvalidArgument))
            .transpose()?;
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        let ready = poll(&mut fds, timeout.as_ref()).map_err(errno)?;
        if ready == 0 {
            return Err(AbiError::WouldBlock);
        }
        let fd = rustix::net::accept_with(&self.fd, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK)
            .map_err(errno)?;
        let credentials = rustix::net::sockopt::socket_peercred(&fd).map_err(errno)?;
        Ok((
            Socket::new(fd),
            PeerCredentials {
                pid: credentials.pid.as_raw_nonzero().get(),
                uid: credentials.uid.as_raw(),
                gid: credentials.gid.as_raw(),
            },
        ))
    }
}

impl Drop for UnixEndpointListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) fn connect(path: &Path) -> Result<Socket, AbiError> {
    let address = SocketAddrUnix::new(path).map_err(|_| AbiError::InvalidArgument)?;
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(errno)?;
    rustix::net::connect(&fd, &address).map_err(|e| match e {
        Errno::NOENT | Errno::CONNREFUSED => AbiError::PeerClosed,
        Errno::ACCESS | Errno::PERM => AbiError::PermissionDenied,
        other => errno(other),
    })?;
    rustix::io::ioctl_fionbio(&fd, true).map_err(errno)?;
    Ok(Socket::new(fd))
}
