//! An allowlisted marker diagnostic, safe to return across CLI and MCP.
use super::{CODEVETRA_IGNORE_MARKER, SourceDiscoveryError};
use codevetra_domain::NormalizedPath;
use std::{fmt, path::Path};

/// An oversized ignore marker identified without disclosing the checkout path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoreMarkerLimit(Box<Location>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Location {
    Project(ProjectMarker),
    Ancestor { levels: usize, name: &'static str },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectMarker {
    normalized: NormalizedPath,
    // Unix permits a literal backslash in a single component. Keep that native
    // spelling only when normalizing it would point an operator elsewhere.
    alternate: Option<Box<str>>,
}

impl ProjectMarker {
    fn spelling(&self) -> &str {
        self.alternate
            .as_deref()
            .unwrap_or(self.normalized.as_str())
    }
}

impl IgnoreMarkerLimit {
    /// Stable failure code for discovery, including query and publication checks.
    pub const CODE: &'static str = "ignore_marker_too_large";
    /// Operator action shared by text and structured file diagnostics.
    pub const ACTION: &'static str =
        "shorten the ignore marker to at most 1 MiB (1048576 bytes) and retry";

    pub(super) fn at(root: &Path, file: &Path) -> SourceDiscoveryError {
        let location = if let Ok(relative) = file.strip_prefix(root) {
            let Some(spelling) = relative.to_str() else {
                return SourceDiscoveryError::NonUtf8Path;
            };
            let Ok(normalized) = NormalizedPath::parse(spelling) else {
                return SourceDiscoveryError::InvalidPath;
            };
            let alternate =
                (cfg!(unix) && normalized.as_str() != spelling).then(|| Box::from(spelling));
            Location::Project(ProjectMarker {
                normalized,
                alternate,
            })
        } else {
            let Some(levels) = root.ancestors().position(|dir| Some(dir) == file.parent()) else {
                return SourceDiscoveryError::InvalidPath;
            };
            let name = if file.ends_with(CODEVETRA_IGNORE_MARKER) {
                CODEVETRA_IGNORE_MARKER
            } else {
                ".cartographignore"
            };
            Location::Ancestor { levels, name }
        };
        SourceDiscoveryError::IgnoreMarkerTooLarge(Self(Box::new(location)))
    }

    /// The normalized marker path when the offending file is inside the project.
    #[must_use]
    pub fn project_path(&self) -> Option<&NormalizedPath> {
        match self.0.as_ref() {
            Location::Project(path) => Some(&path.normalized),
            Location::Ancestor { .. } => None,
        }
    }
    /// The physical project-relative spelling used by CLI and MCP diagnostics.
    #[must_use]
    pub fn project_filename(&self) -> Option<&str> {
        match self.0.as_ref() {
            Location::Project(path) => Some(path.spelling()),
            Location::Ancestor { .. } => None,
        }
    }
}

impl fmt::Display for IgnoreMarkerLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.as_ref() {
            Location::Project(path) => {
                write!(f, "Ignore marker {:?} is too large. ", path.spelling())?;
            }
            Location::Ancestor { levels, name } => write!(
                f,
                "Inherited {name} at ancestor level {levels} is too large. "
            )?,
        }
        write!(f, "Please {}", Self::ACTION)
    }
}

impl std::error::Error for IgnoreMarkerLimit {}
