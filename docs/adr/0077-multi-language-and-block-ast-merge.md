# ADR-0077: Multi-language Tree-sitter grammars (TOML, JSON, Markdown) and intra-function block merging in the VFS

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0028 (VFS CoW overlay), ADR-0044 (deterministic replication), ADR-0058 (Rust AST semantic merge), `TODO.md` `feat/vfs-ast-merge` follow-ups

## Context

ADR-0058 introduced Tree-sitter three-way merging in `penumbra_vfs` for top-level Rust items and `impl` / `trait` / `mod` containers, leaving two explicit follow-ups in `TODO.md`:

1. **Non-Rust configuration and documentation formats (TOML, JSON, Markdown):** concurrent edits to `Cargo.toml` tables, JSON configuration objects, or Markdown sections still fall back to whole-file line merging and conflict whenever both sides append to the same table, object, or section.
2. **Intra-function structured merging in Rust:** edits inside a Rust `fn` body (or `struct` / `enum` declaration list) merge the entire item by line, conflicting on adjacent statement edits or concurrent statement insertions at the same position.

Because VFS merging runs inside `StateDomain::check_guard` and `transition` and is replayed on replicas (ADR-0044), every added grammar and merge rule must be deterministic, version-pinned in `Cargo.lock`, and verified to re-parse cleanly before falling back to `LineMerger`.

## Decision

1. **Dependencies:** add `tree-sitter-json` `0.24.8`, `tree-sitter-toml-ng` `0.7.0`, and `tree-sitter-md` `0.5.4` (`default-features = false`, block grammar `LANGUAGE`) to `penumbra_vfs`. All three use the same `tree-sitter-language` `LanguageFn` interface as `tree-sitter-rust` `0.24.2`, compile cleanly with `cc` on Windows (MSVC) and Linux, and remain absent from the headless `--no-default-features` PID 1 image.
2. **Language selection (`AstLanguage::for_path` / `merger_for`):**
   - `*.rs` -> `AstLanguage::Rust` (`"ast:rust"`)
   - `*.toml` -> `AstLanguage::Toml` (`"ast:toml"`)
   - `*.json` -> `AstLanguage::Json` (`"ast:json"`)
   - `*.md`, `*.markdown` -> `AstLanguage::Markdown` (`"ast:markdown"`)
3. **Generalized container spans and separator normalization (`penumbra_vfs::ast_merge`):**
   - Extend container recursion from brace-delimited blocks to header-prefixed spans (`TOML` `[table]` / `[[table_array]]` and `Markdown` `section` / `list`).
   - **JSON (`AstLanguage::Json`):** key object `pair` nodes by property name and recurse into nested `object` values. Normalize leading commas across merged object entries so concurrent key additions to `{}` or to the end of an object, as well as first-key deletions, produce valid RFC 8259 JSON; if all three inputs parse under `serde_json`, require the merged result to pass `serde_json` as well.
   - **TOML (`AstLanguage::Toml`):** key top-level `pair`s by key name, `[table]`s by table path, and `[[table_array_element]]`s by header path (plus distinguishing `name` / `id` pair when present), recursing into table bodies to merge concurrent key additions and edits.
   - **Markdown (`AstLanguage::Markdown`):** key nested `section` nodes by normalized heading text and recurse into section bodies (and `list` items), allowing concurrent subsection or bullet additions without line conflicts.
   - **Rust function bodies and type bodies (`AstLanguage::Rust`):** recurse into `function_item` `block`s, `struct_item` `field_declaration_list`s, and `enum_item` `enum_variant_list`s. Inside blocks, key `let_declaration`s by pattern, assignments by target, calls by callee, and trailing return expressions by a dedicated tail key; reject simultaneous deletion-plus-replacement of the same ancestor statement so conflicting rewrites of a single statement never duplicate.
4. **Safety fallback unchanged:** any parse error in the inputs, structural conflict, or parse/validation failure in the assembled output falls back to `LineMerger` (reporting `ast:<lang>` on conflict).

Rejected alternatives:

- **Format-specific serializers (`serde_json` / `toml` parse-and-reformat).** Strips comments, reorders keys, and rewrites whitespace across untouched parts of the file.
- **Full GumTree AST edit-script matching inside expressions.** Disproportionate complexity and subtle ambiguity when expressions move across control-flow boundaries.

## Consequences

**Positive**

- Concurrent additions to the same `Cargo.toml` `[dependencies]` table, the same JSON object (nested or empty), the same Markdown section/list, the same Rust `struct`/`enum`, and the same Rust `fn` body (including adjacent `let` edits) merge cleanly while preserving comments and formatting.
- True semantic conflicts (divergent values for the same JSON/TOML key, divergent edits to the same `let` binding, call, or return expression) still surface as `MergeConflict` with language-tagged merger names (`ast:toml`, `ast:json`, `ast:markdown`, `ast:rust`).
- `AstLanguage::for_path` selection tests run under Miri; C-grammar execution tests are annotated with `#[cfg_attr(miri, ignore = "...")]`.

**Negative**

- Three additional small C grammar sources are compiled when building `penumbra_vfs` (cached by Cargo after the first build).
- Upgrading any grammar crate can shift node boundaries, so primary and replica nodes must continue to share pinned `Cargo.lock` grammar versions (ADR-0058).
