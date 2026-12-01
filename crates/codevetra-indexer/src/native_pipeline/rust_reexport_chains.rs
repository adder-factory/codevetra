//! Paths through a facade module's `use` declarations.
//!
//! A module can re-export another module's items by name
//! (`pub(crate) use other::item;`) or by glob (`pub use other::module::*;`).
//! A path that continues through such a binding resolves the imported path
//! from the facade's declaring scope, so chains across modules and workspace
//! crates reach the single definition they name. A declared namesake shadows
//! every import; an explicit binding shadows globs; an opaque item macro may
//! declare a namesake, so it fences globs. Globs must name proven modules and
//! agree on one definition. Hop and expansion bounds, conflicting bindings,
//! private reach and ambiguity abstain to the remaining tiers.

use super::{
    HashMap, ImportBindingKind, ImportBindingSelection, ImportResolution, NativeFileFacts,
    RESOLUTION_MAP_NODE_ALLOWANCE, RUST_QUALIFIED_PATH_PROVENANCE, RUST_WORKSPACE_CRATE_PROVENANCE,
    ReferenceDispatch, ReferenceKind, ResolutionIndex, ResolutionIndexTarget, ResolutionRequest,
    ResolvedTarget, SourceSpan, StageItemFailure, SymbolId, SymbolKind,
    rust_inline_modules::ModuleScope, rust_path_resolution::ModuleLookup, size_of, try_clone_text,
    usize_to_u64,
};

/// Facade hops one path may follow before it abstains.
const MAXIMUM_HOPS: usize = 8;
/// Named and glob expansions one reference may try before it abstains.
const MAXIMUM_EXPANSIONS: usize = 32;
const MAXIMUM_PATH_BYTES: usize = 1_024;

#[derive(Default)]
pub(super) struct ReexportIndex {
    modules: HashMap<SymbolId, ModuleUses>,
    blocks: HashMap<SymbolId, Vec<BlockUses>>,
}

#[derive(Default)]
struct ModuleUses {
    /// `None` marks conflicting bindings of one name, such as cfg alternatives.
    named: HashMap<String, Option<UseEdge>>,
    globs: Vec<UseEdge>,
    opaque_glob: bool,
}

type BlockRange = (u64, u64);
type FileBlocks = HashMap<BlockRange, (SymbolId, ModuleUses)>;

struct BlockUses {
    range: BlockRange,
    uses: ModuleUses,
}

struct UseEdge {
    /// The imported path; for a glob, its module without the trailing `::*`.
    path: String,
    span: SourceSpan,
    reach: Reach,
}

/// Who may name an item through a binding, from its `use` visibility.
enum Reach {
    /// `pub use`: every crate that can reach the facade module.
    Public,
    /// `pub(crate) use`: the facade's own crate.
    Crate,
    /// An explicitly named ancestor of the declaring module.
    Restricted(String),
    /// Private and `pub(self)` bindings.
    Module,
}

/// One reference's bounded walk across facade bindings.
#[derive(Default)]
pub(super) struct Walk {
    hops: usize,
    expansions: usize,
    blocked: bool,
    providers: Option<Vec<u64>>,
    test_root: Option<u64>,
}

impl Walk {
    /// The glob expansion bound plus the starting module bounds the roots
    /// consulted by one macro proof. Reuse this scratch across all sites.
    pub(super) fn observing(budget: &mut super::ResolveBudget) -> Result<Self, StageItemFailure> {
        let count = MAXIMUM_EXPANSIONS + 1;
        budget.charge(usize_to_u64(size_of::<u64>()) * usize_to_u64(count))?;
        let mut providers = Vec::new();
        providers
            .try_reserve_exact(count)
            .map_err(|_| StageItemFailure)?;
        Ok(Self {
            providers: Some(providers),
            ..Self::default()
        })
    }

    fn restart(&mut self) {
        self.hops = 0;
        self.expansions = 0;
        self.blocked = false;
        if let Some(providers) = &mut self.providers {
            providers.clear();
        }
    }

    fn observe_root(
        &mut self,
        index: &ResolutionIndex,
        scope: ModuleScope<'_>,
    ) -> Result<bool, StageItemFailure> {
        let Some(providers) = &mut self.providers else {
            return Ok(true);
        };
        if scope.module.is_none()
            && super::rust_root_ownership::root(index, scope.file) == Some(scope.file)
        {
            let ordinal = *index
                .file_ordinals
                .get(scope.file)
                .ok_or(StageItemFailure)?;
            if !providers.contains(&ordinal) {
                if providers.len() > MAXIMUM_EXPANSIONS {
                    return Ok(false);
                }
                providers.push(ordinal);
            }
        }
        Ok(true)
    }

    pub(super) fn providers(&self) -> &[u64] {
        self.providers.as_deref().unwrap_or_default()
    }

    fn enter(&mut self) -> bool {
        if self.hops >= MAXIMUM_HOPS || self.expansions >= MAXIMUM_EXPANSIONS {
            self.blocked = true;
            return false;
        }
        self.hops += 1;
        self.expansions += 1;
        true
    }

    fn abstain(&mut self) -> Option<ResolvedTarget> {
        self.blocked = true;
        None
    }
}

/// An import symbol and its matching visibility marker share a declaration span.
struct Declaration<'file> {
    id: &'file SymbolId,
    block: Option<BlockRange>,
    start: u64,
    end: u64,
    argument: &'file str,
    restriction: Option<&'file str>,
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if file.import_bindings.is_empty() {
        return Ok(());
    }
    let declarations = declarations(target, file, cancelled)?;
    let mut blocks = FileBlocks::new();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier != "<rust-scoped-module-glob>" && !candidate_binding(binding) {
            continue;
        }
        let Some(declaration) = enclosing_declaration(&declarations, binding.span) else {
            continue;
        };
        index_reexport_binding(
            target,
            &mut blocks,
            (&file.file.file_id, binding, declaration),
        )?;
    }
    index_blocks(target, blocks, cancelled)
}

fn index_reexport_binding(
    target: &mut ResolutionIndexTarget<'_>,
    blocks: &mut FileBlocks,
    (file, binding, declaration): (
        &super::FileId,
        &super::ExtractedImportBinding,
        &Declaration<'_>,
    ),
) -> Result<(), StageItemFailure> {
    let owner = target.index.parents.get(declaration.id);
    let uses = if let Some(range) = declaration.block {
        let Some(owner) = owner else {
            return Ok(());
        };
        block_uses(blocks, (range, owner), target.budget)?
    } else {
        let key = match owner {
            Some(id)
                if target
                    .index
                    .qualtype
                    .owners
                    .get(id)
                    .is_some_and(|owner| owner.kind == SymbolKind::Module) =>
            {
                id
            }
            Some(_) => return Ok(()),
            None => target
                .index
                .file_symbols
                .get(file)
                .ok_or(StageItemFailure)?,
        };
        let modules = &mut target.index.languages.rust_paths.reexports.modules;
        module_entry(modules, key, target.budget)?
    };
    let reach = binding_reach(target.budget, binding, declaration)?;
    if binding.local_name == "*" {
        retain_glob(target.budget, (uses, binding, declaration, reach))
    } else {
        retain_named(target.budget, (uses, binding, reach))
    }
}

fn module_entry<'a>(
    modules: &'a mut HashMap<SymbolId, ModuleUses>,
    key: &SymbolId,
    budget: &mut super::ResolveBudget,
) -> Result<&'a mut ModuleUses, StageItemFailure> {
    if !modules.contains_key(key) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(SymbolId, ModuleUses)>() + key.as_str().len()),
        )?;
        modules.try_reserve(1).map_err(|_| StageItemFailure)?;
        modules.insert(key.clone(), ModuleUses::default());
    }
    modules.get_mut(key).ok_or(StageItemFailure)
}

fn block_uses<'a>(
    blocks: &'a mut FileBlocks,
    (range, owner): (BlockRange, &SymbolId),
    budget: &mut super::ResolveBudget,
) -> Result<&'a mut ModuleUses, StageItemFailure> {
    if !blocks.contains_key(&range) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(
                    size_of::<(BlockRange, (SymbolId, ModuleUses))>() + owner.as_str().len(),
                ),
        )?;
        blocks.try_reserve(1).map_err(|_| StageItemFailure)?;
        blocks.insert(range, (owner.clone(), ModuleUses::default()));
    }
    let (stored, uses) = blocks.get_mut(&range).ok_or(StageItemFailure)?;
    if stored != owner {
        return Err(StageItemFailure);
    }
    Ok(uses)
}

fn index_blocks<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    blocks: FileBlocks,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut sorted = Vec::new();
    target.budget.charge(
        usize_to_u64(blocks.len())
            .saturating_mul(usize_to_u64(
                size_of::<(BlockRange, (SymbolId, ModuleUses))>(),
            )),
    )?;
    sorted
        .try_reserve_exact(blocks.len())
        .map_err(|_| StageItemFailure)?;
    sorted.extend(blocks);
    sorted.sort_unstable_by_key(|(range, _)| *range);
    let by_owner = &mut target.index.languages.rust_paths.reexports.blocks;
    for (range, (owner, uses)) in sorted {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !by_owner.contains_key(&owner) {
            target.budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE
                    + usize_to_u64(size_of::<(SymbolId, Vec<BlockUses>)>() + owner.as_str().len()),
            )?;
            by_owner.try_reserve(1).map_err(|_| StageItemFailure)?;
            by_owner.insert(owner.clone(), Vec::new());
        }
        let scopes = by_owner.get_mut(&owner).ok_or(StageItemFailure)?;
        let cap = scopes.capacity();
        scopes.try_reserve(1).map_err(|_| StageItemFailure)?;
        target.budget.charge(
            usize_to_u64(scopes.capacity() - cap)
                .saturating_mul(usize_to_u64(size_of::<BlockUses>())),
        )?;
        scopes.push(BlockUses { range, uses });
    }
    Ok(())
}

fn binding_reach(
    budget: &mut super::ResolveBudget,
    binding: &super::ExtractedImportBinding,
    declaration: &Declaration<'_>,
) -> Result<Reach, StageItemFailure> {
    Ok(if binding.kind == ImportBindingKind::ReExportNamed {
        Reach::Public
    } else {
        match declaration.restriction {
            Some("pub") => Reach::Public,
            Some("crate") => Reach::Crate,
            None | Some("self") => Reach::Module,
            Some(path) => {
                budget.charge(usize_to_u64(path.len()))?;
                Reach::Restricted(try_clone_text(path)?)
            }
        }
    })
}

fn candidate_binding(binding: &super::ExtractedImportBinding) -> bool {
    matches!(
        binding.kind,
        ImportBindingKind::Namespace | ImportBindingKind::ReExportNamed
    ) && !binding.module_specifier.starts_with("./")
        && !super::explicit_edge_resolution::metadata_binding("rust", binding)
}

/// Module and local `use` declarations in source order, from their import symbols.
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
            id: &symbol.input.symbol_id,
            block: None,
            start: symbol.input.start_byte,
            end: symbol.input.end_byte,
            argument: &symbol.name,
            restriction: (symbol.declaration_syntax == super::DeclarationSyntax::RustCrateVisible)
                .then_some("crate"),
        });
    }
    declarations.sort_unstable_by_key(|declaration| (declaration.start, declaration.end));
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier == "<rust-block-use>" {
            record_declaration_block(&mut declarations, binding)?;
        }
        if binding.module_specifier == "<rust-use-visibility>"
            && let Ok(position) = declarations.binary_search_by_key(
                &(binding.span.start_byte(), binding.span.end_byte()),
                |declaration| (declaration.start, declaration.end),
            )
        {
            declarations[position].restriction = Some(&binding.imported_name);
        }
    }
    Ok(declarations)
}

fn record_declaration_block(
    declarations: &mut [Declaration<'_>],
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let start = binding
        .imported_name
        .parse::<u64>()
        .map_err(|_| StageItemFailure)?;
    let Ok(position) = declarations.binary_search_by_key(&start, |item| item.start) else {
        return Ok(());
    };
    let item = &mut declarations[position];
    let range = (binding.span.start_byte(), binding.span.end_byte());
    if range.0 > item.start || range.1 < item.end || item.block.is_some_and(|old| old != range) {
        return Err(StageItemFailure);
    }
    item.block = Some(range);
    Ok(())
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
    budget: &mut super::ResolveBudget,
    (uses, binding, reach): (&mut ModuleUses, &super::ExtractedImportBinding, Reach),
) -> Result<(), StageItemFailure> {
    let name = binding
        .local_name
        .rsplit("::")
        .next()
        .unwrap_or(&binding.local_name);
    let name = super::rust_path_guards::raw_name(name);
    if let Some(existing) = uses.named.get_mut(name) {
        *existing = None;
        return Ok(());
    }
    let supported = binding.module_specifier.len() <= MAXIMUM_PATH_BYTES
        && !binding.module_specifier.contains("r#")
        && !binding.local_name.contains("r#");
    let path_bytes = if supported {
        binding.module_specifier.len()
    } else {
        0
    };
    budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(String, Option<UseEdge>)>() + name.len() + path_bytes),
    )?;
    uses.named.try_reserve(1).map_err(|_| StageItemFailure)?;
    let edge = if supported {
        Some(UseEdge {
            path: try_clone_text(&binding.module_specifier)?,
            span: binding.span,
            reach,
        })
    } else {
        // The local spelling still shadows globs and the extern prelude.
        None
    };
    uses.named.insert(try_clone_text(name)?, edge);
    Ok(())
}

/// Only a whole-declaration glob (`use path::*;`) keeps its exact module; a
/// glob nested in a use list is not retained.
fn retain_glob(
    budget: &mut super::ResolveBudget,
    (uses, binding, declaration, reach): (
        &mut ModuleUses,
        &super::ExtractedImportBinding,
        &Declaration<'_>,
        Reach,
    ),
) -> Result<(), StageItemFailure> {
    let path = if binding.module_specifier == "<rust-scoped-module-glob>" {
        binding.imported_name.as_str()
    } else {
        binding.module_specifier.as_str()
    };
    let Some(module) = path.strip_suffix("::*").filter(|module| {
        !module.is_empty()
            && declaration.argument == path
            && path.len() <= MAXIMUM_PATH_BYTES
            && !path.contains("r#")
    }) else {
        uses.opaque_glob = true;
        return Ok(());
    };
    budget.charge(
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
/// that module's `use` bindings.
pub(super) fn resolve<Cancel>(
    index: &ResolutionIndex,
    (request, path, walk): (&ResolutionRequest<'_>, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if index.languages.rust_paths.reexports.modules.is_empty()
        || path.len() > MAXIMUM_PATH_BYTES
        || path.contains("r#")
    {
        return Ok(None);
    }
    let Some((scope, rest)) = proven_prefix(index, (request, path), cancelled)? else {
        return Ok(None);
    };
    let target = through(index, (Hop::new(request, scope, rest), walk), cancelled)?;
    if walk.blocked {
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

/// Resolve a lexical import at an inline call site before the file's import
/// and project-name fallbacks. A binding conflict in this module is decisive.
pub(super) fn inline_binding<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<Option<super::ReferenceResolution>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if request.owner.is_none() || super::rust_path_resolution::local_path(request.name) {
        return Ok(None);
    }
    let Some(scope) = super::rust_inline_modules::enclosing(index, request, cancelled)? else {
        return Ok(None);
    };
    let Some(uses) = scope
        .module
        .and_then(|id| index.languages.rust_paths.reexports.modules.get(id))
    else {
        return Ok(None);
    };
    let head = request.name.split("::").next().unwrap_or(request.name);
    if !uses.named.contains_key(head) && uses.globs.is_empty() && !uses.opaque_glob
        || super::rust_uniform_paths::declared_head(index, (scope, request.name), cancelled)?
    {
        return Ok(None);
    }
    let mut walk = Walk::default();
    let unshadowed =
        super::rust_local_types::scoped_use_proven(index, (request, scope.module), cancelled)?
            && super::rust_use_bindings::unshadowed(index, (request, Some(scope)), cancelled)?;
    let target = if unshadowed {
        let mut hop = Hop::new(request, scope, request.name);
        hop.lexical = true;
        through(index, (hop, &mut walk), cancelled)?
    } else {
        walk.abstain()
    };
    // An unbound name in proven glob modules leaves later resolver tiers
    // available, including the Rust prelude. Conflicts stay authoritative.
    if target.is_none() && !walk.blocked && !uses.named.contains_key(head) {
        return Ok(None);
    }
    let target = target
        .filter(|target| !walk.blocked && super::reference_kind_admits(request.kind, target.kind));
    Ok(Some(target.map_or_else(
        || super::ReferenceResolution::unresolved(super::UNRESOLVED_IMPORT_PROVENANCE),
        |mut target| {
            target.provenance = super::IMPORT_BINDING_PROVENANCE;
            super::ReferenceResolution::resolved(target)
        },
    )))
}

/// A clean miss yields to the remaining language and exact import/path
/// tiers. A unique declaration elsewhere is insufficient scope evidence.
pub(super) fn permits_name_guess<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if request.language != "rust"
        || request.dispatch != ReferenceDispatch::Static
        || request.owner.is_none()
        || super::rust_path_resolution::local_path(request.name)
    {
        return Ok(true);
    }
    let Some(module) = super::rust_inline_modules::enclosing(index, request, cancelled)?
        .and_then(|scope| scope.module)
    else {
        return Ok(true);
    };
    let imports = &index.languages.rust_paths.reexports;
    if imports
        .modules
        .get(module)
        .is_some_and(ModuleUses::has_globs)
    {
        return Ok(false);
    }
    if let Some(blocks) = request.owner.and_then(|owner| imports.blocks.get(owner)) {
        for block in blocks {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if block.contains(request) && block.uses.has_globs() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Check the callable's actual blocks from the call site outward. Callable
/// locals and parameters are checked before reaching the enclosing module.
pub(super) fn block_reference<Cancel>(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    cancelled: &mut Cancel,
) -> Result<Option<super::ReferenceResolution>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if request.language != "rust"
        || request.dispatch != ReferenceDispatch::Static
        || request.name.len() > MAXIMUM_PATH_BYTES
        || request.name.starts_with("::")
        || super::rust_path_resolution::local_path(request.name)
    {
        return Ok(None);
    }
    let Some(blocks) = request
        .owner
        .and_then(|id| index.languages.rust_paths.reexports.blocks.get(id))
    else {
        return Ok(None);
    };
    let Some(scope) = super::rust_inline_modules::enclosing(index, request, cancelled)? else {
        return Ok(None);
    };
    if scope.module.is_none() {
        return Ok(None);
    }
    let mut hop = Hop::new(request, scope, request.name);
    hop.lexical = true;
    let mut walk = Walk::default();
    for block in blocks.iter().rev() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !block.applies(request, hop.head) {
            continue;
        }
        if let Some(resolution) = from_block(index, (hop, block, &mut walk), cancelled)? {
            return Ok(Some(resolution));
        }
    }
    Ok(None)
}

fn from_block<Cancel>(
    index: &ResolutionIndex,
    (hop, block, walk): (Hop<'_, '_>, &BlockUses, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<super::ReferenceResolution>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let request = hop.request;
    let scope = hop.facade;
    let module = scope.module.ok_or(StageItemFailure)?;
    let relation = super::rust_use_bindings::ImportBlock {
        range: block.range,
        named: block.uses.named.contains_key(hop.head),
    };
    if let Some(local) =
        super::lexical_before_module(index, (request, module, relation), cancelled)?
    {
        return super::declaration_resolution::prefer_definition(
            index,
            (request, local),
            cancelled,
        )
        .map(Some);
    }
    if !super::rust_local_types::block_use_proven(index, (request, module, relation), cancelled)?
        || !super::rust_use_bindings::unshadowed_at(
            index,
            (request, Some(scope), Some(relation)),
            cancelled,
        )?
    {
        return Ok(Some(super::ReferenceResolution::unresolved(
            super::UNRESOLVED_IMPORT_PROVENANCE,
        )));
    }
    if let Some(mut target) = follow_bindings(index, (hop, &block.uses, &mut *walk), cancelled)?
        .filter(|target| !walk.blocked && super::reference_kind_admits(request.kind, target.kind))
    {
        target.provenance = super::IMPORT_BINDING_PROVENANCE;
        return Ok(Some(super::ReferenceResolution::resolved(target)));
    }
    if walk.blocked || block.uses.named.contains_key(hop.head) {
        return Ok(Some(super::ReferenceResolution::unresolved(
            super::UNRESOLVED_IMPORT_PROVENANCE,
        )));
    }
    Ok(None)
}

impl ModuleUses {
    fn has_globs(&self) -> bool {
        !self.globs.is_empty() || self.opaque_glob
    }
}

impl BlockUses {
    fn contains(&self, request: &ResolutionRequest<'_>) -> bool {
        self.range.0 <= request.span.start_byte() && request.span.end_byte() <= self.range.1
    }
    fn applies(&self, request: &ResolutionRequest<'_>, head: &str) -> bool {
        self.contains(request) && (self.uses.named.contains_key(head) || self.uses.has_globs())
    }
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
    facade: ModuleScope<'a>,
    head: &'a str,
    tail: &'a str,
    lexical: bool,
}

impl<'a, 'request> Hop<'a, 'request> {
    fn new(
        request: &'a ResolutionRequest<'request>,
        facade: ModuleScope<'a>,
        rest: &'a str,
    ) -> Self {
        let (head, tail) = rest.split_once("::").unwrap_or((rest, ""));
        Self {
            request,
            facade,
            head,
            tail,
            lexical: false,
        }
    }
}

/// Continue `rest` through the bindings of a proven module scope.
fn through<Cancel>(
    index: &ResolutionIndex,
    (hop, walk): (Hop<'_, '_>, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let scope = hop.facade;
    let Some(uses) = module_uses(index, scope) else {
        return Ok(None);
    };
    if super::rust_uniform_paths::declared_head(index, (scope, hop.head), cancelled)? {
        return Ok(walk.abstain());
    }
    follow_bindings(index, (hop, uses, walk), cancelled)
}

fn follow_bindings<Cancel>(
    index: &ResolutionIndex,
    (hop, uses, walk): (Hop<'_, '_>, &ModuleUses, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    match uses.named.get(hop.head) {
        Some(Some(edge)) => named(index, (hop, edge, walk), cancelled),
        Some(None) => Ok(walk.abstain()),
        None if uses.opaque_glob => Ok(walk.abstain()),
        None => globs(index, (hop, &uses.globs, walk), cancelled),
    }
}

fn module_uses<'a>(index: &'a ResolutionIndex, scope: ModuleScope<'_>) -> Option<&'a ModuleUses> {
    let key = scope
        .module
        .or_else(|| index.file_symbols.get(scope.file))?;
    index.languages.rust_paths.reexports.modules.get(key)
}

#[derive(Clone, Copy)]
enum LookupNamespace {
    Item,
    Macro,
}

/// An external crate is eligible after a glob miss only if no provider can
/// supply the path head. A proven module whose requested leaf is missing still
/// shadows the external crate. Negative proof spends the same walk budget.
fn globs_lack_head<Cancel>(
    index: &ResolutionIndex,
    (scope, head, walk, namespace): (ModuleScope<'_>, &str, &mut Walk, LookupNamespace),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let uses = module_uses(index, scope);
    let opaque = match namespace {
        LookupNamespace::Item => {
            super::rust_use_bindings::root_macro(index, scope.file)
                || super::rust_use_bindings::module_qualifier(index, (scope, head))
                || super::rust_uniform_paths::declared_head(index, (scope, head), cancelled)?
        }
        LookupNamespace::Macro => {
            super::rust_root_ownership::root(index, scope.file).is_none()
                || !walk.observe_root(index, scope)?
                || super::rust_use_bindings::macro_exports::root_exports_macro(index, (scope, head))
                || super::rust_use_bindings::macro_scope_uncertain(index, (scope.file, head))
                || super::rust_scoped_modules::macro_import_conflict(
                    index,
                    (scope, head),
                    (
                        uses.is_some_and(|uses| uses.named.contains_key(head)),
                        uses.is_some_and(ModuleUses::has_globs),
                    ),
                )
        }
    };
    if opaque {
        return Ok(false);
    }
    let Some(uses) = uses else {
        return Ok(true);
    };
    bindings_lack_head(index, (scope, head, uses, walk, namespace), cancelled)
}

fn bindings_lack_head<Cancel>(
    index: &ResolutionIndex,
    (scope, head, uses, walk, namespace): (
        ModuleScope<'_>,
        &str,
        &ModuleUses,
        &mut Walk,
        LookupNamespace,
    ),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if uses.opaque_glob {
        return Ok(false);
    }
    if let Some(named) = uses.named.get(head) {
        let Some(edge) = named else {
            return Ok(false);
        };
        if matches!(namespace, LookupNamespace::Item)
            || !named_allows_standard_macro(index, (scope, head, edge, &mut *walk), cancelled)?
        {
            return Ok(false);
        }
    }
    for edge in &uses.globs {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(module) = bound_module(index, (scope, edge.span, &edge.path), cancelled)? else {
            return Ok(false);
        };
        if !walk.enter() {
            return Ok(false);
        }
        let absent = globs_lack_head(index, (module, head, &mut *walk, namespace), cancelled);
        walk.hops -= 1;
        if !absent? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A use can import in several namespaces. A function named `assert_eq` in a
/// proven provider does not bind a macro, whereas a renamed or unknown macro
/// may intercept the invocation.
fn named_allows_standard_macro<Cancel>(
    index: &ResolutionIndex,
    (scope, head, edge, walk): (ModuleScope<'_>, &str, &UseEdge, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some((prefix, leaf)) = edge.path.rsplit_once("::") else {
        return Ok(false);
    };
    if leaf != head || !walk.enter() {
        return Ok(false);
    }
    let proof = if matches!(prefix, "std" | "core") {
        if super::rust_use_bindings::qualifier_overridden(
            index,
            (scope.file, Some(edge.span), prefix),
            walk.test_root,
        ) {
            Ok(false)
        } else {
            globs_lack_head(
                index,
                (scope, prefix, &mut *walk, LookupNamespace::Item),
                cancelled,
            )
        }
    } else if let Some(provider) = bound_module(index, (scope, edge.span, prefix), cancelled)? {
        globs_lack_head(
            index,
            (provider, head, &mut *walk, LookupNamespace::Macro),
            cancelled,
        )
    } else {
        Ok(false)
    };
    walk.hops -= 1;
    proof
}

/// An assertion uses the standard macro only if its imports and textual
/// ancestors cannot supply an override. Glob providers share one bounded walk.
pub(super) fn standard_macro<Cancel>(
    index: &ResolutionIndex,
    (request, name, walk): (&ResolutionRequest<'_>, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(root) = super::rust_root_ownership::root(index, request.file_id) else {
        return Ok(false);
    };
    let Some(scope) = super::rust_inline_modules::enclosing(index, request, cancelled)? else {
        return Ok(false);
    };
    walk.test_root = macro_test_root(index, request, root);
    let namespace = if matches!(name, "std" | "core") {
        if super::rust_use_bindings::qualifier_overridden(
            index,
            (request.file_id, Some(request.span), name),
            walk.test_root,
        ) {
            return Ok(false);
        }
        LookupNamespace::Item
    } else {
        LookupNamespace::Macro
    };
    walk.restart();
    let blocks = request
        .owner
        .and_then(|id| index.languages.rust_paths.reexports.blocks.get(id));
    for block in blocks.into_iter().flatten() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if block.contains(request)
            && !bindings_lack_head(
                index,
                (scope, name, &block.uses, &mut *walk, namespace),
                cancelled,
            )?
        {
            return Ok(false);
        }
    }
    if !globs_lack_head(index, (scope, name, &mut *walk, namespace), cancelled)? {
        return Ok(false);
    }
    if matches!(namespace, LookupNamespace::Item) {
        // A macro-use prelude affects bare macro names. The qualifier of
        // std::assert! or core::assert! lives in the ordinary path namespace.
        return Ok(true);
    }
    textual_macro_clear(index, (scope, root, name), cancelled)
}

fn macro_test_root(
    index: &ResolutionIndex,
    request: &ResolutionRequest<'_>,
    root: &super::FileId,
) -> Option<u64> {
    let is_test = super::rust_root_ownership::test_only(index, request.file_id)
        || super::rust_use_bindings::test_site(index, request.file_id, request.span)
        || index
            .modules
            .files
            .get(root)
            .and_then(|file| super::rust_dependency_paths::compilation_target(index, &file.path))
            .is_some_and(|(_, kind)| kind == codevetra_extract::CargoDependencyKind::Development);
    if is_test {
        index.file_ordinals.get(root).copied()
    } else {
        None
    }
}

pub(super) fn textual_macro_clear<Cancel>(
    index: &ResolutionIndex,
    (mut scope, root, name): (ModuleScope<'_>, &super::FileId, &str),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    // Path-based imports belong to the call's module. Textual macro definitions
    // can also come from any declaring ancestor without a glob between them.
    for _ in 0..32 {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if super::rust_use_bindings::macro_scope_uncertain(index, (scope.file, name)) {
            return Ok(false);
        }
        if scope.file == root && scope.module.is_none() {
            return Ok(true);
        }
        let Some(parent) = super::rust_root_ownership::parent_module(index, scope) else {
            return Ok(false);
        };
        scope = parent;
    }
    Ok(false)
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
    if !reachable(index, (hop, edge), cancelled)? {
        return Ok(walk.abstain());
    }
    let Some(path) = joined_path(&[&edge.path, hop.tail])? else {
        return Ok(walk.abstain());
    };
    let query = (hop.facade, edge.span, path.as_str(), &mut *walk);
    let result = if hop.lexical {
        // A lexical named import selects the initial path, just as at file scope.
        from_declaration(index, query, cancelled)?
    } else {
        expand(index, query, cancelled)?
    };
    Ok(result.or_else(|| walk.abstain()))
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
    if edges.is_empty() {
        return Ok(None);
    }
    if super::rust_use_bindings::root_macro(index, hop.facade.file) {
        return Ok(walk.abstain());
    }
    // The existing two-hop `super::*` proof can identify an inline parent
    // even when the physical file has no known crate root.
    if hop.lexical
        && let [edge] = edges
        && edge.path == "super"
        && reachable(index, (hop, edge), cancelled)?
        && let Some(target) =
            super::rust_scoped_modules::resolve_glob(index, hop.request, cancelled)?
    {
        return Ok(Some(target));
    }
    resolve_glob_providers(index, (hop, edges, walk), cancelled)
}

fn resolve_glob_providers<Cancel>(
    index: &ResolutionIndex,
    (hop, edges, walk): (Hop<'_, '_>, &[UseEdge], &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut selected: Option<(&UseEdge, ResolvedTarget)> = None;
    for edge in edges {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !reachable(index, (hop, edge), cancelled)? {
            return Ok(walk.abstain());
        }
        let Some(provider) = bound_module(index, (hop.facade, edge.span, &edge.path), cancelled)?
        else {
            return Ok(walk.abstain());
        };
        let Some(path) = joined_path(&[&edge.path, hop.head, hop.tail])? else {
            return Ok(walk.abstain());
        };
        let target = expand(index, (hop.facade, edge.span, &path, walk), cancelled)?;
        if walk.blocked {
            return Ok(walk.abstain());
        }
        let Some(target) = target else {
            if !globs_lack_head(
                index,
                (provider, hop.head, walk, LookupNamespace::Item),
                cancelled,
            )? {
                return Ok(walk.abstain());
            }
            continue;
        };
        if let Some((prior, retained)) = &selected
            && (retained.symbol_id != target.symbol_id
                || !hop.tail.is_empty()
                    && !same_glob_head(index, (hop, prior, edge, walk), cancelled)?)
        {
            return Ok(walk.abstain());
        }
        selected = Some((edge, target));
    }
    Ok(selected.map(|(_, target)| target))
}

/// Agreement on a leaf is insufficient if the providers bind different
/// module or type heads. A repeated import of the same module is identical.
fn same_glob_head<Cancel>(
    index: &ResolutionIndex,
    (hop, first, second, walk): (Hop<'_, '_>, &UseEdge, &UseEdge, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if first.path == second.path {
        return Ok(true);
    }
    let mut identity = None;
    for edge in [first, second] {
        let Some(path) = joined_path(&[&edge.path, hop.head])? else {
            return Ok(false);
        };
        let id =
            if let Some(scope) = bound_module(index, (hop.facade, edge.span, &path), cancelled)? {
                scope
                    .module
                    .or_else(|| index.file_symbols.get(scope.file))
                    .cloned()
            } else {
                expand(index, (hop.facade, edge.span, &path, walk), cancelled)?
                    .map(|target| target.symbol_id)
            };
        let Some(id) = id else {
            return Ok(false);
        };
        if identity.as_ref().is_some_and(|previous| previous != &id) {
            return Ok(false);
        }
        identity = Some(id);
    }
    Ok(!walk.blocked)
}

/// Whether the requester may name an item through a binding of `facade`.
fn reachable<Cancel>(
    index: &ResolutionIndex,
    (hop, edge): (Hop<'_, '_>, &UseEdge),
    cancelled: &mut Cancel,
) -> Result<bool, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let scope = match &edge.reach {
        Reach::Public => return Ok(true),
        Reach::Crate => {
            return Ok(super::rust_path_visibility::crate_visible(
                index,
                (hop.request, hop.facade),
            ));
        }
        Reach::Module => hop.facade,
        Reach::Restricted(path) => {
            let absolute;
            let path = if super::rust_path_resolution::local_path(path) {
                path.as_str()
            } else if super::rust_dependency_paths::edition_2015(index, hop.facade.file) {
                let Some(rooted) =
                    joined_path(&["crate", path.strip_prefix("::").unwrap_or(path)])?
                else {
                    return Ok(false);
                };
                absolute = rooted;
                &absolute
            } else {
                return Ok(false);
            };
            let context = index
                .modules
                .files
                .get(hop.facade.file)
                .ok_or(StageItemFailure)?;
            let declaring = facade_request((hop.facade, &context.path, edge.span, path));
            let ModuleLookup::Known(scope) =
                super::rust_path_resolution::module_file(index, (&declaring, path), cancelled)?
            else {
                return Ok(false);
            };
            if !super::rust_path_visibility::declaration_visible(
                index,
                (&declaring, scope, None),
                cancelled,
            )? {
                return Ok(false);
            }
            scope
        }
    };
    super::rust_path_visibility::declaration_visible(index, (hop.request, scope, None), cancelled)
}

/// A glob counts only when its module is proven from the declaring scope.
fn bound_module<'a, Cancel>(
    index: &'a ResolutionIndex,
    (facade, span, path): (ModuleScope<'_>, SourceSpan, &str),
    cancelled: &mut Cancel,
) -> Result<Option<ModuleScope<'a>>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(context) = index.modules.files.get(facade.file) else {
        return Err(StageItemFailure);
    };
    let request = facade_request((facade, &context.path, span, path));
    let anchor = super::rust_uniform_paths::anchor(index, (&request, path), cancelled)?;
    let Some(module) = anchor.path(path) else {
        return Ok(None);
    };
    let request = ResolutionRequest {
        name: module,
        ..request
    };
    Ok(
        match super::rust_path_resolution::module_file(index, (&request, module), cancelled)? {
            ModuleLookup::Known(scope) => Some(scope),
            _ => None,
        },
    )
}

/// Resolve `path` from the module that declared the binding.
fn expand<Cancel>(
    index: &ResolutionIndex,
    (facade, span, path, walk): (ModuleScope<'_>, SourceSpan, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if !walk.enter() {
        return Ok(None);
    }
    let result = from_declaration(index, (facade, span, path, walk), cancelled);
    walk.hops -= 1;
    result
}

fn from_declaration<Cancel>(
    index: &ResolutionIndex,
    (facade, span, path, walk): (ModuleScope<'_>, SourceSpan, &str, &mut Walk),
    cancelled: &mut Cancel,
) -> Result<Option<ResolvedTarget>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(context) = index.modules.files.get(facade.file) else {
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
    let resolution = super::rust_path_resolution::resolve_reexported_target(
        index,
        (&request, path, &mut *walk),
        cancelled,
    );
    Ok(match resolution? {
        ImportResolution::Resolved(target) => Some(target),
        ImportResolution::NotBound => None,
        ImportResolution::Unresolved => walk.abstain(),
    })
}

/// A `use` declaration resolves from its own module with
/// import semantics; the original reference kind is checked at the end.
fn facade_request<'a>(
    (facade, path, span, name): (ModuleScope<'a>, &'a str, SourceSpan, &'a str),
) -> ResolutionRequest<'a> {
    ResolutionRequest {
        file_id: facade.file,
        file_path: path,
        language: "rust",
        import_bindings: ImportBindingSelection::empty(),
        owner: facade.module,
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
