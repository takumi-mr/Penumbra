//! 永続データ構造の Merkle ハッシュ差分検証（`feat/merkle-hlc-sync`、ADR-0062）。
//!
//! Main の各ドメイン状態を「キー付きの葉」の集合として投影し、その Merkle ルートを
//! 計算・検証する。シリアライズから外れたフィールド（VFS の blob など）も葉に含めることで、
//! `state_digest`（ADR-0044）では拾えなかった改ざんを検出できる。
//!
//! - [`MerkleIndex`] はキーで整列した葉から決定論的な SHA-256 二分木を組み、ルートを返す。
//! - [`MerkleIndex::diff`] は 2 つの索引の間で変わった葉だけを列挙する（差分検証）。
//! - [`MerkleProof`] は 1 葉の包含証明で、受信側は全文を再ハッシュせずに検証できる。

use crate::core_types::StateDomain;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 空の葉集合のルート（`SHA-256("penumbra:merkle:empty")`）。
pub fn empty_root() -> [u8; 32] {
    Sha256::digest(b"penumbra:merkle:empty").into()
}

/// 葉のハッシュ：キーと値ハッシュを区切り文字で連結して SHA-256 を取る。
fn hash_leaf(key: &str, value_hash: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hasher.update([0x00]);
    hasher.update(value_hash);
    hasher.finalize().into()
}

fn hash_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(left);
    hasher.update(right);
    hasher.finalize().into()
}

/// ソート済み葉から二分 Merkle 木のルートを計算する。奇数個のノードは複製して昇順に畳む。
fn root_of_sorted_leaf_hashes(level: &[[u8; 32]]) -> [u8; 32] {
    if level.is_empty() {
        return empty_root();
    }
    let mut level = level.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len() / 2 + 1);
        let mut i = 0;
        while i < level.len() {
            if i + 1 < level.len() {
                next.push(hash_pair(&level[i], &level[i + 1]));
                i += 2;
            } else {
                // 奇数末尾：自分を相手にして折り返す（決定論的）
                let h = level[i];
                next.push(hash_pair(&h, &h));
                i += 1;
            }
        }
        level = next;
    }
    level[0]
}

/// 状態の一部分を指す 1 葉。`key` はドメインが決める安定な識別子
/// （VFS では `vfs:file:<path>` など）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleLeaf {
    pub key: String,
    pub value_hash: [u8; 32],
}

impl MerkleLeaf {
    pub fn new(key: impl Into<String>, value_hash: [u8; 32]) -> Self {
        Self {
            key: key.into(),
            value_hash,
        }
    }

    /// バイト列から値ハッシュを作る葉。
    pub fn from_bytes(key: impl Into<String>, value: &[u8]) -> Self {
        Self::new(key, Sha256::digest(value).into())
    }
}

/// キーで整列した葉の集合と、その Merkle ルート。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleIndex {
    leaves: Vec<MerkleLeaf>,
    root: [u8; 32],
}

impl MerkleIndex {
    /// 葉の集合から索引を組み立てる。キーの整列と重複除去（後勝ち）を行い、ルートを計算する。
    pub fn build(mut leaves: Vec<MerkleLeaf>) -> Self {
        use std::collections::BTreeMap;
        // 同じキーの葉は後から来たものを採用する（後勝ち）
        let mut by_key: BTreeMap<String, [u8; 32]> = BTreeMap::new();
        for l in leaves.drain(..) {
            by_key.insert(l.key, l.value_hash);
        }
        let leaves: Vec<MerkleLeaf> = by_key
            .into_iter()
            .map(|(key, value_hash)| MerkleLeaf { key, value_hash })
            .collect();
        let hashes: Vec<[u8; 32]> = leaves
            .iter()
            .map(|l| hash_leaf(&l.key, &l.value_hash))
            .collect();
        let root = root_of_sorted_leaf_hashes(&hashes);
        Self { leaves, root }
    }

    /// 空の索引。
    pub fn empty() -> Self {
        Self::build(Vec::new())
    }

    pub fn root(&self) -> [u8; 32] {
        self.root
    }

    pub fn leaves(&self) -> &[MerkleLeaf] {
        &self.leaves
    }

    /// 指定キーの葉の包含証明。キーが無い場合は `None`。
    pub fn proof(&self, key: &str) -> Option<MerkleProof> {
        let idx = self.leaves.iter().position(|l| l.key == key)?;
        let leaf = &self.leaves[idx];
        let mut level: Vec<[u8; 32]> = self
            .leaves
            .iter()
            .map(|l| hash_leaf(&l.key, &l.value_hash))
            .collect();
        let mut cur = idx;
        let mut siblings = Vec::new();
        while level.len() > 1 {
            let (sibling_idx, sibling_is_right) = if cur % 2 == 0 {
                if cur + 1 < level.len() {
                    // 偶数位置：右隣が兄弟
                    (cur + 1, true)
                } else {
                    // 奇数末尾：自分が相手
                    (cur, false)
                }
            } else {
                // 奇数位置：左隣が兄弟（自分が右側）
                (cur - 1, false)
            };
            siblings.push(MerkleSibling {
                hash: level[sibling_idx],
                sibling_is_right,
            });
            let mut next = Vec::with_capacity(level.len() / 2 + 1);
            let mut i = 0;
            while i < level.len() {
                if i + 1 < level.len() {
                    next.push(hash_pair(&level[i], &level[i + 1]));
                    i += 2;
                } else {
                    let h = level[i];
                    next.push(hash_pair(&h, &h));
                    i += 1;
                }
            }
            cur /= 2;
            level = next;
        }
        Some(MerkleProof {
            key: leaf.key.clone(),
            value_hash: leaf.value_hash,
            siblings,
        })
    }

    /// 自分（`self`）と相手（`other`）の間で変わった葉を列挙する。
    ///
    /// - `changed`：どちらかにあり、値ハッシュが異なるか相手にのみ存在する葉（相手側の値）
    /// - `removed`：自分にのみ存在し、相手に無いキー
    ///
    /// これはレプリカの再同期（取りこぼし後の追いつき）で「転送すべき範囲」を決めるのに使う。
    pub fn diff(&self, other: &MerkleIndex) -> MerkleDiff {
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        let mut ai = 0usize;
        let mut bi = 0usize;
        let a = &self.leaves;
        let b = &other.leaves;
        while ai < a.len() && bi < b.len() {
            match a[ai].key.cmp(&b[bi].key) {
                std::cmp::Ordering::Equal => {
                    if a[ai].value_hash != b[bi].value_hash {
                        changed.push(b[bi].clone());
                    }
                    ai += 1;
                    bi += 1;
                }
                std::cmp::Ordering::Less => {
                    removed.push(a[ai].key.clone());
                    ai += 1;
                }
                std::cmp::Ordering::Greater => {
                    changed.push(b[bi].clone());
                    bi += 1;
                }
            }
        }
        while ai < a.len() {
            removed.push(a[ai].key.clone());
            ai += 1;
        }
        while bi < b.len() {
            changed.push(b[bi].clone());
            bi += 1;
        }
        MerkleDiff { changed, removed }
    }
}

/// 2 つの索引の差分。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleDiff {
    /// 値が変わった、または相手にのみ存在する葉（相手側の最新値）。
    pub changed: Vec<MerkleLeaf>,
    /// 自分にのみ存在し、相手には無いキー。
    pub removed: Vec<String>,
}

impl MerkleDiff {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }
}

/// 葉の包含証明の 1 段分：兄弟ノードのハッシュと、それが右側かどうか。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleSibling {
    pub hash: [u8; 32],
    pub sibling_is_right: bool,
}

/// 1 葉のルートに対する包含証明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleProof {
    pub key: String,
    pub value_hash: [u8; 32],
    pub siblings: Vec<MerkleSibling>,
}

impl MerkleProof {
    /// この証明がルートに到達するか検証する。
    pub fn verify(&self, root: &[u8; 32]) -> bool {
        let mut h = hash_leaf(&self.key, &self.value_hash);
        for sibling in &self.siblings {
            h = if sibling.sibling_is_right {
                hash_pair(&h, &sibling.hash)
            } else {
                hash_pair(&sibling.hash, &h)
            };
        }
        h == *root
    }
}

/// [`StateDomain::merkle_leaves`] の既定の実装：状態全体のシリアライズを 1 葉にする。
///
/// 純粋な一括シリアライズ（`state_digest` と同様）なので、シリアライズから外れた
/// フィールド（VFS の blob）はカバーされない。細かい葉を提供するドメインは
/// `merkle_leaves` を上書きする（ADR-0062）。
pub(crate) fn default_merkle_leaves<D: StateDomain + ?Sized>(state: &D::State) -> Vec<MerkleLeaf> {
    let bytes = serde_json::to_vec(state).unwrap_or_default();
    vec![MerkleLeaf::from_bytes(D::domain_name(), &bytes)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(key: &str, value: &str) -> MerkleLeaf {
        MerkleLeaf::from_bytes(key, value.as_bytes())
    }

    #[test]
    fn empty_index_has_deterministic_root() {
        let a = MerkleIndex::empty();
        let b = MerkleIndex::build(Vec::new());
        assert_eq!(a.root(), b.root());
        assert_eq!(a.root(), empty_root());
        assert_eq!(a.diff(&b).changed.len() + a.diff(&b).removed.len(), 0);
    }

    #[test]
    fn same_leaves_same_root_regardless_of_input_order() {
        let a = MerkleIndex::build(vec![leaf("b", "2"), leaf("a", "1")]);
        let b = MerkleIndex::build(vec![leaf("a", "1"), leaf("b", "2")]);
        assert_eq!(a.root(), b.root());
    }

    #[test]
    fn single_leaf_proof_verifies() {
        let idx = MerkleIndex::build(vec![leaf("a", "1")]);
        let proof = idx.proof("a").expect("leaf");
        assert!(proof.verify(&idx.root()));
    }

    #[test]
    fn proofs_verify_for_many_leaves() {
        let leaves: Vec<MerkleLeaf> = (0..17)
            .map(|i| leaf(&format!("k{i:03}"), &format!("v{i}")))
            .collect();
        let idx = MerkleIndex::build(leaves);
        for l in idx.leaves() {
            let proof = idx.proof(&l.key).expect("leaf");
            assert!(proof.verify(&idx.root()), "proof for {}", l.key);
            let mut bad = proof.clone();
            bad.value_hash = [0; 32];
            assert!(!bad.verify(&idx.root()), "tampered value for {}", l.key);
        }
    }

    #[test]
    fn diff_reports_only_changed_keys() {
        let a = MerkleIndex::build(vec![leaf("a", "1"), leaf("b", "2"), leaf("c", "3")]);
        let b = MerkleIndex::build(vec![leaf("a", "1"), leaf("b", "changed"), leaf("d", "4")]);
        let diff = a.diff(&b);
        let changed_keys: Vec<&str> = diff.changed.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(changed_keys, ["b", "d"]);
        assert_eq!(diff.removed, ["c"]);
        let none = a.diff(&a);
        assert_eq!(none.changed.len() + none.removed.len(), 0);
    }

    #[test]
    fn duplicate_keys_take_last_value() {
        let a = MerkleIndex::build(vec![leaf("a", "1")]);
        let b = MerkleIndex::build(vec![leaf("a", "1"), leaf("a", "2")]);
        assert_ne!(a.root(), b.root());
        assert_eq!(b.leaves().len(), 1);
    }
}
