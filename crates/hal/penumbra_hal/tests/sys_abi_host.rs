//! `penumbra_hal::sys_abi::HostPlatform`（ADR-0055）のテスト。
//!
//! 共通の約束は `penumbra_sys_abi::conformance` で確かめ、ここではホスト実装に固有の上限と
//! 実行可能メモリ・スレッド間のやり取りを加えて確かめる。IPC はプロセス内の処理だけなので Miri でも実行する。

use penumbra_hal::sys_abi::{HostPlatform, MAX_MESSAGE_BYTES, MAX_MESSAGE_HANDLES, QUEUE_CAPACITY};
use penumbra_sys_abi::{
    AbiError, CapHandle, IpcHal, MemoryFlags, MemoryHal, OsPlatform, TaskHal, conformance,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

fn assert_platform<P: OsPlatform>(_: &P) {}

#[test]
#[cfg_attr(miri, ignore = "maps host memory")]
fn conforms_to_the_memory_contract() {
    let platform = HostPlatform::new();
    assert_platform(&platform);
    conformance::memory(&platform);
}

#[test]
fn conforms_to_the_ipc_contract() {
    conformance::ipc(&HostPlatform::new());
}

#[test]
#[cfg_attr(miri, ignore = "uses futex and host threads")]
fn conforms_to_the_task_contract() {
    conformance::task(&Arc::new(HostPlatform::new()));
}

#[test]
#[cfg_attr(miri, ignore = "uses the OS random source")]
fn conforms_to_the_device_contract() {
    conformance::device(&HostPlatform::new());
}

#[test]
fn messages_and_queues_are_bounded() {
    let platform = HostPlatform::new();
    let (a, b) = platform.create_channel().expect("channel");
    assert_eq!(
        platform
            .send_msg(a, &vec![0; MAX_MESSAGE_BYTES + 1], &[])
            .err(),
        Some(AbiError::InvalidArgument)
    );
    platform
        .send_msg(a, &vec![7; MAX_MESSAGE_BYTES], &[])
        .expect("the largest message fits");
    let mut buf = vec![0; MAX_MESSAGE_BYTES];
    platform.recv_msg(b, &mut buf, &mut []).expect("recv");
    assert!(buf.iter().all(|&x| x == 7));

    let too_many = vec![a; MAX_MESSAGE_HANDLES + 1];
    assert_eq!(
        platform.send_msg(a, b"", &too_many).err(),
        Some(AbiError::InvalidArgument)
    );

    if cfg!(all(target_os = "linux", not(miri))) {
        // カーネルのソケットはバッファの大きさで止まる
        let mut sent = 0;
        while platform.send_msg(a, b"x", &[]).is_ok() {
            sent += 1;
            assert!(sent < 1_000_000, "the socket buffer must fill up");
        }
        assert_eq!(
            platform.send_msg(a, b"x", &[]).err(),
            Some(AbiError::WouldBlock)
        );
    } else {
        for _ in 0..QUEUE_CAPACITY {
            platform.send_msg(a, b"x", &[]).expect("room");
        }
        assert_eq!(
            platform.send_msg(a, b"x", &[]).err(),
            Some(AbiError::WouldBlock)
        );
    }
}

#[test]
fn an_endpoint_in_flight_keeps_its_side_open() {
    let platform = HostPlatform::new();
    let (a, b) = platform.create_channel().expect("first channel");
    let (c, d) = platform.create_channel().expect("second channel");
    // a を c 経由で送ってから手元のハンドルを閉じても、a の側は開いたまま
    platform.send_msg(c, b"take a", &[a]).expect("send a");
    platform.close_handle(a).expect("close a");
    platform
        .send_msg(b, b"to a", &[])
        .expect("a is still reachable");

    let mut bytes = [0u8; 16];
    let mut handles = [CapHandle(0); 1];
    platform
        .recv_msg(d, &mut bytes, &mut handles)
        .expect("receive a");
    let mut inbox = [0u8; 16];
    let got = platform
        .recv_msg(handles[0], &mut inbox, &mut [])
        .expect("read through the delivered handle");
    assert_eq!(&inbox[..got.bytes], b"to a");

    platform.close_handle(handles[0]).expect("close");
    assert_eq!(
        platform.send_msg(b, b"x", &[]).err(),
        Some(AbiError::PeerClosed)
    );
}

#[test]
#[cfg_attr(miri, ignore = "maps host memory")]
fn memory_can_become_executable_but_never_writable_and_executable() {
    let platform = HostPlatform::new();
    let mut region = platform
        .map_anonymous(4096, MemoryFlags::ReadWrite)
        .expect("map");
    // x86-64 / AArch64 で害のない命令列（ここでは実行しない）
    region.bytes_mut().expect("writable")[..4].copy_from_slice(&[0xc3, 0x90, 0x90, 0x90]);
    platform
        .protect(&mut region, MemoryFlags::ReadExecute)
        .expect("make executable");
    assert_eq!(region.flags(), MemoryFlags::ReadExecute);
    assert_eq!(&region.bytes()[..4], &[0xc3, 0x90, 0x90, 0x90]);
    assert_eq!(
        region.bytes_mut().err(),
        Some(AbiError::PermissionDenied),
        "W^X: executable memory is not writable"
    );
    platform
        .protect(&mut region, MemoryFlags::ReadWrite)
        .expect("back to writable");
    assert_eq!(region.bytes()[0], 0xc3);
    assert_eq!(
        platform.map_anonymous(4096, MemoryFlags::DmaUncached).err(),
        Some(AbiError::NotSupported)
    );
}

#[test]
#[cfg_attr(miri, ignore = "uses futex and host threads")]
fn threads_hand_off_work_through_a_channel_and_a_futex_word() {
    // 送り手のスレッドがメッセージを入れて合図し、受け手は合図の語で待つ
    let platform = Arc::new(HostPlatform::new());
    let (tx, rx) = platform.create_channel().expect("channel");
    let signal = Arc::new(AtomicU32::new(0));
    let total: u32 = 200;
    let (task_platform, task_signal) = (platform.clone(), signal.clone());
    platform
        .spawn_thread(Box::new(move || {
            for i in 0..total {
                loop {
                    match task_platform.send_msg(tx, &i.to_le_bytes(), &[]) {
                        Ok(()) => break,
                        Err(AbiError::WouldBlock) => std::thread::yield_now(),
                        Err(e) => panic!("send: {e}"),
                    }
                }
                task_signal.fetch_add(1, Ordering::Release);
                task_platform.wake_address(&task_signal, 1).expect("wake");
            }
        }))
        .expect("spawn");

    let mut received = 0;
    let mut seen = 0;
    while received < total {
        let mut buf = [0u8; 4];
        match platform.recv_msg(rx, &mut buf, &mut []) {
            Ok(_) => {
                assert_eq!(u32::from_le_bytes(buf), received);
                received += 1;
            }
            Err(AbiError::WouldBlock) => {
                platform
                    .wait_on_address(&signal, seen, Some(Duration::from_secs(5)))
                    .expect("wait");
                seen = signal.load(Ordering::Acquire);
            }
            Err(e) => panic!("recv: {e}"),
        }
    }
}

#[test]
fn conforms_to_the_display_contract() {
    let platform = HostPlatform::new();
    let (output, view) = penumbra_hal::display::MemoryDisplay::new(320, 200);
    let display = platform.grant_display(Box::new(output));
    conformance::display(&platform, display);
    // 表示できたフレームだけが出力へ届く（大きさの合わないものは届かない）
    let frames = view.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].1, (64, 64));
    assert!(frames[0].0.iter().all(|&b| b == 0x80));
}

#[test]
fn conforms_to_the_input_contract() {
    use penumbra_sys_abi::{InputEvent, KeyCode, PointerButton};
    let platform = HostPlatform::new();
    let (source, feed) = penumbra_hal::input::ScriptedInput::new();
    let device = platform.grant_input(Box::new(source));
    let expected = vec![
        InputEvent::PointerMotion { dx: 3.0, dy: -1.0 },
        InputEvent::PointerButton {
            button: PointerButton::Left,
            pressed: true,
        },
        InputEvent::Key {
            key: KeyCode::Q,
            pressed: true,
        },
    ];
    let injected = expected.clone();
    conformance::input(&platform, device, move || feed.push(injected), &expected);
}

#[test]
fn granted_devices_have_the_expected_rights_and_kinds() {
    use penumbra_sys_abi::{CapRights, DeviceHal};
    let platform = HostPlatform::new();
    let (output, _view) = penumbra_hal::display::MemoryDisplay::new(8, 8);
    let display = platform.grant_display(Box::new(output));
    let (source, _feed) = penumbra_hal::input::ScriptedInput::new();
    let input = platform.grant_input(Box::new(source));

    // 種類の違うハンドルでは取得できない
    assert_eq!(
        platform.acquire_input_device(display).err(),
        Some(AbiError::InvalidHandle)
    );
    assert_eq!(
        platform.acquire_display_surface(input).err(),
        Some(AbiError::InvalidHandle)
    );
    let (a, _b) = platform.create_channel().expect("channel");
    assert_eq!(
        platform.acquire_display_surface(a).err(),
        Some(AbiError::InvalidHandle)
    );
    // 入力デバイスには書き込みの権限がない（作った時点で読み取りと委譲だけ）
    assert_eq!(
        platform
            .attenuate_handle(
                input,
                CapRights {
                    write: true,
                    ..CapRights::NONE
                }
            )
            .err(),
        Some(AbiError::PermissionDenied)
    );
    // デバイスの Capability はチャネルで渡せ、受け手が取得できる
    let (tx, rx) = platform.create_channel().expect("channel");
    platform.send_msg(tx, b"display", &[display]).expect("send");
    let mut bytes = [0u8; 16];
    let mut handles = [CapHandle(0); 1];
    platform
        .recv_msg(rx, &mut bytes, &mut handles)
        .expect("recv");
    let surface = platform
        .acquire_display_surface(handles[0])
        .expect("the receiver acquires the delegated display");
    assert_eq!(
        platform.acquire_display_surface(display).err(),
        Some(AbiError::WouldBlock),
        "the display is held through the delegated capability"
    );
    platform.close_handle(surface).expect("close");
}
