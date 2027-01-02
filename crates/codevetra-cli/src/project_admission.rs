//! Choose the project of a command before anything can open or create its storage.
//!
//! A command that reads or maintains a project needs an index that exists. Only an
//! explicit initialization, index or watching host may create one. Every CLI entry
//! point passes through here.

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use codevetra_config::{
    LinkedWorktree, ProjectLocation, ProjectLocationError, is_in_linked_worktree, locate_project,
};
use codevetra_db::rocks::StoreCreation;
use codevetra_mcp::{ToolCall, ToolDefinition};
use serde_json::Value;

use crate::{
    Command, DatabaseCommand,
    error_codes::{EXIT_FAILURE, EXIT_NOT_INITIALIZED},
    mcp_handler::{self, ProjectNeed},
};

const OVERLAY_PATH: &str = mcp_handler::worktree_overlay::ARGUMENT;

const NOT_INITIALIZED: &str = "project is not initialized: no CodeVetra index exists at or above this path, and nothing was created. Ask the user first, then run `codevetra admin init -i` in the project root";
const WORKTREE_NOT_INITIALIZED: &str = "project is not initialized: this linked worktree and its main checkout have no CodeVetra index, and nothing was created. Ask the user first, then run `codevetra admin init -i` in the main checkout, which also answers for its worktrees, or run `codevetra index` here to give this worktree its own index";
const WORKTREE_IS_READ_ONLY: &str = "this linked worktree has no index of its own and reads the index of its main checkout. Run commands that change project state in the main checkout";
const WORKTREE_WITHOUT_OVERLAY: &str = "codevetra: this linked worktree has no index of its own; the answer comes from the main checkout's index and does not include changes in this worktree";

/// A command stopped before it could open storage.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) message: String,
    pub(super) exit_code: u8,
}

impl Refusal {
    pub(super) fn failure(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: EXIT_FAILURE,
        }
    }

    fn not_initialized(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            exit_code: EXIT_NOT_INITIALIZED,
        }
    }

    /// Tell the user why the command stopped, and choose the process exit status.
    pub(super) fn report(self) -> ExitCode {
        eprintln!("codevetra: {}", self.message);
        ExitCode::from(self.exit_code)
    }
}

/// Inspect project markers and Git pointer files off the async workers, and wait until
/// that work has ended. Each file it reads is small, and is checked to be a file first.
pub(super) async fn inspect<T: Send + 'static>(
    decide: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(decide)
        .await
        .map_err(|_| Refusal::failure("project location could not be inspected"))?
}

/// What a command needs from the project that owns its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Reads the index, so the project must already have one.
    Read,
    /// Reports on the path itself, including that it has no index.
    Report,
    /// Changes or maintains an index, so the project must already have one.
    Change,
    /// Prepares the project directory itself without opening an index.
    Configure,
    /// Starts a watcher, which creates an index unless a linked worktree shares one.
    Watch,
}

/// How an admitted command reaches its evidence.
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    /// Use the path exactly as the caller spelled it.
    Requested,
    /// Use the initialized project above the requested directory.
    Project(PathBuf),
    /// Read the main checkout's index for a linked worktree.
    Worktree(LinkedWorktree),
}

fn admission(path: &Path, access: Access) -> Result<Admission, Refusal> {
    let located = if access == Access::Watch {
        locate_host(path)
    } else {
        locate_project(path)
    };
    let location = match located {
        Ok(location) => location,
        // The command reports an unusable path itself and cannot create state there.
        Err(ProjectLocationError::PathUnavailable) => return Ok(Admission::Requested),
        Err(error @ ProjectLocationError::State(_)) => {
            return Err(Refusal::failure(error.to_string()));
        }
    };
    match (location, access) {
        (
            ProjectLocation::LinkedWorktree(_),
            Access::Change | Access::Configure | Access::Watch,
        ) => Err(Refusal::failure(WORKTREE_IS_READ_ONLY)),
        (ProjectLocation::LinkedWorktree(linked), Access::Read | Access::Report) => {
            Ok(Admission::Worktree(linked))
        }
        (
            ProjectLocation::Initialized(root),
            Access::Read | Access::Report | Access::Change | Access::Configure,
        ) => {
            // Keep the caller's spelling, which later messages quote, for the same directory.
            Ok(if path.canonicalize().is_ok_and(|path| path == root) {
                Admission::Requested
            } else {
                Admission::Project(root)
            })
        }
        (
            ProjectLocation::UnindexedWorktree { .. },
            Access::Read | Access::Change | Access::Watch,
        ) => Err(Refusal::not_initialized(WORKTREE_NOT_INITIALIZED)),
        (
            ProjectLocation::Configured(_) | ProjectLocation::NotInitialized,
            Access::Read | Access::Change,
        ) => Err(Refusal::not_initialized(NOT_INITIALIZED)),
        _ => Ok(Admission::Requested),
    }
}

/// Resolve the project of one generated tool command in place.
pub(super) fn admit_tool(
    definitions: &[ToolDefinition],
    call: &mut ToolCall,
    project_path: &mut PathBuf,
) -> Result<(), Refusal> {
    resolve_overlay_path(call)?;
    let Some(access) = tool_access(definitions, call) else {
        return Ok(());
    };
    match admission(project_path, access)? {
        Admission::Requested => {}
        Admission::Project(root) => *project_path = root,
        Admission::Worktree(linked) => {
            *project_path = linked.project;
            if !mcp_handler::worktree_overlay::accepts(definitions, call) {
                eprintln!("{WORKTREE_WITHOUT_OVERLAY}");
            } else if !call.arguments.contains_key(OVERLAY_PATH) {
                let worktree = utf8_path(&linked.worktree)?;
                call.arguments
                    .insert(OVERLAY_PATH.to_owned(), Value::String(worktree));
            }
        }
    }
    Ok(())
}

/// `None` marks the administrative actions that create state in the named directory.
fn tool_access(definitions: &[ToolDefinition], call: &ToolCall) -> Option<Access> {
    match ProjectNeed::of(definitions, call) {
        ProjectNeed::Read => Some(Access::Read),
        ProjectNeed::Change => Some(Access::Change),
        ProjectNeed::Create => None,
    }
}

/// The owner process has its own working directory, so send it an absolute path.
fn resolve_overlay_path(call: &mut ToolCall) -> Result<(), Refusal> {
    let Some(Value::String(path)) = call.arguments.get_mut(OVERLAY_PATH) else {
        return Ok(());
    };
    *path = absolute_overlay_path(Path::new(path.as_str()))?;
    Ok(())
}

fn absolute_overlay_path(path: &Path) -> Result<String, Refusal> {
    let absolute = path
        .canonicalize()
        .map_err(|_| Refusal::failure("--overlay-path must be an existing directory"))?;
    utf8_path(&absolute)
}

fn utf8_path(path: &Path) -> Result<String, Refusal> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Refusal::failure("linked worktree path is not valid UTF-8"))
}

/// Resolve the project of one static command in place.
pub(super) fn admit_command(command: &mut Command) -> Result<(), Refusal> {
    if let Command::Status {
        project_path,
        project_path_flag,
        overlay_path,
        ..
    } = command
    {
        let path = project_path_flag.as_mut().unwrap_or(project_path);
        return admit_status(path, overlay_path);
    }
    let Some((path, access)) = project_request(command) else {
        return Ok(());
    };
    match admission(path, access)? {
        Admission::Requested => {}
        Admission::Project(root) => *path = root,
        Admission::Worktree(linked) => {
            eprintln!("{WORKTREE_WITHOUT_OVERLAY}");
            *path = linked.project;
        }
    }
    Ok(())
}

fn admit_status(path: &mut PathBuf, overlay: &mut Option<PathBuf>) -> Result<(), Refusal> {
    if let Some(requested) = overlay {
        *requested = PathBuf::from(absolute_overlay_path(requested)?);
    }
    match admission(path, Access::Read)? {
        Admission::Requested => {}
        Admission::Project(root) => *path = root,
        Admission::Worktree(linked) => {
            *path = linked.project;
            overlay.get_or_insert(linked.worktree);
        }
    }
    Ok(())
}

/// The project path and access of a static command that uses an existing project.
/// Commands that initialize or configure a directory keep using exactly that directory.
fn project_request(command: &mut Command) -> Option<(&mut PathBuf, Access)> {
    match command {
        Command::EmbeddingStatus { project_path, .. } => {
            Some((project_path.selected_mut(), Access::Read))
        }
        Command::Find { project_path, .. }
        | Command::Context { project_path, .. }
        | Command::Files { project_path, .. }
        | Command::EntryPoints { project_path, .. }
        | Command::AtRange { project_path, .. }
        | Command::Graph { project_path, .. }
        | Command::Show { project_path, .. }
        | Command::Affected { project_path, .. }
        | Command::Review { project_path, .. }
        | Command::Similar { project_path, .. } => Some((project_path, Access::Read)),
        Command::Export {
            path, project_path, ..
        } => Some((project_path.as_mut().unwrap_or(path), Access::Read)),
        Command::Doctor {
            project_path, fix, ..
        } => Some((
            project_path.selected_mut(),
            if *fix {
                Access::Configure
            } else {
                Access::Report
            },
        )),
        Command::Db {
            command: DatabaseCommand::Usage(arguments),
        } => Some((&mut arguments.project_path, Access::Report)),
        Command::Db {
            command: DatabaseCommand::Prune(arguments),
        } => Some((&mut arguments.project_path, Access::Change)),
        Command::Embed { project_path, .. } => Some((project_path.selected_mut(), Access::Change)),
        Command::Watch { project_path, .. } => Some((project_path, Access::Watch)),
        Command::Service(arguments) => arguments
            .watched_project_mut()
            .map(|path| (path, Access::Watch)),
        _ => None,
    }
}

/// Project that an MCP host serves, and whether serving may create its index.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct HostProject {
    pub(super) root: PathBuf,
    /// Linked worktree that this process's own client works in.
    pub(super) worktree: Option<PathBuf>,
    pub(super) creation: StoreCreation,
}

/// Locate the directory that a long-running host or a hook starts in. They use exactly
/// that directory, so an index above a linked worktree does not make one there welcome.
fn locate_host(path: &Path) -> Result<ProjectLocation, ProjectLocationError> {
    Ok(match locate_project(path)? {
        ProjectLocation::Initialized(root) if is_in_linked_worktree(path, &root) => {
            ProjectLocation::UnindexedWorktree { configured: None }
        }
        location => location,
    })
}

/// Choose the project of `serve --mcp`. A linked worktree shares the owner and the index
/// of its main checkout, so neither storage nor a watcher is ever created for it.
/// A host that only reads needs an existing index, like every other reader.
pub(super) fn admit_host(path: PathBuf, reads_only: bool) -> Result<HostProject, Refusal> {
    let host = |root, worktree, creation| HostProject {
        root,
        worktree,
        creation,
    };
    if reads_only {
        return Ok(match admission(&path, Access::Read)? {
            Admission::Requested => host(path, None, StoreCreation::Never),
            Admission::Project(root) => host(root, None, StoreCreation::Never),
            Admission::Worktree(linked) => {
                host(linked.project, Some(linked.worktree), StoreCreation::Never)
            }
        });
    }
    match locate_host(&path) {
        Ok(ProjectLocation::LinkedWorktree(linked)) => Ok(host(
            linked.project,
            Some(linked.worktree),
            StoreCreation::Never,
        )),
        Ok(ProjectLocation::UnindexedWorktree { .. }) => {
            Err(Refusal::not_initialized(WORKTREE_NOT_INITIALIZED))
        }
        // Opening reports an unusable directory and creates missing storage in any other.
        _ => Ok(host(path, None, StoreCreation::IfMissing)),
    }
}

/// What `sync-if-dirty` does for the directory that a Git hook names.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SyncAdmission {
    Proceed,
    /// The worktree reads its main checkout's index, which that checkout keeps current.
    SharedIndex,
}

pub(super) fn admit_sync(path: &Path) -> Result<SyncAdmission, Refusal> {
    match locate_host(path) {
        Ok(ProjectLocation::LinkedWorktree(_)) => Ok(SyncAdmission::SharedIndex),
        Ok(ProjectLocation::UnindexedWorktree { .. }) => {
            Err(Refusal::not_initialized(WORKTREE_NOT_INITIALIZED))
        }
        _ => Ok(SyncAdmission::Proceed),
    }
}
