//! Tree-sitter による AST 意味単位マージ（ADR-0058）のテスト。
//! Tree-sitter の C ライブラリを呼ぶため Miri では実行しない。

use penumbra_core::core_types::StateDomain;
use penumbra_vfs::{
    AstLanguage, AstMerger, LineMerger, SemanticMerger, VfsAction, VfsDomain, VfsState,
    content_hash, merge_ast, merger_for,
};

const BASE: &str = "\
use std::fmt;

/// 足し算。
fn add(a: i32, b: i32) -> i32 {
    a + b
}

fn sub(a: i32, b: i32) -> i32 {
    a - b
}

struct Point {
    x: i32,
    y: i32,
}

impl Point {
    fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}
";

fn ast(ancestor: &str, ours: &str, theirs: &str) -> Result<String, String> {
    AstMerger::new(AstLanguage::Rust)
        .merge(ancestor, ours, theirs)
        .map_err(|c| c.conflicted_text)
}

fn line_conflicts(ancestor: &str, ours: &str, theirs: &str) -> bool {
    LineMerger.merge(ancestor, ours, theirs).is_err()
}

/// 結果が構文として正しい Rust であること。
fn assert_parses(source: &str) {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("grammar");
    let tree = parser.parse(source, None).expect("parse");
    assert!(
        !tree.root_node().has_error(),
        "merged code must parse:\n{source}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn functions_added_at_the_same_place_merge_without_conflict() {
    let ours = format!("{BASE}\nfn mul(a: i32, b: i32) -> i32 {{\n    a * b\n}}\n");
    let theirs = format!("{BASE}\nfn div(a: i32, b: i32) -> i32 {{\n    a / b\n}}\n");
    assert!(
        line_conflicts(BASE, &ours, &theirs),
        "the line merger conflicts here"
    );

    let merged = ast(BASE, &ours, &theirs).expect("AST merge");
    assert_parses(&merged);
    let (mul, div) = (
        merged.find("fn mul").expect("mul"),
        merged.find("fn div").expect("div"),
    );
    assert!(mul < div, "ours first, then theirs:\n{merged}");
    assert!(merged.starts_with(BASE));
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn methods_added_to_the_same_impl_merge_recursively() {
    let ours = BASE.replace(
        "        Self { x, y }\n    }\n}\n",
        "        Self { x, y }\n    }\n\n    fn origin() -> Self {\n        Self::new(0, 0)\n    }\n}\n",
    );
    let theirs = BASE.replace(
        "        Self { x, y }\n    }\n}\n",
        "        Self { x, y }\n    }\n\n    fn sum(&self) -> i32 {\n        self.x + self.y\n    }\n}\n",
    );
    assert!(line_conflicts(BASE, &ours, &theirs));

    let merged = ast(BASE, &ours, &theirs).expect("AST merge");
    assert_parses(&merged);
    assert!(merged.contains("fn origin() -> Self"), "{merged}");
    assert!(merged.contains("fn sum(&self) -> i32"), "{merged}");
    // 両方のメソッドは同じ impl の中にある
    assert_eq!(merged.matches("impl Point").count(), 1, "{merged}");
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn edits_to_different_items_merge() {
    let ours = BASE.replace("    a + b\n", "    a.wrapping_add(b)\n");
    let theirs = BASE.replace("    a - b\n", "    a.wrapping_sub(b)\n");
    let merged = ast(BASE, &ours, &theirs).expect("AST merge");
    assert_parses(&merged);
    assert!(merged.contains("a.wrapping_add(b)") && merged.contains("a.wrapping_sub(b)"));
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn attributes_and_doc_comments_stay_with_their_item() {
    let ours = BASE.replace("fn sub(", "#[inline]\nfn sub(");
    let theirs = format!("{BASE}\nfn neg(a: i32) -> i32 {{\n    -a\n}}\n");
    let merged = ast(BASE, &ours, &theirs).expect("AST merge");
    assert_parses(&merged);
    assert!(merged.contains("#[inline]\nfn sub("), "{merged}");
    assert!(merged.contains("/// 足し算。\nfn add("), "{merged}");
    assert!(merged.contains("fn neg("));
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn conflicting_edits_to_the_same_function_still_conflict() {
    let ours = BASE.replace("    a + b\n", "    a + b + 1\n");
    let theirs = BASE.replace("    a + b\n", "    a + b + 2\n");
    let conflict = AstMerger::new(AstLanguage::Rust)
        .merge(BASE, &ours, &theirs)
        .expect_err("same lines changed differently");
    assert_eq!(conflict.merger, "ast:rust");
    assert!(conflict.conflicted_text.contains("<<<<<<<"));
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn deletions_merge_only_when_the_other_side_left_the_item_alone() {
    // theirs が変えていない sub を ours が消す → 消える
    let ours = BASE.replace("fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n\n", "");
    let theirs = BASE.replace("    a + b\n", "    b + a\n");
    let merged = merge_ast(AstLanguage::Rust, BASE, &ours, &theirs).expect("merge");
    assert!(!merged.contains("fn sub"), "{merged}");
    assert!(merged.contains("b + a"));

    // ours が消し、theirs が変えた → 単位としては競合（ファイル全体の行マージに任せる）
    let theirs_edit_sub = BASE.replace("    a - b\n", "    a.wrapping_sub(b)\n");
    assert_eq!(
        merge_ast(AstLanguage::Rust, BASE, &ours, &theirs_edit_sub),
        None
    );
    // theirs 側が消して ours が変えた場合も同じ
    assert_eq!(
        merge_ast(AstLanguage::Rust, BASE, &theirs_edit_sub, &ours),
        None
    );
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn the_same_item_added_on_both_sides_is_kept_once_or_conflicts() {
    let added = format!("{BASE}\nfn twice(a: i32) -> i32 {{\n    a * 2\n}}\n");
    let merged = merge_ast(AstLanguage::Rust, BASE, &added, &added).expect("identical");
    assert_eq!(merged.matches("fn twice").count(), 1);

    let other = format!("{BASE}\nfn twice(a: i32) -> i32 {{\n    a + a\n}}\n");
    assert_eq!(merge_ast(AstLanguage::Rust, BASE, &added, &other), None);
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn a_reordering_on_one_side_is_kept_with_the_other_sides_edits() {
    // theirs は sub を add の前へ移し、ours は add の中身を変える
    let theirs = BASE.replace(
        "/// 足し算。\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n\n/// 足し算。\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    );
    assert_ne!(theirs, BASE);
    let ours = BASE.replace("    a + b\n", "    a.checked_add(b).unwrap_or(0)\n");
    let merged = merge_ast(AstLanguage::Rust, BASE, &ours, &theirs).expect("merge");
    assert_parses(&merged);
    assert!(merged.find("fn sub").expect("sub") < merged.find("fn add").expect("add"));
    assert!(merged.contains("checked_add"), "{merged}");

    // 両方が別々に並べ替えたら競合
    let ours_reordered = BASE.replace(
        "struct Point {\n    x: i32,\n    y: i32,\n}\n\nimpl Point {",
        "impl Point {",
    ) + "\nstruct Point {\n    x: i32,\n    y: i32,\n}\n";
    assert_eq!(
        merge_ast(AstLanguage::Rust, BASE, &ours_reordered, &theirs),
        None
    );
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn files_with_syntax_errors_fall_back_to_the_line_merger() {
    let ours = BASE.replace("    a + b\n", "    a + b +\n");
    let theirs = BASE.replace("    a - b\n", "    a.wrapping_sub(b)\n");
    assert_eq!(merge_ast(AstLanguage::Rust, BASE, &ours, &theirs), None);
    // 行単位でマージできる編集なら、その結果になる
    assert_eq!(
        ast(BASE, &ours, &theirs).expect("line fallback"),
        LineMerger.merge(BASE, &ours, &theirs).expect("line merge")
    );
}

#[test]
fn only_rust_sources_use_the_ast_merger() {
    assert_eq!(merger_for("src/lib.rs").name(), "ast:rust");
    assert_eq!(merger_for("crates/x/src/main.rs").name(), "ast:rust");
    assert_eq!(merger_for("README.md").name(), "line");
    assert_eq!(merger_for("notes.rs.txt").name(), "line");
    assert_eq!(merger_for("Makefile").name(), "line");
    assert_eq!(AstLanguage::for_path(".rs"), None);
    assert_eq!(AstLanguage::for_path("dir/.rs"), None);
}

#[test]
#[cfg_attr(miri, ignore = "calls the Tree-sitter C library")]
fn an_ai_edit_rebased_onto_a_human_edit_merges_by_item() {
    // VFS の書き込み：AI は BASE を見て関数を足し、その間に人間も別の関数を足した
    let write = |state: &VfsState, content: &str, base_hash: Option<String>| {
        let action = VfsAction::WriteFile {
            path: "src/lib.rs".to_string(),
            content: content.to_string(),
            base_hash,
        };
        VfsDomain::check_guard(state, &VfsDomain::compute(state), &action)
            .map(|()| VfsDomain::transition(state, &action).new_state)
    };
    let state = write(&VfsDomain::initial_state(), BASE, None).expect("create");
    let human = format!("{BASE}\nfn mul(a: i32, b: i32) -> i32 {{\n    a * b\n}}\n");
    let state = write(&state, &human, Some(content_hash(BASE))).expect("human edit");

    let ai = format!("{BASE}\nfn div(a: i32, b: i32) -> i32 {{\n    a / b\n}}\n");
    let state = write(&state, &ai, Some(content_hash(BASE))).expect("the AI edit merges");
    let merged = state.content("src/lib.rs").expect("file");
    assert!(
        merged.contains("fn mul") && merged.contains("fn div"),
        "{merged}"
    );
    assert_parses(merged);
}
