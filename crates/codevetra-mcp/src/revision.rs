//! MCP protocol revisions and what each of them defines.

use serde::{Serialize, Serializer};

/// One MCP revision this server speaks, ordered by release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProtocolRevision {
    /// First revision served; its wire format is frozen.
    V2024_11_05,
    /// Adds tool annotations and JSON-RPC batches.
    V2025_03_26,
    /// Adds tool titles, output schemas, structured results and tool `_meta`,
    /// and removes batches.
    V2025_06_18,
    /// Last revision that opens a session with `initialize`.
    V2025_11_25,
    /// Stateless: every request names its revision and client capabilities.
    V2026_07_28,
}

impl ProtocolRevision {
    /// Every supported revision, newest first. This is the only list: servers
    /// advertise it and clients propose from it in this order.
    pub const SUPPORTED: [Self; 5] = [
        Self::V2026_07_28,
        Self::V2025_11_25,
        Self::V2025_06_18,
        Self::V2025_03_26,
        Self::V2024_11_05,
    ];
    /// The revision to propose first.
    pub const NEWEST: Self = Self::SUPPORTED[0];
    /// The newest revision an `initialize` request can negotiate.
    pub const NEWEST_INITIALIZE: Self = Self::SUPPORTED[1];
    /// The revision whose wire format the frozen contract fixtures pin.
    pub const OLDEST: Self = Self::SUPPORTED[Self::SUPPORTED.len() - 1];

    /// The revision's wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2025_11_25 => "2025-11-25",
            Self::V2026_07_28 => "2026-07-28",
        }
    }

    /// The revision an `initialize` request gets: the requested one when a
    /// session can run on it, otherwise the newest that can.
    #[must_use]
    pub fn for_initialize(requested: &str) -> Self {
        Self::SUPPORTED
            .into_iter()
            .filter(|revision| !revision.is_stateless())
            .find(|revision| revision.as_str() == requested)
            .unwrap_or(Self::NEWEST_INITIALIZE)
    }

    /// Requests carry their own revision and capabilities; there is no session.
    #[must_use]
    pub const fn is_stateless(self) -> bool {
        matches!(self, Self::V2026_07_28)
    }

    /// Several JSON-RPC messages may share one line.
    pub(crate) const fn has_batches(self) -> bool {
        matches!(self, Self::V2025_03_26)
    }

    /// Tools carry behaviour hints.
    pub(crate) fn has_tool_annotations(self) -> bool {
        self >= Self::V2025_03_26
    }

    /// Tools carry a title, an output schema and `_meta`, and results carry
    /// structured content.
    pub(crate) fn has_structured_tools(self) -> bool {
        self >= Self::V2025_06_18
    }

    /// A cancelled request is still answered. Every revision says it should
    /// not be; the oldest one keeps the answer its frozen contract pins.
    pub(crate) const fn answers_cancelled_requests(self) -> bool {
        matches!(self, Self::V2024_11_05)
    }
}

impl Serialize for ProtocolRevision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::ProtocolRevision;

    #[test]
    fn the_supported_list_is_newest_first_and_names_its_ends() {
        let names = ProtocolRevision::SUPPORTED.map(ProtocolRevision::as_str);
        assert!(names.is_sorted_by(|newer, older| newer > older));
        assert!(
            ProtocolRevision::SUPPORTED.is_sorted_by(|newer, older| newer > older),
            "the enum and its names must agree on the order"
        );
        assert_eq!(
            ProtocolRevision::SUPPORTED
                .into_iter()
                .find(|revision| !revision.is_stateless()),
            Some(ProtocolRevision::NEWEST_INITIALIZE)
        );
        assert_eq!(ProtocolRevision::OLDEST.as_str(), "2024-11-05");
    }
}
