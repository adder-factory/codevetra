//! Versioned Jev release names and the name a response was answered with.

use std::fmt;

use thiserror::Error;

/// Provider name every release starts with.
const RELEASE_PREFIX: &str = "jev-";
/// Names the provider re-points at newer releases.
const MOVING_ALIASES: [&str; 2] = ["jev-latest", "jev-preview"];
/// Longest release name admitted; `jev-` plus three five-digit numbers.
const MAXIMUM_RELEASE_BYTES: usize = 24;
/// Stands in for every other name.
const UNRECOGNIZED: &str = "an unrecognized model name";

/// One Jev release, `jev-X.Y.Z`. Answers of a release do not change, so cached
/// decisions and stored roles can be attributed to it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JevModel(String);

/// Why a name cannot pin the decision tier. The refused name is not kept, since
/// a key pasted into the wrong field would otherwise reach a diagnostic.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum JevModelError {
    /// The provider re-points this known alias at newer releases.
    #[error("{0} is a moving alias: its answers can change without notice")]
    MovingAlias(&'static str),
    /// The name is not `jev-X.Y.Z`.
    #[error("the model is not a versioned Jev release (jev-X.Y.Z)")]
    NotVersioned,
}

impl JevModel {
    /// Parse one exact release name.
    /// # Errors
    /// Refuses moving aliases and every name other than `jev-X.Y.Z` with plain
    /// decimal numbers.
    pub fn parse(name: &str) -> Result<Self, JevModelError> {
        if let Some(alias) = MOVING_ALIASES.iter().find(|alias| **alias == name) {
            return Err(JevModelError::MovingAlias(alias));
        }
        let numbers = name
            .strip_prefix(RELEASE_PREFIX)
            .filter(|_| name.len() <= MAXIMUM_RELEASE_BYTES)
            .ok_or(JevModelError::NotVersioned)?;
        let mut parts = numbers.split('.');
        let versioned = parts
            .by_ref()
            .take(3)
            .filter(|part| is_number(part))
            .count()
            == 3
            && parts.next().is_none();
        if versioned {
            Ok(Self(name.to_owned()))
        } else {
            Err(JevModelError::NotVersioned)
        }
    }

    /// The release the Jev preset pins unless another one is requested.
    #[must_use]
    pub fn preset() -> Self {
        Self(super::JEV_MODEL.to_owned())
    }

    /// Exact name sent to, and expected back from, the provider.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JevModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A plain decimal number without a sign or a leading zero.
fn is_number(part: &str) -> bool {
    part == "0"
        || (!part.is_empty()
            && !part.starts_with('0')
            && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// `name` when it is a release or a known alias, otherwise a fixed description.
/// A name from a response or a settings file may be anything, even a key pasted
/// into the wrong field, so a diagnostic shows only names CodeVetra knows.
#[must_use]
pub fn recognized_jev_model(name: &str) -> &str {
    match JevModel::parse(name) {
        Ok(_) | Err(JevModelError::MovingAlias(_)) => name,
        Err(JevModelError::NotVersioned) => UNRECOGNIZED,
    }
}
