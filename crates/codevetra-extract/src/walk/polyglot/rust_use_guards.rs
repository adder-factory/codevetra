//! Retain exact AST evidence of plain root impls, opaque macro arguments and
//! pattern bindings the symbol walk cannot represent. Uncertainty fences scopes.
use codevetra_domain::{SourcePosition, SourceSpan};
use tree_sitter::Node;

use crate::{ExtractError, ExtractedImportBinding, ImportBindingKind, walk::ExtractionBuilder};

const EXPRESSION_MACROS: [&str; 23] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "debug_assert_matches",
    "println",
    "print",
    "eprintln",
    "eprint",
    "write",
    "writeln",
    "format",
    "format_args",
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "vec",
    "matches",
    "dbg",
    "compile_error",
];
const MAXIMUM_FLAT_ARGUMENT_NODES: usize = 4_096;

pub(super) fn unrepresented_bindings(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    super::rust_module_scopes::local_item(builder, node)?;
    super::rust_module_scopes::test_context(builder, node)?;
    super::rust_module_scopes::file_module(builder, node)?;
    super::rust_module_scopes::module_glob(builder, node)?;
    if node.kind() == "macro_definition" {
        return standard_macro_definition(builder, node);
    }
    if node.kind() == "function_item" {
        return lifetime_function(builder, node);
    }
    if node.kind() == "extern_crate_declaration" {
        extern_qualifier(builder, node)?;
    }
    if matches!(node.kind(), "mod_item" | "extern_crate_declaration") {
        return macro_import(builder, node);
    }
    if node.kind() == "macro_invocation" {
        return opaque_macro(builder, node);
    }
    if super::rust_pattern_guards::retain(builder, node)? {
        return Ok(());
    }
    let Some(name) = local_name(builder, node)? else {
        return Ok(());
    };
    unrepresented_binding(builder, (name, node))
}

pub(super) fn unrepresented_binding(
    builder: &mut ExtractionBuilder<'_, '_>,
    (mut name, node): (String, Node<'_>),
) -> Result<(), ExtractError> {
    // These are private shadow keys, not public symbol identities. Rust raw
    // identifiers share the ordinary spelling; Unicode needs NFC evidence.
    if name.starts_with("r#") {
        name.drain(..2);
    }
    if !name.is_ascii() {
        name.clear();
        name.push('*');
    }
    // Keep the declaration span and the separate interval in which it binds.
    let visibility = local_visibility(node)
        .map_or_else(|| "*".to_owned(), |(start, end)| format!("{start}:{end}"));
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-unrepresented-locals>".to_owned(),
        imported_name: visibility,
        local_name: name,
        span: crate::walk::syntax::span_for(node)?,
    })
}

fn local_visibility(node: Node<'_>) -> Option<(usize, usize)> {
    let scope = match node.kind() {
        "let_declaration" => {
            let parent = node.parent().filter(|parent| parent.kind() == "block")?;
            return Some((node.end_byte(), parent.end_byte()));
        }
        "let_condition" => return condition_visibility(node),
        "parameter" => node.parent()?.parent()?.child_by_field_name("body")?,
        "closure_expression" | "for_expression" => node.child_by_field_name("body")?,
        "match_arm" => node,
        _ => return None,
    };
    Some((scope.start_byte(), scope.end_byte()))
}

/// A successful pattern binds in the rest of a let chain and the consequent,
/// excluding its own initializer and any alternative branch.
fn condition_visibility(node: Node<'_>) -> Option<(usize, usize)> {
    let mut parent = node.parent()?;
    if parent.kind() == "let_chain" {
        parent = parent.parent()?;
    }
    let body = match parent.kind() {
        "if_expression" => parent.child_by_field_name("consequence")?,
        "while_expression" => parent.child_by_field_name("body")?,
        "match_pattern" => parent.parent()?.child_by_field_name("value")?,
        _ => return None,
    };
    Some((node.end_byte(), body.end_byte()))
}

fn standard_macro_definition(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    let name = super::super::rust_macro::macro_identifier(builder.context.text(name));
    if !EXPRESSION_MACROS.contains(&name) {
        return Ok(());
    }
    let name = builder.context.copy_text(name)?;
    // Unconventional attributes (including cfg_attr and macro_export) can
    // export this spelling at the crate root from a different module file.
    let export = if super::rust_module_scopes::conventional_attributes(builder, node, true)? {
        "*"
    } else {
        "<possible-crate-export>"
    };
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-standard-macro-definition>".to_owned(),
        imported_name: export.to_owned(),
        local_name: name,
        span: crate::walk::syntax::span_for(node)?,
    })
}

fn opaque_macro(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let Some(tokens) = super::named_children(node).find(|child| child.kind() == "token_tree")
    else {
        return Ok(());
    };
    let item = statement_scope(node)
        .is_some_and(|scope| matches!(scope.kind(), "source_file" | "declaration_list"));
    let (marker, standard) = if item {
        (
            "<rust-opaque-root-macro>",
            builtin_compile_error(builder, node)?,
        )
    } else {
        expression_macro_arguments(builder, (node, tokens))?
    };
    if standard.is_none()
        && let Some(path) = node.child_by_field_name("macro")
        && let Some(name) = super::super::rust_macro::bare_assertion(builder.context.text(path))
    {
        super::super::rust_macro::textual_assertion(builder, tokens, name)?;
    }
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: marker.to_owned(),
        imported_name: node.start_byte().to_string(),
        local_name: standard.unwrap_or_else(|| "*".to_owned()),
        span: crate::walk::syntax::span_for(tokens)?,
    })?;
    block_macro(builder, node)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlatArguments {
    QualifiedPaths,
    Expressions,
}

fn expression_macro_arguments(
    builder: &mut ExtractionBuilder<'_, '_>,
    (node, tokens): (Node<'_>, Node<'_>),
) -> Result<(&'static str, Option<String>), ExtractError> {
    const OPAQUE: &str = "<rust-opaque-macro>";
    let Some(name) = node.child_by_field_name("macro") else {
        return Ok((OPAQUE, None));
    };
    let path = super::qualified_path::lookup_name(builder, name)?;
    let leaf = path
        .as_deref()
        .and_then(|path| path.rsplit("::").next())
        .map(super::super::rust_macro::macro_identifier);
    if leaf == Some("compile_error") {
        return Ok((OPAQUE, None));
    }
    let Some(arguments) = flat_expression_arguments(builder, tokens)? else {
        return Ok((OPAQUE, None));
    };
    let standard = standard_expression_macro(builder, node)?;
    // These standard macros evaluate expressions at their caller. Pattern
    // macros and closures can introduce value bindings inside the token tree.
    let expression = arguments == FlatArguments::Expressions
        && leaf
            .and_then(super::super::rust_macro::bare_assertion)
            .is_some();
    let marker = if expression && standard.is_some() {
        "<rust-assert-expression-arguments>"
    } else {
        OPAQUE
    };
    Ok((marker, standard))
}

/// A flat token tree preserves qualified paths. Closure parameters can still
/// bind a value name within the arguments.
fn flat_expression_arguments(
    builder: &mut ExtractionBuilder<'_, '_>,
    tokens: Node<'_>,
) -> Result<Option<FlatArguments>, ExtractError> {
    if tokens.has_error() || tokens.descendant_count() > MAXIMUM_FLAT_ARGUMENT_NODES {
        return Ok(None);
    }
    let mut arguments = FlatArguments::Expressions;
    for token in super::super::syntax::descendants_including_root(tokens) {
        builder.context.ensure_active()?;
        if token.kind() == "token_tree" && builder.context.text(token).starts_with('{') {
            return Ok(None);
        }
        let spelling = if token.kind() == "identifier" {
            builder.context.text(token)
        } else {
            token.kind()
        };
        if spelling == "|" {
            arguments = FlatArguments::QualifiedPaths;
        }
        if (spelling == "!" && possible_macro_invocation(token))
            || matches!(
                spelling,
                "#" | ";"
                    | "let"
                    | "fn"
                    | "struct"
                    | "enum"
                    | "union"
                    | "type"
                    | "trait"
                    | "mod"
                    | "use"
                    | "impl"
                    | "const"
                    | "static"
                    | "extern"
                    | "macro_rules"
            )
        {
            return Ok(None);
        }
    }
    Ok(Some(arguments))
}

/// A macro bang follows a path and introduces a delimited group. A negation
/// before an identifier or an operand after an opening delimiter is unary.
fn possible_macro_invocation(bang: Node<'_>) -> bool {
    let next = std::iter::successors(bang.next_sibling(), Node::next_sibling)
        .find(|node| !node.is_extra());
    if next.is_none_or(|node| node.kind() != "token_tree") {
        return false;
    }
    let previous = std::iter::successors(bang.prev_sibling(), Node::prev_sibling)
        .find(|node| !node.is_extra());
    previous.is_some_and(|node| {
        !matches!(
            node.kind(),
            "(" | "["
                | "{"
                | ","
                | "!"
                | "&&"
                | "||"
                | "=="
                | "!="
                | "="
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "<"
                | ">"
                | "<="
                | ">="
                | "&"
                | "^"
                | "return"
        )
    })
}

fn builtin_compile_error(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<Option<String>, ExtractError> {
    let Some(name) = node.child_by_field_name("macro") else {
        return Ok(None);
    };
    let path = super::qualified_path::lookup_name(builder, name)?;
    if !matches!(
        path.as_deref(),
        Some("compile_error" | "std::compile_error" | "core::compile_error")
    ) {
        return Ok(None);
    }
    standard_expression_macro(builder, node)
}

fn statement_scope(node: Node<'_>) -> Option<Node<'_>> {
    let parent = node.parent()?;
    if parent.kind() == "expression_statement" {
        parent.parent()
    } else {
        Some(parent)
    }
}

fn block_macro(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let Some(block) = statement_scope(node).filter(|scope| scope.kind() == "block") else {
        return Ok(());
    };
    let standard = standard_expression_macro(builder, node)?;
    let invocation = crate::walk::syntax::span_for(node)?;
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-opaque-block-macro>".to_owned(),
        // The invocation decides textual macro imports; its block span
        // remains the extent fenced when that identity is unproven.
        imported_name: invocation.start_byte().to_string(),
        // Complete import facts decide whether this prospective standard
        // spelling is overridden, including by a later `use` item.
        local_name: standard.unwrap_or_else(|| "*".to_owned()),
        span: crate::walk::syntax::span_for(block)?,
    })
}

fn standard_expression_macro(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<Option<String>, ExtractError> {
    let Some(name) = node.child_by_field_name("macro") else {
        return Ok(None);
    };
    let Some(path) = super::qualified_path::lookup_name(builder, name)? else {
        return Ok(None);
    };
    if let Some((root, member)) = path.split_once("::") {
        let root = super::super::rust_macro::macro_identifier(root);
        let member = super::super::rust_macro::macro_identifier(member);
        if matches!(root, "std" | "core") && EXPRESSION_MACROS.contains(&member) {
            return builder.context.copy_text(root).map(Some);
        }
        return Ok(None);
    }
    let canonical = super::super::rust_macro::macro_identifier(&path);
    if name.kind() == "identifier"
        && EXPRESSION_MACROS.contains(&canonical)
        && builder.optional_facts.records()
        && !builder
            .rust_macros
            .is_defined((canonical, node.start_byte()), builder.context.cancelled)?
    {
        return builder.context.copy_text(canonical).map(Some);
    }
    Ok(None)
}

fn extern_qualifier(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let Some(alias) = node.child_by_field_name("alias") else {
        return Ok(());
    };
    let name = super::super::rust_macro::macro_identifier(builder.context.text(alias));
    if !matches!(name, "std" | "core")
        || node.child_by_field_name("name").is_some_and(|original| {
            super::super::rust_macro::macro_identifier(builder.context.text(original)) == name
        })
    {
        return Ok(());
    }
    let Some(scope) = node.parent() else {
        return Ok(());
    };
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-extern-qualifier>".to_owned(),
        local_name: name.to_owned(),
        imported_name: if scope.kind() == "source_file" {
            "file"
        } else {
            "local"
        }
        .to_owned(),
        span: crate::walk::syntax::span_for(scope)?,
    })
}

fn macro_import(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if !super::super::rust_macro::may_have_macro_use(builder, node)? {
        return Ok(());
    }
    let Some(scope) = node.parent().filter(|scope| {
        node.kind() == "extern_crate_declaration" || node.end_byte() < scope.end_byte()
    }) else {
        return Ok(());
    };
    let span = if node.kind() == "extern_crate_declaration" {
        // The macro-use prelude applies before the extern-crate declaration;
        // module macro imports instead retain their textual after-only scope.
        crate::walk::syntax::span_for(scope)?
    } else {
        SourceSpan::new(end_position(node)?, end_position(scope)?)
            .map_err(|_| ExtractError::InvalidSpan)?
    };
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-opaque-macro-import>".to_owned(),
        imported_name: "*".to_owned(),
        local_name: "*".to_owned(),
        span,
    })
}

fn end_position(node: Node<'_>) -> Result<SourcePosition, ExtractError> {
    let span = crate::walk::syntax::span_for(node)?;
    SourcePosition::new(span.end_byte(), span.end_line(), span.end_column())
        .map_err(|_| ExtractError::InvalidSpan)
}

fn local_name(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<Option<String>, ExtractError> {
    let pattern = match node.kind() {
        "let_declaration" | "let_condition" | "for_expression" | "match_arm" => {
            node.child_by_field_name("pattern")
        }
        "closure_expression" => {
            return Ok(node
                .child_by_field_name("parameters")
                .filter(|parameters| parameters.named_child_count() > 0)
                .map(|_| "*".to_owned()));
        }
        "parameter" => {
            let pattern = node.child_by_field_name("pattern");
            if pattern.is_some_and(|pattern| {
                super::super::unwrap_single_child(pattern, 0, super::RUST_PARAMETER_UNWRAP)
                    .is_some()
            }) {
                return Ok(None);
            }
            return Ok(Some("*".to_owned()));
        }
        _ => return Ok(None),
    };
    match pattern.map(|pattern| (pattern, pattern.kind())) {
        Some((pattern, "identifier")) => builder.context.owned_text(pattern).map(Some),
        Some((_, "_" | "wildcard_pattern")) => Ok(None),
        _ => Ok(Some("*".to_owned())),
    }
}

pub(super) fn plain_impl(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.has_error() || !lifetime_parameters_only(builder, node)? {
        return Ok(());
    }
    retain_impl_type(builder, node)?;
    if node
        .parent()
        .is_none_or(|parent| parent.kind() != "source_file")
    {
        if super::rust_module_scopes::inline_scope(builder, node)?
            && let Some(module) = builder.owners.last()
        {
            builder.emit_import_binding(ExtractedImportBinding {
                kind: ImportBindingKind::Namespace,
                module_specifier: "<rust-plain-inline-impl>".to_owned(),
                imported_name: builder.context.copy_text(module.as_str())?,
                local_name: "*".to_owned(),
                span: crate::walk::syntax::span_for(node)?,
            })?;
        }
        return Ok(());
    }
    if node.child_by_field_name("trait").is_none()
        && let Some(body) = node.child_by_field_name("body")
    {
        for method in super::named_children(body) {
            builder.context.ensure_active()?;
            if method.kind() == "function_item"
                && crate::walk::syntax::rust_function_has_self_parameter(method)
            {
                emit_impl_scope(builder, method, "<rust-inherent-receiver-method>")?;
            }
        }
    }
    emit_impl_scope(builder, node, "<rust-plain-root-impl>")
}

/// The implementing type may be declared after the impl or in another file.
/// Keep its nominal path separate from the trait reference's lexical scope.
fn retain_impl_type(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let (Some(trait_node), Some(ty)) = (
        node.child_by_field_name("trait"),
        node.child_by_field_name("type"),
    ) else {
        return Ok(());
    };
    let ty = if ty.kind() == "generic_type" {
        ty.child_by_field_name("type").unwrap_or(ty)
    } else {
        ty
    };
    let Some(path) = super::qualified_path::lookup_name(builder, ty)? else {
        return Ok(());
    };
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-impl-type>".to_owned(),
        imported_name: path,
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(trait_node)?,
    })
}

pub(super) fn trait_receiver(
    builder: &mut ExtractionBuilder<'_, '_>,
    method: Node<'_>,
) -> Result<(), ExtractError> {
    if method
        .parent()
        .and_then(|body| body.parent())
        .is_some_and(|owner| {
            (owner.kind() == "impl_item" && owner.child_by_field_name("trait").is_some())
                || (owner.kind() == "trait_item"
                    && super::rust_visibility(builder, owner)
                        == Some(codevetra_domain::Visibility::Public))
        })
    {
        emit_impl_scope(builder, method, "<rust-trait-receiver-method>")?;
    }
    Ok(())
}

fn emit_impl_scope(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
    marker: &str,
) -> Result<(), ExtractError> {
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: marker.to_owned(),
        imported_name: "*".to_owned(),
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(node)?,
    })
}

fn lifetime_parameters_only(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<bool, ExtractError> {
    let Some(parameters) = node.child_by_field_name("type_parameters") else {
        return Ok(true);
    };
    for parameter in super::named_children(parameters) {
        builder.context.ensure_active()?;
        if parameter.kind() != "lifetime_parameter" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn lifetime_function(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.has_error()
        || node.child_by_field_name("type_parameters").is_none()
        || node
            .parent()
            .is_none_or(|parent| parent.kind() != "source_file")
        || !lifetime_parameters_only(builder, node)?
    {
        return Ok(());
    }
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-lifetime-root-function>".to_owned(),
        imported_name: "*".to_owned(),
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(node)?,
    })
}
