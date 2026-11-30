use crate::analyze::AnalyzedComponent;
use crate::parser::ComputedNodeIr;
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Fields, Ident, Path, Visibility};

pub(crate) fn item_visibility(mod_vis: &Visibility) -> TokenStream {
    match mod_vis {
        Visibility::Public(_) => quote!(pub),
        Visibility::Restricted(res) => quote!(#res),
        Visibility::Inherited => quote!(pub(super)),
    }
}

pub(crate) fn variant_pattern(action_ty: &Ident, variant: &Ident, fields: &Fields) -> TokenStream {
    match fields {
        Fields::Unit => quote!(#action_ty::#variant),
        Fields::Unnamed(_) => quote!(#action_ty::#variant(..)),
        Fields::Named(_) => quote!(#action_ty::#variant { .. }),
    }
}

fn emit_parallel_level(
    level_nodes: &[&ComputedNodeIr],
    runtime: &Path,
) -> (TokenStream, TokenStream) {
    match level_nodes {
        [] => unreachable!("DAG level is always non-empty"),
        [node] => {
            let ident = &node.name;
            let deps = &node.deps;
            (quote!(#ident), quote!(#ident(state #(, &#deps)*)))
        }
        [a, b] => {
            let (pat_a, expr_a) = emit_parallel_level(&[a], runtime);
            let (pat_b, expr_b) = emit_parallel_level(&[b], runtime);
            (
                quote!((#pat_a, #pat_b)),
                quote!(#runtime::workers::parallel_compute_2(|| #expr_a, || #expr_b)),
            )
        }
        [a, b, c] => {
            let (pat_a, expr_a) = emit_parallel_level(&[a], runtime);
            let (pat_b, expr_b) = emit_parallel_level(&[b], runtime);
            let (pat_c, expr_c) = emit_parallel_level(&[c], runtime);
            (
                quote!((#pat_a, #pat_b, #pat_c)),
                quote!(#runtime::workers::parallel_compute_3(|| #expr_a, || #expr_b, || #expr_c)),
            )
        }
        many => {
            let mid = many.len() / 2;
            let (left, right) = many.split_at(mid);
            let (pat_l, expr_l) = emit_parallel_level(left, runtime);
            let (pat_r, expr_r) = emit_parallel_level(right, runtime);
            (
                quote!((#pat_l, #pat_r)),
                quote!(#runtime::workers::parallel_compute_2(|| #expr_l, || #expr_r)),
            )
        }
    }
}

/// Stage 3A & 3B (Codegen Pass):
/// 不変 `State`・`Action` 列挙型・階層化 `Computed` 構造体・`Rayon` 並列 DAG 評価関数・
/// および `check_guard` / `action_side_effect` / `action_tool_name` を生成する。
pub(crate) fn generate_state_and_computed(analyzed: &AnalyzedComponent) -> TokenStream {
    let ir = &analyzed.ir;
    let export_vis = item_visibility(&ir.mod_vis);
    let runtime = &ir.runtime_path;
    let core = &ir.core_path;
    let domain_lit = &ir.domain_name;

    let state_struct = &ir.state_struct;
    let state_ident = &state_struct.ident;
    let action_enum = &ir.action_enum;
    let action_ident = &action_enum.ident;
    let passthrough = &ir.passthrough_items;

    let level_slices: Vec<TokenStream> = analyzed
        .dag_levels
        .iter()
        .map(|lvl| {
            let names: Vec<String> = lvl
                .iter()
                .map(|&idx| ir.computed_nodes[idx].name.to_string())
                .collect();
            quote!(&[#(#names),*])
        })
        .collect();

    let computed_fields: Vec<TokenStream> = ir
        .computed_nodes
        .iter()
        .map(|node| {
            let field_name = &node.name;
            let field_ty = &node.return_ty;
            quote!(#export_vis #field_name: #field_ty)
        })
        .collect();

    let computed_helpers: Vec<TokenStream> = ir
        .computed_nodes
        .iter()
        .map(|node| {
            let fn_item = &node.fn_item;
            quote! {
                #[allow(
                    unused_variables,
                    clippy::trivially_copy_pass_by_ref,
                    clippy::ref_option,
                    clippy::too_many_arguments
                )]
                #fn_item
            }
        })
        .collect();

    let level_eval_stmts: Vec<TokenStream> = analyzed
        .dag_levels
        .iter()
        .map(|lvl| {
            let refs: Vec<&ComputedNodeIr> =
                lvl.iter().map(|&idx| &ir.computed_nodes[idx]).collect();
            let (pat, expr) = emit_parallel_level(&refs, runtime);
            quote!(let #pat = #expr;)
        })
        .collect();

    let computed_field_inits: Vec<&Ident> = ir.computed_nodes.iter().map(|n| &n.name).collect();

    let guard_arms: Vec<TokenStream> = ir
        .actions
        .iter()
        .map(|act| {
            let pat = variant_pattern(action_ident, &act.variant, &act.fields);
            let guard_expr = &act.guard_expr;
            let guard_reason = &act.guard_reason;
            quote! {
                #pat => {
                    if (#guard_expr) {
                        Ok(())
                    } else {
                        Err(#guard_reason.to_string())
                    }
                }
            }
        })
        .collect();

    let side_effect_arms: Vec<TokenStream> = ir
        .actions
        .iter()
        .map(|act| {
            let pat = variant_pattern(action_ident, &act.variant, &act.fields);
            let side_effect = &act.side_effect;
            quote! {
                #pat => #side_effect,
            }
        })
        .collect();

    let tool_name_arms: Vec<TokenStream> = ir
        .actions
        .iter()
        .map(|act| {
            let pat = variant_pattern(action_ident, &act.variant, &act.fields);
            let tool_name = &act.tool_name;
            quote! {
                #pat => #tool_name,
            }
        })
        .collect();

    quote! {
        #(#passthrough)*

        #state_struct

        #action_enum

        /// コンポーネントが属するドメイン名（`kernel:` 名前空間外であることをコンパイル時に検証済み）。
        #export_vis const DOMAIN_NAME: &str = #domain_lit;

        /// Kahn のアルゴリズムで解決した `Computed` DAG のトポロジカル評価階層。
        #export_vis const COMPUTED_DAG_LEVELS: &[&[&str]] = &[
            #(#level_slices),*
        ];

        /// コンパイル時解析済みの `#[computed]` DAG から導出される不変派生状態。
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
        #export_vis struct Computed {
            #(#computed_fields,)*
        }

        #(#computed_helpers)*

        /// `COMPUTED_DAG_LEVELS` の順序に従い、同一階層の依存関係がない `#[computed]` ノードを
        /// `Rayon`（Miri 時は逐次フォールバック）で並列評価する。
        #[allow(unused_variables)]
        #export_vis fn evaluate_computed(state: &#state_ident) -> Computed {
            #(#level_eval_stmts)*
            Computed {
                #(#computed_field_inits,)*
            }
        }

        /// 各アクションの `guard` 式を評価し、`StateDomain::check_guard` 契約に従う判定を返す。
        #[allow(unused_variables, unused_parens)]
        #export_vis fn check_guard(
            state: &#state_ident,
            computed: &Computed,
            action: &#action_ident,
        ) -> Result<(), String> {
            match action {
                #(#guard_arms)*
            }
        }

        /// アクションバリアントに対応する `SideEffectLevel` を返す。
        #export_vis fn action_side_effect(
            action: &#action_ident,
        ) -> #core::SideEffectLevel {
            match action {
                #(#side_effect_arms)*
            }
        }

        /// アクションバリアントに対応する MCP ツール名を返す。
        #export_vis fn action_tool_name(action: &#action_ident) -> &'static str {
            match action {
                #(#tool_name_arms)*
            }
        }
    }
}
