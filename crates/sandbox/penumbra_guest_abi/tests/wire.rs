//! Wire format of the guest ABI. Pure logic, so it also runs under Miri.

use penumbra_guest_abi::wire::{
    MAX_MESSAGE_BYTES, Request, WIRE_VERSION, WireError, decode_dispatch_reply,
    decode_request_envelope, decode_response, encode_dispatch_reply, encode_error, encode_ok,
    encode_request,
};

#[test]
fn requests_round_trip() {
    let dispatch = Request::DispatchAction {
        tool: "workspace.set_release_note".into(),
        args_json: r#"{"note":"こんにちは"}"#.into(),
    };
    for (id, req) in [(7, dispatch), (u64::MAX, Request::ReadState)] {
        let env = decode_request_envelope(&encode_request(id, &req)).expect("decode");
        assert_eq!(env.wire_version, WIRE_VERSION);
        assert_eq!(env.request_id, id);
        assert_eq!(
            Request::from_parts(&env.method, &env.payload).expect("parts"),
            req
        );
    }
}

#[test]
fn an_empty_tool_and_empty_args_are_valid() {
    let req = Request::DispatchAction {
        tool: String::new(),
        args_json: String::new(),
    };
    let env = decode_request_envelope(&encode_request(1, &req)).expect("decode");
    assert_eq!(
        Request::from_parts(&env.method, &env.payload).expect("parts"),
        req
    );
}

#[test]
fn responses_round_trip_including_negative_codes() {
    let (id, out) = decode_response(&encode_ok(9, b"payload")).expect("ok");
    assert_eq!((id, out), (9, Ok(b"payload".to_vec())));

    for code in [-1, -2, -3, -4, -5, -6, 1, 0] {
        let (id, out) = decode_response(&encode_error(3, code, "nope")).expect("err");
        assert_eq!(id, 3);
        let e = out.expect_err("an error");
        assert_eq!((e.code, e.message.as_str()), (code, "nope"));
    }
}

#[test]
fn dispatch_reply_payload_round_trips() {
    for flag in [true, false] {
        let p = encode_dispatch_reply(flag, "{\"k\":1}");
        assert_eq!(
            decode_dispatch_reply(&p).expect("decode"),
            (flag, "{\"k\":1}".to_string())
        );
    }
    assert!(matches!(
        decode_dispatch_reply(&[]),
        Err(WireError::Malformed(_))
    ));
}

#[test]
fn a_response_is_not_accepted_as_a_request_and_vice_versa() {
    assert!(matches!(
        decode_request_envelope(&encode_ok(1, b"")),
        Err(WireError::WrongKind { .. })
    ));
    assert!(matches!(
        decode_response(&encode_request(1, &Request::ReadState)),
        Err(WireError::WrongKind { .. })
    ));
}

#[test]
fn hostile_bytes_are_rejected_not_trusted() {
    // Not a Cap'n Proto message at all, and a truncated valid one.
    assert!(matches!(
        decode_request_envelope(b"definitely not capnp"),
        Err(WireError::Malformed(_))
    ));
    assert!(decode_request_envelope(&[]).is_err());
    let valid = encode_request(1, &Request::ReadState);
    assert!(decode_request_envelope(&valid[..valid.len() / 2]).is_err());

    // Larger than the limit is refused before parsing.
    let big = vec![0u8; MAX_MESSAGE_BYTES + 1];
    assert_eq!(
        decode_request_envelope(&big),
        Err(WireError::TooLarge(MAX_MESSAGE_BYTES + 1))
    );
}

#[test]
fn bad_dispatch_payloads_and_unknown_methods_are_rejected() {
    // Length prefix claims more than the payload holds.
    let mut lying = 1000u32.to_le_bytes().to_vec();
    lying.extend_from_slice(b"short");
    assert!(matches!(
        Request::from_parts("mcp.dispatch-action", &lying),
        Err(WireError::Malformed(_))
    ));
    // Shorter than the prefix.
    assert!(Request::from_parts("mcp.dispatch-action", &[1, 2]).is_err());
    // Invalid UTF-8 in the tool name.
    let mut bad_utf8 = 2u32.to_le_bytes().to_vec();
    bad_utf8.extend_from_slice(&[0xff, 0xfe]);
    assert!(Request::from_parts("mcp.dispatch-action", &bad_utf8).is_err());
    // A method the gateway does not have.
    assert_eq!(
        Request::from_parts("fs.read", b""),
        Err(WireError::UnknownMethod("fs.read".into()))
    );
}

#[test]
fn unsupported_wire_versions_are_rejected_for_requests_and_responses() {
    use capnp::message::Builder;
    use penumbra_ipc::ipc_capnp::message;

    for bad_ver in [0, WIRE_VERSION + 1, u32::MAX] {
        let req_bytes = {
            let mut b = Builder::new_default();
            let mut m = b.init_root::<message::Builder<'_>>();
            m.set_request_id(1);
            m.set_endpoint(bad_ver);
            let mut r = m.init_body().init_request();
            r.set_method("mcp.read-state");
            r.set_payload(b"");
            capnp::serialize::write_message_to_words(&b)
        };
        assert_eq!(
            decode_request_envelope(&req_bytes),
            Err(WireError::UnsupportedVersion {
                expected: WIRE_VERSION,
                got: bad_ver,
            })
        );

        let resp_bytes = {
            let mut b = Builder::new_default();
            let mut m = b.init_root::<message::Builder<'_>>();
            m.set_request_id(1);
            m.set_endpoint(bad_ver);
            m.init_body().init_response().set_ok(b"{}");
            capnp::serialize::write_message_to_words(&b)
        };
        assert_eq!(
            decode_response(&resp_bytes),
            Err(WireError::UnsupportedVersion {
                expected: WIRE_VERSION,
                got: bad_ver,
            })
        );
    }
}

#[test]
fn input_that_is_not_eight_byte_aligned_still_decodes() {
    // A buffer from a transport can start at any address. Shift the message by 1..8 bytes.
    let msg = encode_request(5, &Request::ReadState);
    for shift in 1..8 {
        let mut buf = vec![0u8; shift];
        buf.extend_from_slice(&msg);
        let env = decode_request_envelope(&buf[shift..]).expect("decode shifted");
        assert_eq!(env.request_id, 5);
    }
}

mod framing {
    use penumbra_guest_abi::wire::MAX_MESSAGE_BYTES;
    use penumbra_guest_abi::{FrameError, read_frame, write_frame};
    use std::io::Cursor;

    #[test]
    fn frames_round_trip_and_a_clean_end_is_none() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"one").expect("write");
        write_frame(&mut buf, b"").expect("write empty");
        let mut r = Cursor::new(buf);
        assert_eq!(read_frame(&mut r).expect("read"), Some(b"one".to_vec()));
        assert_eq!(read_frame(&mut r).expect("read"), Some(Vec::new()));
        assert_eq!(read_frame(&mut r).expect("read"), None);
    }

    #[test]
    fn a_lying_length_is_refused_before_allocating() {
        let huge = u32::try_from(MAX_MESSAGE_BYTES + 1).expect("fits");
        let mut r = Cursor::new(huge.to_le_bytes().to_vec());
        assert!(matches!(read_frame(&mut r), Err(FrameError::TooLarge(_))));
        let mut u32max = Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert!(matches!(
            read_frame(&mut u32max),
            Err(FrameError::TooLarge(_))
        ));
    }

    #[test]
    fn truncation_is_an_error_not_a_short_frame() {
        // Half a length prefix.
        let mut r = Cursor::new(vec![1u8, 0]);
        assert!(matches!(read_frame(&mut r), Err(FrameError::Truncated)));
        // A body shorter than announced.
        let mut bytes = 10u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"abc");
        assert!(matches!(
            read_frame(&mut Cursor::new(bytes)),
            Err(FrameError::Truncated)
        ));
    }

    #[test]
    fn writing_an_oversize_payload_is_refused() {
        let big = vec![0u8; MAX_MESSAGE_BYTES + 1];
        assert!(matches!(
            write_frame(&mut Vec::new(), &big),
            Err(FrameError::TooLarge(_))
        ));
    }
}
