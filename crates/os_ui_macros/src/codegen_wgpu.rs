use crate::analyze::AnalyzedComponent;
use crate::codegen_state::item_visibility;
use proc_macro2::TokenStream;
use quote::quote;

/// Stage 3D (Codegen Pass):
/// `#[action(guard = ...)]` の同一 `syn::Expr` AST ノードから、
/// 人間向け Pixel Projection (`project_action_buttons` / `project_view_tree`) を生成する。
pub(crate) fn generate_wgpu_projection(analyzed: &AnalyzedComponent) -> TokenStream {
    let ir = &analyzed.ir;
    let export_vis = item_visibility(&ir.mod_vis);
    let runtime = &ir.runtime_path;
    let state_ident = &ir.state_struct.ident;

    let ui_entries: Vec<TokenStream> = ir
        .actions
        .iter()
        .map(|act| {
            let tool_name = &act.tool_name;
            let label = &act.label;
            let guard_expr = &act.guard_expr;
            quote! {
                {
                    let enabled: bool = (#guard_expr);
                    let node_id = match layer_tag {
                        0 => format!("btn:{}", #tool_name),
                        1 => format!("shadow:btn:{}", #tool_name),
                        other => format!("layer{other}:btn:{}", #tool_name),
                    };
                    #runtime::core_types::ViewNodeIr {
                        id: node_id,
                        kind: "ActionButton".to_string(),
                        label: #label.to_string(),
                        enabled,
                        layer_tag,
                        diff_badge: None,
                        children: Vec::new(),
                    }
                }
            }
        })
        .collect();

    quote! {
        /// Pixel Projection：同一 `guard` 式から各アクションボタンの `ViewNodeIr` を生成する。
        /// `layer_tag` ごとに一意なノード ID（`btn:*` / `shadow:btn:*`）を割り当て、`Taffy` と `SceneIrBuilder` に適合させる。
        #[allow(unused_variables, unused_parens)]
        #export_vis fn project_action_buttons(
            state: &#state_ident,
            computed: &Computed,
            layer_tag: u8,
        ) -> Vec<#runtime::core_types::ViewNodeIr> {
            vec![
                #(#ui_entries),*
            ]
        }

        /// `RetainedLayoutEngine` / `SceneIrBuilder` / `GpuCompositor` へそのまま入力できる
        /// ルート `Panel` 付き `ViewNodeIr` シーンツリーを生成する。
        #[allow(unused_variables)]
        #export_vis fn project_view_tree(
            state: &#state_ident,
            computed: &Computed,
            layer_tag: u8,
            title: &str,
            diff_badge: Option<String>,
        ) -> #runtime::core_types::ViewNodeIr {
            let root_id = match layer_tag {
                0 => format!("root:{DOMAIN_NAME}"),
                1 => format!("shadow:root:{DOMAIN_NAME}"),
                other => format!("layer{other}:root:{DOMAIN_NAME}"),
            };
            #runtime::core_types::ViewNodeIr {
                id: root_id,
                kind: "Panel".to_string(),
                label: title.to_string(),
                enabled: true,
                layer_tag,
                diff_badge,
                children: project_action_buttons(state, computed, layer_tag),
            }
        }
    }
}
