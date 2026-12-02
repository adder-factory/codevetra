//! Live source-search coverage and a repeatable large-inventory workload.

mod dependency_ownership;

use std::{path::Path, time::Instant};

use codevetra_agent::{IndexOptions, ProjectCancellation, ProjectRuntime, SourceSearchOptions};
use codevetra_domain::{NormalizedPath, ProjectId};
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const FILES: usize = 2_048;
const LATE_PATH: &str = "last.ts";
const LITERAL: &str = "ONLY_IN_FINAL_SOURCE_COMMENT";
const NO_LITERAL: &str = r"\p{Greek}{2}";

fn write_large_fixture(root: &Path) -> TestResult {
    for index in 0..FILES - 1 {
        let text = if index % 2 == 0 {
            "// stub\n".to_owned()
        } else {
            format!("// Ordinary source comment for module {index}.\n")
        };
        std::fs::write(root.join(format!("file{index:04}.ts")), text)?;
    }
    std::fs::write(root.join(LATE_PATH), format!("// {LITERAL} ΩΩ\n"))?;
    Ok(())
}

async fn open_index(root: &Path) -> TestResult<(ProjectRuntime, ProjectId)> {
    let runtime = ProjectRuntime::open(root).await?;
    let generation = runtime
        .index(
            IndexOptions::default()
                .with_history_refresh(false)
                .with_max_workers(4)?,
        )
        .await?;
    Ok((runtime, generation.project_id))
}

async fn search(
    runtime: &ProjectRuntime,
    project: &ProjectId,
    options: SourceSearchOptions,
) -> TestResult<Value> {
    let report = runtime
        .search_source(project, options, ProjectCancellation::new())
        .await?;
    Ok(serde_json::to_value(report)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn literal_and_literal_free_regex_find_the_only_match_after_file_2000() -> TestResult {
    let root = tempfile::tempdir()?;
    write_large_fixture(root.path())?;
    let (runtime, project) = open_index(root.path()).await?;
    for pattern in [LITERAL, NO_LITERAL] {
        let options = SourceSearchOptions::new(pattern, 5)?;
        let report = search(&runtime, &project, options.clone()).await?;
        assert_eq!(report["indexedFiles"], FILES);
        assert_eq!(report["hits"][0]["path"], LATE_PATH);
        assert_eq!(report["totalMatchesInScannedFiles"], 1);
        assert_eq!(report["fileInventoryTruncated"], false);
        let pruned = if pattern == LITERAL { FILES / 2 } else { 0 };
        assert_eq!(report["filesPrunedBySize"], pruned);
        assert_eq!(report["filesScanned"], FILES - pruned);
        assert_eq!(report, search(&runtime, &project, options).await?);
    }
    let broad = search(
        &runtime,
        &project,
        SourceSearchOptions::new("Ordinary source comment", 2)?,
    )
    .await?;
    assert_eq!(broad["totalMatchesInScannedFiles"], 1_023);
    assert_eq!(broad["hits"][0]["path"], "file0001.ts");
    assert_eq!(broad["hits"][1]["path"], "file0003.ts");
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn result_limit_keeps_path_diversity_and_explains_how_to_narrow() -> TestResult {
    let root = tempfile::tempdir()?;
    for path in ["a.ts", "b.ts"] {
        std::fs::write(root.path().join(path), "// match\n// match\n")?;
    }
    let (runtime, project) = open_index(root.path()).await?;
    let report = search(&runtime, &project, SourceSearchOptions::new("match", 2)?).await?;
    assert_eq!(report["totalMatchesInScannedFiles"], 4);
    assert_eq!(report["hits"][0]["path"], "a.ts");
    assert_eq!(report["hits"][1]["path"], "b.ts");
    assert_eq!(report["hits"][1]["line"], 1);
    assert_eq!(report["resultTruncated"], true);
    assert!(
        report["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .is_some_and(|text| text.contains("result limit") && text.contains("pathFilter"))))
    );
    let scoped = SourceSearchOptions::new("match", 2)?
        .with_path_filter(Some(NormalizedPath::parse("b.ts")?));
    let report = search(&runtime, &project, scoped).await?;
    assert_eq!(report["indexedFiles"], 1);
    assert_eq!(report["hits"][1]["line"], 2);
    assert_eq!(report["warnings"], serde_json::json!([]));
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_size_checks_find_grown_files_and_explain_per_file_omissions() -> TestResult {
    let root = tempfile::tempdir()?;
    for path in ["a.ts", "b.ts"] {
        std::fs::write(root.path().join(path), "//\n")?;
    }
    let (runtime, project) = open_index(root.path()).await?;
    std::fs::write(root.path().join("a.ts"), format!("// {LITERAL}\n"))?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(root.path().join("b.ts"))?
        .set_len(1_000_001)?;
    let report = search(&runtime, &project, SourceSearchOptions::new(LITERAL, 1)?).await?;
    assert_eq!(report["hits"][0]["path"], "a.ts");
    assert_eq!(report["filesSkippedLarge"], 1);
    assert!(
        report["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .is_some_and(|text| text.contains("per-file"))))
    );
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "reports live source-search timings on a fixed large inventory"]
async fn measure_large_source_search() -> TestResult {
    let root = tempfile::tempdir()?;
    write_large_fixture(root.path())?;
    let (runtime, project) = open_index(root.path()).await?;
    for (name, pattern) in [
        ("literal", LITERAL),
        ("no_literal", NO_LITERAL),
        ("absent", "NEVER_PRESENT_IN_THE_FIXTURE"),
    ] {
        let options = SourceSearchOptions::new(pattern, 5)?;
        let mut micros = Vec::new();
        let mut report = search(&runtime, &project, options.clone()).await?;
        for _ in 0..5 {
            let started = Instant::now();
            report = search(&runtime, &project, options.clone()).await?;
            micros.push(started.elapsed().as_micros());
        }
        micros.sort_unstable();
        println!(
            "large_source_search case={name} files={} scanned={} matches={} median_us={} samples_us={micros:?}",
            report["indexedFiles"],
            report["filesScanned"],
            report["totalMatchesInScannedFiles"],
            micros[2]
        );
    }
    runtime.close().await?;
    Ok(())
}
