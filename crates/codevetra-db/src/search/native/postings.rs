//! Merge posting lists in document order. A query term can match several
//! tokens, and one token can contribute to several query terms.
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
};

use super::{
    CANDIDATE_ALLOCATION_OVERHEAD, Candidate, CorpusStatistics, DocumentId, GraphSnapshot,
    LexicalPosting, LexicalQuery, MAXIMUM_CANDIDATE_BYTES, ReadBudget, RocksError, SearchFlavor,
    candidate_order, posting_fields, workspace_limit,
};
use crate::rocks::{LexicalStatistics, RecordKey, packed_uuid, unpacked_uuid};

const PAGE_ROWS: u16 = 64;
const UUID_TEXT_BYTES: usize = 36;

struct Token {
    text: String,
    // LexicalQuery admits at most 32 distinct terms.
    terms: u32,
}

#[derive(Default)]
struct Matches {
    tokens: Vec<Token>,
    bytes: usize,
}

#[derive(Clone, Copy)]
struct Workspace {
    page_rows: u16,
    limit: usize,
    candidate_bytes: usize,
}

// Each merged document has one count per query term. Store the counts in
// one flat allocation and keep the UUID in its lossless binary form.
struct CompactRow {
    document: [u8; 16],
    length: u32,
    components: u8,
}

#[derive(Default)]
struct CompactCandidates {
    rows: Vec<CompactRow>,
    counts: Vec<u32>,
}

impl CompactCandidates {
    fn push(&mut self, row: &Candidate, bytes: usize) -> Result<bool, RocksError> {
        let terms = row.frequencies.len();
        let maximum = bytes / (size_of::<CompactRow>() + terms * size_of::<u32>());
        if self.rows.len() >= maximum {
            return Ok(false);
        }
        if self.rows.len() == self.rows.capacity()
            || self.counts.capacity() - self.counts.len() < terms
        {
            // Grow on demand even on very large indexes with few matches.
            let extra = (maximum - self.rows.len()).min(self.rows.len().max(256));
            self.rows
                .try_reserve_exact(extra)
                .map_err(|_| workspace_limit())?;
            self.counts
                .try_reserve_exact(extra * terms)
                .map_err(|_| workspace_limit())?;
            let allocated = self.rows.capacity() * size_of::<CompactRow>()
                + self.counts.capacity() * size_of::<u32>();
            if allocated > bytes {
                return Ok(false);
            }
        }
        self.rows.push(CompactRow {
            document: packed_uuid(row.document.as_str())?,
            length: row.length,
            components: row.components,
        });
        self.counts.extend_from_slice(&row.frequencies);
        Ok(true)
    }
}

#[derive(Default)]
struct Cursor {
    after: Option<RecordKey>,
    rows: std::vec::IntoIter<LexicalPosting>,
    exhausted: bool,
}

// The merge heap orders by document first, then by stable token index.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Head {
    document: DocumentId,
    index: usize,
    length: u32,
    frequency: u32,
    components: u8,
}

impl Head {
    fn record(
        self,
        current: &mut Option<Candidate>,
        terms: usize,
        mask: u32,
    ) -> Result<(), RocksError> {
        let candidate = current.get_or_insert_with(|| Candidate {
            document: self.document,
            length: self.length,
            frequencies: vec![0; terms],
            components: 0,
        });
        if candidate.length != self.length {
            return Err(RocksError::Format);
        }
        candidate.components |= self.components;
        for (index, count) in candidate.frequencies.iter_mut().enumerate() {
            if mask & (1 << index) != 0 {
                *count = count.saturating_add(self.frequency);
            }
        }
        Ok(())
    }
}

impl Matches {
    // Include the UUID text and allocation overhead in each retained row.
    const ROW_BYTES: usize =
        size_of::<LexicalPosting>() + UUID_TEXT_BYTES + CANDIDATE_ALLOCATION_OVERHEAD;

    fn add(&mut self, text: &str, terms: u32) -> Result<(), RocksError> {
        // Account for the owned token, a composite continuation key, the
        // cursor, and one heap head. Leave room for at least one buffered row.
        let bytes = self
            .bytes
            .saturating_add(text.len().saturating_mul(3))
            .saturating_add(
                size_of::<(List<'_>, Cursor)>() + size_of::<Head>() + size_of::<Token>(),
            )
            .saturating_add(4 * CANDIDATE_ALLOCATION_OVERHEAD + Self::ROW_BYTES);
        if bytes > MAXIMUM_CANDIDATE_BYTES {
            return Err(workspace_limit());
        }
        if self.tokens.len() == self.tokens.capacity() {
            self.tokens
                .try_reserve_exact(256)
                .map_err(|_| workspace_limit())?;
        }
        self.bytes = bytes;
        self.tokens.push(Token {
            text: text.to_owned(),
            terms,
        });
        Ok(())
    }

    fn workspace(&self, limit: usize) -> Result<Workspace, RocksError> {
        // Also cover spare token slots and the bounded final ranking, including
        // one working document with the maximum query frequency vector.
        let overhead = self
            .tokens
            .capacity()
            .saturating_sub(self.tokens.len())
            .saturating_mul(size_of::<Token>())
            .saturating_add(
                (limit + 1)
                    * (size_of::<Scored>()
                        + UUID_TEXT_BYTES
                        + super::MAX_QUERY_TERMS * size_of::<u32>()
                        + CANDIDATE_ALLOCATION_OVERHEAD),
            )
            .saturating_add(size_of::<CompactCandidates>() + 2 * CANDIDATE_ALLOCATION_OVERHEAD);
        let spare = MAXIMUM_CANDIDATE_BYTES
            .checked_sub(self.bytes.saturating_add(overhead))
            .ok_or_else(workspace_limit)?;
        // Matches::add already charged the first row of each page.
        let page_stride = Self::ROW_BYTES * self.tokens.len().max(1);
        let extra = (spare / page_stride).min(usize::from(PAGE_ROWS - 1));
        Ok(Workspace {
            page_rows: u16::try_from(1 + extra).map_err(|_| workspace_limit())?,
            limit,
            candidate_bytes: spare - extra * page_stride,
        })
    }

    fn visit(
        &self,
        query: &LexicalQuery,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
        page_rows: u16,
        mut visit: impl FnMut(Candidate) -> Result<(), RocksError>,
    ) -> Result<(), RocksError> {
        let mut cursors = Vec::with_capacity(self.tokens.len());
        let mut heads = BinaryHeap::with_capacity(self.tokens.len());
        for (index, token) in self.tokens.iter().enumerate() {
            let mut cursor = Cursor::default();
            let list = List {
                index,
                token,
                flavor: query.flavor,
                page_rows,
            };
            if let Some(head) = cursor.advance(&list, graph, budget)? {
                heads.push(Reverse(head));
            }
            cursors.push((list, cursor));
        }
        let mut current: Option<Candidate> = None;
        while let Some(Reverse(head)) = heads.pop() {
            budget.checkpoint()?;
            if current
                .as_ref()
                .is_some_and(|row| row.document != head.document)
            {
                visit(current.take().ok_or(RocksError::Format)?)?;
            }
            let (list, cursor) = &mut cursors[head.index];
            head.record(&mut current, query.terms.len(), list.token.terms)?;
            if let Some(next) = cursor.advance(list, graph, budget)? {
                heads.push(Reverse(next));
            }
        }
        if let Some(last) = current {
            visit(last)?;
        }
        Ok(())
    }
}

struct List<'a> {
    index: usize,
    token: &'a Token,
    flavor: SearchFlavor,
    page_rows: u16,
}

impl Cursor {
    fn advance(
        &mut self,
        list: &List<'_>,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
    ) -> Result<Option<Head>, RocksError> {
        loop {
            for posting in self.rows.by_ref() {
                budget.checkpoint()?;
                if let Some((length, frequency, components)) = posting_fields(&posting, list.flavor)
                    && frequency != 0
                {
                    return Ok(Some(Head {
                        document: posting.document,
                        index: list.index,
                        length,
                        frequency,
                        components,
                    }));
                }
            }
            if self.exhausted {
                return Ok(None);
            }
            let (rows, after) = graph.lexical_postings(&list.token.text).page(
                self.after.as_ref(),
                list.page_rows,
                budget,
            )?;
            // Retain exactly the page, even when a short last page was
            // collected into a vector with spare capacity.
            self.rows = rows.into_boxed_slice().into_vec().into_iter();
            self.exhausted = after.is_none();
            self.after = after;
        }
    }
}

impl LexicalQuery {
    fn match_mask(&self, token: &str, budget: &ReadBudget) -> Result<u32, RocksError> {
        let mut mask = 0;
        for (index, term) in self.terms.iter().enumerate() {
            if self.token_matches(token, term, budget)? {
                mask |= 1 << index;
            }
        }
        Ok(mask)
    }

    fn matches(
        &self,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
    ) -> Result<Matches, RocksError> {
        let mut matches = Matches::default();
        if matches!(self.flavor, SearchFlavor::FuzzyName(_)) {
            graph.visit_lexical_tokens(budget, |token, budget| {
                let mask = self.match_mask(token, budget)?;
                if mask != 0 {
                    matches.add(token, mask)?;
                }
                Ok(())
            })?;
        } else {
            for (index, term) in self.terms.iter().enumerate() {
                matches.add(term, 1 << index)?;
            }
        }
        Ok(matches)
    }

    pub(super) fn indexed_ranking(
        &self,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
        corpus: &LexicalStatistics,
        limit: usize,
    ) -> Result<Vec<(f64, Candidate)>, RocksError> {
        let field = match self.flavor {
            SearchFlavor::All => 0,
            SearchFlavor::Name | SearchFlavor::FuzzyName(_) => 1,
            SearchFlavor::Intent => 2,
        };
        let matches = self.matches(graph, budget)?;
        let statistics = CorpusStatistics {
            frequencies: vec![0; self.terms.len()],
            documents: corpus.documents,
            total_length: corpus.total_lengths[field],
        };
        matches.rank(self, graph, budget, statistics, matches.workspace(limit)?)
    }
}

impl Matches {
    fn rank(
        &self,
        query: &LexicalQuery,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
        mut statistics: CorpusStatistics,
        workspace: Workspace,
    ) -> Result<Vec<(f64, Candidate)>, RocksError> {
        // Exact IDF requires the complete union for each term. Drop the
        // entire buffer on overflow, but always finish collecting counts.
        let mut buffer = Some(CompactCandidates::default());
        self.visit(query, graph, budget, workspace.page_rows, |row| {
            statistics.record_frequencies(&row.frequencies)?;
            if let Some(cache) = &mut buffer
                && !cache.push(&row, workspace.candidate_bytes)?
            {
                buffer = None;
            }
            Ok(())
        })?;
        let scorer = statistics.scorer()?;
        let mut best = BinaryHeap::with_capacity(workspace.limit);
        if let Some(cache) = buffer {
            for (row, counts) in cache
                .rows
                .into_iter()
                .zip(cache.counts.chunks_exact(query.terms.len()))
            {
                budget.checkpoint()?;
                let score = scorer.score_counts(row.length, counts);
                retain_best(&mut best, workspace.limit, score, || {
                    Ok(Candidate {
                        document: DocumentId::parse(&unpacked_uuid(&row.document)?)
                            .map_err(|_| RocksError::Format)?,
                        length: row.length,
                        components: row.components,
                        frequencies: counts.to_vec(),
                    })
                })?;
            }
        } else {
            self.visit(query, graph, budget, workspace.page_rows, |row| {
                retain_best(&mut best, workspace.limit, scorer.score(&row), || Ok(row))
            })?;
        }
        Ok(best
            .into_sorted_vec()
            .into_iter()
            .map(|row| row.0)
            .collect())
    }
}

// Both paths emit unique IDs in ascending order. A later equal score
// cannot improve a full heap, so unpack only rows entering the top results.
fn retain_best(
    best: &mut BinaryHeap<Scored>,
    limit: usize,
    score: f64,
    candidate: impl FnOnce() -> Result<Candidate, RocksError>,
) -> Result<(), RocksError> {
    if best.len() < limit {
        best.push(Scored((score, candidate()?)));
    } else if let Some(mut worst) = best.peek_mut()
        && score.total_cmp(&worst.0.0).is_gt()
    {
        *worst = Scored((score, candidate()?));
    }
    Ok(())
}

// candidate_order puts the worst retained score (largest ID on ties) at the root.
struct Scored((f64, Candidate));

impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        candidate_order(&self.0, &other.0)
    }
}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for Scored {}

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{budget, publish};
    use super::*;
    use crate::rocks::{ProjectStore, StorePolicy};
    use codevetra_domain::ContentDigest;

    #[test]
    fn full_candidate_buffer_replays_on_the_same_budget_without_changing_ranks()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(
            root.path(),
            &ContentDigest::from_bytes([1; 32]),
            StorePolicy::default(),
        )?;
        publish(&store, &["parse_path", "parse", "prase", "parse"], 1)?;
        let snapshot = store.current_snapshot(None)?;
        let graph = snapshot.graph(&mut budget()?)?;
        let query = LexicalQuery::new("parse prase", SearchFlavor::FuzzyName(1), &budget()?)?;
        let matches = query.matches(&graph, &mut budget()?)?;
        let (statistics, rows) = query.scan_corpus(&graph, &mut budget()?)?;
        let expected = statistics.rank_candidates(rows, 3, &budget()?)?;
        let mut workspace = matches.workspace(3)?;
        workspace.candidate_bytes = size_of::<CompactRow>() + 2 * size_of::<u32>();
        let mut read = budget()?;
        let before = read.remaining_bytes();
        let actual = matches.rank(
            &query,
            &graph,
            &mut read,
            CorpusStatistics {
                frequencies: vec![0; 2],
                documents: statistics.documents,
                total_length: statistics.total_length,
            },
            workspace,
        )?;
        let mut once = budget()?;
        matches.visit(&query, &graph, &mut once, PAGE_ROWS, |_| Ok(()))?;
        assert_eq!(
            before - read.remaining_bytes(),
            2 * (before - once.remaining_bytes())
        );
        assert_eq!(actual.len(), 3);
        for ((score, row), (wanted, reference)) in actual.iter().zip(expected) {
            assert_eq!(score.to_bits(), wanted.to_bits());
            assert_eq!(row.document, reference.document);
            assert_eq!(row.components, reference.components);
        }
        Ok(())
    }
}
