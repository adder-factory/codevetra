//! Root exports may originate in any attached module. A standard-looking
//! invocation cannot generate an override until there is an actual uncertain
//! binding or expansion that can reach it.
use super::super::{
    ResolveBudget,
    rust_inline_modules::ModuleScope,
    rust_reexport_chains::{self, Walk},
    rust_root_ownership, try_clone_text,
};
use super::{
    ExtractedImportBinding, FileId, FileScopes, HashMap, MacroImports, NativeFileFacts,
    RESOLUTION_MAP_NODE_ALLOWANCE, ResolutionIndex, ResolutionIndexTarget, ResolutionRequest,
    StageItemFailure, may_be_standard, size_of, usize_to_u64,
};
use std::collections::{HashSet, VecDeque};

const CONDITIONAL_EXPORT: &str = "<conditional-export>";

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Expansion {
    #[default]
    None,
    StandardCandidate,
    Opaque,
}

impl Expansion {
    pub(super) fn observe(&mut self, binding: &ExtractedImportBinding, imports: &MacroImports<'_>) {
        if matches!(
            binding.module_specifier.as_str(),
            "<rust-opaque-root-macro>"
                | "<rust-opaque-macro>"
                | "<rust-assert-expression-arguments>"
        ) {
            let state = if may_be_standard(binding, imports) {
                Self::StandardCandidate
            } else {
                Self::Opaque
            };
            *self = (*self).max(state);
        }
    }
}

#[derive(Default)]
pub(super) struct MacroRoots {
    crates: HashSet<FileId>,
    unplaced: bool,
}

pub(super) fn record_expansion_scope(
    target: &mut ResolutionIndexTarget<'_>,
    (file, scopes, expansion): (&NativeFileFacts, &FileScopes, Expansion),
) -> Result<(), StageItemFailure> {
    let id = &file.file.file_id;
    if expansion == Expansion::Opaque
        || scopes.root_macro
        || !scopes.standard_items.is_empty()
        || !scopes.block_macros.is_empty()
    {
        return record_macro_export(target, id, "*");
    }
    if expansion == Expansion::StandardCandidate {
        let marker = if rust_root_ownership::root(target.index, id).is_some() {
            CONDITIONAL_EXPORT
        } else {
            "*"
        };
        record_macro_export(target, id, marker)?;
    }
    Ok(())
}

pub(super) fn record_macro_export(
    target: &mut ResolutionIndexTarget<'_>,
    file: &FileId,
    name: &str,
) -> Result<(), StageItemFailure> {
    let root = rust_root_ownership::root(target.index, file);
    let exports = &target.index.languages.rust_paths.use_scopes.exported_macros;
    if exports
        .get(name)
        .is_some_and(|entry| root.map_or(entry.unplaced, |root| entry.crates.contains(root)))
    {
        return Ok(());
    }
    if let Some(root) = root {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<FileId>() + root.as_str().len()),
        )?;
    }
    let root = root.cloned();
    let exports = &mut target.index.languages.rust_paths.use_scopes.exported_macros;
    if !exports.contains_key(name) {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(String, MacroRoots)>() + name.len()),
        )?;
        exports.try_reserve(1).map_err(|_| StageItemFailure)?;
        exports.insert(try_clone_text(name)?, MacroRoots::default());
    }
    let entry = exports.get_mut(name).ok_or(StageItemFailure)?;
    if let Some(root) = root {
        entry.crates.try_reserve(1).map_err(|_| StageItemFailure)?;
        entry.crates.insert(root);
    } else {
        entry.unplaced = true;
    }
    Ok(())
}

fn has_root_export(index: &ResolutionIndex, root: &FileId, name: &str) -> bool {
    index
        .languages
        .rust_paths
        .use_scopes
        .exported_macros
        .get(name)
        .is_some_and(|entry| entry.unplaced || entry.crates.contains(root))
}

pub(in crate::native_pipeline) fn root_exports_macro(
    index: &ResolutionIndex,
    (scope, name): (ModuleScope<'_>, &str),
) -> bool {
    scope.module.is_none()
        && rust_root_ownership::root(index, scope.file) == Some(scope.file)
        && (has_root_export(index, scope.file, name) || has_root_export(index, scope.file, "*"))
}

#[derive(Default)]
struct ExportGraph {
    dependents: HashMap<u64, HashSet<u64>>,
    opaque: HashSet<u64>,
    pending: VecDeque<u64>,
}

impl ExportGraph {
    fn dependency(
        &mut self,
        budget: &mut ResolveBudget,
        (consumer, provider): (u64, u64),
    ) -> Result<(), StageItemFailure> {
        if consumer == provider
            || self
                .dependents
                .get(&provider)
                .is_some_and(|dependents| dependents.contains(&consumer))
        {
            return Ok(());
        }
        if !self.dependents.contains_key(&provider) {
            budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<(u64, HashSet<u64>)>()),
            )?;
            self.dependents
                .try_reserve(1)
                .map_err(|_| StageItemFailure)?;
        }
        let dependents = self.dependents.entry(provider).or_default();
        budget.charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<u64>()))?;
        dependents.try_reserve(1).map_err(|_| StageItemFailure)?;
        dependents.insert(consumer);
        Ok(())
    }

    fn mark(&mut self, budget: &mut ResolveBudget, root: u64) -> Result<(), StageItemFailure> {
        if self.opaque.contains(&root) {
            return Ok(());
        }
        budget.charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(2 * size_of::<u64>()))?;
        self.opaque.try_reserve(1).map_err(|_| StageItemFailure)?;
        self.pending.try_reserve(1).map_err(|_| StageItemFailure)?;
        self.opaque.insert(root);
        self.pending.push_back(root);
        Ok(())
    }

    fn propagate(
        &mut self,
        budget: &mut ResolveBudget,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), StageItemFailure> {
        while let Some(provider) = self.pending.pop_front() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if let Some(dependents) = self.dependents.remove(&provider) {
                for dependent in dependents {
                    if cancelled() {
                        return Err(StageItemFailure);
                    }
                    self.mark(budget, dependent)?;
                }
            }
        }
        Ok(())
    }
}

struct FileProof<'a> {
    file: &'a NativeFileFacts,
    root: u64,
    walk: &'a mut Walk,
    graph: &'a mut ExportGraph,
}

/// Each conditional invocation gets one bounded proof. If a provider that proof
/// consulted becomes opaque, propagate the veto transitively. Each root is
/// queued once; unseeded cycles cannot create a replacement macro.
pub(in crate::native_pipeline) fn finalize<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    (files, work): (&[NativeFileFacts], &crate::WorkProgress),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if !target
        .index
        .languages
        .rust_paths
        .use_scopes
        .exported_macros
        .contains_key(CONDITIONAL_EXPORT)
    {
        return Ok(());
    }
    let mut walk = Walk::observing(target.budget)?;
    let mut graph = ExportGraph::default();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(root) = rust_root_ownership::root(target.index, &file.file.file_id) else {
            continue;
        };
        let ordinal = *target
            .index
            .file_ordinals
            .get(root)
            .ok_or(StageItemFailure)?;
        if !graph.opaque.contains(&ordinal)
            && has_root_export(target.index, root, CONDITIONAL_EXPORT)
            && !has_root_export(target.index, root, "*")
            && !file_expansions_proven(
                target,
                FileProof {
                    file,
                    root: ordinal,
                    walk: &mut walk,
                    graph: &mut graph,
                },
                cancelled,
            )?
        {
            graph.mark(target.budget, ordinal)?;
        }
        work.completed(1);
    }
    graph.propagate(target.budget, cancelled)?;
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if target
            .index
            .file_ordinals
            .get(&file.file.file_id)
            .is_some_and(|ordinal| graph.opaque.contains(ordinal))
        {
            record_macro_export(target, &file.file.file_id, "*")?;
        }
    }
    target
        .index
        .languages
        .rust_paths
        .use_scopes
        .exported_macros
        .remove(CONDITIONAL_EXPORT);
    Ok(())
}

fn file_expansions_proven<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    proof: FileProof<'_>,
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let FileProof {
        file,
        root,
        walk,
        graph,
    } = proof;
    let Some(mut sites) = expansion_sites(target.budget, &file.import_bindings, cancelled)? else {
        return Ok(false);
    };
    for site in &file.references {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !site
            .resolution_name
            .as_deref()
            .is_some_and(|name| name.starts_with(super::super::RUST_MACRO_RESOLUTION_PREFIX))
        {
            continue;
        }
        let Some(name) = sites.remove(&site.span.start_byte()) else {
            return Ok(false);
        };
        let request = ResolutionRequest {
            file_id: &file.file.file_id,
            file_path: &file.file.normalized_path,
            language: "rust",
            import_bindings: super::super::ImportBindingSelection::empty(),
            owner: site.owner.as_ref(),
            name,
            dispatch: super::super::ReferenceDispatch::Static,
            kind: super::super::ReferenceKind::Calls,
            span: site.span,
        };
        if !rust_reexport_chains::standard_macro(
            target.index,
            (&request, name, &mut *walk),
            cancelled,
        )? {
            return Ok(false);
        }
        for &provider in walk.providers() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            graph.dependency(target.budget, (root, provider))?;
        }
    }
    Ok(sites.is_empty())
}

fn expansion_sites<'file, Cancel>(
    budget: &mut ResolveBudget,
    bindings: &'file [ExtractedImportBinding],
    cancelled: &mut Cancel,
) -> Result<Option<HashMap<u64, &'file str>>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut sites = HashMap::new();
    for binding in bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !matches!(
            binding.module_specifier.as_str(),
            "<rust-opaque-root-macro>"
                | "<rust-opaque-macro>"
                | "<rust-assert-expression-arguments>"
        ) {
            continue;
        }
        let Ok(offset) = binding.imported_name.parse::<u64>() else {
            return Ok(None);
        };
        budget.charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<(u64, &str)>()))?;
        sites.try_reserve(1).map_err(|_| StageItemFailure)?;
        if sites.insert(offset, binding.local_name.as_str()).is_some() {
            return Ok(None);
        }
    }
    Ok(Some(sites))
}
