//! 共有メモリのリング上のゼロコピー IPC（ADR-0054）のテスト。OS を使わないので Miri でも実行する
//! （capnp 内部の `unsafe` とこのクレートの並行処理を、こちらの使い方で検査する）。

use capnp::message::{Builder, ReaderOptions, ScratchSpaceHeapAllocator};
use penumbra_ipc::ipc_capnp::{message, response};
use penumbra_ipc::{HeapRegion, RecvError, RingError, SendError, channel};
use std::sync::Arc;

/// テストで使う要求メッセージを組み立てる。
fn build_request(
    builder: &mut Builder<ScratchSpaceHeapAllocator<'_>>,
    id: u64,
    method: &str,
    payload: &[u8],
) {
    let mut msg = builder.init_root::<message::Builder<'_>>();
    msg.set_request_id(id);
    msg.set_endpoint(7);
    let mut hlc = msg.reborrow().init_hlc();
    hlc.set_wall_ms(1_700_000_000_000);
    hlc.set_counter(3);
    hlc.set_node_id(1);
    let mut request = msg.init_body().init_request();
    request.set_method(method);
    request.set_payload(payload);
}

fn region(slots: usize, slot_bytes: usize) -> Arc<HeapRegion> {
    Arc::new(HeapRegion::new(slots, slot_bytes).expect("layout"))
}

#[test]
fn a_request_is_built_in_the_slot_and_read_in_place() {
    let (mut tx, mut rx) = channel(region(4, 1024)).expect("channel");
    let bytes = tx
        .try_send_with(|b| {
            build_request(b, 42, "vfs.write_file", b"hello");
            Ok(())
        })
        .expect("send");

    let received = rx.try_recv().expect("recv");
    let reader = received.message(ReaderOptions::new()).expect("read");
    let msg = reader.get_root::<message::Reader<'_>>().expect("root");
    assert_eq!(msg.get_request_id(), 42);
    assert_eq!(msg.get_endpoint(), 7);
    let hlc = msg.get_hlc().expect("hlc");
    assert_eq!(
        (hlc.get_wall_ms(), hlc.get_counter(), hlc.get_node_id()),
        (1_700_000_000_000, 3, 1)
    );
    let message::body::Request(request) = msg.get_body().which().expect("body") else {
        panic!("expected a request");
    };
    let request = request.expect("request");
    assert_eq!(
        request.get_method().expect("method").to_str(),
        Ok("vfs.write_file")
    );
    // ペイロードはスロットのバイト列そのものを指す（コピーしていない）
    let payload = request.get_payload().expect("payload");
    assert_eq!(payload, b"hello");
    let slot = received.bytes().as_ptr_range();
    assert!(slot.contains(&payload.as_ptr()));

    // スロットに書いたバイト列は、ヒープで組み立てた同じメッセージの標準の直列化と同じ
    let mut heap = Builder::new_default();
    {
        let mut msg = heap.init_root::<message::Builder<'_>>();
        msg.set_request_id(42);
        msg.set_endpoint(7);
        let mut hlc = msg.reborrow().init_hlc();
        hlc.set_wall_ms(1_700_000_000_000);
        hlc.set_counter(3);
        hlc.set_node_id(1);
        let mut request = msg.init_body().init_request();
        request.set_method("vfs.write_file");
        request.set_payload(b"hello");
    }
    let expected = capnp::serialize::write_message_to_words(&heap);
    assert_eq!(bytes, expected.len());
    assert_eq!(&received.bytes()[..bytes], expected.as_slice());
}

#[test]
fn messages_arrive_in_order_across_wrap_around_and_the_ring_fills_up() {
    let (mut tx, mut rx) = channel(region(3, 512)).expect("channel");
    let send = |tx: &mut penumbra_ipc::Producer<HeapRegion>, id| {
        tx.try_send_with(|b| {
            build_request(b, id, "m", &[]);
            Ok(())
        })
    };
    let mut next_expected = 0;
    let mut next_id = 0;
    for _ in 0..5 {
        // 3 スロットを埋めると満杯になる
        for _ in 0..3 {
            send(&mut tx, next_id).expect("room");
            next_id += 1;
        }
        assert!(matches!(send(&mut tx, 99), Err(SendError::Full)));
        assert_eq!(tx.pending(), 3);
        for _ in 0..3 {
            let received = rx.try_recv().expect("message");
            let reader = received.message(ReaderOptions::new()).expect("read");
            let id = reader
                .get_root::<message::Reader<'_>>()
                .expect("root")
                .get_request_id();
            assert_eq!(id, next_expected);
            next_expected += 1;
        }
        assert_eq!(rx.try_recv().err(), Some(RecvError::Empty));
    }
}

#[test]
fn a_held_message_keeps_its_slot_until_it_is_released() {
    let (mut tx, mut rx) = channel(region(1, 256)).expect("channel");
    tx.try_send_with(|b| {
        build_request(b, 1, "m", &[]);
        Ok(())
    })
    .expect("send");
    let held = rx.try_recv().expect("recv");
    // 読んでいる間はスロットが返らない
    assert!(matches!(
        tx.try_send_with(|b| {
            build_request(b, 2, "m", &[]);
            Ok(())
        }),
        Err(SendError::Full)
    ));
    drop(held);
    tx.try_send_with(|b| {
        build_request(b, 2, "m", &[]);
        Ok(())
    })
    .expect("slot released");
}

#[test]
fn a_message_larger_than_the_slot_is_rejected_and_not_published() {
    let (mut tx, mut rx) = channel(region(2, 256)).expect("channel");
    let err = tx
        .try_send_with(|b| {
            build_request(b, 1, "big", &[0xab; 1024]);
            Ok(())
        })
        .expect_err("too large");
    let SendError::TooLarge { bytes, slot_bytes } = err else {
        panic!("expected TooLarge, got {err}");
    };
    assert_eq!(slot_bytes, 256);
    assert!(bytes > 1024, "{bytes}");
    assert_eq!(rx.try_recv().err(), Some(RecvError::Empty));

    // 失敗した組み立ては公開されず、同じスロットで次のメッセージを送れる
    tx.try_send_with(|b| {
        build_request(b, 2, "small", b"ok");
        Ok(())
    })
    .expect("small message");
    let received = rx.try_recv().expect("recv");
    let msg = received.message(ReaderOptions::new()).expect("read");
    assert_eq!(
        msg.get_root::<message::Reader<'_>>()
            .expect("root")
            .get_request_id(),
        2
    );
}

#[test]
fn a_failed_build_publishes_nothing() {
    let (mut tx, mut rx) = channel(region(2, 256)).expect("channel");
    let err = tx
        .try_send_with(|b| {
            build_request(b, 1, "m", &[]);
            Err(capnp::Error::failed("caller gave up".to_string()))
        })
        .expect_err("build error");
    assert!(matches!(err, SendError::Build(_)), "{err}");
    assert_eq!(rx.try_recv().err(), Some(RecvError::Empty));
    assert_eq!(tx.pending(), 0);
}

#[test]
fn responses_and_events_round_trip() {
    let (mut tx, mut rx) = channel(region(2, 512)).expect("channel");
    tx.try_send_with(|b| {
        let mut msg = b.init_root::<message::Builder<'_>>();
        msg.set_request_id(9);
        let mut error = msg.init_body().init_response().init_error();
        error.set_code(403);
        error.set_message("capability denied");
        Ok(())
    })
    .expect("response");
    tx.try_send_with(|b| {
        let mut event = b
            .init_root::<message::Builder<'_>>()
            .init_body()
            .init_event();
        event.set_topic("store.branch_approved");
        event.set_payload(&[1, 2, 3]);
        Ok(())
    })
    .expect("event");

    {
        let received = rx.try_recv().expect("response");
        let reader = received.message(ReaderOptions::new()).expect("read");
        let msg = reader.get_root::<message::Reader<'_>>().expect("root");
        let message::body::Response(response) = msg.get_body().which().expect("body") else {
            panic!("expected a response");
        };
        let response::Error(error) = response.expect("response").which().expect("which") else {
            panic!("expected an error");
        };
        let error = error.expect("error");
        assert_eq!(error.get_code(), 403);
        assert_eq!(
            error.get_message().expect("text").to_str(),
            Ok("capability denied")
        );
    }
    let received = rx.try_recv().expect("event");
    let reader = received.message(ReaderOptions::new()).expect("read");
    let msg = reader.get_root::<message::Reader<'_>>().expect("root");
    let message::body::Event(event) = msg.get_body().which().expect("body") else {
        panic!("expected an event");
    };
    let event = event.expect("event");
    assert_eq!(
        event.get_topic().expect("topic").to_str(),
        Ok("store.branch_approved")
    );
    assert_eq!(event.get_payload().expect("payload"), &[1, 2, 3]);
}

#[test]
fn reading_is_bounded_by_the_reader_options() {
    let (mut tx, mut rx) = channel(region(1, 4096)).expect("channel");
    tx.try_send_with(|b| {
        build_request(b, 1, "m", &[0; 2048]);
        Ok(())
    })
    .expect("send");
    let received = rx.try_recv().expect("recv");
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(Some(16));
    // 受け手は送り手を信頼しない：上限を超えるメッセージは、読み始めるか辿る途中で拒否される
    let read = (|| -> capnp::Result<usize> {
        let reader = received.message(options)?;
        let msg = reader.get_root::<message::Reader<'_>>()?;
        let message::body::Request(request) = msg.get_body().which()? else {
            return Ok(0);
        };
        Ok(request?.get_payload()?.len())
    })();
    assert!(
        read.is_err(),
        "a 2 KiB payload exceeds a 16-word traversal limit"
    );
}

#[test]
fn closing_either_end_is_observed() {
    let (mut tx, mut rx) = channel(region(2, 256)).expect("channel");
    tx.try_send_with(|b| {
        build_request(b, 1, "last", &[]);
        Ok(())
    })
    .expect("send");
    drop(tx);
    // 閉じる前に送ったメッセージは読め、そのあと切断が見える
    drop(rx.try_recv().expect("the last message"));
    assert_eq!(rx.try_recv().err(), Some(RecvError::Disconnected));

    let (mut tx, rx) = channel(region(2, 256)).expect("channel");
    drop(rx);
    assert!(matches!(
        tx.try_send_with(|b| {
            build_request(b, 1, "m", &[]);
            Ok(())
        }),
        Err(SendError::Disconnected)
    ));
}

#[test]
fn a_region_has_one_channel_and_a_valid_layout() {
    let shared = region(2, 256);
    let _pair = channel(shared.clone()).expect("first");
    assert_eq!(channel(shared).err(), Some(RingError::AlreadyAttached));

    assert!(matches!(
        HeapRegion::new(0, 256),
        Err(RingError::InvalidLayout(_))
    ));
    assert!(matches!(
        HeapRegion::new(1, 100),
        Err(RingError::InvalidLayout(_))
    ));
    assert!(matches!(
        HeapRegion::new(1, 8),
        Err(RingError::InvalidLayout(_))
    ));
}

#[test]
fn a_producer_and_a_consumer_on_two_threads_exchange_every_message_in_order() {
    let total: u64 = if cfg!(miri) { 40 } else { 20_000 };
    let (mut tx, mut rx) = channel(region(8, 512)).expect("channel");
    // 相手が進まないまま待ち続けたら失敗にする（スロットが返らない不具合でテストが止まらないように）
    let max_spins: u32 = if cfg!(miri) { 100_000 } else { 50_000_000 };
    let producer = std::thread::spawn(move || {
        let mut id = 0;
        let mut spins = 0;
        while id < total {
            match tx.try_send_with(|b| {
                build_request(b, id, "spsc", &id.to_le_bytes());
                Ok(())
            }) {
                Ok(_) => {
                    id += 1;
                    spins = 0;
                }
                Err(SendError::Full) => {
                    spins += 1;
                    assert!(spins < max_spins, "the consumer never released a slot");
                    std::thread::yield_now();
                }
                Err(e) => panic!("send failed: {e}"),
            }
        }
    });

    let mut expected = 0;
    let mut spins = 0;
    loop {
        match rx.try_recv() {
            Ok(received) => {
                spins = 0;
                let reader = received.message(ReaderOptions::new()).expect("read");
                let msg = reader.get_root::<message::Reader<'_>>().expect("root");
                assert_eq!(msg.get_request_id(), expected);
                let message::body::Request(request) = msg.get_body().which().expect("body") else {
                    panic!("expected a request");
                };
                let payload = request.expect("request").get_payload().expect("payload");
                assert_eq!(payload, expected.to_le_bytes());
                expected += 1;
            }
            Err(RecvError::Empty) => {
                spins += 1;
                assert!(spins < max_spins, "the producer stopped sending");
                std::thread::yield_now();
            }
            Err(RecvError::Disconnected) => break,
        }
    }
    producer.join().expect("producer");
    assert_eq!(expected, total);
}
