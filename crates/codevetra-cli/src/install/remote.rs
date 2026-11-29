//! A managed `OpenSSH` stdio launch. `OpenSSH` joins the remote argv for a login shell.
use std::path::Path;

use codevetra_config::ProjectPathMap;
use serde_json::Value;

use super::{
    InstallError, InstallRequest, InstallTarget, jsonc, path_text, read_optional_config,
    registration, wrapper_key,
};

const SSH_OPTIONS: [&str; 4] = ["-T", "-o", "BatchMode=yes", "--"];

#[derive(Clone)]
pub(crate) struct RemoteRegistration {
    host: String,
    project: String,
}

impl RemoteRegistration {
    pub(crate) fn new(
        host: &str,
        project: &Path,
        explicit: Option<&str>,
    ) -> Result<Self, InstallError> {
        if !valid_host(host) {
            return Err(InstallError::InvalidRemoteHost);
        }
        let server_path = if let Some(explicit) = explicit {
            if !ProjectPathMap::is_server_path(explicit) {
                return Err(InstallError::InvalidRemotePath);
            }
            explicit.to_owned()
        } else {
            let canonical = project
                .canonicalize()
                .map_err(|_| InstallError::ProjectRoot)?;
            let client = path_text(&canonical)?;
            #[cfg(windows)]
            let client = client.strip_prefix(r"\\?\").unwrap_or(client);
            ProjectPathMap::load(&canonical)
                .and_then(|map| map.to_server(client).map(std::borrow::Cow::into_owned))
                .map_err(|_| InstallError::InvalidRemotePath)?
        };
        if !ProjectPathMap::is_server_path(&server_path) {
            return Err(InstallError::InvalidRemotePath);
        }
        Ok(Self {
            host: host.to_owned(),
            project: server_path,
        })
    }

    pub(super) fn args(&self) -> Vec<String> {
        let mut args: Vec<_> = SSH_OPTIONS.iter().map(|word| (*word).to_owned()).collect();
        args.extend([
            self.host.clone(),
            "codevetra".into(),
            "serve".into(),
            "--mcp".into(),
            "--project-path".into(),
            shell_word(&self.project),
        ]);
        args
    }
}

fn valid_host(host: &str) -> bool {
    let valid_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    host.len() <= 255
        && host.split_once('@').map_or_else(
            || valid_part(host),
            |(user, name)| valid_part(user) && valid_part(name),
        )
}

fn shell_word(raw: &str) -> String {
    if plain_shell_word(raw) {
        return raw.to_owned();
    }
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Recognize exactly the shell-word encoding emitted above when carrying an existing
/// SSH suffix across destinations. An unrecognized shell expression stays operator-owned.
fn is_shell_word(raw: &str) -> bool {
    if let Some(quoted) = raw
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''))
    {
        return quoted.split("'\\''").all(|part| !part.contains('\''));
    }
    plain_shell_word(raw)
}

fn plain_shell_word(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.,:/@%+=-".contains(&byte))
}

/// Preserve local serve options as *literal* remote shell words. Already managed
/// SSH suffix words are already escaped. Never transfer an unknown wrapper.
pub(super) fn merge_args(
    command: &str,
    existing: &[&str],
    desired: &mut Vec<String>,
) -> Result<(), InstallError> {
    if is_ssh(command) {
        // A hand-written "ssh host codevetra serve ..." is also a project registration.
        // Option-bearing custom SSH wrappers retain their original semantics until explicitly removed.
        let tail = existing
            .strip_prefix(SSH_OPTIONS.as_slice())
            .unwrap_or(existing);
        let [host, "codevetra", "serve", server_args @ ..] = tail else {
            return Err(InstallError::RemoteWrapper);
        };
        if !valid_host(host) {
            return Err(InstallError::RemoteWrapper);
        }
        for arg in registration::extra_server_args(server_args) {
            if !is_shell_word(arg) {
                return Err(InstallError::RemoteWrapper);
            }
            desired.push(arg.to_owned());
        }
    } else if crate::host::is_codevetra_executable(command) {
        desired.extend(
            registration::extra_server_args(existing)
                .into_iter()
                .map(shell_word),
        );
    } else {
        return Err(InstallError::RemoteWrapper);
    }
    Ok(())
}

pub(crate) fn is_ssh(command: &str) -> bool {
    Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "ssh" | "ssh.exe"))
}

pub(super) fn json_command(entry: &Value) -> Option<&str> {
    let command = entry.get("command")?;
    command
        .as_str()
        .or_else(|| command.as_array()?.first()?.as_str())
}

/// Both JSON registration shapes retain the host's existing entry keys.
pub(super) fn merge_json(
    request: &InstallRequest,
    existing: &Value,
) -> Result<Value, InstallError> {
    let command = json_command(existing).ok_or(InstallError::RemoteWrapper)?;
    let packed = request.target == InstallTarget::Opencode;
    let old_args = if packed {
        existing["command"]
            .as_array()
            .and_then(|args| args.get(1..))
            .ok_or(InstallError::RemoteWrapper)?
    } else {
        existing
            .get("args")
            .map(|args| {
                args.as_array()
                    .map(Vec::as_slice)
                    .ok_or(InstallError::RemoteWrapper)
            })
            .transpose()?
            .unwrap_or_default()
    };
    let old_args = old_args
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .ok_or(InstallError::RemoteWrapper)?;
    let mut args = request.server_args()?;
    merge_args(command, &old_args, &mut args)?;
    let mut entry = existing
        .as_object()
        .cloned()
        .ok_or(InstallError::RemoteWrapper)?;
    if packed {
        args.insert(0, "ssh".to_owned());
        entry.insert("command".to_owned(), serde_json::json!(args));
    } else {
        entry.insert("command".to_owned(), Value::String("ssh".to_owned()));
        entry.insert("args".to_owned(), serde_json::json!(args));
    }
    Ok(Value::Object(entry))
}

impl InstallRequest {
    /// Inspect the actual registration. The MCP file is the source of truth
    /// even when this client has no local database or CodeVetra configuration.
    pub(super) fn registered_command(&self) -> Result<Option<String>, InstallError> {
        registered_command_at(
            self.target,
            self.location,
            &self.project_root,
            &self.config_location()?.path,
        )
    }
}

fn registered_command_at(
    target: InstallTarget,
    location: super::InstallLocation,
    project: &Path,
    path: &Path,
) -> Result<Option<String>, InstallError> {
    let Some(text) = read_optional_config(path)? else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    if target == InstallTarget::Codex {
        let doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| InstallError::InvalidConfig)?;
        let Some(servers) = doc.get("mcp_servers") else {
            return Ok(None);
        };
        let servers = servers.as_table_like().ok_or(InstallError::InvalidConfig)?;
        let entry = managed_entry(servers.get("codevetra"), servers.get("cartograph"))?;
        return entry
            .map(|entry| {
                entry
                    .get("command")
                    .and_then(toml_edit::Item::as_str)
                    .map(str::to_owned)
                    .ok_or(InstallError::InvalidConfig)
            })
            .transpose();
    }
    let doc = jsonc::parse(&text).ok_or(InstallError::InvalidConfig)?;
    let mut root = doc.as_object().ok_or(InstallError::InvalidConfig)?;
    if target == InstallTarget::Claude && location == super::InstallLocation::Local {
        let Some(projects) = root.get("projects") else {
            return Ok(None);
        };
        let projects = projects.as_object().ok_or(InstallError::InvalidConfig)?;
        let Some(project) = projects.get(path_text(project)?) else {
            return Ok(None);
        };
        root = project.as_object().ok_or(InstallError::InvalidConfig)?;
    }
    let Some(servers) = root.get(wrapper_key(target)) else {
        return Ok(None);
    };
    let servers = servers.as_object().ok_or(InstallError::InvalidConfig)?;
    let entry = managed_entry(servers.get("codevetra"), servers.get("cartograph"))?;
    entry
        .map(|entry| {
            json_command(entry)
                .map(str::to_owned)
                .ok_or(InstallError::InvalidConfig)
        })
        .transpose()
}

fn managed_entry<'a, T>(
    current: Option<&'a T>,
    legacy: Option<&'a T>,
) -> Result<Option<&'a T>, InstallError> {
    if current.is_some() && legacy.is_some() {
        return Err(InstallError::NameConflict);
    }
    Ok(current.or(legacy))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectRegistrations {
    Local,
    SshOnly,
    HomeUnavailable { local: bool },
}

/// A client with exclusively SSH project registrations has no local graph to reconcile.
/// Global registrations can serve other checkouts and do not override this project selection.
pub(crate) fn project_registrations(project: &Path) -> Result<ProjectRegistrations, InstallError> {
    let project = super::canonical_directory(project, InstallError::ProjectRoot)?;
    let home = crate::host::host_home();
    inspect_project_registrations(&project, home.as_deref())
}

fn inspect_project_registrations(
    project: &Path,
    home: Option<&Path>,
) -> Result<ProjectRegistrations, InstallError> {
    let mut remote = false;
    let mut unavailable = None;
    for target in InstallTarget::ALL
        .into_iter()
        .filter(|target| target.supports(super::InstallLocation::Local))
    {
        let command = super::local_config_location(target, project, home).and_then(|location| {
            location.map_or(Ok(None), |location| {
                registered_command_at(
                    target,
                    super::InstallLocation::Local,
                    project,
                    &location.path,
                )
            })
        });
        match command {
            Ok(Some(command)) if is_ssh(&command) => remote = true,
            Ok(Some(_)) => {
                return Ok(if home.is_some() {
                    ProjectRegistrations::Local
                } else {
                    ProjectRegistrations::HomeUnavailable { local: true }
                });
            }
            Ok(None) => {}
            Err(InstallError::HostHome) if home.is_none() => {}
            Err(error) => unavailable = Some(error),
        }
    }
    if let Some(error) = unavailable {
        return Err(error);
    }
    Ok(match (home, remote) {
        (None, _) => ProjectRegistrations::HomeUnavailable { local: false },
        (Some(_), true) => ProjectRegistrations::SshOnly,
        (Some(_), false) => ProjectRegistrations::Local,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, fs};

    #[test]
    fn upgrade_selects_only_local_registrations_for_client_reconciliation()
    -> Result<(), Box<dyn Error>> {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let inspect = || inspect_project_registrations(project.path(), Some(home.path()));
        fs::create_dir(project.path().join(".cursor"))?;
        fs::write(
            project.path().join(".cursor/mcp.json"),
            r#"{"mcpServers":{"codevetra":{"command":"ssh","args":["example","codevetra","serve","--mcp"]}}}"#,
        )?;
        assert_eq!(inspect()?, ProjectRegistrations::SshOnly);
        assert_eq!(
            inspect_project_registrations(project.path(), None)?,
            ProjectRegistrations::HomeUnavailable { local: false }
        );
        fs::write(
            project.path().join("opencode.json"),
            r#"{"mcp":{"codevetra":{"command":["codevetra","serve","--mcp"]}}}"#,
        )?;
        assert_eq!(inspect()?, ProjectRegistrations::Local);
        assert_eq!(
            inspect_project_registrations(project.path(), None)?,
            ProjectRegistrations::HomeUnavailable { local: true }
        );
        fs::write(project.path().join("opencode.json"), "{")?;
        assert!(matches!(inspect(), Err(InstallError::InvalidConfig)));
        assert!(matches!(
            inspect_project_registrations(project.path(), None),
            Err(InstallError::InvalidConfig)
        ));
        fs::write(
            project.path().join("opencode.json"),
            r#"{"mcp":{"codevetra":{"command":42}}}"#,
        )?;
        assert!(matches!(inspect(), Err(InstallError::InvalidConfig)));
        Ok(())
    }

    #[test]
    fn retargeting_ssh_preserves_literal_server_options_and_rejects_custom_wrappers()
    -> Result<(), InstallError> {
        let mut args = Vec::new();
        merge_args(
            "ssh",
            &[
                "index-server",
                "codevetra",
                "serve",
                "--project-path",
                "/srv/app",
                "--profile",
                "read-only",
                "--no-write-tools",
            ],
            &mut args,
        )?;
        assert_eq!(args, ["--profile", "read-only", "--no-write-tools"]);
        assert!(merge_args("custom-wrapper", &["--", "codevetra", "serve"], &mut args).is_err());
        assert!(
            merge_args(
                "ssh",
                &["-F", "custom", "index-server", "codevetra", "serve"],
                &mut args
            )
            .is_err()
        );
        for literal in ["two words", "a'b", "a&b", "line\nbreak"] {
            assert!(is_shell_word(&shell_word(literal)));
        }
        Ok(())
    }
}
