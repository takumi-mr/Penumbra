//! Tree-sitter による複数言語・入れ子ブロック対応の AST 意味単位3方向マージ（ADR-0058 / ADR-0077）。
//!
//! 行単位マージは、離れた意味単位への編集でも同じ挿入位置（ファイル末尾・impl 末尾・テーブル末尾・
//! JSON オブジェクト末尾・Markdown セクション末尾・関数末尾）や隣接する `let` 文で競合する。
//! ここでは構文木からファイルを「意味単位」へ分割し、コンテナの内部へ再帰的に降りて統合する。
//!
//! - **Rust (`.rs`)**: トップレベル項目、`impl` / `trait` / `mod` のメンバ、`struct` フィールド、
//!   `enum` バリアント、および **`fn` ブロック内の文（`let` 束縛・代入・呼び出し・末尾返り値式）** を再帰統合。
//! - **TOML (`.toml`)**: トップレベル `pair`、`[table]`、`[[table_array]]` と各テーブル内部の `pair` を再帰統合。
//! - **JSON (`.json`)**: ルートおよび入れ子の `object` プロパティ（`pair`）を再帰統合し、カンマ区切りを正規化。
//! - **Markdown (`.md`, `.markdown`)**: 見出し階層の `section` と箇条書き `list` を再帰統合。
//!
//! 入力のいずれかに構文エラーがある、構造マージが競合する、または組み立て直した結果が
//! 再パース（JSON の場合は `serde_json` 検証も含む）を通らない場合は、ファイル全体の行単位マージへ戻す。

use crate::merge::{LineMerger, MergeConflict, SemanticMerger};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser, Tree};

/// AST 意味単位マージが対応している言語。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstLanguage {
    Rust,
    Toml,
    Json,
    Markdown,
}

/// コンテナ内部で単位同士を連結する際の区切り規約。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeparatorPolicy {
    /// そのまま連結する（Rust のアイテムや文など、単位自身が終端トークンや改行を持つ場合）。
    Plain,
    /// 直前の単位が `\n` で終わっていない場合に改行を補う（末尾改行なし TOML / Markdown 行追加対策）。
    EnsureNewlineBetween,
    /// JSON オブジェクトの `pair` 並び：先頭要素の先頭 `,` を除去し、2 番目以降の要素に `,` を保証する。
    JsonObjectCommas,
}

/// 再帰マージ可能な入れ子コンテナのバイト範囲。
#[derive(Debug, Clone, Copy)]
struct ContainerSpan<'a> {
    node: Node<'a>,
    inner_start: usize,
    inner_end: usize,
    separator: SeparatorPolicy,
}

impl AstLanguage {
    /// パスの拡張子から言語を決める（純粋関数・Miri 検査対象）。
    #[must_use]
    pub fn for_path(path: &str) -> Option<Self> {
        let (_, ext) = path
            .rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty() && !stem.ends_with('/'))?;
        if ext.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if ext.eq_ignore_ascii_case("toml") {
            Some(Self::Toml)
        } else if ext.eq_ignore_ascii_case("json") {
            Some(Self::Json)
        } else if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
            Some(Self::Markdown)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn merger_name(self) -> &'static str {
        match self {
            Self::Rust => "ast:rust",
            Self::Toml => "ast:toml",
            Self::Json => "ast:json",
            Self::Markdown => "ast:markdown",
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::Json => tree_sitter_json::LANGUAGE.into(),
            Self::Markdown => tree_sitter_md::LANGUAGE.into(),
        }
    }

    /// トップレベル分割時の区切り規約。
    fn root_separator(self) -> SeparatorPolicy {
        match self {
            Self::Rust | Self::Json => SeparatorPolicy::Plain,
            Self::Toml | Self::Markdown => SeparatorPolicy::EnsureNewlineBetween,
        }
    }

    /// 単位にする（名前で対応付ける）ノードの種類と鍵を返す。`None` は次の単位の前置きに含める。
    fn unit_key(
        self,
        parent_kind: &str,
        node: Node<'_>,
        is_last_named: bool,
        source: &str,
    ) -> Option<String> {
        match self {
            Self::Rust => rust_unit_key(parent_kind, node, is_last_named, source),
            Self::Toml => toml_unit_key(node, source),
            Self::Json => json_unit_key(parent_kind, node, source),
            Self::Markdown => Some(markdown_unit_key(node, source)),
        }
    }

    /// 中身を再帰的にマージできる入れ子コンテナの範囲を返す。
    fn container_span<'a>(self, node: Node<'a>, source: &str) -> Option<ContainerSpan<'a>> {
        match self {
            Self::Rust => rust_container_span(node),
            Self::Toml => toml_container_span(node, source),
            Self::Json => json_container_span(node),
            Self::Markdown => markdown_container_span(node),
        }
    }
}

/// 空白を 1 つにまとめる（鍵の比較用）。
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ── Rust ──────────────────────────────────────────────────────────────────────

fn rust_unit_key(
    parent_kind: &str,
    node: Node<'_>,
    is_last_named: bool,
    source: &str,
) -> Option<String> {
    let field = |name: &str| {
        node.child_by_field_name(name)
            .map(|n| normalize(&source[n.byte_range()]))
    };
    let kind = node.kind();
    if matches!(
        kind,
        "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item"
    ) {
        return None;
    }

    // 関数ブロック内の文・末尾返り値式
    if parent_kind == "block" {
        match kind {
            "let_declaration" => {
                return Some(format!("let {}", field("pattern").unwrap_or_default()));
            }
            "expression_statement" => {
                let mut walker = node.walk();
                if let Some(inner) = node.named_children(&mut walker).next() {
                    if let Some(stmt_key) = rust_statement_expr_key(inner, source) {
                        return Some(stmt_key);
                    }
                }
                return Some(format!("stmt {}", normalize(&source[node.byte_range()])));
            }
            _ if is_last_named
                && !source[node.byte_range()].trim_end().ends_with(';')
                && !matches!(
                    kind,
                    "function_item"
                        | "struct_item"
                        | "enum_item"
                        | "impl_item"
                        | "use_declaration"
                        | "const_item"
                        | "static_item"
                ) =>
            {
                // 関数の返り値となるブロック末尾式は単一スロットとして扱い、両側変更時は確実に競合させる
                return Some("rust:tail_expr".to_string());
            }
            _ => {}
        }
    }

    match kind {
        "function_item"
        | "function_signature_item"
        | "struct_item"
        | "enum_item"
        | "union_item"
        | "trait_item"
        | "type_item"
        | "const_item"
        | "static_item"
        | "mod_item"
        | "macro_definition"
        | "associated_type"
        | "field_declaration"
        | "enum_variant" => Some(format!("{kind} {}", field("name").unwrap_or_default())),
        "impl_item" => Some(format!(
            "impl {} for {}",
            field("trait").unwrap_or_default(),
            field("type").unwrap_or_default()
        )),
        "use_declaration" => Some(format!("use {}", field("argument").unwrap_or_default())),
        _ => Some(format!("{kind} {}", normalize(&source[node.byte_range()]))),
    }
}

fn rust_statement_expr_key(expr: Node<'_>, source: &str) -> Option<String> {
    match expr.kind() {
        "assignment_expression" | "compound_assignment_expr" => expr
            .child_by_field_name("left")
            .map(|lhs| format!("assign {}", normalize(&source[lhs.byte_range()]))),
        "call_expression" => expr
            .child_by_field_name("function")
            .map(|callee| format!("call {}", normalize(&source[callee.byte_range()]))),
        _ => None,
    }
}

fn rust_container_span(node: Node<'_>) -> Option<ContainerSpan<'_>> {
    let body = match node.kind() {
        "impl_item" | "trait_item" | "mod_item" => node
            .child_by_field_name("body")
            .filter(|b| b.kind() == "declaration_list")?,
        "function_item" => node
            .child_by_field_name("body")
            .filter(|b| b.kind() == "block")?,
        "struct_item" => node
            .child_by_field_name("body")
            .filter(|b| b.kind() == "field_declaration_list")?,
        "enum_item" => node
            .child_by_field_name("body")
            .filter(|b| b.kind() == "enum_variant_list")?,
        _ => return None,
    };
    if body.end_byte() < body.start_byte() + 2 {
        return None;
    }
    Some(ContainerSpan {
        node: body,
        inner_start: body.start_byte() + 1,
        inner_end: body.end_byte() - 1,
        separator: SeparatorPolicy::Plain,
    })
}

// ── TOML ──────────────────────────────────────────────────────────────────────

fn toml_unit_key(node: Node<'_>, source: &str) -> Option<String> {
    let kind = node.kind();
    if kind == "comment" {
        return None;
    }
    let mut walker = node.walk();
    let first_child = node.named_children(&mut walker).next();
    match kind {
        "pair" => {
            let key_node = first_child?;
            Some(format!(
                "pair {}",
                normalize(&source[key_node.byte_range()])
            ))
        }
        "table" => {
            let hdr = first_child.filter(|n| n.kind() != "pair" && n.kind() != "comment")?;
            Some(format!("table {}", normalize(&source[hdr.byte_range()])))
        }
        "table_array_element" => {
            let hdr = first_child.filter(|n| n.kind() != "pair" && n.kind() != "comment")?;
            let hdr_name = normalize(&source[hdr.byte_range()]);
            // [[bin]] などは中の name / id キーがあれば識別子に含める
            let mut pair_walker = node.walk();
            let distinguishing = node
                .named_children(&mut pair_walker)
                .filter(|c| c.kind() == "pair")
                .find_map(|pair| {
                    let mut pw = pair.walk();
                    let k = pair.named_children(&mut pw).next()?;
                    let k_str = source[k.byte_range()].trim();
                    if k_str == "name" || k_str == "id" {
                        Some(normalize(&source[pair.byte_range()]))
                    } else {
                        None
                    }
                });
            match distinguishing {
                Some(d) => Some(format!("table_array {hdr_name} ({d})")),
                None => Some(format!("table_array {hdr_name}")),
            }
        }
        _ => Some(format!("{kind} {}", normalize(&source[node.byte_range()]))),
    }
}

fn toml_container_span<'a>(node: Node<'a>, source: &str) -> Option<ContainerSpan<'a>> {
    if !matches!(node.kind(), "table" | "table_array_element") {
        return None;
    }
    let mut walker = node.walk();
    let hdr = node
        .named_children(&mut walker)
        .find(|n| n.kind() != "pair" && n.kind() != "comment")?;
    let tail_slice = &source[hdr.end_byte()..node.end_byte()];
    let inner_start = match tail_slice.find('\n') {
        Some(rel_nl) => hdr.end_byte() + rel_nl + 1,
        None => node.end_byte(),
    };
    Some(ContainerSpan {
        node,
        inner_start,
        inner_end: node.end_byte(),
        separator: SeparatorPolicy::EnsureNewlineBetween,
    })
}

// ── JSON ──────────────────────────────────────────────────────────────────────

fn json_unit_key(parent_kind: &str, node: Node<'_>, source: &str) -> Option<String> {
    let kind = node.kind();
    if kind == "comment" {
        return None;
    }
    if parent_kind == "document" && kind == "object" {
        return Some("json:root_object".to_string());
    }
    if kind == "pair" {
        let key_node = node.child_by_field_name("key")?;
        return Some(format!(
            "pair {}",
            normalize(&source[key_node.byte_range()])
        ));
    }
    Some(format!("{kind} {}", normalize(&source[node.byte_range()])))
}

fn json_container_span(node: Node<'_>) -> Option<ContainerSpan<'_>> {
    let obj = match node.kind() {
        "object" => node,
        "pair" => node
            .child_by_field_name("value")
            .filter(|v| v.kind() == "object")?,
        _ => return None,
    };
    if obj.end_byte() < obj.start_byte() + 2 {
        return None;
    }
    Some(ContainerSpan {
        node: obj,
        inner_start: obj.start_byte() + 1,
        inner_end: obj.end_byte() - 1,
        separator: SeparatorPolicy::JsonObjectCommas,
    })
}

// ── Markdown ──────────────────────────────────────────────────────────────────

fn markdown_unit_key(node: Node<'_>, source: &str) -> String {
    let kind = node.kind();
    match kind {
        "section" => {
            let mut walker = node.walk();
            let heading = node
                .named_children(&mut walker)
                .find(|c| matches!(c.kind(), "atx_heading" | "setext_heading"));
            match heading {
                Some(h) => format!("section {}", normalize(&source[h.byte_range()])),
                None => "section <preamble>".to_string(),
            }
        }
        "list" => "list".to_string(),
        _ => format!("{kind} {}", normalize(&source[node.byte_range()])),
    }
}

fn markdown_container_span(node: Node<'_>) -> Option<ContainerSpan<'_>> {
    match node.kind() {
        "section" => {
            let mut walker = node.walk();
            let heading = node
                .named_children(&mut walker)
                .find(|c| matches!(c.kind(), "atx_heading" | "setext_heading"));
            let inner_start = heading.map_or(node.start_byte(), |h| h.end_byte());
            Some(ContainerSpan {
                node,
                inner_start,
                inner_end: node.end_byte(),
                separator: SeparatorPolicy::EnsureNewlineBetween,
            })
        }
        "list" => Some(ContainerSpan {
            node,
            inner_start: node.start_byte(),
            inner_end: node.end_byte(),
            separator: SeparatorPolicy::EnsureNewlineBetween,
        }),
        _ => None,
    }
}

// ── 共通 AST 単位分割・3方向マージ ────────────────────────────────────────────

/// 意味単位。`text` は前置き（コメント・属性・空白・先行カンマ）を含む。
#[derive(Debug, Clone)]
struct Unit {
    key: String,
    text: String,
    /// 入れ子の本体（前半・中身の単位・後半・区切り規約）。
    body: Option<Body>,
}

#[derive(Debug, Clone)]
struct Body {
    head: String,
    units: Vec<Unit>,
    tail: String,
    separator: SeparatorPolicy,
}

/// 単位の並びと、最後の単位より後ろの残り（末尾のコメント・空白）。
#[derive(Debug, Clone)]
struct Units {
    items: Vec<Unit>,
    rest: String,
    separator: SeparatorPolicy,
}

/// 構文エラーのない木を作る。
fn parse(language: AstLanguage, source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    let tree = parser.parse(source, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

/// `parent` の子を単位に分ける。`start`..`end` は親の中で単位が並ぶ範囲。
fn split(
    language: AstLanguage,
    source: &str,
    parent: Node<'_>,
    start: usize,
    end: usize,
    separator: SeparatorPolicy,
) -> Units {
    let parent_kind = parent.kind();
    let mut walker = parent.walk();
    let eligible: Vec<Node<'_>> = parent
        .named_children(&mut walker)
        .filter(|child| child.start_byte() >= start && child.end_byte() <= end)
        .collect();

    let mut units = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut cursor = start;
    let total = eligible.len();

    for (idx, child) in eligible.into_iter().enumerate() {
        let is_last_named = idx + 1 == total;
        let Some(key) = language.unit_key(parent_kind, child, is_last_named, source) else {
            continue;
        };
        let occurrence = seen.entry(key.clone()).or_insert(0);
        *occurrence += 1;
        let key = if *occurrence > 1 {
            format!("{key} #{occurrence}")
        } else {
            key
        };
        let unit_start = cursor;
        let unit_end = child.end_byte();
        let body = language.container_span(child, source).map(|span| {
            let inner = split(
                language,
                source,
                span.node,
                span.inner_start,
                span.inner_end,
                span.separator,
            );
            let last = inner
                .items
                .last()
                .map_or(span.inner_start, |_| span.inner_end - inner.rest.len());
            Body {
                head: source[unit_start..span.inner_start].to_string(),
                tail: source[last..unit_end].to_string(),
                units: inner.items,
                separator: span.separator,
            }
        });
        units.push(Unit {
            key,
            text: source[unit_start..unit_end].to_string(),
            body,
        });
        cursor = unit_end;
    }
    Units {
        items: units,
        rest: source[cursor..end].to_string(),
        separator,
    }
}

/// 文字列の3方向マージ（同じなら片方、片方だけ変えたらそちら、両方変えたら行単位）。
fn merge_text(ancestor: &str, ours: &str, theirs: &str) -> Result<String, ()> {
    if ours == theirs || ancestor == theirs {
        Ok(ours.to_string())
    } else if ancestor == ours {
        Ok(theirs.to_string())
    } else {
        LineMerger.merge(ancestor, ours, theirs).map_err(|_| ())
    }
}

/// 3 つの版の同じ単位をマージする。
fn merge_unit(ancestor: &Unit, ours: &Unit, theirs: &Unit) -> Result<String, ()> {
    if ours.text == theirs.text || ancestor.text == theirs.text {
        return Ok(ours.text.clone());
    }
    if ancestor.text == ours.text {
        return Ok(theirs.text.clone());
    }
    // 両方が変えた：入れ子なら中身を単位ごとにマージする
    if let (Some(a), Some(o), Some(t)) = (&ancestor.body, &ours.body, &theirs.body) {
        let head = merge_text(&a.head, &o.head, &t.head)?;
        let inner = merge_units(
            &Units {
                items: a.units.clone(),
                rest: String::new(),
                separator: a.separator,
            },
            &Units {
                items: o.units.clone(),
                rest: String::new(),
                separator: o.separator,
            },
            &Units {
                items: t.units.clone(),
                rest: String::new(),
                separator: t.separator,
            },
        )?;
        let tail = merge_text(&a.tail, &o.tail, &t.tail)?;
        return Ok(format!("{head}{inner}{tail}"));
    }
    merge_text(&ancestor.text, &ours.text, &theirs.text)
}

/// 共通の単位の並び順が祖先と同じか。
fn keeps_order(ancestor: &[String], side: &[String]) -> bool {
    let side_set: HashSet<&String> = side.iter().collect();
    let ancestor_set: HashSet<&String> = ancestor.iter().collect();
    let a: Vec<&String> = ancestor.iter().filter(|k| side_set.contains(k)).collect();
    let s: Vec<&String> = side.iter().filter(|k| ancestor_set.contains(k)).collect();
    a == s
}

/// 片方が消した単位：もう片方が変えていなければ消してよい。変えていれば競合。
fn deletion_is_clean(ancestor: &Unit, kept: &Unit) -> Result<(), ()> {
    if kept.text == ancestor.text {
        Ok(())
    } else {
        Err(())
    }
}

/// JSON 以外の比較では先頭 `,` の差も含めて比較するが、JSON の `pair` では後続要素の有無で
/// 先頭 `,` だけが変わることがあるため、先頭 `,` を除いた実質テキストでも無変更判定を許す。
fn unit_unchanged_modulo_separator(
    sep: SeparatorPolicy,
    original: &Unit,
    candidate: &Unit,
) -> bool {
    if original.text == candidate.text {
        return true;
    }
    if sep == SeparatorPolicy::JsonObjectCommas {
        return strip_leading_json_comma(&original.text)
            == strip_leading_json_comma(&candidate.text);
    }
    false
}

/// 単位の並びを3方向マージし、連結した本文を返す。
fn merge_units(ancestor: &Units, ours: &Units, theirs: &Units) -> Result<String, ()> {
    let sep = ancestor.separator;
    let keys = |u: &Units| u.items.iter().map(|x| x.key.clone()).collect::<Vec<_>>();
    let (a_keys, o_keys, t_keys) = (keys(ancestor), keys(ours), keys(theirs));
    let index = |u: &Units| {
        u.items
            .iter()
            .map(|x| (x.key.clone(), x.clone()))
            .collect::<HashMap<_, _>>()
    };
    let (in_ancestor, in_ours, in_theirs) = (index(ancestor), index(ours), index(theirs));

    // 安全弁：祖先の同じ単位を両側とも消しつつ、両側とも別の新単位を追加している場合は
    // 「同一文・同一段落の競合する書き換え」の可能性があるため行マージへ委ねる。
    let both_dropped_same_ancestor = a_keys
        .iter()
        .any(|k| !in_ours.contains_key(k) && !in_theirs.contains_key(k));
    let ours_added_unique = o_keys
        .iter()
        .any(|k| !in_ancestor.contains_key(k) && !in_theirs.contains_key(k));
    let theirs_added_unique = t_keys
        .iter()
        .any(|k| !in_ancestor.contains_key(k) && !in_ours.contains_key(k));
    if both_dropped_same_ancestor && ours_added_unique && theirs_added_unique {
        return Err(());
    }

    // 並び順の基準：片方だけが並べ替えたらそちら。両方が別々に並べ替えたら競合
    let (base, other) = match (keeps_order(&a_keys, &o_keys), keeps_order(&a_keys, &t_keys)) {
        (_, true) => (&o_keys, &t_keys),
        (true, false) => (&t_keys, &o_keys),
        (false, false) => return Err(()),
    };

    // 基準の順に並べ、もう片方だけが加えた単位を、その側で直前にある単位の後ろへ差し込む
    let mut order: Vec<String> = base.clone();
    for (i, key) in other.iter().enumerate() {
        if order.contains(key) || in_ancestor.contains_key(key) {
            continue;
        }
        let mut at = other[..i]
            .iter()
            .rev()
            .find_map(|k| order.iter().position(|x| x == k))
            .map_or(0, |p| p + 1);
        while at < order.len()
            && !in_ancestor.contains_key(&order[at])
            && !other.contains(&order[at])
        {
            at += 1;
        }
        order.insert(at, key.clone());
    }

    // 基準の側が消した単位は並びに入らないので、もう片方が変えていないかを確かめる
    for key in a_keys.iter().filter(|k| !order.contains(k)) {
        if let (Some(original), Some(kept), None) | (Some(original), None, Some(kept)) =
            (in_ancestor.get(key), in_ours.get(key), in_theirs.get(key))
            && !unit_unchanged_modulo_separator(sep, original, kept)
        {
            deletion_is_clean(original, kept)?;
        }
    }

    let mut selected: Vec<String> = Vec::new();
    for key in &order {
        let text = match (in_ancestor.get(key), in_ours.get(key), in_theirs.get(key)) {
            (Some(original), Some(mine), Some(other)) => {
                Some(merge_unit_with_sep(sep, original, mine, other)?)
            }
            (Some(original), Some(kept), None) | (Some(original), None, Some(kept)) => {
                if !unit_unchanged_modulo_separator(sep, original, kept) {
                    deletion_is_clean(original, kept)?;
                }
                None
            }
            (Some(_) | None, None, None) => None,
            (None, Some(added), None) | (None, None, Some(added)) => Some(added.text.clone()),
            (None, Some(mine), Some(other)) => {
                if unit_unchanged_modulo_separator(sep, mine, other) {
                    Some(mine.text.clone())
                } else {
                    return Err(());
                }
            }
        };
        if let Some(t) = text {
            selected.push(t);
        }
    }

    let mut merged = join_units(sep, &selected);
    merged.push_str(&merge_text(&ancestor.rest, &ours.rest, &theirs.rest)?);
    Ok(merged)
}

fn merge_unit_with_sep(
    sep: SeparatorPolicy,
    ancestor: &Unit,
    ours: &Unit,
    theirs: &Unit,
) -> Result<String, ()> {
    if sep == SeparatorPolicy::JsonObjectCommas {
        let a_norm = strip_leading_json_comma(&ancestor.text);
        let o_norm = strip_leading_json_comma(&ours.text);
        let t_norm = strip_leading_json_comma(&theirs.text);
        if o_norm == t_norm || a_norm == t_norm {
            return Ok(ours.text.clone());
        }
        if a_norm == o_norm {
            return Ok(theirs.text.clone());
        }
    }
    merge_unit(ancestor, ours, theirs)
}

fn join_units(sep: SeparatorPolicy, selected: &[String]) -> String {
    match sep {
        SeparatorPolicy::Plain => selected.concat(),
        SeparatorPolicy::EnsureNewlineBetween => {
            let mut out = String::new();
            for (idx, part) in selected.iter().enumerate() {
                if idx > 0 && !out.ends_with('\n') && !part.starts_with('\n') {
                    out.push('\n');
                }
                out.push_str(part);
            }
            out
        }
        SeparatorPolicy::JsonObjectCommas => {
            let mut out = String::new();
            for (idx, part) in selected.iter().enumerate() {
                if idx == 0 {
                    out.push_str(&strip_leading_json_comma(part));
                } else {
                    out.push_str(&ensure_leading_json_comma(part));
                }
            }
            out
        }
    }
}

fn strip_leading_json_comma(s: &str) -> String {
    let trimmed_start = s.trim_start_matches([' ', '\t', '\r', '\n']);
    if let Some(after_comma) = trimmed_start.strip_prefix(',') {
        let ws_len = s.len() - trimmed_start.len();
        format!("{}{after_comma}", &s[..ws_len])
    } else {
        s.to_string()
    }
}

fn ensure_leading_json_comma(s: &str) -> String {
    let trimmed_start = s.trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed_start.starts_with(',') {
        s.to_string()
    } else {
        format!(",{s}")
    }
}

/// 意味単位で3方向マージする。対応していない言語・構文エラー・単位の競合は `None`。
#[must_use]
pub fn merge_ast(
    language: AstLanguage,
    ancestor: &str,
    ours: &str,
    theirs: &str,
) -> Option<String> {
    let trees = [ancestor, ours, theirs].map(|source| parse(language, source));
    let [Some(ta), Some(to), Some(tt)] = trees else {
        return None;
    };
    let root_sep = language.root_separator();
    let units = |tree: &Tree, source: &str| {
        let root = tree.root_node();
        split(language, source, root, 0, source.len(), root_sep)
    };
    let merged = merge_units(
        &units(&ta, ancestor),
        &units(&to, ours),
        &units(&tt, theirs),
    )
    .ok()?;

    // 組み立て直した結果が構文として正しいことを確かめる
    parse(language, &merged)?;

    // 3 入力がすべて RFC 8259 純粋 JSON として有効なら、出力も serde_json を通過することを要求する
    if language == AstLanguage::Json
        && [ancestor, ours, theirs]
            .iter()
            .all(|s| serde_json::from_str::<serde_json::Value>(s).is_ok())
        && serde_json::from_str::<serde_json::Value>(&merged).is_err()
    {
        return None;
    }

    Some(merged)
}

/// AST 意味単位マージ。できなければファイル全体の行単位マージに戻す。
#[derive(Debug, Clone, Copy)]
pub struct AstMerger {
    language: AstLanguage,
}

impl AstMerger {
    #[must_use]
    pub const fn new(language: AstLanguage) -> Self {
        Self { language }
    }
}

impl SemanticMerger for AstMerger {
    fn name(&self) -> &'static str {
        self.language.merger_name()
    }

    fn merge(&self, ancestor: &str, ours: &str, theirs: &str) -> Result<String, MergeConflict> {
        if ours == theirs || ancestor == theirs {
            return Ok(ours.to_string());
        }
        if ancestor == ours {
            return Ok(theirs.to_string());
        }
        if let Some(merged) = merge_ast(self.language, ancestor, ours, theirs) {
            return Ok(merged);
        }
        LineMerger
            .merge(ancestor, ours, theirs)
            .map_err(|conflict| MergeConflict {
                merger: self.name(),
                conflicted_text: conflict.conflicted_text,
            })
    }
}
