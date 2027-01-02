//! Shared arguments for commands that also accept a positional project root.
use crate::OutputFormat;
use clap::Args;
use std::path::{Path, PathBuf};

#[derive(Debug, Args)]
pub(super) struct ProjectPath {
    /// Project root. Defaults to the current directory.
    #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
    path: PathBuf,
    /// Select the project instead of passing a positional path.
    #[arg(short = 'p', long, value_name = "PATH", conflicts_with = "path", value_hint = clap::ValueHint::DirPath)]
    project_path: Option<PathBuf>,
}

impl ProjectPath {
    pub(super) fn selected_mut(&mut self) -> &mut PathBuf {
        self.project_path.as_mut().unwrap_or(&mut self.path)
    }

    pub(super) fn into_path(self) -> PathBuf {
        self.project_path.unwrap_or(self.path)
    }
}

#[derive(Debug, Args)]
pub(super) struct ProjectReport {
    #[command(flatten)]
    root: ProjectPath,
    /// Output format for humans or automation.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
    /// Print structured JSON. Takes precedence over --format.
    #[arg(long)]
    json: bool,
}

impl ProjectReport {
    pub(super) fn path(&self) -> &Path {
        self.root.project_path.as_deref().unwrap_or(&self.root.path)
    }

    pub(super) fn json(&self) -> bool {
        self.json || matches!(self.format, OutputFormat::Json)
    }

    #[cfg(test)]
    pub(super) fn fixture(path: &Path, json: bool) -> Self {
        Self {
            root: ProjectPath {
                path: path.to_owned(),
                project_path: None,
            },
            format: OutputFormat::Text,
            json,
        }
    }
}
