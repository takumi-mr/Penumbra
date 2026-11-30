use proc_macro2::Span;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{
    Attribute, Expr, Fields, Ident, Item, ItemEnum, ItemFn, ItemMod, ItemStruct, LitStr, Meta,
    Path, ReturnType, Token, Type, Visibility, parenthesized, parse_quote,
};

/// 純粋コア型を参照する既定のクレートパス（ADR-0032）。
pub(crate) fn default_core_path() -> Path {
    parse_quote!(::penumbra_core)
}

/// `#[ui_component(...)]` モジュール属性の引数。
pub(crate) struct ComponentArgs {
    pub(crate) domain: Option<LitStr>,
    /// 並列 `Computed` ヘルパー（`workers::parallel_compute_*`）を持つランタイムクレートのパス（既定: `crate`）。
    pub(crate) runtime: Path,
    /// 純粋コア型（`McpToolSpec` / `ViewNodeIr` / `SideEffectLevel`）を公開するクレートのパス
    /// （既定: `::penumbra_core`、ADR-0032）。
    pub(crate) core: Path,
}

impl Parse for ComponentArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut domain = None;
        let mut runtime = None;
        let mut core = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "domain" => {
                    if domain.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate 'domain' argument in #[ui_component]",
                        ));
                    }
                    domain = Some(input.parse()?);
                }
                "runtime" => {
                    if runtime.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate 'runtime' argument in #[ui_component]",
                        ));
                    }
                    runtime = Some(input.parse()?);
                }
                "core" => {
                    if core.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate 'core' argument in #[ui_component]",
                        ));
                    }
                    core = Some(input.parse()?);
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown argument '{other}' in #[ui_component]"),
                    ));
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            domain,
            runtime: runtime.unwrap_or_else(|| parse_quote!(crate)),
            core: core.unwrap_or_else(default_core_path),
        })
    }
}

/// `#[computed]` または `#[computed(deps(a, b, ...))]` 関数の Parse Pass 中間表現。
pub(crate) struct ComputedNodeIr {
    pub(crate) attr_span: Span,
    pub(crate) name: Ident,
    pub(crate) return_ty: Type,
    pub(crate) deps: Vec<Ident>,
    pub(crate) fn_item: ItemFn,
}

/// `#[action(...)]` バリアント仕様の Parse Pass 中間表現。
pub(crate) struct ActionIr {
    pub(crate) variant: Ident,
    pub(crate) fields: Fields,
    pub(crate) tool_name: LitStr,
    pub(crate) label: LitStr,
    pub(crate) description: LitStr,
    pub(crate) side_effect: Expr,
    pub(crate) guard_expr: Expr,
    pub(crate) guard_reason: LitStr,
    pub(crate) schema_expr: Expr,
}

/// Stage 1 (Parse Pass) が生成する `#[ui_component]` コンポーネント中間表現。
pub(crate) struct ComponentIr {
    pub(crate) mod_vis: Visibility,
    pub(crate) mod_ident: Ident,
    pub(crate) mod_attrs: Vec<Attribute>,
    pub(crate) domain_name: String,
    pub(crate) domain_span: Span,
    pub(crate) runtime_path: Path,
    pub(crate) core_path: Path,
    pub(crate) state_struct: ItemStruct,
    pub(crate) action_enum: ItemEnum,
    pub(crate) actions: Vec<ActionIr>,
    pub(crate) computed_nodes: Vec<ComputedNodeIr>,
    pub(crate) passthrough_items: Vec<Item>,
}

struct ComputedAttrArgs {
    deps: Vec<Ident>,
}

impl Parse for ComputedAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut deps = Vec::new();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            match key.to_string().as_str() {
                "deps" => {
                    let content;
                    parenthesized!(content in input);
                    while !content.is_empty() {
                        deps.push(content.parse::<Ident>()?);
                        if !content.is_empty() {
                            content.parse::<Token![,]>()?;
                        }
                    }
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown argument '{other}' in #[computed(...)], expected 'deps(...)'"
                        ),
                    ));
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self { deps })
    }
}

struct ActionAttrArgs {
    tool_name: LitStr,
    label: LitStr,
    description: LitStr,
    side_effect: Expr,
    guard_expr: Expr,
    guard_reason: LitStr,
    schema_expr: Expr,
}

impl Parse for ActionAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut tool_name = None;
        let mut label = None;
        let mut description = None;
        let mut side_effect = None;
        let mut guard_expr = None;
        let mut guard_reason = None;
        let mut schema_expr = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "tool" => tool_name = Some(input.parse()?),
                "label" => label = Some(input.parse()?),
                "description" => description = Some(input.parse()?),
                "side_effect" => side_effect = Some(input.parse()?),
                "guard" => guard_expr = Some(input.parse()?),
                "guard_reason" => guard_reason = Some(input.parse()?),
                "schema" => schema_expr = Some(input.parse()?),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown action field '{other}' in #[action(...)]"),
                    ));
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            tool_name: tool_name.ok_or_else(|| input.error("missing 'tool' in #[action(...)]"))?,
            label: label.ok_or_else(|| input.error("missing 'label' in #[action(...)]"))?,
            description: description
                .ok_or_else(|| input.error("missing 'description' in #[action(...)]"))?,
            side_effect: side_effect
                .ok_or_else(|| input.error("missing 'side_effect' in #[action(...)]"))?,
            guard_expr: guard_expr
                .ok_or_else(|| input.error("missing 'guard' in #[action(...)]"))?,
            guard_reason: guard_reason
                .ok_or_else(|| input.error("missing 'guard_reason' in #[action(...)]"))?,
            schema_expr: schema_expr
                .ok_or_else(|| input.error("missing 'schema' in #[action(...)]"))?,
        })
    }
}

fn take_marker_attr(attrs: &mut Vec<Attribute>, name: &str) -> Option<Attribute> {
    let idx = attrs.iter().position(|attr| attr.path().is_ident(name))?;
    Some(attrs.remove(idx))
}

fn parse_computed_fn(
    mut fn_item: ItemFn,
    computed_attr: &Attribute,
) -> syn::Result<ComputedNodeIr> {
    let attr_span = computed_attr.span();
    if let Some(async_tok) = fn_item.sig.asyncness {
        return Err(syn::Error::new(
            async_tok.span(),
            "#[computed] functions must be synchronous and pure",
        ));
    }

    let deps = match &computed_attr.meta {
        Meta::Path(_) => Vec::new(),
        Meta::List(list) => syn::parse2::<ComputedAttrArgs>(list.tokens.clone())?.deps,
        Meta::NameValue(nv) => {
            return Err(syn::Error::new(
                nv.span(),
                "expected #[computed] or #[computed(deps(...))]",
            ));
        }
    };

    let return_ty = match &fn_item.sig.output {
        ReturnType::Type(_, ty) => (**ty).clone(),
        ReturnType::Default => {
            return Err(syn::Error::new(
                fn_item.sig.ident.span(),
                "#[computed] function must specify an explicit return type",
            ));
        }
    };

    // Strip any extra #[computed] markers if accidentally repeated; duplicates are invalid.
    if let Some(extra) = take_marker_attr(&mut fn_item.attrs, "computed") {
        return Err(syn::Error::new(
            extra.span(),
            "duplicate #[computed] attribute on the same function",
        ));
    }

    Ok(ComputedNodeIr {
        attr_span,
        name: fn_item.sig.ident.clone(),
        return_ty,
        deps,
        fn_item,
    })
}

fn parse_actions_enum(mut item_enum: ItemEnum) -> syn::Result<(ItemEnum, Vec<ActionIr>)> {
    if let Some(extra) = take_marker_attr(&mut item_enum.attrs, "actions") {
        return Err(syn::Error::new(
            extra.span(),
            "duplicate #[actions] attribute on the same enum",
        ));
    }

    let mut actions = Vec::with_capacity(item_enum.variants.len());
    for variant in &mut item_enum.variants {
        let Some(action_attr) = take_marker_attr(&mut variant.attrs, "action") else {
            return Err(syn::Error::new(
                variant.ident.span(),
                "every variant in an #[actions] enum must have an #[action(...)] attribute",
            ));
        };
        if let Some(extra) = take_marker_attr(&mut variant.attrs, "action") {
            return Err(syn::Error::new(
                extra.span(),
                "duplicate #[action] attribute on the same variant",
            ));
        }
        let tokens = match action_attr.meta {
            Meta::List(list) => list.tokens,
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "expected #[action(tool = ..., label = ..., ...)]",
                ));
            }
        };
        let parsed: ActionAttrArgs = syn::parse2(tokens)?;
        actions.push(ActionIr {
            variant: variant.ident.clone(),
            fields: variant.fields.clone(),
            tool_name: parsed.tool_name,
            label: parsed.label,
            description: parsed.description,
            side_effect: parsed.side_effect,
            guard_expr: parsed.guard_expr,
            guard_reason: parsed.guard_reason,
            schema_expr: parsed.schema_expr,
        });
    }

    Ok((item_enum, actions))
}

/// Stage 1 (Parse Pass): モジュール内の `#[state]` / `#[computed]` / `#[actions]` を
/// `ComponentIr` AST へ変換する。
pub(crate) fn parse_component(args: ComponentArgs, item_mod: ItemMod) -> syn::Result<ComponentIr> {
    let mod_span = item_mod.ident.span();
    let Some((_, items)) = item_mod.content else {
        return Err(syn::Error::new(
            mod_span,
            "#[ui_component] requires an inline module body `{ ... }`",
        ));
    };

    let (domain_name, domain_span) = match args.domain {
        Some(lit) => (lit.value(), lit.span()),
        None => (item_mod.ident.to_string(), mod_span),
    };

    let mut state_struct: Option<ItemStruct> = None;
    let mut action_enum_and_specs: Option<(ItemEnum, Vec<ActionIr>)> = None;
    let mut computed_nodes = Vec::new();
    let mut passthrough_items = Vec::new();

    for item in items {
        match item {
            Item::Struct(mut item_struct)
                if item_struct
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("state")) =>
            {
                let first_attr = take_marker_attr(&mut item_struct.attrs, "state");
                if let Some(extra) = take_marker_attr(&mut item_struct.attrs, "state") {
                    return Err(syn::Error::new(
                        extra.span(),
                        "duplicate #[state] attribute on struct",
                    ));
                }
                if state_struct.is_some() {
                    let span = first_attr.map_or_else(|| item_struct.ident.span(), |a| a.span());
                    return Err(syn::Error::new(
                        span,
                        "#[ui_component] module must contain at most one #[state] struct",
                    ));
                }
                state_struct = Some(item_struct);
            }
            Item::Enum(mut item_enum)
                if item_enum
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("actions")) =>
            {
                let first_attr = take_marker_attr(&mut item_enum.attrs, "actions");
                if action_enum_and_specs.is_some() {
                    let span = first_attr.map_or_else(|| item_enum.ident.span(), |a| a.span());
                    return Err(syn::Error::new(
                        span,
                        "#[ui_component] module must contain at most one #[actions] enum",
                    ));
                }
                action_enum_and_specs = Some(parse_actions_enum(item_enum)?);
            }
            Item::Fn(mut item_fn)
                if item_fn
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("computed")) =>
            {
                if let Some(attr) = take_marker_attr(&mut item_fn.attrs, "computed") {
                    computed_nodes.push(parse_computed_fn(item_fn, &attr)?);
                }
            }
            other => passthrough_items.push(other),
        }
    }

    let state_struct = state_struct.ok_or_else(|| {
        syn::Error::new(
            mod_span,
            "#[ui_component] module is missing a #[state] struct",
        )
    })?;
    let (action_enum, actions) = action_enum_and_specs.ok_or_else(|| {
        syn::Error::new(
            mod_span,
            "#[ui_component] module is missing an #[actions] enum",
        )
    })?;

    Ok(ComponentIr {
        mod_vis: item_mod.vis,
        mod_ident: item_mod.ident,
        mod_attrs: item_mod.attrs,
        domain_name,
        domain_span,
        runtime_path: args.runtime,
        core_path: args.core,
        state_struct,
        action_enum,
        actions,
        computed_nodes,
        passthrough_items,
    })
}
