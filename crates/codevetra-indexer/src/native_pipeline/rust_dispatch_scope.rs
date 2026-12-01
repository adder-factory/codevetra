//! Cargo evidence for name-only Rust receiver calls. Resolve membership once
//! from admitted manifests, then filter method candidates before uniqueness.
use codevetra_extract::CargoDependencyKind;
use std::collections::{HashSet, VecDeque};

use super::{
    FileId, GlobBuilder, HashMap, NativeFileFacts, RESOLUTION_MAP_NODE_ALLOWANCE, ResolutionIndex,
    ResolutionIndexTarget, ResolveBudget, StageItemFailure, joined_path,
    normalize_joined_project_path, rust_dependency_paths, rust_root_ownership, size_of,
    try_clone_text, usize_to_u64,
};

#[derive(Default)]
pub(super) struct DispatchIndex {
    packages: HashMap<String, Package>,
}

#[derive(Default)]
struct Package {
    workspace: Option<FileId>,
    dependencies: Dependencies,
}

#[derive(Default)]
struct Dependencies {
    normal: HashSet<FileId>,
    development: HashSet<FileId>,
    build: HashSet<FileId>,
}

impl Dependencies {
    fn of_kind(&mut self, kind: CargoDependencyKind) -> &mut HashSet<FileId> {
        match kind {
            CargoDependencyKind::Normal => &mut self.normal,
            CargoDependencyKind::Development => &mut self.development,
            CargoDependencyKind::Build => &mut self.build,
        }
    }

    fn all(&self) -> impl Iterator<Item = &FileId> {
        self.normal
            .iter()
            .chain(&self.development)
            .chain(&self.build)
    }
}

struct Workspace<'a> {
    manifest: &'a NativeFileFacts,
    candidates: Vec<Member<'a>>,
}

struct Member<'a> {
    manifest: &'a NativeFileFacts,
    directory: &'a str,
    included: bool,
    excluded: bool,
    listed_literally: bool,
}

pub(super) fn index<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    files: &[NativeFileFacts],
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut workspaces = HashMap::new();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if let Some(directory) = rust_dependency_paths::manifest_directory(file)
            && file
                .import_bindings
                .iter()
                .any(|binding| binding.local_name == "<cargo-workspace-root>")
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
                },
            );
        }
    }
    let mut packages = HashMap::new();
    for file in files {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let Some(directory) = rust_dependency_paths::manifest_directory(file) else {
            continue;
        };
        let dependencies = direct_dependencies(target, file, cancelled)?;
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(size_of::<(String, Package)>() + directory.len()),
        )?;
        packages.try_reserve(1).map_err(|_| StageItemFailure)?;
        packages.insert(
            try_clone_text(directory)?,
            Package {
                workspace: None,
                dependencies,
            },
        );
        if let Some(workspace) = enclosing_workspace(&mut workspaces, file, directory)? {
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
                included: file.file.file_id == workspace.manifest.file.file_id,
                excluded: false,
                listed_literally: false,
            });
        }
    }
    for workspace in workspaces.into_values() {
        record_members(workspace, (&mut packages, target), cancelled)?;
    }
    target.index.languages.rust_paths.dispatch.packages = packages;
    Ok(())
}

fn direct_dependencies<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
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
        if let Some(kind) = CargoDependencyKind::for_binding(binding)
            && let Some(manifest) = rust_dependency_paths::dependency_manifest(
                target.index,
                &file.file.normalized_path,
                binding,
            )
        {
            retain_dependency(target.budget, dependencies.of_kind(kind), manifest)?;
        }
    }
    Ok(dependencies)
}

fn retain_dependency(
    budget: &mut ResolveBudget,
    dependencies: &mut HashSet<FileId>,
    root: &FileId,
) -> Result<(), StageItemFailure> {
    if !dependencies.contains(root) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<FileId>() + root.as_str().len()),
        )?;
        dependencies.try_reserve(1).map_err(|_| StageItemFailure)?;
        dependencies.insert(root.clone());
    }
    Ok(())
}

fn enclosing_workspace<'a, 'file>(
    workspaces: &'a mut HashMap<&str, Workspace<'file>>,
    file: &NativeFileFacts,
    mut directory: &str,
) -> Result<Option<&'a mut Workspace<'file>>, StageItemFailure> {
    if let Some(binding) = file
        .import_bindings
        .iter()
        .find(|binding| binding.local_name == "<cargo-package-workspace>")
    {
        if binding.module_specifier == "<unknown>" {
            return Ok(None);
        }
        let path = joined_path(&binding.module_specifier, "Cargo.toml")?;
        let manifest = normalize_joined_project_path(&file.file.normalized_path, &path);
        return Ok(manifest.and_then(|path| {
            workspaces.get_mut(path.rsplit_once('/').map_or("", |(parent, _)| parent))
        }));
    }
    while !workspaces.contains_key(directory) {
        if directory.is_empty() {
            return Ok(None);
        }
        directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    Ok(workspaces.get_mut(directory))
}

fn record_members<Cancel>(
    mut workspace: Workspace<'_>,
    (packages, target): (
        &mut HashMap<String, Package>,
        &mut ResolutionIndexTarget<'_>,
    ),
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
            && let Some(root) = rust_dependency_paths::dependency_manifest(
                target.index,
                &workspace.manifest.file.normalized_path,
                binding,
            )
        {
            target.budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE
                    + usize_to_u64(size_of::<(&str, FileId)>() + root.as_str().len()),
            )?;
            definitions.try_reserve(1).map_err(|_| StageItemFailure)?;
            definitions.insert(alias, root.clone());
            continue;
        }
        let exclude = match binding.local_name.as_str() {
            "<cargo-workspace-root>" if binding.module_specifier != "." => return Ok(()),
            "<cargo-workspace-exclude>" => true,
            "<cargo-workspace-member>" => false,
            _ => continue,
        };
        if !exclude && super::cargo_workspace_needs_expansion(&binding.module_specifier) {
            continue;
        }
        let Ok(glob) = GlobBuilder::new(&binding.module_specifier)
            .literal_separator(true)
            .build()
        else {
            return Ok(());
        };
        let matcher = glob.compile_matcher();
        for member in &mut workspace.candidates {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if exclude {
                member.excluded |=
                    super::cargo_workspace_exclusion_matches(&matcher, member.directory);
            } else {
                member.included |= matcher.is_match(member.directory);
                member.listed_literally |= super::cargo_workspace_literal_member(
                    &binding.module_specifier,
                    member.directory,
                );
            }
        }
    }
    include_members(workspace, (&definitions, packages, target), cancelled)
}

fn include_members<Cancel>(
    mut workspace: Workspace<'_>,
    (definitions, packages, target): (
        &HashMap<&str, FileId>,
        &mut HashMap<String, Package>,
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
    let mut implicit = HashMap::new();
    implicit.try_reserve(count).map_err(|_| StageItemFailure)?;
    let modern = workspace
        .manifest
        .import_bindings
        .iter()
        .any(|binding| binding.local_name == "<cargo-workspace-modern-edition>");
    for (position, member) in workspace.candidates.iter().enumerate() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if member.excluded && !member.listed_literally {
            continue;
        }
        if member.included {
            pending.push_back(position);
        }
        // Each candidate has a proven ancestor workspace or an explicit
        // package.workspace pointer, including packages outside its directory.
        implicit.insert(&member.manifest.file.file_id, position);
    }
    while let Some(position) = pending.pop_front() {
        if cancelled() {
            return Err(StageItemFailure);
        }
        let member = &workspace.candidates[position];
        let package = packages.get_mut(member.directory).ok_or(StageItemFailure)?;
        let id = &workspace.manifest.file.file_id;
        target.budget.charge(usize_to_u64(id.as_str().len()))?;
        package.workspace = Some(id.clone());
        for binding in &member.manifest.import_bindings {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if modern && binding.local_name == "<cargo-inherit-auto>" {
                rust_dependency_paths::enable_auto(
                    target,
                    member.directory,
                    &binding.module_specifier,
                )?;
            }
            if binding.module_specifier == "<cargo-inherited-dependency>"
                && let Some(kind) = CargoDependencyKind::for_binding(binding)
                && let Some(manifest) = definitions.get(binding.imported_name.as_str())
            {
                retain_dependency(target.budget, package.dependencies.of_kind(kind), manifest)?;
            }
        }
        // Each member is queued once. The closure establishes workspace
        // membership only; each package retains its own direct dependency sets.
        for dep in package.dependencies.all() {
            if cancelled() {
                return Err(StageItemFailure);
            }
            if let Some(&next) = implicit.get(dep)
                && !workspace.candidates[next].included
            {
                workspace.candidates[next].included = true;
                pending.push_back(next);
            }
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

    pub(super) fn reaches(&self, (target, declaration): (&FileId, (u64, u64))) -> bool {
        let index = self.index;
        let target_root = rust_root_ownership::root(index, target);
        let same_crate = self.file == target || self.root.is_some() && self.root == target_root;
        if rust_root_ownership::test_only(index, target)
            || super::rust_use_bindings::test_bytes(index, target, declaration)
        {
            return same_crate && self.test_code;
        }
        if same_crate {
            return true;
        }
        let (Some((source_dir, kind)), Some(target_root)) = (self.compilation, target_root) else {
            return false;
        };
        let packages = &index.languages.rust_paths.dispatch.packages;
        let Some(caller) = packages.get(source_dir) else {
            return false;
        };
        let Some(target_dir) = index
            .modules
            .files
            .get(target_root)
            .and_then(|file| rust_dependency_paths::root_manifest(index, &file.path))
        else {
            return false;
        };
        let Some(manifest) =
            rust_dependency_paths::library_manifest(index, target_dir, target_root)
        else {
            return false;
        };
        let deps = &caller.dependencies;
        if kind == CargoDependencyKind::Build {
            return deps.build.contains(manifest);
        }
        if source_dir == target_dir || deps.normal.contains(manifest) {
            return true;
        }
        if deps.development.contains(manifest) {
            return self.test_code;
        }
        !deps.build.contains(manifest)
            && caller.workspace.as_ref().is_some_and(|workspace| {
                packages
                    .get(target_dir)
                    .and_then(|peer| peer.workspace.as_ref())
                    == Some(workspace)
            })
    }
}
