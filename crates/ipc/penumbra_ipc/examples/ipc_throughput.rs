//! IPC の計測（ADR-0054）: 同じ要求メッセージを 2 つのスレッド間で受け渡す。
//!
//! - `capnp-ring`: このクレートのリング。送り手は作業領域で組み立ててスロットへ 1 回コピーし、
//!   受け手はスロットのままフィールドを読む。
//! - `json-mpsc`: これまでの方式の代表。`serde_json` で `Vec<u8>` に直列化し、
//!   `std::sync::mpsc::sync_channel` で渡して、受け手が構造体へデシリアライズする。
//!
//! どちらも受け手はメソッド名の長さとペイロードの全バイトを足し合わせる（読んだことを確かめる）。
//!
//! ```text
//! cargo run --release -p penumbra_ipc --example ipc_throughput [messages] [payload_bytes]
//! ```

use capnp::message::{Builder, ReaderOptions, ScratchSpaceHeapAllocator};
use penumbra_ipc::ipc_capnp::message;
use penumbra_ipc::{HeapRegion, RecvError, SendError, channel};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SLOTS: usize = 64;
const METHOD: &str = "vfs.write_file";

#[derive(Serialize, Deserialize)]
struct JsonHlc {
    wall_ms: u64,
    counter: u32,
    node_id: u32,
}

#[derive(Serialize, Deserialize)]
struct JsonRequest {
    request_id: u64,
    endpoint: u32,
    hlc: JsonHlc,
    method: String,
    payload: Vec<u8>,
}

fn build(builder: &mut Builder<ScratchSpaceHeapAllocator<'_>>, id: u64, payload: &[u8]) {
    let mut msg = builder.init_root::<message::Builder<'_>>();
    msg.set_request_id(id);
    msg.set_endpoint(7);
    let mut hlc = msg.reborrow().init_hlc();
    hlc.set_wall_ms(1_700_000_000_000 + id);
    hlc.set_counter(0);
    hlc.set_node_id(1);
    let mut request = msg.init_body().init_request();
    request.set_method(METHOD);
    request.set_payload(payload);
}

fn checksum(method_len: usize, payload: &[u8]) -> u64 {
    method_len as u64 + payload.iter().map(|&b| u64::from(b)).sum::<u64>()
}

fn capnp_ring(messages: u64, payload: &[u8]) -> (Duration, u64) {
    let slot_bytes = (payload.len() + 256).next_multiple_of(8);
    let region = Arc::new(HeapRegion::new(SLOTS, slot_bytes).expect("layout"));
    let (mut tx, mut rx) = channel(region).expect("channel");
    let payload_for_tx = payload.to_vec();
    let start = Instant::now();
    let producer = std::thread::spawn(move || {
        let mut id = 0;
        while id < messages {
            match tx.try_send_with(|b| {
                build(b, id, &payload_for_tx);
                Ok(())
            }) {
                Ok(_) => id += 1,
                Err(SendError::Full) => std::hint::spin_loop(),
                Err(e) => panic!("send: {e}"),
            }
        }
    });
    let mut sum = 0;
    loop {
        match rx.try_recv() {
            Ok(received) => {
                let reader = received.message(ReaderOptions::new()).expect("read");
                let msg = reader.get_root::<message::Reader<'_>>().expect("root");
                let message::body::Request(request) = msg.get_body().which().expect("body") else {
                    panic!("expected a request");
                };
                let request = request.expect("request");
                let method = request.get_method().expect("method");
                sum += checksum(method.len(), request.get_payload().expect("payload"));
            }
            Err(RecvError::Empty) => std::hint::spin_loop(),
            Err(RecvError::Disconnected) => break,
        }
    }
    producer.join().expect("producer");
    (start.elapsed(), sum)
}

fn json_mpsc(messages: u64, payload: &[u8]) -> (Duration, u64) {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(SLOTS);
    let payload_for_tx = payload.to_vec();
    let start = Instant::now();
    let producer = std::thread::spawn(move || {
        for id in 0..messages {
            let request = JsonRequest {
                request_id: id,
                endpoint: 7,
                hlc: JsonHlc {
                    wall_ms: 1_700_000_000_000 + id,
                    counter: 0,
                    node_id: 1,
                },
                method: METHOD.to_string(),
                payload: payload_for_tx.clone(),
            };
            tx.send(serde_json::to_vec(&request).expect("encode"))
                .expect("send");
        }
    });
    let mut sum = 0;
    for bytes in rx {
        let request: JsonRequest = serde_json::from_slice(&bytes).expect("decode");
        sum += checksum(request.method.len(), &request.payload);
    }
    producer.join().expect("producer");
    (start.elapsed(), sum)
}

fn report(name: &str, messages: u64, (elapsed, _): (Duration, u64)) {
    // 計測値は精度の要らない表示用（f64 で十分）
    let ns = elapsed.as_secs_f64() * 1e9 / f64::from(u32::try_from(messages).unwrap_or(u32::MAX));
    println!(
        "{name:>10}: {:>8.1} ns/msg  {:>10.0} msg/s  ({:.2?} total)",
        ns,
        1e9 / ns,
        elapsed
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let messages: u64 = args
        .next()
        .map_or(200_000, |a| a.parse().expect("messages"));
    let payload_bytes: usize = args.next().map_or(256, |a| a.parse().expect("payload"));
    let payload: Vec<u8> = (0..payload_bytes).map(|i| (i % 251) as u8).collect();
    println!("{messages} messages, {payload_bytes}-byte payload, {SLOTS} slots");

    let ring = capnp_ring(messages, &payload);
    let json = json_mpsc(messages, &payload);
    assert_eq!(ring.1, json.1, "both transports must read the same data");
    report("capnp-ring", messages, ring);
    report("json-mpsc", messages, json);
}
