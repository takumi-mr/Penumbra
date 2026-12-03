//! Object, pack and pkt-line formats against known vectors.

use penumbra_git::object::{
    CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry, check_branch_name,
    encode_tree, hash_object, mode, parse_tree,
};
use penumbra_git::pack::{apply_delta, read_pack, write_pack};
use penumbra_git::pktline::{Pkt, PktReader, push_data, push_flush};
use sha1::{Digest, Sha1};

fn sig() -> Signature {
    Signature {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        time: 1_700_000_000,
        zone: "+0900".into(),
    }
}

#[test]
fn well_known_object_ids() {
    // `printf 'hello\n' | git hash-object --stdin`
    assert_eq!(
        hash_object(ObjectKind::Blob, b"hello\n").to_hex(),
        "ce013625030ba8dba906f756967f9e9ca394464a"
    );
    // The empty blob and the empty tree.
    assert_eq!(
        hash_object(ObjectKind::Blob, b"").to_hex(),
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    );
    assert_eq!(
        hash_object(ObjectKind::Tree, b"").to_hex(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
}

#[test]
fn tree_entries_sort_directories_as_if_they_ended_in_slash() {
    let blob = hash_object(ObjectKind::Blob, b"x");
    // "a.b" < "a/" < "a0" in byte order, so the directory "a" sits between "a.b" and "a0".
    let entries = vec![
        TreeEntry {
            mode: mode::FILE,
            name: b"a0".to_vec(),
            id: blob,
        },
        TreeEntry {
            mode: mode::TREE,
            name: b"a".to_vec(),
            id: blob,
        },
        TreeEntry {
            mode: mode::FILE,
            name: b"a.b".to_vec(),
            id: blob,
        },
    ];
    let parsed = parse_tree(&encode_tree(&entries)).unwrap();
    let names: Vec<&[u8]> = parsed.iter().map(|e| e.name.as_slice()).collect();
    assert_eq!(names, [b"a.b".as_slice(), b"a", b"a0"]);
    assert_eq!(parsed[1].mode, mode::TREE);
}

#[test]
fn truncated_tree_is_rejected() {
    let blob = hash_object(ObjectKind::Blob, b"x");
    let mut encoded = encode_tree(&[TreeEntry {
        mode: mode::FILE,
        name: b"f".to_vec(),
        id: blob,
    }]);
    encoded.truncate(encoded.len() - 3);
    assert!(parse_tree(&encoded).is_err());
}

#[test]
fn commit_round_trips_and_skips_unknown_headers() {
    let tree = hash_object(ObjectKind::Tree, b"");
    let commit = CommitData {
        tree,
        parents: vec![hash_object(ObjectKind::Commit, b"p")],
        author: sig(),
        committer: sig(),
        message: b"subject\n\nbody\n".to_vec(),
    };
    assert_eq!(CommitData::parse(&commit.encode()).unwrap(), commit);

    let signed = format!(
        "tree {tree}\nauthor {}\ncommitter {}\ngpgsig -----BEGIN-----\n line two\n -----END-----\n\nmsg\n",
        sig().to_line(),
        sig().to_line()
    );
    let parsed = CommitData::parse(signed.as_bytes()).unwrap();
    assert_eq!(parsed.message, b"msg\n");
    assert_eq!(parsed.parents.len(), 0);
}

#[test]
fn signature_strips_characters_that_would_break_the_line() {
    let hostile = Signature {
        name: "Eve <evil>\nauthor x".into(),
        email: "e@x>".into(),
        time: 1,
        zone: "+0000".into(),
    };
    let line = hostile.to_line();
    assert!(!line.contains('\n'));
    let parsed = Signature::parse(&line).unwrap();
    assert_eq!(parsed.time, 1);
}

#[test]
fn pack_round_trips() {
    let objects = vec![
        RawObject::new(ObjectKind::Blob, b"hello\n".to_vec()),
        RawObject::new(ObjectKind::Blob, vec![0u8; 100_000]),
        RawObject::new(ObjectKind::Tree, Vec::new()),
    ];
    let pack = write_pack(&objects).unwrap();
    assert_eq!(read_pack(&pack, &|_| None).unwrap(), objects);
}

#[test]
fn corrupted_pack_is_rejected() {
    let objects = vec![RawObject::new(ObjectKind::Blob, b"data".to_vec())];
    let mut pack = write_pack(&objects).unwrap();
    let mid = pack.len() / 2;
    pack[mid] ^= 0xff;
    assert!(read_pack(&pack, &|_| None).is_err());
    assert!(read_pack(b"PACK", &|_| None).is_err());
    assert!(read_pack(&[0u8; 64], &|_| None).is_err());
}

#[test]
fn pack_with_a_wrong_object_count_is_rejected() {
    let objects = vec![RawObject::new(ObjectKind::Blob, b"data".to_vec())];
    let mut pack = write_pack(&objects).unwrap();
    pack[11] = 2; // claims two objects
    // Re-seal the checksum so only the count is wrong.
    let body_len = pack.len() - 20;
    let sum: [u8; 20] = Sha1::digest(&pack[..body_len]).into();
    pack[body_len..].copy_from_slice(&sum);
    assert!(read_pack(&pack, &|_| None).is_err());
}

#[test]
fn delta_copy_and_insert() {
    let base = b"hello world";
    // base size 11, result size 11: copy "hello " (0..6), insert "there".
    let mut delta = vec![11, 11];
    delta.extend_from_slice(&[0x90, 6]); // copy: size byte present, offset 0, size 6
    delta.push(5);
    delta.extend_from_slice(b"there");
    assert_eq!(apply_delta(base, &delta).unwrap(), b"hello there");
}

#[test]
fn delta_that_copies_past_its_base_is_rejected() {
    let base = b"abc";
    let delta = [3u8, 5, 0x91, 0, 5]; // copy offset 0, size 5 from a 3-byte base
    assert!(apply_delta(base, &delta).is_err());
}

#[test]
fn delta_with_a_wrong_base_size_is_rejected() {
    assert!(apply_delta(b"abc", &[9, 1, 1, b'x']).is_err());
}

#[test]
fn ref_delta_against_an_object_in_the_pack_resolves() {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let base = RawObject::new(ObjectKind::Blob, b"hello world".to_vec());
    let mut pack = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&2u32.to_be_bytes());
    // The base, whole: type 3 (blob), size 11.
    pack.push(0x3b); // type 3 (blob) in bits 4-6, size 11 in the low bits
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(&base.data).unwrap();
    pack.extend_from_slice(&z.finish().unwrap());
    // A REF_DELTA (type 7) that turns it into "hello there".
    let mut delta = vec![11, 11, 0x90, 6, 5];
    delta.extend_from_slice(b"there");
    pack.push((7 << 4) | delta.len() as u8);
    pack.extend_from_slice(base.id().as_bytes());
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(&delta).unwrap();
    pack.extend_from_slice(&z.finish().unwrap());
    let sum: [u8; 20] = Sha1::digest(&pack).into();
    pack.extend_from_slice(&sum);

    let objects = read_pack(&pack, &|_| None).unwrap();
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[1].data, b"hello there");
}

#[test]
fn pktline_round_trip_and_errors() {
    let mut out = Vec::new();
    push_data(&mut out, b"hello\n").unwrap();
    push_flush(&mut out);
    let mut reader = PktReader::new(&out);
    assert_eq!(reader.next_pkt().unwrap(), Some(Pkt::Data(b"hello\n")));
    assert_eq!(reader.next_pkt().unwrap(), Some(Pkt::Flush));
    assert_eq!(reader.next_pkt().unwrap(), None);

    assert!(PktReader::new(b"zzzz").next_pkt().is_err());
    assert!(PktReader::new(b"0010abc").next_pkt().is_err());
    assert!(PktReader::new(b"0002").next_pkt().is_err());
    assert!(push_data(&mut Vec::new(), &vec![0u8; 70_000]).is_err());
}

#[test]
fn branch_names_follow_check_ref_format() {
    for ok in ["main", "feat/x", "release-1.2", "a_b"] {
        assert!(check_branch_name(ok).is_ok(), "{ok}");
    }
    for bad in [
        "", "-x", "a..b", "a b", "a~1", "a^", "a:b", "a?", "a*", "a[", "a\\b", "x.lock", "/a",
        "a/", "a//b", "a@{b", ".hidden", "a/.b", "@", "end.",
    ] {
        assert!(check_branch_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn object_id_parsing() {
    assert!(ObjectId::from_hex("zz").is_err());
    assert!(ObjectId::from_hex(&"a".repeat(41)).is_err());
    assert!(ObjectId::from_slice(&[0; 19]).is_err());
    assert!(ObjectId::ZERO.is_zero());
}
