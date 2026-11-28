//! Sparse operation evidence does not reserve a vector header for every declaration.
use crate::HealthOperationSite;
use codevetra_domain::{SourceSpan, biomarkers::SourceHealthMetric};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{borrow::Cow, collections::BTreeSet};

const MAX_SQL_IMPORT_GROUPS: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Sites {
    values: Vec<HealthOperationSite>,
    sql_imports: Vec<SqlImports>,
}

/// One set of named import declarations needed to prove an expression.
/// Occurrences cover the full walk while examples obey the public site cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SqlImports {
    names: Vec<u64>,
    occurrences: u32,
    samples: Vec<SourceSpan>,
}

#[derive(Deserialize, Serialize)]
struct CachedSite<'a> {
    #[serde(flatten)]
    site: HealthOperationSite,
    #[serde(default, skip_serializing_if = "<[SqlImports]>::is_empty")]
    sql_imports: Cow<'a, [SqlImports]>,
}

/// Source-local sites, allocating only when an operation actually needs evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthOperationSites(Option<Box<Sites>>);

impl HealthOperationSites {
    /// The public serialized representation remains an ordinary site array.
    #[must_use]
    pub fn as_slice(&self) -> &[HealthOperationSite] {
        self.0
            .as_ref()
            .map_or(&[][..], |sites| sites.values.as_slice())
    }

    /// Whether this symbol has no retained operation evidence.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub(crate) fn push(&mut self, site: HealthOperationSite) {
        self.0
            .get_or_insert_with(Default::default)
            .values
            .push(site);
    }

    pub(crate) fn record_sql_imports(&mut self, span: SourceSpan, mut names: Vec<u64>) {
        let Some(sites) = self.0.as_mut() else { return };
        names.sort_unstable();
        names.dedup();
        let index = match sites
            .sql_imports
            .iter()
            .position(|group| group.names == names)
        {
            Some(index) => index,
            None if sites.sql_imports.len() < MAX_SQL_IMPORT_GROUPS => {
                let index = sites.sql_imports.len();
                sites.sql_imports.push(SqlImports {
                    names,
                    occurrences: 0,
                    samples: Vec::new(),
                });
                index
            }
            None => return,
        };
        let group = &mut sites.sql_imports[index];
        group.occurrences = group.occurrences.saturating_add(1);
        if sites
            .values
            .iter()
            .any(|op| op.metric == SourceHealthMetric::SqlStringConcatenation && op.span == span)
        {
            group.samples.push(span);
        }
    }

    /// Keep a definite runtime operand visible even when conditional SQL
    /// examples filled the sample slots before this node was visited.
    pub(crate) fn prefer_runtime_sql_sample(&mut self, span: SourceSpan) {
        let Some(sites) = self.0.as_mut() else { return };
        if sites.sql_imports.is_empty()
            || sites.values.iter().any(|op| {
                op.span == span && op.metric == SourceHealthMetric::SqlStringConcatenation
            })
        {
            return;
        }
        for group in &mut sites.sql_imports {
            let Some(replace) = group.samples.last() else {
                continue;
            };
            if let Some(site) = sites.values.iter_mut().find(|op| {
                op.span == *replace && op.metric == SourceHealthMetric::SqlStringConcatenation
            }) {
                site.span = span;
                group.samples.pop();
                return;
            }
        }
    }

    /// Whether this symbol needs project evidence to refine a SQL operation.
    #[must_use]
    pub fn needs_sql_imports(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|sites| !sites.sql_imports.is_empty())
    }

    pub(crate) fn resolve_sql_imports(&mut self, proven: &BTreeSet<u64>) -> u32 {
        let Some(sites) = self.0.as_mut() else {
            return 0;
        };
        let mut removed = 0_u32;
        for group in std::mem::take(&mut sites.sql_imports) {
            if group.names.iter().all(|name| proven.contains(name)) {
                removed = removed.saturating_add(group.occurrences);
                sites.values.retain(|op| {
                    op.metric != SourceHealthMetric::SqlStringConcatenation
                        || !group.samples.contains(&op.span)
                });
            }
        }
        removed
    }

    pub(crate) fn remove_debug_logs(&mut self) {
        if let Some(sites) = self.0.as_mut() {
            sites
                .values
                .retain(|site| site.metric != SourceHealthMetric::DebugLogs);
        }
    }

    /// Retained heap bytes, including spare site capacity and its boxed header.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |sites| {
            let base = size_of::<Sites>()
                .saturating_add(
                    sites
                        .values
                        .capacity()
                        .saturating_mul(size_of::<HealthOperationSite>()),
                )
                .saturating_add(
                    sites
                        .sql_imports
                        .capacity()
                        .saturating_mul(size_of::<SqlImports>()),
                );
            sites.sql_imports.iter().fold(base, |total, group| {
                total
                    .saturating_add(group.names.capacity().saturating_mul(size_of::<u64>()))
                    .saturating_add(
                        group
                            .samples
                            .capacity()
                            .saturating_mul(size_of::<SourceSpan>()),
                    )
            })
        })
    }
}

impl Serialize for HealthOperationSites {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(sites) = self
            .0
            .as_ref()
            .filter(|sites| !sites.sql_imports.is_empty())
        else {
            return self.as_slice().serialize(serializer);
        };
        serializer.collect_seq(sites.values.iter().enumerate().map(|(i, site)| CachedSite {
            site: *site,
            sql_imports: Cow::Borrowed(if i == 0 { &sites.sql_imports } else { &[] }),
        }))
    }
}

impl<'de> Deserialize<'de> for HealthOperationSites {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut result = Self::default();
        for (i, cached) in Vec::<CachedSite<'_>>::deserialize(deserializer)?
            .into_iter()
            .enumerate()
        {
            result.push(cached.site);
            if !cached.sql_imports.is_empty() {
                if i != 0
                    || cached.sql_imports.len() > MAX_SQL_IMPORT_GROUPS
                    || cached
                        .sql_imports
                        .iter()
                        .any(|group| group.names.is_empty() || group.occurrences == 0)
                {
                    return Err(serde::de::Error::custom("invalid SQL import evidence"));
                }
                result.0.get_or_insert_with(Default::default).sql_imports =
                    cached.sql_imports.into_owned();
            }
        }
        Ok(result)
    }
}
