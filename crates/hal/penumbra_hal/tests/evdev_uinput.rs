//! evdev バックエンドが物理デバイスのイベントを `InputEvent` に変換すること（ADR-0042 / ADR-0056）。
//!
//! uinput で仮想のマウス兼キーボードを作り、そのデバイスノードを evdev で読む。
//! `/dev/uinput` に書き込めない環境（権限なし・非 Linux）では何もせずに成功する。
//! CI は `/dev/uinput` と `/dev/input/event*` を読み書きできるよう設定してから実行する。

#![cfg(all(target_os = "linux", feature = "kms"))]

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, KeyCode as EvKey, RelativeAxisCode};
use penumbra_hal::input::{EvdevSource, InputEvent, InputSource, KeyCode, PointerButton};
use penumbra_hal::sys_abi::HostPlatform;
use penumbra_sys_abi::conformance;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn uinput_writable() -> bool {
    let writable = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok();
    if !writable {
        eprintln!("skipping: /dev/uinput is not writable");
    }
    writable
}

fn virtual_device(name: &str) -> (VirtualDevice, PathBuf) {
    let mut keys = AttributeSet::<EvKey>::new();
    for key in [
        EvKey::BTN_LEFT,
        EvKey::BTN_RIGHT,
        EvKey::KEY_A,
        EvKey::KEY_Q,
    ] {
        keys.insert(key);
    }
    let mut axes = AttributeSet::<RelativeAxisCode>::new();
    axes.insert(RelativeAxisCode::REL_X);
    axes.insert(RelativeAxisCode::REL_Y);
    let mut device = VirtualDevice::builder()
        .expect("uinput builder")
        .name(name)
        .with_keys(&keys)
        .expect("keys")
        .with_relative_axes(&axes)
        .expect("axes")
        .build()
        .expect("create uinput device");
    let node = device
        .enumerate_dev_nodes_blocking()
        .expect("dev nodes")
        .filter_map(Result::ok)
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .expect("event node for the virtual device");
    (device, node)
}

/// udev がデバイスノードの権限を設定し終えるまで待ってから開く。
fn open_node(node: &PathBuf) -> EvdevSource {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match EvdevSource::open_paths(std::slice::from_ref(node)) {
            Ok(source) => return source,
            Err(e) if Instant::now() < deadline => {
                eprintln!("retrying {}: {e}", node.display());
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("open {}: {e}", node.display()),
        }
    }
}

fn emit(device: &mut VirtualDevice, events: &[(EventType, u16, i32)]) {
    let raw: Vec<evdev::InputEvent> = events
        .iter()
        .map(|&(ty, code, value)| evdev::InputEvent::new(ty.0, code, value))
        .collect();
    device.emit(&raw).expect("emit");
}

/// マウスの移動・左クリック・A キーの押下と解放。
fn click_and_type(device: &mut VirtualDevice) {
    let syn = (EventType::SYNCHRONIZATION, 0, 0);
    emit(
        device,
        &[
            (EventType::RELATIVE, RelativeAxisCode::REL_X.0, 7),
            (EventType::RELATIVE, RelativeAxisCode::REL_Y.0, -3),
            syn,
        ],
    );
    emit(device, &[(EventType::KEY, EvKey::BTN_LEFT.0, 1), syn]);
    emit(device, &[(EventType::KEY, EvKey::BTN_LEFT.0, 0), syn]);
    emit(device, &[(EventType::KEY, EvKey::KEY_A.0, 1), syn]);
    // キーリピート（値 2）は物理的な押下ではないので出さない
    emit(device, &[(EventType::KEY, EvKey::KEY_A.0, 2), syn]);
    emit(device, &[(EventType::KEY, EvKey::KEY_A.0, 0), syn]);
}

fn expected_click_and_type() -> Vec<InputEvent> {
    vec![
        InputEvent::PointerMotion { dx: 7.0, dy: -3.0 },
        InputEvent::PointerButton {
            button: PointerButton::Left,
            pressed: true,
        },
        InputEvent::PointerButton {
            button: PointerButton::Left,
            pressed: false,
        },
        InputEvent::Key {
            key: KeyCode::A,
            pressed: true,
        },
        InputEvent::Key {
            key: KeyCode::A,
            pressed: false,
        },
    ]
}

/// `pred` を満たすまで読み続ける（最大 5 秒）。
fn collect_until(
    source: &mut EvdevSource,
    pred: impl Fn(&[InputEvent]) -> bool,
) -> Vec<InputEvent> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        seen.extend(
            source
                .poll_events(Some(Duration::from_millis(100)))
                .expect("poll"),
        );
        if pred(&seen) {
            return seen;
        }
    }
    panic!("timed out; events so far: {seen:?}");
}

#[test]
#[cfg_attr(miri, ignore = "needs uinput")]
fn physical_pointer_and_keyboard_events_are_translated_exactly() {
    if !uinput_writable() {
        return;
    }
    let (mut device, node) = virtual_device("penumbra-test-input");
    let mut source = open_node(&node);
    collect_until(&mut source, |evs| {
        evs.iter()
            .any(|e| matches!(e, InputEvent::DeviceAdded { name } if name == "penumbra-test-input"))
    });

    click_and_type(&mut device);
    let expected = expected_click_and_type();
    let events = collect_until(&mut source, |evs| evs.len() >= expected.len());
    // 加速もチャタリング除去もしないので、移動量と順序がそのまま届く
    assert_eq!(events, expected);
}

#[test]
#[cfg_attr(miri, ignore = "needs uinput")]
fn input_is_read_through_a_device_capability() {
    if !uinput_writable() {
        return;
    }
    let (device, node) = virtual_device("penumbra-capability-input");
    let platform = HostPlatform::new();
    let input = platform.grant_input(Box::new(open_node(&node)));
    // 仮想デバイスは読み終えるまで残す（消えたデバイスの未読のイベントは読めない）
    let device = std::cell::RefCell::new(device);
    conformance::input(
        &platform,
        input,
        || click_and_type(&mut device.borrow_mut()),
        &expected_click_and_type(),
    );
    drop(device);
}

#[test]
#[cfg_attr(miri, ignore = "needs uinput")]
fn devices_plugged_in_later_are_picked_up_and_removals_reported() {
    if !uinput_writable() {
        return;
    }
    let mut source = EvdevSource::open_all().expect("scan /dev/input");
    let (device, node) = virtual_device("penumbra-hotplug");
    if std::fs::File::open(&node).is_err() {
        // udev が読み取り権限を付けない環境（開発機など）では確かめられない
        eprintln!("skipping: {} is not readable", node.display());
        return;
    }
    collect_until(&mut source, |evs| {
        evs.iter()
            .any(|e| matches!(e, InputEvent::DeviceAdded { name } if name == "penumbra-hotplug"))
    });
    drop(device);
    collect_until(&mut source, |evs| {
        evs.iter()
            .any(|e| matches!(e, InputEvent::DeviceRemoved { name } if name == "penumbra-hotplug"))
    });
}

#[test]
#[cfg_attr(miri, ignore = "opens device nodes")]
fn paths_outside_dev_input_are_refused() {
    let err = EvdevSource::open_paths(&[PathBuf::from("/dev/null")]).expect_err("refused");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(err.to_string().contains("/dev/null"), "{err}");
}
