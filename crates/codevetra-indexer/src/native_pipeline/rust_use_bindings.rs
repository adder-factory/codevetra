//! Rust use paths cannot bypass the verified scope and shadow evidence used by
//! nominal lookup. Plain impl spans establish the lexical module of a method
//! independently of the nominal type declaration.
pub(super) mod macro_exports;

use std::collections::HashSet;

use super::{
    ExtractedImportBinding, FileId, HashMap, ImportBindingKind, NativeFileFacts,
    RESOLUTION_MAP_NODE_ALLOWANCE, ResolutionCandidate, ResolutionIndex, ResolutionIndexTarget,
    ResolutionRequest, StageItemFailure, SymbolKind, resolution_candidates_for_file, size_of,
    usize_to_u64,
};

const ASSERTIONS: [&str; 6] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
];

#[derive(Default)]
pub(super) struct ImplScopes {
    pub(super) has_trait_receivers: bool,
    possible_textual_assertions: [bool; ASSERTIONS.len()],
    test_items: HashMap<FileId, Vec<(u64, u64)>>,
    exported_macros: HashMap<String, macro_exports::MacroRoots>,
    files: HashMap<FileId, FileScopes>,
}

#[derive(Default)]
struct FileScopes {
    impl_types: HashMap<u64, String>,
    item_blocks: HashMap<u64, (u64, u64)>,
    impls: Vec<(u64, u64)>,
    inline_impls: Vec<(u64, u64, super::SymbolId)>,
    receiver_methods: Vec<(u64, u64)>,
    trait_receivers: Vec<(u64, u64)>,
    lifetime_functions: Vec<(u64, u64)>,
    macros: Vec<(u64, u64)>,
    /// Argument scopes that remain opaque even to qualified type/module paths.
    opaque_qualified_arguments: Vec<(u64, u64)>,
    /// Item-position invocations can introduce items throughout a module scope.
    item_macros: Vec<(u64, u64)>,
    /// Unknown statement macros can introduce items throughout their block.
    block_macros: Vec<(u64, u64)>,
    standard_blocks: LocalSpans,
    standard_items: LocalSpans,
    extern_qualifiers: [ExternQualifier; 2],
    /// Block-effect and argument guards whose macro identity depends on imports.
    guarded_blocks: LocalSpans,
    assertion_arguments: LocalSpans,
    guarded_qualified_assertions: LocalSpans,
    defined_macros: LocalSpans,
    locals: LocalSpans,
    root_macro: bool,
    macro_import: bool,
}

#[derive(Default)]
struct ExternQualifier {
    file: bool,
    scopes: Vec<(u64, u64)>,
}

type LocalSpans = HashMap<String, Vec<(u64, u64)>>;

#[derive(Default)]
struct MacroImports<'file> {
    overrides: HashSet<&'file str>,
    unknown: Vec<(u64, u64)>,
}

pub(super) fn metadata_binding(language: &str, binding: &ExtractedImportBinding) -> bool {
    language == "rust"
        && matches!(
            binding.module_specifier.as_str(),
            "<rust-plain-root-impl>"
                | "<rust-impl-type>"
                | "<rust-test-compilation>"
                | "<rust-plain-inline-impl>"
                | "<rust-inherent-receiver-method>"
                | "<rust-trait-receiver-method>"
                | "<rust-lifetime-root-function>"
                | "<rust-inline-file-module>"
                | "<rust-scoped-module-glob>"
                | "<rust-use-visibility>"
                | "<rust-block-use>"
                | "<rust-block-item>"
                | "<rust-standard-macro-definition>"
                | "<rust-unrepresented-locals>"
                | "<rust-opaque-macro>"
                | "<rust-assert-expression-arguments>"
                | "<rust-textual-assertion>"
                | "<rust-opaque-root-macro>"
                | "<rust-opaque-block-macro>"
                | "<rust-opaque-macro-import>"
                | "<rust-extern-qualifier>"
        )
}

/// Test-gated module edges are needed to build ownership. Cargo-dependent
/// macro shadowing is indexed after those roots are known.
pub(super) fn index_test_items<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut items = Vec::new();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier == "<rust-test-compilation>" {
            push_scope(target.budget, (&mut items, binding))?;
        }
    }
    if items.is_empty() {
        return Ok(());
    }
    merge_block_scopes(&mut items, cancelled)?;
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(
                size_of::<(FileId, Vec<(u64, u64)>)>() + file.file.file_id.as_str().len(),
            ),
    )?;
    let files = &mut target.index.languages.rust_paths.use_scopes.test_items;
    files.try_reserve(1).map_err(|_| StageItemFailure)?;
    files.insert(file.file.file_id.clone(), items);
    Ok(())
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut scopes = FileScopes::default();
    let mut expansion = macro_exports::Expansion::None;
    let imports = macro_imports(target, file, cancelled)?;
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !metadata_binding("rust", binding)
            || record_local_item_extent(target.budget, &mut scopes, binding)?
        {
            continue;
        }
        if binding.module_specifier == "<rust-standard-macro-definition>"
            && binding.imported_name == "<possible-crate-export>"
        {
            macro_exports::record_macro_export(target, &file.file.file_id, &binding.local_name)?;
        }
        expansion.observe(binding, &imports);
        retain_binding(target.budget, (&mut scopes, binding), &imports)?;
    }
    macro_exports::record_expansion_scope(target, (file, &scopes, expansion))?;
    if scopes_empty(&scopes) {
        return Ok(());
    }
    let all = &mut target.index.languages.rust_paths.use_scopes;
    all.has_trait_receivers |= !scopes.trait_receivers.is_empty();
    let possible_expansion =
        scopes.root_macro || scopes.macro_import || !scopes.standard_items.is_empty();
    for (possible, name) in all.possible_textual_assertions.iter_mut().zip(ASSERTIONS) {
        *possible |= possible_expansion || scopes.defined_macros.contains_key(name);
    }
    sort_scopes(&mut scopes, cancelled)?;
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(FileId, FileScopes)>() + file.file.file_id.as_str().len()),
    )?;
    let files = &mut target.index.languages.rust_paths.use_scopes.files;
    files.try_reserve(1).map_err(|_| StageItemFailure)?;
    files.insert(file.file.file_id.clone(), scopes);
    Ok(())
}

/// Return true when the block extent is the binding's only scope metadata.
fn record_local_item_extent(
    budget: &mut super::ResolveBudget,
    scopes: &mut FileScopes,
    binding: &ExtractedImportBinding,
) -> Result<bool, StageItemFailure> {
    let Some(LocalItemExtent { start, range }) = local_item_extent(binding)? else {
        return Ok(false);
    };
    if !scopes.item_blocks.contains_key(&start) {
        budget
            .charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<(u64, (u64, u64))>()))?;
        scopes
            .item_blocks
            .try_reserve(1)
            .map_err(|_| StageItemFailure)?;
    }
    scopes.item_blocks.insert(start, range);
    Ok(binding.module_specifier == "<rust-block-item>")
}

fn sort_scopes<Cancel>(
    scopes: &mut FileScopes,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    scopes.impls.sort_unstable();
    scopes.inline_impls.sort_unstable();
    scopes.receiver_methods.sort_unstable();
    scopes.trait_receivers.sort_unstable();
    scopes.lifetime_functions.sort_unstable();
    scopes.macros.sort_unstable();
    merge_block_scopes(&mut scopes.opaque_qualified_arguments, cancelled)?;
    scopes.item_macros.sort_unstable();
    merge_block_scopes(&mut scopes.block_macros, cancelled)?;
    for spans in scopes.standard_blocks.values_mut() {
        merge_block_scopes(spans, cancelled)?;
    }
    for spans in scopes.standard_items.values_mut() {
        spans.sort_unstable();
    }
    for qualifier in &mut scopes.extern_qualifiers {
        merge_block_scopes(&mut qualifier.scopes, cancelled)?;
    }
    for spans in scopes
        .guarded_blocks
        .values_mut()
        .chain(scopes.assertion_arguments.values_mut())
        .chain(scopes.guarded_qualified_assertions.values_mut())
    {
        merge_block_scopes(spans, cancelled)?;
    }
    for spans in scopes.locals.values_mut() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        spans.sort_unstable();
    }
    if cancelled() {
        return Err(StageItemFailure);
    }
    Ok(())
}

struct LocalItemExtent {
    start: u64,
    range: (u64, u64),
}

fn local_item_extent(
    binding: &ExtractedImportBinding,
) -> Result<Option<LocalItemExtent>, StageItemFailure> {
    let number = |text: &str| text.parse::<u64>().map_err(|_| StageItemFailure);
    match binding.module_specifier.as_str() {
        "<rust-block-item>" => Ok(Some(LocalItemExtent {
            start: number(&binding.imported_name)?,
            range: (binding.span.start_byte(), binding.span.end_byte()),
        })),
        "<rust-unrepresented-locals>" if binding.imported_name != "*" => {
            let (start, end) = binding
                .imported_name
                .split_once(':')
                .ok_or(StageItemFailure)?;
            let (start, end) = (number(start)?, number(end)?);
            if start > end {
                return Err(StageItemFailure);
            }
            Ok(Some(LocalItemExtent {
                start: binding.span.start_byte(),
                range: (start, end),
            }))
        }
        _ => Ok(None),
    }
}

fn scopes_empty(scopes: &FileScopes) -> bool {
    [
        scopes.impls.is_empty(),
        scopes.impl_types.is_empty(),
        scopes.trait_receivers.is_empty(),
        scopes.inline_impls.is_empty(),
        scopes.item_blocks.is_empty(),
        scopes.lifetime_functions.is_empty(),
        scopes.macros.is_empty(),
        scopes.opaque_qualified_arguments.is_empty(),
        scopes.block_macros.is_empty(),
        scopes.standard_blocks.is_empty(),
        scopes.standard_items.is_empty(),
        scopes
            .extern_qualifiers
            .iter()
            .all(|alias| !alias.file && alias.scopes.is_empty()),
        scopes.guarded_blocks.is_empty(),
        scopes.assertion_arguments.is_empty(),
        scopes.guarded_qualified_assertions.is_empty(),
        scopes.defined_macros.is_empty(),
        scopes.locals.is_empty(),
        !scopes.macro_import,
    ]
    .into_iter()
    .all(|empty| empty)
}

fn macro_imports<'file, Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &'file NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<MacroImports<'file>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut imports = MacroImports::default();
    cargo_macro_overrides(target, (file, &mut imports), cancelled)?;
    for symbol in &file.symbols {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if let Some(name) = super::rust_path_guards::declaration_name(symbol)
            && matches!(name, "std" | "core")
        {
            retain_override(target.budget, (&mut imports.overrides, name))?;
        }
    }
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier == "<rust-opaque-macro-import>" {
            push_scope(target.budget, (&mut imports.unknown, binding))?;
        } else if !metadata_binding("rust", binding)
            && matches!(
                binding.kind,
                ImportBindingKind::Namespace | ImportBindingKind::ReExportNamed
            )
            && !standard_import(binding)
        {
            retain_override(
                target.budget,
                (
                    &mut imports.overrides,
                    super::rust_path_guards::raw_name(&binding.local_name),
                ),
            )?;
        }
    }
    withdraw_standard_imports(target.budget, (file, &mut imports), cancelled)?;
    merge_block_scopes(&mut imports.unknown, cancelled)?;
    Ok(imports)
}

fn cargo_macro_overrides<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    query: (&NativeFileFacts, &mut MacroImports<'_>),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (file, imports) = query;
    for name in ["std", "core"] {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if super::rust_dependency_paths::namespace_override(
            target.index,
            (&file.file.normalized_path, name),
        ) {
            retain_override(target.budget, (&mut imports.overrides, name))?;
        }
    }
    Ok(())
}

fn retain_override<'file>(
    budget: &mut super::ResolveBudget,
    entry: (&mut HashSet<&'file str>, &'file str),
) -> Result<(), StageItemFailure> {
    let (overrides, name) = entry;
    if overrides.contains(name) {
        return Ok(());
    }
    budget.charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<&str>()))?;
    overrides.try_reserve(1).map_err(|_| StageItemFailure)?;
    overrides.insert(name);
    Ok(())
}

fn withdraw_standard_imports<'file, Cancel>(
    budget: &mut super::ResolveBudget,
    entry: (&'file NativeFileFacts, &mut MacroImports<'file>),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (file, imports) = entry;
    if !imports.overrides.contains("std") && !imports.overrides.contains("core") {
        return Ok(());
    }
    // Chained imports through a shadowed standard root have no proven
    // standard identity. Withhold this bounded subset conservatively.
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if matches!(
            binding.kind,
            ImportBindingKind::Namespace | ImportBindingKind::ReExportNamed
        ) && standard_import(binding)
        {
            retain_override(budget, (&mut imports.overrides, &binding.local_name))?;
        }
    }
    Ok(())
}

fn standard_import(binding: &ExtractedImportBinding) -> bool {
    let module = binding.module_specifier.as_str();
    let module = module.strip_prefix("::").unwrap_or(module);
    if matches!(binding.local_name.as_str(), "std" | "core") && matches!(module, "std" | "core") {
        return true;
    }
    module
        .strip_prefix("std::")
        .or_else(|| module.strip_prefix("core::"))
        == Some(binding.local_name.as_str())
}

fn uncertain_macro(binding: &ExtractedImportBinding, imports: &MacroImports<'_>) -> bool {
    let name = binding.local_name.as_str();
    name == "*"
        || imports.overrides.contains(name)
        || imports.overrides.contains("*")
        || (!matches!(name, "std" | "core")
            && binding
                .imported_name
                .parse::<u64>()
                .ok()
                .is_none_or(|position| contains_span(&imports.unknown, (position, position))))
}

fn retain_binding(
    budget: &mut super::ResolveBudget,
    entry: (&mut FileScopes, &ExtractedImportBinding),
    imports: &MacroImports<'_>,
) -> Result<(), StageItemFailure> {
    let (scopes, binding) = entry;
    match binding.module_specifier.as_str() {
        "<rust-impl-type>" => {
            budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE
                    + usize_to_u64(size_of::<(u64, String)>() + binding.imported_name.len()),
            )?;
            scopes
                .impl_types
                .try_reserve(1)
                .map_err(|_| StageItemFailure)?;
            scopes.impl_types.insert(
                binding.span.start_byte(),
                super::try_clone_text(&binding.imported_name)?,
            );
            Ok(())
        }
        "<rust-plain-inline-impl>" => {
            let spans = &mut scopes.inline_impls;
            let capacity = spans.capacity();
            spans.try_reserve(1).map_err(|_| StageItemFailure)?;
            budget.charge(
                usize_to_u64(binding.imported_name.len())
                    + usize_to_u64(spans.capacity().saturating_sub(capacity))
                        .saturating_mul(usize_to_u64(size_of::<(u64, u64, super::SymbolId)>())),
            )?;
            let module =
                super::SymbolId::parse(&binding.imported_name).map_err(|_| StageItemFailure)?;
            spans.push((binding.span.start_byte(), binding.span.end_byte(), module));
            Ok(())
        }
        "<rust-plain-root-impl>" => push_scope(budget, (&mut scopes.impls, binding)),
        "<rust-trait-receiver-method>" => {
            push_scope(budget, (&mut scopes.trait_receivers, binding))
        }
        "<rust-inherent-receiver-method>" => {
            push_scope(budget, (&mut scopes.receiver_methods, binding))
        }
        "<rust-lifetime-root-function>" => {
            push_scope(budget, (&mut scopes.lifetime_functions, binding))
        }
        "<rust-opaque-root-macro>" => retain_root_macro(budget, (scopes, binding), imports),
        "<rust-opaque-macro>" | "<rust-assert-expression-arguments>" => {
            retain_macro_arguments(budget, (scopes, binding), imports)
        }
        "<rust-opaque-block-macro>" => retain_macro_block(budget, (scopes, binding), imports),
        "<rust-standard-macro-definition>" => {
            retain_local(budget, (&mut scopes.defined_macros, binding))
        }
        "<rust-extern-qualifier>" => retain_extern_qualifier(budget, (scopes, binding)),
        "<rust-opaque-macro-import>" => {
            scopes.macro_import = true;
            Ok(())
        }
        "<rust-textual-assertion>"
        | "<rust-test-compilation>"
        | "<rust-block-use>"
        | "<rust-inline-file-module>"
        | "<rust-scoped-module-glob>"
        | "<rust-use-visibility>" => Ok(()),
        _ => retain_local(budget, (&mut scopes.locals, binding)),
    }
}

fn retain_extern_qualifier(
    budget: &mut super::ResolveBudget,
    (scopes, binding): (&mut FileScopes, &ExtractedImportBinding),
) -> Result<(), StageItemFailure> {
    let key = super::rust_dependency_paths::qualifier_index(&binding.local_name)
        .ok_or(StageItemFailure)?;
    let alias = &mut scopes.extern_qualifiers[key];
    if binding.imported_name == "file" {
        alias.file = true;
        return Ok(());
    }
    push_scope(budget, (&mut alias.scopes, binding))
}

fn retain_root_macro(
    budget: &mut super::ResolveBudget,
    (scopes, binding): (&mut FileScopes, &ExtractedImportBinding),
    imports: &MacroImports<'_>,
) -> Result<(), StageItemFailure> {
    push_scope(budget, (&mut scopes.opaque_qualified_arguments, binding))?;
    if matches!(binding.local_name.as_str(), "std" | "core") {
        retain_local(budget, (&mut scopes.standard_items, binding))?;
    }
    if uncertain_macro(binding, imports) {
        scopes.root_macro = true;
        push_scope(budget, (&mut scopes.item_macros, binding))?;
    }
    push_scope(budget, (&mut scopes.macros, binding))
}
fn retain_macro_arguments(
    budget: &mut super::ResolveBudget,
    (scopes, binding): (&mut FileScopes, &ExtractedImportBinding),
    imports: &MacroImports<'_>,
) -> Result<(), StageItemFailure> {
    let name = binding.local_name.as_str();
    if binding.module_specifier == "<rust-assert-expression-arguments>"
        && (matches!(name, "std" | "core") || ASSERTIONS.contains(&name))
        && may_be_standard(binding, imports)
    {
        if matches!(binding.local_name.as_str(), "std" | "core") {
            retain_local(budget, (&mut scopes.standard_blocks, binding))?;
        }
        if uncertain_macro(binding, imports) {
            retain_local(budget, (&mut scopes.guarded_qualified_assertions, binding))?;
        }
        return retain_local(budget, (&mut scopes.assertion_arguments, binding));
    }
    push_scope(budget, (&mut scopes.macros, binding))?;
    if matches!(binding.local_name.as_str(), "std" | "core") {
        retain_local(budget, (&mut scopes.standard_blocks, binding))?;
    }
    if uncertain_macro(binding, imports) {
        push_scope(budget, (&mut scopes.opaque_qualified_arguments, binding))?;
    }
    Ok(())
}

fn retain_macro_block(
    budget: &mut super::ResolveBudget,
    query: (&mut FileScopes, &ExtractedImportBinding),
    imports: &MacroImports<'_>,
) -> Result<(), StageItemFailure> {
    if matches!(query.1.local_name.as_str(), "std" | "core") {
        retain_local(budget, (&mut query.0.standard_blocks, query.1))?;
    }
    if uncertain_macro(query.1, imports) {
        return retain_block_macro(budget, query, imports);
    }
    Ok(())
}

fn retain_block_macro(
    budget: &mut super::ResolveBudget,
    query: (&mut FileScopes, &ExtractedImportBinding),
    imports: &MacroImports<'_>,
) -> Result<(), StageItemFailure> {
    let (scopes, binding) = query;
    let name = binding.local_name.as_str();
    // Extraction emits at most 23 standard spellings. Keep even malformed
    // metadata bounded, so reference checks cannot grow with file size.
    let within_bound = scopes.guarded_blocks.contains_key(name) || scopes.guarded_blocks.len() < 32;
    if within_bound && may_be_standard(binding, imports) {
        return retain_local(budget, (&mut scopes.guarded_blocks, binding));
    }
    push_scope(budget, (&mut scopes.block_macros, binding))
}

fn may_be_standard(binding: &ExtractedImportBinding, imports: &MacroImports<'_>) -> bool {
    let name = binding.local_name.as_str();
    if matches!(name, "std" | "core") {
        !imports.overrides.contains(name)
    } else {
        name != "*" && imports.unknown.is_empty()
    }
}

fn merge_block_scopes<Cancel>(
    scopes: &mut Vec<(u64, u64)>,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    scopes.sort_unstable();
    let mut retained = 0;
    for position in 0..scopes.len() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let (start, end) = scopes[position];
        if retained > 0 && start <= scopes[retained - 1].1 {
            scopes[retained - 1].1 = scopes[retained - 1].1.max(end);
        } else {
            scopes[retained] = (start, end);
            retained += 1;
        }
    }
    scopes.truncate(retained);
    Ok(())
}

fn retain_local(
    budget: &mut super::ResolveBudget,
    entry: (&mut LocalSpans, &ExtractedImportBinding),
) -> Result<(), StageItemFailure> {
    let (locals, binding) = entry;
    if !locals.contains_key(&binding.local_name) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(String, Vec<(u64, u64)>)>() + binding.local_name.len()),
        )?;
        locals.try_reserve(1).map_err(|_| StageItemFailure)?;
        locals.insert(super::try_clone_text(&binding.local_name)?, Vec::new());
    }
    let spans = locals
        .get_mut(&binding.local_name)
        .ok_or(StageItemFailure)?;
    push_scope(budget, (spans, binding))
}

fn push_scope(
    budget: &mut super::ResolveBudget,
    entry: (&mut Vec<(u64, u64)>, &ExtractedImportBinding),
) -> Result<(), StageItemFailure> {
    let (scopes, binding) = entry;
    let previous_capacity = scopes.capacity();
    scopes.try_reserve(1).map_err(|_| StageItemFailure)?;
    budget.charge(
        usize_to_u64(scopes.capacity().saturating_sub(previous_capacity))
            .saturating_mul(usize_to_u64(size_of::<(u64, u64)>())),
    )?;
    scopes.push((binding.span.start_byte(), binding.span.end_byte()));
    Ok(())
}

pub(super) fn trait_receiver(index: &ResolutionIndex, file: &FileId, span: (u64, u64)) -> bool {
    file_scopes(index, file)
        .is_some_and(|scopes| scopes.trait_receivers.binary_search(&span).is_ok())
}

pub(super) fn test_site(index: &ResolutionIndex, file: &FileId, span: super::SourceSpan) -> bool {
    test_bytes(index, file, (span.start_byte(), span.end_byte()))
}

pub(super) fn test_bytes(index: &ResolutionIndex, file: &FileId, bytes: (u64, u64)) -> bool {
    index
        .languages
        .rust_paths
        .use_scopes
        .test_items
        .get(file)
        .is_some_and(|items| contains_span(items, bytes))
}

pub(super) fn plain_impl(index: &ResolutionIndex, request: &ResolutionRequest<'_>) -> bool {
    let Some(file) = file_scopes(index, request.file_id) else {
        return false;
    };
    contains_span(
        &file.impls,
        (request.span.start_byte(), request.span.end_byte()),
    )
}

/// Resolve a local nominal type in the module of its impl. The reference
/// stays in the declaring file even when the graph edge starts in another.
pub(super) fn bind_impl_source<Cancel>(
    index: &ResolutionIndex,
    (file, reference): (&super::FileDocumentIdentity, &mut super::ExtractedReference),
    cancelled: &mut Cancel,
) -> Result<Option<super::SymbolId>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if file.language != "rust" || reference.kind != super::ReferenceKind::Implements {
        return Ok(None);
    }
    let Some(name) = file_scopes(index, &file.file_id)
        .and_then(|scopes| scopes.impl_types.get(&reference.span.start_byte()))
    else {
        return Ok(None);
    };
    let request = ResolutionRequest {
        file_id: &file.file_id,
        file_path: &file.path,
        language: &file.language,
        import_bindings: super::ImportBindingSelection::empty(),
        owner: reference.owner.as_ref(),
        name,
        dispatch: super::ReferenceDispatch::Static,
        kind: reference.kind,
        span: reference.span,
    };
    let Some(scope) = super::rust_inline_modules::enclosing(index, &request, cancelled)? else {
        return Ok(None);
    };
    let target = if super::rust_path_resolution::local_path(name) {
        super::rust_path_resolution::resolve_path(index, (&request, name), cancelled)?
    } else {
        super::rust_path_resolution::resolve_in_scope(index, (&request, scope, name), cancelled)?
    };
    let source = target
        .filter(|target| {
            matches!(
                target.kind,
                SymbolKind::Enum | SymbolKind::Struct | SymbolKind::Union | SymbolKind::TypeAlias
            )
        })
        .map(|target| target.symbol_id);
    // Cross-file references must retain a local owner. In particular, never
    // keep a same-spelled file-root type in place of a type from another scope.
    reference.owner = source
        .as_ref()
        .filter(|id| {
            index
                .qualtype
                .owners
                .get(*id)
                .and_then(|owner| owner.source_scope.as_ref())
                .is_some_and(|(source_file, _, _)| source_file == &file.file_id)
        })
        .cloned();
    Ok(source)
}

/// An impl's lexical owner comes from its AST position, including when the
/// implemented type is declared in another module.
pub(super) fn inline_impl_module<'a>(
    index: &'a ResolutionIndex,
    request: &ResolutionRequest<'_>,
) -> Option<&'a super::SymbolId> {
    let spans = &file_scopes(index, request.file_id)?.inline_impls;
    let position = spans.partition_point(|(start, _, _)| *start <= request.span.start_byte());
    let (_, end, module) = spans.get(position.checked_sub(1)?)?;
    (*end >= request.span.end_byte()).then_some(module)
}

/// Prove a receiver call and its uniquely named method share a root inherent impl.
pub(super) fn same_impl_method<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<Option<super::ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if request.language != "rust"
        || request.dispatch != super::ReferenceDispatch::RustSelf
        || request.kind != super::ReferenceKind::Calls
    {
        return Ok(None);
    }
    let Some((_, method)) = request.name.rsplit_once("::") else {
        return Ok(None);
    };
    let Some((file, receiver, scope)) = inherent_caller(index, request) else {
        return Ok(None);
    };
    let candidates = resolution_candidates_for_file(index, method, request.file_id);
    let target = super::select_candidate(
        candidates,
        |candidate| {
            candidate.kind == SymbolKind::Method
                && !candidate.static_member
                && candidate.qualified_name.rsplit_once("::") == Some((receiver, method))
        },
        cancelled,
    )?;
    Ok(target
        .filter(|candidate| {
            candidate.declaration_span.0 >= scope.0
                && candidate.declaration_span.1 <= scope.1
                && file
                    .receiver_methods
                    .binary_search(&candidate.declaration_span)
                    .is_ok()
        })
        .map(|candidate| super::ResolvedTarget {
            symbol_id: candidate.symbol_id.clone(),
            kind: candidate.kind,
            confidence: super::EXACT_SAME_FILE_CONFIDENCE,
            provenance: super::EXACT_SAME_FILE_PROVENANCE,
        }))
}

fn inherent_caller<'a>(
    index: &'a ResolutionIndex,
    request: &ResolutionRequest<'_>,
) -> Option<(&'a FileScopes, &'a str, (u64, u64))> {
    let owner = index.qualtype.owners.get(request.owner?)?;
    let (source, start, end) = owner.source_scope.as_ref()?;
    let file = file_scopes(index, request.file_id)?;
    if source != request.file_id
        || file
            .receiver_methods
            .binary_search(&(*start, *end))
            .is_err()
    {
        return None;
    }
    let boundary = file
        .impls
        .partition_point(|(position, _)| position <= start);
    let scope = *file.impls[..boundary].last()?;
    let (receiver, _) = owner.name.rsplit_once("::")?;
    (*end <= scope.1).then_some((file, receiver, scope))
}

pub(super) fn lifetime_function(
    index: &ResolutionIndex,
    query: (&ResolutionRequest<'_>, &super::SymbolId),
) -> bool {
    let (request, owner) = query;
    let Some(owner) = index.qualtype.owners.get(owner) else {
        return false;
    };
    let Some((file, start, end)) = owner.source_scope.as_ref() else {
        return false;
    };
    if owner.kind != SymbolKind::Function || file != request.file_id {
        return false;
    }
    let Some(scopes) = file_scopes(index, file) else {
        return false;
    };
    let position = scopes
        .lifetime_functions
        .partition_point(|(position, _)| position < start);
    scopes.lifetime_functions.get(position) == Some(&(*start, *end))
}

pub(super) fn opaque_macro<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(file) = file_scopes(index, request.file_id) else {
        return Ok(false);
    };
    let (scopes, guarded) = if request.name.contains("::") {
        (
            &file.opaque_qualified_arguments,
            &file.guarded_qualified_assertions,
        )
    } else {
        (&file.macros, &file.assertion_arguments)
    };
    if contains_span(scopes, (request.span.start_byte(), request.span.end_byte())) {
        return Ok(true);
    }
    unproven_standard(index, (request, guarded), cancelled)
}

fn unproven_standard<Cancel>(
    index: &ResolutionIndex,
    (request, macros): (&ResolutionRequest<'_>, &LocalSpans),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    for (name, spans) in macros {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if contains_span(spans, (request.span.start_byte(), request.span.end_byte()))
            && !super::rust_reexport_chains::standard_macro(
                index,
                (
                    request,
                    name,
                    &mut super::rust_reexport_chains::Walk::default(),
                ),
                cancelled,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn root_macro(index: &ResolutionIndex, file: &FileId) -> bool {
    file_scopes(index, file).is_some_and(|scopes| {
        scopes.root_macro
            || scopes
                .standard_items
                .keys()
                .any(|name| qualifier_overridden(index, (file, None, name), None))
    })
}

pub(super) fn qualifier_overridden(
    index: &ResolutionIndex,
    (file, span, name): (&FileId, Option<super::SourceSpan>, &str),
    test_root: Option<u64>,
) -> bool {
    let Some(key) = super::rust_dependency_paths::qualifier_index(name) else {
        return true;
    };
    if super::rust_path_guards::namespace_overridden(index, file)
        || super::rust_dependency_paths::scoped_qualifier_override(
            index,
            (file, span, name),
            test_root,
        )
    {
        return true;
    }
    if super::rust_root_ownership::root(index, file)
        .and_then(|root| file_scopes(index, root))
        .is_some_and(|scopes| scopes.extern_qualifiers[key].file)
    {
        return true;
    }
    file_scopes(index, file).is_some_and(|scopes| {
        let alias = &scopes.extern_qualifiers[key];
        alias.file
            || span.map_or(!alias.scopes.is_empty(), |site| {
                contains_span(&alias.scopes, (site.start_byte(), site.end_byte()))
            })
    })
}

pub(super) fn module_qualifier(
    index: &ResolutionIndex,
    (scope, name): (super::rust_inline_modules::ModuleScope<'_>, &str),
) -> bool {
    let Some(key) = super::rust_dependency_paths::qualifier_index(name) else {
        return false;
    };
    let Some(file) = file_scopes(index, scope.file) else {
        return false;
    };
    let alias = &file.extern_qualifiers[key];
    alias.file
        || scope
            .module
            .and_then(|id| index.qualtype.owners.get(id))
            .and_then(|owner| owner.source_scope.as_ref())
            .is_some_and(|(_, _, end)| contains_span(&alias.scopes, (end.saturating_sub(1), *end)))
}

pub(super) fn macro_scope_uncertain(index: &ResolutionIndex, query: (&FileId, &str)) -> bool {
    let (file, name) = query;
    file_scopes(index, file).is_some_and(|scope| {
        root_macro(index, file) || scope.macro_import || scope.defined_macros.contains_key(name)
    })
}

fn file_scopes<'index>(
    index: &'index ResolutionIndex,
    file: &FileId,
) -> Option<&'index FileScopes> {
    index.languages.rust_paths.use_scopes.files.get(file)
}

#[derive(Default)]
pub(super) struct ShadowedAssertions(Vec<(u64, u64)>);

impl ShadowedAssertions {
    /// Check textual ancestry once per bare assertion spelling in this file.
    pub(super) fn for_file<Cancel>(
        (index, budget): (&ResolutionIndex, &mut super::ResolveBudget),
        input: &super::FileReferencesInput<'_>,
        cancelled: &mut Cancel,
    ) -> Result<Self, StageItemFailure>
    where
        Cancel: FnMut() -> bool,
    {
        let mut result = Self::default();
        let mut shadowed = index
            .languages
            .rust_paths
            .use_scopes
            .possible_textual_assertions;
        if input.identity.language != "rust" || !shadowed.contains(&true) {
            return Ok(result);
        }
        narrow_shadowed_assertions(index, (&input.identity.file_id, &mut shadowed), cancelled)?;
        if !shadowed.contains(&true) {
            return Ok(result);
        }
        for binding in &input.import_bindings {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if !matches!(
                binding.module_specifier.as_str(),
                "<rust-textual-assertion>"
                    | "<rust-assert-expression-arguments>"
                    | "<rust-opaque-macro>"
            ) {
                continue;
            }
            if ASSERTIONS
                .iter()
                .zip(shadowed)
                .any(|(&name, blocked)| blocked && name == binding.local_name)
            {
                push_scope(budget, (&mut result.0, binding))?;
            }
        }
        merge_block_scopes(&mut result.0, cancelled)?;
        Ok(result)
    }

    pub(super) fn contains(&self, span: super::SourceSpan) -> bool {
        contains_span(&self.0, (span.start_byte(), span.end_byte()))
    }
}

/// Without a proven declaring parent, any indexed textual provider is
/// possible. An owned file can narrow this to its own ancestor chain.
fn narrow_shadowed_assertions<Cancel>(
    index: &ResolutionIndex,
    (file, shadowed): (&FileId, &mut [bool; ASSERTIONS.len()]),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(root) = super::rust_root_ownership::root(index, file) else {
        return Ok(());
    };
    let scope = super::rust_inline_modules::ModuleScope {
        file,
        inline: "",
        module: None,
    };
    for (possible, name) in shadowed.iter_mut().zip(ASSERTIONS) {
        if *possible {
            *possible = !super::rust_reexport_chains::textual_macro_clear(
                index,
                (scope, root, name),
                cancelled,
            )?;
        }
    }
    Ok(())
}

fn contains_span(scopes: &[(u64, u64)], span: (u64, u64)) -> bool {
    let end = scopes.partition_point(|(start, _)| *start <= span.0);
    end.checked_sub(1)
        .and_then(|position| scopes.get(position))
        .is_some_and(|(_, end)| *end >= span.1)
}

pub(super) fn uncertain_scope<Cancel>(
    index: &ResolutionIndex,
    query: (&ResolutionRequest<'_>, (u64, u64), Option<ImportBlock>),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (request, scope, block) = query;
    let Some(file) = file_scopes(index, request.file_id) else {
        return Ok(false);
    };
    if standard_namespace_uncertain(index, (request, scope, file)) {
        return Ok(true);
    }
    // Module items affect their whole scope. Unknown block statements affect
    // only references in that block, including those before the invocation.
    if starts_in_scope(&file.item_macros, scope)
        || contains_span(
            &file.block_macros,
            (request.span.start_byte(), request.span.end_byte()),
        )
    {
        return Ok(true);
    }
    if unproven_standard(index, (request, &file.guarded_blocks), cancelled)? {
        return Ok(true);
    }
    local_value_uncertain(file, (request, scope, block), cancelled)
}

/// The walker keeps pattern bindings without synthesizing callable symbols.
/// Consult their visibility before a same-file, import, or project name wins.
pub(super) fn local_call<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<Option<super::ReferenceResolution>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if request.language != "rust"
        || request.kind != super::ReferenceKind::Calls
        || request.dispatch != super::ReferenceDispatch::Static
        || request.name.contains("::")
    {
        return Ok(None);
    }
    if pattern_binds_call(index, request, cancelled)? {
        return Ok(Some(super::ReferenceResolution::unresolved(
            super::RUST_LOCAL_CALL_PROVENANCE,
        )));
    }
    let Some(owner) = request.owner else {
        return Ok(None);
    };
    // A parameter has its own symbol and takes precedence over file items.
    let candidates = resolution_candidates_for_file(index, request.name, request.file_id);
    let raw =
        super::rust_path_guards::raw_candidates_for_file(index, (request.name, request.file_id));
    let parameter = super::select_candidate(
        candidates.iter().chain(raw),
        |candidate| {
            candidate.kind == SymbolKind::Parameter
                && candidate.parent_symbol_id.as_ref() == Some(owner)
        },
        cancelled,
    )?;
    Ok(parameter
        .map(super::lexical_scope_target)
        .map(super::ReferenceResolution::resolved))
}

fn pattern_binds_call<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(file) = file_scopes(index, request.file_id) else {
        return Ok(false);
    };
    let name = super::rust_path_guards::raw_name(request.name);
    let Some(spans) = file.locals.get(if name.is_ascii() { name } else { "*" }) else {
        return Ok(false);
    };
    let scope = request
        .owner
        .and_then(|id| index.qualtype.owners.get(id))
        .and_then(|owner| owner.source_scope.as_ref())
        .map_or((0, request.span.end_byte()), |(_, start, end)| {
            (*start, *end)
        });
    local_in_scope(file, (spans, scope, request.span), cancelled)
}

fn local_value_uncertain<Cancel>(
    file: &FileScopes,
    (request, scope, block): (&ResolutionRequest<'_>, (u64, u64), Option<ImportBlock>),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    // Patterns bind values; they do not shadow names in Rust's type namespace,
    // and a path head (`module::item`) resolves in that namespace too.
    if super::qualtype_resolution::nominal(request.kind) || request.name.contains("::") {
        return Ok(false);
    }
    let name = request.name.strip_prefix("r#").unwrap_or(request.name);
    if !name.is_ascii() {
        // Without NFC identity, an ASCII local (for example K) can also
        // shadow a differently spelled Unicode reference (Kelvin sign).
        return Ok(true);
    }
    // Only a bare call can gain a value import outside a local's lifetime.
    // Receiver guesses keep the existing whole-scope uncertainty check.
    let range = match block {
        Some(block) => Some(block.range),
        None if request.dispatch == super::ReferenceDispatch::Static
            && request.kind == super::ReferenceKind::Calls =>
        {
            Some(scope)
        }
        None => None,
    };
    for key in [name, "*"] {
        let Some(spans) = file.locals.get(key) else {
            continue;
        };
        let shadowed = match range {
            Some(range) => local_in_scope(file, (spans, range, request.span), cancelled)?,
            None => starts_in_scope(spans, scope),
        };
        if shadowed {
            return Ok(true);
        }
    }
    Ok(false)
}

fn local_in_scope<Cancel>(
    file: &FileScopes,
    (spans, range, site): (&[(u64, u64)], (u64, u64), super::SourceSpan),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let first = spans.partition_point(|span| span.0 < range.0);
    for &(start, _) in &spans[first..] {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if start >= range.1 {
            break;
        }
        if file
            .item_blocks
            .get(&start)
            .is_none_or(|range| range.0 <= site.start_byte() && site.end_byte() <= range.1)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn standard_namespace_uncertain(
    index: &ResolutionIndex,
    query: (&ResolutionRequest<'_>, (u64, u64), &FileScopes),
) -> bool {
    let (request, scope, file) = query;
    file.standard_items.iter().any(|(name, spans)| {
        starts_in_scope(spans, scope)
            && qualifier_overridden(index, (request.file_id, Some(request.span), name), None)
    }) || standard_block_fenced(index, (request, file))
}

pub(super) fn standard_namespace_fenced(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
) -> bool {
    file_scopes(index, request.file_id).is_some_and(|file| {
        file.standard_items.keys().any(|name| {
            qualifier_overridden(index, (request.file_id, Some(request.span), name), None)
        }) || standard_block_fenced(index, (request, file))
    })
}
fn standard_block_fenced(
    index: &ResolutionIndex,
    (request, file): (&ResolutionRequest<'_>, &FileScopes),
) -> bool {
    file.standard_blocks.iter().any(|(name, spans)| {
        contains_span(spans, (request.span.start_byte(), request.span.end_byte()))
            && qualifier_overridden(index, (request.file_id, Some(request.span), name), None)
    })
}

fn starts_in_scope(spans: &[(u64, u64)], scope: (u64, u64)) -> bool {
    let position = spans.partition_point(|(start, _)| *start < scope.0);
    spans
        .get(position)
        .is_some_and(|(start, _)| *start < scope.1)
}

pub(super) fn allows<Cancel>(
    index: &ResolutionIndex,
    query: (&ResolutionRequest<'_>, &ExtractedImportBinding),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (request, binding) = query;
    if request.language != "rust"
        || binding.kind != ImportBindingKind::Namespace
        || binding.module_specifier.starts_with("./")
    {
        return Ok(true);
    }
    if request.name.contains("r#") {
        // Public declaration keys retain source spelling. Do not add proof
        // until every nearer item/generic key can establish raw identity.
        return Ok(false);
    }
    if !super::rust_local_types::root_declaration(index, (request.file_id, binding.span))
        || !super::rust_local_types::use_scope_proven(index, request, cancelled)?
    {
        return Ok(false);
    }
    unshadowed(index, (request, None), cancelled)
}

#[derive(Clone, Copy)]
pub(super) struct ImportBlock {
    pub(super) range: (u64, u64),
    pub(super) named: bool,
}

impl ImportBlock {
    fn encloses(self, range: (u64, u64)) -> bool {
        self.range.0 <= range.0 && range.1 <= self.range.1
    }

    /// A parameter or declaration in an outer block cannot shadow an import
    /// in the inner block. Unknown local declaration depths remain fenced.
    pub(super) fn prefers_local(
        self,
        index: &ResolutionIndex,
        (request, candidate): (&ResolutionRequest<'_>, &ResolutionCandidate),
    ) -> bool {
        if !self.encloses(candidate.declaration_span) {
            return false;
        }
        let Some(block) = file_scopes(index, request.file_id)
            .and_then(|file| file.item_blocks.get(&candidate.declaration_span.0))
        else {
            return false;
        };
        let visible = block.0 <= request.span.start_byte() && request.span.end_byte() <= block.1;
        if !visible || !self.encloses(*block) {
            return false;
        }
        if candidate.kind == SymbolKind::Variable {
            return candidate.declaration_span.1 <= request.span.start_byte();
        }
        self.range != *block || !self.named
    }

    fn can_shadow(
        self,
        file: Option<&FileScopes>,
        (candidate, site): (&ResolutionCandidate, super::SourceSpan),
    ) -> bool {
        if !self.encloses(candidate.declaration_span) {
            return false;
        }
        file.and_then(|file| file.item_blocks.get(&candidate.declaration_span.0))
            .is_none_or(|block| block.0 <= site.start_byte() && site.end_byte() <= block.1)
    }
}

pub(super) fn unshadowed<Cancel>(
    index: &ResolutionIndex,
    query: (
        &ResolutionRequest<'_>,
        Option<super::rust_inline_modules::ModuleScope<'_>>,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    unshadowed_at(index, (query.0, query.1, None), cancelled)
}

pub(super) fn unshadowed_at<Cancel>(
    index: &ResolutionIndex,
    (request, module, block): (
        &ResolutionRequest<'_>,
        Option<super::rust_inline_modules::ModuleScope<'_>>,
        Option<ImportBlock>,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let name = request.name.split("::").next().unwrap_or(request.name);
    let candidates = resolution_candidates_for_file(index, name, request.file_id);
    let mut scope = request.owner;
    for _ in 0..=index.parents.len().saturating_add(1) {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if module.is_some_and(|module| scope == module.module) {
            return Ok(true);
        }
        if scope_shadows_name(
            candidates,
            (
                request,
                scope,
                block.map(|rule| BlockShadow {
                    rule,
                    file: file_scopes(index, request.file_id),
                }),
            ),
            cancelled,
        )? {
            return Ok(false);
        }
        let Some(owner) = scope else {
            return Ok(true);
        };
        if let Some(module) = module.and_then(|scope| scope.module)
            && index
                .qualtype
                .owners
                .get(owner)
                .is_some_and(|evidence| evidence.kind == SymbolKind::Method)
            && inline_impl_module(index, request) == Some(module)
        {
            return Ok(true);
        }
        scope = index.parents.get(owner);
    }
    Ok(false)
}

#[derive(Clone, Copy)]
struct BlockShadow<'a> {
    rule: ImportBlock,
    file: Option<&'a FileScopes>,
}

fn scope_shadows_name<Cancel>(
    candidates: &[ResolutionCandidate],
    (request, scope, block): (
        &ResolutionRequest<'_>,
        Option<&super::SymbolId>,
        Option<BlockShadow<'_>>,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    for candidate in candidates {
        if cancelled() {
            return Err(StageItemFailure);
        }
        // Qualified heads use the type namespace; an associated method names
        // a callable through its type and cannot shadow a module import.
        if request.name.contains("::") && candidate.kind == SymbolKind::Method {
            continue;
        }
        if candidate.parent_symbol_id.as_ref() == scope
            && block.is_none_or(|shadow| {
                shadow
                    .rule
                    .can_shadow(shadow.file, (candidate, request.span))
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// File modules can import private root items, but cannot reach a private
/// declaration inside a child inline module merely because it shares a file.
pub(super) fn visible(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    candidate: &ResolutionCandidate,
) -> bool {
    request.language != "rust"
        || candidate.export.exported
        || !candidate.parent_symbol_id.as_ref().is_some_and(|parent| {
            index
                .qualtype
                .owners
                .get(parent)
                .is_some_and(|owner| owner.kind == SymbolKind::Module)
        })
}
