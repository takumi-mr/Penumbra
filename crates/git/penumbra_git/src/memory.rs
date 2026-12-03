//! An in-memory Git server that speaks the Smart HTTP bodies, for tests.
//!
//! It implements [`GitRemote`] directly, so the client and the VFS can be tested against a real
//! protocol exchange (advertisement, pack parsing, connectivity checks) with no network.

use crate::object::{CommitData, ObjectId, ObjectKind, RawObject, parse_tree};
use crate::pack::{read_pack, write_pack};
use crate::protocol::{
    ReportStatus, encode_advertisement, encode_report_status, encode_upload_pack_response,
    parse_receive_pack_request, parse_upload_pack_request,
};
use crate::remote::{BoxFuture, GitRemote, GitService};
use crate::{GitError, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

#[derive(Debug, Default)]
struct Repo {
    objects: HashMap<ObjectId, RawObject>,
    refs: BTreeMap<String, ObjectId>,
}

/// A single in-memory repository, reachable under one alias.
#[derive(Debug)]
pub struct MemoryGitServer {
    alias: String,
    repo: Mutex<Repo>,
    reject_pushes: Mutex<Option<String>>,
}

impl MemoryGitServer {
    /// An empty repository reachable as `alias`.
    #[must_use]
    pub fn new(alias: &str) -> Self {
        Self {
            alias: alias.to_string(),
            repo: Mutex::new(Repo::default()),
            reject_pushes: Mutex::new(None),
        }
    }

    /// Stores `objects` and points `ref_name` at `tip` (a test fixture, not a protocol action).
    pub fn seed(&self, objects: Vec<RawObject>, ref_name: &str, tip: ObjectId) {
        let mut repo = self.repo.lock().expect("repo lock");
        for object in objects {
            repo.objects.insert(object.id(), object);
        }
        repo.refs.insert(ref_name.to_string(), tip);
    }

    /// The commit `ref_name` points to.
    #[must_use]
    pub fn ref_value(&self, ref_name: &str) -> Option<ObjectId> {
        self.repo
            .lock()
            .expect("repo lock")
            .refs
            .get(ref_name)
            .copied()
    }

    /// An object by id.
    #[must_use]
    pub fn object(&self, id: &ObjectId) -> Option<RawObject> {
        self.repo
            .lock()
            .expect("repo lock")
            .objects
            .get(id)
            .cloned()
    }

    /// The number of stored objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.repo.lock().expect("repo lock").objects.len()
    }

    /// Makes every later push fail with `reason` (a server-side hook rejection).
    pub fn reject_pushes_with(&self, reason: &str) {
        *self.reject_pushes.lock().expect("reject lock") = Some(reason.to_string());
    }

    fn check_alias(&self, remote: &str) -> Result<()> {
        if remote == self.alias {
            Ok(())
        } else {
            Err(GitError::Transport(format!("unknown remote '{remote}'")))
        }
    }

    fn advertise_now(&self, service: GitService) -> Result<Vec<u8>> {
        let repo = self.repo.lock().expect("repo lock");
        let refs: Vec<(String, ObjectId)> =
            repo.refs.iter().map(|(n, id)| (n.clone(), *id)).collect();
        let caps: &[&str] = match service {
            GitService::ReceivePack => &["report-status", "delete-refs", "ofs-delta"],
            GitService::UploadPack => &["side-band-64k", "ofs-delta", "no-progress"],
        };
        encode_advertisement(service, &refs, caps)
    }

    fn receive(&self, body: &[u8]) -> Result<Vec<u8>> {
        let request = parse_receive_pack_request(body)?;
        let mut status = ReportStatus {
            unpack_error: None,
            refs: Vec::new(),
        };
        let reject = self.reject_pushes.lock().expect("reject lock").clone();
        let mut repo = self.repo.lock().expect("repo lock");
        let incoming = match read_pack(&request.pack, &|id| repo.objects.get(id).cloned()) {
            Ok(objects) => objects,
            Err(e) => {
                status.unpack_error = Some(e.to_string());
                return encode_report_status(&status);
            }
        };
        let mut staged: HashMap<ObjectId, RawObject> = HashMap::new();
        for object in incoming {
            staged.insert(object.id(), object);
        }
        for update in &request.updates {
            let current = repo
                .refs
                .get(&update.name)
                .copied()
                .unwrap_or(ObjectId::ZERO);
            let outcome = if let Some(reason) = &reject {
                Err(format!("pre-receive hook declined: {reason}"))
            } else if current != update.old {
                Err("stale info".to_string())
            } else if !connected(&update.new, &staged, &repo.objects) {
                Err("missing necessary objects".to_string())
            } else {
                Ok(())
            };
            match outcome {
                Ok(()) => {
                    repo.refs.insert(update.name.clone(), update.new);
                    status.refs.push((update.name.clone(), None));
                }
                Err(e) => status.refs.push((update.name.clone(), Some(e))),
            }
        }
        if status.refs.iter().all(|(_, e)| e.is_none()) {
            repo.objects.extend(staged);
        }
        encode_report_status(&status)
    }

    fn upload(&self, body: &[u8]) -> Result<Vec<u8>> {
        let request = parse_upload_pack_request(body)?;
        let repo = self.repo.lock().expect("repo lock");
        let have_set = closure(&repo.objects, &request.haves);
        let want_set = closure(&repo.objects, &request.wants);
        let mut ids: Vec<ObjectId> = want_set.difference(&have_set).copied().collect();
        ids.sort();
        let objects: Vec<RawObject> = ids
            .iter()
            .filter_map(|id| repo.objects.get(id).cloned())
            .collect();
        encode_upload_pack_response(&write_pack(&objects)?)
    }
}

impl GitRemote for MemoryGitServer {
    fn advertise(&self, remote: &str, service: GitService) -> BoxFuture<'_, Result<Vec<u8>>> {
        let result = self
            .check_alias(remote)
            .and_then(|()| self.advertise_now(service));
        Box::pin(async move { result })
    }

    fn rpc(
        &self,
        remote: &str,
        service: GitService,
        body: Vec<u8>,
    ) -> BoxFuture<'_, Result<Vec<u8>>> {
        let result = self.check_alias(remote).and_then(|()| match service {
            GitService::ReceivePack => self.receive(&body),
            GitService::UploadPack => self.upload(&body),
        });
        Box::pin(async move { result })
    }
}

/// Every object reachable from `roots` (commits, their trees, blobs and parents).
fn closure(objects: &HashMap<ObjectId, RawObject>, roots: &[ObjectId]) -> HashSet<ObjectId> {
    let mut seen = HashSet::new();
    let mut stack: Vec<ObjectId> = roots.to_vec();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(object) = objects.get(&id) else {
            seen.remove(&id);
            continue;
        };
        match object.kind {
            ObjectKind::Commit => {
                if let Ok(commit) = CommitData::parse(&object.data) {
                    stack.push(commit.tree);
                    stack.extend(commit.parents);
                }
            }
            ObjectKind::Tree => {
                if let Ok(entries) = parse_tree(&object.data) {
                    stack.extend(
                        entries
                            .into_iter()
                            .filter(|e| e.mode != 0o160_000)
                            .map(|e| e.id),
                    );
                }
            }
            ObjectKind::Blob | ObjectKind::Tag => {}
        }
    }
    seen
}

/// Whether everything `tip` needs is present in `staged` or `stored`.
fn connected(
    tip: &ObjectId,
    staged: &HashMap<ObjectId, RawObject>,
    stored: &HashMap<ObjectId, RawObject>,
) -> bool {
    let mut all = stored.clone();
    all.extend(staged.iter().map(|(k, v)| (*k, v.clone())));
    let mut seen = HashSet::new();
    let mut stack = vec![*tip];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(object) = all.get(&id) else {
            return false;
        };
        match object.kind {
            ObjectKind::Commit => {
                let Ok(commit) = CommitData::parse(&object.data) else {
                    return false;
                };
                stack.push(commit.tree);
                stack.extend(commit.parents);
            }
            ObjectKind::Tree => {
                let Ok(entries) = parse_tree(&object.data) else {
                    return false;
                };
                stack.extend(
                    entries
                        .into_iter()
                        .filter(|e| e.mode != 0o160_000)
                        .map(|e| e.id),
                );
            }
            ObjectKind::Blob | ObjectKind::Tag => {}
        }
    }
    true
}
