//! Penumbra の Object-Capability 層（ADR-0001）。
//!
//! HMAC-SHA256 チェーン署名による `CapabilityToken`（Macaroon）、単調縮小委譲、
//! 副作用レベル `SideEffectLevel`、事前宣言型 `CapabilityManifest` を提供する。
//! 不可逆操作の承認に対するハードウェア署名の検証は `attestation`（ADR-0041）。
//! 非同期ランタイム・I/O・描画系に依存しない（ADR-0030）。

pub mod attestation;
pub mod env;
pub mod storage;

use crate::env::Environment;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use thiserror::Error;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// 特権承認アクション：`ShadowBranch` の承認。ワイルドカード `"*"` からは絶対に付与されない（ADR-0061）。
pub const ACTION_APPROVE_BRANCH: &str = "approve_branch";
/// 特権承認アクション：`ShadowBranch` の却下。ワイルドカード `"*"` からは絶対に付与されない（ADR-0061）。
pub const ACTION_REJECT_BRANCH: &str = "reject_branch";

/// 与えられたアクション名がブランチ承認／却下の特権アクションかどうかを返す。
#[must_use]
pub fn is_approval_action(action: &str) -> bool {
    matches!(action, ACTION_APPROVE_BRANCH | ACTION_REJECT_BRANCH)
}

fn action_set_permits(allowed: &BTreeSet<String>, action: &str) -> bool {
    if is_approval_action(action) {
        allowed.contains(action)
    } else {
        allowed.contains("*") || allowed.contains(action)
    }
}

/// すべての操作（MCP Tool / RPC / UI Action）に付与される副作用の3段階分類。
/// 順序は権限の厳しさ（ReadOnly < Reversible < Irreversible）に対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SideEffectLevel {
    /// 状態やリソースの純粋な参照。ロックフリー経路で即座に実行される。
    ReadOnly = 0,
    /// ロールバック可能な状態変更。ShadowBranch へ隔離適用される。
    Reversible = 1,
    /// 外部への不可逆な影響。ShadowBranch を凍結し、承認ゲートを起動する。
    Irreversible = 2,
}

impl SideEffectLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            SideEffectLevel::ReadOnly => "ReadOnly",
            SideEffectLevel::Reversible => "Reversible",
            SideEffectLevel::Irreversible => "Irreversible",
        }
    }
}

/// Macaroon 方式でトークンに追記される縮小制約（Caveat）。
/// 権限を狭める方向にのみ作用する（単調縮小性）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Caveat {
    /// 許可する副作用レベルの上限をさらに制限する。
    MaxSideEffect(SideEffectLevel),
    /// 許可アクション集合をさらに絞り込む（積集合）。
    AllowedActions(BTreeSet<String>),
    /// 対象リソースのプレフィックスをさらに狭いパスへ限定する。
    ResourcePrefix(String),
    /// 有効期限（UNIX epoch ms）をより早い時刻へ短縮する。
    ExpiresAtMs(u64),
    /// 副作用操作（Reversible / Irreversible）の総予算上限をさらに引き下げる。
    MaxEffectBudget(u32),
    /// 委譲先のサブエージェントIDを束縛する。
    BoundSubject(String),
    /// 承認者が承認可能な動的リスクスコアの上限（0〜100）をさらに引き下げる。
    MaxRiskScore(u8),
    /// 承認を許可する状態ドメイン名（`StateDomain::domain_name()`）の集合をさらに絞り込む。
    AllowedDomains(BTreeSet<String>),
}

/// 暗号署名チェーン（Macaroon 構造）を持つ Object-Capability トークン。
/// ルート秘密鍵を持たない保持者でも、`attenuate` により権限を縮小した派生トークンを発行できる。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityToken {
    pub id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub allowed_actions: BTreeSet<String>,
    pub resource_prefix: String,
    pub max_side_effect: SideEffectLevel,
    pub max_effect_budget: u32,
    pub caveats: Vec<Caveat>,
    /// 16進エンコードされた HMAC-SHA256 チェーンタグ。
    pub signature: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CapabilityError {
    #[error("invalid capability signature (forged or tampered token)")]
    InvalidSignature,
    #[error("capability token expired at {expired_at_ms}ms (now: {now_ms}ms)")]
    Expired { expired_at_ms: u64, now_ms: u64 },
    #[error("action '{action}' is not permitted by capability token")]
    ActionNotPermitted { action: String },
    #[error("resource '{resource}' is outside permitted prefix '{prefix}'")]
    ResourceOutOfScope { resource: String, prefix: String },
    #[error("side effect level {requested:?} exceeds permitted maximum {max:?}")]
    SideEffectExceeded {
        requested: SideEffectLevel,
        max: SideEffectLevel,
    },
    #[error("effect budget exceeded (used: {used}, cost: {cost}, limit: {limit})")]
    BudgetExceeded { used: u32, cost: u32, limit: u32 },
    #[error("subject mismatch: expected '{expected}', got '{actual}'")]
    SubjectMismatch { expected: String, actual: String },
    #[error("domain '{domain}' is not permitted by capability token")]
    DomainNotPermitted { domain: String },
    #[error("risk score {score} exceeds permitted maximum {max}")]
    RiskScoreExceeded { score: u8, max: u8 },
    #[error("invalid attenuation: {0}")]
    InvalidAttenuation(String),
}

/// 検証対象となる操作リクエストのメタ情報。
#[derive(Debug, Clone)]
pub struct CapabilityCheckRequest<'a> {
    pub caller_subject: &'a str,
    pub action: &'a str,
    pub resource: &'a str,
    pub side_effect: SideEffectLevel,
    pub cost: u32,
    pub used_budget: u32,
    pub now_ms: u64,
}

/// 全 Caveat 適用後の実効権限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGrant {
    pub token_id: Uuid,
    pub subject: String,
    pub expires_at_ms: u64,
    pub allowed_actions: BTreeSet<String>,
    pub resource_prefix: String,
    pub max_side_effect: SideEffectLevel,
    pub max_effect_budget: u32,
    pub max_risk_score: u8,
    pub allowed_domains: Option<BTreeSet<String>>,
}

impl CapabilityToken {
    /// 保持者がルート秘密鍵なしで権限を縮小した派生トークンを作成する（Attenuation）。
    /// 元の権限より広い制約を指定した場合はエラーを返す。
    pub fn attenuate(&self, caveat: Caveat) -> Result<Self, CapabilityError> {
        let current = self.effective_grant_unchecked();
        match &caveat {
            Caveat::MaxSideEffect(level) => {
                if *level > current.max_side_effect {
                    return Err(CapabilityError::InvalidAttenuation(format!(
                        "cannot widen side effect from {:?} to {:?}",
                        current.max_side_effect, level
                    )));
                }
            }
            Caveat::ExpiresAtMs(exp) => {
                if *exp > current.expires_at_ms {
                    return Err(CapabilityError::InvalidAttenuation(format!(
                        "cannot extend expiry from {} to {}",
                        current.expires_at_ms, exp
                    )));
                }
            }
            Caveat::MaxEffectBudget(budget) => {
                if *budget > current.max_effect_budget {
                    return Err(CapabilityError::InvalidAttenuation(format!(
                        "cannot increase effect budget from {} to {}",
                        current.max_effect_budget, budget
                    )));
                }
            }
            Caveat::ResourcePrefix(prefix) => {
                if !prefix.starts_with(&current.resource_prefix) {
                    return Err(CapabilityError::InvalidAttenuation(format!(
                        "resource prefix '{}' is not contained within '{}'",
                        prefix, current.resource_prefix
                    )));
                }
            }
            Caveat::AllowedActions(actions) => {
                for a in actions {
                    if a == "*" {
                        if !current.allowed_actions.contains("*") {
                            return Err(CapabilityError::InvalidAttenuation(
                                "cannot introduce wildcard action '*'".to_string(),
                            ));
                        }
                    } else if !action_set_permits(&current.allowed_actions, a) {
                        return Err(CapabilityError::InvalidAttenuation(format!(
                            "cannot add unpermitted action '{a}'"
                        )));
                    }
                }
            }
            Caveat::BoundSubject(_) => {}
            Caveat::MaxRiskScore(score) => {
                if *score > current.max_risk_score {
                    return Err(CapabilityError::InvalidAttenuation(format!(
                        "cannot widen max risk score from {} to {}",
                        current.max_risk_score, score
                    )));
                }
            }
            Caveat::AllowedDomains(domains) => {
                if domains.is_empty() {
                    return Err(CapabilityError::InvalidAttenuation(
                        "allowed_domains caveat must not be empty".to_string(),
                    ));
                }
                if let Some(cur) = &current.allowed_domains {
                    if !domains.is_subset(cur) {
                        return Err(CapabilityError::InvalidAttenuation(
                            "cannot add unpermitted domain in attenuation".to_string(),
                        ));
                    }
                }
            }
        }

        let prev_sig =
            hex::decode(&self.signature).map_err(|_| CapabilityError::InvalidSignature)?;
        let next_sig = chain_caveat_mac(&prev_sig, &caveat);

        let mut derived = self.clone();
        derived.caveats.push(caveat);
        derived.signature = hex::encode(next_sig);
        Ok(derived)
    }

    /// 署名検証なしで現在の実効権限を計算する（内部・ツールフィルタリング用）。
    pub fn effective_grant_unchecked(&self) -> EffectiveGrant {
        let mut grant = EffectiveGrant {
            token_id: self.id,
            subject: self.subject.clone(),
            expires_at_ms: self.expires_at_ms,
            allowed_actions: self.allowed_actions.clone(),
            resource_prefix: self.resource_prefix.clone(),
            max_side_effect: self.max_side_effect,
            max_effect_budget: self.max_effect_budget,
            max_risk_score: 100,
            allowed_domains: None,
        };

        for caveat in &self.caveats {
            match caveat {
                Caveat::MaxSideEffect(lvl) => {
                    grant.max_side_effect = grant.max_side_effect.min(*lvl);
                }
                Caveat::AllowedActions(actions) => {
                    grant.allowed_actions = actions
                        .iter()
                        .filter(|a| {
                            if a.as_str() == "*" {
                                grant.allowed_actions.contains("*")
                            } else {
                                action_set_permits(&grant.allowed_actions, a)
                            }
                        })
                        .cloned()
                        .collect();
                }
                Caveat::ResourcePrefix(prefix) => {
                    if prefix.starts_with(&grant.resource_prefix) {
                        grant.resource_prefix.clone_from(prefix);
                    } else {
                        // 互換性のないプレフィックスは実質アクセス不能へ縮退
                        grant.resource_prefix = "\0__UNREACHABLE__".to_string();
                    }
                }
                Caveat::ExpiresAtMs(exp) => {
                    grant.expires_at_ms = grant.expires_at_ms.min(*exp);
                }
                Caveat::MaxEffectBudget(budget) => {
                    grant.max_effect_budget = grant.max_effect_budget.min(*budget);
                }
                Caveat::BoundSubject(subj) => {
                    grant.subject.clone_from(subj);
                }
                Caveat::MaxRiskScore(score) => {
                    grant.max_risk_score = grant.max_risk_score.min(*score);
                }
                Caveat::AllowedDomains(domains) => {
                    grant.allowed_domains = Some(match &grant.allowed_domains {
                        None => domains.clone(),
                        Some(cur) => cur.intersection(domains).cloned().collect(),
                    });
                }
            }
        }
        grant
    }

    /// 秘密情報（署名・HMAC）を除いたスコープ定義の SHA-256 ダイジェストを返す。
    #[must_use]
    pub fn scope_digest(&self) -> [u8; 32] {
        let scope = serde_json::json!({
            "allowed_actions": self.allowed_actions,
            "resource_prefix": self.resource_prefix,
            "max_side_effect": self.max_side_effect,
            "max_effect_budget": self.max_effect_budget,
            "expires_at_ms": self.expires_at_ms,
            "caveats": self.caveats,
        });
        Sha256::digest(scope.to_string().as_bytes()).into()
    }

    /// 指定アクション・副作用レベルがこのトークンの実効権限に含まれるか簡易チェックする。
    /// 実際の実行前には必ず `CapabilityAuthority::verify` で暗号検証を行うこと。
    pub fn permits_tool(&self, action: &str, side_effect: SideEffectLevel, now_ms: u64) -> bool {
        let grant = self.effective_grant_unchecked();
        if now_ms > grant.expires_at_ms {
            return false;
        }
        if side_effect > grant.max_side_effect {
            return false;
        }
        action_set_permits(&grant.allowed_actions, action)
    }
}

/// タスク開始時にAIが提示し、人間が一括承認するための事前宣言型マニフェスト。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityManifest {
    pub task_name: String,
    pub justification: String,
    pub requested_subject: String,
    pub requested_actions: BTreeSet<String>,
    pub resource_prefix: String,
    pub max_side_effect: SideEffectLevel,
    pub ttl_ms: u64,
    pub max_effect_budget: u32,
}

impl CapabilityManifest {
    /// マニフェストの潜在リスクスコア（0〜100）を算出する。
    pub fn risk_score(&self) -> u8 {
        let mut score: u16 = match self.max_side_effect {
            SideEffectLevel::ReadOnly => 5,
            SideEffectLevel::Reversible => 25,
            SideEffectLevel::Irreversible => 65,
        };
        if self.requested_actions.contains("*") {
            score += 25;
        }
        if self.resource_prefix.is_empty() || self.resource_prefix == "/" {
            score += 10;
        }
        if self.max_effect_budget > 20 {
            score += 10;
        }
        if self.requested_actions.iter().any(|a| is_approval_action(a)) {
            score += 20;
        }
        score.min(100) as u8
    }
}

/// カーネル / OSコアランタイム側の信頼起点（Root of Trust）。
/// トークンの発行と暗号検証を担当する。
#[derive(Clone)]
pub struct CapabilityAuthority {
    issuer: String,
    root_secret: [u8; 32],
    /// 発行時刻・トークン ID に使う時計と乱数源（ADR-0048）。
    env: Environment,
}

impl std::fmt::Debug for CapabilityAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilityAuthority")
            .field("issuer", &self.issuer)
            .field("root_secret", &"<redacted>")
            // 環境（乱数源の状態など）は出力しない
            .finish_non_exhaustive()
    }
}

impl CapabilityAuthority {
    pub fn new(issuer: impl Into<String>, root_secret: [u8; 32], env: Environment) -> Self {
        Self {
            issuer: issuer.into(),
            root_secret,
            env,
        }
    }

    /// `env` の乱数源から 256 ビットのルートシークレットを作り、新しいオーソリティを生成する。
    pub fn new_ephemeral(issuer: impl Into<String>, env: Environment) -> Self {
        let mut secret = [0u8; 32];
        env.entropy.fill(&mut secret);
        Self::new(issuer, secret, env)
    }

    /// このオーソリティの時計と乱数源。ストアなど同じ信頼の起点を共有する層が使う。
    #[must_use]
    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// マニフェストを承認し、署名済みルート `CapabilityToken` を発行する。
    pub fn approve_manifest(&self, manifest: &CapabilityManifest) -> CapabilityToken {
        let now_ms = self.env.now_ms();
        self.mint(
            manifest.requested_subject.clone(),
            manifest.requested_actions.clone(),
            manifest.resource_prefix.clone(),
            manifest.max_side_effect,
            now_ms.saturating_add(manifest.ttl_ms),
            manifest.max_effect_budget,
        )
    }

    /// 新規のルート `CapabilityToken` を発行する。
    pub fn mint(
        &self,
        subject: impl Into<String>,
        allowed_actions: BTreeSet<String>,
        resource_prefix: impl Into<String>,
        max_side_effect: SideEffectLevel,
        expires_at_ms: u64,
        max_effect_budget: u32,
    ) -> CapabilityToken {
        let now_ms = self.env.now_ms();
        let mut token = CapabilityToken {
            id: self.env.random_uuid(),
            issuer: self.issuer.clone(),
            subject: subject.into(),
            issued_at_ms: now_ms,
            expires_at_ms,
            allowed_actions,
            resource_prefix: resource_prefix.into(),
            max_side_effect,
            max_effect_budget,
            caveats: Vec::new(),
            signature: String::new(),
        };
        let base_mac = compute_base_mac(&self.root_secret, &token);
        token.signature = hex::encode(base_mac);
        token
    }

    /// トークンの暗号署名チェーンとリクエストの適合性を厳格に検証する。
    pub fn verify(
        &self,
        token: &CapabilityToken,
        req: &CapabilityCheckRequest<'_>,
    ) -> Result<EffectiveGrant, CapabilityError> {
        // 1. HMAC-SHA256 チェーンの再計算と定数時間検証
        let mut mac_bytes = compute_base_mac(&self.root_secret, token);
        for caveat in &token.caveats {
            mac_bytes = chain_caveat_mac(&mac_bytes, caveat);
        }
        let provided =
            hex::decode(&token.signature).map_err(|_| CapabilityError::InvalidSignature)?;
        if !constant_time_eq(&mac_bytes, &provided) {
            return Err(CapabilityError::InvalidSignature);
        }

        // 2. 実効権限の算出
        let grant = token.effective_grant_unchecked();

        // 3. 発行先サブジェクト一致確認
        if grant.subject != req.caller_subject && grant.subject != "*" {
            return Err(CapabilityError::SubjectMismatch {
                expected: grant.subject,
                actual: req.caller_subject.to_string(),
            });
        }

        // 4. 有効期限検証
        if req.now_ms > grant.expires_at_ms {
            return Err(CapabilityError::Expired {
                expired_at_ms: grant.expires_at_ms,
                now_ms: req.now_ms,
            });
        }

        // 5. 許可アクション検証
        if !action_set_permits(&grant.allowed_actions, req.action) {
            return Err(CapabilityError::ActionNotPermitted {
                action: req.action.to_string(),
            });
        }

        // 6. 対象リソーススコープ検証
        if !req.resource.starts_with(&grant.resource_prefix) {
            return Err(CapabilityError::ResourceOutOfScope {
                resource: req.resource.to_string(),
                prefix: grant.resource_prefix,
            });
        }

        // 7. 副作用レベル上限検証
        if req.side_effect > grant.max_side_effect {
            return Err(CapabilityError::SideEffectExceeded {
                requested: req.side_effect,
                max: grant.max_side_effect,
            });
        }

        // 8. 副作用予算検証
        if req.side_effect != SideEffectLevel::ReadOnly
            && req.used_budget.saturating_add(req.cost) > grant.max_effect_budget
        {
            return Err(CapabilityError::BudgetExceeded {
                used: req.used_budget,
                cost: req.cost,
                limit: grant.max_effect_budget,
            });
        }

        Ok(grant)
    }
}

fn compute_base_mac(secret: &[u8; 32], token: &CapabilityToken) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(token.id.as_bytes());
    mac.update(b"|");
    mac.update(token.issuer.as_bytes());
    mac.update(b"|");
    mac.update(token.subject.as_bytes());
    mac.update(b"|");
    mac.update(&token.issued_at_ms.to_be_bytes());
    mac.update(&token.expires_at_ms.to_be_bytes());
    mac.update(b"|");
    for act in &token.allowed_actions {
        mac.update(act.as_bytes());
        mac.update(b",");
    }
    mac.update(b"|");
    mac.update(token.resource_prefix.as_bytes());
    mac.update(b"|");
    mac.update(&[token.max_side_effect as u8]);
    mac.update(&token.max_effect_budget.to_be_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn chain_caveat_mac(prev_mac: &[u8], caveat: &Caveat) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(prev_mac).expect("HMAC accepts any key size");
    let serialized = serde_json::to_vec(caveat).expect("Caveat serialization cannot fail");
    mac.update(b"caveat:");
    mac.update(&serialized);
    mac.finalize().into_bytes().to_vec()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
