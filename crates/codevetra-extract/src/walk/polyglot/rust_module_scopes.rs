//! Exact conventional file-module declarations inside inline module blocks.
use crate::{ExtractError, ExtractedImportBinding, ImportBindingKind, walk::ExtractionBuilder};
use tree_sitter::Node;

const MAX_ADJACENT_ATTRIBUTE_NODES: usize = 128;

/// A single literal path on a top-level external module. Unsupported adjacent
/// attributes invalidate the whole binding; comments never terminate the scan.
pub(super) fn explicit_file(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<Option<String>, ExtractError> {
    let mut previous = node.prev_named_sibling();
    let mut path = None;
    for _ in 0..MAX_ADJACENT_ATTRIBUTE_NODES {
        builder.context.ensure_active()?;
        let Some(sibling) = previous else {
            return Ok(path);
        };
        previous = sibling.prev_named_sibling();
        if matches!(sibling.kind(), "line_comment" | "block_comment") {
            continue;
        }
        if sibling.kind() != "attribute_item" {
            return Ok(path);
        }
        if sibling.has_error() || path.is_some() || sibling.byte_range().len() > 1_100 {
            return Ok(None);
        }
        let text = builder.context.text(sibling);
        let Some(value) = literal_path(text) else {
            return Ok(None);
        };
        builder.context.budget.ensure_string_length(value.len())?;
        path = Some(value.to_owned());
    }
    Ok(None)
}

fn literal_path(attribute: &str) -> Option<&str> {
    let value = attribute
        .strip_prefix("#[")?
        .strip_suffix(']')?
        .trim()
        .strip_prefix("path")?
        .trim_start()
        .strip_prefix('=')?
        .trim()
        .strip_prefix('"')?
        .strip_suffix('"')?;
    (!value.is_empty()
        && value.len() <= 1_024
        && !value.starts_with('/')
        && !value.contains(['\\', '"', ':'])
        && !value.chars().any(char::is_control))
    .then_some(value)
}

/// Mark only AST items whose attributes require test compilation. A module
/// name used for test discovery does not establish dependency availability.
pub(super) fn test_context(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.kind() == "inner_attribute_item" {
        if let Some(scope) = node.parent()
            && matches!(scope.kind(), "source_file" | "declaration_list" | "block")
            && crate::walk::rust_test_attributes::requires_test_compilation(
                node,
                builder.context.source(),
            )?
        {
            return emit_test_scope(builder, scope);
        }
        return Ok(());
    }
    if !node.kind().ends_with("_item") || node.kind() == "attribute_item" {
        return Ok(());
    }
    let mut previous = node.prev_named_sibling();
    for _ in 0..MAX_ADJACENT_ATTRIBUTE_NODES {
        let Some(attribute) = previous else {
            break;
        };
        builder.context.ensure_active()?;
        previous = attribute.prev_named_sibling();
        if attribute.is_extra() {
            continue;
        }
        if attribute.kind() != "attribute_item" {
            break;
        }
        if crate::walk::rust_test_attributes::requires_test_compilation(
            attribute,
            builder.context.source(),
        )? {
            return emit_test_scope(builder, node);
        }
    }
    Ok(())
}

fn emit_test_scope(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-test-compilation>".to_owned(),
        imported_name: "*".to_owned(),
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(node)?,
    })
}

pub(super) fn file_module(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.kind() != "mod_item"
        || node.has_error()
        || node.child_by_field_name("body").is_some()
        || !conventional_attributes(builder, node, false)?
        || !inline_scope(builder, node)?
    {
        return Ok(());
    }
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(());
    };
    let imported_name = builder.context.owned_text(name)?;
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-inline-file-module>".to_owned(),
        imported_name,
        local_name: builder.qualifiers.join("::"),
        span: crate::walk::syntax::span_for(node)?,
    })
}

pub(super) fn module_glob(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.kind() != "use_declaration"
        || !(node.parent().is_some_and(|parent| parent.kind() == "block")
            || inline_scope(builder, node)?)
    {
        return Ok(());
    }
    let Some(argument) = node.child_by_field_name("argument") else {
        return Ok(());
    };
    let mut path = builder.context.owned_text(argument)?;
    if !path.contains('*') {
        return Ok(());
    }
    if node.has_error() || !conventional_attributes(builder, node, false)? {
        "*".clone_into(&mut path);
    }
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-scoped-module-glob>".to_owned(),
        imported_name: path,
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(node)?,
    })
}

/// Retain the defining block for local declarations. A byte range inside
/// the same function cannot distinguish competing bindings in sibling blocks.
pub(super) fn local_item(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if node.kind().ends_with("_item")
        && node.child_by_field_name("name").is_some()
        && let Some(block) = node.parent().filter(|parent| parent.kind() == "block")
    {
        return block_marker(builder, (node, block, "<rust-block-item>"));
    }
    Ok(())
}

fn block_marker(
    builder: &mut ExtractionBuilder<'_, '_>,
    (node, block, marker): (Node<'_>, Node<'_>, &str),
) -> Result<(), ExtractError> {
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: marker.to_owned(),
        imported_name: crate::walk::syntax::span_for(node)?
            .start_byte()
            .to_string(),
        local_name: "*".to_owned(),
        span: crate::walk::syntax::span_for(block)?,
    })
}

pub(super) fn use_declaration(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    if let Some(block) = node.parent().filter(|parent| parent.kind() == "block") {
        block_marker(builder, (node, block, "<rust-block-use>"))?;
    }
    use_restriction(builder, node)
}

/// Keep the exact ancestor named by a restricted `use`. The resolver validates
/// that it belongs to the declaring module's own chain of parents.
fn use_restriction(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<(), ExtractError> {
    let Some(visibility) =
        super::named_children(node).find(|child| child.kind() == "visibility_modifier")
    else {
        return Ok(());
    };
    if visibility.has_error()
        || visibility.byte_range().len() > 1_024
        || builder.context.text(visibility) == "pub(crate)"
    {
        return Ok(());
    }
    let imported_name = if let Some(scope) = super::named_children(visibility).find(|child| {
        matches!(
            child.kind(),
            "self" | "super" | "crate" | "scoped_identifier" | "identifier"
        )
    }) {
        let Some(path) = super::qualified_path::lookup_name(builder, scope)? else {
            return Ok(());
        };
        path
    } else if builder.context.text(visibility) == "pub"
        && node
            .child_by_field_name("argument")
            .is_some_and(|argument| argument.kind() == "use_wildcard")
        && !builder.owners.is_empty()
    {
        "pub".to_owned()
    } else {
        return Ok(());
    };
    builder.emit_import_binding(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: "<rust-use-visibility>".to_owned(),
        local_name: "*".to_owned(),
        imported_name,
        span: crate::walk::syntax::span_for(node)?,
    })
}

pub(super) fn inline_scope(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
) -> Result<bool, ExtractError> {
    let mut parent = node.parent();
    let mut inline = false;
    while let Some(scope) = parent {
        builder.context.ensure_active()?;
        match scope.kind() {
            "source_file" => return Ok(inline),
            "declaration_list" => {}
            "mod_item" => {
                if scope.has_error() || !conventional_attributes(builder, scope, true)? {
                    return Ok(false);
                }
                inline = true;
            }
            _ => return Ok(false),
        }
        parent = scope.parent();
    }
    Ok(false)
}

pub(super) fn conventional_attributes(
    builder: &mut ExtractionBuilder<'_, '_>,
    node: Node<'_>,
    allow_cfg: bool,
) -> Result<bool, ExtractError> {
    let mut previous = node.prev_named_sibling();
    let mut remaining = MAX_ADJACENT_ATTRIBUTE_NODES;
    while let Some(sibling) = previous {
        builder.context.ensure_active()?;
        if remaining == 0 {
            return Ok(false);
        }
        remaining -= 1;
        if matches!(sibling.kind(), "line_comment" | "block_comment") {
            previous = sibling.prev_named_sibling();
            continue;
        }
        if sibling.kind() != "attribute_item" {
            return Ok(true);
        }
        if !allow_cfg
            || !crate::walk::rust_test_attributes::well_formed_cfg(
                sibling,
                builder.context.source(),
            )
        {
            return Ok(false);
        }
        previous = sibling.prev_named_sibling();
    }
    Ok(true)
}
