//! Git export and import as pure functions of the state (`feat/git-export`, `feat/git-import`,
//! ADR-0082). No network: the planner and the importer are exercised on hand-built Git objects.
//! Covers the normal paths and what must be refused or skipped.

use penumbra_core::core_types::{HlcTimestamp, StateDomain};
use penumbra_core::history::{CommitMeta, CommitOrigin, Provenance};
use penumbra_git::object::{
    CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry, encode_tree, mode,
    parse_tree,
};
use penumbra_vfs::{GitObject, ImportReport, VfsAction, VfsDomain, VfsState};
use uuid::Uuid;

fn hlc(ms: u64) -> HlcTimestamp {
    HlcTimestamp {
        physical_ms: ms,
        logical: 0,
        node_id: 1,
    }
}

fn human(ms: u64, message: &str) -> CommitMeta {
    CommitMeta {
        hlc: hlc(ms),
        origin: CommitOrigin::Human {
            user_id: "alice".to_string(),
        },
        approver: None,
        provenance: Provenance::default(),
        message: Some(message.to_string()),
    }
}

fn write(state: &VfsState, path: &str, content: &str) -> VfsState {
    let action = VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: state.files.get(path).cloned(),
    };
    let computed = VfsDomain::compute(state);
    VfsDomain::check_guard(state, &computed, &action).expect("write is allowed");
    VfsDomain::transition(state, &action).new_state
}

const MAIN: &str = "refs/heads/main";

fn objects_of(plan: &penumbra_vfs::PushPlan) -> Vec<RawObject> {
    plan.objects.iter().map(GitObject::to_raw).collect()
}

fn find<'a>(objects: &'a [RawObject], id: &str) -> &'a RawObject {
    objects
        .iter()
        .find(|o| o.id().to_hex() == id)
        .unwrap_or_else(|| panic!("object {id} not in the plan"))
}

#[test]
fn export_converts_files_to_git_objects_with_known_ids() {
    let s = write(&VfsDomain::initial_state(), "hello.txt", "hello\n")
        .seal_commit(&human(1_700_000_000_000, "first"));
    let plan = s.plan_git_push("origin", MAIN).expect("plan");
    let objects = objects_of(&plan);

    // The blob has the id `git hash-object` gives.
    assert!(
        objects
            .iter()
            .any(|o| o.id().to_hex() == "ce013625030ba8dba906f756967f9e9ca394464a")
    );
    // blob + tree + commit.
    assert_eq!(objects.len(), 3);
    assert_eq!(plan.expected, None);
    assert_eq!(plan.links.len(), 1);
    assert_eq!(plan.links[0].1, plan.new_tip);

    let commit = CommitData::parse(&find(&objects, &plan.new_tip).data).expect("commit");
    assert_eq!(commit.parents.len(), 0);
    assert_eq!(commit.author.time, 1_700_000_000);
    let message = String::from_utf8(commit.message).expect("utf8");
    assert!(message.starts_with("first\n\n"), "{message}");
    assert!(message.contains(&format!(
        "Penumbra-Commit: {}",
        s.history.head.as_ref().expect("head")
    )));
    assert!(message.contains("Penumbra-Origin: human:alice"));
    let tree = parse_tree(&find(&objects, &commit.tree.to_hex()).data).expect("tree");
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0].name, b"hello.txt");
    assert_eq!(tree[0].mode, mode::FILE);
}

#[test]
fn export_orders_tree_entries_the_way_git_does() {
    let mut s = VfsDomain::initial_state();
    for (path, content) in [("a0", "1"), ("a/b.txt", "2"), ("a.txt", "3")] {
        s = write(&s, path, content);
    }
    let s = s.seal_commit(&human(1, "dirs"));
    let plan = s.plan_git_push("origin", MAIN).expect("plan");
    let objects = objects_of(&plan);
    let commit = CommitData::parse(&find(&objects, &plan.new_tip).data).expect("commit");
    let root = parse_tree(&find(&objects, &commit.tree.to_hex()).data).expect("tree");
    let names: Vec<&[u8]> = root.iter().map(|e| e.name.as_slice()).collect();
    assert_eq!(names, [b"a.txt".as_slice(), b"a", b"a0"]);
    assert_eq!(root[1].mode, mode::TREE);
}

#[test]
fn export_records_provenance_digests_and_no_secrets() {
    let token_id = Uuid::from_u128(7);
    let meta = CommitMeta {
        hlc: hlc(5_000),
        origin: CommitOrigin::Agent {
            agent_id: "builder".to_string(),
        },
        approver: Some("carol".to_string()),
        provenance: Provenance {
            agent_id: Some("builder".to_string()),
            token_id: Some(token_id),
            subject: Some("private-subject".to_string()),
            scope_digest: Some([0xab; 32]),
            approver: Some("carol".to_string()),
            approval_signature_digest: Some([0xcd; 32]),
            approvals: Vec::new(),
        },
        message: None,
    };
    let s = write(&VfsDomain::initial_state(), "f", "x").seal_commit(&meta);
    let plan = s.plan_git_push("origin", MAIN).expect("plan");
    let objects = objects_of(&plan);
    let commit = CommitData::parse(&find(&objects, &plan.new_tip).data).expect("commit");
    assert_eq!(commit.author.name, "agent:builder");
    assert_eq!(commit.committer.name, "human:carol", "the approver commits");
    let message = String::from_utf8(commit.message).expect("utf8");
    assert!(message.starts_with("Update from Penumbra\n"));
    assert!(message.contains(&format!("Penumbra-Token-Id: {token_id}")));
    assert!(message.contains(&format!("Penumbra-Scope-Digest: {}", "ab".repeat(32))));
    assert!(message.contains(&format!("Penumbra-Approval-Digest: {}", "cd".repeat(32))));
    assert!(message.contains("Penumbra-Approver: carol"));
    assert!(
        !message.contains("private-subject"),
        "the token subject stays out of the Git history"
    );
}

#[test]
fn second_push_sends_only_new_objects_and_chains_parents() {
    let s1 = write(&VfsDomain::initial_state(), "keep.txt", "keep").seal_commit(&human(1, "c1"));
    let plan1 = s1.plan_git_push("origin", MAIN).expect("plan 1");
    let s1 = s1.record_git_push("origin", MAIN, &plan1.new_tip, &plan1.links);

    let s2 = write(&s1, "new.txt", "new").seal_commit(&human(2, "c2"));
    let plan2 = s2.plan_git_push("origin", MAIN).expect("plan 2");
    assert_eq!(plan2.expected.as_deref(), Some(plan1.new_tip.as_str()));
    let objects = objects_of(&plan2);
    // new blob + the new root tree + the commit; `keep.txt`'s blob is already on the remote.
    assert_eq!(objects.len(), 3, "{objects:?}");
    let commit = CommitData::parse(&find(&objects, &plan2.new_tip).data).expect("commit");
    assert_eq!(
        commit.parents,
        vec![ObjectId::from_hex(&plan1.new_tip).expect("id")]
    );
    assert_eq!(plan2.links.len(), 1, "only the new commit is recorded");
}

#[test]
fn push_planning_refuses_what_it_cannot_do() {
    // No history at all.
    let empty = VfsDomain::initial_state();
    assert!(empty.plan_git_push("origin", MAIN).is_err());

    let s = write(&empty, "a", "1").seal_commit(&human(1, "c1"));
    let plan = s.plan_git_push("origin", MAIN).expect("plan");
    let pushed = s.record_git_push("origin", MAIN, &plan.new_tip, &plan.links);
    // Already up to date.
    let err = pushed.plan_git_push("origin", MAIN).unwrap_err();
    assert!(err.contains("already has"), "{err}");

    // The remote's tip is not in this history (someone else pushed).
    let foreign = "1".repeat(40);
    let moved = s.record_git_push("origin", MAIN, &foreign, &[]);
    let err = moved.plan_git_push("origin", MAIN).unwrap_err();
    assert!(err.contains("fetch and merge first"), "{err}");

    // Other remotes and other branches are tracked separately.
    assert!(pushed.plan_git_push("mirror", MAIN).is_ok());
    assert!(pushed.plan_git_push("origin", "refs/heads/dev").is_ok());
}

#[test]
fn guards_reject_urls_and_unsafe_branch_names() {
    let s = write(&VfsDomain::initial_state(), "a", "1").seal_commit(&human(1, "c1"));
    let computed = VfsDomain::compute(&s);
    let push = |remote: &str, branch: &str| VfsAction::GitPush {
        remote: remote.to_string(),
        branch: branch.to_string(),
    };
    assert!(VfsDomain::check_guard(&s, &computed, &push("origin", "main")).is_ok());
    for bad_remote in ["https://evil.example/x.git", "a b", "", "../x", "o/rigin"] {
        assert!(
            VfsDomain::check_guard(&s, &computed, &push(bad_remote, "main")).is_err(),
            "{bad_remote}"
        );
    }
    for bad_branch in ["", "-D", "a..b", "x y", "main.lock", "a:b"] {
        assert!(
            VfsDomain::check_guard(&s, &computed, &push("origin", bad_branch)).is_err(),
            "{bad_branch}"
        );
    }
    // Nothing to push before the first commit.
    let none = VfsDomain::initial_state();
    let none_computed = VfsDomain::compute(&none);
    assert!(VfsDomain::check_guard(&none, &none_computed, &push("origin", "main")).is_err());
}

#[test]
fn pushing_produces_a_pending_irreversible_effect_and_meta() {
    let s = write(&VfsDomain::initial_state(), "a", "1").seal_commit(&human(1, "c1"));
    let action = VfsAction::GitPush {
        remote: "origin".to_string(),
        branch: "main".to_string(),
    };
    let meta = VfsDomain::action_meta(&action);
    assert_eq!(
        meta.side_effect,
        penumbra_capability::SideEffectLevel::Irreversible
    );
    assert_eq!(meta.external_destination.as_deref(), Some("git:origin"));
    let out = VfsDomain::transition(&s, &action);
    assert!(out.pending_effect.is_some());
    assert_eq!(
        out.new_state, s,
        "the state changes only when the effect completes"
    );
}

// ---------- import ----------

fn sig(time: i64) -> Signature {
    Signature {
        name: "Bob".into(),
        email: "bob@example.com".into(),
        time,
        zone: "+0900".into(),
    }
}

fn blob(data: &[u8]) -> RawObject {
    RawObject::new(ObjectKind::Blob, data.to_vec())
}

fn tree(entries: Vec<(u32, &str, ObjectId)>) -> RawObject {
    let entries: Vec<TreeEntry> = entries
        .into_iter()
        .map(|(mode, name, id)| TreeEntry {
            mode,
            name: name.as_bytes().to_vec(),
            id,
        })
        .collect();
    RawObject::new(ObjectKind::Tree, encode_tree(&entries))
}

fn commit(tree: &RawObject, parents: &[ObjectId], time: i64, message: &str) -> RawObject {
    CommitData {
        tree: tree.id(),
        parents: parents.to_vec(),
        author: sig(time),
        committer: sig(time + 1),
        message: message.as_bytes().to_vec(),
    }
    .to_object()
}

fn wrap(objects: &[&RawObject]) -> Vec<GitObject> {
    objects
        .iter()
        .map(|o| GitObject::from_raw((*o).clone()).expect("not a tag"))
        .collect()
}

/// Two commits: c1 = {README, src/main.rs}, c2 = c1 + {src/lib.rs}.
struct Fixture {
    objects: Vec<GitObject>,
    c1: RawObject,
    c2: RawObject,
}

fn fixture() -> Fixture {
    let readme = blob(b"# readme\n");
    let main = blob(b"fn main() {}\n");
    let lib = blob(b"pub fn f() {}\n");
    let src1 = tree(vec![(mode::FILE, "main.rs", main.id())]);
    let root1 = tree(vec![
        (mode::FILE, "README", readme.id()),
        (mode::TREE, "src", src1.id()),
    ]);
    let c1 = commit(&root1, &[], 1_700_000_000, "first\n");
    let src2 = tree(vec![
        (mode::FILE, "lib.rs", lib.id()),
        (mode::FILE, "main.rs", main.id()),
    ]);
    let root2 = tree(vec![
        (mode::FILE, "README", readme.id()),
        (mode::TREE, "src", src2.id()),
    ]);
    let c2 = commit(&root2, &[c1.id()], 1_700_000_100, "second\n\nbody\n");
    let objects = wrap(&[&readme, &main, &lib, &src1, &root1, &c1, &src2, &root2, &c2]);
    Fixture { objects, c1, c2 }
}

#[test]
fn clone_imports_history_with_remote_ids_and_authors() {
    let f = fixture();
    let (s, report) = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &f.c2.id().to_hex(), None, &f.objects)
        .expect("import");
    assert_eq!(report.imported_commits, 2);
    assert_eq!(report.skipped.len(), 0);

    assert_eq!(s.content("README"), Some("# readme\n"));
    assert_eq!(s.content("src/lib.rs"), Some("pub fn f() {}\n"));
    assert!(!s.has_uncommitted_changes());
    assert_eq!(s.history.len(), 2);

    let chain = s.history.ordered_commits();
    assert_eq!(chain[1].parents, vec![chain[0].id.clone()]);
    assert_eq!(chain[0].message.as_deref(), Some("first\n"));
    let CommitOrigin::Imported {
        source,
        git_id,
        author,
        committer,
    } = &chain[1].origin
    else {
        panic!("expected an imported origin, got {:?}", chain[1].origin);
    };
    assert_eq!(source, "origin");
    assert_eq!(git_id, &f.c2.id().to_hex());
    assert_eq!(author, "Bob <bob@example.com> 1700000100 +0900");
    assert_eq!(committer, "Bob <bob@example.com> 1700000101 +0900");
    assert_eq!(chain[1].hlc.physical_ms, 1_700_000_101_000);

    // The mapping and the remote's tip are recorded.
    assert_eq!(
        s.git.commits.get(chain[1].id.as_str()),
        Some(&f.c2.id().to_hex())
    );
    assert_eq!(s.git.remote_tip("origin", MAIN), Some(&f.c2.id().to_hex()));
    assert!(s.check_git_fetch("origin", MAIN).is_ok());
}

#[test]
fn incremental_fetch_reuses_unchanged_content() {
    let f = fixture();
    // First fetch only c1's objects (as a server would for the first commit).
    let first_objects: Vec<GitObject> = f.objects[..6].to_vec();
    let (s1, _) = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &f.c1.id().to_hex(), None, &first_objects)
        .expect("first");

    // Then c2, sending only what is new: lib.rs, the two changed trees and the commit.
    let new_objects: Vec<GitObject> = f.objects[6..]
        .iter()
        .chain(std::iter::once(&f.objects[2]))
        .cloned()
        .collect();
    let head = s1.history.head.as_ref().map(|h| h.as_str().to_string());
    let (s2, report) = s1
        .apply_git_fetch(
            "origin",
            MAIN,
            &f.c2.id().to_hex(),
            head.as_deref(),
            &new_objects,
        )
        .expect("second");
    assert_eq!(report.imported_commits, 1);
    assert_eq!(s2.history.len(), 2);
    assert_eq!(
        s2.content("README"),
        Some("# readme\n"),
        "README was not resent"
    );
    assert_eq!(s2.content("src/lib.rs"), Some("pub fn f() {}\n"));
}

/// Imports a commit full of entries the VFS cannot hold. `big` is an optional file over the
/// size limit, kept apart because hashing it is far too slow under Miri.
fn import_hostile_tree(big: Option<&RawObject>) -> (VfsState, ImportReport) {
    let ok = blob(b"ok");
    let link = blob(b"target");
    let exec = blob(b"#!/bin/sh\n");
    let config = blob(b"[core]\n");
    let dotgit = tree(vec![(mode::FILE, "config", config.id())]);
    let root = {
        // A raw tree with a name that is not UTF-8, which `tree()` cannot express as &str.
        let mut entries = vec![
            TreeEntry {
                mode: mode::FILE,
                name: b"ok.txt".to_vec(),
                id: ok.id(),
            },
            TreeEntry {
                mode: mode::SYMLINK,
                name: b"link".to_vec(),
                id: link.id(),
            },
            TreeEntry {
                mode: mode::EXECUTABLE,
                name: b"run.sh".to_vec(),
                id: exec.id(),
            },
            TreeEntry {
                mode: mode::TREE,
                name: b".git".to_vec(),
                id: dotgit.id(),
            },
            TreeEntry {
                mode: mode::TREE,
                name: b".GIT".to_vec(),
                id: dotgit.id(),
            },
            TreeEntry {
                mode: 0o160_000,
                name: b"submodule".to_vec(),
                id: ObjectId::from_bytes([9; 20]),
            },
            TreeEntry {
                mode: mode::FILE,
                name: vec![0xff, 0xfe],
                id: ok.id(),
            },
            TreeEntry {
                mode: mode::FILE,
                name: b"C:evil".to_vec(),
                id: ok.id(),
            },
        ];
        if let Some(big) = big {
            entries.push(TreeEntry {
                mode: mode::FILE,
                name: b"big.bin".to_vec(),
                id: big.id(),
            });
        }
        entries.reverse();
        RawObject::new(ObjectKind::Tree, encode_tree(&entries))
    };
    let c = commit(&root, &[], 1, "hostile\n");
    let mut all = vec![&ok, &link, &exec, &config, &dotgit, &root, &c];
    all.extend(big);
    let objects = wrap(&all);

    VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &c.id().to_hex(), None, &objects)
        .expect("import")
}

#[test]
fn import_skips_what_the_vfs_cannot_hold() {
    let (s, report) = import_hostile_tree(None);
    let paths: Vec<&str> = s.files.keys().map(String::as_str).collect();
    assert_eq!(paths, ["ok.txt", "run.sh"], "only plain files are kept");
    for skipped in ["link", ".git", ".GIT", "submodule", "C:evil"] {
        assert!(
            report.skipped.iter().any(|p| p == skipped),
            "{skipped} should be reported: {:?}",
            report.skipped
        );
    }
    assert_eq!(report.skipped.len(), 6, "{:?}", report.skipped);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "hashes a blob over 1 MiB several times, which takes minutes under Miri"
)]
fn import_skips_a_file_over_the_size_limit() {
    let big = blob(&vec![b'x'; (penumbra_vfs::MAX_FILE_BYTES + 1) as usize]);
    let (s, report) = import_hostile_tree(Some(&big));
    let paths: Vec<&str> = s.files.keys().map(String::as_str).collect();
    assert_eq!(paths, ["ok.txt", "run.sh"], "the big file is not kept");
    assert!(
        report.skipped.iter().any(|p| p == "big.bin"),
        "big.bin should be reported: {:?}",
        report.skipped
    );
    assert_eq!(report.skipped.len(), 7, "{:?}", report.skipped);
}

#[test]
fn import_refuses_stale_or_incomplete_input() {
    let f = fixture();
    let tip = f.c2.id().to_hex();

    // A pack missing a blob.
    let mut incomplete = f.objects.clone();
    incomplete.remove(0);
    let err = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &tip, None, &incomplete)
        .unwrap_err();
    assert!(err.contains("missing"), "{err}");

    // A pack missing the tip commit.
    let err = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &"7".repeat(40), None, &f.objects)
        .unwrap_err();
    assert!(err.contains("missing"), "{err}");

    // The history moved after the fetch was planned.
    let with_history = write(&VfsDomain::initial_state(), "x", "1").seal_commit(&human(1, "x"));
    let err = with_history
        .apply_git_fetch("origin", MAIN, &tip, None, &f.objects)
        .unwrap_err();
    assert!(err.contains("changed"), "{err}");

    // Uncommitted edits would be overwritten.
    let dirty = write(&VfsDomain::initial_state(), "x", "1");
    let err = dirty
        .apply_git_fetch("origin", MAIN, &tip, None, &f.objects)
        .unwrap_err();
    assert!(err.contains("working tree"), "{err}");
}

#[test]
fn fetch_guard_requires_a_fast_forward() {
    let f = fixture();
    let clean = VfsDomain::initial_state();
    assert!(clean.check_git_fetch("origin", MAIN).is_ok(), "a clone");

    // Local history the remote has never seen.
    let local = write(&clean, "a", "1").seal_commit(&human(1, "local"));
    let err = local.check_git_fetch("origin", MAIN).unwrap_err();
    assert!(err.contains("never seen"), "{err}");

    // Local commits on top of the remote's tip.
    let (imported, _) = clean
        .apply_git_fetch("origin", MAIN, &f.c1.id().to_hex(), None, &f.objects[..6])
        .expect("import");
    assert!(imported.check_git_fetch("origin", MAIN).is_ok());
    let ahead = write(&imported, "new.txt", "n").seal_commit(&human(9, "ahead"));
    let err = ahead.check_git_fetch("origin", MAIN).unwrap_err();
    assert!(err.contains("not on origin"), "{err}");

    // Uncommitted edits.
    let dirty = write(&imported, "new.txt", "n");
    assert!(dirty.check_git_fetch("origin", MAIN).is_err());
}

#[test]
fn an_imported_commit_can_be_exported_again_byte_for_byte() {
    let f = fixture();
    let (s, _) = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &f.c2.id().to_hex(), None, &f.objects)
        .expect("import");
    // To a remote it did not come from: the history is rebuilt and must match exactly.
    let plan = s.plan_git_push("mirror", MAIN).expect("plan");
    assert_eq!(plan.new_tip, f.c2.id().to_hex());
    let ids: Vec<String> = objects_of(&plan).iter().map(|o| o.id().to_hex()).collect();
    assert!(ids.contains(&f.c1.id().to_hex()));
    assert!(ids.contains(&f.c2.id().to_hex()));

    // Back to the remote it came from: nothing to push.
    assert!(s.plan_git_push("origin", MAIN).is_err());
}

#[test]
fn an_imported_commit_that_lost_entries_cannot_be_republished_elsewhere() {
    let ok = blob(b"ok");
    let link = blob(b"target");
    let root = tree(vec![
        (mode::FILE, "ok.txt", ok.id()),
        (mode::SYMLINK, "link", link.id()),
    ]);
    let c = commit(&root, &[], 1, "with a symlink\n");
    let objects = wrap(&[&ok, &link, &root, &c]);
    let (s, report) = VfsDomain::initial_state()
        .apply_git_fetch("origin", MAIN, &c.id().to_hex(), None, &objects)
        .expect("import");
    assert_eq!(report.skipped, ["link"]);
    let err = s.plan_git_push("mirror", MAIN).unwrap_err();
    assert!(err.contains("byte for byte"), "{err}");
}
