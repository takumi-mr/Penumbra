//! フレームと Protobuf メッセージ（ADR-0045）。ネットワーク不要の純粋テスト（Miri 対象）。

use penumbra_sync::framing::{self, FrameError, HEADER_LEN};
use penumbra_sync::proto::{
    AgentFrame, AgentRequest, BulkFrame, ResyncRequest, StreamKind, agent_frame, bulk_frame,
};

fn header(frame: &[u8]) -> [u8; HEADER_LEN] {
    frame[..HEADER_LEN].try_into().expect("header")
}

#[test]
fn frames_round_trip_with_a_grpc_style_prefix() {
    let message = AgentFrame {
        kind: Some(agent_frame::Kind::Request(AgentRequest {
            request_id: 7,
            agent_id: "cloud-ai".to_string(),
            token_json: b"{}".to_vec(),
            branch_id: String::new(),
            action_json: br#"{"AddTask":{}}"#.to_vec(),
        })),
    };
    let frame = framing::encode(&message);
    assert_eq!(frame[0], 0, "uncompressed");
    let len = framing::payload_len(header(&frame), 1024).expect("length");
    assert_eq!(len, frame.len() - HEADER_LEN);
    let decoded: AgentFrame = framing::decode(&frame[HEADER_LEN..]).expect("decode");
    assert_eq!(decoded, message);
}

#[test]
fn compressed_frames_are_rejected() {
    let mut frame = framing::encode(&BulkFrame::default());
    frame[0] = 1;
    assert_eq!(
        framing::payload_len(header(&frame), 1024),
        Err(FrameError::Compressed(1))
    );
}

#[test]
fn oversized_frames_are_rejected_before_reading_the_payload() {
    let mut frame = vec![0u8, 0, 0, 0, 0];
    frame[1..5].copy_from_slice(&(1_000_000u32).to_be_bytes());
    assert_eq!(
        framing::payload_len(header(&frame), 4096),
        Err(FrameError::TooLarge {
            len: 1_000_000,
            max: 4096
        })
    );
}

#[test]
fn malformed_payloads_are_rejected() {
    // フィールド 1 の長さ付きデータが途中で切れている
    let err = framing::decode::<BulkFrame>(&[0x0a, 0x05, 0x01]).expect_err("truncated");
    assert!(matches!(err, FrameError::Decode(_)));
}

#[test]
fn oneof_messages_keep_their_variant() {
    let message = BulkFrame {
        kind: Some(bulk_frame::Kind::Resync(ResyncRequest {
            reason: "gap".to_string(),
        })),
    };
    let frame = framing::encode(&message);
    let decoded: BulkFrame = framing::decode(&frame[HEADER_LEN..]).expect("decode");
    assert_eq!(decoded, message);
}

#[test]
fn stream_tags_identify_the_three_streams() {
    for kind in [StreamKind::Replication, StreamKind::Agent, StreamKind::Bulk] {
        assert_eq!(StreamKind::from_tag(kind as u8), Some(kind));
    }
    assert_eq!(StreamKind::from_tag(3), None);
}
