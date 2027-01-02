//! Cargo evidence for name-only Rust receiver calls. Resolve membership once
//! from admitted manifests, then filter method candidates before uniqueness.
use codevetra_extract::CargoDependencyKind;
use std::collections::VecDeque;

mod uncertain;

use super::{
    FileId, GlobBuilder, HashMap, NativeFileFacts, RESOLUTION_MAP_NODE_ALLOWANCE, ResolutionIndex,
    ResolutionIndexTarget, ResolveBudget, StageItemFailure, joined_path,
    normalize_joined_project_path, rust_dependency_paths, rust_root_ownership, size_of,
    try_clone_text, usize_to_u64,
};

type Packages = HashMap<String, Package>;
type Workspaces<'a> = HashMap<&'a str, Workspace<'a>>;
type Definitions<'a> = HashMap<&'a str, Definition>;

struct Definition {
    manifest: FileId,
    reach: Reach,
    naming: rust_dependency_paths::CrateName,
}

#[derive(Default)]
pub(super) struct DispatchIndex {
    packages: Packages,
    has_uncertain_members: bool,
}

#[derive(Default)]
struct Package {
    workspace: WorkspaceMembership,
    dependencies: Dependencies,
    unread: UnreadInheritance,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Reach {
    #[default]
    Unreachable,
    Possible,
    Proven,
}

impl Reach {
    const fn proven_if(condition: bool) -> Self {
        if condition {
            Self::Proven
        } else {
            Self::Unreachable
        }
    }
}

#[derive(Default)]
enum WorkspaceMembership {
    #[default]
    Independent,
    /// No workspace was declared along the admitted ancestor chain.
    AtIndexBoundary,
    /// The package explicitly relies on a workspace missing from this index.
    External,
    Unknown,
    UnlocatedAtBoundary,
    Possible(FileId),
    Member(FileId),
}

impl WorkspaceMembership {
    fn shared(&self, other: &Self) -> Reach {
        if matches!(
            (self, other),
            (Self::Independent, _) | (_, Self::Independent)
        ) {
            return Reach::Unreachable;
        }
        if matches!(
            (self, other),
            (Self::UnlocatedAtBoundary, _) | (_, Self::UnlocatedAtBoundary)
        ) {
            return Reach::Possible;
        }
        match (self, other) {
            (Self::Member(left), Self::Member(right)) => Reach::proven_if(left == right),
            (Self::Possible(left), Self::Member(right) | Self::Possible(right))
            | (Self::Member(left), Self::Possible(right))
                if left == right =>
            {
                Reach::Possible
            }
            (Self::External | Self::AtIndexBoundary, Self::External | Self::AtIndexBoundary)
            | (
                Self::Unknown,
                Self::Unknown | Self::External | Self::Member(_) | Self::Possible(_),
            )
            | (Self::External | Self::Member(_) | Self::Possible(_), Self::Unknown) => {
                Reach::Possible
            }
            _ => Reach::Unreachable,
        }
    }

    fn unlocated(&self) -> bool {
        matches!(self, Self::Unknown | Self::UnlocatedAtBoundary)
    }
}

#[derive(Default)]
struct UnreadInheritance {
    normal: bool,
    dev: bool,
    build: bool,
}

impl UnreadInheritance {
    fn note(&mut self, kind: CargoDependencyKind) {
        match kind {
            CargoDependencyKind::Normal => self.normal = true,
            CargoDependencyKind::Development => self.dev = true,
            CargoDependencyKind::Build => self.build = true,
        }
    }

    fn reach(&self, kind: CargoDependencyKind, test: bool) -> Reach {
        let enabled = if kind == CargoDependencyKind::Build {
            self.build
        } else {
            self.normal || test && self.dev
        };
        if enabled {
            Reach::Possible
        } else {
            Reach::Unreachable
        }
    }
}

#[derive(Default)]
struct Dependencies {
    normal: HashMap<FileId, Reach>,
    development: HashMap<FileId, Reach>,
    build: HashMap<FileId, Reach>,
}

impl Dependencies {
    fn of_kind(&mut self, kind: CargoDependencyKind) -> &mut HashMap<FileId, Reach> {
        match kind {
            CargoDependencyKind::Normal => &mut self.normal,
            CargoDependencyKind::Development => &mut self.development,
            CargoDependencyKind::Build => &mut self.build,
        }
    }

    fn all(&self) -> impl Iterator<Item = (&FileId, &Reach)> {
        self.normal
            .iter()
            .chain(&self.development)
            .chain(&self.build)
    }
}

struct Workspace<'a> {
    manifest: &'a NativeFileFacts,
    candidates: Vec<Member<'a>>,
    complete: bool,
    opaque: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Known,
    Hinted,
    Unlocated,
    OpaqueManifest,
}

struct Member<'a> {
    manifest: &'a NativeFileFacts,
    directory: &'a str,
    reach: Reach,
    excluded: bool,
    listed_literally: bool,
    placement: Placement,
}

pub(super) fn index<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    files: &[NativeFileFacts],
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut workspaces = workspace_boundaries(target, files, cancelled)?;
    let mut packages = HashMap::new();
    let mut opaque_files = Vec::new();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(directory) = rust_dependency_paths::manifest_directory(file) else {
            continue;
        };
        register_package(
            file,
            directory,
            &mut workspaces,
            &mut packages,
            &mut opaque_files,
            target,
            cancelled,
        )?;
    }
    if target
        .index
        .languages
        .rust_paths
        .dispatch
        .has_uncertain_members
    {
        uncertain::bind_unplaced_inheritance(
            files,
            (&workspaces, &mut packages),
            target,
            cancelled,
        )?;
        uncertain::seed_unplaced_dependencies(
            &mut workspaces,
            &packages,
            (target.budget, cancelled),
        )?;
    }
    opaque_files.sort_unstable_by(|left, right| left.directory.cmp(right.directory));
    for mut workspace in workspaces
        .into_values()
        .filter(|workspace| !workspace.opaque)
    {
        uncertain::project_external(
            &mut workspace,
            &opaque_files,
            (&packages, target),
            cancelled,
        )?;
        record_members(workspace, (&mut packages, target), cancelled)?;
    }
    target.index.languages.rust_paths.dispatch.packages = packages;
    Ok(())
}

fn register_package<'file, Cancel>(
    file: &'file NativeFileFacts,
    directory: &'file str,
    workspaces: &mut Workspaces<'file>,
    packages: &mut Packages,
    opaque_files: &mut Vec<uncertain::OpaquePackage<'file>>,
    target: &mut ResolutionIndexTarget<'_>,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let dependencies = direct_dependencies(target, (file, directory), cancelled)?;
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(String, Package)>() + directory.len()),
    )?;
    packages.try_reserve(1).map_err(|_| StageItemFailure)?;
    let explicit = file
        .import_bindings
        .iter()
        .find(|binding| binding.local_name == "<cargo-package-workspace>");
    let WorkspaceLocation {
        workspace,
        mut evidence,
    } = enclosing_workspace(workspaces, (file, directory), explicit)?;
    if workspace.is_none()
        && evidence == WorkspaceEvidence::Indexed
        && file
            .import_bindings
            .iter()
            .any(|binding| binding.module_specifier == "<cargo-inherited-dependency>")
    {
        evidence = WorkspaceEvidence::Missing;
    }
    let at_boundary = workspace.is_none();
    let unplaced = evidence != WorkspaceEvidence::Indexed;
    let opaque = rust_dependency_paths::opaque_manifest(target.index, directory);
    if opaque {
        target
            .budget
            .charge(usize_to_u64(size_of::<uncertain::OpaquePackage<'_>>()))?;
        opaque_files.try_reserve(1).map_err(|_| StageItemFailure)?;
        opaque_files.push(uncertain::OpaquePackage {
            directory,
            manifest: file,
            represented_in: workspace.as_ref().map(|owner| &owner.manifest.file.file_id),
        });
    }
    if let Some(workspace) = workspace {
        target
            .budget
            .charge(usize_to_u64(size_of::<Member<'_>>()))?;
        workspace
            .candidates
            .try_reserve(1)
            .map_err(|_| StageItemFailure)?;
        workspace.candidates.push(Member {
            manifest: file,
            directory,
            reach: Reach::proven_if(file.file.file_id == workspace.manifest.file.file_id),
            excluded: false,
            listed_literally: false,
            placement: if opaque {
                Placement::OpaqueManifest
            } else if evidence == WorkspaceEvidence::Hinted {
                Placement::Hinted
            } else if unplaced {
                Placement::Unlocated
            } else {
                Placement::Known
            },
        });
    }
    let membership =
        evidence.record_membership(&mut target.index.languages.rust_paths.dispatch, at_boundary);
    let unread = unread_inheritance(file, evidence, cancelled)?;
    packages.insert(
        try_clone_text(directory)?,
        Package {
            workspace: membership,
            dependencies,
            unread,
        },
    );
    Ok(())
}

fn unread_inheritance(
    file: &NativeFileFacts,
    evidence: WorkspaceEvidence,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<UnreadInheritance, StageItemFailure> {
    let mut unread = UnreadInheritance::default();
    if !matches!(
        evidence,
        WorkspaceEvidence::Opaque
            | WorkspaceEvidence::Missing
            | WorkspaceEvidence::UnlocatedAtBoundary
    ) {
        return Ok(unread);
    }
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.module_specifier == "<cargo-inherited-dependency>"
            && let Some(kind) = CargoDependencyKind::for_binding(binding)
        {
            unread.note(kind);
        }
    }
    Ok(unread)
}

fn workspace_boundaries<'file, Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    files: &'file [NativeFileFacts],
    cancelled: &mut Cancel,
) -> Result<Workspaces<'file>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut workspaces = HashMap::new();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if let Some(directory) = rust_dependency_paths::manifest_directory(file)
            && let Some(boundary) = file.import_bindings.iter().find(|binding| {
                matches!(
                    binding.local_name.as_str(),
                    "<cargo-workspace-root>" | "<cargo-opaque-manifest>"
                )
            })
        {
            target.budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<(&str, Workspace<'_>)>()),
            )?;
            workspaces.try_reserve(1).map_err(|_| StageItemFailure)?;
            workspaces.insert(
                directory,
                Workspace {
                    manifest: file,
                    candidates: Vec::new(),
                    complete: true,
                    opaque: boundary.local_name == "<cargo-opaque-manifest>",
                },
            );
        }
    }
    Ok(workspaces)
}

fn direct_dependencies<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    (file, directory): (&NativeFileFacts, &str),
    cancelled: &mut Cancel,
) -> Result<Dependencies, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut dependencies = Dependencies::default();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.kind != super::ImportBindingKind::Namespace
            || binding.module_specifier == "<cargo-inherited-dependency>"
        {
            continue;
        }
        let manifest = rust_dependency_paths::dependency_manifest(
            target.index,
            &file.file.normalized_path,
            binding,
        );
        if let (Some(kind), Some(resolved)) = (CargoDependencyKind::for_binding(binding), manifest)
        {
            retain_dependency(target.budget, dependencies.of_kind(kind), resolved)?;
        }
        let proven = manifest
            .filter(|(_, reach)| *reach == Reach::Proven)
            .map(|(id, _)| id.clone());
        rust_dependency_paths::bind_dependency(
            target,
            (directory, &binding.local_name, proven.as_ref()),
            rust_dependency_paths::dependency_package(binding).1,
        )?;
    }
    Ok(dependencies)
}

fn retain_dependency(
    budget: &mut ResolveBudget,
    dependencies: &mut HashMap<FileId, Reach>,
    (root, reach): (&FileId, Reach),
) -> Result<(), StageItemFailure> {
    if let Some(known) = dependencies.get_mut(root) {
        *known = (*known).max(reach);
    } else {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(FileId, Reach)>() + root.as_str().len()),
        )?;
        dependencies.try_reserve(1).map_err(|_| StageItemFailure)?;
        dependencies.insert(root.clone(), reach);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceEvidence {
    Indexed,
    Hinted,
    UnlocatedAtBoundary,
    Opaque,
    Missing,
}

impl WorkspaceEvidence {
    fn record_membership(
        self,
        dispatch: &mut DispatchIndex,
        at_boundary: bool,
    ) -> WorkspaceMembership {
        dispatch.has_uncertain_members |= at_boundary || self != Self::Indexed;
        match self {
            Self::Missing => WorkspaceMembership::External,
            Self::Indexed if at_boundary => WorkspaceMembership::AtIndexBoundary,
            Self::Indexed | Self::Hinted => WorkspaceMembership::Independent,
            Self::UnlocatedAtBoundary => WorkspaceMembership::UnlocatedAtBoundary,
            Self::Opaque => WorkspaceMembership::Unknown,
        }
    }
}

struct WorkspaceLocation<'a, 'file> {
    workspace: Option<&'a mut Workspace<'file>>,
    evidence: WorkspaceEvidence,
}

fn enclosing_workspace<'a, 'file>(
    workspaces: &'a mut HashMap<&str, Workspace<'file>>,
    (file, directory): (&NativeFileFacts, &str),
    explicit: Option<&super::ExtractedImportBinding>,
) -> Result<WorkspaceLocation<'a, 'file>, StageItemFailure> {
    // An uninterpretable explicit pointer can refer outside any physical
    // ancestor. Only a bounded pointer or an ancestor hint limits its scope.
    let Some(binding) = explicit.filter(|binding| binding.module_specifier != "<unknown>") else {
        let evidence = if explicit.is_some() {
            WorkspaceEvidence::UnlocatedAtBoundary
        } else {
            WorkspaceEvidence::Indexed
        };
        return Ok(ancestor_workspace(workspaces, directory, evidence));
    };
    let hint = binding.imported_name == "<cargo-possible-ancestor>";
    let manifest;
    let owner = if hint {
        hinted_ancestor(directory, &binding.module_specifier)
    } else {
        let path = joined_path(&binding.module_specifier, "Cargo.toml")?;
        manifest = normalize_joined_project_path(&file.file.normalized_path, &path);
        manifest
            .as_deref()
            .map(|path| path.rsplit_once('/').map_or("", |(parent, _)| parent))
    };
    let Some((&owner, workspace)) = owner.and_then(|dir| workspaces.get_key_value(dir)) else {
        return Ok(WorkspaceLocation {
            workspace: None,
            evidence: WorkspaceEvidence::Missing,
        });
    };
    if workspace.opaque {
        return Ok(ancestor_workspace(
            workspaces,
            directory,
            WorkspaceEvidence::Opaque,
        ));
    }
    Ok(WorkspaceLocation {
        workspace: workspaces.get_mut(owner),
        evidence: if hint {
            WorkspaceEvidence::Hinted
        } else {
            WorkspaceEvidence::Indexed
        },
    })
}

fn hinted_ancestor<'a>(mut directory: &'a str, steps: &str) -> Option<&'a str> {
    for _ in 0..steps.parse::<usize>().ok()? {
        if directory.is_empty() {
            return None;
        }
        directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    Some(directory)
}

fn ancestor_workspace<'a, 'file>(
    workspaces: &'a mut HashMap<&str, Workspace<'file>>,
    mut directory: &str,
    mut evidence: WorkspaceEvidence,
) -> WorkspaceLocation<'a, 'file> {
    loop {
        match workspaces.get(directory) {
            Some(workspace) if !workspace.opaque => {
                return WorkspaceLocation {
                    workspace: workspaces.get_mut(directory),
                    evidence,
                };
            }
            Some(_) if evidence == WorkspaceEvidence::Indexed => {
                evidence = WorkspaceEvidence::Opaque;
            }
            _ => {}
        }
        if directory.is_empty() {
            return WorkspaceLocation {
                workspace: None,
                evidence,
            };
        }
        directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

fn record_members<Cancel>(
    mut workspace: Workspace<'_>,
    (packages, target): (&mut Packages, &mut ResolutionIndexTarget<'_>),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut definitions = HashMap::new();
    for binding in &workspace.manifest.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if let Some(alias) = binding.local_name.strip_prefix("<cargo-workspace-dep>::")
            && let Some((root, certainty)) = rust_dependency_paths::dependency_manifest(
                target.index,
                &workspace.manifest.file.normalized_path,
                binding,
            )
        {
            target.budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE
                    + usize_to_u64(size_of::<(&str, Definition)>() + root.as_str().len()),
            )?;
            definitions.try_reserve(1).map_err(|_| StageItemFailure)?;
            definitions.insert(
                alias,
                Definition {
                    manifest: root.clone(),
                    reach: certainty,
                    naming: rust_dependency_paths::dependency_package(binding).1,
                },
            );
            continue;
        }
        let pattern = binding.module_specifier.as_str();
        let rule = match binding.local_name.as_str() {
            "<cargo-workspace-root>" => {
                workspace.complete &= pattern == ".";
                continue;
            }
            "<cargo-workspace-exclude>" => MemberRule::Exclude(pattern),
            "<cargo-workspace-member>" => {
                let Some(rule) = MemberRule::include(pattern) else {
                    workspace.complete = false;
                    continue;
                };
                rule
            }
            _ => continue,
        };
        for member in &mut workspace.candidates {
            if cancelled() {
                return Err(StageItemFailure);
            }
            rule.apply(member);
        }
    }
    include_members(workspace, (&definitions, packages, target), cancelled)
}

enum MemberRule<'a> {
    Exclude(&'a str),
    Unexpanded(&'a str),
    Include(globset::GlobMatcher),
}

impl<'a> MemberRule<'a> {
    fn include(pattern: &'a str) -> Option<Self> {
        if super::cargo_workspace_needs_expansion(pattern) {
            return Some(Self::Unexpanded(pattern));
        }
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .ok()
            .map(|glob| Self::Include(glob.compile_matcher()))
    }

    fn apply(&self, member: &mut Member<'_>) {
        match self {
            Self::Exclude(path) => {
                member.excluded |= super::cargo_workspace_exclusion_matches(
                    path,
                    &member.manifest.file.normalized_path,
                );
            }
            Self::Include(matcher) => {
                if matcher.is_match(member.directory) {
                    member.reach = Reach::Proven;
                    member.listed_literally |= super::cargo_workspace_literal_member(
                        matcher.glob().glob(),
                        member.directory,
                    );
                }
            }
            Self::Unexpanded(pattern) => {
                // A differing literal suffix rules out the package even without
                // expanding the wildcard and walking back to its parent.
                let mut directory = member.directory.rsplit('/');
                if pattern
                    .rsplit('/')
                    .take_while(|part| *part != ".." && super::literal_workspace_path(part))
                    .filter(|part| !matches!(*part, "" | "."))
                    .all(|part| directory.next() == Some(part))
                {
                    member.reach = member.reach.max(Reach::Possible);
                }
            }
        }
    }
}

fn include_members<Cancel>(
    mut workspace: Workspace<'_>,
    (definitions, packages, target): (
        &Definitions<'_>,
        &mut Packages,
        &mut ResolutionIndexTarget<'_>,
    ),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let count = workspace.candidates.len();
    target.budget.charge(usize_to_u64(count).saturating_mul(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(size_of::<(&FileId, usize)>() + size_of::<usize>()),
    ))?;
    let mut pending = VecDeque::new();
    pending.try_reserve(count).map_err(|_| StageItemFailure)?;
    let mut queue = MembershipQueue {
        pending,
        implicit: eligible_candidates(&mut workspace, cancelled)?,
        expanded_opaque: false,
    };
    let edition = workspace
        .manifest
        .import_bindings
        .iter()
        .find_map(|binding| match binding.local_name.as_str() {
            "<cargo-workspace-modern-edition>" => Some(WorkspaceEdition::Modern),
            "<cargo-workspace-2015-edition>" => Some(WorkspaceEdition::Legacy),
            _ => None,
        });
    // Close proven membership first. Each admitted package enters the bounded
    // queue once, at the strongest certainty justified by its dependency paths.
    for reach in [Reach::Proven, Reach::Possible] {
        queue.seed(&workspace.candidates, reach, cancelled)?;
        while let Some(position) = queue.pending.pop_front() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            queue.expand_opaque(&mut workspace.candidates, position, reach, cancelled)?;
            let member = &workspace.candidates[position];
            let package = packages.get_mut(member.directory).ok_or(StageItemFailure)?;
            let id = &workspace.manifest.file.file_id;
            if matches!(member.placement, Placement::Known | Placement::Hinted) {
                assign_member_workspace(package, id, reach, target)?;
            }
            inherit_bindings(
                member,
                package,
                target,
                definitions,
                (reach, edition),
                cancelled,
            )?;
            queue.follow_dependencies(&mut workspace, &package.dependencies, reach, cancelled)?;
        }
    }
    Ok(())
}

fn assign_member_workspace(
    package: &mut Package,
    id: &FileId,
    reach: Reach,
    target: &mut ResolutionIndexTarget<'_>,
) -> Result<(), StageItemFailure> {
    target.budget.charge(usize_to_u64(id.as_str().len()))?;
    package.workspace = if reach == Reach::Proven {
        WorkspaceMembership::Member(id.clone())
    } else {
        target
            .index
            .languages
            .rust_paths
            .dispatch
            .has_uncertain_members = true;
        WorkspaceMembership::Possible(id.clone())
    };
    Ok(())
}

struct MembershipQueue<'file> {
    pending: VecDeque<usize>,
    implicit: HashMap<&'file FileId, usize>,
    expanded_opaque: bool,
}

impl MembershipQueue<'_> {
    fn seed(
        &mut self,
        candidates: &[Member<'_>],
        reach: Reach,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), StageItemFailure> {
        for (position, member) in candidates.iter().enumerate() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if member.reach == reach {
                self.pending.push_back(position);
            }
        }
        Ok(())
    }

    // An admitted opaque member can declare a path to any other eligible
    // package in this workspace. Expand that upper bound once.
    fn expand_opaque(
        &mut self,
        candidates: &mut [Member<'_>],
        position: usize,
        reach: Reach,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), StageItemFailure> {
        if reach != Reach::Possible
            || candidates[position].placement != Placement::OpaqueManifest
            || self.expanded_opaque
        {
            return Ok(());
        }
        self.expanded_opaque = true;
        for &candidate in self.implicit.values() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if candidates[candidate].reach == Reach::Unreachable {
                candidates[candidate].reach = Reach::Possible;
                self.pending.push_back(candidate);
            }
        }
        Ok(())
    }

    fn follow_dependencies(
        &mut self,
        workspace: &mut Workspace<'_>,
        dependencies: &Dependencies,
        reach: Reach,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), StageItemFailure> {
        for (dep, &certainty) in dependencies.all() {
            let mut next_reach = if workspace.complete {
                reach.min(certainty)
            } else {
                Reach::Possible
            };
            if cancelled() {
                return Err(StageItemFailure);
            }
            let Some(&next) = self.implicit.get(dep) else {
                continue;
            };
            let candidate = &mut workspace.candidates[next];
            if candidate.placement != Placement::Known {
                next_reach = next_reach.min(Reach::Possible);
            }
            if candidate.reach >= next_reach {
                continue;
            }
            candidate.reach = next_reach;
            if next_reach == reach {
                self.pending.push_back(next);
            }
        }
        Ok(())
    }
}

fn eligible_candidates<'file, Cancel>(
    workspace: &mut Workspace<'file>,
    cancelled: &mut Cancel,
) -> Result<HashMap<&'file FileId, usize>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut implicit = HashMap::new();
    implicit
        .try_reserve(workspace.candidates.len())
        .map_err(|_| StageItemFailure)?;
    for (position, member) in workspace.candidates.iter_mut().enumerate() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if !workspace.complete {
            member.reach = if member.listed_literally
                || member.manifest.file.file_id == workspace.manifest.file.file_id
            {
                Reach::Proven
            } else {
                Reach::Possible
            };
        } else if member.excluded && !member.listed_literally {
            member.reach = Reach::Unreachable;
            continue;
        }
        if member.placement != Placement::Known {
            member.reach = member.reach.min(Reach::Possible);
        }
        implicit.insert(&member.manifest.file.file_id, position);
    }
    Ok(implicit)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceEdition {
    Modern,
    Legacy,
}

fn inherit_bindings<Cancel>(
    member: &Member<'_>,
    package: &mut Package,
    target: &mut ResolutionIndexTarget<'_>,
    definitions: &Definitions<'_>,
    (reach, edition): (Reach, Option<WorkspaceEdition>),
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    for binding in &member.manifest.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if reach == Reach::Proven
            && edition == Some(WorkspaceEdition::Legacy)
            && binding.local_name == "<cargo-inherit-edition>"
        {
            rust_dependency_paths::inherit_2015_edition(target.index, member.directory)?;
        }
        if reach == Reach::Proven
            && edition == Some(WorkspaceEdition::Modern)
            && binding.local_name == "<cargo-inherit-auto>"
        {
            rust_dependency_paths::enable_auto(
                target,
                member.directory,
                &binding.module_specifier,
            )?;
        }
        if binding.module_specifier == "<cargo-inherited-dependency>"
            && let Some(kind) = CargoDependencyKind::for_binding(binding)
            && let Some(definition) = definitions.get(binding.imported_name.as_str())
        {
            let dependency_reach = reach.min(definition.reach);
            if dependency_reach == Reach::Proven {
                rust_dependency_paths::bind_dependency(
                    target,
                    (
                        member.directory,
                        &binding.local_name,
                        Some(&definition.manifest),
                    ),
                    definition.naming,
                )?;
            }
            retain_dependency(
                target.budget,
                package.dependencies.of_kind(kind),
                (&definition.manifest, dependency_reach),
            )?;
        }
    }
    Ok(())
}

/// Compute the calling target once for a method-name candidate bucket.
pub(super) struct Caller<'index> {
    index: &'index ResolutionIndex,
    file: &'index FileId,
    root: Option<&'index FileId>,
    compilation: Option<(&'index str, CargoDependencyKind)>,
    test_code: bool,
}

impl<'index> Caller<'index> {
    pub(super) fn at(
        index: &'index ResolutionIndex,
        (file, site): (&'index FileId, super::SourceSpan),
    ) -> Self {
        let root = rust_root_ownership::root(index, file);
        let compilation = root
            .and_then(|root| index.modules.files.get(root))
            .and_then(|root| rust_dependency_paths::compilation_target(index, &root.path));
        let test_code = compilation
            .is_some_and(|(_, kind)| kind == CargoDependencyKind::Development)
            || rust_root_ownership::test_only(index, file)
            || super::rust_use_bindings::test_site(index, file, site);
        Self {
            index,
            file,
            root,
            compilation,
            test_code,
        }
    }

    pub(super) fn candidate_reach(&self, candidate: &super::ResolutionCandidate) -> Reach {
        if candidate.kind != super::SymbolKind::Method || candidate.static_member {
            return Reach::Unreachable;
        }
        self.reach(
            (&candidate.file_id, candidate.declaration_span),
            candidate.visibility,
        )
    }

    fn reach(
        &self,
        (target, declaration): (&FileId, (u64, u64)),
        visibility: Option<super::Visibility>,
    ) -> Reach {
        let index = self.index;
        let target_root = rust_root_ownership::root(index, target);
        let same_crate = self.file == target || self.root.is_some() && self.root == target_root;
        if rust_root_ownership::test_only(index, target)
            || super::rust_use_bindings::test_bytes(index, target, declaration)
        {
            return Reach::proven_if(same_crate && self.test_code);
        }
        if same_crate {
            return Reach::Proven;
        }
        let visible = match visibility {
            Some(super::Visibility::Public) => Reach::Proven,
            None if super::rust_use_bindings::trait_receiver(index, target, declaration) => {
                Reach::Possible
            }
            _ => return Reach::Unreachable,
        };
        let Some((target_dir, manifest, library)) =
            rust_dependency_paths::dispatch_library(index, target, target_root)
        else {
            return Reach::Unreachable;
        };
        let Some((source_dir, kind)) = self.compilation else {
            let opaque = index
                .modules
                .files
                .get(self.file)
                .and_then(|file| rust_dependency_paths::root_manifest(index, &file.path))
                .is_some_and(|dir| rust_dependency_paths::opaque_manifest(index, dir));
            return if opaque {
                Reach::Possible
            } else {
                Reach::Unreachable
            };
        };
        self.package_reach((source_dir, kind), (target_dir, manifest))
            .min(library)
            .min(visible)
    }

    fn package_reach(
        &self,
        (source_dir, kind): (&str, CargoDependencyKind),
        (target_dir, manifest): (&str, &FileId),
    ) -> Reach {
        let packages = &self.index.languages.rust_paths.dispatch.packages;
        let Some(caller) = packages.get(source_dir) else {
            return Reach::Unreachable;
        };
        let deps = &caller.dependencies;
        let unread = caller.unread.reach(kind, self.test_code);
        if kind == CargoDependencyKind::Build {
            return deps
                .build
                .get(manifest)
                .copied()
                .unwrap_or_default()
                .max(unread);
        }
        if source_dir == target_dir {
            return Reach::Proven;
        }
        let normal = deps.normal.get(manifest).copied();
        let development = deps.development.get(manifest).map(|&reach| {
            if self.test_code {
                reach
            } else {
                Reach::Unreachable
            }
        });
        if let Some(reach) = normal.max(development) {
            return reach.max(unread);
        }
        if deps.build.contains_key(manifest) {
            return unread;
        }
        packages
            .get(target_dir)
            .map_or(Reach::Unreachable, |peer| {
                caller.workspace.shared(&peer.workspace)
            })
            .max(unread)
    }

    pub(super) fn permits_target<Cancel>(
        &self,
        (name, target): (&str, &super::ResolvedTarget),
        cancelled: &mut Cancel,
    ) -> Result<bool, StageItemFailure>
    where
        Cancel: FnMut() -> bool,
    {
        let Some(owner) = self.index.qualtype.owners.get(&target.symbol_id) else {
            return Ok(false);
        };
        let Some((file, start, end)) = owner.source_scope.as_ref() else {
            return Ok(false);
        };
        if target.kind != super::SymbolKind::Method
            || owner.static_member
            || self.reach((file, (*start, *end)), owner.visibility) != Reach::Proven
        {
            return Ok(false);
        }
        let paths = &self.index.languages.rust_paths;
        if (!paths.dispatch.has_uncertain_members && !paths.use_scopes.has_trait_receivers)
            || matches!(
                target.provenance,
                super::generic_resolution::CURRENT_CLASS_PROVENANCE
                    | super::native_bridge_details::ALIAS_PROVENANCE
            )
        {
            return Ok(true);
        }
        // Apply the same uncertainty veto to a name-only match supplied by an
        // earlier file/import tier. Only visible methods can compete across crates.
        let Some(bucket) = self.index.candidates.get(name) else {
            return Ok(true);
        };
        let source = self
            .index
            .modules
            .files
            .get(self.file)
            .ok_or(StageItemFailure)?;
        for peer in super::ProjectResolutionCandidates::new(bucket, source, name)? {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if peer.symbol_id != target.symbol_id
                && self
                    .index
                    .modules
                    .files
                    .get(&peer.file_id)
                    .is_some_and(|context| context.language == "rust")
                && self.candidate_reach(peer) == Reach::Possible
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
