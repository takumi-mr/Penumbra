//! A push and a fetch over a [`GitRemote`].
//!
//! The caller says what the remote's ref is expected to be. If the remote has moved, the push is
//! rejected rather than overwriting it (the same guarantee as `--force-with-lease`), and a fetch
//! that would not fast-forward the caller's history is rejected rather than merged.

use crate::object::{CommitData, ObjectId, ObjectKind, RawObject};
use crate::pack::{read_pack, write_pack};
use crate::protocol::{
    RefUpdate, check_report_status, encode_receive_pack_request, encode_upload_pack_request,
    parse_advertisement, parse_upload_pack_response,
};
use crate::remote::{GitRemote, GitService};
use crate::{GitError, Result};
use std::collections::HashMap;

/// What to push.
#[derive(Debug, Clone)]
pub struct PushRequest {
    /// The remote alias.
    pub remote: String,
    /// The full ref name, for example `refs/heads/main`.
    pub ref_name: String,
    /// The value the remote's ref must have now (`None` if it must not exist yet).
    pub expected: Option<ObjectId>,
    /// The commit the ref should point to afterwards.
    pub new_tip: ObjectId,
    /// Every object the remote lacks.
    pub objects: Vec<RawObject>,
}

/// Pushes `request.objects` and moves the remote ref to `request.new_tip`.
///
/// # Errors
/// - [`GitError::Rejected`] if the remote's ref is not what the caller expected, or the remote
///   refuses the update;
/// - [`GitError::Remote`] / [`GitError::Transport`] if the exchange fails.
pub async fn push(remote: &dyn GitRemote, request: PushRequest) -> Result<()> {
    let advert = parse_advertisement(
        &remote
            .advertise(&request.remote, GitService::ReceivePack)
            .await?,
        GitService::ReceivePack,
    )?;
    if !advert.has_capability("report-status") {
        return Err(GitError::Remote(
            "the remote does not report push results (no report-status)".into(),
        ));
    }
    let current = advert.find(&request.ref_name);
    if current != request.expected {
        return Err(GitError::Rejected(format!(
            "{} moved on the remote (expected {}, found {}); fetch it first",
            request.ref_name,
            describe(request.expected),
            describe(current),
        )));
    }
    let pack = write_pack(&request.objects)?;
    let update = RefUpdate {
        old: current.unwrap_or(ObjectId::ZERO),
        new: request.new_tip,
        name: request.ref_name.clone(),
    };
    let body = encode_receive_pack_request(&update, &pack)?;
    let response = remote
        .rpc(&request.remote, GitService::ReceivePack, body)
        .await?;
    check_report_status(&response, &request.ref_name)
}

fn describe(id: Option<ObjectId>) -> String {
    id.map_or_else(|| "no ref".to_string(), |id| id.to_hex()[..12].to_string())
}

/// What a fetch brought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// The remote ref's commit.
    pub tip: ObjectId,
    /// The objects of the pack, resolved (deltas applied).
    pub objects: Vec<RawObject>,
}

/// Fetches `ref_name` from `remote`.
///
/// `base` is the remote commit the caller already has (its history tip). Returns `None` when the
/// remote ref is still `base`.
///
/// # Errors
/// - [`GitError::Rejected`] if the remote has no such ref, or its history does not contain `base`
///   (it diverged, or was rewritten);
/// - [`GitError::Malformed`] if the pack is invalid or incomplete.
pub async fn fetch(
    remote: &dyn GitRemote,
    alias: &str,
    ref_name: &str,
    base: Option<ObjectId>,
) -> Result<Option<Fetched>> {
    let advert = parse_advertisement(
        &remote.advertise(alias, GitService::UploadPack).await?,
        GitService::UploadPack,
    )?;
    let tip = advert
        .find(ref_name)
        .ok_or_else(|| GitError::Rejected(format!("the remote has no {ref_name}")))?;
    if base == Some(tip) {
        return Ok(None);
    }
    let haves: Vec<ObjectId> = base.into_iter().collect();
    let request = encode_upload_pack_request(&tip, &haves)?;
    let response = remote.rpc(alias, GitService::UploadPack, request).await?;
    let pack = parse_upload_pack_response(&response)?;
    let objects = read_pack(&pack, &|_| None)?;
    check_history(&objects, tip, base)?;
    Ok(Some(Fetched { tip, objects }))
}

/// Checks that `tip` is a commit in `objects` whose history is complete back to `base`.
fn check_history(objects: &[RawObject], tip: ObjectId, base: Option<ObjectId>) -> Result<()> {
    let by_id: HashMap<ObjectId, &RawObject> = objects.iter().map(|o| (o.id(), o)).collect();
    let mut stack = vec![tip];
    let mut seen = std::collections::HashSet::new();
    let mut reached_base = base.is_none();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if Some(id) == base {
            reached_base = true;
            continue;
        }
        let object = by_id.get(&id).ok_or_else(|| {
            GitError::Rejected(format!(
                "commit {} is not in the pack; the remote history does not extend ours",
                &id.to_hex()[..12]
            ))
        })?;
        if object.kind != ObjectKind::Commit {
            return Err(GitError::Malformed(format!("{id} is not a commit")));
        }
        stack.extend(CommitData::parse(&object.data)?.parents);
    }
    if reached_base {
        Ok(())
    } else {
        Err(GitError::Rejected(
            "the remote history does not contain the commit we last fetched (it diverged)".into(),
        ))
    }
}
