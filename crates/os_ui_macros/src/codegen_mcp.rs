use crate::analyze::AnalyzedComponent;
use crate::codegen_state::item_visibility;
use proc_macro2::TokenStream;
use quote::quote;

/// Stage 3C (Codegen Pass):
/// `#[action(guard = ...)]` の同一 `syn::Expr` AST ノードから、
/// AI 向け Semantic Projection (`project_mcp_tools`) を生成する。
pub(crate) fn generate_mcp_projection(analyzed: &AnalyzedComponent) -> TokenStream {
    let ir = &analyzed.ir;
    let export_vis = item_visibility(&ir.mod_vis);
    let runtime = &ir.runtime_path;
    let state_ident = &ir.state_struct.ident;

    let mcp_entries: Vec<TokenStream> = ir
        .actions
        .iter()
        .map(|act| {
            let tool_name = &act.tool_name;
            let description = &act.description;
            let side_effect = &act.side_effect;
            let guard_expr = &act.guard_expr;
            let guard_reason = &act.guard_reason;
            let schema_expr = &act.schema_expr;
            quote! {
                {
                    let passed: bool = (#guard_expr);
                    #runtime::core_types::McpToolSpec {
                        name: #tool_name.to_string(),
                        description: #description.to_string(),
                        side_effect: #side_effect,
                        input_schema: #schema_expr,
                        guard_passed: passed,
                        guard_reason: if passed {
                            None
                        } else {
                            Some(#guard_reason.to_string())
                        },
                    }
                }
            }
        })
        .collect();

    quote! {
        /// Semantic Projection：同一 `guard` 式を評価して AI 向け MCP ツール定義を生成する。
        #[allow(unused_variables, unused_parens)]
        #export_vis fn project_mcp_tools(
            state: &#state_ident,
            computed: &Computed,
        ) -> Vec<#runtime::core_types::McpToolSpec> {
            vec![
                #(#mcp_entries),*
            ]
        }
    }
}
