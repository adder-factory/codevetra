use codevetra_db::rocks::{Collection, RecordChange, RecordKey};
use codevetra_domain::GenerationDigestVersion;

use super::*;

#[test]
fn adjacency_continues_after_a_deleted_block_prefix() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
    store.publish_graph(
        input(
            1,
            facts(301, (2..=301).map(|id| edge(1, id, "native")).collect())?,
        )?,
        &request()?,
    )?;
    let old = store.current_snapshot(None)?;
    let first = old
        .scan_prefix(Collection::Graph, b"cg1/o/")
        .page(None, 1, &mut budget()?)?
        .rows
        .remove(0)
        .0;
    let prefix = RecordKey::new(first.as_bytes()[..b"cg1/o/".len() + 16].to_vec())?;
    assert!(first.as_bytes().len() > prefix.as_bytes().len());
    let writer = store.begin_revision(generation(2), digest(9), Duration::from_secs(30))?;
    store.stage(&writer, &[RecordChange::delete(Collection::Graph, prefix)])?;
    store.seal(
        &writer,
        old.revision()
            .content_digest
            .clone()
            .ok_or("missing digest")?,
        GenerationDigestVersion::V27,
    )?;
    store.publish(&writer)?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget()?)?;
    let mut after = None;
    let mut actual = std::collections::BTreeSet::new();
    loop {
        let page = graph.adjacency(&symbol(1), GraphDirection::Outgoing).page(
            after.as_ref(),
            33,
            &mut budget()?,
        )?;
        actual.extend(
            page.links
                .iter()
                .map(|link| link.target_symbol_id().clone()),
        );
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(actual, (2..=301).map(symbol).collect());
    Ok(())
}

fn replace_raw(store: &ProjectStore, key: RecordKey, bytes: Vec<u8>) -> TestResult {
    let snapshot = store.current_snapshot(None)?;
    let digest = snapshot
        .revision()
        .content_digest
        .clone()
        .ok_or("missing graph digest")?;
    let writer = store.begin_revision(generation(2), super::digest(9), Duration::from_secs(30))?;
    store.stage(&writer, &[RecordChange::put(Collection::Graph, key, bytes)])?;
    store.seal(&writer, digest, GenerationDigestVersion::V23)?;
    store.publish(&writer)?;
    Ok(())
}

#[test]
fn topology_traversal_does_not_load_properties_and_hydration_rejects_corruption() -> TestResult {
    for invalid in [
        b"not json".as_slice(),
        br#"{"confidence":2.0,"provenance":"native","site_count":3}"#,
        br#"{"confidence":0.8,"provenance":"native","site_count":0}"#,
        br#"{"confidence":0.8,"provenance":"different","site_count":3}"#,
    ] {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
        store.publish_graph(
            input(1, facts(2, vec![edge(1, 2, "native")])?)?,
            &request()?,
        )?;
        let old = store.current_snapshot(None)?;
        let key = old
            .scan_prefix(Collection::Graph, b"cg1/e/")
            .page(None, 1, &mut budget()?)?
            .rows
            .remove(0)
            .0;
        replace_raw(&store, key, invalid.to_vec())?;
        let snapshot = store.current_snapshot(None)?;
        let graph = snapshot.graph(&mut budget()?)?;
        let page =
            graph
                .adjacency(&symbol(1), GraphDirection::Outgoing)
                .page(None, 1, &mut budget()?)?;
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].target_symbol_id(), &symbol(2));
        assert!(matches!(
            graph.edge(&page.links[0], &mut budget()?),
            Err(RocksError::Corrupt { .. })
        ));
        let previous = old.graph(&mut budget()?)?;
        let link = previous
            .adjacency(&symbol(1), GraphDirection::Outgoing)
            .page(None, 1, &mut budget()?)?
            .links
            .remove(0);
        assert_eq!(previous.edge(&link, &mut budget()?)?.provenance, "native");
    }
    Ok(())
}

#[test]
fn malformed_packed_blocks_fail_without_returning_partial_topology() -> TestResult {
    for defect in 0..7 {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
        store.publish_graph(
            input(1, facts(2, vec![edge(1, 2, "native")])?)?,
            &request()?,
        )?;
        let snapshot = store.current_snapshot(None)?;
        let (key, mut bytes) = snapshot
            .scan_prefix(Collection::Graph, b"cg1/o/")
            .page(None, 1, &mut budget()?)?
            .rows
            .remove(0);
        match defect {
            0 => bytes[0] = b'X',
            1 => {
                bytes.pop();
            }
            2 => bytes[4..6].copy_from_slice(&393_u16.to_be_bytes()),
            3 => bytes[4..6].copy_from_slice(&1_u16.to_be_bytes()),
            4 => bytes[22] = 255,
            5 => bytes[6..22].fill(0),
            _ => bytes.extend_from_within(6..),
        }
        replace_raw(&store, key, bytes)?;
        let current = store.current_snapshot(None)?;
        let graph = current.graph(&mut budget()?)?;
        assert!(matches!(
            graph
                .adjacency(&symbol(1), GraphDirection::Outgoing)
                .page(None, 20, &mut budget()?),
            Err(RocksError::Corrupt { .. })
        ));
        assert_eq!(
            snapshot
                .graph(&mut budget()?)?
                .adjacency(&symbol(1), GraphDirection::Outgoing)
                .page(None, 20, &mut budget()?)?
                .links
                .len(),
            1
        );
    }
    Ok(())
}

#[test]
fn clipping_a_sensitive_word_prefix_keeps_the_published_graph_readable() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
    let path = codevetra_domain::NormalizedPath::parse("src/lib.rs")?;
    let point =
        codevetra_domain::SourceSpan::synthetic(codevetra_domain::SourcePosition::new(0, 1, 0)?);
    let mut skipped = codevetra_db::SkippedIndexItems::default();
    skipped.record(
        &path,
        point,
        codevetra_domain::SymbolKind::Function,
        codevetra_db::CanonicalField::ReferenceName,
        &format!("{}tokenizer\0", " ".repeat(59)),
    );
    store.publish_graph(
        input(1, facts(2, vec![])?)?.with_skipped_items(skipped)?,
        &request()?,
    )?;
    drop(store);
    let reopened = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
    let snapshot = reopened.current_snapshot(None)?;
    assert_eq!(
        snapshot.graph(&mut budget()?)?.info().skipped_items.items()[0].value,
        "<redacted>"
    );
    Ok(())
}

#[test]
fn legacy_manifest_counts_unparsed_files_from_its_own_snapshot() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
    let mut rows = raw_facts(0, Vec::new());
    rows.files[0].parse_status = FileParseStatus::Failed;
    store.publish_graph(input(1, canonical(rows)?)?, &request()?)?;
    let snapshot = store.current_snapshot(None)?;
    let mut manifest = serde_json::to_value(snapshot.graph(&mut budget()?)?.info())?;
    assert_eq!(
        manifest["parse_counts"],
        serde_json::json!({"failed":1,"skipped":0})
    );
    manifest
        .as_object_mut()
        .ok_or("manifest")?
        .remove("parse_counts");
    replace_raw(
        &store,
        RecordKey::new(b"cg1/m".to_vec())?,
        serde_json::to_vec(&manifest)?,
    )?;
    let legacy = store.current_snapshot(None)?;
    let graph = legacy.graph(&mut budget()?)?;
    assert!(graph.info().parse_counts.is_none());
    let counts = graph.file_parse_counts(&mut budget()?)?;
    assert_eq!((counts.failed, counts.skipped), (1, 0));
    Ok(())
}

#[test]
fn stored_skip_reports_reject_unsafe_previews_and_oversized_arrays() -> TestResult {
    let item = serde_json::json!({"path":"src/lib.rs","line":1,"column":0,"symbol_kind":"function",
        "field":"natural_text","value":"https://user:password@example.invalid","value_bytes":37});
    let safe = serde_json::json!({"field":"metadata","value":"<redacted>","value_bytes":null,
        "path":"src/lib.rs","line":1,"column":0,"symbol_kind":"function"});
    for items in [vec![item], vec![safe; 33]] {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
        store.publish_graph(input(1, facts(2, vec![])?)?, &request()?)?;
        let snapshot = store.current_snapshot(None)?;
        let mut manifest = serde_json::to_value(snapshot.graph(&mut budget()?)?.info())?;
        manifest["skipped_items"] = serde_json::json!({"items":items,"omitted":0});
        drop(snapshot);
        replace_raw(
            &store,
            RecordKey::new(b"cg1/m".to_vec())?,
            serde_json::to_vec(&manifest)?,
        )?;
        assert!(matches!(
            store.current_snapshot(None)?.graph(&mut budget()?),
            Err(RocksError::Corrupt { .. })
        ));
    }
    Ok(())
}

#[test]
fn unsupported_graph_manifests_never_allow_an_implicit_replacement() -> TestResult {
    for invalid in [
        b"not json".to_vec(),
        br#"{"format_version":3,"content_digest":"0000000000000000000000000000000000000000000000000000000000000000","files":1,"symbols":2,"edges":1,"references":0,"numerical_sites":0,"documents":0}"#.to_vec(),
        br#"{"format_version":1,"content_digest":"0000000000000000000000000000000000000000000000000000000000000000","files":1,"symbols":2,"edges":1,"references":0,"numerical_sites":0,"documents":0}"#.to_vec(),
    ] {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &digest(1), StorePolicy::default())?;
        store.publish_graph(input(1, facts(2, vec![edge(1, 2, "native")])?)?, &request()?)?;
        replace_raw(&store, RecordKey::new(b"cg1/m".to_vec())?, invalid)?;
        assert!(matches!(
            store.publish_graph(input(3, facts(2, vec![])?)?, &request()?).map_err(|error| error.primary),
            Err(RocksError::Corrupt { .. } | RocksError::Format)
        ));
        assert_eq!(store.current_snapshot(None)?.revision().generation_id, generation(2));
    }
    Ok(())
}
