//! Paths through a facade module's file-level `use` declarations.
//!
//! A module can re-export another module's items by name
//! (`pub(crate) use other::item;`) or by glob (`pub use other::module::*;`).
//! A path that continues through such a binding resolves the imported path
//! from the facade's own root scope, so chains across modules and workspace
//! crates reach the single definition they name. A declared namesake shadows
//! every import; an explicit binding shadows globs; an opaque item macro may
//! declare a namesake, so it fences globs. Globs must name proven modules and
//! agree on one definition. Hop and expansion bounds, conflicting bindings,
//! private reach and ambiguity abstain to the remaining tiers.

use super::{
    FileId, HashMap, ImportBindingKind, ImportBindingSelection, ImportResolution, NativeFileFacts,
    RESOLUTION_MAP_NODE_ALLOWANCE, RUST_QUALIFIED_PATH_PROVENANCE, RUST_WORKSPACE_CRATE_PROVENANCE,
    ReferenceDispatch, ReferenceKind, ResolutionIndex, ResolutionIndexTarget, ResolutionRequest,
    ResolvedTarget, SourceSpan, StageItemFailure, SymbolKind, rust_inline_modules::ModuleScope,
    rust_path_resolution::ModuleLookup, size_of, try_clone_text, usize_to_u64,
};

/// Facade hops one path may follow before it abstains.
const MAXIMUM_HOPS: usize = 8;
/// Named and glob expansions one reference may try before it abstains.
const MAXIMUM_EXPANSIONS: usize = 32;
const MAXIMUM_PATH_BYTES: usize = 1_024;

#[derive(Default)]
pub(super) struct ReexportIndex {
    files: HashMap<FileId, FileUses>,
}

#[derive(Default)]
struct FileUses {
    /// `None` marks conflicting bindings of one name, such as cfg alternatives.
    named: HashMap<String, Option<UseEdge>>,
    globs: Vec<UseEdge>,
}

struct UseEdge {
    /// The imported path; for a glob, its module without the trailing `::*`.
    path: String,
    span: SourceSpan,
    reach: Reach,
}

/// Who may name an item through a binding, from its `use` visibility.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// `pub use`: every crate that can reach the facade module.
    Public,
    /// `pub(crate) use`: the facade's own crate.
    Crate,
    /// Any other visibility: the facade module's own subtree at most.
    Module,
}

/// One reference's bounded walk across facade bindings.
#[derive(Default)]
pub(super) struct Walk {
    hops: usize,
    expansions: usize,
    exhausted: bool,
}

/// A file-level `use` declaration: its byte span, argument text and reach.
struct Declaration<'file> {
    start: u64,
    end: u64,
    argument: &'file str,
    crate_visible: bool,
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if !file.import_bindings.iter().any(candidate_binding) {
        return Ok(());
    }
    let declarations = declarations(target, file, cancelled)?;
    let mut uses = FileUses::default();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !candidate_binding(binding)
            || !super::rust_local_types::root_declaration(
                target.index,
                (&file.file.file_id, binding.span),
            )
        {
            continue;
        }
        let Some(declaration) = enclosing_declaration(&declarations, binding.span) else {
            continue;
        };
        let reach = binding_reach(binding, declaration);
        if binding.local_name == "*" {
            retain_glob(target, (&mut uses, binding, declaration, reach))?;
        } else {
            retain_named(target, (&mut uses, binding, reach))?;
        }
    }
    if uses.named.is_empty() && uses.globs.is_empty() {
        return Ok(());
    }
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(FileId, FileUses)>() + file.file.file_id.as_str().len()),
    )?;
    let files = &mut target.index.languages.rust_paths.reexports.files;
    files.try_reserve(1).map_err(|_| StageItemFailure)?;
    files.insert(file.file.file_id.clone(), uses);
    Ok(())
}

/// How far a `use` binding is visible: an exact `pub` re-export from anywhere,
/// `pub(crate)` within its crate, anything else only inside its module.
fn binding_reach(binding: &super::ExtractedImportBinding, declaration: &Declaration<'_>) -> Reach {
    if binding.kind == ImportBindingKind::ReExportNamed {
        Reach::Public
    } else if declaration.crate_visible {
        Reach::Crate
    } else {
        Reach::Module
    }
}

fn candidate_binding(binding: &super::ExtractedImportBinding) -> bool {
    matches!(
        binding.kind,
        ImportBindingKind::Namespace | ImportBindingKind::ReExportNamed
    ) && !binding.module_specifier.starts_with("./")
        && !super::explicit_edge_resolution::metadata_binding("rust", binding)
        && !binding.module_specifier.contains("r#")
        && !binding.local_name.contains("r#")
        && binding.module_specifier.len() <= MAXIMUM_PATH_BYTES
}

/// File-level `use` declarations in source order, from their import symbols.
fn declarations<'file, Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &'file NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<Vec<Declaration<'file>>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut declarations = Vec::new();
    for symbol in &file.symbols {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if symbol.kind != SymbolKind::Import || symbol.name.starts_with("./") {
            continue;
        }
        target
            .budget
            .charge(usize_to_u64(size_of::<Declaration<'_>>()))?;
        declarations.try_reserve(1).map_err(|_| StageItemFailure)?;
        declarations.push(Declaration {
            start: symbol.input.start_byte,
            end: symbol.input.end_byte,
            argument: &symbol.name,
            crate_visible: symbol.declaration_syntax == super::DeclarationSyntax::RustCrateVisible,
        });
    }
    declarations.sort_unstable_by_key(|declaration| (declaration.start, declaration.end));
    Ok(declarations)
}

fn enclosing_declaration<'a, 'file>(
    declarations: &'a [Declaration<'file>],
    span: SourceSpan,
) -> Option<&'a Declaration<'file>> {
    let position =
        declarations.partition_point(|declaration| declaration.start <= span.start_byte());
    declarations
        .get(position.checked_sub(1)?)
        .filter(|declaration| declaration.end >= span.end_byte())
}

fn retain_named(
    target: &mut ResolutionIndexTarget<'_>,
    (uses, binding, reach): (&mut FileUses, &super::ExtractedImportBinding, Reach),
) -> Result<(), StageItemFailure> {
    if let Some(existing) = uses.named.get_mut(&binding.local_name) {
        *existing = None;
        return Ok(());
    }
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(
                size_of::<(String, Option<UseEdge>)>()
                    + binding.local_name.len()
                    + binding.module_specifier.len(),
            ),
    )?;
    uses.named.try_reserve(1).map_err(|_| StageItemFailure)?;
    uses.named.insert(
        try_clone_text(&binding.local_name)?,
        Some(UseEdge {
            path: try_clone_text(&binding.module_specifier)?,
            span: binding.span,
            reach,
        }),
    );
    Ok(())
}

/// Only a whole-declaration glob (`use path::*;`) keeps its exact module; a
/// glob nested in a use list is not retained.
fn retain_glob(
    target: &mut ResolutionIndexTarget<'_>,
    (uses, binding, declaration, reach): (
        &mut FileUses,
        &super::ExtractedImportBinding,
        &Declaration<'_>,
        Reach,
    ),
) -> Result<(), StageItemFailure> {
    let Some(module) = binding
        .module_specifier
        .strip_suffix("::*")
        .filter(|module| !module.is_empty() && declaration.argument == binding.module_specifier)
    else {
        return Ok(());
    };
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<UseEdge>() + module.len()),
    )?;
    uses.globs.try_reserve(1).map_err(|_| StageItemFailure)?;
    uses.globs.push(UseEdge {
        path: try_clone_text(module)?,
        span: binding.span,
        reach,
    });
    Ok(())
}

/// Resolve a path whose longest proven module prefix continues through one of
/// that module's file-level `use` bindings.
pub(super) fn resolve<Cancel>(
    index: &ResolutionIndex,
    (request, path, walk): (&ResolutionRequest<'_>, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if index.languages.rust_paths.reexports.files.is_empty()
        || path.len() > MAXIMUM_PATH_BYTES
        || path.contains("r#")
    {
        return Ok(None);
    }
    let Some((scope, rest)) = proven_prefix(index, (request, path), cancelled)? else {
        return Ok(None);
    };
    let target = through(index, (request, scope, rest, walk), cancelled)?;
    if walk.exhausted {
        return Ok(None);
    }
    Ok(target
        .filter(|target| super::reference_kind_admits(request.kind, target.kind))
        .map(|mut target| {
            target.provenance = if super::rust_path_resolution::local_path(path) {
                RUST_QUALIFIED_PATH_PROVENANCE
            } else {
                RUST_WORKSPACE_CRATE_PROVENANCE
            };
            target
        }))
}

/// The longest module prefix of `path` proven for the requester, and the rest.
/// An inaccessible or ambiguous prefix abstains.
fn proven_prefix<'index, 'path, Cancel>(
    index: &'index ResolutionIndex,
    (request, path): (&ResolutionRequest<'_>, &'path str),
    cancelled: &mut Cancel,
) -> Result<Option<(ModuleScope<'index>, &'path str)>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut end = path.len();
    while let Some(position) = path.get(..end).and_then(|prefix| prefix.rfind("::")) {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let (Some(module), Some(rest)) = (path.get(..position), path.get(position + 2..)) else {
            return Ok(None);
        };
        match super::rust_path_resolution::module_file(index, (request, module), cancelled)? {
            ModuleLookup::Known(scope) => return Ok(Some((scope, rest))),
            ModuleLookup::Unproven => end = position,
            ModuleLookup::Inaccessible | ModuleLookup::Ambiguous => return Ok(None),
        }
    }
    Ok(None)
}

/// One step from a proven facade scope: `head` names the binding, `tail` the
/// path that continues after it.
#[derive(Clone, Copy)]
struct Hop<'a, 'request> {
    request: &'a ResolutionRequest<'request>,
    facade: &'a FileId,
    head: &'a str,
    tail: &'a str,
}

/// Continue `rest` through the bindings of a proven file-root module scope.
fn through<Cancel>(
    index: &ResolutionIndex,
    (request, scope, rest, walk): (&ResolutionRequest<'_>, ModuleScope<'_>, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if scope.module.is_some() || !scope.inline.is_empty() {
        return Ok(None);
    }
    let Some(uses) = index.languages.rust_paths.reexports.files.get(scope.file) else {
        return Ok(None);
    };
    let (head, tail) = rest.split_once("::").unwrap_or((rest, ""));
    if super::rust_uniform_paths::declared_head(index, (scope, head), cancelled)? {
        return Ok(None);
    }
    let hop = Hop {
        request,
        facade: scope.file,
        head,
        tail,
    };
    match uses.named.get(head) {
        Some(Some(edge)) => named(index, (hop, edge, walk), cancelled),
        Some(None) => Ok(None),
        None => globs(index, (hop, &uses.globs, walk), cancelled),
    }
}

/// An explicit binding shadows every glob of its module.
fn named<Cancel>(
    index: &ResolutionIndex,
    (hop, edge, walk): (Hop<'_, '_>, &UseEdge, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if !reachable(index, (hop.request, hop.facade, edge.reach)) {
        return Ok(None);
    }
    let Some(path) = joined_path(&[&edge.path, hop.tail])? else {
        walk.exhausted = true;
        return Ok(None);
    };
    expand(index, (hop.facade, edge.span, &path, walk), cancelled)
}

/// Every glob must be reachable and name a proven module; those providing the
/// name must agree on one definition.
fn globs<Cancel>(
    index: &ResolutionIndex,
    (hop, edges, walk): (Hop<'_, '_>, &[UseEdge], &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if edges.is_empty() || super::rust_use_bindings::root_macro(index, hop.facade) {
        return Ok(None);
    }
    let mut selected: Option<ResolvedTarget> = None;
    for edge in edges {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !reachable(index, (hop.request, hop.facade, edge.reach))
            || !glob_module(index, (hop.facade, edge), cancelled)?
        {
            return Ok(None);
        }
        let Some(path) = joined_path(&[&edge.path, hop.head, hop.tail])? else {
            walk.exhausted = true;
            return Ok(None);
        };
        let target = expand(index, (hop.facade, edge.span, &path, walk), cancelled)?;
        if walk.exhausted {
            return Ok(None);
        }
        let Some(target) = target else {
            continue;
        };
        if selected
            .as_ref()
            .is_some_and(|selected| selected.symbol_id != target.symbol_id)
        {
            return Ok(None);
        }
        selected = Some(target);
    }
    Ok(selected)
}

/// Whether the requester may name an item through a binding of `facade`.
fn reachable(index: &ResolutionIndex, query: (&ResolutionRequest<'_>, &FileId, Reach)) -> bool {
    let (request, facade, reach) = query;
    if reach == Reach::Public {
        return true;
    }
    let Some(root) = super::rust_root_ownership::root(index, facade) else {
        return false;
    };
    if super::rust_root_ownership::root(index, request.file_id) != Some(root) {
        return false;
    }
    reach == Reach::Crate
        || index.modules.files.get(facade).is_some_and(|facade| {
            request.file_path == facade.path
                || super::rust_parent_module_contains(request.file_path, &facade.path)
        })
}

/// A glob counts only when its module is proven from the facade's root scope.
fn glob_module<Cancel>(
    index: &ResolutionIndex,
    (facade, edge): (&FileId, &UseEdge),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(context) = index.modules.files.get(facade) else {
        return Err(StageItemFailure);
    };
    let request = facade_request((facade, &context.path, edge.span, &edge.path));
    let anchor = super::rust_uniform_paths::anchor(index, (&request, &edge.path), cancelled)?;
    let Some(module) = anchor.path(&edge.path) else {
        return Ok(false);
    };
    let request = ResolutionRequest {
        name: module,
        ..request
    };
    Ok(matches!(
        super::rust_path_resolution::module_file(index, (&request, module), cancelled)?,
        ModuleLookup::Known(_)
    ))
}

/// Resolve `path` as the facade's file-level `use` declaration names it.
fn expand<Cancel>(
    index: &ResolutionIndex,
    (facade, span, path, walk): (&FileId, SourceSpan, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if walk.hops >= MAXIMUM_HOPS || walk.expansions >= MAXIMUM_EXPANSIONS {
        walk.exhausted = true;
        return Ok(None);
    }
    let Some(context) = index.modules.files.get(facade) else {
        return Err(StageItemFailure);
    };
    let request = facade_request((facade, &context.path, span, path));
    let anchor = super::rust_uniform_paths::anchor(index, (&request, path), cancelled)?;
    let Some(path) = anchor.path(path) else {
        return Ok(None);
    };
    let request = ResolutionRequest {
        name: path,
        ..request
    };
    walk.hops += 1;
    walk.expansions += 1;
    let resolution = super::rust_path_resolution::resolve_reexported_target(
        index,
        (&request, path, &mut *walk),
        cancelled,
    );
    walk.hops -= 1;
    Ok(match resolution? {
        ImportResolution::Resolved(target) => Some(target),
        ImportResolution::NotBound | ImportResolution::Unresolved => None,
    })
}

/// A file-level `use` declaration resolves from its module's root scope with
/// import semantics; the original reference kind is checked at the end.
fn facade_request<'a>(
    (facade, path, span, name): (&'a FileId, &'a str, SourceSpan, &'a str),
) -> ResolutionRequest<'a> {
    ResolutionRequest {
        file_id: facade,
        file_path: path,
        language: "rust",
        import_bindings: ImportBindingSelection::empty(),
        owner: None,
        name,
        dispatch: ReferenceDispatch::Static,
        kind: ReferenceKind::Imports,
        span,
    }
}

/// Join non-empty path components, or `None` past the path bound.
fn joined_path(components: &[&str]) -> Result<Option<String>, StageItemFailure> {
    let mut length = 0_usize;
    for component in components.iter().filter(|component| !component.is_empty()) {
        if length > 0 {
            length = length.saturating_add("::".len());
        }
        length = length.saturating_add(component.len());
    }
    if length > MAXIMUM_PATH_BYTES {
        return Ok(None);
    }
    let mut path = String::new();
    path.try_reserve_exact(length)
        .map_err(|_| StageItemFailure)?;
    for component in components.iter().filter(|component| !component.is_empty()) {
        if !path.is_empty() {
            path.push_str("::");
        }
        path.push_str(component);
    }
    Ok(Some(path))
}
