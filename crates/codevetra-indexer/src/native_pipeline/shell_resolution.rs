//! Index functions loaded by a proven top-level source edge once per script.
use super::{
    ExtractedImportBinding, FileId, HashMap, ImportBindingKind, ModuleFileMatch, NativeFileFacts,
    RESOLUTION_MAP_NODE_ALLOWANCE, ReferenceKind, ReferenceResolution, ResolutionCandidate,
    ResolutionIndex, ResolutionIndexTarget, ResolutionRequest, ResolvedTarget, StageItemFailure,
    SymbolKind, module_file_match, normalize_include_path, normalize_root_module_path,
    shell_command_language, size_of, try_clone_text, usize_to_u64,
};

use std::collections::HashSet;

type Functions = HashMap<String, Option<SourceFunction>>;

#[derive(Default)]
pub(super) struct SourceIndex {
    loads: HashMap<FileId, ScriptLoads>,
    functions: HashMap<FileId, Functions>,
}

struct ScriptLoads {
    paths: HashMap<FileId, u64>,
    complete: bool,
    uses_entry_directory: bool,
}

struct SourceFunction {
    target: ResolvedTarget,
    loaded_at: u64,
}

pub(super) fn metadata_binding(language: &str, binding: &ExtractedImportBinding) -> bool {
    shell_command_language(language)
        && matches!(
            binding.kind,
            ImportBindingKind::Namespace | ImportBindingKind::ShellScriptRelative
        )
        && binding.local_name == "*"
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if !shell_command_language(&file.file.language) {
        return Ok(());
    }
    let mut loads = HashMap::<FileId, u64>::new();
    let mut proven = true;
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !metadata_binding(&file.file.language, binding) {
            continue;
        }
        let Some(loaded) = loaded_file(target.index, (file, binding)) else {
            proven = false;
            continue;
        };
        if let Some(position) = loads.get_mut(loaded) {
            *position = (*position).min(binding.span.end_byte());
            continue;
        }
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(FileId, u64)>() + loaded.as_str().len()),
        )?;
        loads.try_reserve(1).map_err(|_| StageItemFailure)?;
        loads.insert(loaded.clone(), binding.span.end_byte());
    }
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(FileId, ScriptLoads)>() + file.file.file_id.as_str().len()),
    )?;
    target
        .index
        .languages
        .shell_sources
        .loads
        .try_reserve(1)
        .map_err(|_| StageItemFailure)?;
    target.index.languages.shell_sources.loads.insert(
        file.file.file_id.clone(),
        ScriptLoads {
            paths: loads,
            complete: proven,
            uses_entry_directory: file
                .import_bindings
                .iter()
                .any(|binding| binding.kind == ImportBindingKind::ShellScriptRelative),
        },
    );
    Ok(())
}

fn loaded_file<'a>(
    index: &'a ResolutionIndex,
    query: (&NativeFileFacts, &ExtractedImportBinding),
) -> Option<&'a FileId> {
    let (file, binding) = query;
    let language = &file.file.language;
    let anchored = binding.kind == ImportBindingKind::ShellScriptRelative;
    if !anchored && !binding.module_specifier.contains('/') {
        return None;
    }
    let script = normalize_include_path(&file.file.normalized_path, &binding.module_specifier)?;
    let script = module_file_match(
        index.modules.exact.get(&script),
        &index.modules.files,
        language,
    );
    if anchored {
        return match script {
            ModuleFileMatch::Unique(file) => Some(file),
            ModuleFileMatch::Missing | ModuleFileMatch::Ambiguous => None,
        };
    }
    let root = normalize_root_module_path(&binding.module_specifier);
    let root = root.as_deref().map_or(ModuleFileMatch::Missing, |path| {
        module_file_match(
            index.modules.exact.get(path),
            &index.modules.files,
            language,
        )
    });
    match (script, root) {
        (ModuleFileMatch::Unique(a), ModuleFileMatch::Unique(b)) if a == b => Some(a),
        (ModuleFileMatch::Unique(a), ModuleFileMatch::Missing)
        | (ModuleFileMatch::Missing, ModuleFileMatch::Unique(a)) => Some(a),
        _ => None,
    }
}

pub(super) fn finalize<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let functions = index_functions(target, cancelled)?;
    let blocked = blocked_sources(target, &functions, cancelled)?;
    for (source, loads) in std::mem::take(&mut target.index.languages.shell_sources.loads) {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if blocked.contains(&source) {
            continue;
        }
        let names = loaded_functions(target, (&functions, loads.paths), cancelled)?;
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(FileId, Functions)>() + source.as_str().len()),
        )?;
        target
            .index
            .languages
            .shell_sources
            .functions
            .try_reserve(1)
            .map_err(|_| StageItemFailure)?;
        target
            .index
            .languages
            .shell_sources
            .functions
            .insert(source, names);
    }
    Ok(())
}

fn loaded_functions<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    input: (&HashMap<FileId, Functions>, HashMap<FileId, u64>),
    cancelled: &mut Cancel,
) -> Result<Functions, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let (functions, loads) = input;
    let mut names = Functions::new();
    for (loaded, position) in loads {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(functions) = functions.get(&loaded) else {
            continue;
        };
        for (name, function) in functions {
            if cancelled() {
                return Err(StageItemFailure);
            }
            merge_function(target, (&mut names, name), (function.as_ref(), position))?;
        }
    }
    Ok(names)
}

struct LoadEffects {
    parents: HashMap<FileId, Vec<FileId>>,
    blocked: HashSet<FileId>,
    queue: Vec<FileId>,
}

fn blocked_sources<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    functions: &HashMap<FileId, Functions>,
    cancelled: &mut Cancel,
) -> Result<HashSet<FileId>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let LoadEffects {
        parents,
        mut blocked,
        mut queue,
    } = load_effects(target, cancelled)?;
    let mut shadows = HashSet::new();
    let mut pending = Vec::new();
    for (file, definitions) in functions {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if definitions.contains_key("dirname") {
            add_blocked((target.budget, &mut shadows, &mut pending), file)?;
        }
    }
    propagate_to_sources(
        &parents,
        (target.budget, &mut shadows, &mut pending),
        cancelled,
    )?;
    for file in shadows {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if target
            .index
            .languages
            .shell_sources
            .loads
            .get(&file)
            .is_some_and(|loads| loads.uses_entry_directory)
        {
            add_blocked((target.budget, &mut blocked, &mut queue), &file)?;
        }
    }
    propagate_to_sources(
        &parents,
        (target.budget, &mut blocked, &mut queue),
        cancelled,
    )?;
    Ok(blocked)
}

fn propagate_to_sources(
    parents: &HashMap<FileId, Vec<FileId>>,
    state: (
        &mut super::ResolveBudget,
        &mut HashSet<FileId>,
        &mut Vec<FileId>,
    ),
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    let (budget, reached, queue) = state;
    while let Some(file) = queue.pop() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if let Some(callers) = parents.get(&file) {
            for caller in callers {
                if cancelled() {
                    return Err(StageItemFailure);
                }
                add_blocked((budget, reached, queue), caller)?;
            }
        }
    }
    Ok(())
}

fn load_effects<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut Cancel,
) -> Result<LoadEffects, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut parents = HashMap::<FileId, Vec<FileId>>::new();
    let mut blocked = HashSet::new();
    let mut queue = Vec::new();
    for (source, loads) in &target.index.languages.shell_sources.loads {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !loads.complete {
            add_blocked((target.budget, &mut blocked, &mut queue), source)?;
        }
        for loaded in loads.paths.keys() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            add_parent((target.budget, &mut parents), (loaded, source))?;
            if target
                .index
                .languages
                .shell_sources
                .loads
                .get(loaded)
                .is_some_and(|lib| lib.uses_entry_directory)
            {
                // Sourcing a library preserves the entry script's $0.
                add_blocked((target.budget, &mut blocked, &mut queue), loaded)?;
            }
        }
    }
    Ok(LoadEffects {
        parents,
        blocked,
        queue,
    })
}

fn add_blocked(
    state: (
        &mut super::ResolveBudget,
        &mut HashSet<FileId>,
        &mut Vec<FileId>,
    ),
    file: &FileId,
) -> Result<(), StageItemFailure> {
    let (budget, blocked, queue) = state;
    if blocked.contains(file) {
        return Ok(());
    }
    budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64((size_of::<FileId>() + file.as_str().len()) * 2),
    )?;
    blocked.try_reserve(1).map_err(|_| StageItemFailure)?;
    queue.try_reserve(1).map_err(|_| StageItemFailure)?;
    blocked.insert(file.clone());
    queue.push(file.clone());
    Ok(())
}

fn add_parent(
    state: (&mut super::ResolveBudget, &mut HashMap<FileId, Vec<FileId>>),
    edge: (&FileId, &FileId),
) -> Result<(), StageItemFailure> {
    let (budget, parents) = state;
    let (loaded, source) = edge;
    if !parents.contains_key(loaded) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(FileId, Vec<FileId>)>() + loaded.as_str().len()),
        )?;
        parents.try_reserve(1).map_err(|_| StageItemFailure)?;
        parents.insert(loaded.clone(), Vec::new());
    }
    budget.charge(usize_to_u64(size_of::<FileId>() + source.as_str().len()))?;
    let sources = parents.get_mut(loaded).ok_or(StageItemFailure)?;
    sources.try_reserve(1).map_err(|_| StageItemFailure)?;
    sources.push(source.clone());
    Ok(())
}

fn index_functions<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut Cancel,
) -> Result<HashMap<FileId, Functions>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut functions = HashMap::<FileId, Functions>::new();
    for (name, bucket) in &target.index.candidates {
        for candidate in bucket.as_slice() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if !source_function(target.index, (name, candidate)) {
                continue;
            }
            if !functions.contains_key(&candidate.file_id) {
                target.budget.charge(
                    RESOLUTION_MAP_NODE_ALLOWANCE
                        + usize_to_u64(
                            size_of::<(FileId, Functions)>() + candidate.file_id.as_str().len(),
                        ),
                )?;
                functions.try_reserve(1).map_err(|_| StageItemFailure)?;
                functions.insert(candidate.file_id.clone(), Functions::new());
            }
            let names = functions
                .get_mut(&candidate.file_id)
                .ok_or(StageItemFailure)?;
            if let Some(existing) = names.get_mut(name) {
                *existing = None;
                continue;
            }
            target
                .budget
                .charge(function_bytes(name, candidate.symbol_id.as_str()))?;
            names.try_reserve(1).map_err(|_| StageItemFailure)?;
            names.insert(
                try_clone_text(name)?,
                Some(SourceFunction {
                    target: ResolvedTarget {
                        symbol_id: candidate.symbol_id.clone(),
                        kind: candidate.kind,
                        confidence: 1.0,
                        provenance: "native-shell-source",
                    },
                    loaded_at: 0,
                }),
            );
        }
    }
    Ok(functions)
}

fn source_function(index: &ResolutionIndex, query: (&str, &ResolutionCandidate)) -> bool {
    let (name, candidate) = query;
    candidate.kind == SymbolKind::Function
        && candidate.top_level
        && candidate.qualified_name == name
        && index
            .modules
            .files
            .get(&candidate.file_id)
            .is_some_and(|file| shell_command_language(&file.language))
}

fn function_bytes(name: &str, symbol: &str) -> u64 {
    RESOLUTION_MAP_NODE_ALLOWANCE
        + usize_to_u64(size_of::<(String, Option<SourceFunction>)>() + name.len() + symbol.len())
}

fn merge_function(
    target: &mut ResolutionIndexTarget<'_>,
    query: (&mut Functions, &str),
    loaded: (Option<&SourceFunction>, u64),
) -> Result<(), StageItemFailure> {
    let (names, name) = query;
    let (function, position) = loaded;
    if let Some(existing) = names.get_mut(name) {
        if let (Some(existing), Some(function)) = (existing.as_mut(), function)
            && existing.target.symbol_id == function.target.symbol_id
        {
            existing.loaded_at = existing.loaded_at.min(position);
            return Ok(());
        }
        *existing = None;
        return Ok(());
    }
    target.budget.charge(function_bytes(
        name,
        function.map_or("", |f| f.target.symbol_id.as_str()),
    ))?;
    names.try_reserve(1).map_err(|_| StageItemFailure)?;
    names.insert(
        try_clone_text(name)?,
        function.map(|function| SourceFunction {
            target: copy_target(&function.target),
            loaded_at: position,
        }),
    );
    Ok(())
}

pub(super) fn resolve<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<Option<ReferenceResolution>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if cancelled() {
        return Err(StageItemFailure);
    }
    if !shell_command_language(request.language) || request.kind != ReferenceKind::Calls {
        return Ok(None);
    }
    let function = index
        .languages
        .shell_sources
        .functions
        .get(request.file_id)
        .and_then(|names| names.get(request.name))
        .and_then(Option::as_ref)
        .filter(|function| function.loaded_at <= request.span.start_byte());
    Ok(function.map(|function| ReferenceResolution::resolved(copy_target(&function.target))))
}

fn copy_target(target: &ResolvedTarget) -> ResolvedTarget {
    ResolvedTarget {
        symbol_id: target.symbol_id.clone(),
        kind: target.kind,
        confidence: target.confidence,
        provenance: target.provenance,
    }
}
