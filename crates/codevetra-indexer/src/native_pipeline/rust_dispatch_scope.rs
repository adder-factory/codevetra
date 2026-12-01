//! Cargo evidence for name-only Rust receiver calls. Resolve membership once
//! from admitted manifests, then filter method candidates before uniqueness.
use std::collections::HashSet;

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
    dependencies: HashSet<FileId>,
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
}

fn manifest_directory(file: &NativeFileFacts) -> Option<&str> {
    let path = file.file.normalized_path.as_str();
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    (file.file.language == "toml" && name == "Cargo.toml").then_some(directory)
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
        if let Some(directory) = manifest_directory(file)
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
        let Some(directory) = manifest_directory(file) else {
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
) -> Result<HashSet<FileId>, StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let mut dependencies = HashSet::new();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.local_name.starts_with("<cargo-") || !binding.module_specifier.starts_with('.') {
            continue;
        }
        if let Some(root) = rust_dependency_paths::dependency_library(
            target.index,
            &file.file.normalized_path,
            binding,
        ) {
            retain_dependency(target.budget, &mut dependencies, root)?;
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
            && let Some(root) = rust_dependency_paths::dependency_library(
                target.index,
                &workspace.manifest.file.normalized_path,
                binding,
            )
        {
            target.budget.charge(
                RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<(&str, &FileId)>()),
            )?;
            definitions.try_reserve(1).map_err(|_| StageItemFailure)?;
            definitions.insert(alias, root);
            continue;
        }
        let exclude = match binding.local_name.as_str() {
            "<cargo-workspace-root>" if binding.module_specifier != "." => return Ok(()),
            "<cargo-workspace-exclude>" => true,
            "<cargo-workspace-member>" => false,
            _ => continue,
        };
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
            if matcher.is_match(member.directory) {
                if exclude {
                    member.excluded = true;
                } else {
                    member.included = true;
                }
            }
        }
    }
    let id = &workspace.manifest.file.file_id;
    for member in workspace.candidates {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if member.included && !member.excluded {
            let package = packages.get_mut(member.directory).ok_or(StageItemFailure)?;
            target.budget.charge(usize_to_u64(id.as_str().len()))?;
            package.workspace = Some(id.clone());
            for binding in &member.manifest.import_bindings {
                if cancelled() {
                    return Err(StageItemFailure);
                }
                if binding.module_specifier == "<cargo-inherited-dependency>"
                    && let Some(root) = definitions.get(binding.imported_name.as_str())
                {
                    retain_dependency(target.budget, &mut package.dependencies, root)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn reachable(index: &ResolutionIndex, source: &FileId, target: &FileId) -> bool {
    if source == target {
        return true;
    }
    let (Some(source_root), Some(target_root)) = (
        rust_root_ownership::root(index, source),
        rust_root_ownership::root(index, target),
    ) else {
        return false;
    };
    if source_root == target_root {
        return true;
    }
    let package = |root: &FileId| {
        let path = &index.modules.files.get(root)?.path;
        let directory = rust_dependency_paths::root_manifest(index, path)?;
        index.languages.rust_paths.dispatch.packages.get(directory)
    };
    let Some(source) = package(source_root) else {
        return false;
    };
    source.dependencies.contains(target_root)
        || source.workspace.as_ref().is_some_and(|workspace| {
            package(target_root).and_then(|target| target.workspace.as_ref()) == Some(workspace)
        })
}
