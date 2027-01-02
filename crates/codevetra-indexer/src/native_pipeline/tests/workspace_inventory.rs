//! Compare the native resolve stage on a fixed snapshot from either revision.
//! Populate `.codevetra/resolution-proof/source` with `Cargo.toml`, `crates/**/*.rs`
//! and `crates/**/Cargo.toml` from one commit, excluding fixture directories.
//! Run the ignored `workspace_inventory` test in release mode with `--nocapture`.
//! Sample the printed process id between stage markers to isolate resident memory.
use super::*;
use std::{io::Write as _, path::Path};

type ResultOf<T> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a separate fixed Rust workspace snapshot"]
async fn workspace_inventory() -> ResultOf<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.codevetra/resolution-proof");
    let source_root = SourceRoot::open(&root.join("source"))?;
    let stage = StageCapacity::new(4, 8);
    let config = NativePipelineConfig::new(
        NativePipelineLimits::new(
            DiscoveryLimits::new(250_000, 256 << 20)?,
            SourceLimits::new(32 << 20)?,
            NativeRetainedLimits::new(256 << 20, 1 << 30)?,
        ),
        NativePipelineParallelism::new(stage, stage)?,
        NativePipelineDeadlines::new(
            Duration::from_mins(5),
            Duration::from_mins(90),
            Duration::from_secs(10),
        )?,
    );
    let (runner, tasks, cancellation) =
        test_stage_runner(64, config.maximum_stage_reservation_bytes()?).await;
    let stages = NativeStageContext {
        runner: &runner,
        source_root,
        config,
    };
    let outcome = measure_resolution(&stages).await;
    drop(cancellation);
    let report = tasks
        .close_abort_and_reap_retained(Instant::now() + Duration::from_secs(10))
        .await;
    assert!(report.all_joined && !report.worker_failed && !report.unobserved_results);
    write_inventory(&root, &outcome?)
}

async fn measure_resolution(stages: &NativeStageContext<'_>) -> ResultOf<CanonicalGenerationFacts> {
    let mut extracted = parse_project_through_native_stages(stages).await;
    let skipped = take(&mut extracted.skipped_items);
    eprintln!("resolve start pid={}", std::process::id());
    let start = std::time::Instant::now();
    let (facts, report) = run_resolve_stage(stages, extracted).await?;
    let elapsed = start.elapsed();
    eprintln!(
        "resolve end us={} modeled_bytes={}",
        elapsed.as_micros(),
        report.charged_high_water_bytes
    );
    let (facts, _, _) = run_reduce_stage(stages, facts, report.retained_bytes, skipped).await?;
    Ok(facts)
}

fn write_inventory(root: &Path, facts: &CanonicalGenerationFacts) -> ResultOf<()> {
    let paths = facts
        .files()
        .iter()
        .map(|f| (&f.file_id, &f.normalized_path))
        .collect::<HashMap<_, _>>();
    let names = facts
        .symbols()
        .iter()
        .map(|s| {
            (
                &s.symbol_id,
                format!(
                    "{}:{}:{}",
                    paths[&s.file_id], s.start_line, s.qualified_name
                ),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut out = std::io::BufWriter::new(fs::File::create(root.join("edges.tsv"))?);
    for edge in facts
        .edges()
        .iter()
        .filter(|e| matches!(e.kind, EdgeKind::Calls | EdgeKind::Implements))
    {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            edge.kind.as_str(),
            names[&edge.source_symbol_id],
            names[&edge.target_symbol_id],
            edge.site_count,
            edge.provenance
        )?;
    }
    out.flush()?;
    let mut calls = std::collections::BTreeMap::<&str, u64>::new();
    for site in facts
        .references()
        .iter()
        .filter(|r| r.reference_kind == "calls")
    {
        *calls.entry(&site.resolution_provenance).or_default() += u64::from(site.site_count);
    }
    println!(
        "inventory: {} files, {} symbols, {} edges, digest {}, calls {calls:?}",
        paths.len(),
        names.len(),
        facts.edges().len(),
        facts.digest().as_str()
    );
    assert!(!paths.is_empty() && !names.is_empty() && !calls.is_empty());
    Ok(())
}
