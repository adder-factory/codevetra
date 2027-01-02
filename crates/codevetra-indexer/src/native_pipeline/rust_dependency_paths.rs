//! A Cargo path dependency identifies the local crate; package names alone do not.
use super::rust_dispatch_scope::Reach;
use super::{
    FileId, HashMap, ImportBindingKind, NativeFileFacts, RESOLUTION_MAP_NODE_ALLOWANCE,
    ResolutionIndex, ResolutionIndexTarget, StageItemFailure, joined_path,
    normalize_joined_project_path, rust_crate_identifier, size_of, try_clone_text, usize_to_u64,
};
use codevetra_extract::CargoDependencyKind;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct DependencyIndex {
    by_source: HashMap<String, HashMap<String, Option<FileId>>>,
    libraries: HashMap<String, Library>,
    manifests: HashMap<String, Manifest>,
    auto_dev: HashSet<String>,
    overridden_stems: HashSet<String>,
    target_paths: HashMap<String, Option<DeclaredTarget>>,
    auto_bins: HashSet<String>,
}

#[derive(Default)]
struct QualifierClasses {
    normal: bool,
    development: bool,
    build: bool,
}

pub(super) fn qualifier_index(name: &str) -> Option<usize> {
    match name {
        "std" => Some(0),
        "core" => Some(1),
        _ => None,
    }
}

struct Manifest {
    file: FileId,
    opaque: bool,
    edition_2015: bool,
    qualifiers: [QualifierClasses; 2],
}

#[derive(PartialEq, Eq)]
struct DeclaredTarget {
    directory: String,
    kind: CargoDependencyKind,
}

fn common_compilation(
    first: CargoDependencyKind,
    second: CargoDependencyKind,
) -> Option<CargoDependencyKind> {
    if first == second {
        return Some(first);
    }
    if [first, second].contains(&CargoDependencyKind::Build) {
        return None;
    }
    Some(CargoDependencyKind::Normal)
}

struct Library {
    package: String,
    name: String,
    root: Option<FileId>,
    conventional: bool,
}

impl Library {
    /// Keep the package ambiguity fence in addition to the path identity.
    fn unique_entry(&self, packages: &super::RustPackageMap) -> Option<&FileId> {
        let key = rust_crate_identifier(&self.package)?;
        let package = packages.get(&key)?.as_ref()?;
        self.root
            .as_ref()
            .filter(|root| **root == package.entry_file_id)
    }
}

pub(super) fn manifest_directory(file: &NativeFileFacts) -> Option<&str> {
    if file.file.language != "toml" {
        return None;
    }
    cargo_manifest_directory(&file.file.normalized_path)
}

pub(super) fn cargo_manifest_directory(path: &str) -> Option<&str> {
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    (name == "Cargo.toml").then_some(directory)
}

pub(super) fn index_file<Cancel>(
    target: &mut ResolutionIndexTarget<'_>,
    file: &NativeFileFacts,
    cancelled: &mut Cancel,
) -> Result<(), StageItemFailure>
where
    Cancel: FnMut() -> bool,
{
    let Some(directory) = manifest_directory(file) else {
        return Ok(());
    };
    register_manifest(target, directory, file)?;
    for binding in &file.import_bindings {
        if cancelled() {
            return Err(StageItemFailure);
        }
        if binding.kind != ImportBindingKind::Namespace {
            continue;
        }
        let source = (directory, file.file.normalized_path.as_str());
        if matches!(
            binding.module_specifier.as_str(),
            "<cargo-conventional-library>" | "<cargo-package-only>"
        ) || binding.local_name.starts_with("<cargo-explicit-library>::")
        {
            register_library(target, source, binding)?;
        } else if binding.local_name == "<cargo-standard-qualifier>" {
            register_qualifier(target.index, directory, binding)?;
        } else if binding.local_name.starts_with("<cargo-") {
            register_target(target, source, binding)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum CrateName {
    Library,
    DependencyKey,
}

pub(super) fn dependency_package(binding: &super::ExtractedImportBinding) -> (&str, CrateName) {
    match binding
        .imported_name
        .strip_prefix("<cargo-explicit-package>::")
    {
        Some(package) => (package, CrateName::DependencyKey),
        None => (&binding.imported_name, CrateName::Library),
    }
}

/// Bind the name Rust sees only after the manifest pass has located every
/// library. A rename takes precedence over the target's own crate name.
pub(super) fn bind_dependency(
    target: &mut ResolutionIndexTarget<'_>,
    (source, alias, manifest): (&str, &str, Option<&FileId>),
    naming: CrateName,
) -> Result<(), StageItemFailure> {
    if alias.starts_with("<cargo-") {
        return Ok(());
    }
    let deps = &mut target.index.languages.rust_paths.dependencies;
    let library = manifest
        .and_then(|id| target.index.modules.files.get(id))
        .and_then(|file| cargo_manifest_directory(&file.path))
        .and_then(|directory| deps.libraries.get(directory));
    let name = match naming {
        CrateName::Library => library.map_or(alias, |lib| lib.name.as_str()),
        CrateName::DependencyKey => alias,
    };
    let Some(name) = rust_crate_identifier(name) else {
        return Ok(());
    };
    let root = library.and_then(|lib| lib.unique_entry(&target.index.modules.rust_packages));
    if !deps.by_source.contains_key(source) {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(
                    size_of::<(String, HashMap<String, Option<FileId>>)>() + source.len(),
                ),
        )?;
        deps.by_source
            .try_reserve(1)
            .map_err(|_| StageItemFailure)?;
        deps.by_source
            .insert(try_clone_text(source)?, HashMap::new());
    }
    let dependencies = deps.by_source.get_mut(source).ok_or(StageItemFailure)?;
    if let Some(existing) = dependencies.get_mut(&name) {
        *existing = None;
        return Ok(());
    }
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(
                size_of::<(String, Option<FileId>)>()
                    + name.len()
                    + root.map_or(0, |id| id.as_str().len()),
            ),
    )?;
    dependencies.try_reserve(1).map_err(|_| StageItemFailure)?;
    dependencies.insert(name, root.cloned());
    Ok(())
}

fn register_qualifier(
    index: &mut ResolutionIndex,
    directory: &str,
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let key = qualifier_index(&binding.module_specifier).ok_or(StageItemFailure)?;
    let manifest = index
        .languages
        .rust_paths
        .dependencies
        .manifests
        .get_mut(directory)
        .ok_or(StageItemFailure)?;
    let classes = &mut manifest.qualifiers[key];
    match binding.imported_name.as_str() {
        name if name == CargoDependencyKind::Normal.marker() => classes.normal = true,
        name if name == CargoDependencyKind::Development.marker() => classes.development = true,
        name if name == CargoDependencyKind::Build.marker() => classes.build = true,
        _ => return Err(StageItemFailure),
    }
    Ok(())
}

fn register_manifest(
    target: &mut ResolutionIndexTarget<'_>,
    directory: &str,
    file: &NativeFileFacts,
) -> Result<(), StageItemFailure> {
    let id = &file.file.file_id;
    let opaque = file
        .import_bindings
        .iter()
        .any(|binding| binding.local_name == "<cargo-opaque-manifest>");
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(directory.len() + id.as_str().len() + size_of::<(String, Manifest)>()),
    )?;
    let manifests = &mut target.index.languages.rust_paths.dependencies.manifests;
    manifests.try_reserve(1).map_err(|_| StageItemFailure)?;
    manifests.insert(
        try_clone_text(directory)?,
        Manifest {
            file: id.clone(),
            opaque,
            qualifiers: Default::default(),
            edition_2015: file
                .import_bindings
                .iter()
                .any(|binding| binding.local_name == "<cargo-package-2015-edition>"),
        },
    );
    Ok(())
}

fn register_library(
    target: &mut ResolutionIndexTarget<'_>,
    (directory, manifest): (&str, &str),
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let conventional = binding.module_specifier == "<cargo-conventional-library>";
    let declared = binding
        .local_name
        .strip_prefix("<cargo-explicit-library>::")
        .unwrap_or(&binding.imported_name);
    let Some(name) = rust_crate_identifier(declared) else {
        return Ok(());
    };
    let path = if conventional {
        "src/lib.rs"
    } else {
        &binding.module_specifier
    };
    let root = if binding.module_specifier == "<cargo-package-only>" {
        None
    } else {
        normalize_joined_project_path(manifest, path)
            .and_then(|path| super::unique_file_for_path(target.index, &path))
            .filter(|id| {
                target
                    .index
                    .modules
                    .files
                    .get(*id)
                    .is_some_and(|file| file.language == "rust")
            })
            .cloned()
    };
    target.budget.charge(
        RESOLUTION_MAP_NODE_ALLOWANCE
            + usize_to_u64(
                size_of::<(String, Library)>()
                    + directory.len()
                    + name.len()
                    + binding.imported_name.len()
                    + root.as_ref().map_or(0, |id| id.as_str().len()),
            ),
    )?;
    // Register exactly the declared library, including a custom path. An
    // orphan src/lib.rs cannot supply either a package or a second entry.
    if let Some(entry) = &root
        && let Some(crate_name) = rust_crate_identifier(&binding.imported_name)
    {
        super::insert_rust_workspace_package(super::RustWorkspacePackageInsertInput {
            packages: &mut target.index.modules.rust_packages,
            crate_name,
            root: super::RustPackageRoot {
                directory: try_clone_text(directory)?,
                entry_file_id: entry.clone(),
            },
            budget: target.budget,
        })?;
    }
    let libraries = &mut target.index.languages.rust_paths.dependencies.libraries;
    libraries.try_reserve(1).map_err(|_| StageItemFailure)?;
    libraries.insert(
        try_clone_text(directory)?,
        Library {
            package: try_clone_text(&binding.imported_name)?,
            name,
            root,
            conventional,
        },
    );
    Ok(())
}

/// A literal dependency identifies one manifest, even when package names are
/// repeated in unrelated workspaces. A registry name alone supplies no path.
pub(super) fn dependency_manifest<'a>(
    index: &'a ResolutionIndex,
    manifest: &str,
    binding: &super::ExtractedImportBinding,
) -> Option<(&'a FileId, Reach)> {
    let directory = dependency_directory(manifest, &binding.module_specifier)?;
    let deps = &index.languages.rust_paths.dependencies;
    let target = deps.manifests.get(&directory)?;
    if target.opaque {
        return Some((&target.file, Reach::Possible));
    }
    let library = deps.libraries.get(&directory)?;
    let (package, _) = dependency_package(binding);
    (library.package == package).then_some((&target.file, Reach::Proven))
}

pub(super) fn opaque_manifest(index: &ResolutionIndex, directory: &str) -> bool {
    index
        .languages
        .rust_paths
        .dependencies
        .manifests
        .get(directory)
        .is_some_and(|manifest| manifest.opaque)
}

pub(super) fn inherit_2015_edition(
    index: &mut ResolutionIndex,
    directory: &str,
) -> Result<(), StageItemFailure> {
    let manifest = index
        .languages
        .rust_paths
        .dependencies
        .manifests
        .get_mut(directory)
        .ok_or(StageItemFailure)?;
    manifest.edition_2015 = true;
    Ok(())
}

pub(super) fn edition_2015(index: &ResolutionIndex, source: &FileId) -> bool {
    super::rust_root_ownership::root(index, source)
        .and_then(|root| index.modules.files.get(root))
        .and_then(|file| root_manifest(index, &file.path))
        .and_then(|directory| {
            index
                .languages
                .rust_paths
                .dependencies
                .manifests
                .get(directory)
        })
        .is_some_and(|manifest| manifest.edition_2015)
}

/// A proven package exposes only its library. A withheld manifest can identify
/// the containing package without proving that the file belongs to its library.
pub(super) fn dispatch_library<'a>(
    index: &'a ResolutionIndex,
    file: &FileId,
    root: Option<&FileId>,
) -> Option<(&'a str, &'a FileId, Reach)> {
    let path = &index.modules.files.get(root.unwrap_or(file))?.path;
    let directory = root_manifest(index, path)?;
    let deps = &index.languages.rust_paths.dependencies;
    let manifest = deps.manifests.get(directory)?;
    if manifest.opaque {
        return Some((directory, &manifest.file, Reach::Possible));
    }
    let root = root?;
    (deps.libraries.get(directory)?.root.as_ref() == Some(root)).then_some((
        directory,
        &manifest.file,
        Reach::Proven,
    ))
}

/// Normalize the manifest file itself so a dependency pointing at the project
/// root has the same empty directory key as the registered package.
fn dependency_directory(manifest: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with('.') {
        return None;
    }
    let mut destination =
        normalize_joined_project_path(manifest, &joined_path(specifier, "Cargo.toml").ok()?)?;
    destination.truncate(destination.rfind('/').unwrap_or(0));
    Some(destination)
}

pub(super) fn entry<'a>(index: &'a ResolutionIndex, query: (&str, &str)) -> Option<&'a FileId> {
    let (source, name) = query;
    let directory = source_directory(index, source)?;
    let deps = &index.languages.rust_paths.dependencies;
    if let Some(dependency) = deps
        .by_source
        .get(directory)
        .and_then(|entries| entries.get(name))
    {
        return dependency.as_ref();
    }
    let library = deps
        .libraries
        .get(directory)
        .filter(|lib| lib.name == name)?;
    let entry = library.unique_entry(&index.modules.rust_packages)?;
    let file = super::unique_file_for_path(index, source)?;
    let root = super::rust_root_ownership::root(index, file)?;
    let path = &index.modules.files.get(root)?.path;
    let (owner, kind) = compilation_target(index, path)?;
    (owner == directory && kind != CargoDependencyKind::Build && root != entry).then_some(entry)
}

pub(super) fn namespace_override(index: &ResolutionIndex, query: (&str, &str)) -> bool {
    let (source, name) = query;
    source_directory(index, source).is_some_and(|directory| {
        index
            .languages
            .rust_paths
            .dependencies
            .by_source
            .get(directory)
            .is_some_and(|dependencies| dependencies.contains_key(name))
    })
}

pub(super) fn scoped_qualifier_override(
    index: &ResolutionIndex,
    (file, site, name): (&FileId, Option<super::SourceSpan>, &str),
    test_root: Option<u64>,
) -> bool {
    let Some(key) = qualifier_index(name) else {
        return true;
    };
    let Some(context) = index.modules.files.get(file) else {
        return true;
    };
    let root = super::rust_root_ownership::root(index, file);
    let target = root
        .and_then(|id| index.modules.files.get(id))
        .unwrap_or(context);
    let Some(directory) = root_manifest(index, &target.path) else {
        return namespace_override(index, (&context.path, name));
    };
    let Some(manifest) = index
        .languages
        .rust_paths
        .dependencies
        .manifests
        .get(directory)
    else {
        return true;
    };
    let classes = &manifest.qualifiers[key];
    if manifest.opaque {
        return true;
    }
    let Some((_, kind)) = compilation_target(index, &target.path) else {
        return classes.normal
            || classes.development
            || classes.build
            || namespace_override(index, (&context.path, name));
    };
    if kind == CargoDependencyKind::Build {
        return classes.build;
    }
    let development = kind == CargoDependencyKind::Development
        || super::rust_root_ownership::test_only(index, file)
        || site.is_some_and(|span| super::rust_use_bindings::test_site(index, file, span))
        || test_root.is_some()
            && root.and_then(|id| index.file_ordinals.get(id)).copied() == test_root;
    classes.normal
        || classes.development && development
        || namespace_override(index, (&context.path, name))
}

/// A virtual workspace's unowned source may still use the legacy package
/// lookup. An owned or multiply claimed target must honor its manifest.
pub(super) fn package_claim(index: &ResolutionIndex, file: &FileId) -> bool {
    if super::rust_root_ownership::ambiguous(index, file) {
        return true;
    }
    super::rust_root_ownership::root(index, file)
        .and_then(|root| index.modules.files.get(root))
        .is_some_and(|root| {
            nearest_manifest(index, &root.path).is_some()
                || index
                    .languages
                    .rust_paths
                    .dependencies
                    .target_paths
                    .contains_key(&root.path)
        })
}

fn source_directory<'a>(index: &'a ResolutionIndex, source: &'a str) -> Option<&'a str> {
    let file = super::unique_file_for_path(index, source);
    if file.is_some_and(|file| super::rust_root_ownership::ambiguous(index, file)) {
        return None;
    }
    let path = file
        .and_then(|file| super::rust_root_ownership::root(index, file))
        .and_then(|root| index.modules.files.get(root))
        .map_or(source, |root| root.path.as_str());
    root_manifest(index, path)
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
            .contains_key(directory)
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

fn retain_path(
    budget: &mut super::ResolveBudget,
    set: &mut HashSet<String>,
    key: String,
) -> Result<(), StageItemFailure> {
    if !set.contains(&key) {
        budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE + usize_to_u64(size_of::<String>() + key.len()),
        )?;
        set.try_reserve(1).map_err(|_| StageItemFailure)?;
        set.insert(key);
    }
    Ok(())
}

pub(super) fn enable_auto(
    target: &mut ResolutionIndexTarget<'_>,
    directory: &str,
    category: &str,
) -> Result<(), StageItemFailure> {
    let deps = &mut target.index.languages.rust_paths.dependencies;
    match category {
        "src/bin" => retain_path(
            target.budget,
            &mut deps.auto_bins,
            try_clone_text(directory)?,
        ),
        "examples" | "tests" | "benches" => retain_path(
            target.budget,
            &mut deps.auto_dev,
            joined_path(directory, category)?,
        ),
        _ => Ok(()),
    }
}

fn register_target(
    target: &mut ResolutionIndexTarget<'_>,
    source: (&str, &str),
    binding: &super::ExtractedImportBinding,
) -> Result<(), StageItemFailure> {
    let (directory, manifest) = source;
    match binding.local_name.as_str() {
        "<cargo-auto-bins>" => return enable_auto(target, directory, "src/bin"),
        "<cargo-auto-dev>" => return enable_auto(target, directory, &binding.module_specifier),
        "<cargo-overridden-stem>" => {
            return retain_path(
                target.budget,
                &mut target
                    .index
                    .languages
                    .rust_paths
                    .dependencies
                    .overridden_stems,
                joined_path(directory, &binding.module_specifier)?,
            );
        }
        _ => {}
    }
    let path = if matches!(
        binding.local_name.as_str(),
        "<cargo-target-root>" | "<cargo-build-script>"
    ) {
        let Some(path) = normalize_joined_project_path(manifest, &binding.module_specifier) else {
            return Ok(());
        };
        path
    } else if binding.local_name == "<cargo-target-convention>" {
        let Some(stem) = normalize_joined_project_path(manifest, &binding.module_specifier) else {
            return Ok(());
        };
        let main = (binding.imported_name == "<cargo-package-bin>")
            .then(|| joined_path(directory, "src/main.rs"))
            .transpose()?;
        let Some(path) = conventional_target(target, &stem, main)? else {
            return Ok(());
        };
        path
    } else {
        return Ok(());
    };
    let kind = match (binding.local_name.as_str(), binding.imported_name.as_str()) {
        ("<cargo-build-script>", _) => CargoDependencyKind::Build,
        (_, "<cargo-dev-target>") => CargoDependencyKind::Development,
        _ => CargoDependencyKind::Normal,
    };
    let paths = &mut target.index.languages.rust_paths.dependencies.target_paths;
    if let Some(claim) = paths.get_mut(&path) {
        if let Some(owner) = claim
            && owner.directory == directory
            && let Some(common) = common_compilation(owner.kind, kind)
        {
            owner.kind = common;
        } else {
            *claim = None;
        }
    } else {
        target.budget.charge(
            RESOLUTION_MAP_NODE_ALLOWANCE
                + usize_to_u64(
                    size_of::<(String, Option<DeclaredTarget>)>() + path.len() + directory.len(),
                ),
        )?;
        paths.try_reserve(1).map_err(|_| StageItemFailure)?;
        paths.insert(
            path,
            Some(DeclaredTarget {
                directory: try_clone_text(directory)?,
                kind,
            }),
        );
    }
    Ok(())
}

fn conventional_target(
    target: &mut ResolutionIndexTarget<'_>,
    stem: &str,
    main: Option<String>,
) -> Result<Option<String>, StageItemFailure> {
    let mut flat = try_clone_text(stem)?;
    flat.try_reserve(3).map_err(|_| StageItemFailure)?;
    flat.push_str(".rs");
    let nested = joined_path(stem, "main.rs")?;
    target.budget.charge(usize_to_u64(
        flat.capacity() + nested.capacity() + main.as_ref().map_or(0, String::capacity),
    ))?;
    let exists = |path: &str| {
        super::unique_file_for_path(target.index, path)
            .and_then(|id| target.index.modules.files.get(id))
            .is_some_and(|file| file.language == "rust")
    };
    let mut files = [Some(flat), Some(nested), main]
        .into_iter()
        .flatten()
        .filter(|candidate| exists(candidate));
    let result = files.next();
    Ok(if files.next().is_none() { result } else { None })
}

pub(super) fn target_root(index: &ResolutionIndex, path: &str) -> bool {
    let dependencies = &index.languages.rust_paths.dependencies;
    if dependencies.target_paths.contains_key(path) {
        return true;
    }
    if let Some(manifest) = nearest_manifest(index, path) {
        return conventional_root(index, manifest, path)
            || automatic_dev_entry(index, manifest, path);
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
    let owner = &declared.as_ref()?.directory;
    if nearest.is_some_and(|dir| {
        dir != owner
            && (conventional_root(index, dir, path) || automatic_dev_entry(index, dir, path))
    }) {
        return None;
    }
    Some(owner)
}

/// A conventional dev target has either a single Rust file or a directory
/// containing main.rs. Two candidate layouts for one name are ambiguous.
fn automatic_dev_entry(index: &ResolutionIndex, directory: &str, path: &str) -> bool {
    let Some((category, rest)) = package_relative(directory, path).and_then(|p| p.split_once('/'))
    else {
        return false;
    };
    if !matches!(category, "tests" | "benches" | "examples") {
        return false;
    }
    let Some(folder) = path.strip_suffix(rest).and_then(|p| p.strip_suffix('/')) else {
        return false;
    };
    index
        .languages
        .rust_paths
        .dependencies
        .auto_dev
        .contains(folder)
        && unique_layout(index, path, rest)
}

fn package_relative<'a>(directory: &str, path: &'a str) -> Option<&'a str> {
    if directory.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(directory)?.strip_prefix('/')
    }
}

fn unique_layout(index: &ResolutionIndex, path: &str, relative: &str) -> bool {
    let suffix = if relative
        .strip_suffix("/main.rs")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    {
        "/main.rs"
    } else if relative
        .strip_suffix(".rs")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    {
        ".rs"
    } else {
        return false;
    };
    let Some(stem) = path.strip_suffix(suffix) else {
        return false;
    };
    if index
        .languages
        .rust_paths
        .dependencies
        .overridden_stems
        .contains(stem)
    {
        return false;
    }
    let other = if suffix == ".rs" {
        format!("{stem}/main.rs")
    } else {
        format!("{stem}.rs")
    };
    !index.modules.exact.contains_key(&other)
}

pub(super) fn compilation_target<'a>(
    index: &'a ResolutionIndex,
    path: &'a str,
) -> Option<(&'a str, CargoDependencyKind)> {
    let directory = root_manifest(index, path)?;
    let deps = &index.languages.rust_paths.dependencies;
    let inferred = if conventional_root(index, directory, path) {
        Some(CargoDependencyKind::Normal)
    } else if automatic_dev_entry(index, directory, path) {
        Some(CargoDependencyKind::Development)
    } else {
        None
    };
    let declared = deps
        .target_paths
        .get(path)
        .and_then(Option::as_ref)
        .map(|target| target.kind);
    let kind = match (declared, inferred) {
        (Some(explicit), Some(auto)) => common_compilation(explicit, auto)?,
        _ => declared.or(inferred)?,
    };
    Some((directory, kind))
}

fn conventional_root(index: &ResolutionIndex, manifest: &str, path: &str) -> bool {
    let deps = &index.languages.rust_paths.dependencies;
    let Some(relative) = package_relative(manifest, path).and_then(|p| p.strip_prefix("src/"))
    else {
        return false;
    };
    if relative == "lib.rs" {
        return deps
            .libraries
            .get(manifest)
            .is_some_and(|library| library.conventional);
    }
    if !deps.auto_bins.contains(manifest) {
        return false;
    }
    if relative == "main.rs" {
        return path
            .strip_suffix(".rs")
            .is_some_and(|stem| !deps.overridden_stems.contains(stem));
    }
    relative
        .strip_prefix("bin/")
        .is_some_and(|rest| unique_layout(index, path, rest))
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
