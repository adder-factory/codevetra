//! Possible dependencies of packages whose workspace or manifest could not be inspected.
use super::{
    CargoDependencyKind, FileId, HashMap, Member, MemberRule, NativeFileFacts, Packages, Placement,
    RESOLUTION_MAP_NODE_ALLOWANCE, Reach, ResolutionIndexTarget, ResolveBudget, StageItemFailure,
    Workspace, Workspaces, retain_dependency, rust_dependency_paths, size_of, usize_to_u64,
};
use std::collections::HashSet;

pub(super) struct OpaquePackage<'file> {
    pub(super) directory: &'file str,
    pub(super) manifest: &'file NativeFileFacts,
    pub(super) represented_in: Option<&'file FileId>,
}

impl<'file> OpaquePackage<'file> {
    fn candidate(&self) -> Member<'file> {
        Member {
            manifest: self.manifest,
            directory: self.directory,
            placement: Placement::OpaqueManifest,
            reach: Reach::Unreachable,
            excluded: false,
            listed_literally: false,
        }
    }
}

/// Project only observed outward member selectors and path dependencies. Each
/// matched manifest gets one candidate and the ordinary exclusion and closure rules.
pub(super) fn project_external<'file, Cancel>(
    workspace: &mut Workspace<'file>,
    opaque: &[OpaquePackage<'file>],
    (packages, target): (&Packages, &mut ResolutionIndexTarget<'_>),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if opaque.is_empty() {
        return Ok(());
    }
    let id = &workspace.manifest.file.file_id;
    let mut selected = HashSet::new();
    let mut select = |position: usize| -> Result<(), StageItemFailure> {
        if opaque[position].represented_in != Some(id) && !selected.contains(&position) {
            target
                .budget
                .charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<usize>()))?;
            selected.try_reserve(1).map_err(|_| StageItemFailure)?;
            selected.insert(position);
        }
        Ok(())
    };
    let locate = |file: &FileId| {
        let context = target.index.modules.files.get(file)?;
        let directory = rust_dependency_paths::cargo_manifest_directory(&context.path)?;
        opaque
            .binary_search_by(|possible| possible.directory.cmp(directory))
            .ok()
    };
    select_member_dependencies(
        &workspace.candidates,
        packages,
        &locate,
        &mut select,
        cancelled,
    )?;
    for binding in &workspace.manifest.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.local_name.starts_with("<cargo-workspace-dep>::")
            && let Some((file, Reach::Possible)) = rust_dependency_paths::dependency_manifest(
                target.index,
                &workspace.manifest.file.normalized_path,
                binding,
            )
            && let Some(position) = locate(file)
        {
            select(position)?;
        }
        if binding.local_name != "<cargo-workspace-member>" {
            continue;
        }
        select_member_pattern(
            opaque,
            (id, &binding.module_specifier),
            &mut select,
            cancelled,
        )?;
    }
    append_selected_candidates(
        &mut workspace.candidates,
        opaque,
        selected,
        target.budget,
        cancelled,
    )
}

fn select_member_dependencies(
    members: &[Member<'_>],
    packages: &Packages,
    locate: &impl Fn(&FileId) -> Option<usize>,
    select: &mut impl FnMut(usize) -> Result<(), StageItemFailure>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for member in members {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let package = packages.get(member.directory).ok_or(StageItemFailure)?;
        for (dep, _) in package.dependencies.all() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if let Some(position) = locate(dep) {
                select(position)?;
            }
        }
    }
    Ok(())
}

fn append_selected_candidates<'file>(
    candidates: &mut Vec<Member<'file>>,
    opaque: &[OpaquePackage<'file>],
    selected: HashSet<usize>,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for position in selected {
        if cancelled() {
            return Err(StageItemFailure);
        }
        budget.charge(usize_to_u64(size_of::<Member<'_>>()))?;
        candidates.try_reserve(1).map_err(|_| StageItemFailure)?;
        candidates.push(opaque[position].candidate());
    }
    Ok(())
}

fn select_member_pattern(
    opaque: &[OpaquePackage<'_>],
    (id, pattern): (&FileId, &str),
    select: &mut impl FnMut(usize) -> Result<(), StageItemFailure>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    if super::super::literal_workspace_path(pattern) {
        if let Ok(position) = opaque.binary_search_by(|possible| possible.directory.cmp(pattern)) {
            select(position)?;
        }
        return Ok(());
    }
    let Some(rule) = MemberRule::include(pattern) else {
        return Ok(());
    };
    let prefix = if super::super::cargo_workspace_needs_expansion(pattern) {
        ""
    } else {
        pattern
            .split(['*', '?', '[', '{'])
            .next()
            .unwrap_or(pattern)
    };
    let start = opaque.partition_point(|possible| possible.directory < prefix);
    for (position, file) in opaque
        .iter()
        .enumerate()
        .skip(start)
        .take_while(|(_, file)| file.directory.starts_with(prefix))
    {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if file.represented_in != Some(id) {
            let mut candidate = file.candidate();
            rule.apply(&mut candidate);
            if candidate.reach != Reach::Unreachable {
                select(position)?;
            }
        }
    }
    Ok(())
}

type InheritorsByAlias<'file> = HashMap<&'file str, Vec<(&'file str, CargoDependencyKind)>>;

/// Join only the aliases an unlocated package actually inherits to viable
/// workspace definitions. The resulting dependency entries can only veto.
pub(super) fn bind_unplaced_inheritance<Cancel>(
    files: &[NativeFileFacts],
    (workspaces, packages): (&Workspaces<'_>, &mut Packages),
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut inheritors = InheritorsByAlias::new();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(directory) = rust_dependency_paths::manifest_directory(file) else {
            continue;
        };
        if !packages
            .get(directory)
            .is_some_and(|package| package.workspace.unlocated())
        {
            continue;
        }
        collect_inherited_bindings(file, directory, &mut inheritors, target.budget, cancelled)?;
    }
    if inheritors.is_empty() {
        return Ok(());
    }
    for workspace in workspaces.values() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        bind_workspace_definitions(workspace.manifest, &inheritors, packages, target, cancelled)?;
    }
    Ok(())
}

fn collect_inherited_bindings<'file>(
    file: &'file NativeFileFacts,
    directory: &'file str,
    inheritors: &mut InheritorsByAlias<'file>,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier == "<cargo-inherited-dependency>"
            && let Some(kind) = CargoDependencyKind::for_binding(binding)
        {
            budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE
                    + usize_to_u64(
                        size_of::<(&str, Vec<(&str, CargoDependencyKind)>)>()
                            + size_of::<(&str, CargoDependencyKind)>(),
                    ),
            )?;
            inheritors.try_reserve(1).map_err(|_| StageItemFailure)?;
            let entries = inheritors.entry(&binding.imported_name).or_default();
            entries.try_reserve(1).map_err(|_| StageItemFailure)?;
            entries.push((directory, kind));
        }
    }
    Ok(())
}

fn bind_workspace_definitions(
    workspace_manifest: &NativeFileFacts,
    inheritors: &InheritorsByAlias<'_>,
    packages: &mut Packages,
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), StageItemFailure> {
    for binding in &workspace_manifest.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(callers) = binding
            .local_name
            .strip_prefix("<cargo-workspace-dep>::")
            .and_then(|alias| inheritors.get(alias))
        else {
            continue;
        };
        let Some((manifest, _)) = rust_dependency_paths::dependency_manifest(
            target.index,
            &workspace_manifest.file.normalized_path,
            binding,
        ) else {
            continue;
        };
        for &(directory, kind) in callers {
            if cancelled() {
                return Err(StageItemFailure);
            }
            let package = packages.get_mut(directory).ok_or(StageItemFailure)?;
            retain_dependency(
                target.budget,
                package.dependencies.of_kind(kind),
                (manifest, Reach::Possible),
            )?;
        }
    }
    Ok(())
}

/// A package with an unresolved workspace pointer can bring local dependencies
/// into that workspace. Its dependency IDs are borrowed until candidates are seeded.
pub(super) fn seed_unplaced_dependencies<Cancel>(
    workspaces: &mut HashMap<&str, Workspace<'_>>,
    packages: &Packages,
    (budget, cancelled): (&mut ResolveBudget, &mut Cancel),
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let possible = unplaced_dependency_ids(packages, budget, cancelled)?;
    if possible.is_empty() {
        return Ok(());
    }
    for workspace in workspaces.values_mut() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        for member in &mut workspace.candidates {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if possible.contains(&member.manifest.file.file_id) {
                member.reach = member.reach.max(Reach::Possible);
            }
        }
    }
    Ok(())
}

fn unplaced_dependency_ids<'a>(
    packages: &'a Packages,
    budget: &mut ResolveBudget,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<HashSet<&'a FileId>, StageItemFailure> {
    let mut possible = HashSet::new();
    for package in packages.values() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !package.workspace.unlocated() {
            continue;
        }
        for (dep, _) in package.dependencies.all() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if !possible.contains(dep) {
                budget
                    .charge(RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<&FileId>()))?;
                possible.try_reserve(1).map_err(|_| StageItemFailure)?;
                possible.insert(dep);
            }
        }
    }
    Ok(possible)
}
