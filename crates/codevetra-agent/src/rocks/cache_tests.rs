use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_file_reparses_while_unchanged_file_reuses_native_extraction()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("first.rs"), "pub fn first() {}\n")?;
    std::fs::write(root.path().join("second.rs"), "pub fn second() {}\n")?;
    let runtime =
        RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    let first = runtime
        .index(
            RocksIndexOptions::default(),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
    let cache = first.parse_cache.ok_or("missing first extraction report")?;
    assert_eq!(cache.hits(), 0);
    assert_eq!(cache.parsed_files(), 2);
    assert_eq!(cache.writes(), 2);
    assert_eq!(cache.write_errors(), 0);
    std::fs::write(root.path().join("first.rs"), "pub fn replacement() {}\n")?;
    let second = runtime
        .index(
            RocksIndexOptions::default(),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
    assert!(second.fresh);
    assert_ne!(first.revision.generation_id, second.revision.generation_id);
    let cache = second
        .parse_cache
        .ok_or("missing incremental extraction report")?;
    assert_eq!(cache.hits(), 1);
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.parsed_files(), 1);
    assert_eq!(cache.read_errors(), 0);
    assert_eq!(cache.write_errors(), 0);
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn increasing_configured_file_limit_invalidates_the_graph_and_explicit_override_survives_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".codevetra"))?;
    let config = root.path().join(".codevetra/config.json");
    std::fs::write(&config, r#"{"maxFileSize":1024}"#)?;
    let source = format!(
        "pub fn admitted_after_raise() {{}}\n//{}\n",
        "x".repeat(1500)
    );
    std::fs::write(root.path().join("large.rs"), source)?;
    let request = StorageRequest::new(Duration::from_secs(60))?;
    let runtime = RocksProjectRuntime::open(root.path(), &request).await?;
    let first = runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    assert!(first.fresh);
    assert_eq!(first.revision.maximum_file_bytes, None);
    assert_eq!(first.counts.symbols, 0);
    std::fs::write(&config, r#"{"maxFileSize":2048}"#)?;
    assert!(
        !runtime.status(&request).await?.fresh,
        "newly eligible source must make the old graph stale"
    );
    let second = runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    assert!(!second.unchanged);
    assert!(second.fresh);
    let matches = runtime
        .database()
        .exact_current_symbols_by_name(codevetra_db::ExactTextLookup::new(
            codevetra_db::CurrentGenerationLookup::new(
                runtime.database().project_id(),
                &second.revision.generation_id,
            ),
            "admitted_after_raise",
            10,
        ))
        .await?;
    assert_eq!(matches.len(), 1);
    assert_eq!(second.revision.maximum_file_bytes, None);
    runtime.shutdown().await?;
    drop(runtime);
    let runtime = RocksProjectRuntime::open(root.path(), &request).await?;
    assert!(runtime.status(&request).await?.fresh);
    let explicit = runtime
        .index(
            RocksIndexOptions {
                maximum_file_bytes: Some(1024),
                ..RocksIndexOptions::default()
            },
            &request,
        )
        .await?;
    assert_eq!(explicit.revision.maximum_file_bytes, Some(1024));
    assert_eq!(explicit.counts.symbols, 0);
    runtime.shutdown().await?;
    drop(runtime);
    std::fs::write(&config, r#"{"maxFileSize":4096}"#)?;
    let runtime = RocksProjectRuntime::open(root.path(), &request).await?;
    assert!(
        runtime.status(&request).await?.fresh,
        "explicit run admission must survive reopen"
    );
    let inherited = runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    assert!(inherited.unchanged);
    assert_eq!(inherited.revision.maximum_file_bytes, Some(1024));
    let reset = runtime
        .index(
            RocksIndexOptions {
                additional_excludes: Some(Vec::new()),
                ..RocksIndexOptions::default()
            },
            &request,
        )
        .await?;
    assert!(!reset.unchanged);
    assert_eq!(reset.revision.maximum_file_bytes, None);
    assert_eq!(reset.counts.symbols, second.counts.symbols);
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_discovery_reloads_run_exclusions_configuration_and_file_sizes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("lib.rs"), "pub fn active() {}\n")?;
    std::fs::write(root.path().join("other.rs"), "pub fn hidden() {}\n")?;
    let request = StorageRequest::new(Duration::from_secs(60))?;
    let runtime = RocksProjectRuntime::open(root.path(), &request).await?;
    runtime
        .index(
            RocksIndexOptions {
                additional_excludes: Some(vec!["other.rs".to_owned()]),
                ..RocksIndexOptions::default()
            },
            &request,
        )
        .await?;
    let status = || runtime.status_observing_owned(&request, true);
    assert!(status().await?.fresh);
    std::fs::write(root.path().join("other.rs"), "pub fn still_excluded() {}\n")?;
    assert!(status().await?.fresh);
    std::fs::write(
        root.path().join(".codevetra/config.json"),
        r#"{"maxFileSize":8}"#,
    )?;
    let capped = status().await?;
    assert!(!capped.fresh);
    assert_eq!(
        capped.live_source_revision,
        runtime.status(&request).await?.live_source_revision
    );
    std::fs::write(root.path().join("lib.rs"), "fn a(){}")?;
    let smaller = status().await?;
    assert_ne!(smaller.live_source_revision, capped.live_source_revision);
    assert_eq!(
        smaller.live_source_revision,
        runtime.status(&request).await?.live_source_revision
    );
    std::fs::write(root.path().join(".codevetra/config.json"), "{}")?;
    runtime
        .index(
            RocksIndexOptions {
                additional_excludes: Some(vec![]),
                ..RocksIndexOptions::default()
            },
            &request,
        )
        .await?;
    assert!(status().await?.fresh);
    std::fs::remove_file(root.path().join("other.rs"))?;
    assert!(!status().await?.fresh);
    runtime.shutdown().await?;
    Ok(())
}
