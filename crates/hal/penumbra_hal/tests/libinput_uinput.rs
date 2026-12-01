//! libinput バックエンドが物理デバイスのイベントを `InputEvent` に変換すること（ADR-0042）。
//!
//! uinput で仮想のマウス兼キーボードを作り、そのデバイスノードを libinput で読む。
//! `/dev/uinput` に書き込めない環境（権限なし・非 Linux）では何もせずに成功する。
//! CI は `/dev/uinput` と `/dev/input/event*` を読み書きできるよう設定してから実行する。

#![cfg(all(target_os = "linux", feature = "kms"))]

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, KeyCode as EvKey, RelativeAxisCode};
use penumbra_hal::input::{InputEvent, InputSource, KeyCode, LibinputSource, PointerButton};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn virtual_device() -> Option<(VirtualDevice, PathBuf)> {
    let writable = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok();
    if !writable {
        eprintln!("skipping: /dev/uinput is not writable");
        return None;
    }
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
        .name("penumbra-test-input")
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
    Some((device, node))
}

fn emit(device: &mut VirtualDevice, events: &[(EventType, u16, i32)]) {
    let raw: Vec<evdev::InputEvent> = events
        .iter()
        .map(|&(ty, code, value)| evdev::InputEvent::new(ty.0, code, value))
        .collect();
    device.emit(&raw).expect("emit");
}

/// `pred` を満たすイベントが揃うまで読み続ける（最大 5 秒）。
fn collect_until(
    source: &mut LibinputSource,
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
#[cfg_attr(miri, ignore = "needs uinput and libinput")]
fn physical_pointer_and_keyboard_events_are_translated() {
    let Some((mut device, node)) = virtual_device() else {
        return;
    };
    // udev がデバイスノードの権限を設定し終えるまで少し待つことがある
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut source = loop {
        match LibinputSource::open_paths(std::slice::from_ref(&node)) {
            Ok(source) => break source,
            Err(e) if Instant::now() < deadline => {
                eprintln!("retrying {}: {e}", node.display());
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("open {} with libinput: {e}", node.display()),
        }
    };
    collect_until(&mut source, |evs| {
        evs.iter()
            .any(|e| matches!(e, InputEvent::DeviceAdded { name } if name == "penumbra-test-input"))
    });

    let syn = (EventType::SYNCHRONIZATION, 0, 0);
    emit(
        &mut device,
        &[
            (EventType::RELATIVE, RelativeAxisCode::REL_X.0, 7),
            (EventType::RELATIVE, RelativeAxisCode::REL_Y.0, -3),
            syn,
        ],
    );
    emit(&mut device, &[(EventType::KEY, EvKey::BTN_LEFT.0, 1), syn]);
    emit(&mut device, &[(EventType::KEY, EvKey::BTN_LEFT.0, 0), syn]);
    emit(&mut device, &[(EventType::KEY, EvKey::KEY_A.0, 1), syn]);
    emit(&mut device, &[(EventType::KEY, EvKey::KEY_A.0, 0), syn]);

    // libinput はボタンのチャタリング除去でボタンイベントを遅らせるので、両方の解放を待つ
    let events = collect_until(&mut source, |evs| {
        let key_released = evs.iter().any(|e| {
            matches!(
                e,
                InputEvent::Key {
                    key: KeyCode::A,
                    pressed: false
                }
            )
        });
        let button_released = evs.iter().any(|e| {
            matches!(
                e,
                InputEvent::PointerButton {
                    button: PointerButton::Left,
                    pressed: false
                }
            )
        });
        key_released && button_released
    });

    let motion = events
        .iter()
        .find_map(|e| match e {
            InputEvent::PointerMotion { dx, dy } => Some((*dx, *dy)),
            _ => None,
        })
        .expect("pointer motion");
    // libinput は加速を適用するので、向きだけを確かめる
    assert!(motion.0 > 0.0 && motion.1 < 0.0, "{motion:?}");

    let buttons: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            InputEvent::PointerButton { button, pressed } => Some((*button, *pressed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        buttons,
        vec![(PointerButton::Left, true), (PointerButton::Left, false)]
    );

    let keys: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            InputEvent::Key { key, pressed } => Some((*key, *pressed)),
            _ => None,
        })
        .collect();
    assert_eq!(keys, vec![(KeyCode::A, true), (KeyCode::A, false)]);
}

#[test]
#[cfg_attr(miri, ignore = "needs libinput")]
fn non_input_device_paths_are_refused() {
    // DeviceOpener は /dev/input/ 配下以外を開かない
    let err = LibinputSource::open_paths(&[PathBuf::from("/dev/null")]).expect_err("refused");
    assert!(err.to_string().contains("/dev/null"), "{err}");
}
