//! バックエンドが ABI の約束を守るかを確かめる共通テスト（`conformance` 機能、ADR-0055）。
//!
//! ホストの実装（`penumbra_hal`）も、将来のマイクロカーネルの実装も、同じ関数で検査する。
//! 約束に反すると panic する（テストから呼ぶ）。

use crate::{
    AbiError, CapHandle, CapRights, DeviceHal, InputEvent, IpcHal, MemoryFlags, MemoryHal,
    Received, TaskHal, WaitOutcome,
};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

/// 匿名メモリ・保護属性・共有メモリと、その権限。
///
/// # Panics
/// 約束に反した場合。
pub fn memory<P: MemoryHal + IpcHal>(platform: &P) {
    assert_eq!(
        platform.map_anonymous(0, MemoryFlags::ReadWrite).err(),
        Some(AbiError::InvalidArgument),
        "an empty mapping is rejected"
    );

    // 匿名メモリは 0 で埋まっていて、読み書きできる
    let mut region = platform
        .map_anonymous(4096, MemoryFlags::ReadWrite)
        .expect("anonymous memory");
    assert_eq!(region.len(), 4096);
    assert_eq!(region.flags(), MemoryFlags::ReadWrite);
    assert!(
        region.bytes().iter().all(|&b| b == 0),
        "fresh memory is zeroed"
    );
    region.bytes_mut().expect("writable")[..5].copy_from_slice(b"hello");

    // 読み取り専用にすると書けず、内容は残る。戻せばまた書ける
    platform
        .protect(&mut region, MemoryFlags::ReadOnly)
        .expect("make read-only");
    assert_eq!(region.flags(), MemoryFlags::ReadOnly);
    assert_eq!(
        region.bytes_mut().err(),
        Some(AbiError::PermissionDenied),
        "read-only memory is not writable"
    );
    assert_eq!(&region.bytes()[..5], b"hello");
    platform
        .protect(&mut region, MemoryFlags::ReadWrite)
        .expect("make writable again");
    region.bytes_mut().expect("writable")[0] = b'j';
    assert_eq!(&region.bytes()[..5], b"jello");

    let zeroed = platform
        .map_anonymous(64, MemoryFlags::ReadOnly)
        .expect("read-only anonymous memory");
    assert!(zeroed.bytes().iter().all(|&b| b == 0));

    // 共有メモリ：同じオブジェクトの 2 つの対応付けは同じ内容を見る
    assert_eq!(
        platform.create_shared_object(0).err(),
        Some(AbiError::InvalidArgument)
    );
    let object = platform.create_shared_object(64).expect("shared object");
    let writer = platform
        .map_shared_object(object, 0, 64, MemoryFlags::ReadWrite)
        .expect("map read-write");
    let reader = platform
        .map_shared_object(object, 16, 16, MemoryFlags::ReadOnly)
        .expect("map a read-only window");
    assert_eq!((writer.len(), reader.len()), (64, 16));
    writer.write_at(16, b"shared").expect("write");
    let mut seen = [0u8; 6];
    reader.read_at(0, &mut seen).expect("read");
    assert_eq!(&seen, b"shared");
    assert_eq!(
        reader.write_at(0, b"x").err(),
        Some(AbiError::PermissionDenied),
        "a read-only mapping is not writable"
    );
    assert_eq!(
        reader.read_at(10, &mut [0u8; 8]).err(),
        Some(AbiError::InvalidArgument),
        "reads stay inside the mapping"
    );
    assert_eq!(
        platform
            .map_shared_object(object, 60, 8, MemoryFlags::ReadOnly)
            .err(),
        Some(AbiError::InvalidArgument),
        "a mapping stays inside the object"
    );
    assert_eq!(
        platform
            .map_shared_object(object, 0, 64, MemoryFlags::ReadExecute)
            .err(),
        Some(AbiError::PermissionDenied),
        "shared memory is never executable"
    );

    // 読み取りだけに縮小したハンドルでは書き込み用に対応付けられない
    let read_only = platform
        .attenuate_handle(object, CapRights::READ)
        .expect("attenuate");
    assert_eq!(
        platform
            .map_shared_object(read_only, 0, 64, MemoryFlags::ReadWrite)
            .err(),
        Some(AbiError::PermissionDenied)
    );
    platform
        .map_shared_object(read_only, 0, 64, MemoryFlags::ReadOnly)
        .expect("read-only mapping through the attenuated handle");

    // ハンドルを閉じても、既存の対応付けは使える
    platform.close_handle(object).expect("close");
    assert_eq!(
        platform
            .map_shared_object(object, 0, 64, MemoryFlags::ReadOnly)
            .err(),
        Some(AbiError::InvalidHandle)
    );
    writer
        .write_at(0, b"still")
        .expect("mapping outlives the handle");
    platform.close_handle(read_only).expect("close");
}

fn recv_vec<P: IpcHal>(platform: &P, endpoint: CapHandle) -> Result<Vec<u8>, AbiError> {
    let mut buf = vec![0u8; 256];
    let got = platform.recv_msg(endpoint, &mut buf, &mut [])?;
    buf.truncate(got.bytes);
    Ok(buf)
}

/// チャネル・ハンドルの受け渡し・権限・相手の切断・キューの上限。
///
/// # Panics
/// 約束に反した場合。
pub fn ipc<P: IpcHal + MemoryHal>(platform: &P) {
    let (a, b) = platform.create_channel().expect("channel");
    assert_ne!(a, b);

    // 双方向にメッセージが届き、順序が保たれる
    platform.send_msg(a, b"one", &[]).expect("send");
    platform.send_msg(a, b"two", &[]).expect("send");
    platform.send_msg(b, b"back", &[]).expect("send back");
    assert_eq!(recv_vec(platform, b).expect("recv"), b"one");
    assert_eq!(recv_vec(platform, b).expect("recv"), b"two");
    assert_eq!(recv_vec(platform, a).expect("recv back"), b"back");
    assert_eq!(recv_vec(platform, b).err(), Some(AbiError::WouldBlock));

    // 受け取り用の領域が小さければ、メッセージは残る
    platform.send_msg(a, b"0123456789", &[]).expect("send");
    let mut small = [0u8; 4];
    assert_eq!(
        platform.recv_msg(b, &mut small, &mut []).err(),
        Some(AbiError::BufferTooSmall {
            bytes: 10,
            handles: 0
        })
    );
    assert_eq!(recv_vec(platform, b).expect("still there"), b"0123456789");

    // ハンドルを添えて送ると、受け手には同じオブジェクトを指す新しいハンドルが届く
    let object = platform.create_shared_object(32).expect("shared object");
    platform
        .send_msg(a, b"shm", &[object])
        .expect("send a handle");
    let mut bytes = [0u8; 16];
    let mut handles = [CapHandle(0); 1];
    assert_eq!(
        platform.recv_msg(b, &mut bytes, &mut []).err(),
        Some(AbiError::BufferTooSmall {
            bytes: 3,
            handles: 1
        })
    );
    let got = platform
        .recv_msg(b, &mut bytes, &mut handles)
        .expect("recv a handle");
    assert_eq!(
        got,
        Received {
            bytes: 3,
            handles: 1
        }
    );
    let delivered = handles[0];
    assert_ne!(delivered, object);
    let sender_view = platform
        .map_shared_object(object, 0, 32, MemoryFlags::ReadWrite)
        .expect("sender maps");
    let receiver_view = platform
        .map_shared_object(delivered, 0, 32, MemoryFlags::ReadOnly)
        .expect("receiver maps");
    sender_view.write_at(0, b"via handle").expect("write");
    let mut seen = [0u8; 10];
    receiver_view.read_at(0, &mut seen).expect("read");
    assert_eq!(&seen, b"via handle");

    // 権限：送るには write、ハンドルを添えるには端と各ハンドルの grant、受けるには read
    let no_grant = platform
        .attenuate_handle(
            a,
            CapRights {
                read: true,
                write: true,
                ..CapRights::NONE
            },
        )
        .expect("attenuate");
    platform
        .send_msg(no_grant, b"plain", &[])
        .expect("plain messages need no grant");
    assert_eq!(recv_vec(platform, b).expect("plain"), b"plain");
    assert_eq!(
        platform.send_msg(no_grant, b"x", &[object]).err(),
        Some(AbiError::PermissionDenied),
        "attaching handles needs grant on the endpoint"
    );
    let unshareable = platform
        .attenuate_handle(object, CapRights::READ)
        .expect("attenuate");
    assert_eq!(
        platform.send_msg(a, b"x", &[unshareable]).err(),
        Some(AbiError::PermissionDenied),
        "a handle without grant cannot be passed on"
    );
    let read_only = platform
        .attenuate_handle(a, CapRights::READ)
        .expect("attenuate");
    assert_eq!(
        platform.send_msg(read_only, b"x", &[]).err(),
        Some(AbiError::PermissionDenied)
    );
    let write_only = platform
        .attenuate_handle(
            b,
            CapRights {
                write: true,
                ..CapRights::NONE
            },
        )
        .expect("attenuate");
    assert_eq!(
        recv_vec(platform, write_only).err(),
        Some(AbiError::PermissionDenied)
    );
    assert_eq!(
        platform.attenuate_handle(read_only, CapRights::ALL).err(),
        Some(AbiError::PermissionDenied),
        "rights never grow"
    );
    assert_eq!(
        platform.send_msg(CapHandle(u64::MAX), b"x", &[]).err(),
        Some(AbiError::InvalidHandle)
    );
    assert_eq!(
        platform
            .map_shared_object(a, 0, 1, MemoryFlags::ReadOnly)
            .err(),
        Some(AbiError::InvalidHandle),
        "a channel end is not a memory object"
    );

    // キューには上限があり、満杯なら WouldBlock。読めばまた送れる
    let mut sent = 0;
    loop {
        match platform.send_msg(a, b"fill", &[]) {
            Ok(()) => sent += 1,
            Err(AbiError::WouldBlock) => break,
            Err(e) => panic!("unexpected error while filling the queue: {e}"),
        }
        assert!(sent < 1_000_000, "the queue must be bounded");
    }
    assert!(sent > 0);
    recv_vec(platform, b).expect("drain one");
    platform
        .send_msg(a, b"fits again", &[])
        .expect("room again");
    while recv_vec(platform, b).is_ok() {}

    // 一方の端のハンドルをすべて閉じると、相手は残りを読んだあと PeerClosed になる
    platform.send_msg(a, b"last", &[]).expect("send");
    for handle in [a, no_grant, read_only] {
        platform.close_handle(handle).expect("close");
    }
    assert_eq!(recv_vec(platform, b).expect("the last message"), b"last");
    assert_eq!(recv_vec(platform, b).err(), Some(AbiError::PeerClosed));
    assert_eq!(
        platform.send_msg(b, b"x", &[]).err(),
        Some(AbiError::PeerClosed)
    );
    assert_eq!(
        platform.close_handle(a).err(),
        Some(AbiError::InvalidHandle),
        "a closed handle stays closed"
    );
    for handle in [b, write_only, object, unshareable, delivered] {
        platform.close_handle(handle).expect("close");
    }
}

/// スレッド・アドレス上の待機と起床・時刻。
///
/// # Panics
/// 約束に反した場合。
pub fn task<P: TaskHal + Send + Sync + 'static>(platform: &Arc<P>) {
    let before = platform.monotonic_now_ns();
    assert!(
        platform.monotonic_now_ns() >= before,
        "monotonic time never goes back"
    );
    // 2020-01-01 以降
    assert!(platform.realtime_now_ns() > 1_577_836_800_000_000_000);

    let word = AtomicU32::new(0);
    assert_eq!(
        platform.wait_on_address(&word, 1, Some(Duration::from_secs(5))),
        Ok(WaitOutcome::ValueChanged),
        "waiting on a stale value returns at once"
    );
    let outcome = platform
        .wait_on_address(&word, 0, Some(Duration::from_millis(20)))
        .expect("timed wait");
    assert!(
        matches!(outcome, WaitOutcome::TimedOut | WaitOutcome::Woken),
        "{outcome:?}"
    );
    platform
        .wake_address(&word, 1)
        .expect("waking nobody is fine");

    // 別のスレッドが値を変えて起こすまで待つ
    let shared = Arc::new(AtomicU32::new(0));
    let done = Arc::new(AtomicU32::new(0));
    let (task_shared, task_done, task_platform) = (shared.clone(), done.clone(), platform.clone());
    platform
        .spawn_thread(alloc::boxed::Box::new(move || {
            task_shared.store(1, Ordering::Release);
            task_platform
                .wake_address(&task_shared, u32::MAX)
                .expect("wake");
            task_done.store(1, Ordering::Release);
            task_platform.wake_address(&task_done, 1).expect("wake");
        }))
        .expect("spawn");
    for (word, what) in [
        (&shared, "the value change"),
        (&done, "the thread to finish"),
    ] {
        let mut attempts = 0;
        while word.load(Ordering::Acquire) == 0 {
            attempts += 1;
            assert!(attempts < 1000, "timed out waiting for {what}");
            platform
                .wait_on_address(word, 0, Some(Duration::from_millis(50)))
                .expect("wait");
        }
    }
}

/// 乱数とデバイスの取得。
///
/// # Panics
/// 約束に反した場合。
pub fn device<P: DeviceHal>(platform: &P) {
    let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
    platform.fill_random(&mut a).expect("random");
    platform.fill_random(&mut b).expect("random");
    assert_ne!(a, b, "two draws differ");
    assert!(a.iter().any(|&x| x != 0));

    // 不正なハンドルでデバイスは取れない（未対応のバックエンドは NotSupported）
    let bogus = CapHandle(u64::MAX);
    for result in [
        platform.acquire_nic_dma_ring(bogus),
        platform.acquire_display_surface(bogus),
        platform.acquire_input_device(bogus),
    ] {
        assert!(
            matches!(
                result,
                Err(AbiError::InvalidHandle | AbiError::NotSupported)
            ),
            "{result:?}"
        );
    }
    let mut signature = [0u8; 128];
    assert!(matches!(
        platform.sign_hardware_attestation(bogus, &[0; 32], &mut signature),
        Err(AbiError::InvalidHandle | AbiError::NotSupported)
    ));
    assert!(matches!(
        platform.display_info(bogus),
        Err(AbiError::InvalidHandle | AbiError::NotSupported)
    ));
    assert!(matches!(
        platform.present(bogus, &[0; 4], 1, 1),
        Err(AbiError::InvalidHandle | AbiError::NotSupported)
    ));
    assert!(matches!(
        platform.poll_input(bogus, Some(Duration::ZERO)),
        Err(AbiError::InvalidHandle | AbiError::NotSupported)
    ));
}

/// 表示デバイスの Capability `display`（すべての権限）の取得・独占・権限・表示。
/// 呼び出し側が渡すデバイスは 1x1 以上で、使用中でないこと。
///
/// # Panics
/// 約束に反した場合。
pub fn display<P: DeviceHal + IpcHal>(platform: &P, display: CapHandle) {
    // 取得には write が要る
    let read_only = platform
        .attenuate_handle(display, CapRights::READ)
        .expect("attenuate");
    assert_eq!(
        platform.acquire_display_surface(read_only).err(),
        Some(AbiError::PermissionDenied)
    );

    let surface = platform
        .acquire_display_surface(display)
        .expect("acquire the surface");
    let info = platform.display_info(surface).expect("info");
    assert!(info.width > 0 && info.height > 0, "{info:?}");
    assert_ne!(info.name, "");

    // 独占：取得中はもう一度取得できない
    assert_eq!(
        platform.acquire_display_surface(display).err(),
        Some(AbiError::WouldBlock)
    );

    // 大きさの合ったフレームは表示でき、合わないものは拒否される
    let (w, h) = (info.width.min(64), info.height.min(64));
    let frame = vec![0x80u8; (w * h * 4) as usize];
    platform.present(surface, &frame, w, h).expect("present");
    assert_eq!(
        platform
            .present(surface, &frame[..frame.len() - 1], w, h)
            .err(),
        Some(AbiError::InvalidArgument)
    );

    // 読み取りだけに縮小した表示面では、情報は読めるが表示できない
    let view_only = platform
        .attenuate_handle(surface, CapRights::READ)
        .expect("attenuate the surface");
    assert_eq!(platform.display_info(view_only).expect("info"), info);
    assert_eq!(
        platform.present(view_only, &frame, w, h).err(),
        Some(AbiError::PermissionDenied)
    );
    // 表示面は入力の読み取り口ではない
    assert_eq!(
        platform.poll_input(surface, Some(Duration::ZERO)).err(),
        Some(AbiError::InvalidHandle)
    );

    // 表示面のハンドルをすべて閉じると、再び取得できる
    platform.close_handle(surface).expect("close");
    assert_eq!(
        platform.acquire_display_surface(display).err(),
        Some(AbiError::WouldBlock),
        "the attenuated surface handle still holds the display"
    );
    platform.close_handle(view_only).expect("close");
    let again = platform
        .acquire_display_surface(display)
        .expect("acquire again after release");
    platform.close_handle(again).expect("close");
    platform.close_handle(read_only).expect("close");
}

/// 入力デバイスの Capability `device`（すべての権限）の取得・独占・権限・読み取り。
/// `inject` はデバイスに `expected` のイベントを起こす（物理操作の代わり）。
///
/// # Panics
/// 約束に反した場合。
pub fn input<P: DeviceHal + IpcHal>(
    platform: &P,
    device: CapHandle,
    inject: impl FnOnce(),
    expected: &[InputEvent],
) {
    let no_read = platform
        .attenuate_handle(
            device,
            CapRights {
                grant: true,
                ..CapRights::NONE
            },
        )
        .expect("attenuate");
    assert_eq!(
        platform.acquire_input_device(no_read).err(),
        Some(AbiError::PermissionDenied),
        "reading input needs read"
    );

    let reader = platform
        .acquire_input_device(device)
        .expect("acquire the input device");
    assert_eq!(
        platform.acquire_input_device(device).err(),
        Some(AbiError::WouldBlock),
        "input is read by one holder at a time"
    );
    assert_eq!(
        platform.display_info(reader).err(),
        Some(AbiError::InvalidHandle),
        "an input reader is not a display surface"
    );

    inject();
    let mut seen = Vec::new();
    for _ in 0..200 {
        seen.extend(
            platform
                .poll_input(reader, Some(Duration::from_millis(25)))
                .expect("poll")
                .into_iter()
                .filter(|e| {
                    !matches!(
                        e,
                        InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
                    )
                }),
        );
        if seen.len() >= expected.len() {
            break;
        }
    }
    assert_eq!(seen, expected, "input arrives in order and unchanged");

    let blind = platform
        .attenuate_handle(
            reader,
            CapRights {
                grant: true,
                ..CapRights::NONE
            },
        )
        .expect("attenuate the reader");
    assert_eq!(
        platform.poll_input(blind, Some(Duration::ZERO)).err(),
        Some(AbiError::PermissionDenied)
    );

    for handle in [reader, blind] {
        platform.close_handle(handle).expect("close");
    }
    let again = platform
        .acquire_input_device(device)
        .expect("acquire again after release");
    platform.close_handle(again).expect("close");
    platform.close_handle(no_read).expect("close");
}

/// すべての領域。
///
/// # Panics
/// 約束に反した場合。
pub fn all<P: MemoryHal + IpcHal + TaskHal + DeviceHal + Send + Sync + 'static>(platform: &Arc<P>) {
    memory(platform.as_ref());
    ipc(platform.as_ref());
    task(platform);
    device(platform.as_ref());
}
