use std::{fmt, str::FromStr};

use serde::Serialize;

mod bits;

/// Immutable advertised/callable authorization ceiling for one server process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolProfile {
    /// Every tool, including writable administration.
    Full,
    /// The default: every tool, for hosts that index and maintain the project.
    #[default]
    Core,
    /// Minimal coding loop: context, discovery, source, graph, tests, and review.
    Coding,
    /// Every tool that changes nothing.
    ReadOnly,
    /// Comparing and verifying a change, plus navigation.
    Review,
}

impl ToolProfile {
    /// Every profile, the largest first.
    pub const EVERY: [Self; 5] = [
        Self::Full,
        Self::Core,
        Self::Coding,
        Self::ReadOnly,
        Self::Review,
    ];

    /// Stable CLI/config spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Core => "core",
            Self::Coding => "coding",
            Self::ReadOnly => "read-only",
            Self::Review => "review",
        }
    }
}

impl fmt::Display for ToolProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ToolProfile {
    type Err = ToolContractError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "full" => Ok(Self::Full),
            "core" => Ok(Self::Core),
            "coding" => Ok(Self::Coding),
            "read-only" => Ok(Self::ReadOnly),
            "review" => Ok(Self::Review),
            _ => Err(ToolContractError::InvalidProfile),
        }
    }
}

/// Exact profile-membership bits attached to a tool definition.
///
/// Profiles are intentionally not hierarchical: the adapter declares each
/// tool's exact membership to preserve the existing CodeVetra allowlists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolProfiles(u8);

impl ToolProfiles {
    /// Empty membership used when building a set incrementally.
    pub const NONE: Self = Self(0);
    /// Included in the full profile.
    pub const FULL: Self = Self(0b0_0001);
    /// Included in the core profile.
    pub const CORE: Self = Self(0b0_0010);
    /// Included in the coding profile.
    pub const CODING: Self = Self(0b0_0100);
    /// Included in the read-only profile.
    pub const READ_ONLY: Self = Self(0b0_1000);
    /// Included in the review profile.
    pub const REVIEW: Self = Self(0b1_0000);
    /// Included in every supported profile.
    pub const ALL: Self =
        Self(Self::FULL.0 | Self::CORE.0 | Self::CODING.0 | Self::READ_ONLY.0 | Self::REVIEW.0);

    /// Combine profile membership without allocation.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(bits::union(self.0, other.0))
    }

    /// Return whether this membership set authorizes a tool in `profile`.
    #[must_use]
    pub const fn includes(self, profile: ToolProfile) -> bool {
        let bit = match profile {
            ToolProfile::Full => Self::FULL.0,
            ToolProfile::Core => Self::CORE.0,
            ToolProfile::Coding => Self::CODING.0,
            ToolProfile::ReadOnly => Self::READ_ONLY.0,
            ToolProfile::Review => Self::REVIEW.0,
        };
        bits::includes(self.0, bit)
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

use crate::ToolContractError;
