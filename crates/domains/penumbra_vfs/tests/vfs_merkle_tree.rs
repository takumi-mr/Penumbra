//! Pure tests for the binary-safe Merkle directory tree in `penumbra_vfs` (ADR-0059 §1).
//! Runs under Miri as well.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use penumbra_core::core_types::StateDomain;
use penumbra_vfs::{
    TreeEntry, VfsAction, VfsDomain, VfsState, blob_hash, content_hash, empty_tree_hash,
};
use std::sync::Arc;

fn apply(state: &VfsState, action: &VfsAction) -> Result<VfsState, String> {
    VfsDomain::check_guard(state, &VfsDomain::compute(state), action)?;
    Ok(VfsDomain::transition(state, action).new_state)
}

fn write_text(
    state: &VfsState,
    path: &str,
    content: &str,
    base: Option<&str>,
) -> Result<VfsState, String> {
    apply(
        state,
        &VfsAction::WriteFile {
            path: path.to_string(),
            content: content.to_string(),
            base_hash: base.map(str::to_string),
        },
    )
}

fn write_bin(
    state: &VfsState,
    path: &str,
    bytes: &[u8],
    base: Option<&str>,
) -> Result<VfsState, String> {
    apply(
        state,
        &VfsAction::WriteBinaryFile {
            path: path.to_string(),
            content_base64: BASE64.encode(bytes),
            base_hash: base.map(str::to_string),
        },
    )
}

#[test]
fn unchanged_subtrees_are_structurally_shared_by_hash_and_arc() {
    let s0 = VfsDomain::initial_state();
    assert_eq!(s0.root_tree_hash(), empty_tree_hash());

    let s1 = write_text(&s0, "dir_a/one.txt", "one", None).expect("a1");
    let s2 = write_text(&s1, "dir_b/two.txt", "two", None).expect("b1");

    let alpha_before = s2.subtree_hash("dir_a").expect("dir_a hash");
    let beta_before = s2.subtree_hash("dir_b").expect("dir_b hash");
    let beta_arc_before = Arc::clone(s2.tree(&beta_before).expect("dir_b node"));

    // Editing a file inside dir_a changes root_tree and dir_a, but leaves dir_b untouched and shared.
    let base = content_hash("one");
    let s3 = write_text(&s2, "dir_a/one.txt", "one-edited", Some(&base)).expect("a1 edit");

    assert_ne!(s3.root_tree_hash(), s2.root_tree_hash());
    assert_ne!(s3.subtree_hash("dir_a").expect("dir_a"), alpha_before);
    assert_eq!(
        s3.subtree_hash("dir_b").as_deref(),
        Some(beta_before.as_str())
    );
    let beta_arc_after = s3.tree(&beta_before).expect("dir_b node after");
    assert!(
        Arc::ptr_eq(&beta_arc_before, beta_arc_after),
        "unchanged sibling subtree must share the same Arc<TreeNode>"
    );

    // Root node contains both subdirectories as Tree entries.
    let root_node = s3.tree(s3.root_tree_hash()).expect("root node");
    assert!(matches!(
        root_node.entries.get("dir_a"),
        Some(TreeEntry::Tree { .. })
    ));
    assert!(matches!(
        root_node.entries.get("dir_b"),
        Some(TreeEntry::Tree { hash }) if hash == &beta_before
    ));
}

#[test]
fn deleting_files_prunes_empty_directories_and_restores_empty_root_hash() {
    let s0 = VfsDomain::initial_state();
    let s1 = write_text(&s0, "a/b/c.txt", "hello", None).expect("write");
    assert_ne!(s1.root_tree_hash(), empty_tree_hash());
    assert!(s1.subtree_hash("a/b").is_some());

    let s2 = apply(
        &s1,
        &VfsAction::DeleteFile {
            path: "a/b/c.txt".to_string(),
            base_hash: content_hash("hello"),
        },
    )
    .expect("delete");

    assert_eq!(s2.root_tree_hash(), empty_tree_hash());
    assert!(s2.subtree_hash("a").is_none());
    assert!(s2.subtree_hash("a/b").is_none());
}

#[test]
fn binary_files_round_trip_through_write_and_read_actions() {
    let png = vec![
        0x89_u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff,
    ];
    let s0 = VfsDomain::initial_state();
    let s1 = write_bin(&s0, "img/icon.png", &png, None).expect("write bin");

    assert_eq!(s1.content_bytes("img/icon.png"), Some(png.as_slice()));
    assert_eq!(s1.content("img/icon.png"), None);
    assert_eq!(
        s1.files.get("img/icon.png").map(String::as_str),
        Some(blob_hash(&png).as_str())
    );

    let read_out = VfsDomain::transition(
        &s1,
        &VfsAction::ReadFile {
            path: "img/icon.png".to_string(),
        },
    );
    let result = read_out.read_result.expect("read result");
    assert_eq!(result["encoding"], "base64");
    assert_eq!(result["hash"], blob_hash(&png));
    assert_eq!(result["bytes"], png.len());
    let decoded = BASE64
        .decode(result["content_base64"].as_str().expect("b64"))
        .expect("decode");
    assert_eq!(decoded, png);
}

#[test]
fn concurrent_edits_to_binary_files_conflict_instead_of_merging() {
    let v0 = vec![0xff_u8, 0x00, 0x01];
    let v1_human = vec![0xff_u8, 0x00, 0x02];
    let v1_agent = vec![0xff_u8, 0x00, 0x03];

    let s0 = VfsDomain::initial_state();
    let s1 = write_bin(&s0, "data.bin", &v0, None).expect("v0");
    let h0 = blob_hash(&v0);

    // Human advances Main to v1_human.
    let s2 = write_bin(&s1, "data.bin", &v1_human, Some(&h0)).expect("human edit");

    // Agent attempts to edit based on h0 -> must fail as a binary merge conflict.
    let err = write_bin(&s2, "data.bin", &v1_agent, Some(&h0)).expect_err("binary conflict");
    assert!(err.contains("binary merge conflict"), "{err}");

    // Re-reading the current hash lets the agent update cleanly.
    let h1 = blob_hash(&v1_human);
    let s3 = write_bin(&s2, "data.bin", &v1_agent, Some(&h1)).expect("agent edit on latest");
    assert_eq!(s3.content_bytes("data.bin"), Some(v1_agent.as_slice()));
}

#[test]
fn file_and_directory_path_collisions_are_rejected_by_guard() {
    let s0 = VfsDomain::initial_state();
    let s1 = write_text(&s0, "foo", "i am a file", None).expect("file foo");
    let err = write_text(&s1, "foo/bar.txt", "nested", None).expect_err("file-as-dir");
    assert!(err.contains("is already a file"), "{err}");

    let s2 = write_text(&s0, "dir/child.txt", "child", None).expect("dir/child");
    let err = write_text(&s2, "dir", "file over dir", None).expect_err("dir-as-file");
    assert!(err.contains("is a directory"), "{err}");
}

#[test]
fn invalid_base64_in_write_binary_file_is_rejected_by_guard() {
    let s0 = VfsDomain::initial_state();
    let action = VfsAction::WriteBinaryFile {
        path: "bad.bin".to_string(),
        content_base64: "!!!not-base64!!!".to_string(),
        base_hash: None,
    };
    let err = VfsDomain::check_guard(&s0, &VfsDomain::compute(&s0), &action).expect_err("bad b64");
    assert!(err.contains("invalid base64"), "{err}");
}
