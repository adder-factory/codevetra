//! Generation-bound evidence for rejected source items.

use codevetra_domain::{NormalizedPath, SourceSpan, SymbolKind, value_token_is_sensitive};
use serde::{Deserialize, Serialize};

const ITEM_LIMIT: usize = 32;
const PREVIEW_BYTES: usize = 64;

/// Source-derived fields validated before a declaration or reference can enter resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalField {
    /// Source-visible reference name.
    ReferenceName,
    /// A joined SQL target requires an unproved macro binding.
    SqlConcatenation,
    /// Discovered source path outside the canonical path grammar.
    NormalizedPath,
    /// Fully qualified declaration identity.
    QualifiedName,
    /// Declaration signature. A spelling ineligible for search is always redacted.
    Signature,
    /// A dependent fact refers to a declaration that was skipped.
    OwnerSymbolId,
    /// Search document code.
    Code,
    /// Natural-language search text.
    NaturalText,
    /// Structured search metadata.
    Metadata,
}

impl CanonicalField {
    /// Stable field name, shared by the machine and human reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReferenceName => "reference_name",
            Self::SqlConcatenation => "sql_concatenation",
            Self::NormalizedPath => "normalized_path",
            Self::QualifiedName => "qualified_name",
            Self::Signature => "signature",
            Self::OwnerSymbolId => "owner_symbol_id",
            Self::Code => "code",
            Self::NaturalText => "natural_text",
            Self::Metadata => "metadata",
        }
    }
}

/// One omitted source item. Lines are one-based and byte columns are zero-based.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedIndexItem {
    /// Exact project-relative file.
    pub path: NormalizedPath,
    /// First source line.
    pub line: u32,
    /// First source byte column.
    pub column: u32,
    /// Kind of the declaration or enclosing reference owner.
    pub symbol_kind: SymbolKind,
    /// Canonical field rejected for this item.
    pub field: CanonicalField,
    /// Bounded, escaped and credential-screened value preview.
    pub value: String,
    /// Original byte length of a text field. Structured metadata has no source spelling.
    pub value_bytes: Option<usize>,
}

/// Deterministically ordered examples and the exact number beyond the report bound.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "SkippedSamples")]
pub struct SkippedIndexItems {
    items: Vec<SkippedIndexItem>,
    omitted: u64,
    #[serde(default)]
    unindexable_files: u64,
    #[serde(default)]
    observed_source_manifest: Option<codevetra_domain::ContentDigest>,
}

#[derive(Deserialize)]
struct SkippedSamples {
    #[serde(deserialize_with = "bounded_items")]
    items: Vec<SkippedIndexItem>,
    omitted: u64,
    #[serde(default)]
    unindexable_files: u64,
    #[serde(default)]
    observed_source_manifest: Option<codevetra_domain::ContentDigest>,
}

fn bounded_items<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SkippedIndexItem>, D::Error> {
    use serde::de::{Error as _, IgnoredAny, SeqAccess, Visitor};
    struct Samples;
    impl<'de> Visitor<'de> for Samples {
        type Value = Vec<SkippedIndexItem>;
        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("at most 32 canonical diagnostic samples")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while items.len() < ITEM_LIMIT {
                let Some(item) = seq.next_element()? else {
                    return Ok(items);
                };
                items.push(item);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::custom("canonical diagnostic sample limit"));
            }
            Ok(items)
        }
    }
    deserializer.deserialize_seq(Samples)
}

impl SkippedIndexItem {
    fn valid_preview(&self) -> bool {
        if self.field == CanonicalField::Metadata {
            return self.value_bytes.is_none() && self.value == "<redacted>";
        }
        let Some(length) = self.value_bytes else {
            return false;
        };
        if self.value == "<redacted>" {
            return true;
        }
        if matches!(
            self.field,
            CanonicalField::NaturalText | CanonicalField::Code
        ) || self.value.len() > PREVIEW_BYTES + 3
        {
            return false;
        }
        // Rebuild the only control escapes the writer admits. Reapply the
        // source screen to the whole visible spelling before releasing it.
        let mut raw = self
            .value
            .replace("\\u{0}", "\0")
            .replace("\\u{b}", "\x0b")
            .replace("\\u{c}", "\x0c")
            .replace("\\t", "\t")
            .replace("\\r", "\r")
            .replace("\\n", "\n");
        let truncated = raw.len() != length;
        if truncated {
            let Some(prefix) = raw.strip_suffix("...") else {
                return false;
            };
            if prefix.len() >= length {
                return false;
            }
            raw.truncate(prefix.len());
        }
        let checked = preview(&raw);
        if truncated {
            self.value.strip_suffix("...") == Some(checked.as_str())
        } else {
            checked == self.value
        }
    }
}

impl TryFrom<SkippedSamples> for SkippedIndexItems {
    type Error = &'static str;
    fn try_from(report: SkippedSamples) -> Result<Self, Self::Error> {
        let report = Self {
            items: report.items,
            omitted: report.omitted,
            unindexable_files: report.unindexable_files,
            observed_source_manifest: report.observed_source_manifest,
        };
        if report.valid() {
            Ok(report)
        } else {
            Err("invalid canonical item diagnostic")
        }
    }
}

impl Serialize for SkippedIndexItems {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut report = serializer.serialize_struct("SkippedIndexItems", 3)?;
        report.serialize_field("items", &self.items)?;
        report.serialize_field("omitted", &self.omitted)?;
        report.serialize_field("hint", Self::HINT)?;
        if self.unindexable_files != 0 {
            report.serialize_field("unindexable_files", &self.unindexable_files)?;
            report.serialize_field("observed_source_manifest", &self.observed_source_manifest)?;
        }
        report.end()
    }
}

impl SkippedIndexItems {
    /// Recovery instruction shared by JSON and terminal output.
    pub const HINT: &'static str = "Correct the field at this location or exclude its path in .codevetraignore, then run codevetra index.";

    pub(crate) fn valid(&self) -> bool {
        let reported_files = u64::try_from(
            self.items
                .iter()
                .filter(|i| i.field == CanonicalField::NormalizedPath)
                .count(),
        )
        .unwrap_or(u64::MAX);
        (self.unindexable_files != 0) == self.observed_source_manifest.is_some()
            && (reported_files..=reported_files.saturating_add(self.omitted))
                .contains(&self.unindexable_files)
            && self.items.len() <= ITEM_LIMIT
            && self
                .items
                .iter()
                .all(|item| item.line > 0 && item.valid_preview())
    }

    /// Number of admitted source files whose path cannot be represented in the graph.
    #[must_use]
    pub const fn unindexable_files(&self) -> u64 {
        self.unindexable_files
    }

    /// The complete ordered path/hash commitment seen by the builder before
    /// removing any unrepresentable file from its graph rows.
    #[must_use]
    pub const fn observed_source_manifest(&self) -> Option<&codevetra_domain::ContentDigest> {
        self.observed_source_manifest.as_ref()
    }

    /// Bind the actual source observations to a report containing skipped files.
    pub fn bind_observed_source_manifest(&mut self, digest: codevetra_domain::ContentDigest) {
        self.observed_source_manifest = Some(digest);
    }

    /// Record a file-wide rejection at the start of the file.
    pub fn record_path(&mut self, path: &NormalizedPath, start: SourceSpan) {
        self.unindexable_files = self.unindexable_files.saturating_add(1);
        self.record(
            path,
            start,
            SymbolKind::File,
            CanonicalField::NormalizedPath,
            path.as_str(),
        );
    }

    /// Number of skipped items, including those outside the bounded sample.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.omitted
            .saturating_add(u64::try_from(self.items.len()).unwrap_or(u64::MAX))
    }

    /// Bounded examples in source-processing order.
    #[must_use]
    pub fn items(&self) -> &[SkippedIndexItem] {
        &self.items
    }

    /// Heap bytes retained by the publication handoff.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.items.iter().fold(
            self.items
                .capacity()
                .saturating_mul(std::mem::size_of::<SkippedIndexItem>())
                .saturating_add(
                    self.observed_source_manifest
                        .as_ref()
                        .map_or(0, |digest| digest.as_str().len()),
                ),
            |sum, item| {
                sum.saturating_add(item.path.as_str().len())
                    .saturating_add(item.value.capacity())
            },
        )
    }

    /// Whether another omitted item can still contribute its location to the report.
    #[must_use]
    pub fn samples_full(&self) -> bool {
        self.items.len() >= ITEM_LIMIT
    }

    pub(super) fn set_column(&mut self, sample: usize, column: u32) {
        self.items[sample].column = column;
    }

    pub(super) fn omit_when_full(&mut self) -> bool {
        if self.items.len() < ITEM_LIMIT {
            return false;
        }
        self.omitted = self.omitted.saturating_add(1);
        true
    }

    /// Record the field at its original location before dropping the source item.
    pub fn record(
        &mut self,
        path: &NormalizedPath,
        span: SourceSpan,
        kind: SymbolKind,
        field: CanonicalField,
        value: &str,
    ) {
        if self.omit_when_full() {
            return;
        }
        self.items.push(SkippedIndexItem {
            path: path.clone(),
            line: span.start_line(),
            column: span.start_column(),
            symbol_kind: kind,
            field,
            value: if matches!(
                field,
                CanonicalField::Metadata | CanonicalField::Code | CanonicalField::NaturalText
            ) || (field == CanonicalField::Signature
                && !codevetra_domain::symbol_signature_is_search_safe(kind, value))
            {
                "<redacted>".to_owned()
            } else {
                preview(value)
            },
            value_bytes: (field != CanonicalField::Metadata).then_some(value.len()),
        });
    }
}

fn preview(value: &str) -> String {
    // Screen the whole field before clipping. Paths, literal-bearing syntax,
    // and tokens which might contain secrets have no public spelling.
    if !value.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || b.is_ascii_whitespace()
            || matches!(
                b,
                0 | b'_' | b'.' | b',' | b':' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'-'
            )
    }) || value
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(value_token_is_sensitive)
    {
        return "<redacted>".to_owned();
    }
    let mut text = String::new();
    for (index, ch) in value.char_indices() {
        let escaped = ch.escape_default();
        if text.len().saturating_add(escaped.len()) > PREVIEW_BYTES {
            if value[..index]
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .any(value_token_is_sensitive)
            {
                return "<redacted>".to_owned();
            }
            text.push_str("...");
            break;
        }
        text.extend(escaped);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skipped_items_bound_examples_and_redact_before_clipping()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = NormalizedPath::parse("src/module.rs")?;
        let point = SourceSpan::synthetic(codevetra_domain::SourcePosition::new(0, 1, 0)?);
        let value = format!("{}password=value", "a".repeat(PREVIEW_BYTES));
        let mut report = SkippedIndexItems::default();
        for _ in 0..ITEM_LIMIT + 3 {
            report.record(
                &path,
                point,
                SymbolKind::Function,
                CanonicalField::Signature,
                &value,
            );
        }
        assert_eq!(report.items.len(), ITEM_LIMIT);
        assert_eq!(report.omitted, 3);
        assert!(report.items.iter().all(|item| item.value == "<redacted>"));
        let mut split_keyword = SkippedIndexItems::default();
        split_keyword.record(
            &path,
            point,
            SymbolKind::Function,
            CanonicalField::ReferenceName,
            &format!("{}tokenizer\0", " ".repeat(59)),
        );
        assert_eq!(split_keyword.items()[0].value, "<redacted>");
        let bytes = serde_json::to_vec(&split_keyword)?;
        assert_eq!(
            serde_json::from_slice::<SkippedIndexItems>(&bytes)?,
            split_keyword
        );
        let encoded = serde_json::to_vec(&report)?;
        assert_eq!(
            serde_json::from_slice::<SkippedIndexItems>(&encoded)?,
            report
        );
        Ok(())
    }
}
