//! 別のプロセスとのチャネルと共有メモリ（ADR-0057）。
//!
//! このテストバイナリ自身を子プロセスとして起動し（`child_side` だけを実行）、名前付き Unix ソケットで
//! つないで、`SCM_RIGHTS` で渡した共有メモリ（`memfd`）とチャネルの端を子が実際に使えることを確かめる。
//! プロセス内だけのオブジェクト（デバイス）は別のプロセスでは引き換えられないことも確かめる。

#![cfg(all(target_os = "linux", not(miri)))]

use penumbra_hal::display::MemoryDisplay;
use penumbra_hal::sys_abi::HostPlatform;
use penumbra_sys_abi::{AbiError, CapHandle, IpcHal, MemoryFlags, MemoryHal, Received};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 子プロセスに接続先を伝える環境変数。
const CHILD_SOCKET: &str = "PENUMBRA_TEST_IPC_SOCKET";

/// 届くまで待って受け取る（最大 10 秒）。
fn recv_wait(
    platform: &HostPlatform,
    endpoint: CapHandle,
    bytes: &mut [u8],
    handles: &mut [CapHandle],
) -> Result<Received, AbiError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match platform.recv_msg(endpoint, bytes, handles) {
            Err(AbiError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// 子プロセス側。環境変数がなければ何もしない（通常のテスト実行）。
#[test]
fn child_side() {
    let Ok(path) = std::env::var(CHILD_SOCKET) else {
        return;
    };
    let platform = HostPlatform::new();
    let endpoint = platform
        .connect_unix(std::path::Path::new(&path))
        .expect("connect to the parent");

    // 1 通目：共有メモリと返信用のチャネルの端
    let mut bytes = [0u8; 64];
    let mut handles = [CapHandle(0); 2];
    let got = recv_wait(&platform, endpoint, &mut bytes, &mut handles).expect("first message");
    assert_eq!(&bytes[..got.bytes], b"hello");
    assert_eq!(got.handles, 2);
    let [shared, reply] = handles;

    let view = platform
        .map_shared_object(shared, 0, 64, MemoryFlags::ReadWrite)
        .expect("map the parent's memory");
    let mut seen = [0u8; 11];
    view.read_at(0, &mut seen).expect("read");
    assert_eq!(&seen, b"from parent");
    view.write_at(32, b"from child").expect("write");

    // 2 通目：親のプロセスのデバイス。別のプロセスでは引き換えられない
    let mut handles = [CapHandle(0); 1];
    assert_eq!(
        recv_wait(&platform, endpoint, &mut bytes, &mut handles).err(),
        Some(AbiError::InvalidArgument),
        "a process-local object must not cross into another process"
    );

    platform
        .send_msg(reply, b"done", &[])
        .expect("reply over the delegated channel");
}

#[test]
fn handles_cross_into_another_process() {
    let dir = std::env::temp_dir().join(format!(
        "penumbra-ipc-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path: PathBuf = dir.join("ipc.sock");

    let platform = HostPlatform::new();
    let listener = platform.listen_unix(&path).expect("listen");
    let child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "child_side",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(CHILD_SOCKET, &path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the child process");

    let (endpoint, peer) = platform
        .accept_unix(&listener, Some(Duration::from_secs(10)))
        .expect("the child connects");
    // カーネルが報告した相手は、起動した子プロセスそのもの
    assert_eq!(peer.pid, i32::try_from(child.id()).expect("pid"));
    let own_uid = std::fs::metadata("/proc/self").expect("proc").uid();
    assert_eq!(peer.uid, own_uid);

    let shared = platform.create_shared_object(64).expect("shared object");
    let view = platform
        .map_shared_object(shared, 0, 64, MemoryFlags::ReadWrite)
        .expect("map");
    view.write_at(0, b"from parent").expect("write");
    let (mine, theirs) = platform.create_channel().expect("reply channel");
    platform
        .send_msg(endpoint, b"hello", &[shared, theirs])
        .expect("send memory and a channel end to the child");

    let (display, _frames) = MemoryDisplay::new(8, 8);
    let device = platform.grant_display(Box::new(display));
    platform
        .send_msg(endpoint, b"device", &[device])
        .expect("the send itself succeeds");

    let mut bytes = [0u8; 16];
    let got = recv_wait(&platform, mine, &mut bytes, &mut []);
    let output = child.wait_with_output().expect("child exits");
    let report = format!(
        "child stdout:\n{}\nchild stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let got = got.unwrap_or_else(|e| panic!("no reply from the child: {e}\n{report}"));
    assert_eq!(&bytes[..got.bytes], b"done", "{report}");
    assert!(output.status.success(), "{report}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "the child must have run child_side: {report}"
    );

    // 子が書いた内容が、親の対応付けから見える
    let mut seen = [0u8; 10];
    view.read_at(32, &mut seen).expect("read");
    assert_eq!(&seen, b"from child");

    // 子が終了すると、相手が閉じたことが分かる
    assert_eq!(
        recv_wait(&platform, endpoint, &mut bytes, &mut []).err(),
        Some(AbiError::PeerClosed)
    );
    drop(listener);
    assert!(!path.exists(), "the listener removes its socket file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn connecting_to_nothing_and_binding_twice_fail() {
    let dir = std::env::temp_dir().join(format!("penumbra-ipc-errors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let platform = HostPlatform::new();
    assert_eq!(
        platform.connect_unix(&dir.join("missing.sock")).err(),
        Some(AbiError::PeerClosed)
    );
    let path = dir.join("taken.sock");
    let listener = platform.listen_unix(&path).expect("listen");
    assert_eq!(
        platform.listen_unix(&path).err(),
        Some(AbiError::InvalidArgument)
    );
    assert_eq!(
        platform
            .accept_unix(&listener, Some(Duration::from_millis(50)))
            .err(),
        Some(AbiError::WouldBlock),
        "accept times out when nobody connects"
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}
