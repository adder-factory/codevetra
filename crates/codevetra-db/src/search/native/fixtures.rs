//! Compare indexed search with the complete, bounded scan on real publications.
use super::*;
use crate::{
    FileInput, GenerationFacts, GenerationValidationLimits, SearchDocumentInput, SymbolInput,
    rocks::{
        GraphBase, GraphPolicy, GraphPreparation, GraphRevision, ProjectStore, StorageRequest,
        StorePolicy,
    },
    validate_generation_facts,
};
use codevetra_domain::{
    ContentDigest, DocumentKind, FileId, FileParseStatus, GenerationId, SymbolId,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn facts(names: impl IntoIterator<Item = impl AsRef<str>>, revision: u8) -> GenerationFacts {
    let digest = ContentDigest::from_bytes([revision; 32]);
    let file = FileInput {
        file_id: FileId::from_uuid_v8([1; 16]),
        normalized_path: "src/lib.rs".into(),
        language: "rust".into(),
        content_hash: digest.clone(),
        byte_size: 80,
        parse_status: FileParseStatus::Parsed,
    };
    let mut facts = GenerationFacts::default();
    for (number, name) in (1_u64..).zip(names) {
        let name = name.as_ref();
        let mut bytes = [1; 16];
        bytes[8..].copy_from_slice(&number.to_be_bytes());
        let id = SymbolId::from_uuid_v8(bytes);
        facts.symbols.push(SymbolInput {
            symbol_id: id.clone(),
            file_id: file.file_id.clone(),
            symbol_kind: "function".into(),
            qualified_name: name.into(),
            signature: "fn example()".into(),
            start_byte: 0,
            end_byte: 1,
            start_line: 1,
            end_line: 1,
            structural_digest: digest.clone(),
            visibility: None,
            export: codevetra_domain::SymbolExportFlags::default(),
            execution: codevetra_domain::SymbolExecutionFlags::default(),
            implementation: codevetra_domain::SymbolImplementationFlags::default(),
            pagerank_ppb: None,
            betweenness_ppb: None,
        });
        facts.documents.push(SearchDocumentInput {
            document_id: DocumentId::from_uuid_v8(bytes),
            file_id: Some(file.file_id.clone()),
            symbol_id: Some(id),
            path: file.normalized_path.clone(),
            language: file.language.clone(),
            kind: DocumentKind::Symbol,
            qualified_name: name.into(),
            code: "parse parse".into(),
            natural_text: "café".into(),
            metadata: serde_json::json!({"padding": "x".repeat(700)}),
        });
    }
    facts.files.push(file);
    facts
}

pub(super) fn publish(store: &ProjectStore, names: &[&str], revision: u8) -> TestResult {
    let (canonical, _) = validate_generation_facts(
        facts(names, revision),
        GenerationValidationLimits::new(1_048_576, 4 * 1_048_576)?,
        || false,
    )?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let publication = GraphPreparation::new(
        GraphRevision {
            generation_id: GenerationId::from_uuid_v8([revision; 16]),
            source_revision: ContentDigest::from_bytes([revision; 32]),
            base: if revision == 1 {
                GraphBase::Empty
            } else {
                GraphBase::Current(GenerationId::from_uuid_v8([revision - 1; 16]))
            },
        },
        GraphPolicy::default(),
        &request,
    )
    .resident(canonical)?;
    store.publish_graph(publication, &request)?;
    Ok(())
}

pub(super) fn budget() -> Result<ReadBudget, RocksError> {
    ReadBudget::new(10_000, 4 * 1_048_576, Duration::from_secs(30))
}

#[test]
fn indexed_hits_read_each_posting_once_when_candidates_fit() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([1; 32]),
        StorePolicy::default(),
    )?;
    publish(&store, &["parse_path"; 100], 1)?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget()?)?;
    for flavor in [SearchFlavor::All, SearchFlavor::FuzzyName(1)] {
        // Allow statistics, vocabulary and prefix boundary probes, 100
        // postings and one document/symbol pair, but no second pass.
        let mut read = ReadBudget::new(115, 1_048_576, Duration::from_secs(30))?;
        let query = LexicalQuery::new("parse", flavor, &read)?;
        let hits = query.search(&graph, &mut read, 1)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].qualified_name(), "parse_path");
    }
    Ok(())
}

#[test]
fn fuzzy_miss_visits_distinct_tokens_instead_of_repeated_postings_and_documents() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([1; 32]),
        StorePolicy::default(),
    )?;
    publish(&store, &["parse_path"; 100], 1)?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget()?)?;
    // Four tokens (café, parse, parse_path, path) and one statistics record.
    let mut tight = ReadBudget::new(5, 1024, Duration::from_secs(5))?;
    let miss = LexicalQuery::new("absent", SearchFlavor::FuzzyName(2), &tight)?;
    assert_eq!(miss.search(&graph, &mut tight, 1)?, []);
    Ok(())
}

#[test]
fn indexed_scores_match_scan_with_overlapping_edits_fields_and_ties() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([1; 32]),
        StorePolicy::default(),
    )?;
    publish(
        &store,
        &[
            "parse",
            "prase",
            "parse_parsed",
            "parsePath",
            "café",
            "other",
            "parse",
        ],
        1,
    )?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget()?)?;
    for (text, flavor) in [
        ("parse prase", SearchFlavor::FuzzyName(1)),
        ("parse_path", SearchFlavor::FuzzyName(2)),
        ("cafe", SearchFlavor::FuzzyName(1)),
        ("parse", SearchFlavor::All),
        ("parse café", SearchFlavor::All),
        ("parse", SearchFlavor::Name),
        ("café", SearchFlavor::Intent),
    ] {
        let mut budget = budget()?;
        let query = LexicalQuery::new(text, flavor, &budget)?;
        let (stats, candidates) = query.scan_corpus(&graph, &mut budget)?;
        let expected = stats.rank_candidates(candidates, 7, &budget)?;
        assert!(!expected.is_empty());
        for limit in [1, 3, 7] {
            let hits = query.search(&graph, &mut budget, limit)?;
            assert_eq!(hits.len(), expected.len().min(usize::from(limit)));
            for (hit, (score, row)) in hits.iter().zip(&expected) {
                assert_eq!(hit.document_id(), &row.document);
                assert_eq!(hit.score().to_bits(), score.to_bits());
                assert_eq!(component_bits(hit), row.components);
            }
        }
    }
    Ok(())
}

fn component_bits(hit: &SearchHit) -> u8 {
    let mut bits = 0;
    for field in hit.components() {
        bits |= match field {
            SearchComponent::QualifiedName => 1,
            SearchComponent::Code => 2,
            SearchComponent::NaturalText => 4,
        };
    }
    bits
}

#[test]
#[ignore = "publishes 300,000 canonical documents and times native retrieval"]
fn fuzzy_and_common_word_search_over_three_hundred_thousand_documents() -> TestResult {
    const DOCUMENTS: usize = 300_000;
    const GENERATION_BYTES: u64 = 1_048_576 * 1024;
    let root = tempfile::tempdir()?;
    let digest = ContentDigest::from_bytes([1; 32]);
    let store = ProjectStore::open(root.path(), &digest, StorePolicy::default())?;
    let names = (0..DOCUMENTS).map(|id| format!("handler_{}_{}", id / 100, id % 100));
    let mut facts = facts(names, 1);
    // Body-only hits still cost posting reads, especially for short parts
    // within two edits of a name token. Vary both vocabulary and lengths.
    let bodies = [
        "get_user_id account.is_active",
        "load_record item_id",
        "is_empty result.entries",
        "validate_request payload",
        "parse_header request_id",
        "update_cache response",
    ];
    for (index, row) in facts.documents.iter_mut().enumerate() {
        row.code = format!("{} field_{}", bodies[index % bodies.len()], index / 100);
    }
    assert!(
        facts
            .documents
            .iter()
            .map(|row| row.metadata["padding"].as_str().map_or(0, str::len))
            .sum::<usize>()
            > SEARCH_READ_BYTES
    );
    let (canonical, _) = validate_generation_facts(
        facts,
        GenerationValidationLimits::new(GENERATION_BYTES, GENERATION_BYTES * 4)?,
        || false,
    )?;
    let request = StorageRequest::new(Duration::from_secs(300))?;
    let input = GraphPreparation::new(
        GraphRevision {
            generation_id: GenerationId::from_uuid_v8([1; 16]),
            source_revision: digest,
            base: GraphBase::Empty,
        },
        GraphPolicy::default(),
        &request,
    )
    .prepare(canonical, GENERATION_BYTES)?;
    store.publish_graph(input, &request)?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget()?)?;
    let stats = graph
        .lexical_statistics(&mut budget()?)?
        .ok_or("missing index")?;
    assert_eq!(stats.documents, u32::try_from(DOCUMENTS)?);
    assert_eq!(stats.scan_documents, 0);
    let mut counts = Vec::new();
    for (text, flavor) in [
        ("zzqqxx", SearchFlavor::FuzzyName(2)),
        ("handler_1_1", SearchFlavor::FuzzyName(2)),
        ("get_user_id", SearchFlavor::FuzzyName(2)),
        ("handler", SearchFlavor::All),
    ] {
        let start = std::time::Instant::now();
        let mut read = ReadBudget::new(
            2_000_000,
            SEARCH_READ_BYTES,
            DEFAULT_INTERACTIVE_SEARCH_TIMEOUT,
        )?;
        let hits = LexicalQuery::new(text, flavor, &read)?.search(&graph, &mut read, 100);
        eprintln!(
            "{DOCUMENTS} documents, {text} in {:?}, {} bytes, rows {:?}",
            start.elapsed(),
            SEARCH_READ_BYTES - read.remaining_bytes(),
            hits.as_ref().map(Vec::len)
        );
        counts.push(hits.map(|rows| rows.len()));
    }
    assert_eq!(counts, [Ok(0), Ok(100), Ok(100), Ok(100)]);
    Ok(())
}

#[test]
fn token_walk_preserves_prefixes_and_live_siblings_after_deletions() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([1; 32]),
        StorePolicy::default(),
    )?;
    publish(&store, &["path", "path", "paths", "old"], 1)?;
    let old = store.current_snapshot(None)?;
    publish(&store, &["fresh", "path", "paths"], 2)?;
    let current = store.current_snapshot(None)?;
    for (snapshot, expected) in [
        (&old, ["café", "old", "parse", "path", "paths"]),
        (&current, ["café", "fresh", "parse", "path", "paths"]),
    ] {
        let graph = snapshot.graph(&mut budget()?)?;
        let mut tokens = Vec::new();
        graph.visit_lexical_tokens(&mut budget()?, |token, _| {
            tokens.push(token.to_owned());
            Ok(())
        })?;
        assert_eq!(tokens, expected);
        let stopped = graph.visit_lexical_tokens(&mut budget()?, |_, _| Err(RocksError::Cancelled));
        assert_eq!(stopped, Err(RocksError::Cancelled));
    }
    Ok(())
}
