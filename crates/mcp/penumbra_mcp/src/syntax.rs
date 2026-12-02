//! 純粋・決定論的なローカル構文・スキーマチェッカ（ADR-0075）。
//!
//! 外部 C ツールチェーンや I/O に依存せず、Miri の下でそのまま検証できる軽量チェッカを標準搭載する。
//! - JSON 構文検査（1 始まりの行・列番号付き診断）
//! - MCP ツールの `input_schema`（JSON Schema サブセット）に対する引数検証
//! - ソースコード（`.rs` / `.wgsl` / `.proto` 等）の括弧対応・文字列リテラル・ブロックコメント閉鎖検査

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// 単一の構文・スキーマ診断項目（行・列は 1 始まり）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxDiagnostic {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

/// 構文チェックの結果レポート。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxReport {
    pub valid: bool,
    pub language: String,
    pub diagnostics: Vec<SyntaxDiagnostic>,
}

impl SyntaxReport {
    #[must_use]
    pub fn ok(language: impl Into<String>) -> Self {
        Self {
            valid: true,
            language: language.into(),
            diagnostics: Vec::new(),
        }
    }

    #[must_use]
    pub fn from_diagnostics(
        language: impl Into<String>,
        diagnostics: Vec<SyntaxDiagnostic>,
    ) -> Self {
        Self {
            valid: diagnostics.is_empty(),
            language: language.into(),
            diagnostics,
        }
    }
}

/// ローカル SLM ルーターおよび `os.check_syntax` メタツールが用いる純粋構文チェッカの契約。
///
/// 上位クレート（`penumbrad` など）から Tree-sitter 等のリッチなパーサを注入できるようトレイト化する。
pub trait SyntaxChecker: Send + Sync + fmt::Debug {
    fn check_syntax(&self, target: &str, source: &str) -> SyntaxReport;
}

/// `penumbra_mcp` 標準の純粋 Rust 構文チェッカ（外部依存なし・Miri 対応）。
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinSyntaxChecker;

impl SyntaxChecker for BuiltinSyntaxChecker {
    fn check_syntax(&self, target: &str, source: &str) -> SyntaxReport {
        let lang = detect_language(target);
        if lang == "json" {
            check_json_syntax(source)
        } else {
            check_lexical_structure(lang, source)
        }
    }
}

fn detect_language(target: &str) -> &'static str {
    let normalized = target.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "json" => return "json",
        "rust" | "rs" => return "rust",
        "wgsl" => return "wgsl",
        "proto" | "protobuf" => return "proto",
        "toml" => return "toml",
        "js" | "javascript" => return "javascript",
        "ts" | "typescript" => return "typescript",
        _ => {}
    }
    match normalized.rsplit_once('.').map(|(_, ext)| ext) {
        Some("json") => "json",
        Some("rs") => "rust",
        Some("wgsl") => "wgsl",
        Some("proto") => "proto",
        Some("toml") => "toml",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("ts" | "tsx") => "typescript",
        _ => "source",
    }
}

fn check_json_syntax(source: &str) -> SyntaxReport {
    match serde_json::from_str::<Value>(source) {
        Ok(_) => SyntaxReport::ok("json"),
        Err(err) => SyntaxReport::from_diagnostics(
            "json",
            vec![SyntaxDiagnostic {
                line: err.line().max(1),
                column: err.column().max(1),
                message: err.to_string(),
            }],
        ),
    }
}

#[derive(Debug, Clone, Copy)]
struct OpenDelim {
    ch: char,
    line: usize,
    column: usize,
}

fn expected_closing(open: char) -> char {
    match open {
        '{' => '}',
        '(' => ')',
        '[' => ']',
        _ => open,
    }
}

/// コメント（`//`, `/* ... */`）およびダブルクォート文字列（`"..."`）を考慮しながら、
/// 括弧の対応と未閉鎖リテラル・未閉鎖コメントを検査する。
fn check_lexical_structure(language: &'static str, source: &str) -> SyntaxReport {
    let nested_block_comments = language == "rust" || language == "wgsl";
    let hash_line_comments = language == "toml";

    let mut diagnostics = Vec::new();
    let mut stack: Vec<OpenDelim> = Vec::new();
    let mut chars = source.chars().peekable();

    let mut line: usize = 1;
    let mut col: usize = 1;

    let mut in_line_comment = false;
    let mut block_comment_depth: usize = 0;
    let mut block_comment_start: Option<(usize, usize)> = None;
    let mut string_start: Option<(usize, usize)> = None;

    while let Some(ch) = chars.next() {
        let cur_line = line;
        let cur_col = col;
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }

        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
            }
            continue;
        }

        if block_comment_depth > 0 {
            if nested_block_comments && ch == '/' && chars.peek() == Some(&'*') {
                let _ = chars.next();
                col += 1;
                block_comment_depth += 1;
            } else if ch == '*' && chars.peek() == Some(&'/') {
                let _ = chars.next();
                col += 1;
                block_comment_depth -= 1;
                if block_comment_depth == 0 {
                    block_comment_start = None;
                }
            }
            continue;
        }

        if string_start.is_some() {
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    if escaped == '\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 1;
                    }
                }
            } else if ch == '"' {
                string_start = None;
            }
            continue;
        }

        // Start of comment or string
        if ch == '/' && chars.peek() == Some(&'/') {
            let _ = chars.next();
            col += 1;
            in_line_comment = true;
            continue;
        }
        if hash_line_comments && ch == '#' {
            in_line_comment = true;
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            let _ = chars.next();
            col += 1;
            block_comment_depth = 1;
            block_comment_start = Some((cur_line, cur_col));
            continue;
        }
        if ch == '"' {
            string_start = Some((cur_line, cur_col));
            continue;
        }

        match ch {
            '{' | '(' | '[' => stack.push(OpenDelim {
                ch,
                line: cur_line,
                column: cur_col,
            }),
            '}' | ')' | ']' => match stack.pop() {
                Some(open) if expected_closing(open.ch) == ch => {}
                Some(open) => {
                    diagnostics.push(SyntaxDiagnostic {
                        line: cur_line,
                        column: cur_col,
                        message: format!(
                            "mismatched closing delimiter '{ch}': expected '{}' to match '{}' at {}:{}",
                            expected_closing(open.ch),
                            open.ch,
                            open.line,
                            open.column
                        ),
                    });
                }
                None => {
                    diagnostics.push(SyntaxDiagnostic {
                        line: cur_line,
                        column: cur_col,
                        message: format!("unexpected closing delimiter '{ch}'"),
                    });
                }
            },
            _ => {}
        }
    }

    if let Some((s_line, s_col)) = string_start {
        diagnostics.push(SyntaxDiagnostic {
            line: s_line,
            column: s_col,
            message: "unterminated string literal".to_string(),
        });
    }

    if let Some((c_line, c_col)) = block_comment_start {
        diagnostics.push(SyntaxDiagnostic {
            line: c_line,
            column: c_col,
            message: "unterminated block comment".to_string(),
        });
    }

    for unclosed in stack {
        diagnostics.push(SyntaxDiagnostic {
            line: unclosed.line,
            column: unclosed.column,
            message: format!(
                "unclosed delimiter '{}': expected '{}'",
                unclosed.ch,
                expected_closing(unclosed.ch)
            ),
        });
    }

    SyntaxReport::from_diagnostics(language, diagnostics)
}

/// MCP ツールの `input_schema`（JSON Schema Draft-07 サブセット）に対して引数を純粋検証する。
///
/// ローカル SLM が誤った型や未知フィールドを生成した際、ストアへディスパッチする前に
/// ローカルで即座に診断を返して自己修正を促すために使用する。
#[must_use]
pub fn validate_tool_arguments(schema: &Value, args: &Value) -> Vec<SyntaxDiagnostic> {
    let mut out = Vec::new();
    validate_schema_node(schema, args, "$", &mut out);
    out
}

fn validate_schema_node(schema: &Value, val: &Value, path: &str, out: &mut Vec<SyntaxDiagnostic>) {
    let Some(schema_obj) = schema.as_object() else {
        return;
    };

    if let Some(expected_type) = schema_obj.get("type").and_then(Value::as_str)
        && !matches_json_type(expected_type, val)
    {
        out.push(SyntaxDiagnostic {
            line: 1,
            column: 1,
            message: format!(
                "{path}: expected type '{expected_type}', got {}",
                json_type_name(val)
            ),
        });
        return;
    }

    if let Some(enum_vals) = schema_obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|candidate| candidate == val)
    {
        out.push(SyntaxDiagnostic {
            line: 1,
            column: 1,
            message: format!("{path}: value {val} is not in permitted enum set"),
        });
    }

    match val {
        Value::Object(map) => {
            if let Some(req_list) = schema_obj.get("required").and_then(Value::as_array) {
                for req_key in req_list.iter().filter_map(Value::as_str) {
                    if !map.contains_key(req_key) {
                        out.push(SyntaxDiagnostic {
                            line: 1,
                            column: 1,
                            message: format!("{path}: missing required property '{req_key}'"),
                        });
                    }
                }
            }

            let props = schema_obj.get("properties").and_then(Value::as_object);
            let disallow_extra =
                schema_obj.get("additionalProperties") == Some(&Value::Bool(false));

            for (k, v) in map {
                let child_path = format!("{path}.{k}");
                if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                    validate_schema_node(prop_schema, v, &child_path, out);
                } else if disallow_extra {
                    out.push(SyntaxDiagnostic {
                        line: 1,
                        column: 1,
                        message: format!("{path}: unknown property '{k}' is not allowed"),
                    });
                }
            }
        }
        Value::Number(n) => {
            if let Some(val_f) = n.as_f64() {
                if let Some(min) = schema_obj.get("minimum").and_then(Value::as_f64)
                    && val_f < min
                {
                    out.push(SyntaxDiagnostic {
                        line: 1,
                        column: 1,
                        message: format!("{path}: value {val_f} is below minimum {min}"),
                    });
                }
                if let Some(max) = schema_obj.get("maximum").and_then(Value::as_f64)
                    && val_f > max
                {
                    out.push(SyntaxDiagnostic {
                        line: 1,
                        column: 1,
                        message: format!("{path}: value {val_f} exceeds maximum {max}"),
                    });
                }
            }
        }
        Value::String(s) => {
            if let Some(max_len) = schema_obj.get("maxLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) > max_len
            {
                out.push(SyntaxDiagnostic {
                    line: 1,
                    column: 1,
                    message: format!(
                        "{path}: string length {} exceeds maxLength {max_len}",
                        s.chars().count()
                    ),
                });
            }
        }
        Value::Array(arr) => {
            if let Some(max_items) = schema_obj.get("maxItems").and_then(Value::as_u64)
                && (arr.len() as u64) > max_items
            {
                out.push(SyntaxDiagnostic {
                    line: 1,
                    column: 1,
                    message: format!(
                        "{path}: array length {} exceeds maxItems {max_items}",
                        arr.len()
                    ),
                });
            }
            if let Some(item_schema) = schema_obj.get("items") {
                for (idx, elem) in arr.iter().enumerate() {
                    let elem_path = format!("{path}[{idx}]");
                    validate_schema_node(item_schema, elem, &elem_path, out);
                }
            }
        }
        _ => {}
    }
}

fn matches_json_type(expected: &str, val: &Value) -> bool {
    match expected {
        "object" => val.is_object(),
        "array" => val.is_array(),
        "string" => val.is_string(),
        "boolean" => val.is_boolean(),
        "integer" => val.is_i64() || val.is_u64(),
        "number" => val.is_number(),
        "null" => val.is_null(),
        _ => true,
    }
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
