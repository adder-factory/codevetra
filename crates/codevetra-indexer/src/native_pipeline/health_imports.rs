//! Project evidence for conditional SQL and logging operations.
use super::{
    BTreeMap, BTreeSet, DeclarationSyntax, ExtractedImportBinding, FileId, GenerationFacts,
    ImportBindingKind, ModuleResolutionRequest, NativeFileFacts, RESOLUTION_MAP_NODE_ALLOWANCE,
    ReferenceInput, ReferenceKind, ResolutionIndex, ResolveBudget, SearchDocumentInput,
    StageItemFailure, SymbolId, resolve_module_file, symbol_health_metadata, usize_to_u64,
};

/// Exported JSON-line adapters and whether a cross-file call uses each one.
type LoggingSinks<'index> = BTreeMap<&'index SymbolId, (&'index FileId, bool)>;

/// A cross-file resolved call establishes the role of an exported JSON-line
/// adapter. Source-only comparisons keep the original console evidence.
pub(super) fn confirm_logging_adapters(
    index: &ResolutionIndex,
    facts: &mut GenerationFacts,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    let mut sinks = logging_adapter_sinks(index, budget, cancelled)?;
    if sinks.is_empty() {
        return Ok(());
    }
    mark_cross_file_calls(&facts.references, &mut sinks, cancelled)?;
    confirm_used_adapters(&mut facts.documents, &sinks, cancelled)
}

fn logging_adapter_sinks<'index>(
    index: &'index ResolutionIndex,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<LoggingSinks<'index>, StageItemFailure> {
    let mut sinks = BTreeMap::new();
    for (file, exports) in &index.exports {
        for export in exports.values().flatten() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if export.declaration_syntax == DeclarationSyntax::JavaScriptLogAdapter {
                budget.charge(
                    RESOLUTION_MAP_NODE_ALLOWANCE
                        + usize_to_u64(size_of::<(&SymbolId, (&FileId, bool))>()),
                )?;
                sinks.insert(&export.symbol_id, (file, false));
            }
        }
    }
    Ok(sinks)
}

fn mark_cross_file_calls(
    references: &[ReferenceInput],
    sinks: &mut LoggingSinks<'_>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for reference in references {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if reference.reference_kind == ReferenceKind::Calls.as_str()
            && reference.resolution_provenance == super::IMPORT_BINDING_PROVENANCE
            && let Some((file, used)) = reference
                .target_symbol_id
                .as_ref()
                .and_then(|id| sinks.get_mut(id))
            && *file != &reference.file_id
        {
            *used = true;
        }
    }
    Ok(())
}

fn confirm_used_adapters(
    documents: &mut [SearchDocumentInput],
    sinks: &LoggingSinks<'_>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for document in documents {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if document
            .symbol_id
            .as_ref()
            .and_then(|id| sinks.get(id))
            .is_some_and(|(_, used)| *used)
        {
            let raw = document
                .metadata
                .get_mut("health")
                .ok_or(StageItemFailure)?;
            let mut health: codevetra_extract::SymbolHealth =
                serde_json::from_value(std::mem::take(raw)).map_err(|_| StageItemFailure)?;
            health.confirm_logging_adapter();
            *raw = symbol_health_metadata(&health);
        }
    }
    Ok(())
}

pub(super) fn refine_sql(
    index: &ResolutionIndex,
    file: &mut NativeFileFacts,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    if !file
        .symbols
        .iter()
        .any(|s| s.health.operation_sites.needs_sql_imports())
    {
        return Ok(());
    }
    let proven = proven_sql_imports(index, file, budget, cancelled)?;
    for symbol in &mut file.symbols {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if symbol.health.operation_sites.needs_sql_imports() {
            symbol.health.resolve_sql_imports(&proven);
        }
    }
    Ok(())
}

/// Start offsets of the import bindings that prove a constant SQL string.
fn proven_sql_imports(
    index: &ResolutionIndex,
    file: &NativeFileFacts,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<BTreeSet<u64>, StageItemFailure> {
    let mut proven = BTreeSet::new();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if imports_constant_string(index, file, binding) {
            budget.charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<u64>()))?;
            proven.insert(binding.span.start_byte());
        }
    }
    Ok(proven)
}

/// A named relative import proves a constant only when it resolves without a
/// fallback to an exported JavaScript constant string.
fn imports_constant_string(
    index: &ResolutionIndex,
    file: &NativeFileFacts,
    binding: &ExtractedImportBinding,
) -> bool {
    if binding.kind != ImportBindingKind::Named
        || !(binding.module_specifier.starts_with("./")
            || binding.module_specifier.starts_with("../"))
    {
        return false;
    }
    let request = ModuleResolutionRequest {
        importing_path: &file.file.normalized_path,
        specifier: &binding.module_specifier,
        importing_language: &file.file.language,
    };
    if super::javascript_modules::fallback_provenance(&index.modules, request).is_some() {
        return false;
    }
    let module = resolve_module_file(&index.modules, request);
    let export = module
        .and_then(|id| index.exports.get(id))
        .and_then(|exports| exports.get(&binding.imported_name))
        .and_then(Option::as_ref);
    export.is_some_and(|export| {
        export.declaration_syntax == DeclarationSyntax::JavaScriptConstantString
    })
}
