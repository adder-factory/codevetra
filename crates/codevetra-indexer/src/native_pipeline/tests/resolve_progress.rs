//! Resolution is one long stage item: it must report finished work while it
//! runs, or the no-progress watchdog would stop a large but advancing build.

use super::*;
use crate::progress::SharedProgress;

/// `PageRank`'s fixed number of power iterations.
const PAGE_RANK_ITERATIONS: u64 = 40;
/// Passes of derived resolution evidence before the centrality passes.
const DERIVED_EVIDENCE_PASSES: u64 = 5;

/// Rust modules whose functions call one another across files.
fn fixture(count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(|index| {
            let next = (index + 1) % count;
            (
                format!("src/m{index}.rs"),
                format!(
                    "pub fn f{index}() {{ crate::m{next}::f{next}(); }}\n\
                     pub fn g{index}() {{ f{index}(); }}\n"
                ),
            )
        })
        .collect()
}

fn accumulator(files: &[(String, String)]) -> NativeFactAccumulator {
    let limits = SourceLimits::new(TEST_SOURCE_BYTES)
        .unwrap_or_else(|error| panic!("source limits: {error}"));
    let mut extractor = NativeExtractor::new(SourceLanguage::Rust)
        .unwrap_or_else(|error| panic!("missing Rust grammar: {error}"));
    let mut accumulator = NativeFactAccumulator::new(TEST_GENERATION_BYTES);
    for (path, source) in files {
        let snapshot = SourceSnapshot::from_bytes(path, source.as_bytes(), limits)
            .unwrap_or_else(|error| panic!("fixture snapshot: {error}"));
        let file = extractor
            .extract(&snapshot)
            .unwrap_or_else(|error| panic!("fixture extraction: {error}"));
        accumulator
            .push(file)
            .unwrap_or_else(|_| panic!("fixture accumulation"));
    }
    accumulator
}

/// Build progress that has entered the resolve stage.
async fn resolving() -> SharedProgress {
    let progress = SharedProgress::new();
    assert!(progress.reserve().await);
    progress.mark_active().await;
    progress
        .begin_stage(PipelineStage::Resolve)
        .await
        .unwrap_or_else(|error| panic!("resolve stage entry: {error}"));
    progress
}

/// Every file of clone collection, of both index passes and of the
/// resolution pass, and every `PageRank` iteration count as finished work.
/// Before, a whole resolution reported one unit per resolved file and four
/// phase completions, so a long index or centrality pass reported nothing.
#[tokio::test]
async fn resolution_reports_each_file_of_its_long_loops_and_each_iteration() {
    for count in [6_usize, 24] {
        let progress = resolving().await;
        let work = progress.work();
        resolve_generation_reporting(
            ResolveGenerationRequest {
                extracted: accumulator(&fixture(count)),
                maximum_bytes: TEST_GENERATION_BYTES,
                source_root: test_source_root(),
                evidence_policy: FULL_TEST_EVIDENCE,
                clone_policy: NativeClonePolicy {
                    wider_partial_band: false,
                },
            },
            &work,
            || false,
        )
        .unwrap_or_else(|_| panic!("fixture resolution"));
        let files = u64::try_from(count).unwrap_or(u64::MAX);
        let units = progress.status().await.work_units();
        assert!(
            units >= 4 * files + PAGE_RANK_ITERATIONS,
            "{count} files reported only {units} work units"
        );
    }
}

/// Derived evidence runs several passes and two centrality computations in
/// one call. Each pass reports when it finishes, and polls taken while
/// `PageRank` iterates observe the reported progress advancing.
#[tokio::test]
async fn derived_evidence_reports_between_passes_and_while_centrality_runs() {
    let mut extracted = accumulator(&fixture(12));
    let working_limit = TEST_GENERATION_BYTES * RESOLVE_WORKING_MULTIPLIER;
    let mut budget = ResolveBudget::new(extracted.retained_bytes, working_limit)
        .unwrap_or_else(|_| panic!("resolve budget"));
    let detached = crate::WorkProgress::detached();
    let index = build_resolution_index(
        &extracted,
        ResolutionIndexContext {
            source_root: &test_source_root(),
            budget: &mut budget,
            cancelled: &mut || false,
            work: &detached,
        },
    )
    .unwrap_or_else(|_| panic!("resolution index"));
    let mut report = ResolutionReport::default();
    let mut facts = GenerationFacts::default();
    reserve_generation_vectors(&mut facts, &extracted, &mut budget)
        .unwrap_or_else(|_| panic!("generation vectors"));
    let mut event_handlers = native_event_calls::HandlerIndex::default();
    {
        let mut output = ResolutionOutput {
            index: &index,
            facts: &mut facts,
            report: &mut report,
            budget: &mut budget,
            event_handlers: &mut event_handlers,
        };
        for file in take(&mut extracted.files) {
            output
                .append_file(file, &mut || false)
                .unwrap_or_else(|_| panic!("resolved file"));
        }
    }
    let symbols = u64::try_from(facts.symbols.len()).unwrap_or(u64::MAX);
    assert!(symbols > 2, "the fixture has no centrality graph");
    let progress = resolving().await;
    let probe = progress.clone();
    let mut observed = Vec::new();
    append_derived_resolution_evidence(DerivedResolutionEvidence {
        index: &index,
        facts: &mut facts,
        budget: &mut budget,
        policy: FULL_TEST_EVIDENCE,
        cancelled: &mut || {
            observed.push(probe.mark());
            false
        },
        event_handlers: &event_handlers,
        work: &progress.work(),
    })
    .unwrap_or_else(|_| panic!("derived evidence"));
    let units = progress.status().await.work_units();
    // Every pass, every iteration, and at least one betweenness sample.
    assert!(
        units > DERIVED_EVIDENCE_PASSES + PAGE_RANK_ITERATIONS,
        "derived evidence reported only {units} work units"
    );
    observed.dedup();
    assert!(
        u64::try_from(observed.len()).unwrap_or(0) >= PAGE_RANK_ITERATIONS,
        "polls saw progress change only {} times",
        observed.len()
    );
}
