//! Tree-sitter による AST 意味単位の3方向マージ（ADR-0058）。
//!
//! 行単位マージは、離れた意味単位への編集でも同じ挿入位置（ファイル末尾・impl の末尾）で競合する。
//! ここではファイルを「意味単位」（Rust のトップレベル項目：fn・struct・enum・trait・impl・mod・use…）
//! に分け、名前で対応付けて単位ごとに3方向マージする。
//!
//! - 単位の本文は、直前の単位の終わりから自分の終わりまで（前置きのコメント・属性・空白を含む）。
//!   連結すれば元のファイルに戻るので、書式を保ったまま組み立て直せる。
//! - 鍵は種類と名前（`impl` は「トレイト for 型」）。同じ鍵が複数あれば出現順の番号を付ける。
//! - 両方が同じ単位を変え、それが入れ子を持つ（impl・trait・mod）なら、中身を同じ方法で再帰的にマージする。
//!   それ以外は、その単位だけを行単位でマージする。
//! - 並び順は ours を基準にし、theirs だけが加えた単位は theirs で直前にある単位の後ろに置く。
//!   片方だけが並べ替えたらそちらの順を使い、両方が別々に並べ替えたら競合とする。
//!
//! どれかが構文エラーを含む、AST マージが競合する、またはマージ結果が構文エラーになる場合は、
//! ファイル全体の行単位マージに戻す（従来より悪くはならない）。
//!
//! 純粋で決定的（同じ文法のバージョンなら同じ結果）なので、状態遷移の中で使え、レプリカでも同じ結果になる。

use crate::merge::{LineMerger, MergeConflict, SemanticMerger};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser, Tree};

/// 対応している言語。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstLanguage {
    Rust,
}

impl AstLanguage {
    /// パスの拡張子から言語を決める。
    #[must_use]
    pub fn for_path(path: &str) -> Option<Self> {
        path.rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty() && !stem.ends_with('/'))
            .and_then(|(_, ext)| match ext {
                "rs" => Some(Self::Rust),
                _ => None,
            })
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
        }
    }

    /// 単位にする（名前で対応付ける）ノードの種類と、鍵を作る方法。
    fn unit_key(self, node: Node<'_>, source: &str) -> Option<String> {
        match self {
            Self::Rust => rust_unit_key(node, source),
        }
    }

    /// 中身を再帰的にマージできる入れ子（`{ ... }` の本体）。
    fn body(self, node: Node<'_>) -> Option<Node<'_>> {
        match self {
            Self::Rust => match node.kind() {
                "impl_item" | "trait_item" | "mod_item" => node
                    .child_by_field_name("body")
                    .filter(|b| b.kind() == "declaration_list"),
                _ => None,
            },
        }
    }
}

/// 空白を 1 つにまとめる（鍵の比較用）。
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn rust_unit_key(node: Node<'_>, source: &str) -> Option<String> {
    let field = |name: &str| {
        node.child_by_field_name(name)
            .map(|n| normalize(&source[n.byte_range()]))
    };
    let kind = node.kind();
    match kind {
        // 前置きとして次の単位に含めるもの
        "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item" => None,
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
        | "associated_type" => Some(format!("{kind} {}", field("name").unwrap_or_default())),
        "impl_item" => Some(format!(
            "impl {} for {}",
            field("trait").unwrap_or_default(),
            field("type").unwrap_or_default()
        )),
        "use_declaration" => Some(format!("use {}", field("argument").unwrap_or_default())),
        // 名前のないもの（マクロ呼び出しなど）は内容そのものを鍵にする
        _ => Some(format!("{kind} {}", normalize(&source[node.byte_range()]))),
    }
}

/// 意味単位。`text` は前置き（コメント・属性・空白）を含む。
#[derive(Debug, Clone)]
struct Unit {
    key: String,
    text: String,
    /// 入れ子の本体（`{` までの前半・中身の単位・`}` からの後半）。
    body: Option<Body>,
}

#[derive(Debug, Clone)]
struct Body {
    head: String,
    units: Vec<Unit>,
    tail: String,
}

/// 単位の並びと、最後の単位より後ろの残り（末尾のコメント・空白）。
#[derive(Debug, Clone)]
struct Units {
    units: Vec<Unit>,
    rest: String,
}

/// 構文エラーのない木を作る。
fn parse(language: AstLanguage, source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    let tree = parser.parse(source, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

/// `parent` の子を単位に分ける。`start`..`end` は親の中で単位が並ぶ範囲。
fn split(language: AstLanguage, source: &str, parent: Node<'_>, start: usize, end: usize) -> Units {
    let mut units = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut cursor = start;
    let mut walker = parent.walk();
    for child in parent.named_children(&mut walker) {
        if child.start_byte() < start || child.end_byte() > end {
            continue;
        }
        let Some(key) = language.unit_key(child, source) else {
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
        let body = language.body(child).map(|body| {
            let inner_start = body.start_byte() + 1; // `{` の後
            let inner_end = body.end_byte() - 1; // `}` の前
            let inner = split(language, source, body, inner_start, inner_end);
            let last = inner
                .units
                .last()
                .map_or(inner_start, |_| inner_end - inner.rest.len());
            Body {
                head: source[unit_start..inner_start].to_string(),
                tail: source[last..unit_end].to_string(),
                units: inner.units,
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
        units,
        rest: source[cursor..end].to_string(),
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
                units: a.units.clone(),
                rest: String::new(),
            },
            &Units {
                units: o.units.clone(),
                rest: String::new(),
            },
            &Units {
                units: t.units.clone(),
                rest: String::new(),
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

/// 単位の並びを3方向マージし、連結した本文を返す。
fn merge_units(ancestor: &Units, ours: &Units, theirs: &Units) -> Result<String, ()> {
    let keys = |u: &Units| u.units.iter().map(|x| x.key.clone()).collect::<Vec<_>>();
    let (a_keys, o_keys, t_keys) = (keys(ancestor), keys(ours), keys(theirs));
    let index = |u: &Units| {
        u.units
            .iter()
            .map(|x| (x.key.clone(), x.clone()))
            .collect::<HashMap<_, _>>()
    };
    let (in_ancestor, in_ours, in_theirs) = (index(ancestor), index(ours), index(theirs));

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
        // 同じ位置に基準の側も単位を加えていたら、その後ろに置く（基準の側 → もう片方の順）
        while at < order.len()
            && !in_ancestor.contains_key(&order[at])
            && !other.contains(&order[at])
        {
            at += 1;
        }
        order.insert(at, key.clone());
    }

    // 基準の側が消した単位は並びに入らないので、もう片方が変えていないかをここで確かめる
    for key in a_keys.iter().filter(|k| !order.contains(k)) {
        if let (Some(original), Some(kept), None) | (Some(original), None, Some(kept)) =
            (in_ancestor.get(key), in_ours.get(key), in_theirs.get(key))
        {
            deletion_is_clean(original, kept)?;
        }
    }

    let mut merged = String::new();
    for key in &order {
        let text = match (in_ancestor.get(key), in_ours.get(key), in_theirs.get(key)) {
            (Some(original), Some(mine), Some(other)) => Some(merge_unit(original, mine, other)?),
            (Some(original), Some(kept), None) | (Some(original), None, Some(kept)) => {
                deletion_is_clean(original, kept)?;
                None
            }
            (Some(_) | None, None, None) => None,
            (None, Some(added), None) | (None, None, Some(added)) => Some(added.text.clone()),
            // 両方が同じ鍵を加えた：同じ内容でなければ競合
            (None, Some(mine), Some(other)) => {
                if mine.text == other.text {
                    Some(mine.text.clone())
                } else {
                    return Err(());
                }
            }
        };
        if let Some(text) = text {
            merged.push_str(&text);
        }
    }
    merged.push_str(&merge_text(&ancestor.rest, &ours.rest, &theirs.rest)?);
    Ok(merged)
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
    let units = |tree: &Tree, source: &str| {
        let root = tree.root_node();
        split(language, source, root, 0, source.len())
    };
    let merged = merge_units(
        &units(&ta, ancestor),
        &units(&to, ours),
        &units(&tt, theirs),
    )
    .ok()?;
    // 組み立て直した結果が構文として正しいことを確かめる
    parse(language, &merged).map(|_| merged)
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
        match self.language {
            AstLanguage::Rust => "ast:rust",
        }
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
