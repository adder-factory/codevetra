//! Restricted visibility retains local owner and parent-subtree proofs.
//! Explicit `pub(crate)` additionally requires a shared, proven crate root.
use super::{
    ResolutionCandidate, ResolutionIndex, ResolutionRequest, StageItemFailure, SymbolKind,
    Visibility, resolution_candidates_for_file,
    rust_inline_modules::{self, ModuleScope},
    rust_root_ownership,
};

pub(super) fn visible<Cancel>(
    index: &ResolutionIndex,
    query: (
        &ResolutionRequest<'_>,
        ModuleScope<'_>,
        &str,
        &ResolutionCandidate,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (request, scope, name, candidate) = query;
    // Variants inherit their enum's visibility. Prove the exact parent below.
    let variant = candidate.kind == SymbolKind::EnumMember;
    if !variant && !candidate_visible(index, (request, scope, candidate), cancelled)? {
        return Ok(false);
    }
    if rust_inline_modules::owns(scope, candidate) {
        return Ok(!variant);
    }
    let Some((parent_name, _)) = name.rsplit_once("::") else {
        return Ok(false);
    };
    let Some(parent_name) = rust_inline_modules::qualified_name(scope.inline, parent_name)? else {
        return Ok(false);
    };
    let Some(parent) = unique_parent(index, (scope, &parent_name), cancelled)? else {
        return Ok(false);
    };
    if !super::qualtype_resolution::nominal_candidate(parent.kind)
        || variant && parent.kind != SymbolKind::Enum
    {
        return Ok(false);
    }
    Ok(
        candidate.parent_symbol_id.as_ref() == Some(&parent.symbol_id)
            && candidate_visible(index, (request, scope, parent), cancelled)?,
    )
}

fn unique_parent<'a>(
    index: &'a ResolutionIndex,
    (scope, parent_name): (ModuleScope<'_>, &str),
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<&'a ResolutionCandidate>, StageItemFailure> {
    let mut selected = None;
    for parent in resolution_candidates_for_file(index, parent_name, scope.file) {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if parent.qualified_name != parent_name
            || !(parent.kind == SymbolKind::Module
                || super::qualtype_resolution::nominal_candidate(parent.kind))
            || !rust_inline_modules::owns(scope, parent)
        {
            continue;
        }
        if selected.is_some() {
            return Ok(None);
        }
        selected = Some(parent);
    }
    Ok(selected)
}

fn candidate_visible<Cancel>(
    index: &ResolutionIndex,
    (request, scope, candidate): (
        &ResolutionRequest<'_>,
        ModuleScope<'_>,
        &ResolutionCandidate,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if candidate.declaration_syntax == super::DeclarationSyntax::RustCrateVisible {
        crate_candidate_visible(index, (request, scope), cancelled)
    } else {
        declaration_visible(index, (request, scope, candidate.visibility), cancelled)
    }
}

fn crate_candidate_visible<Cancel>(
    index: &ResolutionIndex,
    (request, scope): (&ResolutionRequest<'_>, ModuleScope<'_>),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if declaration_visible(index, (request, scope, None), cancelled)?
        || crate_visible(index, (request, scope))
    {
        return Ok(true);
    }
    Ok(rust_root_ownership::root(index, request.file_id).is_some()
        && super::rust_file_modules::declared_parent(index, (request, scope), cancelled)?)
}

pub(super) fn crate_visible(
    index: &ResolutionIndex,
    (request, scope): (&ResolutionRequest<'_>, ModuleScope<'_>),
) -> bool {
    rust_root_ownership::root(index, scope.file)
        .is_some_and(|root| rust_root_ownership::root(index, request.file_id) == Some(root))
}

pub(super) fn declaration_visible<Cancel>(
    index: &ResolutionIndex,
    query: (&ResolutionRequest<'_>, ModuleScope<'_>, Option<Visibility>),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (request, scope, visibility) = query;
    if visibility == Some(Visibility::Public)
        || rust_inline_modules::contains_owner(index, (request, scope))
    {
        return Ok(true);
    }
    if visibility == Some(Visibility::Internal)
        && index
            .languages
            .rust_paths
            .explicit_files
            .contains(scope.file)
        && super::rust_file_modules::declared_parent(index, (request, scope), cancelled)?
    {
        return Ok(true);
    }
    let Some(root) = rust_root_ownership::root(index, scope.file) else {
        return Ok(false);
    };
    if rust_root_ownership::root(index, request.file_id) != Some(root) {
        return Ok(false);
    }
    let target = if visibility == Some(Visibility::Internal) {
        rust_root_ownership::parent_module(index, scope).unwrap_or(scope)
    } else {
        scope
    };
    let Some(mut source) = rust_inline_modules::enclosing(index, request, cancelled)? else {
        return Ok(false);
    };
    for _ in 0..=index
        .parents
        .len()
        .saturating_add(index.modules.files.len())
    {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if source.file == target.file && source.module == target.module {
            return Ok(true);
        }
        let Some(parent) = rust_root_ownership::parent_module(index, source) else {
            return Ok(false);
        };
        source = parent;
    }
    Ok(false)
}
