//! VFS の3方向マージ（純粋関数・Miri 検査対象）。
//!
//! `ShadowBranch` 自動リベース時に、人間の先行編集（ours）と AI の編集（theirs）を
//! 共通祖先（ancestor）から統合する。対応する言語のファイル（Rust / TOML / JSON / Markdown）は
//! Tree-sitter による AST 意味単位マージ（`ast_merge`、ADR-0058 / ADR-0077）、
//! それ以外は行単位マージ（`diffy`、ADR-0028）を使う。
//! どちらも純粋で決定的なので、プライマリとレプリカで同じ結果になる（文法のバージョンは Cargo.lock で固定）。

/// マージ競合（自動統合できない重複編集）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    /// 競合を検出したマージャ名。
    pub merger: &'static str,
    /// 競合マーカー付きのテキスト（診断用）。
    pub conflicted_text: String,
}

/// ファイル種別ごとに差し替え可能な3方向マージ戦略。
pub trait SemanticMerger: Sync {
    /// 診断用のマージャ名。
    fn name(&self) -> &'static str;

    /// `ancestor` を共通祖先として `ours`（Main 側）と `theirs`（AI 側）を統合する。
    fn merge(&self, ancestor: &str, ours: &str, theirs: &str) -> Result<String, MergeConflict>;
}

/// 行単位の3方向マージ（diff3 相当）。
#[derive(Debug, Clone, Copy, Default)]
pub struct LineMerger;

impl SemanticMerger for LineMerger {
    fn name(&self) -> &'static str {
        "line"
    }

    fn merge(&self, ancestor: &str, ours: &str, theirs: &str) -> Result<String, MergeConflict> {
        if ours == theirs {
            return Ok(ours.to_string());
        }
        if ancestor == ours {
            return Ok(theirs.to_string());
        }
        if ancestor == theirs {
            return Ok(ours.to_string());
        }
        diffy::merge(ancestor, ours, theirs).map_err(|conflicted_text| MergeConflict {
            merger: self.name(),
            conflicted_text,
        })
    }
}

/// パスに対応するマージ戦略を返す。
pub fn merger_for(path: &str) -> &'static dyn SemanticMerger {
    use crate::ast_merge::{AstLanguage, AstMerger};
    static RUST: AstMerger = AstMerger::new(AstLanguage::Rust);
    static TOML: AstMerger = AstMerger::new(AstLanguage::Toml);
    static JSON: AstMerger = AstMerger::new(AstLanguage::Json);
    static MARKDOWN: AstMerger = AstMerger::new(AstLanguage::Markdown);

    match AstLanguage::for_path(path) {
        Some(AstLanguage::Rust) => &RUST,
        Some(AstLanguage::Toml) => &TOML,
        Some(AstLanguage::Json) => &JSON,
        Some(AstLanguage::Markdown) => &MARKDOWN,
        None => &LineMerger,
    }
}

/// パスに応じた戦略で3方向マージを行う。
pub fn three_way_merge(
    path: &str,
    ancestor: &str,
    ours: &str,
    theirs: &str,
) -> Result<String, MergeConflict> {
    merger_for(path).merge(ancestor, ours, theirs)
}
