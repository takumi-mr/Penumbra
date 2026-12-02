//! VFS インメモリ `CoW` オーバーレイの純粋ロジックテスト（ADR-0028・Miri 検査対象）。
//! パス検証・3方向マージ・純粋遷移・自動リベース相当のリプレイ・Dual Projection 一致を検証する。

use penumbra_core::core_types::{DiffKind, StateDomain};
use penumbra_vfs::{
    LineMerger, SemanticMerger, VfsAction, VfsDomain, VfsEffect, VfsEffectResult, VfsState,
    content_hash, normalize_path,
};
use serde_json::json;
use std::collections::BTreeSet;

const BASE: &str = "line1\nline2\nline3\nline4\nline5\n";

fn apply(state: &VfsState, action: &VfsAction) -> Result<VfsState, String> {
    let computed = VfsDomain::compute(state);
    VfsDomain::check_guard(state, &computed, action)?;
    Ok(VfsDomain::transition(state, action).new_state)
}

fn write(path: &str, content: &str, base_hash: Option<String>) -> VfsAction {
    VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash,
    }
}

fn with_base_file() -> VfsState {
    apply(&VfsDomain::initial_state(), &write("src/a.txt", BASE, None)).expect("create")
}

#[test]
fn normalize_path_accepts_relative_and_rejects_traversal() {
    assert_eq!(normalize_path("src/main.rs").as_deref(), Ok("src/main.rs"));
    assert_eq!(normalize_path("README").as_deref(), Ok("README"));
    for bad in [
        "",
        "/etc/passwd",
        "../secret",
        "a/../b",
        "a/./b",
        "a//b",
        "a/",
        "a\\b",
        "C:/Windows",
        "c:x",
        "a\0b",
        "a\nb",
    ] {
        assert!(normalize_path(bad).is_err(), "must reject {bad:?}");
    }
    assert!(normalize_path("a/".repeat(40).trim_end_matches('/')).is_err());
    assert!(normalize_path(&"x".repeat(600)).is_err());
}

#[test]
fn line_merger_combines_disjoint_edits_and_reports_overlaps() {
    let ours = BASE.replace("line1", "LINE1-human");
    let theirs = BASE.replace("line5", "LINE5-ai");
    let merged = LineMerger
        .merge(BASE, &ours, &theirs)
        .expect("disjoint edits merge");
    assert_eq!(merged, "LINE1-human\nline2\nline3\nline4\nLINE5-ai\n");

    let ours = BASE.replace("line3", "human");
    let theirs = BASE.replace("line3", "ai");
    let conflict = LineMerger.merge(BASE, &ours, &theirs).expect_err("overlap");
    assert_eq!(conflict.merger, "line");
    assert!(conflict.conflicted_text.contains("<<<<<<<"));

    // 自明なケース
    assert_eq!(LineMerger.merge(BASE, BASE, "x").as_deref(), Ok("x"));
    assert_eq!(LineMerger.merge(BASE, "y", BASE).as_deref(), Ok("y"));
    assert_eq!(
        LineMerger.merge(BASE, "same", "same").as_deref(),
        Ok("same")
    );
}

#[test]
fn write_read_delete_follow_base_hash_rules() {
    let state = with_base_file();
    let hash = content_hash(BASE);
    assert_eq!(state.content("src/a.txt"), Some(BASE));

    // 既存ファイルの上書きには base_hash が必要
    assert!(apply(&state, &write("src/a.txt", "x", None)).is_err());
    // 未知の base_hash は拒否
    assert!(apply(&state, &write("src/a.txt", "x", Some("deadbeef".into()))).is_err());
    // 存在しないファイルへ base_hash 付き書き込みは拒否
    assert!(apply(&state, &write("src/b.txt", "x", Some(hash.clone()))).is_err());
    // 不正パスは拒否
    assert!(apply(&state, &write("../escape", "x", None)).is_err());

    let edited = apply(&state, &write("src/a.txt", "new\n", Some(hash.clone()))).expect("edit");
    assert_eq!(edited.content("src/a.txt"), Some("new\n"));
    // 元の内容は blob として残り、元の状態は不変（構造共有）
    assert_eq!(state.content("src/a.txt"), Some(BASE));

    let read = VfsDomain::transition(
        &edited,
        &VfsAction::ReadFile {
            path: "src/a.txt".into(),
        },
    );
    let read = read.read_result.expect("read result");
    assert_eq!(read["content"], "new\n");
    assert_eq!(read["hash"], content_hash("new\n"));

    // 古い hash での削除は拒否、現在の hash なら成功
    let stale_delete = VfsAction::DeleteFile {
        path: "src/a.txt".into(),
        base_hash: hash,
    };
    assert!(apply(&edited, &stale_delete).is_err());
    let deleted = apply(
        &edited,
        &VfsAction::DeleteFile {
            path: "src/a.txt".into(),
            base_hash: content_hash("new\n"),
        },
    )
    .expect("delete");
    assert!(deleted.content("src/a.txt").is_none());
}

#[test]
fn replay_on_advanced_main_merges_or_conflicts_like_auto_rebase() {
    let main = with_base_file();
    let base_hash = content_hash(BASE);
    let ai_edit = write(
        "src/a.txt",
        &BASE.replace("line5", "LINE5-ai"),
        Some(base_hash.clone()),
    );
    // AI の ShadowBranch
    let branch = apply(&main, &ai_edit).expect("ai edit");

    // 人間が Main の別の行を編集 -> リプレイは3方向マージで成功
    let main_human = apply(
        &main,
        &write(
            "src/a.txt",
            &BASE.replace("line1", "LINE1-human"),
            Some(base_hash.clone()),
        ),
    )
    .expect("human edit");
    let rebased = apply(&main_human, &ai_edit).expect("replay merges");
    assert_eq!(
        rebased.content("src/a.txt"),
        Some("LINE1-human\nline2\nline3\nline4\nLINE5-ai\n")
    );
    assert_eq!(
        branch.content("src/a.txt"),
        Some(BASE.replace("line5", "LINE5-ai").as_str())
    );

    // 人間が同じ行を編集 -> リプレイは guard 違反（競合）
    let main_conflict = apply(
        &main,
        &write(
            "src/a.txt",
            &BASE.replace("line5", "LINE5-human"),
            Some(base_hash),
        ),
    )
    .expect("human edit");
    let err = apply(&main_conflict, &ai_edit).expect_err("overlap must conflict");
    assert!(err.contains("merge conflict"), "{err}");
}

#[test]
fn disk_effects_are_pure_data_and_results_update_persisted_state() {
    let empty = VfsDomain::initial_state();
    let computed = VfsDomain::compute(&empty);
    assert!(!computed.mounted);
    // 未マウントでは commit 不可、相対パスの mount も不可
    assert!(VfsDomain::check_guard(&empty, &computed, &VfsAction::CommitToDisk {}).is_err());
    assert!(
        VfsDomain::check_guard(
            &empty,
            &computed,
            &VfsAction::Mount {
                root: "relative/dir".into()
            }
        )
        .is_err()
    );

    // Mount は Effect を返すだけで状態は変えない
    let root = std::env::temp_dir().to_string_lossy().to_string();
    let out = VfsDomain::transition(&empty, &VfsAction::Mount { root: root.clone() });
    assert_eq!(out.new_state, empty);
    assert_eq!(
        out.pending_effect,
        Some(VfsEffect::LoadFromDisk { root: root.clone() })
    );

    // 読み込み結果の反映
    let mounted = VfsDomain::apply_effect_result(
        &empty,
        VfsEffectResult::Loaded {
            root: root.clone(),
            files: vec![("a.txt".into(), "A".into()), ("b/c.txt".into(), "C".into())],
            skipped: vec!["bin.dat".into()],
        },
    );
    let mc = VfsDomain::compute(&mounted);
    assert!(mc.mounted);
    assert_eq!(mc.file_count, 2);
    assert_eq!(mc.total_bytes, 2);
    assert_eq!(mc.pending_disk_changes, 0);
    // 変更がなければ commit 不可、マウント済みで変更なしなら再マウント可
    assert!(VfsDomain::check_guard(&mounted, &mc, &VfsAction::CommitToDisk {}).is_err());

    // 編集・新規・削除 -> pending 3件、commit の Effect に正確に反映
    let mut changed = apply(&mounted, &write("a.txt", "A2", Some(content_hash("A")))).unwrap();
    changed = apply(&changed, &write("new.txt", "N", None)).unwrap();
    changed = apply(
        &changed,
        &VfsAction::DeleteFile {
            path: "b/c.txt".into(),
            base_hash: content_hash("C"),
        },
    )
    .unwrap();
    let cc = VfsDomain::compute(&changed);
    assert_eq!(cc.pending_disk_changes, 3);
    // 未保存の変更がある間は再マウントで上書きできない
    assert!(
        VfsDomain::check_guard(&changed, &cc, &VfsAction::Mount { root: root.clone() }).is_err()
    );

    let commit = VfsDomain::transition(&changed, &VfsAction::CommitToDisk {});
    let Some(VfsEffect::FlushToDisk {
        root: r,
        writes,
        deletes,
    }) = commit.pending_effect
    else {
        panic!("commit must emit FlushToDisk");
    };
    assert_eq!(r, root);
    assert_eq!(
        writes,
        vec![
            ("a.txt".to_string(), b"A2".to_vec()),
            ("new.txt".to_string(), b"N".to_vec())
        ]
    );
    assert_eq!(deletes, vec!["b/c.txt".to_string()]);

    let flushed = VfsDomain::apply_effect_result(
        &changed,
        VfsEffectResult::Flushed {
            written: writes
                .iter()
                .map(|(p, c)| (p.clone(), penumbra_vfs::blob_hash(c)))
                .collect(),
            deleted: deletes,
        },
    );
    assert_eq!(VfsDomain::compute(&flushed).pending_disk_changes, 0);
}

#[test]
fn diff_states_reports_added_modified_removed() {
    let base = with_base_file();
    let mut draft = apply(
        &base,
        &write("src/a.txt", "changed\n", Some(content_hash(BASE))),
    )
    .unwrap();
    draft = apply(&draft, &write("src/new.txt", "n", None)).unwrap();
    let diff = VfsDomain::diff_states(&base, &draft);
    let kinds: Vec<(String, DiffKind)> = diff
        .entries
        .iter()
        .map(|e| (e.path.clone(), e.kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("/vfs/files/src/a.txt".to_string(), DiffKind::Modified),
            ("/vfs/files/src/new.txt".to_string(), DiffKind::Added),
        ]
    );
    let removed = VfsDomain::diff_states(&draft, &base);
    assert!(
        removed
            .entries
            .iter()
            .any(|e| e.path == "/vfs/files/src/new.txt" && e.kind == DiffKind::Removed)
    );
}

#[test]
fn parse_mcp_call_maps_tools_and_rejects_unknown() {
    assert_eq!(
        VfsDomain::parse_mcp_call("vfs.write_file", json!({"path": "a", "content": "b"})),
        Ok(write("a", "b", None))
    );
    assert_eq!(
        VfsDomain::parse_mcp_call("vfs.list_files", serde_json::Value::Null),
        Ok(VfsAction::ListFiles {
            prefix: String::new()
        })
    );
    assert_eq!(
        VfsDomain::parse_mcp_call("vfs.commit_to_disk", json!({})),
        Ok(VfsAction::CommitToDisk {})
    );
    assert!(VfsDomain::parse_mcp_call("vfs.format_disk", json!({})).is_err());
    assert!(VfsDomain::parse_mcp_call("workspace.add_task", json!({})).is_err());
    assert!(VfsDomain::parse_mcp_call("vfs.write_file", json!({"path": "a"})).is_err());
    assert!(VfsDomain::parse_mcp_call("vfs.read_file", json!("a")).is_err());
}

#[test]
fn dual_projection_ui_and_mcp_agree_and_secure_chrome_is_last() {
    for state in [VfsDomain::initial_state(), with_base_file()] {
        let computed = VfsDomain::compute(&state);
        let mcp: BTreeSet<String> = VfsDomain::project_mcp_tools(&state, &computed)
            .into_iter()
            .filter(|t| t.guard_passed)
            .map(|t| t.name)
            .collect();
        let view = VfsDomain::project_view(&state, &computed, None, false);
        let ui: BTreeSet<String> = view.children[0]
            .children
            .iter()
            .filter(|n| n.enabled)
            .map(|n| n.id.trim_start_matches("btn:").to_string())
            .collect();
        assert_eq!(mcp, ui);
    }

    let state = with_base_file();
    let computed = VfsDomain::compute(&state);
    let view = VfsDomain::project_view(&state, &computed, Some((&state, &computed)), true);
    let last = view.children.last().expect("children");
    assert_eq!(last.layer_tag, 2);
    assert!(last.id.starts_with("kernel:"));
    assert_eq!(view.children[1].layer_tag, 1);
}

#[test]
fn gc_blobs_removes_unreachable_and_preserves_live() {
    // ファイルを作成 → 上書き → 削除の3ステップで孤立 blob を発生させる
    let mut state = VfsDomain::initial_state();

    // 1. a.txt を作成（blob: hash("original")）
    state = apply(&state, &write("a.txt", "original", None)).expect("write a");
    let hash_original = content_hash("original");

    // 2. a.txt を上書き（blob: hash("revised") が追加、hash("original") が孤立）
    state = apply(
        &state,
        &write("a.txt", "revised", Some(hash_original.clone())),
    )
    .expect("overwrite a");

    // この時点で blobs には "original" と "revised" が存在するが、
    // files は "revised" しか参照していないので "original" は孤立
    assert!(
        state.blobs.contains_key(&hash_original),
        "orphan exists before gc"
    );
    let computed = VfsDomain::compute(&state);
    assert_eq!(computed.unreachable_blob_count, 1);
    assert_eq!(computed.unreachable_blob_bytes, "original".len());

    // 3. GcBlobs アクション：guard が通り、孤立 blob が除去される
    let gc_action = VfsAction::GcBlobs {};
    VfsDomain::check_guard(&state, &computed, &gc_action).expect("guard passes when blobs exist");

    let out = VfsDomain::transition(&state, &gc_action);
    let result = out.read_result.expect("gc returns read_result");
    assert_eq!(result["collected_blobs"], 1);
    assert_eq!(result["freed_bytes"], "original".len() as u64);

    let after_gc = out.new_state;
    assert!(
        !after_gc.blobs.contains_key(&hash_original),
        "orphan blob removed"
    );
    assert_eq!(
        after_gc.content("a.txt"),
        Some("revised"),
        "live content preserved"
    );
    let after_computed = VfsDomain::compute(&after_gc);
    assert_eq!(after_computed.unreachable_blob_count, 0);
    assert_eq!(after_computed.unreachable_blob_bytes, 0);

    // 4. GcBlobs の guard は孤立がないと失敗する
    assert!(
        VfsDomain::check_guard(&after_gc, &after_computed, &gc_action).is_err(),
        "guard fails when no unreachable blobs"
    );
}

#[test]
fn gc_blobs_keeps_persisted_ancestor_hashes() {
    // persisted に残っているハッシュは GC で消してはならない（3方向マージの共通祖先として使う）
    let mut state = VfsDomain::initial_state();
    state = apply(&state, &write("a.txt", "v1", None)).expect("write v1");
    let hash_v1 = content_hash("v1");

    // mount ＆ 疑似 flush: persisted に hash_v1 を登録する
    // apply_effect_result で Flushed を適用すると persisted が更新される
    let flushed = VfsDomain::apply_effect_result(
        &state,
        VfsEffectResult::Flushed {
            written: vec![("a.txt".to_string(), hash_v1.clone())],
            deleted: vec![],
        },
    );
    assert_eq!(flushed.persisted.get("a.txt"), Some(&hash_v1));

    // 次に a.txt を上書きして persisted の v1 ハッシュを孤立させない状況を作る
    // persisted["a.txt"] == hash_v1 なので、blobs[hash_v1] はまだ必要
    let updated = apply(&flushed, &write("a.txt", "v2", Some(hash_v1.clone()))).expect("write v2");

    // 現時点: files["a.txt"] = hash_v2, persisted["a.txt"] = hash_v1
    // → hash_v1 は persisted から参照されているので GC してはならない
    let computed = VfsDomain::compute(&updated);
    assert_eq!(
        computed.unreachable_blob_count, 0,
        "persisted hash must not be treated as unreachable"
    );

    // GcBlobs の guard が孤立なしで失敗することを確認
    assert!(
        VfsDomain::check_guard(&updated, &computed, &VfsAction::GcBlobs {}).is_err(),
        "guard fails: nothing to collect"
    );
}

#[test]
fn apply_effect_result_auto_gcs_after_mount_replace() {
    // Mount（Loaded）後は旧 blob が自動 GC される
    let mut state = VfsDomain::initial_state();
    state = apply(&state, &write("old.txt", "OLD", None)).expect("write old");
    let hash_old = content_hash("OLD");
    assert!(state.blobs.contains_key(&hash_old));

    // Loaded で VFS を差し替え（old.txt は new.txt に置換）
    let mounted = VfsDomain::apply_effect_result(
        &state,
        VfsEffectResult::Loaded {
            root: "/mnt".to_string(),
            files: vec![("new.txt".into(), "NEW".into())],
            skipped: vec![],
        },
    );
    // 自動 GC により旧 blob は除去されているはず
    assert!(
        !mounted.blobs.contains_key(&hash_old),
        "old blob auto-GC'd after mount"
    );
    assert_eq!(mounted.content("new.txt"), Some("NEW"));
    let computed = VfsDomain::compute(&mounted);
    assert_eq!(computed.unreachable_blob_count, 0);
}

#[test]
fn parse_mcp_call_handles_gc_blobs() {
    assert_eq!(
        VfsDomain::parse_mcp_call("vfs.gc_blobs", serde_json::Value::Null),
        Ok(VfsAction::GcBlobs {})
    );
    assert_eq!(
        VfsDomain::parse_mcp_call("vfs.gc_blobs", serde_json::json!({})),
        Ok(VfsAction::GcBlobs {})
    );
}
