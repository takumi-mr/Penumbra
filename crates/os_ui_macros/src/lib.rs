mod analyze;
mod codegen_mcp;
mod codegen_state;
mod codegen_wgpu;
mod parser;

use proc_macro::TokenStream;
use quote::quote;
use std::collections::HashSet;
use syn::parse::{Parse, ParseStream};
use syn::{Expr, Ident, ItemMod, LitStr, Path, Token, Type, braced, parse_macro_input};

/// 4段階コンパイルパイプライン（Parse → Analyze DAG/Security → Codegen State/Computed/MCP/wgpu）
/// を備えた宣言的 UI コンポーネント属性マクロ。
#[proc_macro_attribute]
pub fn ui_component(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as parser::ComponentArgs);
    let item_mod = parse_macro_input!(item as ItemMod);

    let analyzed =
        match parser::parse_component(args, item_mod).and_then(analyze::analyze_component) {
            Ok(ok) => ok,
            Err(err) => return err.to_compile_error().into(),
        };

    let state_and_computed = codegen_state::generate_state_and_computed(&analyzed);
    let mcp_projection = codegen_mcp::generate_mcp_projection(&analyzed);
    let wgpu_projection = codegen_wgpu::generate_wgpu_projection(&analyzed);

    let mod_attrs = &analyzed.ir.mod_attrs;
    let mod_vis = &analyzed.ir.mod_vis;
    let mod_ident = &analyzed.ir.mod_ident;

    let expanded = quote! {
        #(#mod_attrs)*
        #mod_vis mod #mod_ident {
            #state_and_computed
            #mcp_projection
            #wgpu_projection
        }
    };

    expanded.into()
}

/// Dual Projection の単一アクション仕様（Parse Pass の中間表現 `ComponentIR`）。
struct DualActionIr {
    variant: Ident,
    tool_name: LitStr,
    label: LitStr,
    description: LitStr,
    side_effect: Expr,
    guard_expr: Expr,
    guard_reason: LitStr,
    schema_expr: Expr,
}

struct DualProjectionInput {
    module_ident: Ident,
    /// 純粋コア型を公開するクレートのパス（既定: `::penumbra_core`、ADR-0032）。
    core_path: Path,
    state_ty: Type,
    computed_ty: Type,
    action_ty: Type,
    actions: Vec<DualActionIr>,
}

impl Parse for DualProjectionInput {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut module_ident = None;
        let mut core_path = None;
        let mut state_ty = None;
        let mut computed_ty = None;
        let mut action_ty = None;
        let mut actions = Vec::new();

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![:]>()?;
            match key.to_string().as_str() {
                "module" => {
                    module_ident = Some(input.parse()?);
                    let _ = input.parse::<Token![,]>();
                }
                "core" => {
                    if core_path.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate 'core' field in define_dual_actions!",
                        ));
                    }
                    core_path = Some(input.parse()?);
                    let _ = input.parse::<Token![,]>();
                }
                "state" => {
                    state_ty = Some(input.parse()?);
                    let _ = input.parse::<Token![,]>();
                }
                "computed" => {
                    computed_ty = Some(input.parse()?);
                    let _ = input.parse::<Token![,]>();
                }
                "action" => {
                    action_ty = Some(input.parse()?);
                    let _ = input.parse::<Token![,]>();
                }
                "actions" => {
                    let content;
                    braced!(content in input);
                    while !content.is_empty() {
                        actions.push(content.parse::<DualActionIr>()?);
                        let _ = content.parse::<Token![,]>();
                    }
                    let _ = input.parse::<Token![,]>();
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown field '{other}' in define_dual_actions!"),
                    ));
                }
            }
        }

        Ok(Self {
            module_ident: module_ident.ok_or_else(|| input.error("missing 'module' field"))?,
            core_path: core_path.unwrap_or_else(parser::default_core_path),
            state_ty: state_ty.ok_or_else(|| input.error("missing 'state' field"))?,
            computed_ty: computed_ty.ok_or_else(|| input.error("missing 'computed' field"))?,
            action_ty: action_ty.ok_or_else(|| input.error("missing 'action' field"))?,
            actions,
        })
    }
}

impl Parse for DualActionIr {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let variant: Ident = input.parse()?;
        let content;
        braced!(content in input);

        let mut tool_name = None;
        let mut label = None;
        let mut description = None;
        let mut side_effect = None;
        let mut guard_expr = None;
        let mut guard_reason = None;
        let mut schema_expr = None;

        while !content.is_empty() {
            let key: Ident = content.parse()?;
            content.parse::<Token![:]>()?;
            match key.to_string().as_str() {
                "tool" => tool_name = Some(content.parse()?),
                "label" => label = Some(content.parse()?),
                "description" => description = Some(content.parse()?),
                "side_effect" => side_effect = Some(content.parse()?),
                "guard" => guard_expr = Some(content.parse()?),
                "guard_reason" => guard_reason = Some(content.parse()?),
                "schema" => schema_expr = Some(content.parse()?),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown action field '{other}'"),
                    ));
                }
            }
            let _ = content.parse::<Token![,]>();
        }

        Ok(Self {
            variant,
            tool_name: tool_name.ok_or_else(|| content.error("missing 'tool'"))?,
            label: label.ok_or_else(|| content.error("missing 'label'"))?,
            description: description.ok_or_else(|| content.error("missing 'description'"))?,
            side_effect: side_effect.ok_or_else(|| content.error("missing 'side_effect'"))?,
            guard_expr: guard_expr.ok_or_else(|| content.error("missing 'guard'"))?,
            guard_reason: guard_reason.ok_or_else(|| content.error("missing 'guard_reason'"))?,
            schema_expr: schema_expr.ok_or_else(|| content.error("missing 'schema'"))?,
        })
    }
}

/// 設計書 5.2 の Multi-Target Codegen マクロ。
///
/// 1. Parse Pass: 宣言的 DSL を `DualProjectionInput` (`ComponentIR`) へパース
/// 2. Analyze Pass: ツール名の重複検出・整合性検証
/// 3. Codegen Pass: **全く同一の `guard: syn::Expr` AST ノード** から以下を同時生成する：
///    - `check_guard(state, computed, action)`
///    - `project_mcp_tools(state, computed)`（AI向け Semantic Projection）
///    - `project_action_buttons(state, computed, layer_tag)`（人間向け Pixel Projection）
///
/// これにより UI のボタン有効/無効条件と MCP ツール活性条件の仕様一致をコンパイル時に保証する。
#[proc_macro]
pub fn define_dual_actions(input: TokenStream) -> TokenStream {
    let parsed = parse_macro_input!(input as DualProjectionInput);

    // Analyze Pass: ツール名とバリアント名の重複をコンパイルエラーで検出
    let mut seen_tools = HashSet::new();
    let mut seen_variants = HashSet::new();
    for act in &parsed.actions {
        let tname = act.tool_name.value();
        if !seen_tools.insert(tname.clone()) {
            return syn::Error::new(
                act.tool_name.span(),
                format!("duplicate MCP tool name '{tname}' in define_dual_actions!"),
            )
            .to_compile_error()
            .into();
        }
        let vname = act.variant.to_string();
        if !seen_variants.insert(vname.clone()) {
            return syn::Error::new(
                act.variant.span(),
                format!("duplicate action variant '{vname}' in define_dual_actions!"),
            )
            .to_compile_error()
            .into();
        }
    }

    let mod_ident = &parsed.module_ident;
    let core = &parsed.core_path;
    let state_ty = &parsed.state_ty;
    let computed_ty = &parsed.computed_ty;
    let action_ty = &parsed.action_ty;

    let mut guard_match_arms = Vec::new();
    let mut mcp_entries = Vec::new();
    let mut ui_entries = Vec::new();

    for act in &parsed.actions {
        let variant = &act.variant;
        let tool_name = &act.tool_name;
        let label = &act.label;
        let description = &act.description;
        let side_effect = &act.side_effect;
        let guard_expr = &act.guard_expr;
        let guard_reason = &act.guard_reason;
        let schema_expr = &act.schema_expr;

        // 1) ランタイムガード検証コード（同一 guard_expr AST）
        guard_match_arms.push(quote! {
            #action_ty::#variant { .. } => {
                if (#guard_expr) {
                    Ok(())
                } else {
                    Err(#guard_reason.to_string())
                }
            }
        });

        // 2) MCP Semantic Projection（同一 guard_expr AST）
        mcp_entries.push(quote! {
            {
                let passed: bool = (#guard_expr);
                #core::McpToolSpec {
                    name: #tool_name.to_string(),
                    description: #description.to_string(),
                    side_effect: #side_effect,
                    input_schema: #schema_expr,
                    guard_passed: passed,
                    guard_reason: if passed { None } else { Some(#guard_reason.to_string()) },
                }
            }
        });

        // 3) UI Pixel Projection（同一 guard_expr AST を enabled へ直接展開）
        ui_entries.push(quote! {
            {
                let enabled: bool = (#guard_expr);
                let node_id = match layer_tag {
                    0 => format!("btn:{}", #tool_name),
                    1 => format!("shadow:btn:{}", #tool_name),
                    other => format!("layer{other}:btn:{}", #tool_name),
                };
                #core::ViewNodeIr {
                    id: node_id,
                    kind: "ActionButton".to_string(),
                    label: #label.to_string(),
                    enabled,
                    layer_tag,
                    diff_badge: None,
                    children: Vec::new(),
                }
            }
        });
    }

    let expanded = quote! {
        pub mod #mod_ident {
            use super::*;

            #[allow(unused_variables)]
            pub fn check_guard(
                state: &#state_ty,
                computed: &#computed_ty,
                action: &#action_ty,
            ) -> Result<(), String> {
                match action {
                    #(#guard_match_arms)*
                }
            }

            #[allow(unused_variables)]
            pub fn project_mcp_tools(
                state: &#state_ty,
                computed: &#computed_ty,
            ) -> Vec<#core::McpToolSpec> {
                vec![
                    #(#mcp_entries),*
                ]
            }

            #[allow(unused_variables)]
            pub fn project_action_buttons(
                state: &#state_ty,
                computed: &#computed_ty,
                layer_tag: u8,
            ) -> Vec<#core::ViewNodeIr> {
                vec![
                    #(#ui_entries),*
                ]
            }
        }
    };

    expanded.into()
}
