//! Bounded Cargo manifest evidence for target ownership and local path dependencies.
use super::FrameworkBuilder;
use crate::framework_manifest::WorkspaceEntryKind;
use crate::{
    CargoDependencyKind, ExtractError, ExtractedImportBinding, ImportBindingKind,
    budget::import_binding_budget_bytes, source_lines::SourceByteRange,
};
use codevetra_domain::{SourceLanguage, SourceSpan};
use toml_edit::{Document, Item, Value};

const MAXIMUM_MANIFEST_BYTES: usize = 256 * 1_024;
const MAXIMUM_BINDING_BYTES: usize = 1_024;
const PARSE_BYTES_PER_SOURCE_BYTE: u64 = 64;
const MAXIMUM_DECLARED_TARGETS: usize = 256;
const TARGET_NAME_INDEX_BYTES: u64 = 64;

pub(super) fn extract(builder: &mut FrameworkBuilder<'_, '_>) -> Result<(), ExtractError> {
    let snapshot = builder.snapshot;
    if snapshot.language() != SourceLanguage::Toml
        || snapshot.path().as_str().rsplit('/').next() != Some("Cargo.toml")
    {
        return Ok(());
    }
    builder.bridge.check_cancelled()?;
    if snapshot.source().len() > MAXIMUM_MANIFEST_BYTES {
        return opaque_manifest(builder);
    }
    builder.bridge.budget.reserve_working_bytes(
        u64::try_from(snapshot.source().len())
            .map_err(|_| ExtractError::OutputLimit)?
            .saturating_mul(PARSE_BYTES_PER_SOURCE_BYTE),
    )?;
    let Ok(document) = Document::parse(snapshot.source()) else {
        return opaque_manifest(builder);
    };
    builder.bridge.check_cancelled()?;
    package_library_binding(builder, &document)?;
    workspace_bindings(builder, &document)?;
    target_roots(builder, &document)?;
    if let Some(dependencies) = document
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(Item::as_table)
    {
        dependency_bindings(builder, dependencies, DependencyTable::Workspace)?;
    }
    package_dependencies(builder, document.as_table(), true)?;
    if let Some(targets) = document.get("target").and_then(Item::as_table) {
        if targets.len() > crate::framework_manifest::MAX_MANIFEST_ENTRIES {
            return Err(ExtractError::OutputLimit);
        }
        for (_, target) in targets {
            builder.bridge.check_cancelled()?;
            if let Some(table) = target.as_table() {
                package_dependencies(builder, table, false)?;
            }
        }
    }
    Ok(())
}

fn package_library_binding(
    builder: &mut FrameworkBuilder<'_, '_>,
    document: &Document<&str>,
) -> Result<(), ExtractError> {
    let Some(package) = document.get("package").and_then(Item::as_table) else {
        return Ok(());
    };
    let Some(name) = package
        .get("name")
        .and_then(Item::as_str)
        .filter(|name| crate_name(name))
    else {
        return Ok(());
    };
    let Some(range) = package.key("name").and_then(toml_edit::Key::span) else {
        return Ok(());
    };
    let span = builder.lines.span(SourceByteRange::new(
        range.start,
        range.end,
        builder.snapshot.source().len(),
    ))?;
    let (specifier, local_name) = if conventional_library(document) {
        ("<cargo-conventional-library>", "<cargo-library>".to_owned())
    } else if let Some(library) = document.get("lib")
        && let Some(path) = library
            .get("path")
            .map_or(Some("src/lib.rs"), Item::as_str)
            .filter(|path| safe_binding_path(path))
    {
        let library_name = library.get("name").map_or(Some(name), Item::as_str);
        let Some(library_name) = library_name.filter(|value| crate_name(value)) else {
            return Ok(());
        };
        (path, format!("<cargo-explicit-library>::{library_name}"))
    } else {
        ("<cargo-package-only>", "<cargo-package>".to_owned())
    };
    append_binding(
        builder,
        ExtractedImportBinding {
            kind: ImportBindingKind::Namespace,
            module_specifier: specifier.to_owned(),
            imported_name: name.to_owned(),
            local_name,
            span,
        },
    )
}

#[derive(Clone, Copy)]
enum DependencyTable {
    Static,
    Workspace,
    Scoped(CargoDependencyKind),
}

fn package_dependencies(
    builder: &mut FrameworkBuilder<'_, '_>,
    table: &toml_edit::Table,
    unconditional: bool,
) -> Result<(), ExtractError> {
    for (key, kind) in [
        ("dependencies", CargoDependencyKind::Normal),
        ("dev-dependencies", CargoDependencyKind::Development),
        ("build-dependencies", CargoDependencyKind::Build),
    ] {
        if let Some(entries) = table.get(key).and_then(Item::as_table) {
            let role = if unconditional && kind == CargoDependencyKind::Normal {
                DependencyTable::Static
            } else {
                DependencyTable::Scoped(kind)
            };
            dependency_bindings(builder, entries, role)?;
        }
    }
    Ok(())
}

fn dependency_bindings(
    builder: &mut FrameworkBuilder<'_, '_>,
    dependencies: &toml_edit::Table,
    table: DependencyTable,
) -> Result<(), ExtractError> {
    for (alias, item) in dependencies {
        builder.bridge.check_cancelled()?;
        let Some(range) = dependencies.key(alias).and_then(toml_edit::Key::span) else {
            continue;
        };
        let span = builder.lines.span(SourceByteRange::new(
            range.start,
            range.end,
            builder.snapshot.source().len(),
        ))?;
        standard_qualifier_binding(builder, (alias, table), span)?;
        let Some(mut binding) = path_binding((alias, item), span) else {
            continue;
        };
        if matches!(table, DependencyTable::Workspace) {
            if !binding.module_specifier.starts_with('.') {
                continue;
            }
            binding.local_name = format!("<cargo-workspace-dep>::{alias}");
        } else if item.get("workspace").and_then(Item::as_bool) == Some(true) {
            "<cargo-inherited-dependency>".clone_into(&mut binding.module_specifier);
            alias.clone_into(&mut binding.imported_name);
        }
        if let DependencyTable::Scoped(kind) = table {
            if !binding.module_specifier.starts_with('.')
                && binding.module_specifier != "<cargo-inherited-dependency>"
            {
                continue;
            }
            kind.marker().clone_into(&mut binding.local_name);
        }
        append_binding(builder, binding)?;
    }
    Ok(())
}

/// A dependency named std or core can replace that path even when its
/// library is in a registry or only one target-specific table applies.
fn standard_qualifier_binding(
    builder: &mut FrameworkBuilder<'_, '_>,
    (alias, table): (&str, DependencyTable),
    span: SourceSpan,
) -> Result<(), ExtractError> {
    if !matches!(alias, "std" | "core") {
        return Ok(());
    }
    let kind = match table {
        DependencyTable::Static => CargoDependencyKind::Normal,
        DependencyTable::Scoped(kind) => kind,
        DependencyTable::Workspace => return Ok(()),
    };
    target_binding_kind(
        builder,
        ("<cargo-standard-qualifier>", alias, kind.marker()),
        span,
    )
}

fn append_binding(
    builder: &mut FrameworkBuilder<'_, '_>,
    binding: ExtractedImportBinding,
) -> Result<(), ExtractError> {
    builder.bridge.budget.reserve_fact(
        import_binding_budget_bytes(&binding),
        [
            binding.module_specifier.as_str(),
            binding.local_name.as_str(),
            binding.imported_name.as_str(),
        ],
    )?;
    builder
        .bridge
        .file
        .import_bindings
        .try_reserve(1)
        .map_err(|_| ExtractError::OutputLimit)?;
    builder.bridge.file.import_bindings.push(binding);
    Ok(())
}

fn conventional_library(document: &Document<&str>) -> bool {
    if let Some(library) = document.get("lib") {
        return library.get("path").is_none() && library.get("name").is_none();
    }
    document
        .get("package")
        .and_then(Item::as_table)
        .and_then(|table| table.get("autolib"))
        .and_then(Item::as_bool)
        != Some(false)
}

/// A workspace boundary also matters when it has no members. Keep membership
/// fail-closed if any include or exclusion cannot be represented exactly.
fn workspace_bindings(
    builder: &mut FrameworkBuilder<'_, '_>,
    document: &Document<&str>,
) -> Result<(), ExtractError> {
    let package = document.get("package").and_then(Item::as_table);
    let explicit = package.and_then(|package| package.get("workspace"));
    let Some(range) = document
        .as_table()
        .key("workspace")
        .and_then(toml_edit::Key::span)
        .or_else(|| package?.key("workspace")?.span())
    else {
        return Ok(());
    };
    let span = builder.lines.span(SourceByteRange::new(
        range.start,
        range.end,
        builder.snapshot.source().len(),
    ))?;
    if let Some(explicit) = explicit {
        package_workspace_binding(builder, explicit.as_str(), span)?;
    }
    let Some(workspace) = document.get("workspace") else {
        return Ok(());
    };
    if let Some(edition) = workspace
        .get("package")
        .and_then(|package| package.get("edition"))
        .and_then(Item::as_str)
    {
        if modern_edition(edition) {
            target_binding(builder, ("<cargo-workspace-modern-edition>", "."), span)?;
        } else if edition == "2015" {
            target_binding(builder, ("<cargo-workspace-2015-edition>", "."), span)?;
        }
    }
    let mut complete = workspace.is_table();
    for group in [
        (
            "members",
            "<cargo-workspace-member>",
            WorkspaceEntryKind::Member,
        ),
        (
            "exclude",
            "<cargo-workspace-exclude>",
            WorkspaceEntryKind::Exclusion,
        ),
    ] {
        if !workspace_entry_bindings(builder, (workspace, span), group)? {
            complete = false;
        }
    }
    target_binding(
        builder,
        (
            "<cargo-workspace-root>",
            if complete { "." } else { "<unknown>" },
        ),
        span,
    )
}

fn workspace_entry_bindings(
    builder: &mut FrameworkBuilder<'_, '_>,
    (workspace, span): (&Item, SourceSpan),
    (key, marker, kind): (&str, &str, WorkspaceEntryKind),
) -> Result<bool, ExtractError> {
    let Some(entries) = workspace.get(key) else {
        return Ok(true);
    };
    let Some(entries) = entries
        .as_array()
        .filter(|entries| entries.len() <= crate::framework_manifest::MAX_MANIFEST_ENTRIES)
    else {
        return Ok(false);
    };
    let mut complete = true;
    for item in entries {
        builder.bridge.check_cancelled()?;
        let pattern = item.as_str().and_then(|value| {
            crate::framework_manifest::normalized_workspace_pattern(
                builder.path(),
                value,
                Some(kind),
            )
        });
        if let Some(pattern) = pattern.filter(|pattern| {
            pattern.len() <= MAXIMUM_BINDING_BYTES
                && (kind == WorkspaceEntryKind::Exclusion || !pattern.contains(['{', '}']))
        }) {
            target_binding(builder, (marker, &pattern), span)?;
        } else if item.as_str() != Some(".") || key != "members" {
            complete = false;
        }
    }
    Ok(complete)
}

fn package_workspace_binding(
    builder: &mut FrameworkBuilder<'_, '_>,
    pointer: Option<&str>,
    span: SourceSpan,
) -> Result<(), ExtractError> {
    const MARKER: &str = "<cargo-package-workspace>";
    if let Some(path) = pointer.filter(|path| safe_binding_path(path)) {
        return target_binding(builder, (MARKER, path), span);
    }
    // Keep the binding length limit. For an over-bound relative spelling made
    // entirely of ancestor/current-directory components, a count bounds the
    // possible workspace without granting positive membership.
    if let Some(path) =
        pointer.filter(|path| path.len() > MAXIMUM_BINDING_BYTES && !path.starts_with('/'))
    {
        let mut ancestors = 0_usize;
        for component in path.split('/') {
            builder.bridge.check_cancelled()?;
            match component {
                "" | "." => {}
                ".." => ancestors = ancestors.checked_add(1).ok_or(ExtractError::OutputLimit)?,
                _ => return target_binding(builder, (MARKER, "<unknown>"), span),
            }
        }
        return target_binding_kind(
            builder,
            (MARKER, &ancestors.to_string(), "<cargo-possible-ancestor>"),
            span,
        );
    }
    target_binding(builder, (MARKER, "<unknown>"), span)
}

fn target_roots(
    builder: &mut FrameworkBuilder<'_, '_>,
    document: &Document<&str>,
) -> Result<(), ExtractError> {
    let Some(package) = document.get("package").and_then(Item::as_table) else {
        return Ok(());
    };
    let Some(range) = package.key("name").and_then(toml_edit::Key::span) else {
        return Ok(());
    };
    let span = builder.lines.span(SourceByteRange::new(
        range.start,
        range.end,
        builder.snapshot.source().len(),
    ))?;
    let build_path = match package.get("build") {
        None => Some("build.rs"),
        Some(item) if item.as_bool() == Some(true) => Some("build.rs"),
        Some(item) => item.as_str(),
    };
    if let Some(path) = build_path {
        target_binding(builder, ("<cargo-build-script>", path), span)?;
    }
    if let Some(library) = document.get("lib") {
        let path = library
            .get("path")
            .and_then(Item::as_str)
            .unwrap_or("src/lib.rs");
        target_binding(builder, ("<cargo-target-root>", path), span)?;
    }
    let (modern, inherited_edition) = package_edition(builder, package, span)?;
    for (kind, directory, auto_key) in [
        ("bench", "benches", "autobenches"),
        ("test", "tests", "autotests"),
        ("example", "examples", "autoexamples"),
        ("bin", "src/bin", "autobins"),
    ] {
        let complete = declared_targets(builder, (document, kind, directory), span)?;
        let auto = package
            .get(auto_key)
            .map_or(modern || document.get(kind).is_none(), |item| {
                item.as_bool() == Some(true)
            });
        if complete && auto {
            let marker = if kind == "bin" {
                ("<cargo-auto-bins>", ".")
            } else {
                ("<cargo-auto-dev>", directory)
            };
            target_binding(builder, marker, span)?;
        } else if complete && inherited_edition && package.get(auto_key).is_none() {
            target_binding(builder, ("<cargo-inherit-auto>", directory), span)?;
        }
    }
    Ok(())
}

fn package_edition(
    builder: &mut FrameworkBuilder<'_, '_>,
    package: &toml_edit::Table,
    span: SourceSpan,
) -> Result<(bool, bool), ExtractError> {
    let modern = package
        .get("edition")
        .and_then(Item::as_str)
        .is_some_and(modern_edition);
    let inherited_edition = package
        .get("edition")
        .and_then(|edition| edition.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true);
    if package.get("edition").is_none()
        || package.get("edition").and_then(Item::as_str) == Some("2015")
    {
        target_binding(builder, ("<cargo-package-2015-edition>", "."), span)?;
    } else if inherited_edition {
        target_binding(builder, ("<cargo-inherit-edition>", "."), span)?;
    }
    Ok((modern, inherited_edition))
}

fn modern_edition(edition: &str) -> bool {
    matches!(edition, "2018" | "2021" | "2024")
}

fn declared_targets(
    builder: &mut FrameworkBuilder<'_, '_>,
    (document, kind, directory): (&Document<&str>, &str, &str),
    span: SourceSpan,
) -> Result<bool, ExtractError> {
    let Some(targets) = document.get(kind).and_then(Item::as_array_of_tables) else {
        return Ok(document.get(kind).is_none());
    };
    if targets.len() > MAXIMUM_DECLARED_TARGETS {
        return Ok(false);
    }
    builder.bridge.reserve_working_bytes(
        u64::try_from(targets.len())
            .map_err(|_| ExtractError::OutputLimit)?
            .saturating_mul(TARGET_NAME_INDEX_BYTES),
    )?;
    let mut names = std::collections::HashSet::new();
    names
        .try_reserve(targets.len())
        .map_err(|_| ExtractError::OutputLimit)?;
    for target in targets {
        builder.bridge.check_cancelled()?;
        let Some(name) = target
            .get("name")
            .and_then(Item::as_str)
            .filter(|name| crate_name(name))
        else {
            return Ok(false);
        };
        if !names.insert(name) {
            return Ok(false);
        }
    }
    for target in targets {
        builder.bridge.check_cancelled()?;
        let Some(name) = target.get("name").and_then(Item::as_str) else {
            return Ok(false);
        };
        let stem = format!("{directory}/{name}");
        let main_bin = kind == "bin"
            && document
                .get("package")
                .and_then(|pkg| pkg.get("name"))
                .and_then(Item::as_str)
                == Some(name);
        let role = if kind != "bin" {
            "<cargo-dev-target>"
        } else if main_bin {
            "<cargo-package-bin>"
        } else {
            "<cargo-bin-target>"
        };
        let Some(path) = target.get("path") else {
            target_binding_kind(builder, ("<cargo-target-convention>", &stem, role), span)?;
            continue;
        };
        bind_overridden_stems(builder, (&stem, main_bin), span)?;
        if let Some(path) = path.as_str() {
            target_binding_kind(builder, ("<cargo-target-root>", path, role), span)?;
        }
    }
    Ok(true)
}

fn bind_overridden_stems(
    builder: &mut FrameworkBuilder<'_, '_>,
    (stem, main_bin): (&str, bool),
    span: SourceSpan,
) -> Result<(), ExtractError> {
    target_binding(builder, ("<cargo-overridden-stem>", stem), span)?;
    if main_bin {
        target_binding(builder, ("<cargo-overridden-stem>", "src/main"), span)?;
    }
    Ok(())
}

/// The unread manifest might define a workspace, a target or a dependency.
fn opaque_manifest(builder: &mut FrameworkBuilder<'_, '_>) -> Result<(), ExtractError> {
    let source = builder.snapshot.source();
    let Some(first) = source.chars().next() else {
        return Ok(());
    };
    let span = builder
        .lines
        .span(SourceByteRange::new(0, first.len_utf8(), source.len()))?;
    target_binding(builder, ("<cargo-opaque-manifest>", "<unknown>"), span)
}

fn target_binding(
    builder: &mut FrameworkBuilder<'_, '_>,
    target: (&str, &str),
    span: SourceSpan,
) -> Result<(), ExtractError> {
    target_binding_kind(builder, (target.0, target.1, target.0), span)
}

fn target_binding_kind(
    builder: &mut FrameworkBuilder<'_, '_>,
    (marker, path, kind): (&str, &str, &str),
    span: SourceSpan,
) -> Result<(), ExtractError> {
    if !safe_binding_path(path) {
        return Ok(());
    }
    append_binding(
        builder,
        ExtractedImportBinding {
            kind: ImportBindingKind::Namespace,
            module_specifier: path.to_owned(),
            local_name: marker.to_owned(),
            imported_name: kind.to_owned(),
            span,
        },
    )
}

fn safe_binding_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAXIMUM_BINDING_BYTES
        && !path.starts_with('/')
        && !path.contains(['\\', '\0'])
}

fn path_binding(dependency: (&str, &Item), span: SourceSpan) -> Option<ExtractedImportBinding> {
    let (alias, item) = dependency;
    let explicit = item.get("package");
    let package = explicit.map_or(Some(alias), Item::as_str)?;
    if !crate_name(alias) || !crate_name(package) {
        return None;
    }
    let specifier = string_field(item, "path")
        .filter(|path| safe_binding_path(path))
        .map_or_else(
            || "<cargo-nonlocal-dependency>".to_owned(),
            |path| {
                if path.starts_with('.') {
                    path.to_owned()
                } else {
                    format!("./{path}")
                }
            },
        );
    Some(ExtractedImportBinding {
        kind: ImportBindingKind::Namespace,
        module_specifier: specifier,
        // Cargo uses the dependency key whenever `package` was written,
        // even if the two strings are equal and the library name differs.
        imported_name: if explicit.is_some() {
            format!("<cargo-explicit-package>::{package}")
        } else {
            package.to_owned()
        },
        local_name: alias.to_owned(),
        span,
    })
}

fn string_field<'a>(item: &'a Item, name: &str) -> Option<&'a str> {
    match item {
        Item::Table(table) => table.get(name).and_then(Item::as_str),
        Item::Value(Value::InlineTable(table)) => table.get(name).and_then(Value::as_str),
        _ => None,
    }
}

fn crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAXIMUM_BINDING_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
