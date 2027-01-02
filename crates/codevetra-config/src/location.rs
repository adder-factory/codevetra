//! Find the project a path belongs to without creating any state.

use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

use crate::{
    NameMigrationError,
    name_migration::{CANONICAL, LEGACY},
    project_state_directory,
};

/// Directories inspected from the requested path towards the filesystem root.
const MAXIMUM_PARENT_STEPS: usize = 64;
/// A Git pointer file holds one path; anything larger is not one.
const MAXIMUM_POINTER_BYTES: u64 = 8_192;
/// The native storage manifest, relative to the project state directory. It exists
/// from the first successful open onwards.
pub const STORAGE_MANIFEST: &str = "data/CURRENT";
const GIT_ENTRY: &str = ".git";
/// Directory of a repository that holds one registration per linked worktree.
const WORKTREE_REGISTRATIONS: &str = "worktrees";

/// The project a path belongs to, decided by reading existing files only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectLocation {
    /// The nearest project directory owns native storage.
    Initialized(PathBuf),
    /// The nearest project directory holds configuration but no native storage yet.
    Configured(PathBuf),
    /// The path is in a linked Git worktree whose main checkout owns native storage.
    LinkedWorktree(LinkedWorktree),
    /// The path is in a linked Git worktree, recognised by its Git registration, and
    /// neither that worktree nor its main checkout owns native storage.
    UnindexedWorktree {
        /// Directory that holds configuration without storage, such as a tracked one.
        configured: Option<PathBuf>,
    },
    /// No project directory exists at or above the path.
    NotInitialized,
}

/// A linked worktree that has no index of its own, paired with the indexed checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedWorktree {
    /// Indexed project directory in the main checkout.
    pub project: PathBuf,
    /// The same project directory in the linked worktree.
    pub worktree: PathBuf,
}

/// A path could not be resolved to a project location.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProjectLocationError {
    /// The requested path does not name an existing directory or file.
    #[error("project path must be an existing directory")]
    PathUnavailable,
    /// Existing project state cannot be used safely.
    #[error(transparent)]
    State(#[from] NameMigrationError),
}

/// Kind of project state present directly inside one directory.
enum Marker {
    Storage,
    Configuration,
}

/// Resolve `path` to the nearest project at or above it.
///
/// A linked worktree without its own storage resolves to the main checkout before
/// the walk can reach an unrelated parent, because a worktree may be stored inside
/// the checkout it belongs to. Without an index in the main checkout, the path stays
/// identified as a linked worktree, unless a directory above both is indexed.
/// # Errors
/// Rejects an unavailable path and legacy, conflicting or unsafe project state.
pub fn locate_project(path: &Path) -> Result<ProjectLocation, ProjectLocationError> {
    let start = project_candidate(path)?;
    let mut configured = None;
    let mut in_worktree = false;
    for directory in start.ancestors().take(MAXIMUM_PARENT_STEPS) {
        if configured.is_none() {
            match walk_marker(&start, directory)? {
                Some(Marker::Storage) => {
                    return Ok(ProjectLocation::Initialized(directory.to_path_buf()));
                }
                Some(Marker::Configuration) => configured = Some(directory.to_path_buf()),
                None => {}
            }
        }
        match worktree_top(&start, directory)? {
            WorktreeTop::Linked(linked) => return Ok(ProjectLocation::LinkedWorktree(linked)),
            WorktreeTop::Unindexed => in_worktree = true,
            WorktreeTop::Absent => {}
        }
        if configured.is_some() && fs::symlink_metadata(directory.join(GIT_ENTRY)).is_ok() {
            break;
        }
    }
    Ok(if in_worktree {
        ProjectLocation::UnindexedWorktree { configured }
    } else {
        configured.map_or(ProjectLocation::NotInitialized, ProjectLocation::Configured)
    })
}

/// Pair an explicitly named worktree directory with an indexed project directory.
///
/// Returns `None` unless both directories belong to the same repository, `worktree`
/// is inside one of its registered linked worktrees, and the two directories have
/// the same position below their checkout. Both paths are resolved first, so a
/// symbolic link to a registered worktree names that worktree.
#[must_use]
pub fn linked_worktree_of(project: &Path, worktree: &Path) -> Option<LinkedWorktree> {
    let worktree = project_candidate(worktree).ok()?;
    let (top, registration) = worktree
        .ancestors()
        .take(MAXIMUM_PARENT_STEPS)
        .find_map(|directory| Some((directory, Registration::of(directory)?)))?;
    let main = registration.main_checkout()?;
    let canonical_project = project.canonicalize().ok()?;
    if !is_checked_out_by(&canonical_project, main) {
        return None;
    }
    let relative = canonical_project.strip_prefix(main).ok()?;
    let counterpart = top.join(relative).canonicalize().ok()?;
    (worktree.starts_with(&counterpart) && counterpart.starts_with(top)).then(|| LinkedWorktree {
        project: project.to_path_buf(),
        worktree: counterpart,
    })
}

/// Whether `path` is inside a registered linked worktree that lies below `root`.
#[must_use]
pub fn is_in_linked_worktree(path: &Path, root: &Path) -> bool {
    project_candidate(path).is_ok_and(|start| {
        start
            .ancestors()
            .take(MAXIMUM_PARENT_STEPS)
            .take_while(|directory| *directory != root)
            .any(|directory| Registration::of(directory).is_some())
    })
}

/// Whether `root` itself owns native storage; a parent's storage does not count.
/// # Errors
/// Rejects legacy, conflicting or unsafe project state.
pub fn has_project_storage(root: &Path) -> Result<bool, NameMigrationError> {
    Ok(matches!(marker(root)?, Some(Marker::Storage)))
}

/// Canonical directory named by `path`, or the directory containing that file.
fn project_candidate(path: &Path) -> Result<PathBuf, ProjectLocationError> {
    let canonical = fs::canonicalize(path).map_err(|_| ProjectLocationError::PathUnavailable)?;
    if canonical.is_dir() {
        return Ok(canonical);
    }
    canonical
        .parent()
        .map(Path::to_path_buf)
        .ok_or(ProjectLocationError::PathUnavailable)
}

fn marker(directory: &Path) -> Result<Option<Marker>, NameMigrationError> {
    let state = project_state_directory(directory)?;
    if !fs::symlink_metadata(&state).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(None);
    }
    Ok(Some(
        if fs::symlink_metadata(state.join(STORAGE_MANIFEST))
            .is_ok_and(|metadata| metadata.is_file())
        {
            Marker::Storage
        } else {
            Marker::Configuration
        },
    ))
}

/// Marker of a directory the caller did not name. User-level state, such as
/// downloaded models in the home directory, uses the same names as project state, so
/// an unusable directory there only matters when it holds a project's storage.
fn parent_marker(directory: &Path) -> Result<Option<Marker>, NameMigrationError> {
    marker(directory).or_else(|error| {
        let holds_storage = [CANONICAL, LEGACY].into_iter().any(|state| {
            fs::metadata(directory.join(state).join(STORAGE_MANIFEST))
                .is_ok_and(|metadata| metadata.is_file())
        });
        if holds_storage { Err(error) } else { Ok(None) }
    })
}

/// Project state inside `directory`; above the starting directory the walk uses
/// the parent rules of [`parent_marker`].
fn walk_marker(start: &Path, directory: &Path) -> Result<Option<Marker>, NameMigrationError> {
    if directory == start {
        marker(directory)
    } else {
        parent_marker(directory)
    }
}

/// How one directory of the upward walk relates to a registered linked worktree.
enum WorktreeTop {
    /// The directory is not the top of a registered linked worktree.
    Absent,
    /// A registered linked worktree for which no indexed counterpart was found.
    Unindexed,
    /// A linked worktree answered from its main checkout's index.
    Linked(LinkedWorktree),
}

/// Whether `directory` is the top of a registered linked worktree, and whether a
/// main checkout holds an indexed counterpart of `start`.
fn worktree_top(start: &Path, directory: &Path) -> Result<WorktreeTop, NameMigrationError> {
    let Some(registration) = Registration::of(directory) else {
        return Ok(WorktreeTop::Absent);
    };
    let linked = registration
        .main_checkout()
        .map(|main| indexed_counterpart(start, directory, main))
        .transpose()?
        .flatten();
    Ok(linked.map_or(WorktreeTop::Unindexed, WorktreeTop::Linked))
}

/// Find the indexed directory of `main` that corresponds to `start` or a parent of it.
fn indexed_counterpart(
    start: &Path,
    top: &Path,
    main: &Path,
) -> Result<Option<LinkedWorktree>, NameMigrationError> {
    let Ok(relative) = start.strip_prefix(top) else {
        return Ok(None);
    };
    for (worktree, relative) in start.ancestors().zip(relative.ancestors()) {
        let expected = main.join(relative);
        // A symbolic link or a missing directory is not the same project directory.
        // Joining an empty path adds a trailing slash, so keep the canonical spelling.
        let Some(project) = fs::canonicalize(&expected)
            .ok()
            .filter(|project| *project == expected && is_checked_out_by(project, main))
        else {
            continue;
        };
        if matches!(marker(&project)?, Some(Marker::Storage)) {
            return Ok(Some(LinkedWorktree {
                project,
                worktree: worktree.to_path_buf(),
            }));
        }
    }
    Ok(None)
}

/// Whether `directory` belongs to the repository checked out at `main`. A submodule or
/// another repository below it has its own `.git` entry and its own index.
fn is_checked_out_by(directory: &Path, main: &Path) -> bool {
    directory.starts_with(main)
        && directory
            .ancestors()
            .take_while(|ancestor| *ancestor != main)
            .all(|ancestor| fs::symlink_metadata(ancestor.join(GIT_ENTRY)).is_err())
}

/// Git's own record that a directory is the top of a linked worktree.
struct Registration {
    /// Repository directory shared by the main checkout and every linked worktree.
    common_directory: PathBuf,
}

impl Registration {
    /// Read the registration of the linked worktree whose top directory is `directory`.
    ///
    /// This reads the pointer files that Git documents in `gitrepository-layout`, which
    /// decide `git rev-parse --git-dir` and `--git-common-dir`. Starting no process keeps
    /// the lookup independent of an inherited `GIT_DIR`. Git registers a worktree as
    /// `<common directory>/worktrees/<name>`, and that entry points back at the
    /// worktree, so a copied or forged pointer cannot claim another repository.
    fn of(directory: &Path) -> Option<Self> {
        let pointer = directory.join(GIT_ENTRY);
        let content = read_pointer(&pointer)?;
        let git_directory =
            fs::canonicalize(directory.join(content.strip_prefix("gitdir: ")?)).ok()?;
        let common = read_pointer(&git_directory.join("commondir"))?;
        let common_directory = fs::canonicalize(git_directory.join(common)).ok()?;
        if git_directory.parent()? != common_directory.join(WORKTREE_REGISTRATIONS) {
            return None;
        }
        let registered = git_directory.join(read_pointer(&git_directory.join("gitdir"))?);
        (fs::canonicalize(registered).ok()? == fs::canonicalize(&pointer).ok()?)
            .then_some(Self { common_directory })
    }

    /// The checkout that owns the repository directory. A bare repository or a separate
    /// Git directory has no checkout next to it.
    fn main_checkout(&self) -> Option<&Path> {
        (self.common_directory.file_name()? == GIT_ENTRY)
            .then(|| self.common_directory.parent())
            .flatten()
    }
}

/// Read one Git pointer file. Anything but a regular file of the expected size is not
/// one, and is rejected rather than shortened.
fn read_pointer(path: &Path) -> Option<String> {
    let mut content = String::new();
    open_regular(path)?
        .take(MAXIMUM_POINTER_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if u64::try_from(content.len()).ok()? > MAXIMUM_POINTER_BYTES {
        return None;
    }
    content.truncate(content.trim_end_matches(['\n', '\r']).len());
    (!content.is_empty()).then_some(content)
}

/// Open a regular file only. The checks use the opened file where the platform allows,
/// and opening never waits for the other end of a pipe.
fn open_regular(path: &Path) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = options.open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

#[cfg(test)]
mod tests {
    use super::{
        LinkedWorktree, ProjectLocation, ProjectLocationError, is_in_linked_worktree,
        linked_worktree_of, locate_project,
    };
    use std::{
        error::Error,
        fs,
        path::{Path, PathBuf},
        process::Command,
    };

    type TestResult = Result<(), Box<dyn Error>>;

    const UNINDEXED: ProjectLocation = ProjectLocation::UnindexedWorktree { configured: None };

    fn git(directory: &Path, arguments: &[&str]) -> TestResult {
        let status = Command::new("git")
            .arg("-C")
            .arg(directory)
            .args([
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(arguments)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()?;
        assert!(status.success(), "git {arguments:?}");
        Ok(())
    }

    fn repository(directory: &Path) -> TestResult {
        fs::create_dir_all(directory.join("sub"))?;
        fs::write(directory.join("sub/file.txt"), "text\n")?;
        git(directory, &["init", "--quiet"])?;
        git(directory, &["add", "."])?;
        git(directory, &["commit", "--quiet", "-m", "fixture"])
    }

    fn store(directory: &Path) -> TestResult {
        fs::create_dir_all(directory.join(".codevetra/data"))?;
        fs::write(
            directory.join(".codevetra/data/CURRENT"),
            "MANIFEST-000001\n",
        )?;
        Ok(())
    }

    fn add_worktree(main: &Path, worktree: &Path) -> TestResult {
        let path = worktree.to_str().ok_or("worktree path")?;
        git(
            main,
            &["worktree", "add", "--quiet", "--detach", path, "HEAD"],
        )
    }

    /// Locate `path` without the configuration above `root`. The temporary directory can
    /// be below a home directory, which holds user-level state under the same name.
    fn locate_below(root: &Path, path: &Path) -> Result<ProjectLocation, ProjectLocationError> {
        let in_fixture = |directory: &PathBuf| directory.starts_with(root);
        Ok(match locate_project(path)? {
            ProjectLocation::Configured(directory) if !in_fixture(&directory) => {
                ProjectLocation::NotInitialized
            }
            ProjectLocation::UnindexedWorktree { configured } => {
                ProjectLocation::UnindexedWorktree {
                    configured: configured.filter(in_fixture),
                }
            }
            location => location,
        })
    }

    #[test]
    fn the_nearest_project_directory_wins_over_its_parents() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        fs::create_dir_all(root.join("outer/inner/deep"))?;
        assert_eq!(
            locate_below(&root, &root.join("outer/inner/deep"))?,
            ProjectLocation::NotInitialized
        );
        store(&root.join("outer"))?;
        assert_eq!(
            locate_project(&root.join("outer/inner/deep"))?,
            ProjectLocation::Initialized(root.join("outer"))
        );
        fs::create_dir(root.join("outer/inner/.codevetra"))?;
        assert_eq!(
            locate_project(&root.join("outer/inner/deep"))?,
            ProjectLocation::Configured(root.join("outer/inner"))
        );
        Ok(())
    }

    #[test]
    fn user_level_state_above_a_project_is_not_a_project() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let project = root.join("home/project");
        fs::create_dir_all(&project)?;
        for state in [".cartograph/models", ".codevetra/models"] {
            fs::create_dir_all(root.join("home").join(state))?;
            assert!(!matches!(
                locate_project(&project)?,
                ProjectLocation::Initialized(_)
            ));
        }
        // A legacy project still needs its migration before anything can use it.
        fs::create_dir_all(project.join(".cartograph"))?;
        assert!(locate_project(&project).is_err());
        Ok(())
    }

    #[test]
    fn a_linked_worktree_resolves_to_the_indexed_main_checkout() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let main = root.join("main");
        repository(&main)?;
        let beside = root.join("beside");
        let inside = main.join("worktrees/inside");
        add_worktree(&main, &beside)?;
        add_worktree(&main, &inside)?;
        assert_eq!(locate_below(&root, &beside)?, UNINDEXED);
        store(&main)?;
        for worktree in [&beside, &inside] {
            for path in [worktree.clone(), worktree.join("sub")] {
                let ProjectLocation::LinkedWorktree(linked) = locate_project(&path)? else {
                    return Err("linked worktree expected".into());
                };
                // Comparing paths would ignore a trailing slash that clients see.
                assert_eq!(linked.project.as_os_str(), main.as_os_str());
                assert_eq!(linked.worktree.as_os_str(), worktree.as_os_str());
            }
        }
        // Tracked configuration does not turn a worktree into an indexed project.
        fs::create_dir(beside.join(".codevetra"))?;
        assert!(matches!(
            locate_project(&beside)?,
            ProjectLocation::LinkedWorktree(_)
        ));
        store(&beside)?;
        assert_eq!(
            locate_project(&beside)?,
            ProjectLocation::Initialized(beside)
        );
        Ok(())
    }

    #[test]
    fn a_project_below_the_checkout_keeps_its_position_in_the_worktree() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let main = root.join("main");
        repository(&main)?;
        let worktree = root.join("linked");
        add_worktree(&main, &worktree)?;
        store(&main.join("sub"))?;
        let expected = LinkedWorktree {
            project: main.join("sub"),
            worktree: worktree.join("sub"),
        };
        assert_eq!(
            locate_project(&worktree.join("sub"))?,
            ProjectLocation::LinkedWorktree(expected.clone())
        );
        assert_eq!(locate_below(&root, &worktree)?, UNINDEXED);
        assert_eq!(
            linked_worktree_of(&main.join("sub"), &worktree.join("sub")),
            Some(expected)
        );
        Ok(())
    }

    #[test]
    fn only_a_registered_worktree_of_the_same_repository_can_be_paired() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, other) = (root.join("main"), root.join("other"));
        repository(&main)?;
        repository(&other)?;
        store(&main)?;
        let (own, foreign) = (root.join("own"), root.join("foreign"));
        add_worktree(&main, &own)?;
        add_worktree(&other, &foreign)?;
        assert!(linked_worktree_of(&main, &own).is_some());
        assert_eq!(linked_worktree_of(&main, &foreign), None);
        assert_eq!(linked_worktree_of(&main, &main), None);
        assert_eq!(linked_worktree_of(&main, &root), None);
        // A copied pointer is not registered for the directory that holds it.
        let forged = root.join("forged");
        fs::create_dir(&forged)?;
        fs::copy(own.join(".git"), forged.join(".git"))?;
        assert_eq!(linked_worktree_of(&main, &forged), None);
        assert_eq!(
            locate_below(&root, &forged)?,
            ProjectLocation::NotInitialized
        );
        Ok(())
    }

    #[test]
    fn a_worktree_without_a_shared_index_is_recognised_by_its_registration() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let main = root.join("group/main");
        repository(&main)?;
        let worktree = root.join("group/linked");
        add_worktree(&main, &worktree)?;
        assert_eq!(locate_below(&root, &main)?, ProjectLocation::NotInitialized);
        for path in [worktree.clone(), worktree.join("sub")] {
            assert_eq!(locate_below(&root, &path)?, UNINDEXED);
        }
        // Tracked configuration does not hide that the directory is a linked worktree.
        fs::create_dir(worktree.join(".codevetra"))?;
        assert_eq!(
            locate_project(&worktree.join("sub"))?,
            ProjectLocation::UnindexedWorktree {
                configured: Some(worktree.clone())
            }
        );
        // An index of a directory above both checkouts also covers the worktree.
        fs::remove_dir(worktree.join(".codevetra"))?;
        store(&root.join("group"))?;
        assert_eq!(
            locate_project(&worktree)?,
            ProjectLocation::Initialized(root.join("group"))
        );
        assert!(is_in_linked_worktree(
            &worktree.join("sub"),
            &root.join("group")
        ));
        assert!(!is_in_linked_worktree(&main, &root.join("group")));
        Ok(())
    }

    #[test]
    fn a_worktree_of_a_bare_repository_has_no_main_checkout() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (source, bare) = (root.join("source"), root.join("project.git"));
        repository(&source)?;
        let (from, to) = (source.to_str(), bare.to_str());
        git(
            &root,
            &[
                "clone",
                "--quiet",
                "--bare",
                from.ok_or("source")?,
                to.ok_or("bare")?,
            ],
        )?;
        let worktree = root.join("linked");
        add_worktree(&bare, &worktree)?;
        assert_eq!(locate_below(&root, &worktree)?, UNINDEXED);
        store(&worktree)?;
        assert_eq!(
            locate_project(&worktree)?,
            ProjectLocation::Initialized(worktree)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn another_spelling_of_a_registered_worktree_names_that_worktree() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, worktree) = (root.join("main"), root.join("linked"));
        repository(&main)?;
        add_worktree(&main, &worktree)?;
        store(&main)?;
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&worktree, &alias)?;
        let expected = LinkedWorktree {
            project: main.clone(),
            worktree: worktree.clone(),
        };
        for spelling in [alias, worktree.join("sub/.."), main.join("../linked")] {
            assert_eq!(
                linked_worktree_of(&main, &spelling).as_ref(),
                Some(&expected)
            );
            assert_eq!(
                locate_project(&spelling)?,
                ProjectLocation::LinkedWorktree(expected.clone())
            );
        }
        // The same steps out of the worktree name a directory that is not registered.
        assert_eq!(linked_worktree_of(&main, &worktree.join("..")), None);
        Ok(())
    }

    /// The registration directory of the only linked worktree of `main`.
    fn registration_directory(main: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let mut entries = fs::read_dir(main.join(".git/worktrees"))?;
        Ok(entries.next().ok_or("worktree registration")??.path())
    }

    #[test]
    fn a_registration_outside_the_repository_is_rejected() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let main = root.join("main");
        repository(&main)?;
        store(&main)?;
        let (claimed, registration) = (root.join("claimed"), root.join("registration"));
        fs::create_dir(&claimed)?;
        fs::create_dir(&registration)?;
        // Every pointer agrees, but Git never registered this worktree in the repository.
        fs::write(
            claimed.join(".git"),
            format!("gitdir: {}\n", registration.display()),
        )?;
        fs::write(
            registration.join("gitdir"),
            format!("{}\n", claimed.join(".git").display()),
        )?;
        fs::write(
            registration.join("commondir"),
            format!("{}\n", main.join(".git").display()),
        )?;
        assert_eq!(linked_worktree_of(&main, &claimed), None);
        assert_eq!(
            locate_below(&root, &claimed)?,
            ProjectLocation::NotInitialized
        );
        Ok(())
    }

    #[test]
    fn a_malformed_pointer_file_is_not_a_registration() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, worktree) = (root.join("main"), root.join("linked"));
        repository(&main)?;
        add_worktree(&main, &worktree)?;
        store(&main)?;
        let pointer = worktree.join(".git");
        let valid = fs::read_to_string(&pointer)?;
        let oversized = format!("{valid}{}", "\n".repeat(8_192));
        for content in ["", "gitdir: ", "worktree: elsewhere\n", oversized.as_str()] {
            fs::write(&pointer, content)?;
            assert_eq!(
                linked_worktree_of(&main, &worktree),
                None,
                "{}",
                content.len()
            );
        }
        fs::write(&pointer, valid)?;
        assert!(linked_worktree_of(&main, &worktree).is_some());
        fs::write(registration_directory(&main)?.join("gitdir"), "elsewhere\n")?;
        assert_eq!(linked_worktree_of(&main, &worktree), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_a_pointer_file_never_blocks_the_lookup() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, worktree) = (root.join("main"), root.join("linked"));
        repository(&main)?;
        add_worktree(&main, &worktree)?;
        store(&main)?;
        let pointer = registration_directory(&main)?.join("commondir");
        fs::remove_file(&pointer)?;
        assert!(Command::new("mkfifo").arg(&pointer).status()?.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(linked_worktree_of(&main, &worktree)));
        assert_eq!(
            receiver.recv_timeout(std::time::Duration::from_secs(10))?,
            None
        );
        Ok(())
    }

    #[test]
    fn a_repository_inside_the_checkout_keeps_its_own_index() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, worktree) = (root.join("main"), root.join("linked"));
        repository(&main)?;
        add_worktree(&main, &worktree)?;
        let nested = main.join("nested");
        repository(&nested)?;
        store(&nested)?;
        fs::create_dir(worktree.join("nested"))?;
        assert_eq!(linked_worktree_of(&nested, &worktree.join("nested")), None);
        assert_eq!(locate_below(&root, &worktree.join("nested"))?, UNINDEXED);
        Ok(())
    }

    #[test]
    fn a_submodule_is_not_a_linked_worktree() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let (main, library) = (root.join("main"), root.join("library"));
        repository(&main)?;
        repository(&library)?;
        let source = library.to_str().ok_or("library path")?;
        git(&main, &["submodule", "--quiet", "add", source, "vendored"])?;
        store(&main)?;
        assert!(main.join("vendored/.git").is_file());
        assert_eq!(
            locate_project(&main.join("vendored"))?,
            ProjectLocation::Initialized(main)
        );
        Ok(())
    }
}
