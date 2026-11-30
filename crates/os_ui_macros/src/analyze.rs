use crate::parser::{ActionIr, ComponentIr, ComputedNodeIr};
use std::collections::{HashMap, HashSet};
use syn::{FnArg, Pat};

/// Stage 2 (Analyze Pass) 完了済みのコンポーネント表現。
/// `dag_levels` には依存関係のない同一階層 `#[computed]` ノードのインデックス群が格納される。
pub(crate) struct AnalyzedComponent {
    pub(crate) ir: ComponentIr,
    pub(crate) dag_levels: Vec<Vec<usize>>,
}

/// 依存元インデックスから依存先インデックスを解決し、Kahn のアルゴリズムで
/// トポロジカル階層化と循環参照検出を実行する。
pub(crate) fn analyze_component(ir: ComponentIr) -> syn::Result<AnalyzedComponent> {
    if ir.domain_name.trim().is_empty() {
        return Err(syn::Error::new(
            ir.domain_span,
            "#[ui_component] domain name must not be empty",
        ));
    }
    if ir.domain_name.contains("kernel:") {
        return Err(syn::Error::new(
            ir.domain_span,
            "#[ui_component] domain name must not use reserved 'kernel:' namespace",
        ));
    }

    let dag_levels = analyze_computed_dag(&ir.computed_nodes)?;
    analyze_actions(&ir.actions)?;

    Ok(AnalyzedComponent { ir, dag_levels })
}

fn analyze_computed_dag(nodes: &[ComputedNodeIr]) -> syn::Result<Vec<Vec<usize>>> {
    let mut name_to_idx = HashMap::with_capacity(nodes.len());
    for (idx, node) in nodes.iter().enumerate() {
        let name = node.name.to_string();
        if name_to_idx.insert(name.clone(), idx).is_some() {
            return Err(syn::Error::new(
                node.name.span(),
                format!("duplicate #[computed] function '{name}'"),
            ));
        }
    }

    let n = nodes.len();
    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (idx, node) in nodes.iter().enumerate() {
        validate_computed_signature(node)?;

        let mut seen_deps = HashSet::new();
        for dep_ident in &node.deps {
            let dep_name = dep_ident.to_string();
            if !seen_deps.insert(dep_name.clone()) {
                return Err(syn::Error::new(
                    dep_ident.span(),
                    format!(
                        "duplicate dependency '{dep_name}' in #[computed] '{}'",
                        node.name
                    ),
                ));
            }
            if *dep_ident == node.name {
                return Err(syn::Error::new(
                    dep_ident.span(),
                    format!(
                        "cyclic #[computed] dependency detected: '{}' depends on itself",
                        node.name
                    ),
                ));
            }
            let Some(&dep_idx) = name_to_idx.get(&dep_name) else {
                return Err(syn::Error::new(
                    dep_ident.span(),
                    format!(
                        "unknown #[computed] dependency '{dep_name}' in '{}'",
                        node.name
                    ),
                ));
            };
            dependents[dep_idx].push(idx);
            in_degree[idx] += 1;
        }
    }

    let mut current_level: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut levels = Vec::new();
    let mut scheduled = 0usize;

    while !current_level.is_empty() {
        let mut next_level = Vec::new();
        for &u in &current_level {
            scheduled += 1;
            for &v in &dependents[u] {
                in_degree[v] -= 1;
                if in_degree[v] == 0 {
                    next_level.push(v);
                }
            }
        }
        next_level.sort_unstable();
        levels.push(current_level);
        current_level = next_level;
    }

    if scheduled != n {
        let cyclic_nodes: Vec<String> = (0..n)
            .filter(|&i| in_degree[i] > 0)
            .map(|i| nodes[i].name.to_string())
            .collect();
        let first_cyclic_idx = (0..n).find(|&i| in_degree[i] > 0).unwrap_or(0);
        return Err(syn::Error::new(
            nodes[first_cyclic_idx].attr_span,
            format!(
                "cyclic #[computed] dependency detected involving: {}",
                cyclic_nodes.join(", ")
            ),
        ));
    }

    Ok(levels)
}

fn validate_computed_signature(node: &ComputedNodeIr) -> syn::Result<()> {
    let inputs = &node.fn_item.sig.inputs;
    let expected_len = 1 + node.deps.len();
    if inputs.len() != expected_len {
        return Err(syn::Error::new(
            node.fn_item.sig.ident.span(),
            format!(
                "#[computed] '{}' declares {} dep(s) so it must take {} parameter(s) (state + deps), found {}",
                node.name,
                node.deps.len(),
                expected_len,
                inputs.len()
            ),
        ));
    }

    for arg in inputs {
        if let FnArg::Receiver(recv) = arg {
            return Err(syn::Error::new(
                recv.self_token.span,
                "#[computed] functions must not take 'self'",
            ));
        }
    }

    for (dep_idx, dep_ident) in node.deps.iter().enumerate() {
        let FnArg::Typed(pat_ty) = &inputs[1 + dep_idx] else {
            continue;
        };
        let Pat::Ident(pat_ident) = pat_ty.pat.as_ref() else {
            return Err(syn::Error::new(
                node.fn_item.sig.ident.span(),
                format!(
                    "parameter #{} of #[computed] '{}' must be named '{dep_ident}'",
                    2 + dep_idx,
                    node.name
                ),
            ));
        };
        if pat_ident.ident != *dep_ident {
            return Err(syn::Error::new(
                pat_ident.ident.span(),
                format!(
                    "parameter '{}' does not match declared dependency '{dep_ident}' in #[computed] '{}'",
                    pat_ident.ident, node.name
                ),
            ));
        }
    }

    Ok(())
}

fn analyze_actions(actions: &[ActionIr]) -> syn::Result<()> {
    let mut seen_tools = HashSet::with_capacity(actions.len());
    for action in actions {
        let tool = action.tool_name.value();
        if tool.trim().is_empty() {
            return Err(syn::Error::new(
                action.tool_name.span(),
                "#[action] tool name must not be empty",
            ));
        }
        // ADR-0019: "kernel:" は Secure Chrome 予約名前空間。アプリ/AI由来ノードの生成元でのみ遮断する。
        if tool.contains("kernel:") {
            return Err(syn::Error::new(
                action.tool_name.span(),
                "MCP tool name must not use reserved 'kernel:' namespace",
            ));
        }
        if !seen_tools.insert(tool.clone()) {
            return Err(syn::Error::new(
                action.tool_name.span(),
                format!("duplicate MCP tool name '{tool}' in #[actions]"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ComponentArgs, parse_component};
    use proc_macro2::TokenStream;
    use quote::quote;

    fn parse_and_analyze(attr: TokenStream, item: TokenStream) -> syn::Result<AnalyzedComponent> {
        let args: ComponentArgs = syn::parse2(attr)?;
        let module: syn::ItemMod = syn::parse2(item)?;
        let ir = parse_component(args, module)?;
        analyze_component(ir)
    }

    #[test]
    fn diamond_and_wide_dag_layering() {
        let analyzed = parse_and_analyze(
            quote! { domain = "diamond" },
            quote! {
                pub mod diamond_comp {
                    #[state]
                    pub struct S { pub x: i32 }

                    #[computed]
                    fn a(s: &S) -> i32 { s.x + 1 }

                    #[computed]
                    fn b(s: &S) -> i32 { s.x + 2 }

                    #[computed]
                    fn e(s: &S) -> i32 { s.x + 3 }

                    #[computed]
                    fn f(s: &S) -> i32 { s.x + 4 }

                    #[computed(deps(a, b))]
                    fn c(_s: &S, a: &i32, b: &i32) -> i32 { *a + *b }

                    #[computed(deps(c, e, f))]
                    fn d(_s: &S, c: &i32, e: &i32, f: &i32) -> i32 { *c + *e + *f }

                    #[actions]
                    pub enum A {
                        #[action(
                            tool = "diamond.ping",
                            label = "Ping",
                            description = "Ping",
                            side_effect = SideEffectLevel::ReadOnly,
                            guard = true,
                            guard_reason = "ok",
                            schema = json!({}),
                        )]
                        Ping,
                    }
                }
            },
        )
        .expect("diamond DAG should analyze cleanly");

        let level_names: Vec<Vec<String>> = analyzed
            .dag_levels
            .iter()
            .map(|lvl| {
                lvl.iter()
                    .map(|&idx| analyzed.ir.computed_nodes[idx].name.to_string())
                    .collect()
            })
            .collect();

        assert_eq!(
            level_names,
            vec![vec!["a", "b", "e", "f"], vec!["c"], vec!["d"],]
        );
    }

    #[test]
    fn rejects_self_two_node_and_three_node_cycles() {
        let self_cycle = parse_and_analyze(
            quote! {},
            quote! {
                pub mod c {
                    #[state] pub struct S {}
                    #[computed(deps(a))]
                    fn a(_s: &S, a: &i32) -> i32 { *a }
                    #[actions] pub enum A {
                        #[action(tool = "c.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        let self_err = self_cycle.err().expect("self cycle must fail").to_string();
        assert!(self_err.contains("cyclic"), "unexpected err: {self_err}");

        let two_cycle = parse_and_analyze(
            quote! {},
            quote! {
                pub mod c2 {
                    #[state] pub struct S {}
                    #[computed(deps(b))]
                    fn a(_s: &S, b: &i32) -> i32 { *b }
                    #[computed(deps(a))]
                    fn b(_s: &S, a: &i32) -> i32 { *a }
                    #[actions] pub enum A {
                        #[action(tool = "c2.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        let two_err = two_cycle.err().expect("2-node cycle must fail").to_string();
        assert!(two_err.contains("cyclic"), "unexpected err: {two_err}");

        let three_cycle = parse_and_analyze(
            quote! {},
            quote! {
                pub mod c3 {
                    #[state] pub struct S {}
                    #[computed(deps(c))]
                    fn a(_s: &S, c: &i32) -> i32 { *c }
                    #[computed(deps(a))]
                    fn b(_s: &S, a: &i32) -> i32 { *a }
                    #[computed(deps(b))]
                    fn c(_s: &S, b: &i32) -> i32 { *b }
                    #[actions] pub enum A {
                        #[action(tool = "c3.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        let three_err = three_cycle
            .err()
            .expect("3-node cycle must fail")
            .to_string();
        assert!(three_err.contains("cyclic"), "unexpected err: {three_err}");
    }

    #[test]
    fn rejects_unknown_dep_and_signature_mismatch() {
        let unknown = parse_and_analyze(
            quote! {},
            quote! {
                pub mod u {
                    #[state] pub struct S {}
                    #[computed(deps(missing))]
                    fn a(_s: &S, missing: &i32) -> i32 { *missing }
                    #[actions] pub enum A {
                        #[action(tool = "u.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(unknown.is_err());

        let mismatch = parse_and_analyze(
            quote! {},
            quote! {
                pub mod m {
                    #[state] pub struct S {}
                    #[computed]
                    fn base(_s: &S) -> i32 { 1 }
                    #[computed(deps(base))]
                    fn derived(_s: &S, wrong_name: &i32) -> i32 { *wrong_name }
                    #[actions] pub enum A {
                        #[action(tool = "m.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(mismatch.is_err());
    }

    #[test]
    fn rejects_duplicates_missing_markers_and_reserved_kernel_namespace() {
        let dup_computed = parse_and_analyze(
            quote! {},
            quote! {
                pub mod d1 {
                    #[state] pub struct S {}
                    #[computed] fn same(_s: &S) -> i32 { 1 }
                    #[computed] fn same(_s: &S) -> i32 { 2 }
                    #[actions] pub enum A {
                        #[action(tool = "d1.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(dup_computed.is_err());

        let dup_tool = parse_and_analyze(
            quote! {},
            quote! {
                pub mod d2 {
                    #[state] pub struct S {}
                    #[actions] pub enum A {
                        #[action(tool = "d2.same", label = "P1", description = "P1", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P1,
                        #[action(tool = "d2.same", label = "P2", description = "P2", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P2,
                    }
                }
            },
        );
        assert!(dup_tool.is_err());

        let spoof_tool = parse_and_analyze(
            quote! {},
            quote! {
                pub mod d3 {
                    #[state] pub struct S {}
                    #[actions] pub enum A {
                        #[action(tool = "kernel:spoof", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(spoof_tool.is_err());

        let spoof_domain = parse_and_analyze(
            quote! { domain = "kernel:override" },
            quote! {
                pub mod d4 {
                    #[state] pub struct S {}
                    #[actions] pub enum A {
                        #[action(tool = "d4.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(spoof_domain.is_err());

        let missing_state = parse_and_analyze(
            quote! {},
            quote! {
                pub mod d5 {
                    #[actions] pub enum A {
                        #[action(tool = "d5.p", label = "P", description = "P", side_effect = SideEffectLevel::ReadOnly, guard = true, guard_reason = "ok", schema = json!({}))]
                        P,
                    }
                }
            },
        );
        assert!(missing_state.is_err());

        let missing_actions = parse_and_analyze(
            quote! {},
            quote! {
                pub mod d6 {
                    #[state] pub struct S {}
                }
            },
        );
        assert!(missing_actions.is_err());
    }

    #[test]
    fn component_args_core_path_default_override_and_duplicate() {
        let defaults: ComponentArgs = syn::parse2(quote! { domain = "d" }).unwrap();
        let core = &defaults.core;
        assert_eq!(
            quote!(#core).to_string(),
            quote!(::penumbra_core).to_string()
        );
        let runtime = &defaults.runtime;
        assert_eq!(quote!(#runtime).to_string(), "crate");

        let overridden: ComponentArgs =
            syn::parse2(quote! { core = my_facade::core, runtime = my_runtime }).unwrap();
        let core = &overridden.core;
        assert_eq!(
            quote!(#core).to_string(),
            quote!(my_facade::core).to_string()
        );

        let duplicate = syn::parse2::<ComponentArgs>(quote! { core = a, core = b });
        let err = duplicate.err().expect("duplicate 'core' must be rejected");
        assert!(err.to_string().contains("duplicate 'core'"));
    }
}
