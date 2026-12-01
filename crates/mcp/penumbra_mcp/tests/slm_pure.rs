//! ローカル SLM オフロードルーターおよび構文・スキーマチェッカの純粋ロジックテスト（ADR-0075・Miri 検査対象）。

use penumbra_capability::env::Environment;
use penumbra_capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, SideEffectLevel,
};
use penumbra_mcp::{
    BuiltinSyntaxChecker, HARD_MAX_SLM_STEPS, RouteDecision, SlmOffloadPolicy, SlmOffloadRequest,
    SyntaxChecker, plan_offload, validate_tool_arguments,
};
use serde_json::json;
use std::collections::BTreeSet;

fn make_authority_and_parent(
    now_ms: u64,
    allowed_actions: &[&str],
    prefix: &str,
    max_side_effect: SideEffectLevel,
) -> (CapabilityAuthority, penumbra_capability::CapabilityToken) {
    let (env, _clock) = Environment::deterministic(42, now_ms);
    let authority = CapabilityAuthority::new("penumbra-kernel", [0x77u8; 32], env);
    let token = authority.mint(
        "cloud-planner",
        allowed_actions.iter().map(|s| (*s).to_string()).collect(),
        prefix,
        max_side_effect,
        now_ms + 120_000,
        25,
    );
    (authority, token)
}

#[test]
fn builtin_syntax_checker_validates_json_and_reports_line_column() {
    let checker = BuiltinSyntaxChecker;

    let ok = checker.check_syntax("config.json", r#"{"count": 3, "items": ["a", "b"]}"#);
    assert!(ok.valid);
    assert_eq!(ok.language, "json");
    assert_eq!(ok.diagnostics, Vec::new());

    let bad = checker.check_syntax("json", "{\n  \"count\": \n}");
    assert!(!bad.valid);
    assert_eq!(bad.language, "json");
    assert_eq!(bad.diagnostics.len(), 1);
    assert_eq!(bad.diagnostics[0].line, 3);
}

#[test]
fn builtin_syntax_checker_handles_comments_strings_lifetimes_and_delimiters() {
    let checker = BuiltinSyntaxChecker;

    // ネストされたブロックコメント・文字列内括弧・Rust ライフタイム `'a` を誤検知しないこと
    let valid_rust = r#"
        /* outer /* nested { [ ( */ still comment */
        // line comment with unmatched { ( [
        pub fn borrow<'a>(input: &'a str) -> &'a str {
            let escaped = "string with \{ and \" quotes ( [";
            let _ = escaped;
            input
        }
    "#;
    let ok = checker.check_syntax("src/lib.rs", valid_rust);
    assert!(ok.valid, "expected valid rust structure, got: {ok:?}");
    assert_eq!(ok.language, "rust");

    // 閉じ括弧の不一致
    let mismatch = "fn broken() {\n    let x = (1 + 2];\n}\n";
    let rep = checker.check_syntax("src/broken.rs", mismatch);
    assert!(!rep.valid);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.line == 2 && d.message.contains("mismatched closing delimiter ']'")),
        "{rep:?}"
    );

    // 未閉鎖の文字列リテラル
    let unterminated_str = "fn s() {\n    let a = \"hello;\n}\n";
    let rep = checker.check_syntax("src/str.rs", unterminated_str);
    assert!(!rep.valid);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.line == 2 && d.message.contains("unterminated string literal")),
        "{rep:?}"
    );

    // 未閉鎖のネストブロックコメント
    let unterminated_comment = "/* outer /* inner */ missing end";
    let rep = checker.check_syntax("shader.wgsl", unterminated_comment);
    assert!(!rep.valid);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.message.contains("unterminated block comment")),
        "{rep:?}"
    );
}

#[test]
fn tool_argument_schema_validator_catches_type_required_enum_and_bounds() {
    let schema = json!({
        "type": "object",
        "required": ["path", "limit"],
        "additionalProperties": false,
        "properties": {
            "path": { "type": "string", "maxLength": 10 },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
            "mode": { "type": "string", "enum": ["fast", "thorough"] },
            "tags": { "type": "array", "maxItems": 2, "items": { "type": "string" } }
        }
    });

    assert_eq!(
        validate_tool_arguments(
            &schema,
            &json!({ "path": "src/a.rs", "limit": 10, "mode": "fast", "tags": ["x"] })
        ),
        Vec::new()
    );

    let diags = validate_tool_arguments(
        &schema,
        &json!({
            "path": "path/way/too/long.rs",
            "mode": "invalid",
            "tags": ["a", "b", "c"],
            "extra": true
        }),
    );
    // missing 'limit', path maxLength, mode enum, tags maxItems, unknown 'extra'
    assert_eq!(diags.len(), 5, "{diags:?}");
}

#[test]
fn plan_offload_derives_cryptographically_attenuated_single_capability_token() {
    let now_ms = 1_700_000_000_000;
    let (authority, parent) =
        make_authority_and_parent(now_ms, &["*"], "/vfs", SideEffectLevel::Irreversible);
    let policy = SlmOffloadPolicy::default();

    let req = SlmOffloadRequest {
        goal: "Find functions referencing CapabilityToken".to_string(),
        allowed_tools: BTreeSet::from(["vfs.list_files".to_string(), "vfs.read_file".to_string()]),
        resource_prefix: Some("/vfs/files/src".to_string()),
        max_side_effect: SideEffectLevel::ReadOnly,
        max_steps: Some(5),
    };

    let RouteDecision::LocalSlm {
        attenuated_token,
        slm_subject,
        effective_max_steps,
    } = plan_offload("cloud-planner", &parent, &req, &policy, now_ms + 1_000)
    else {
        panic!("expected LocalSlm route decision");
    };

    assert_eq!(slm_subject, "local-slm:cloud-planner");
    assert_eq!(effective_max_steps, 5);

    // 1. 許可された ReadOnly ツール・狭いリソース配下は CapabilityAuthority::verify を通過する
    let grant = authority
        .verify(
            &attenuated_token,
            &CapabilityCheckRequest {
                caller_subject: &slm_subject,
                action: "vfs.read_file",
                resource: "/vfs/files/src/lib.rs",
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                used_budget: 0,
                now_ms: now_ms + 5_000,
            },
        )
        .expect("attenuated token must pass verification for allowed ReadOnly tool");
    assert_eq!(grant.max_effect_budget, 0);
    assert_eq!(grant.expires_at_ms, now_ms + 1_000 + policy.max_ttl_ms);

    // 2. 委譲外のツール（vfs.write_file）は暗号検証で拒否される
    let err = authority
        .verify(
            &attenuated_token,
            &CapabilityCheckRequest {
                caller_subject: &slm_subject,
                action: "vfs.write_file",
                resource: "/vfs/files/src/lib.rs",
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                used_budget: 0,
                now_ms: now_ms + 5_000,
            },
        )
        .expect_err("unpermitted action must be rejected");
    assert!(matches!(err, CapabilityError::ActionNotPermitted { .. }));

    // 3. 絞り込んだプレフィックス外（/vfs/files/secrets.txt）は拒否される
    let err = authority
        .verify(
            &attenuated_token,
            &CapabilityCheckRequest {
                caller_subject: &slm_subject,
                action: "vfs.read_file",
                resource: "/vfs/files/secrets.txt",
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                used_budget: 0,
                now_ms: now_ms + 5_000,
            },
        )
        .expect_err("out-of-prefix resource must be rejected");
    assert!(matches!(err, CapabilityError::ResourceOutOfScope { .. }));

    // 4. 親エージェントのサブジェクト名では使えない（BoundSubject で束縛済み）
    let err = authority
        .verify(
            &attenuated_token,
            &CapabilityCheckRequest {
                caller_subject: "cloud-planner",
                action: "vfs.read_file",
                resource: "/vfs/files/src/lib.rs",
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                used_budget: 0,
                now_ms: now_ms + 5_000,
            },
        )
        .expect_err("parent subject must not match bound SLM token");
    assert!(matches!(err, CapabilityError::SubjectMismatch { .. }));
}

#[test]
fn plan_offload_rejects_irreversible_wildcard_overbroad_and_unpermitted_scopes() {
    let now_ms = 1_700_000_000_000;
    let (_authority, parent) = make_authority_and_parent(
        now_ms,
        &["vfs.read_file", "vfs.list_files"],
        "/vfs/files",
        SideEffectLevel::Reversible,
    );
    let policy = SlmOffloadPolicy::default();

    // 1. 不可逆操作は常にエスカレーション
    let irrev = SlmOffloadRequest {
        goal: "commit to disk".to_string(),
        allowed_tools: BTreeSet::from(["vfs.read_file".to_string()]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::Irreversible,
        max_steps: None,
    };
    assert!(matches!(
        plan_offload("cloud-planner", &parent, &irrev, &policy, now_ms),
        RouteDecision::EscalateToCloud { ref reason } if reason.contains("irreversible")
    ));

    // 2. ワイルドカード '*' は拒否
    let wildcard = SlmOffloadRequest {
        goal: "explore all".to_string(),
        allowed_tools: BTreeSet::from(["*".to_string()]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::ReadOnly,
        max_steps: None,
    };
    assert!(matches!(
        plan_offload("cloud-planner", &parent, &wildcard, &policy, now_ms),
        RouteDecision::EscalateToCloud { ref reason } if reason.contains("wildcard")
    ));

    // 3. 単一 Capability ツール数上限（既定 2）を超える要求はエスカレーション
    let too_many = SlmOffloadRequest {
        goal: "multi-domain sprawl".to_string(),
        allowed_tools: BTreeSet::from([
            "a.one".to_string(),
            "a.two".to_string(),
            "b.three".to_string(),
        ]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::ReadOnly,
        max_steps: None,
    };
    assert!(matches!(
        plan_offload("cloud-planner", &parent, &too_many, &policy, now_ms),
        RouteDecision::EscalateToCloud { ref reason } if reason.contains("exceeding single-capability")
    ));

    // 4. 親トークンが持たないアクションへの委譲は Macaroon attenuate が拒否
    let unpermitted = SlmOffloadRequest {
        goal: "try delete".to_string(),
        allowed_tools: BTreeSet::from(["vfs.delete_file".to_string()]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::ReadOnly,
        max_steps: None,
    };
    assert!(matches!(
        plan_offload("cloud-planner", &parent, &unpermitted, &policy, now_ms),
        RouteDecision::EscalateToCloud { ref reason } if reason.contains("attenuation rejected")
    ));

    // 5. ステップ数 0 または上限超過は拒否、allow_reversible_drafts=true 時は Reversible のみ許可
    let mut draft_policy = SlmOffloadPolicy {
        max_steps: HARD_MAX_SLM_STEPS + 10, // HARD_MAX_SLM_STEPS にクランプされる
        allow_reversible_drafts: true,
        ..SlmOffloadPolicy::default()
    };
    let over_steps = SlmOffloadRequest {
        goal: "too long".to_string(),
        allowed_tools: BTreeSet::from(["vfs.read_file".to_string()]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::ReadOnly,
        max_steps: Some(HARD_MAX_SLM_STEPS + 1),
    };
    assert!(matches!(
        plan_offload("cloud-planner", &parent, &over_steps, &draft_policy, now_ms),
        RouteDecision::EscalateToCloud { .. }
    ));

    draft_policy.max_steps = 4;
    let rev_ok = SlmOffloadRequest {
        goal: "draft fix".to_string(),
        allowed_tools: BTreeSet::from(["vfs.read_file".to_string()]),
        resource_prefix: None,
        max_side_effect: SideEffectLevel::Reversible,
        max_steps: Some(3),
    };
    let RouteDecision::LocalSlm {
        attenuated_token, ..
    } = plan_offload("cloud-planner", &parent, &rev_ok, &draft_policy, now_ms)
    else {
        panic!("Reversible draft should be allowed when policy enables it");
    };
    assert_eq!(
        attenuated_token
            .effective_grant_unchecked()
            .max_effect_budget,
        3
    );
}
