//! 純粋 Rust コアロジック（Capability 検証の境界条件・HLC・ランタイムモデル・並列ヘルパー）の
//! 正常系／拒否系テスト。OS スレッドや JIT を使わないため Miri 実行対象に含める。

use penumbra_capability::env::{Environment, ManualClock, SeededEntropy};
use penumbra_capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
};
use penumbra_core::core_types::{
    DiffEntry, DiffKind, HlcTimestamp, Revision, StateDiff, StateDomain, TransitionOutput,
};
use penumbra_core::runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Origin, PendingEffect, ShadowBranch,
    Snapshot, StoreError,
};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_store::Envelope;
use penumbra_store::workers::{McpReadView, parallel_compute_3, parallel_map_slice};
use std::collections::BTreeSet;
use std::sync::Arc;

const FAR_FUTURE_MS: u64 = u64::MAX / 2;
/// 注入する現在時刻（ADR-0048）。
const NOW: u64 = 1_700_000_000_000;

fn actions(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn authority() -> CapabilityAuthority {
    CapabilityAuthority::new(
        "edge-kernel",
        [0x11u8; 32],
        Environment::deterministic(1, 1_700_000_000_000).0,
    )
}

fn base_request(subject: &str) -> CapabilityCheckRequest<'_> {
    CapabilityCheckRequest {
        caller_subject: subject,
        action: "workspace.add_task",
        resource: "/workspace/tasks/T-1",
        side_effect: SideEffectLevel::Reversible,
        cost: 1,
        used_budget: 0,
        now_ms: 1_000,
    }
}

// ---------------------------------------------------------------------------
// Capability: attenuation の単調縮小性
// ---------------------------------------------------------------------------

#[test]
fn attenuate_expiry_and_budget_only_narrow() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["workspace.add_task"]),
        "/workspace",
        SideEffectLevel::Reversible,
        10_000,
        5,
    );

    // 短縮は許可され、実効権限に反映される
    let shorter = token.attenuate(Caveat::ExpiresAtMs(5_000)).unwrap();
    assert_eq!(shorter.effective_grant_unchecked().expires_at_ms, 5_000);
    let req = CapabilityCheckRequest {
        now_ms: 6_000,
        ..base_request("agent")
    };
    assert!(matches!(
        auth.verify(&shorter, &req),
        Err(CapabilityError::Expired {
            expired_at_ms: 5_000,
            now_ms: 6_000
        })
    ));

    // 延長・予算増加は拒否
    assert!(matches!(
        token.attenuate(Caveat::ExpiresAtMs(20_000)),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
    assert!(matches!(
        token.attenuate(Caveat::MaxEffectBudget(6)),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
}

#[test]
fn attenuate_allowed_actions_intersects_and_rejects_widening() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["workspace.add_task", "workspace.toggle_task"]),
        "/workspace",
        SideEffectLevel::Reversible,
        FAR_FUTURE_MS,
        5,
    );

    // 部分集合への絞り込みは許可
    let narrowed = token
        .attenuate(Caveat::AllowedActions(actions(&["workspace.toggle_task"])))
        .unwrap();
    assert_eq!(
        narrowed.effective_grant_unchecked().allowed_actions,
        actions(&["workspace.toggle_task"])
    );
    assert!(matches!(
        auth.verify(&narrowed, &base_request("agent")),
        Err(CapabilityError::ActionNotPermitted { .. })
    ));

    // 未許可アクションの追加は拒否
    assert!(matches!(
        token.attenuate(Caveat::AllowedActions(actions(&[
            "workspace.publish_release"
        ]))),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
}

#[test]
fn wildcard_actions_are_replaced_by_attenuated_set() {
    let auth = authority();
    let token = auth.mint(
        "*",
        actions(&["*"]),
        "/",
        SideEffectLevel::Irreversible,
        FAR_FUTURE_MS,
        100,
    );
    // ワイルドカードは任意サブジェクト・任意アクションを許可
    assert!(auth.verify(&token, &base_request("anyone")).is_ok());

    // "*" から具体集合への縮小は許可され、"*" は消える
    let narrowed = token
        .attenuate(Caveat::AllowedActions(actions(&["workspace.add_task"])))
        .unwrap();
    let grant = narrowed.effective_grant_unchecked();
    assert_eq!(grant.allowed_actions, actions(&["workspace.add_task"]));
    assert!(narrowed.permits_tool("workspace.add_task", SideEffectLevel::Reversible, 0));
    assert!(!narrowed.permits_tool("workspace.set_lock", SideEffectLevel::Reversible, 0));
}

#[test]
fn incompatible_resource_prefix_caveat_degrades_to_unreachable_scope() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["workspace.add_task"]),
        "/workspace/tasks",
        SideEffectLevel::Reversible,
        FAR_FUTURE_MS,
        5,
    );
    // attenuate() は拒否するが、caveat を直接注入された場合でも実効スコープは到達不能へ縮退する
    assert!(
        token
            .attenuate(Caveat::ResourcePrefix("/other".to_string()))
            .is_err()
    );
    let mut injected = token.clone();
    injected
        .caveats
        .push(Caveat::ResourcePrefix("/other".to_string()));
    let grant = injected.effective_grant_unchecked();
    assert!(!"/workspace/tasks/T-1".starts_with(&grant.resource_prefix));
    assert!(!"/other/x".starts_with(&grant.resource_prefix));
    // 署名チェーンも不一致になるので verify は拒否
    assert_eq!(
        auth.verify(&injected, &base_request("agent")),
        Err(CapabilityError::InvalidSignature)
    );
}

#[test]
fn permits_tool_respects_expiry_side_effect_and_action() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["workspace.add_task"]),
        "/workspace",
        SideEffectLevel::Reversible,
        1_000,
        5,
    );
    assert!(token.permits_tool("workspace.add_task", SideEffectLevel::Reversible, 999));
    assert!(!token.permits_tool("workspace.add_task", SideEffectLevel::Reversible, 1_001));
    assert!(!token.permits_tool("workspace.add_task", SideEffectLevel::Irreversible, 0));
    assert!(!token.permits_tool("workspace.set_lock", SideEffectLevel::Reversible, 0));
}

// ---------------------------------------------------------------------------
// Capability: verify の拒否系
// ---------------------------------------------------------------------------

#[test]
fn verify_rejects_subject_mismatch_and_malformed_signatures() {
    let auth = authority();
    let token = auth.mint(
        "agent-a",
        actions(&["workspace.add_task"]),
        "/workspace",
        SideEffectLevel::Reversible,
        FAR_FUTURE_MS,
        5,
    );

    assert!(matches!(
        auth.verify(&token, &base_request("agent-b")),
        Err(CapabilityError::SubjectMismatch { expected, actual })
            if expected == "agent-a" && actual == "agent-b"
    ));

    // 16進として不正な署名
    let mut bad_hex = token.clone();
    bad_hex.signature = "zz-not-hex".to_string();
    assert_eq!(
        auth.verify(&bad_hex, &base_request("agent-a")),
        Err(CapabilityError::InvalidSignature)
    );
    assert_eq!(
        bad_hex.attenuate(Caveat::MaxEffectBudget(1)),
        Err(CapabilityError::InvalidSignature)
    );

    // 長さが異なる署名（定数時間比較の長さ不一致経路）
    let mut short_sig = token.clone();
    short_sig.signature = "abcd".to_string();
    assert_eq!(
        auth.verify(&short_sig, &base_request("agent-a")),
        Err(CapabilityError::InvalidSignature)
    );

    // 別の秘密鍵を持つオーソリティでは検証できない
    let other = CapabilityAuthority::new(
        "edge-kernel",
        [0x22u8; 32],
        Environment::deterministic(1, 1_700_000_000_000).0,
    );
    assert_eq!(
        other.verify(&token, &base_request("agent-a")),
        Err(CapabilityError::InvalidSignature)
    );
}

#[test]
fn read_only_requests_do_not_consume_budget() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["workspace.inspect_summary"]),
        "/workspace",
        SideEffectLevel::ReadOnly,
        FAR_FUTURE_MS,
        0,
    );
    let req = CapabilityCheckRequest {
        action: "workspace.inspect_summary",
        resource: "/workspace/summary",
        side_effect: SideEffectLevel::ReadOnly,
        cost: 10,
        used_budget: 10,
        ..base_request("agent")
    };
    assert!(auth.verify(&token, &req).is_ok());
}

#[test]
fn authority_debug_redacts_root_secret() {
    let rendered = format!("{:?}", authority());
    assert!(rendered.contains("edge-kernel"));
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("17")); // 0x11 = 17 がバイト列として漏れていない
}

#[test]
fn manifest_risk_score_covers_all_factors() {
    let mut manifest = CapabilityManifest {
        task_name: "t".to_string(),
        justification: "j".to_string(),
        requested_subject: "s".to_string(),
        requested_actions: actions(&["workspace.inspect_summary"]),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::ReadOnly,
        ttl_ms: 1,
        max_effect_budget: 1,
    };
    assert_eq!(manifest.risk_score(), 5);

    manifest.max_side_effect = SideEffectLevel::Reversible;
    assert_eq!(manifest.risk_score(), 25);

    manifest.max_side_effect = SideEffectLevel::Irreversible;
    manifest.requested_actions = actions(&["*"]);
    manifest.resource_prefix = "/".to_string();
    manifest.max_effect_budget = 21;
    // 65 + 25 + 10 + 10 = 110 -> 100 に飽和
    assert_eq!(manifest.risk_score(), 100);

    manifest.resource_prefix = String::new();
    manifest.requested_actions = actions(&["a"]);
    manifest.max_effect_budget = 20;
    assert_eq!(manifest.risk_score(), 75);
}

#[test]
fn side_effect_level_as_str() {
    assert_eq!(SideEffectLevel::ReadOnly.as_str(), "ReadOnly");
    assert_eq!(SideEffectLevel::Reversible.as_str(), "Reversible");
    assert_eq!(SideEffectLevel::Irreversible.as_str(), "Irreversible");
}

// ---------------------------------------------------------------------------
// HLC / Revision / StateDiff / TransitionOutput
// ---------------------------------------------------------------------------

#[test]
fn hlc_merge_handles_equal_and_remote_ahead_physical_clocks() {
    // ローカルとリモートが同じ未来時刻 -> logical は max + 1
    let mut local = HlcTimestamp {
        physical_ms: FAR_FUTURE_MS,
        logical: 3,
        node_id: 1,
    };
    let remote_same = HlcTimestamp {
        physical_ms: FAR_FUTURE_MS,
        logical: 7,
        node_id: 2,
    };
    let merged = local.merge(remote_same, NOW);
    assert_eq!(merged.physical_ms, FAR_FUTURE_MS);
    assert_eq!(merged.logical, 8);
    assert_eq!(merged.node_id, 1);

    // リモートだけが未来 -> リモートの物理時刻を採用し logical = remote + 1
    let mut behind = HlcTimestamp::new(1, NOW);
    let remote_ahead = HlcTimestamp {
        physical_ms: FAR_FUTURE_MS,
        logical: 4,
        node_id: 2,
    };
    let merged = behind.merge(remote_ahead, NOW);
    assert_eq!(merged.physical_ms, FAR_FUTURE_MS);
    assert_eq!(merged.logical, 5);
    assert!(merged > remote_ahead || merged.node_id != remote_ahead.node_id);

    // ローカルだけが未来 -> logical のみ前進
    let mut ahead = HlcTimestamp {
        physical_ms: FAR_FUTURE_MS,
        logical: 0,
        node_id: 1,
    };
    let merged = ahead.merge(HlcTimestamp::new(2, NOW), NOW);
    assert_eq!(merged.physical_ms, FAR_FUTURE_MS);
    assert_eq!(merged.logical, 1);

    // 双方とも過去 -> 現在時刻を採用し logical はリセット
    let mut stale = HlcTimestamp {
        physical_ms: 1,
        logical: 42,
        node_id: 1,
    };
    let merged = stale.merge(
        HlcTimestamp {
            physical_ms: 2,
            logical: 7,
            node_id: 2,
        },
        NOW,
    );
    assert_eq!(merged.physical_ms, NOW);
    assert_eq!(merged.logical, 0);
}

// ---------------------------------------------------------------------------
// demo_domain（リファレンスドメインの純粋関数）
// ---------------------------------------------------------------------------

#[test]
fn workspace_toggle_task_transition_and_guard() {
    let state = WorkspaceDomain::initial_state();
    let computed = WorkspaceDomain::compute(&state);

    let reopen = WorkspaceAction::ToggleTask {
        id: "T-1".to_string(),
        completed: false,
    };
    assert!(WorkspaceDomain::check_guard(&state, &computed, &reopen).is_ok());
    let next = WorkspaceDomain::transition(&state, &reopen).new_state;
    assert!(!next.tasks["T-1"].completed);
    let next_computed = WorkspaceDomain::compute(&next);
    assert_eq!(next_computed.completed_tasks, 0);
    assert_eq!(next_computed.high_priority_open, 1);
    assert!(!next_computed.can_publish_release);

    // 存在しないタスクへの遷移は状態を変えない（guard でも拒否される）
    let ghost = WorkspaceAction::ToggleTask {
        id: "T-ghost".to_string(),
        completed: true,
    };
    assert!(WorkspaceDomain::check_guard(&state, &computed, &ghost).is_err());
    assert_eq!(WorkspaceDomain::transition(&state, &ghost).new_state, state);

    // 優先度は 1..=5 にクランプされる
    let add = WorkspaceAction::AddTask {
        id: "T-9".to_string(),
        title: "clamp".to_string(),
        priority: 200,
    };
    let added = WorkspaceDomain::transition(&state, &add).new_state;
    assert_eq!(added.tasks["T-9"].priority, 5);
}

#[test]
fn workspace_diff_reports_lock_modified_and_removed_entries() {
    let base = WorkspaceDomain::initial_state();
    let mut draft = base.clone();
    draft.workspace_locked = true;
    draft.tasks.remove("T-1");
    let diff = WorkspaceDomain::diff_states(&base, &draft);
    let kinds: Vec<(String, DiffKind)> = diff
        .entries
        .iter()
        .map(|e| (e.path.clone(), e.kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("/workspace/lock".to_string(), DiffKind::Modified),
            ("/workspace/tasks/T-1".to_string(), DiffKind::Removed),
        ]
    );
    assert_eq!(diff.entries[0].before.as_deref(), Some("false"));
    assert_eq!(diff.entries[1].after, None);

    let mut modified = base.clone();
    modified.tasks["T-1"].completed = false;
    let diff = WorkspaceDomain::diff_states(&base, &modified);
    assert_eq!(diff.entries.len(), 1);
    assert_eq!(diff.entries[0].kind, DiffKind::Modified);
    assert!(
        diff.entries[0]
            .after
            .as_deref()
            .unwrap()
            .contains("done=false")
    );

    assert!(WorkspaceDomain::diff_states(&base, &base).is_empty());
}

#[test]
fn workspace_parse_mcp_call_accepts_valid_and_rejects_missing_fields() {
    use serde_json::json;
    let parse = WorkspaceDomain::parse_mcp_call;

    assert_eq!(
        parse("workspace.add_task", json!({ "id": "T-2", "title": "t" })).unwrap(),
        WorkspaceAction::AddTask {
            id: "T-2".to_string(),
            title: "t".to_string(),
            priority: 3,
        }
    );
    assert_eq!(
        parse(
            "workspace.add_task",
            json!({ "id": "T-2", "title": "t", "priority": 5 })
        )
        .unwrap(),
        WorkspaceAction::AddTask {
            id: "T-2".to_string(),
            title: "t".to_string(),
            priority: 5,
        }
    );
    assert_eq!(
        parse("workspace.set_lock", json!({ "locked": true })).unwrap(),
        WorkspaceAction::SetWorkspaceLock { locked: true }
    );
    assert_eq!(
        parse(
            "workspace.toggle_task",
            json!({ "id": "T-1", "completed": false })
        )
        .unwrap(),
        WorkspaceAction::ToggleTask {
            id: "T-1".to_string(),
            completed: false,
        }
    );

    for (tool, args, field) in [
        ("workspace.add_task", json!({ "title": "t" }), "id"),
        ("workspace.add_task", json!({ "id": "x" }), "title"),
        ("workspace.toggle_task", json!({ "completed": true }), "id"),
        ("workspace.toggle_task", json!({ "id": "x" }), "completed"),
        ("workspace.set_release_note", json!({}), "note"),
        ("workspace.set_lock", json!({ "locked": "yes" }), "locked"),
        (
            "workspace.publish_release",
            json!({ "target_endpoint": "e" }),
            "version",
        ),
        (
            "workspace.publish_release",
            json!({ "version": "1" }),
            "target_endpoint",
        ),
    ] {
        let err = parse(tool, args).unwrap_err();
        assert!(err.contains(field), "{tool}: {err}");
    }
}

#[test]
fn hlc_tick_saturates_logical_counter() {
    let mut clock = HlcTimestamp {
        physical_ms: FAR_FUTURE_MS,
        logical: u32::MAX,
        node_id: 9,
    };
    let ticked = clock.tick(NOW);
    assert_eq!(ticked.physical_ms, FAR_FUTURE_MS);
    assert_eq!(ticked.logical, u32::MAX);
}

#[test]
fn revision_diff_and_transition_output_basics() {
    assert_eq!(Revision::default().next(), Revision(1));

    let mut diff = StateDiff::default();
    assert!(diff.is_empty());
    diff.entries.push(DiffEntry {
        path: "/x".to_string(),
        kind: DiffKind::Added,
        before: None,
        after: Some("1".to_string()),
    });
    assert_eq!(diff.entries.len(), 1);

    let state = WorkspaceDomain::initial_state();
    let out = WorkspaceDomain::transition(
        &state,
        &WorkspaceAction::PublishRelease {
            version: "1.0".to_string(),
            target_endpoint: "https://e".to_string(),
        },
    );
    let cloned: TransitionOutput<WorkspaceDomain> = out.clone();
    assert_eq!(cloned.new_state, out.new_state);
    assert_eq!(cloned.pending_effect, out.pending_effect);
    assert!(cloned.read_result.is_none());
}

// ---------------------------------------------------------------------------
// ランタイムモデル（Snapshot / DispatchOutcome / Envelope）
// ---------------------------------------------------------------------------

/// 呼び出しごとに別のシードを持つ決定的な乱数源（同じテスト内で ID が衝突しないように）。
fn fresh_entropy() -> SeededEntropy {
    static NEXT_SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000);
    SeededEntropy::new(NEXT_SEED.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

fn shadow(status: BranchStatus, with_pending: bool) -> ShadowBranch<WorkspaceDomain> {
    let state = WorkspaceDomain::initial_state();
    let computed = WorkspaceDomain::compute(&state);
    let action = WorkspaceAction::PublishRelease {
        version: "9.9.9".to_string(),
        target_endpoint: "https://e".to_string(),
    };
    let pending = with_pending.then(|| PendingEffect {
        effect_id: EffectId::random(&fresh_entropy()),
        effect: WorkspaceDomain::transition(&state, &action)
            .pending_effect
            .expect("publish emits an effect"),
        trigger_action: action,
        risk_score: 85,
        summary: "publish".to_string(),
    });
    ShadowBranch {
        branch_id: BranchId::random(&fresh_entropy()),
        agent_id: "agent".to_string(),
        contributors: std::collections::BTreeSet::new(),
        base_revision: Revision(0),
        draft_state: state,
        draft_computed: computed,
        action_log: Vec::new(),
        pending_effect: pending,
        escalation: None,
        provenance: penumbra_core::history::Provenance::default(),
        diff: StateDiff::default(),
        status,
    }
}

fn snapshot_with(branches: Vec<ShadowBranch<WorkspaceDomain>>) -> Snapshot<WorkspaceDomain> {
    let state = WorkspaceDomain::initial_state();
    let computed = WorkspaceDomain::compute(&state);
    Snapshot {
        revision: Revision(3),
        hlc: HlcTimestamp {
            physical_ms: 0,
            logical: 0,
            node_id: 1,
        },
        main_state: state,
        main_computed: computed,
        shadow_branches: branches
            .into_iter()
            .map(|b| (b.branch_id, Box::new(b)))
            .collect(),
    }
}

#[test]
fn snapshot_primary_shadow_prefers_awaiting_approval() {
    let empty = snapshot_with(Vec::new());
    assert!(!empty.has_pending_approval());
    assert!(empty.primary_shadow().is_none());

    let active = shadow(BranchStatus::Active, false);
    let active_id = active.branch_id;
    let only_active = snapshot_with(vec![active.clone()]);
    assert!(!only_active.has_pending_approval());
    assert_eq!(only_active.primary_shadow().unwrap().branch_id, active_id);

    let awaiting = shadow(BranchStatus::AwaitingApproval, true);
    let awaiting_id = awaiting.branch_id;
    let rejected = shadow(BranchStatus::Rejected, false);
    let mixed = snapshot_with(vec![active, awaiting, rejected]);
    assert!(mixed.has_pending_approval());
    assert_eq!(mixed.primary_shadow().unwrap().branch_id, awaiting_id);

    // Clone は構造共有で同一内容を保持する
    let cloned = mixed.clone();
    assert_eq!(cloned.revision, mixed.revision);
    assert_eq!(cloned.shadow_branches.len(), 3);
    let cloned_branch = cloned.shadow_branches.get(&awaiting_id).unwrap();
    assert_eq!(
        cloned_branch.pending_effect.as_ref().unwrap().risk_score,
        85
    );

    // Conflicted のみなら primary は無し
    let conflicted = snapshot_with(vec![shadow(
        BranchStatus::Conflicted {
            reason: "x".to_string(),
        },
        false,
    )]);
    assert!(conflicted.primary_shadow().is_none());
}

#[test]
fn ids_come_from_the_injected_entropy() {
    // 同じ乱数源からは毎回違う ID、同じシードの乱数源は同じ列を返す（再現できる）
    let entropy = SeededEntropy::new(7);
    assert_ne!(BranchId::random(&entropy), BranchId::random(&entropy));
    assert_ne!(EffectId::random(&entropy), EffectId::random(&entropy));
    assert_eq!(
        BranchId::random(&SeededEntropy::new(7)),
        BranchId::random(&SeededEntropy::new(7))
    );
    // 生成した UUID は v4 として正しい
    assert_eq!(BranchId::random(&entropy).0.get_version_num(), 4);
}

#[test]
fn dispatch_outcome_clone_preserves_every_variant() {
    let branch_id = BranchId::random(&SeededEntropy::new(103));
    let effect_id = EffectId::random(&SeededEntropy::new(104));
    let variants: Vec<DispatchOutcome<WorkspaceDomain>> = vec![
        DispatchOutcome::ReadOnly {
            revision: Revision(1),
            value: serde_json::json!({"k": 1}),
        },
        DispatchOutcome::CommittedToMain {
            revision: Revision(2),
            dispatched_effect: Some(effect_id),
        },
        DispatchOutcome::IsolatedInShadow {
            branch_id,
            base_revision: Revision(3),
            diff: StateDiff::default(),
        },
        DispatchOutcome::AwaitingApproval {
            branch_id,
            effect_id: Some(effect_id),
            risk_score: 50,
            risk_factors: Vec::new(),
            summary: "s".to_string(),
            diff: StateDiff::default(),
            side_effect: SideEffectLevel::Irreversible,
        },
        DispatchOutcome::Approved {
            branch_id,
            revision: Revision(4),
            dispatched_effect: None,
        },
        DispatchOutcome::Rejected { branch_id },
        DispatchOutcome::EffectCancelled {
            effect_id,
            was_running: true,
        },
        DispatchOutcome::DomainMarker(std::marker::PhantomData),
    ];
    for v in &variants {
        let cloned = v.clone();
        assert_eq!(format!("{cloned:?}"), format!("{v:?}"));
        // DomainMarker 以外はシリアライズ結果も一致
        if !matches!(v, DispatchOutcome::DomainMarker(_)) {
            assert_eq!(
                serde_json::to_value(&cloned).unwrap(),
                serde_json::to_value(v).unwrap()
            );
        }
    }
}

#[test]
fn envelope_debug_never_exposes_reply_channels() {
    let auth = authority();
    let token = auth.mint(
        "agent",
        actions(&["*"]),
        "/",
        SideEffectLevel::ReadOnly,
        FAR_FUTURE_MS,
        0,
    );
    let branch_id = BranchId::random(&SeededEntropy::new(105));
    let effect_id = EffectId::random(&SeededEntropy::new(106));
    let (tx1, _rx1) = tokio::sync::oneshot::channel();
    let (tx2, _rx2) = tokio::sync::oneshot::channel();
    let (tx3, _rx3) = tokio::sync::oneshot::channel();
    let (tx4, _rx4) = tokio::sync::oneshot::channel();

    let envelopes: Vec<(Envelope<WorkspaceDomain>, &str)> = vec![
        (
            Envelope::DispatchAction {
                origin: Origin::Agent {
                    agent_id: "agent".to_string(),
                    token: Box::new(token),
                    branch_id: None,
                },
                action: WorkspaceAction::InspectSummary {},
                reply: tx1,
            },
            "DispatchAction",
        ),
        (
            Envelope::ApproveBranch {
                branch_id,
                expected_base_revision: Some(Revision(1)),
                proof: penumbra_core::ApprovalProof::Human {
                    user_id: "human".to_string(),
                    attestation: None,
                },
                reply: tx2,
            },
            "ApproveBranch",
        ),
        (
            Envelope::RejectBranch {
                user_id: "human".to_string(),
                branch_id,
                reply: tx3,
            },
            "RejectBranch",
        ),
        (
            Envelope::CancelEffect {
                effect_id,
                reply: tx4,
            },
            "CancelEffect",
        ),
        (
            Envelope::InternalEffectCompleted {
                effect_id,
                result: Err("boom".to_string()),
            },
            "InternalEffectCompleted",
        ),
        (Envelope::Shutdown, "Shutdown"),
    ];
    for (env, name) in &envelopes {
        let rendered = format!("{env:?}");
        assert!(rendered.starts_with(name), "{rendered}");
        assert!(!rendered.contains("reply"), "{rendered}");
    }
}

#[test]
fn store_error_messages_are_descriptive() {
    let bid = BranchId::random(&SeededEntropy::new(107));
    assert!(
        StoreError::from(CapabilityError::InvalidSignature)
            .to_string()
            .contains("capability verification failed")
    );
    assert!(StoreError::BranchFrozen(bid).to_string().contains("frozen"));
    assert!(
        StoreError::HumanApprovalRequired
            .to_string()
            .contains("Human")
    );
    assert!(StoreError::StoreClosed.to_string().contains("shut down"));
}

// ---------------------------------------------------------------------------
// workers
// ---------------------------------------------------------------------------

#[test]
fn parallel_helpers_return_results_in_order() {
    let (a, b, c) = parallel_compute_3(|| 1 + 1, || "two", || vec![3u8]);
    assert_eq!((a, b, c), (2, "two", vec![3u8]));

    let squares = parallel_map_slice(&[1u32, 2, 3, 4], |x| x * x);
    assert_eq!(squares, vec![1, 4, 9, 16]);

    let empty: Vec<u32> = parallel_map_slice(&[] as &[u32], |x| *x);
    assert_eq!(empty, Vec::<u32>::new());
}

#[test]
fn read_view_projects_from_requested_branch_or_main() {
    let mut locked_branch = shadow(BranchStatus::Active, false);
    locked_branch.draft_state.workspace_locked = true;
    locked_branch.draft_computed = WorkspaceDomain::compute(&locked_branch.draft_state);
    let bid = locked_branch.branch_id;

    let snap = snapshot_with(vec![locked_branch]);
    let view = McpReadView::new(
        Arc::new(arc_swap::ArcSwap::from_pointee(snap)),
        Arc::new(ManualClock::new(NOW)),
    );
    let view2 = view.clone();
    assert!(format!("{view2:?}").contains("workspace"));

    let guard_of = |tools: &[penumbra_core::McpToolSpec], name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.guard_passed)
    };

    // Main: 未ロックなので add_task は guard 通過
    let main_tools = view.all_mcp_tools(None);
    assert_eq!(guard_of(&main_tools, "workspace.add_task"), Some(true));
    // ShadowBranch: ロック済みなので add_task は guard 不通過（理由付き）
    let branch_tools = view.all_mcp_tools(Some(bid));
    assert_eq!(guard_of(&branch_tools, "workspace.add_task"), Some(false));
    assert!(
        branch_tools
            .iter()
            .find(|t| t.name == "workspace.add_task")
            .and_then(|t| t.guard_reason.clone())
            .is_some()
    );
    // 存在しないブランチ指定は Main にフォールバック
    let fallback = view.all_mcp_tools(Some(BranchId::random(&SeededEntropy::new(108))));
    assert_eq!(guard_of(&fallback, "workspace.add_task"), Some(true));

    // active_mcp_tools はトークン権限でもフィルタする
    let auth = authority();
    let read_only = auth.mint(
        "agent",
        actions(&["*"]),
        "/",
        SideEffectLevel::ReadOnly,
        FAR_FUTURE_MS,
        0,
    );
    let active: Vec<String> = view
        .active_mcp_tools(&read_only, None)
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(active, vec!["workspace.inspect_summary".to_string()]);
}

// ---------------------------------------------------------------------------
// マクロのコア型パス上書き（ADR-0032）
// 既定は `::penumbra_core` だが、`core` 引数で再エクスポート元（ここではテスト内の `core_facade` モジュール）を指定できる。
// ---------------------------------------------------------------------------

/// `core` 引数の上書き先として、コア型を再公開するだけの窓口モジュール。
mod core_facade {
    pub(crate) use penumbra_core::{McpToolSpec, SideEffectLevel, ViewNodeIr};
}

mod dual_core_override {
    use penumbra_capability::SideEffectLevel;
    use serde_json::json;

    #[derive(Debug, Clone)]
    pub(super) struct CounterState {
        pub(super) n: u32,
    }

    #[derive(Debug, Clone)]
    pub(super) struct CounterComputed;

    #[derive(Debug, Clone)]
    pub(super) enum CounterAction {
        Inc,
    }

    penumbra_ui_macros::define_dual_actions! {
        module: projection,
        core: crate::core_facade,
        state: CounterState,
        computed: CounterComputed,
        action: CounterAction,
        actions: {
            Inc {
                tool: "counter.inc",
                label: "Inc",
                description: "Increment the counter.",
                side_effect: SideEffectLevel::Reversible,
                guard: state.n < 3,
                guard_reason: "counter is at its maximum",
                schema: json!({ "type": "object" }),
            },
        }
    }
}

#[penumbra_ui_macros::ui_component(domain = "core_override", runtime = penumbra_store, core = crate::core_facade)]
mod core_override_component {
    use penumbra_capability::SideEffectLevel;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[state]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct ToggleState {
        pub(super) locked: bool,
    }

    #[computed]
    fn can_edit(state: &ToggleState) -> bool {
        !state.locked
    }

    #[actions]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) enum ToggleAction {
        #[action(
            tool = "toggle.flip",
            label = "Flip",
            description = "Flip the toggle.",
            side_effect = SideEffectLevel::Reversible,
            guard = computed.can_edit,
            guard_reason = "toggle is locked",
            schema = json!({ "type": "object" }),
        )]
        Flip,
    }
}

#[test]
fn macros_accept_core_path_override_and_keep_dual_projection_consistent() {
    use dual_core_override::{CounterAction, CounterComputed, CounterState, projection};

    for (n, expected) in [(0, true), (3, false)] {
        let state = CounterState { n };
        let tools: Vec<penumbra_core::McpToolSpec> =
            projection::project_mcp_tools(&state, &CounterComputed);
        let buttons: Vec<penumbra_core::ViewNodeIr> =
            projection::project_action_buttons(&state, &CounterComputed, 0);
        assert_eq!(tools[0].guard_passed, expected);
        assert_eq!(buttons[0].enabled, expected);
        assert_eq!(
            projection::check_guard(&state, &CounterComputed, &CounterAction::Inc).is_ok(),
            expected
        );
        if !expected {
            assert_eq!(
                tools[0].guard_reason.as_deref(),
                Some("counter is at its maximum")
            );
        }
    }

    for (locked, expected) in [(false, true), (true, false)] {
        let state = core_override_component::ToggleState { locked };
        let computed = core_override_component::evaluate_computed(&state);
        let tools = core_override_component::project_mcp_tools(&state, &computed);
        let view = core_override_component::project_view_tree(&state, &computed, 0, "Toggle", None);
        assert_eq!(tools[0].guard_passed, expected);
        assert_eq!(view.children[0].enabled, expected);
        assert_eq!(
            core_override_component::action_side_effect(
                &core_override_component::ToggleAction::Flip
            ),
            SideEffectLevel::Reversible
        );
    }
}
