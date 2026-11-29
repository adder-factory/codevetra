//! A reversible presentation mapping between server and client checkout prefixes.
use std::{borrow::Cow, fmt, path::Path};

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};

use crate::{ProjectConfigError, read_project_config_snapshot};

const MAX_PREFIXES: usize = 16;
const MAX_PATH_BYTES: usize = 4096;

/// Server-to-client checkout prefixes from the project's `pathMap` object.
/// Graph identities and persisted project-relative paths stay in the server namespace.
#[derive(Clone, Default)]
pub struct ProjectPathMap {
    prefixes: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct CheckoutConfig {
    #[serde(default, rename = "pathMap")]
    path_map: ProjectPathMap,
}

struct PrefixVisitor;

impl<'de> Visitor<'de> for PrefixVisitor {
    type Value = ProjectPathMap;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("up to 16 disjoint server and client checkout prefixes")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
        let mut map = ProjectPathMap::default();
        while let Some((server, client)) = entries.next_entry::<String, String>()? {
            if map.prefixes.len() == MAX_PREFIXES
                || !valid_absolute(&server, false)
                || !valid_absolute(&client, true)
                || (server != client && overlap(&server, &client))
                || map.prefixes.iter().any(|(other_server, other_client)| {
                    [&server, &client].iter().any(|prefix| {
                        overlap(prefix, other_server) || overlap(prefix, other_client)
                    })
                })
            {
                return Err(de::Error::custom("invalid or overlapping checkout prefix"));
            }
            map.prefixes.push((server, client));
        }
        Ok(map)
    }
}

impl<'de> Deserialize<'de> for ProjectPathMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(PrefixVisitor)
    }
}

impl ProjectPathMap {
    /// Whether this project uses the native path namespace on both ends.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    /// Load the mapping through the bounded project configuration reader.
    /// # Errors
    /// Returns a redacted config error for unreadable settings or invalid/ambiguous prefixes.
    pub fn load(root: &Path) -> Result<Self, ProjectConfigError> {
        let Some(config) = read_project_config_snapshot(root)? else {
            return Ok(Self::default());
        };
        let fields = config
            .value
            .as_object()
            .ok_or(ProjectConfigError::InvalidConfig)?;
        if !fields.contains_key("pathMap") {
            return Ok(Self::default());
        }
        // Value collapses duplicate JSON keys. Decode the original bounded bytes so
        // duplicate server prefixes and duplicate pathMap members also fail closed.
        serde_json::from_slice::<CheckoutConfig>(&config.bytes)
            .map(|config| config.path_map)
            .map_err(|_| ProjectConfigError::InvalidConfig)
    }

    /// Whether a path is a bounded, normalized absolute POSIX checkout path.
    #[must_use]
    pub fn is_server_path(path: &str) -> bool {
        valid_absolute(path, false)
    }

    /// Whether input may use an absolute client checkout prefix. Validation
    /// of normalized components and size still occurs during translation.
    #[must_use]
    pub fn is_absolute_input(path: &str) -> bool {
        path.starts_with('/') || drive_path(path)
    }

    /// Translate a matched client checkout path before server filesystem admission.
    /// # Errors
    /// Rejects malformed matched paths and translations over 4096 bytes.
    pub fn to_server<'a>(&self, path: &'a str) -> Result<Cow<'a, str>, ProjectConfigError> {
        if !self.prefixes.is_empty() && drive_path(path) && path.contains('\\') {
            if path.len() > MAX_PATH_BYTES {
                return Err(ProjectConfigError::InvalidConfig);
            }
            let portable = path.replace('\\', "/");
            if let Some(mapped) = self.translate(&portable, true)? {
                return Ok(Cow::Owned(mapped));
            }
        }
        Ok(self
            .translate(path, true)?
            .map_or(Cow::Borrowed(path), Cow::Owned))
    }

    /// Render absolute server checkout paths in the client's namespace.
    /// # Errors
    /// Rejects malformed matched paths and translations over 4096 bytes.
    pub fn to_client<'a>(&self, path: &'a str) -> Result<Cow<'a, str>, ProjectConfigError> {
        Ok(self
            .translate(path, false)?
            .map_or(Cow::Borrowed(path), Cow::Owned))
    }

    fn translate(&self, path: &str, to_server: bool) -> Result<Option<String>, ProjectConfigError> {
        for (server, client) in &self.prefixes {
            let (from, to) = if to_server {
                (client, server)
            } else {
                (server, client)
            };
            if let Some(suffix) = suffix_at_boundary(path, from) {
                if !valid_absolute(path, to_server)
                    || to.len().saturating_add(suffix.len()) > MAX_PATH_BYTES
                {
                    return Err(ProjectConfigError::InvalidConfig);
                }
                return Ok(Some(format!("{to}{suffix}")));
            }
        }
        Ok(None)
    }
}

fn drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn valid_absolute(path: &str, client: bool) -> bool {
    if path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) || path.contains('\\') {
        return false;
    }
    let components = if client && drive_path(path) {
        path.get(3..)
    } else {
        path.strip_prefix('/')
    };
    components.is_some_and(|tail| tail.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

fn suffix_at_boundary<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let (path, prefix) = if drive_path(path) && drive_path(prefix) {
        if !path.as_bytes()[0].eq_ignore_ascii_case(&prefix.as_bytes()[0]) {
            return None;
        }
        (&path[1..], &prefix[1..])
    } else {
        (path, prefix)
    };
    path.strip_prefix(prefix)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

fn overlap(left: &str, right: &str) -> bool {
    suffix_at_boundary(left, right).is_some() || suffix_at_boundary(right, left).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn checkout_prefixes_round_trip_at_component_boundaries() -> Result<(), ProjectConfigError> {
        let map: ProjectPathMap =
            serde_json::from_value(json!({"/srv/mirror":"/work", "/srv/second":"D:/source"}))
                .map_err(|_| ProjectConfigError::InvalidConfig)?;
        assert_eq!(
            map.to_client("/srv/mirror/app/src/lib.rs")?,
            "/work/app/src/lib.rs"
        );
        assert_eq!(map.to_server("/srv/mirror/app")?, "/srv/mirror/app");
        assert_eq!(map.to_client("/work/app")?, "/work/app");
        assert_eq!(map.to_server("/work")?, "/srv/mirror");
        assert_eq!(map.to_server(r"D:\source\app")?, "/srv/second/app");
        assert_eq!(map.to_server(r"d:\source\app")?, "/srv/second/app");
        assert_eq!(map.to_server("d:/source/app")?, "/srv/second/app");
        assert_eq!(map.to_server("d:/sourceful/app")?, "d:/sourceful/app");
        assert_eq!(map.to_server("d:/SOURCE/app")?, "d:/SOURCE/app");
        assert_eq!(map.to_client("/srv/second/app")?, "D:/source/app");
        for path in [
            "/srv/mirrored/app",
            "src/lib.rs",
            "source mentions /srv/mirror",
        ] {
            assert_eq!(map.to_client(path)?, path);
        }
        assert!(map.to_server("/work/../other").is_err());
        assert!(map.to_client("/srv/mirror/./app").is_err());
        Ok(())
    }

    #[test]
    fn ambiguous_oversized_and_unsafe_maps_are_rejected() {
        assert!(
            serde_json::from_str::<CheckoutConfig>(r#"{"pathMap":{"/srv":"/one","/srv":"/two"}}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<CheckoutConfig>(r#"{"pathMap":{},"pathMap":{}}"#).is_err());
        for invalid in [
            json!({"/one":"/two","/two":"/three"}),
            json!({"/one":"/two","/two/sub":"/three"}),
            json!({"/one":"/one/sub"}),
            json!({"/srv":"relative"}),
            json!({"/srv/../tmp":"/work"}),
            json!({"/srv":"/work", "/srv/nested":"/other"}),
            json!({"/one":"/work", "/two":"/work"}),
            json!({"/one":"D:/work", "/two":"d:/work/nested"}),
            json!({"/srv":"/"}),
            json!({"/srv":"/a\nb"}),
            json!({"/srv":7}),
            json!(null),
            json!({"/srv":format!("/{}", "a".repeat(MAX_PATH_BYTES))}),
            Value::Object(
                (0..=MAX_PREFIXES)
                    .map(|i| (format!("/s{i}"), json!(format!("/c{i}"))))
                    .collect(),
            ),
        ] {
            assert!(serde_json::from_value::<ProjectPathMap>(invalid).is_err());
        }
    }
}
