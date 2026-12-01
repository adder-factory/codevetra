//! A Cargo path dependency identifies the local crate; package names alone do not.
use super::{
    FileId, HashMap, ImportBindingKind, NativeFileFacts, RESOLUTION_MAP_NODE_ALLOWANCE,
    ResolutionIndex, ResolutionIndexTarget, StageItemFailure, joined_path,
    normalize_joined_project_path, rust_crate_identifier, rust_crate_module_directory, size_of,
    try_clone_text, usize_to_u64,
};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct DependencyIndex {
    by_source: HashMap<String, HashMap<String, Option<Dependency>>>,
    libraries: HashMap<String, Library>,
    manifests: HashSet<String>,
    target_paths: HashMap<String, Option<String>>,
    auto_bins: HashSet<String>,
}

struct Library {
    package: String,
    root: Option<FileId>,
    conventional: bool,
}

struct Dependency {
    directory: String,
    package: String,
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    if file.file.language != "toml"
        || file.file.normalized_path.rsplit('/').next() != Some("Cargo.toml")
    {
        return Ok(());
    }
    let directory = file
        .file
        .normalized_path
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    let source = joined_path(directory, "src")?;
    register_manifest(target, directory)?;
    let mut dependencies = HashMap::<String, Option<Dependency>>::new();
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        index_binding(
            target,
            ((directory, &file.file.normalized_path), &mut dependencies),
            binding,
        )?;
    }
    if !dependencies.is_empty() {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                .saturating_add(usize_to_u64(size_of::<(
                    String,
                    HashMap<String, Option<Dependency>>,
                )>()))
                .saturating_add(usize_to_u64(source.len())),
        )?;
        target
            .index
            .languages
            .rust_paths
            .dependencies
            .by_source
            .try_reserve(1)
            .map_err(|_| StageItemFailure)?;
        target
            .index
            .languages
            .rust_paths
            .dependencies
            .by_source
            .insert(source, dependencies);
    }
    Ok(())
}

fn index_binding(
    target: &mut ResolutionIndexTarget<'_>,
    state: ((&str, &str), &mut HashMap<String, Option<Dependency>>),
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let ((directory, manifest), dependencies) = state;
    if binding.kind != ImportBindingKind::Namespace {
        return Ok(());
    }
    if binding.module_specifier == "<cargo-conventional-library>"
        || binding.local_name == "<cargo-explicit-library>"
    {
        register_library(target, (directory, manifest), binding)?;
        return Ok(());
    }
    if binding.local_name.starts_with("<cargo-") {
        register_target(target, (directory, manifest), binding)?;
        return Ok(());
    }
    if let Some(existing) = dependencies.get_mut(&binding.local_name) {
        *existing = None;
        return Ok(());
    }
    let Some(directory) = normalize_joined_project_path(manifest, &binding.module_specifier) else {
        return Ok(());
    };
    let Some(package) = rust_crate_identifier(&binding.imported_name) else {
        return Ok(());
    };
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            .saturating_add(usize_to_u64(size_of::<(String, Option<Dependency>)>()))
            .saturating_add(usize_to_u64(
                directory.len() + package.len() + binding.local_name.len(),
            )),
    )?;
    dependencies.try_reserve(1).map_err(|_| StageItemFailure)?;
    dependencies.insert(
        try_clone_text(&binding.local_name)?,
        Some(Dependency { directory, package }),
    );
    Ok(())
}

fn register_manifest(
    target: &mut ResolutionIndexTarget<'_>,
    directory: &str,
) -> Result<(), StageItemFailure> {
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(directory.len() + size_of::<String>()),
    )?;
    let manifests = &mut target.index.languages.rust_paths.dependencies.manifests;
    manifests.try_reserve(1).map_err(|_| StageItemFailure)?;
    manifests.insert(try_clone_text(directory)?);
    Ok(())
}

fn register_library(
    target: &mut ResolutionIndexTarget<'_>,
    (directory, manifest): (&str, &str),
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let conventional = binding.module_specifier == "<cargo-conventional-library>";
    let path = if conventional {
        "src/lib.rs"
    } else {
        &binding.module_specifier
    };
    let root = normalize_joined_project_path(manifest, path)
        .and_then(|path| super::unique_file_for_path(target.index, &path))
        .cloned();
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(
                size_of::<(String, Library)>()
                    + directory.len()
                    + binding.imported_name.len()
                    + root.as_ref().map_or(0, |id| id.as_str().len()),
            ),
    )?;
    let libraries = &mut target.index.languages.rust_paths.dependencies.libraries;
    libraries.try_reserve(1).map_err(|_| StageItemFailure)?;
    libraries.insert(
        try_clone_text(directory)?,
        Library {
            package: try_clone_text(&binding.imported_name)?,
            root,
            conventional,
        },
    );
    Ok(())
}

/// A literal dependency identifies one manifest, even when package names are
/// repeated in unrelated workspaces. A registry name alone supplies no path.
pub(super) fn dependency_library<'a>(
    index: &'a ResolutionIndex,
    manifest: &str,
    binding: &super::ExtractedImportBinding,
) -> Option<&'a FileId> {
    if !binding.module_specifier.starts_with('.') {
        return None;
    }
    let relative = joined_path(&binding.module_specifier, "Cargo.toml").ok()?;
    let destination = normalize_joined_project_path(manifest, &relative)?;
    let directory = destination.rsplit_once('/').map_or("", |(dir, _)| dir);
    let library = index
        .languages
        .rust_paths
        .dependencies
        .libraries
        .get(directory)?;
    (library.package == binding.imported_name)
        .then_some(library.root.as_ref())
        .flatten()
}

pub(super) fn entry<'a>(index: &'a ResolutionIndex, query: (&str, &str)) -> Option<&'a FileId> {
    let (source, name) = query;
    let directory = source_directory(index, source)?;
    let dependency = index
        .languages
        .rust_paths
        .dependencies
        .by_source
        .get(&directory)
        .and_then(|dependencies| dependencies.get(name));
    let package = if let Some(dependency) = dependency {
        let dependency = dependency.as_ref()?;
        index
            .modules
            .rust_packages
            .get(&dependency.package)?
            .as_ref()
            .filter(|package| package.directory == dependency.directory)?
    } else {
        let package = index.modules.rust_packages.get(name)?.as_ref()?;
        if directory != joined_path(&package.directory, "src").ok()? {
            return None;
        }
        let tests = joined_path(&package.directory, "tests").ok()?;
        source
            .strip_prefix(&tests)
            .filter(|suffix| suffix.starts_with('/'))?;
        package
    };
    index
        .languages
        .rust_paths
        .dependencies
        .libraries
        .get(&package.directory)
        .is_some_and(|library| library.conventional)
        .then_some(&package.entry_file_id)
}

pub(super) fn namespace_override(index: &ResolutionIndex, query: (&str, &str)) -> bool {
    let (source, name) = query;
    source_directory(index, source).is_some_and(|directory| {
        index
            .languages
            .rust_paths
            .dependencies
            .by_source
            .get(&directory)
            .is_some_and(|dependencies| dependencies.contains_key(name))
    })
}

fn source_directory(index: &ResolutionIndex, source: &str) -> Option<String> {
    nearest_manifest(index, source).map_or_else(
        || rust_crate_module_directory(&index.modules, source),
        |directory| joined_path(directory, "src").ok(),
    )
}

fn nearest_manifest<'a>(index: &ResolutionIndex, source: &'a str) -> Option<&'a str> {
    let mut directory = source
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    loop {
        if index
            .languages
            .rust_paths
            .dependencies
            .manifests
            .contains(directory)
        {
            return Some(directory);
        }
        if directory.is_empty() {
            return None;
        }
        directory = directory
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory);
    }
}

pub(super) fn metadata_binding(language: &str, binding: &super::ExtractedImportBinding) -> bool {
    language == "toml" && binding.kind == ImportBindingKind::Namespace
}

fn register_target(
    target: &mut ResolutionIndexTarget<'_>,
    source: (&str, &str),
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let (directory, manifest) = source;
    if binding.local_name == "<cargo-auto-bins>" {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<String>() + directory.len()),
        )?;
        let bins = &mut target.index.languages.rust_paths.dependencies.auto_bins;
        bins.try_reserve(1).map_err(|_| StageItemFailure)?;
        bins.insert(try_clone_text(directory)?);
        return Ok(());
    }
    let path = if binding.local_name == "<cargo-target-root>" {
        let Some(path) = normalize_joined_project_path(manifest, &binding.module_specifier) else {
            return Ok(());
        };
        path
    } else if binding.local_name == "<cargo-target-convention>" {
        let Some(stem) = normalize_joined_project_path(manifest, &binding.module_specifier) else {
            return Ok(());
        };
        let Some(path) = conventional_target(target, &stem)? else {
            return Ok(());
        };
        path
    } else {
        return Ok(());
    };
    let paths = &mut target.index.languages.rust_paths.dependencies.target_paths;
    if let Some(owner) = paths.get_mut(&path) {
        if owner.as_deref() != Some(directory) {
            *owner = None;
        }
    } else {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(
                    size_of::<(String, Option<String>)>() + path.len() + directory.len(),
                ),
        )?;
        paths.try_reserve(1).map_err(|_| StageItemFailure)?;
        paths.insert(path, Some(try_clone_text(directory)?));
    }
    Ok(())
}

fn conventional_target(
    target: &mut ResolutionIndexTarget<'_>,
    stem: &str,
) -> Result<Option<String>, StageItemFailure> {
    let mut flat = try_clone_text(stem)?;
    flat.try_reserve(3).map_err(|_| StageItemFailure)?;
    flat.push_str(".rs");
    let nested = joined_path(stem, "main.rs")?;
    target
        .budget
        .charge(usize_to_u64(flat.capacity() + nested.capacity()))?;
    let exists = |path: &str| {
        super::unique_file_for_path(target.index, path)
            .and_then(|id| target.index.modules.files.get(id))
            .is_some_and(|file| file.language == "rust")
    };
    Ok(match (exists(&flat), exists(&nested)) {
        (true, false) => Some(flat),
        (false, true) => Some(nested),
        (true, true) | (false, false) => None,
    })
}

pub(super) fn target_root(index: &ResolutionIndex, path: &str) -> bool {
    let dependencies = &index.languages.rust_paths.dependencies;
    if dependencies.target_paths.contains_key(path) {
        return true;
    }
    if let Some(manifest) = nearest_manifest(index, path) {
        return conventional_root(dependencies, manifest, path);
    }
    let filename = path.rsplit('/').next().unwrap_or(path);
    matches!(filename, "lib.rs" | "main.rs") || binary_root(path)
}

/// Resolve ownership by declaration, including target paths physically under
/// another manifest. Competing explicit or conventional roots are ambiguous.
pub(super) fn root_manifest<'a>(index: &'a ResolutionIndex, path: &'a str) -> Option<&'a str> {
    let dependencies = &index.languages.rust_paths.dependencies;
    let nearest = nearest_manifest(index, path);
    let Some(declared) = dependencies.target_paths.get(path) else {
        return nearest;
    };
    let owner = declared.as_deref()?;
    if nearest.is_some_and(|dir| dir != owner && conventional_root(dependencies, dir, path)) {
        return None;
    }
    Some(owner)
}

fn conventional_root(dependencies: &DependencyIndex, manifest: &str, path: &str) -> bool {
    let relative = if manifest.is_empty() {
        path
    } else {
        let Some(relative) = path
            .strip_prefix(manifest)
            .and_then(|suffix| suffix.strip_prefix('/'))
        else {
            return false;
        };
        relative
    };
    let Some(relative) = relative.strip_prefix("src/") else {
        return false;
    };
    relative == "lib.rs"
        && dependencies
            .libraries
            .get(manifest)
            .is_some_and(|library| library.conventional)
        || (relative == "main.rs" || binary_root(relative))
            && dependencies.auto_bins.contains(manifest)
}

fn binary_root(path: &str) -> bool {
    let relative = path
        .strip_prefix("bin/")
        .or_else(|| path.strip_prefix("src/bin/"));
    relative.is_some_and(|path| {
        !path.contains('/')
            && std::path::Path::new(path).extension() == Some(std::ffi::OsStr::new("rs"))
            || path
                .strip_suffix("/main.rs")
                .is_some_and(|name| !name.contains('/'))
    })
}
