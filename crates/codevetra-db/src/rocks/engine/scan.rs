//! Bounded range iterators belong to a single immutable revision and read.
use super::{
    Collection, Mutex, ReadBudget, ReadOptions, RecordKey, RecordPage, Result, RevisionSnapshot,
    RocksError, decode_value, is_published, key, operation,
};
use rocksdb::DBRawIterator;

/// Borrowed immutable record range with fixed revision, collection and prefix.
pub struct PrefixScan<'query, 'store> {
    pub(super) reader: ScanReader<'query, 'store>,
    pub(super) collection: Collection,
    pub(super) prefix: &'query [u8],
}

impl PrefixScan<'_, '_> {
    /// Read a bounded logical-key page in ascending byte order.
    ///
    /// `after` is exclusive and must belong to the supplied prefix. Tombstones
    /// and unpublished revisions never appear. Pages stop at four MiB or the
    /// logical-key limit, including invisible keys; one indivisible record may
    /// exceed the page byte target. Continue with `next_after` even when a page
    /// is empty. A key's version chain is never split across pages.
    ///
    /// # Errors
    /// Returns an input-bound, read-budget, corrupt-value, or storage error.
    pub fn page(
        &self,
        after: Option<&RecordKey>,
        limit: u16,
        budget: &mut ReadBudget,
    ) -> Result<RecordPage> {
        self.reader
            .page(self.collection, self.prefix, after, limit, budget)
    }
}

/// One range may be resumed on this view. Changing the collection or prefix
/// replaces it. Every page seeks its supplied exclusive cursor independently.
pub(in crate::rocks) struct ScanReader<'view, 'store> {
    snapshot: &'view RevisionSnapshot<'store>,
    active: Mutex<Option<NativeRange<'view>>>,
    #[cfg(test)]
    pub(in crate::rocks) reopen_per_page: bool,
}

impl<'store> RevisionSnapshot<'store> {
    pub(in crate::rocks) fn scan_reader(&self) -> ScanReader<'_, 'store> {
        ScanReader {
            snapshot: self,
            active: Mutex::new(None),
            #[cfg(test)]
            reopen_per_page: false,
        }
    }
}

impl ScanReader<'_, '_> {
    pub(in crate::rocks) fn page(
        &self,
        collection: Collection,
        prefix: &[u8],
        after: Option<&RecordKey>,
        limit: u16,
        budget: &mut ReadBudget,
    ) -> Result<RecordPage> {
        validate_scan_request(prefix, after, limit)?;
        budget.checkpoint()?;
        let encoded_prefix = key::escape(prefix);
        let active = self
            .active
            .lock()
            .map_err(|_| operation("scan_reader_lock"))?
            .take_if(|range| {
                range.collection == collection && range.encoded_prefix == encoded_prefix
            });
        let mut range = if let Some(range) = active {
            range
        } else {
            let family = self.snapshot.store.family(collection)?;
            let iterator = self
                .snapshot
                .snapshot
                .raw_iterator_cf_opt(&family, scan_read_options(&encoded_prefix));
            NativeRange {
                collection,
                encoded_prefix,
                iterator,
                publication: None,
            }
        };
        let page = range.page(self.snapshot, after, limit, budget)?;
        budget.checkpoint()?;
        #[cfg(test)]
        if self.reopen_per_page {
            return Ok(page);
        }
        if page.next_after.is_some() {
            let displaced = self
                .active
                .lock()
                .map_err(|_| operation("scan_reader_lock"))?
                .replace(range);
            drop(displaced);
            #[cfg(test)]
            self.snapshot.wait_after_continued_page()?;
        }
        Ok(page)
    }
}

struct NativeRange<'view> {
    collection: Collection,
    encoded_prefix: Vec<u8>,
    iterator: DBRawIterator<'view>,
    /// This marker is immutable in the iterator's snapshot, including a miss.
    publication: Option<(u64, bool)>,
}

impl NativeRange<'_> {
    fn page(
        &mut self,
        snapshot: &RevisionSnapshot<'_>,
        after: Option<&RecordKey>,
        limit: u16,
        budget: &mut ReadBudget,
    ) -> Result<RecordPage> {
        let meta = snapshot.store.meta()?;
        let mut rows = PageRows {
            records: Vec::new(),
            bytes: 0,
        };
        let mut keys = ScanKeys {
            limit,
            examined: 0,
            previous: None,
        };
        let iterator = &mut self.iterator;
        budget.checkpoint()?;
        if let Some(after) = after {
            iterator.seek(after.after_versions());
        } else {
            iterator.seek(&self.encoded_prefix);
        }
        while let Some((encoded_key, value)) = iterator.item() {
            budget.charge(encoded_key.len().saturating_add(value.len()))?;
            if !encoded_key.starts_with(&self.encoded_prefix) {
                break;
            }
            let (logical_key, sequence) = key::decode(encoded_key)?;
            if keys.at_boundary(&logical_key) {
                return Ok(RecordPage {
                    rows: rows.records,
                    next_after: keys.previous,
                });
            }
            if sequence > snapshot.revision.sequence {
                budget.checkpoint()?;
                iterator.seek(logical_key.at_sequence(snapshot.revision.sequence));
                continue;
            }
            if !published_in(snapshot, &meta, sequence, &mut self.publication)? {
                budget.checkpoint()?;
                iterator.next();
                continue;
            }
            if rows.push_reaches_limit(&logical_key, value, limit)? {
                return Ok(RecordPage {
                    rows: rows.records,
                    next_after: Some(logical_key),
                });
            }
            budget.checkpoint()?;
            advance_past_published_key(iterator, &logical_key, sequence);
        }
        iterator.status().map_err(|_| operation("scan_records"))?;
        Ok(RecordPage {
            rows: rows.records,
            next_after: None,
        })
    }
}

struct PageRows {
    records: Vec<(RecordKey, Vec<u8>)>,
    bytes: usize,
}

impl PageRows {
    fn push_reaches_limit(&mut self, key: &RecordKey, encoded: &[u8], limit: u16) -> Result<bool> {
        let Some(value) = decode_value(encoded)? else {
            return Ok(false);
        };
        self.bytes = self
            .bytes
            .saturating_add(key.as_bytes().len())
            .saturating_add(value.len());
        self.records.push((key.clone(), value.to_vec()));
        Ok(self.records.len() == usize::from(limit) || self.bytes >= 4 * 1_048_576)
    }
}

// A published value or tombstone shadows every older version. Advance past
// this exact terminated key, retaining binary children that share its prefix.
fn advance_past_published_key(iterator: &mut DBRawIterator<'_>, key: &RecordKey, sequence: u64) {
    if sequence == 1 {
        // Stored-key decoding rejects sequence zero. The next physical
        // row can therefore be a binary child or another logical key.
        iterator.next();
    } else {
        iterator.seek(key.after_versions());
    }
}

fn published_in(
    snapshot: &RevisionSnapshot<'_>,
    meta: &std::sync::Arc<rocksdb::BoundColumnFamily<'_>>,
    sequence: u64,
    last: &mut Option<(u64, bool)>,
) -> Result<bool> {
    if let Some((cached, published)) = *last
        && sequence == cached
    {
        return Ok(published);
    }
    let published = is_published(&snapshot.snapshot, meta, sequence)?;
    *last = Some((sequence, published));
    Ok(published)
}

fn scan_read_options(encoded_prefix: &[u8]) -> ReadOptions {
    let mut options = ReadOptions::default();
    if let Some(upper) = key::successor(encoded_prefix.to_vec()) {
        options.set_iterate_upper_bound(upper);
    }
    options.fill_cache(false);
    options
}

struct ScanKeys {
    limit: u16,
    examined: u16,
    previous: Option<RecordKey>,
}

impl ScanKeys {
    fn at_boundary(&mut self, key: &RecordKey) -> bool {
        if self.previous.as_ref() == Some(key) {
            return false;
        }
        if self.examined == self.limit {
            return true;
        }
        self.examined += 1;
        self.previous = Some(key.clone());
        false
    }
}

fn validate_scan_request(prefix: &[u8], after: Option<&RecordKey>, limit: u16) -> Result<()> {
    if limit == 0
        || prefix.len() > 4_096
        || after.is_some_and(|key| !key.as_bytes().starts_with(prefix))
    {
        return Err(RocksError::Limit {
            resource: "scan_request",
        });
    }
    Ok(())
}
