//! Atomic, bounded, user-owned registrations, including legacy `LaunchAgents`.
use std::{
    fs::{self, File},
    io::{ErrorKind, Read as _, Write as _},
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

use rustix::fs::{CWD, Mode, OFlags, openat};
use serde::{Deserialize, Serialize};

use super::{Configure, IdleExit, WatcherRegistration};

const MAX_BYTES: u64 = 16 * 1024;
const MAX_LIST_ENTRIES: usize = 4096;
const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>";
const PREFIX: &str = "com.adder-factory.codevetra.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    Launchd,
    Systemd,
}

impl Backend {
    pub(super) const fn local() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Launchd => "launchd",
            Self::Systemd => "systemd_user",
        }
    }

    pub(super) fn directory(self) -> Result<PathBuf, String> {
        let home = crate::host::host_home().ok_or("service home is unavailable")?;
        Ok(match self {
            Self::Launchd => home.join("Library/Application Support/CodeVetra/Watchers"),
            Self::Systemd => std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user"),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    project: PathBuf,
    executable: PathBuf,
    idle_seconds: u64,
    mount: Option<PathBuf>,
}

pub(super) struct Registration {
    pub(super) backend: Backend,
    pub(super) root: PathBuf,
    pub(super) label: String,
    pub(super) path: PathBuf,
    destination: PathBuf,
    removing: Option<String>,
    hash: String,
    settings: Settings,
    previous: Option<String>,
    legacy: bool,
    pub(super) resume_pending: bool,
}

impl Registration {
    pub(super) fn inspect(root: &Path, executable: Option<&Path>) -> Result<Self, String> {
        let root = root
            .canonicalize()
            .map_err(|_| "service project is unavailable")?;
        if !root.is_dir() {
            return Err("service project must be a directory".to_owned());
        }
        let executable = match executable {
            Some(path) => path.to_path_buf(),
            None => std::env::current_exe().map_err(|_| "service executable is unavailable")?,
        };
        let selected = crate::install::registration_executable(&executable)
            .ok_or("service executable is unavailable")?;
        let backend = Backend::local();
        let legacy = if backend == Backend::Launchd {
            Some(
                crate::host::host_home()
                    .ok_or("watcher home is unavailable")?
                    .join("Library/LaunchAgents"),
            )
        } else {
            None
        };
        Self::locate(
            root,
            PathBuf::from(selected),
            backend,
            &backend.directory()?,
            legacy.as_deref(),
        )
    }

    fn locate(
        root: PathBuf,
        executable: PathBuf,
        backend: Backend,
        directory: &Path,
        legacy: Option<&Path>,
    ) -> Result<Self, String> {
        let current = Self::at(root.clone(), executable.clone(), backend, directory)?;
        if let Some(legacy) = legacy {
            let legacy_name = format!(
                "{}.plist",
                current.label.replace(".codevetra.", ".cartograph.")
            );
            if legacy
                .join(legacy_name)
                .try_exists()
                .map_err(|_| foreign())?
            {
                return Err("legacy Cartograph watcher exists; remove it with its original executable first".to_owned());
            }
            let mut old = Self::at(root, executable, backend, legacy)?;
            if old.installed() || old.removal_pending() {
                if current.installed() || current.removal_pending() || !old.legacy {
                    return Err(foreign());
                }
                old.destination = current.path;
                old.resume_pending = current.resume_pending;
                return Ok(old);
            }
        }
        Ok(current)
    }

    pub(super) fn at(
        root: PathBuf,
        executable: PathBuf,
        backend: Backend,
        directory: &Path,
    ) -> Result<Self, String> {
        path_text(&root)?;
        let hash = blake3::hash(root.as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string();
        let label = format!("{PREFIX}{}", &hash[..32]);
        let extension = match backend {
            Backend::Launchd => "plist",
            Backend::Systemd => "service",
        };
        let path = directory.join(format!("{label}.{extension}"));
        let previous = read_owned(&path)?;
        let removing = read_owned(&path.with_extension("removing"))?;
        if previous.is_some() && removing.is_some() {
            return Err(foreign());
        }
        let mut registration = Self {
            backend,
            root: root.clone(),
            hash,
            label,
            destination: path.clone(),
            path,
            removing,
            settings: Settings {
                project: root,
                executable,
                idle_seconds: IdleExit::default().seconds(),
                mount: None,
            },
            previous,
            legacy: false,
            resume_pending: false,
        };
        if let Some(marker) = read_owned(&registration.resume_path())? {
            if marker != registration.resume_marker() {
                return Err(foreign());
            }
            registration.resume_pending = true;
        }
        if let Some(contents) = registration
            .previous
            .as_ref()
            .or(registration.removing.as_ref())
        {
            if let Some(stored) = parse_settings(contents, backend)? {
                if stored.project != registration.root || registration.render(&stored)? != *contents
                {
                    return Err(foreign());
                }
                registration.settings.idle_seconds = stored.idle_seconds;
                registration.settings.mount = stored.mount;
            } else if registration.owns_legacy(contents)? {
                registration.legacy = true;
            } else {
                return Err(foreign());
            }
        }
        Ok(registration)
    }

    fn owns_legacy(&self, contents: &str) -> Result<bool, String> {
        let Some(command) = contents.lines().find_map(|line| {
            line.strip_prefix("<key>ProgramArguments</key><array><string>")?
                .split_once("</string>")
                .map(|(exe, _)| exe)
        }) else {
            return Ok(false);
        };
        if self.backend != Backend::Launchd
            || !command.starts_with('/')
            || command.contains(['<', '>'])
        {
            return Ok(false);
        }
        let root = xml(path_text(&self.root)?);
        let label = &self.label;
        let hash = &self.hash;
        let executable = command;
        Ok(contents
            == format!(
                r#"{XML}
<!-- CodeVetra project {hash} -->
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{executable}</string><string>watch</string><string>--project-path</string><string>{root}</string></array>
<key>WorkingDirectory</key><string>{root}</string>
<key>ProcessType</key><string>Interactive</string>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>ExitTimeOut</key><integer>300</integer>
<key>StandardOutPath</key><string>/dev/null</string>
<key>StandardErrorPath</key><string>/dev/null</string>
</dict></plist>
"#
            ))
    }

    pub(super) fn configure(&mut self, options: &Configure) -> Result<(), String> {
        if let Some(idle) = options.idle_exit {
            self.settings.idle_seconds = idle.seconds();
        }
        if let Some(mount) = &options.requires_mounts_for {
            self.settings.mount = Some(mount.clone());
        }
        self.document().map(|_| ())
    }

    pub(super) const fn is_legacy(&self) -> bool {
        self.legacy
    }

    pub(super) const fn installed(&self) -> bool {
        self.previous.is_some()
    }

    fn resume_path(&self) -> PathBuf {
        self.destination.with_extension("resume")
    }

    fn resume_marker(&self) -> String {
        format!("CodeVetra pending watcher restart {}\n", self.hash)
    }

    pub(super) fn mark_resume(&mut self) -> Result<(), String> {
        if !self.resume_pending {
            let parent = self.destination.parent().ok_or_else(foreign)?;
            let mut pending = tempfile::NamedTempFile::new_in(parent).map_err(|_| foreign())?;
            pending
                .write_all(self.resume_marker().as_bytes())
                .and_then(|()| pending.as_file().sync_all())
                .map_err(|_| foreign())?;
            pending
                .persist_noclobber(self.resume_path())
                .map_err(|_| foreign())?;
            File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| foreign())?;
            self.resume_pending = true;
        }
        Ok(())
    }

    pub(super) fn clear_resume(&mut self) -> Result<(), String> {
        if self.resume_pending {
            let path = self.resume_path();
            if read_owned(&path)?.as_deref() != Some(self.resume_marker().as_str()) {
                return Err(foreign());
            }
            fs::remove_file(path).map_err(|_| foreign())?;
            self.resume_pending = false;
        }
        Ok(())
    }

    pub(super) fn lock_directory(&self) -> Result<File, String> {
        let parent = self.destination.parent().ok_or_else(foreign)?;
        check_ancestors(parent)?;
        fs::create_dir_all(parent).map_err(|_| "service directory creation failed")?;
        let directory = File::from(
            openat(
                CWD,
                parent,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| foreign())?,
        );
        let metadata = directory.metadata().map_err(|_| foreign())?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
            return Err(foreign());
        }
        directory
            .try_lock()
            .map_err(|_| "another service registration operation is active")?;
        Ok(directory)
    }

    pub(super) fn report(&self) -> WatcherRegistration {
        let mut report = WatcherRegistration::state(if self.removal_pending() {
            "removing"
        } else if self.legacy {
            "legacy"
        } else if self.installed() {
            "installed"
        } else {
            "absent"
        });
        if let Some(previous) = &self.previous
            && !self.legacy
        {
            report.executable_current = Some(self.document().is_ok_and(|doc| doc == *previous));
            report.idle_exit_seconds = Some(self.settings.idle_seconds);
        }
        report
    }

    pub(super) fn changed(&self) -> Result<bool, String> {
        Ok(self.previous.as_deref() != Some(self.document()?.as_str()))
    }

    fn document(&self) -> Result<String, String> {
        self.render(&self.settings)
    }

    fn render(&self, settings: &Settings) -> Result<String, String> {
        settings.idle_seconds.to_string().parse::<IdleExit>()?;
        let root = path_text(&settings.project)?;
        let executable = path_text(&settings.executable)?;
        let settings_line = serde_json::to_string(settings).map_err(|_| foreign())?;
        let seconds = settings.idle_seconds;
        let label = &self.label;
        let hash = &self.hash;
        let document = match self.backend {
            Backend::Launchd => {
                if settings.mount.is_some() {
                    return Err("mount dependencies require Linux systemd".to_owned());
                }
                // XML comments cannot contain a double hyphen. Escape hyphens inside JSON strings.
                let settings_line = settings_line.replace('-', "\\u002d");
                let root = xml(root);
                let executable = xml(executable);
                format!(
                    r#"{XML}
<!-- CodeVetra project {hash} -->
<!-- CodeVetra settings {settings_line} -->
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{executable}</string><string>watch</string><string>--project-path</string><string>{root}</string><string>--idle-exit</string><string>{seconds}s</string><string>--managed-log</string></array>
<key>WorkingDirectory</key><string>{root}</string>
<key>ProcessType</key><string>Background</string>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>30</integer>
<key>ExitTimeOut</key><integer>300</integer>
</dict></plist>
"#
                )
            }
            Backend::Systemd => {
                let mount = settings
                    .mount
                    .as_deref()
                    .map(mount_directives)
                    .transpose()?
                    .unwrap_or_default();
                let root = systemd_word(root);
                let executable = systemd_word(&format!(":{executable}"));
                format!(
                    "# CodeVetra project {hash}
# CodeVetra settings {settings_line}
[Unit]
Description=CodeVetra project watcher {label}
{mount}
[Service]
Type=exec
ExecStart={executable} watch --project-path {root} --idle-exit {seconds}s --managed-log
Restart=on-failure
RestartSec=30
TimeoutStopSec=300
Nice=5
"
                )
            }
        };
        if u64::try_from(document.len()).map_or(true, |size| size > MAX_BYTES) {
            return Err("service registration exceeds its size bound".to_owned());
        }
        Ok(document)
    }

    pub(super) fn install(&mut self) -> Result<(), String> {
        let doc = self.document()?;
        if self.backend == Backend::Launchd
            && self
                .path
                .with_file_name(format!(
                    "{}.plist",
                    self.label.replace(".codevetra.", ".cartograph.")
                ))
                .try_exists()
                .map_err(|_| foreign())?
        {
            return Err("legacy Cartograph service exists; remove its owned registration with its original executable first".to_owned());
        }
        let parent = self.destination.parent().ok_or_else(foreign)?;
        check_ancestors(parent)?;
        fs::create_dir_all(parent).map_err(|_| "service directory creation failed")?;
        let metadata = fs::symlink_metadata(parent).map_err(|_| foreign())?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
        {
            return Err(foreign());
        }
        if self.path != self.destination {
            if !self.legacy || read_owned(&self.path)? != self.previous {
                return Err(foreign());
            }
            // Move the verified old definition out of the login search path atomically.
            // A retry can repin the legacy contents at the new location after a crash.
            move_owned(&self.path, &self.destination)?;
            self.path.clone_from(&self.destination);
        }
        let mut file = tempfile::NamedTempFile::new_in(parent)
            .map_err(|_| "service registration write failed")?;
        file.write_all(doc.as_bytes())
            .and_then(|()| file.as_file().sync_all())
            .map_err(|_| "service registration write failed")?;
        if read_owned(&self.path)? != self.previous {
            return Err("service registration changed concurrently".to_owned());
        }
        if self.installed() {
            file.persist(&self.path)
        } else {
            file.persist_noclobber(&self.path)
        }
        .map_err(|_| "service registration install failed")?;
        self.previous = Some(doc);
        self.legacy = false;
        Ok(())
    }

    pub(super) const fn removal_pending(&self) -> bool {
        self.removing.is_some()
    }

    pub(super) fn begin_remove(&mut self) -> Result<(), String> {
        if !self.installed() || read_owned(&self.path)? != self.previous {
            return Err(foreign());
        }
        move_owned(&self.path, &self.path.with_extension("removing"))?;
        self.removing = self.previous.take();
        Ok(())
    }

    pub(super) fn finish_remove(&mut self) -> Result<(), String> {
        let path = self.path.with_extension("removing");
        if !self.removal_pending() || read_owned(&path)? != self.removing {
            return Err(foreign());
        }
        fs::remove_file(path).map_err(|_| "service registration removal failed")?;
        self.removing = None;
        self.legacy = false;
        self.path.clone_from(&self.destination);
        Ok(())
    }
}

fn move_owned(source: &Path, destination: &Path) -> Result<(), String> {
    rustix::fs::renameat_with(
        CWD,
        source,
        CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|_| {
        "service registration move failed; inspect service status before retrying".to_owned()
    })
}

fn check_ancestors(parent: &Path) -> Result<(), String> {
    for ancestor in parent.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return Err(foreign()),
        }
    }
    Ok(())
}

fn read_owned(path: &Path) -> Result<Option<String>, String> {
    check_ancestors(path.parent().ok_or_else(foreign)?)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(CWD, path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(foreign()),
    };
    let meta = file.metadata().map_err(|_| foreign())?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_BYTES
    {
        return Err(foreign());
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| foreign())?;
    if u64::try_from(text.len()).map_or(true, |size| size > MAX_BYTES) {
        return Err(foreign());
    }
    Ok(Some(text))
}

fn foreign() -> String {
    "refusing an unsafe or foreign service registration".to_owned()
}

fn parse_settings(contents: &str, backend: Backend) -> Result<Option<Settings>, String> {
    let line = match backend {
        Backend::Launchd => contents
            .lines()
            .nth(2)
            .and_then(|s| s.strip_prefix("<!-- CodeVetra settings "))
            .and_then(|s| s.strip_suffix(" -->")),
        Backend::Systemd => contents
            .lines()
            .nth(1)
            .and_then(|s| s.strip_prefix("# CodeVetra settings ")),
    };
    line.map(serde_json::from_str)
        .transpose()
        .map_err(|_| foreign())
}

fn path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .filter(|s| path.is_absolute() && !s.chars().any(char::is_control))
        .ok_or_else(|| "service paths must be absolute UTF-8 without control characters".to_owned())
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn systemd_word(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

fn mount_directives(path: &Path) -> Result<String, String> {
    let path_str = path_text(path)?;
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
        || path_str.trim_end() != path_str
        || path_str.contains('\\')
    {
        return Err("mount point must be a normalized absolute path".to_owned());
    }
    Ok(format!(
        "RequiresMountsFor={}\nConditionPathIsMountPoint={}\n",
        systemd_word(path_str),
        path_str.replace('%', "%%")
    ))
}

pub(super) fn list() -> Result<Vec<PathBuf>, String> {
    let backend = Backend::local();
    let mut projects = list_in(backend, &backend.directory()?)?;
    if backend == Backend::Launchd {
        let legacy = crate::host::host_home()
            .ok_or("watcher home is unavailable")?
            .join("Library/LaunchAgents");
        projects.extend(list_in(backend, &legacy)?);
    }
    projects.sort();
    projects.dedup();
    Ok(projects)
}

fn list_in(backend: Backend, directory: &Path) -> Result<Vec<PathBuf>, String> {
    check_ancestors(directory)?;
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("service directory is unreadable".to_owned()),
    };
    let mut projects = Vec::new();
    for (i, entry) in entries.enumerate() {
        if i >= MAX_LIST_ENTRIES {
            return Err("service directory exceeds inspection limit".to_owned());
        }
        let path = entry.map_err(|_| foreign())?.path();
        let extension = if backend == Backend::Launchd {
            "plist"
        } else {
            "service"
        };
        if path.extension().and_then(|s| s.to_str()) != Some(extension) {
            continue;
        }
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(PREFIX))
        {
            continue;
        }
        let Some(contents) = read_owned(&path)? else {
            continue;
        };
        let (root, executable) = if let Some(settings) = parse_settings(&contents, backend)? {
            (settings.project, settings.executable)
        } else if backend == Backend::Launchd {
            let raw = contents
                .lines()
                .find_map(|line| {
                    line.strip_prefix("<key>WorkingDirectory</key><string>")?
                        .strip_suffix("</string>")
                })
                .ok_or_else(foreign)?;
            (
                PathBuf::from(
                    raw.replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&quot;", "\"")
                        .replace("&apos;", "'")
                        .replace("&amp;", "&"),
                ),
                std::env::current_exe().map_err(|_| foreign())?,
            )
        } else {
            return Err(foreign());
        };
        let item = Registration::at(root.clone(), executable, backend, directory)?;
        if item.path != path || !item.installed() {
            return Err(foreign());
        }
        projects.push(root);
    }
    Ok(projects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn plist_paths_are_escaped_and_control_characters_rejected() -> TestResult {
        assert_eq!(
            xml(path_text(Path::new("/srv/a&<b>\"'"))?),
            "/srv/a&amp;&lt;b&gt;&quot;&apos;"
        );
        assert!(path_text(Path::new("/srv/a\nb")).is_err());
        Ok(())
    }

    #[test]
    fn owned_registration_is_atomic_private_and_refuses_foreign_files_and_symlinks() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        for backend in [Backend::Launchd, Backend::Systemd] {
            let mut r = Registration::at(
                directory.clone(),
                "/bin/example".into(),
                backend,
                &directory,
            )?;
            assert_eq!(read_owned(&r.path)?, None);
            let lock = r.lock_directory()?;
            assert!(r.lock_directory().is_err());
            r.install()?;
            assert_eq!(read_owned(&r.path)?, Some(r.document()?));
            fs::set_permissions(&r.path, fs::Permissions::from_mode(0o644))?;
            assert!(read_owned(&r.path).is_err());
            fs::set_permissions(&r.path, fs::Permissions::from_mode(0o600))?;
            fs::write(&r.path, "foreign registration")?;
            assert!(r.install().is_err());
            assert_eq!(fs::read_to_string(&r.path)?, "foreign registration");
            fs::remove_file(&r.path)?;
            let foreign = fixture.path().join("foreign");
            fs::write(&foreign, "keep")?;
            std::os::unix::fs::symlink(&foreign, &r.path)?;
            assert!(r.install().is_err());
            assert!(r.begin_remove().is_err());
            assert_eq!(fs::read_to_string(foreign)?, "keep");
            drop(lock);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_agent_is_background_on_demand_and_passes_managed_log_arguments() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let mut r = Registration::at(
            "/srv/space & -- example".into(),
            "/bin/example".into(),
            Backend::Launchd,
            &directory,
        )?;
        r.install()?;
        for (field, expected) in [
            ("ProcessType", "Background"),
            ("RunAtLoad", "true"),
            ("KeepAlive.SuccessfulExit", "false"),
            ("ProgramArguments.3", "/srv/space & -- example"),
            ("ProgramArguments.6", "--managed-log"),
        ] {
            let policy = std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", field, "raw", "-o", "-"])
                .arg(&r.path)
                .output()?;
            assert!(policy.status.success());
            assert_eq!(String::from_utf8(policy.stdout)?.trim(), expected);
        }
        assert!(!r.document()?.contains("/dev/null"));
        Ok(())
    }

    #[test]
    fn systemd_unit_quotes_literal_paths_and_requires_the_selected_mount() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let mut r = Registration::at(
            "/srv/50%/${HOME}/a \"b\"".into(),
            "/opt/example cli/current/bin/codevetra".into(),
            Backend::Systemd,
            &directory,
        )?;
        r.settings.mount = Some("/srv/50%".into());
        r.install()?;
        let doc = r.document()?;
        assert!(doc.contains("ExecStart=\":/opt/example cli/current/bin/codevetra\" watch --project-path \"/srv/50%%/${HOME}/a \\\"b\\\"\" --idle-exit 1800s --managed-log\n"));
        assert!(
            doc.contains("RequiresMountsFor=\"/srv/50%%\"\nConditionPathIsMountPoint=/srv/50%%\n")
        );
        assert!(doc.contains("Restart=on-failure\n"));
        assert!(mount_directives(Path::new("relative")).is_err());
        assert!(mount_directives(Path::new("/srv/data\nExecStart=/bin/example")).is_err());
        let reloaded = Registration::at(
            r.root.clone(),
            r.settings.executable.clone(),
            Backend::Systemd,
            &directory,
        )?;
        assert!(!reloaded.changed()?);
        Ok(())
    }

    fn existing_legacy_fixture(
        directory: &Path,
    ) -> Result<Registration, Box<dyn std::error::Error>> {
        let old_directory = directory.join("LaunchAgents");
        let destination = directory.join("Watchers");
        fs::create_dir(&old_directory)?;
        let project = PathBuf::from("/srv/example");
        let binary = PathBuf::from("/opt/example/current/bin/codevetra");
        let old = Registration::at(
            project.clone(),
            binary.clone(),
            Backend::Launchd,
            &old_directory,
        )?;
        let doc = format!(
            r#"{XML}
<!-- CodeVetra project {} -->
<plist version="1.0"><dict>
<key>Label</key><string>{}</string>
<key>ProgramArguments</key><array><string>/opt/example/versions/v1/bin/codevetra</string><string>watch</string><string>--project-path</string><string>/srv/example</string></array>
<key>WorkingDirectory</key><string>/srv/example</string>
<key>ProcessType</key><string>Interactive</string>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>ExitTimeOut</key><integer>300</integer>
<key>StandardOutPath</key><string>/dev/null</string>
<key>StandardErrorPath</key><string>/dev/null</string>
</dict></plist>
"#,
            old.hash, old.label
        );
        fs::write(&old.path, doc)?;
        fs::set_permissions(&old.path, fs::Permissions::from_mode(0o600))?;
        Ok(Registration::locate(
            project,
            binary,
            Backend::Launchd,
            &destination,
            Some(&old_directory),
        )?)
    }

    #[test]
    fn legacy_launch_agent_is_recognized_and_repinned_without_changing_project_identity()
    -> TestResult {
        let fixture = tempfile::tempdir()?;
        let mut r = existing_legacy_fixture(&fixture.path().canonicalize()?)?;
        let old = r.path.clone();
        let _guard = r.lock_directory()?;
        assert_eq!(r.report().registration, "legacy");
        r.install()?;
        assert_eq!(r.report().executable_current, Some(true));
        assert!(!old.exists());
        assert_eq!(r.path, r.destination);
        assert!(
            fs::read_to_string(&r.path)?
                .contains("<string>/opt/example/current/bin/codevetra</string>")
        );
        Ok(())
    }
    #[tokio::test]
    async fn disabling_a_legacy_agent_removes_login_activation_without_starting_it() -> TestResult {
        use super::super::{
            managed,
            manager::{Manager, State},
        };
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let r = existing_legacy_fixture(&directory)?;
        let old = r.path.clone();
        let _guard = r.lock_directory()?;
        let program = directory.join("launchctl");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
test "$1" = bootout
test "$#" = 2
printf '%s\n' "$2" >> "$0.calls"
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let manager = Manager::fixture(Backend::Launchd, program);
        let parked = managed::disable(
            r,
            &manager,
            State {
                loaded: true,
                running: true,
            },
        )
        .await?;
        assert!(!old.exists());
        assert_eq!(parked.path, parked.destination);
        assert_eq!(parked.report().registration, "installed");
        assert_eq!(
            fs::read_to_string(directory.join("launchctl.calls"))?
                .lines()
                .count(),
            1
        );
        Ok(())
    }
}
