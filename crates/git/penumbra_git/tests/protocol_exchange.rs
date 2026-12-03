//! A push and a fetch through the client against the in-memory Smart HTTP server.

use penumbra_git::client::{PushRequest, fetch, push};
use penumbra_git::memory::MemoryGitServer;
use penumbra_git::object::{
    CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry, encode_tree, hash_object,
    mode,
};
use penumbra_git::protocol::{encode_advertisement, parse_advertisement};
use penumbra_git::remote::GitService;
use penumbra_git::{GitError, GitRemote};

/// Runs a future that never waits on anything but itself (the in-memory server answers at once).
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the in-memory remote must answer immediately"),
    }
}

fn sig() -> Signature {
    Signature {
        name: "T".into(),
        email: "t@example.com".into(),
        time: 1,
        zone: "+0000".into(),
    }
}

/// A one-file commit on top of `parent`, with every object it needs.
fn commit_with(file: &[u8], parent: Option<ObjectId>, message: &str) -> (ObjectId, Vec<RawObject>) {
    let blob = RawObject::new(ObjectKind::Blob, file.to_vec());
    let tree = RawObject::new(
        ObjectKind::Tree,
        encode_tree(&[TreeEntry {
            mode: mode::FILE,
            name: b"f".to_vec(),
            id: blob.id(),
        }]),
    );
    let commit = CommitData {
        tree: tree.id(),
        parents: parent.into_iter().collect(),
        author: sig(),
        committer: sig(),
        message: message.as_bytes().to_vec(),
    }
    .to_object();
    (commit.id(), vec![blob, tree, commit])
}

fn request(expected: Option<ObjectId>, new_tip: ObjectId, objects: Vec<RawObject>) -> PushRequest {
    PushRequest {
        remote: "origin".into(),
        ref_name: "refs/heads/main".into(),
        expected,
        new_tip,
        objects,
    }
}

#[test]
fn push_to_an_empty_repository_then_fast_forward() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let (c1, objs1) = commit_with(b"one", None, "one\n");
        push(&server, request(None, c1, objs1)).await.unwrap();
        assert_eq!(server.ref_value("refs/heads/main"), Some(c1));
        assert_eq!(server.object_count(), 3);

        let (c2, objs2) = commit_with(b"two", Some(c1), "two\n");
        push(&server, request(Some(c1), c2, objs2)).await.unwrap();
        assert_eq!(server.ref_value("refs/heads/main"), Some(c2));
    });
}

#[test]
fn push_is_rejected_when_the_remote_ref_moved() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let (c1, objs1) = commit_with(b"one", None, "one\n");
        server.seed(objs1, "refs/heads/main", c1);

        // The caller believes the branch does not exist.
        let (c2, objs2) = commit_with(b"two", None, "two\n");
        let err = push(&server, request(None, c2, objs2)).await.unwrap_err();
        assert!(matches!(err, GitError::Rejected(_)), "{err}");
        assert_eq!(server.ref_value("refs/heads/main"), Some(c1));
    });
}

#[test]
fn push_reports_a_server_side_rejection() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        server.reject_pushes_with("no pushes today");
        let (c1, objs1) = commit_with(b"one", None, "one\n");
        let err = push(&server, request(None, c1, objs1)).await.unwrap_err();
        assert!(
            matches!(&err, GitError::Rejected(m) if m.contains("no pushes today")),
            "{err}"
        );
        assert_eq!(server.ref_value("refs/heads/main"), None);
        assert_eq!(server.object_count(), 0, "a rejected push stores nothing");
    });
}

#[test]
fn push_without_the_needed_objects_is_rejected() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let (c1, mut objs) = commit_with(b"one", None, "one\n");
        objs.remove(0); // drop the blob
        let err = push(&server, request(None, c1, objs)).await.unwrap_err();
        assert!(matches!(err, GitError::Rejected(_)), "{err}");
    });
}

#[test]
fn clone_then_incremental_fetch() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let (c1, mut objs) = commit_with(b"one", None, "one\n");
        let (c2, objs2) = commit_with(b"two", Some(c1), "two\n");
        objs.extend(objs2);
        server.seed(objs, "refs/heads/main", c2);

        let cloned = fetch(&server, "origin", "refs/heads/main", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cloned.tip, c2);
        assert_eq!(cloned.objects.len(), 6);

        // Nothing new.
        assert!(
            fetch(&server, "origin", "refs/heads/main", Some(c2))
                .await
                .unwrap()
                .is_none()
        );

        // One new commit: only its objects are sent.
        let (c3, objs3) = commit_with(b"three", Some(c2), "three\n");
        server.seed(objs3, "refs/heads/main", c3);
        let next = fetch(&server, "origin", "refs/heads/main", Some(c2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.tip, c3);
        assert_eq!(
            next.objects.len(),
            3,
            "blob, tree and commit of the new commit only"
        );
    });
}

#[test]
fn fetch_rejects_a_diverged_remote() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let (ours, _) = commit_with(b"ours", None, "ours\n");
        let (theirs, objs) = commit_with(b"theirs", None, "theirs\n");
        server.seed(objs, "refs/heads/main", theirs);
        let err = fetch(&server, "origin", "refs/heads/main", Some(ours))
            .await
            .unwrap_err();
        assert!(matches!(err, GitError::Rejected(_)), "{err}");
    });
}

#[test]
fn fetch_of_a_missing_ref_is_rejected() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let err = fetch(&server, "origin", "refs/heads/nope", None)
            .await
            .unwrap_err();
        assert!(matches!(err, GitError::Rejected(_)), "{err}");
    });
}

#[test]
fn unknown_remote_is_a_transport_error() {
    block_on(async {
        let server = MemoryGitServer::new("origin");
        let err = server
            .advertise("other", GitService::UploadPack)
            .await
            .unwrap_err();
        assert!(matches!(err, GitError::Transport(_)));
    });
}

#[test]
fn advertisement_round_trip_including_an_empty_repository() {
    let id = hash_object(ObjectKind::Commit, b"x");
    let body = encode_advertisement(
        GitService::UploadPack,
        &[("refs/heads/main".into(), id)],
        &["side-band-64k", "agent=git/2"],
    )
    .unwrap();
    let advert = parse_advertisement(&body, GitService::UploadPack).unwrap();
    assert_eq!(advert.find("refs/heads/main"), Some(id));
    assert!(advert.has_capability("side-band-64k"));
    assert!(advert.has_capability("agent"));
    assert!(!advert.has_capability("side"));

    let empty = encode_advertisement(GitService::ReceivePack, &[], &["report-status"]).unwrap();
    let advert = parse_advertisement(&empty, GitService::ReceivePack).unwrap();
    assert_eq!(advert.refs.len(), 0);
    assert!(advert.has_capability("report-status"));

    // The wrong service, and a non-Git response (for example an HTML login page).
    assert!(parse_advertisement(&body, GitService::ReceivePack).is_err());
    assert!(parse_advertisement(b"<html>sign in</html>", GitService::UploadPack).is_err());
}
