//! Exercise the same incoming edge lookup used by callers on a published Cargo workspace.
use std::{collections::BTreeMap, error::Error, path::Path, time::Duration};

use codevetra_db::{
    CurrentGenerationLookup, CurrentGraphLookup, GraphDirection, NativeDatabase,
    rocks::{
        AsyncProjectStore, GraphBase, GraphPolicy, GraphPreparation, GraphRevision, ProjectOpening,
        StorageRequest, StorageRuntime, StorePolicy, WorkerPolicy,
    },
};
use codevetra_domain::{ContentDigest, EdgeKind, GenerationId};

use super::{build, capability_symbol};

const WORKSPACE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rust_workspace");
const TRAITS: &str = "crates/feature/src/services.rs";
const DEADLINE: &str = "crates/foundation/src/fs/lookup_error.rs";
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

async fn publish(
    facts: super::CanonicalGenerationFacts,
    root: &Path,
    runtime: &StorageRuntime,
    request: &StorageRequest,
    generation: &GenerationId,
) -> TestResult<NativeDatabase> {
    let identity = ContentDigest::from_bytes([9; 32]);
    let store = AsyncProjectStore::open(
        runtime,
        ProjectOpening::new(root.to_owned(), identity.clone(), StorePolicy::default()),
        request,
    )
    .await?;
    let revision = GraphRevision {
        generation_id: generation.clone(),
        source_revision: identity.clone(),
        base: GraphBase::Empty,
    };
    let input = GraphPreparation::new(revision, GraphPolicy::default(), request).resident(facts)?;
    store.with_request(request).publish_graph(input).await?;
    Ok(NativeDatabase::new(store, &identity))
}

async fn callers(path: &str, name: &str, kind: EdgeKind) -> TestResult<Vec<(String, u32)>> {
    let (facts, _) = build(Path::new(WORKSPACE), 4).await.into_parts();
    let target = capability_symbol(&facts, path, name).symbol_id.clone();
    let names = facts
        .symbols()
        .iter()
        .map(|symbol| (symbol.symbol_id.clone(), symbol.qualified_name.clone()))
        .collect::<BTreeMap<_, _>>();
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let request = StorageRequest::new(Duration::from_secs(60))?;
    let generation = GenerationId::from_uuid_v8([1; 16]);
    let database = publish(facts, root.path(), &runtime, &request, &generation).await?;
    let edges = database
        .current_graph_edges(
            CurrentGraphLookup::new(
                CurrentGenerationLookup::new(database.project_id(), &generation),
                &[target],
                GraphDirection::Incoming,
            )
            .with_edge_kinds(&[kind]),
        )
        .await?;
    runtime.shutdown(&request).await?;
    for edge in &edges {
        assert_eq!(edge.edge_kind(), kind.as_str());
        if path == DEADLINE || path == TRAITS {
            super::assert_confidence(edge.confidence(), 1.0);
        }
    }
    let mut sources = edges
        .iter()
        .map(|edge| (names[edge.source_symbol_id()].clone(), edge.site_count()))
        .collect::<Vec<_>>();
    sources.sort();
    Ok(sources)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_calls_do_not_reach_a_dependency_function() -> TestResult {
    let sources = callers(DEADLINE, "deadline", EdgeKind::Calls).await?;
    assert_eq!(
        sources,
        [
            ("block".into(), 2),
            ("lookup".into(), 1),
            ("otherwise".into(), 1),
            ("renamed".into(), 1)
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_values_do_not_shadow_receiver_methods() -> TestResult {
    let sources = callers(
        "crates/ops/src/scopes.rs",
        "Cloud::readback",
        EdgeKind::Calls,
    )
    .await?;
    assert_eq!(sources, [("Cloud::measure".into(), 1), ("local".into(), 1)]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qualified_impls_reach_direct_and_renamed_dependencies() -> TestResult {
    let sources = callers(TRAITS, "Target", EdgeKind::Implements).await?;
    assert_eq!(
        sources,
        [
            ("Cloud".into(), 1),
            ("DefaultTarget".into(), 1),
            ("SelectedTarget".into(), 1)
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reexported_and_grouped_traits_retain_the_implementing_type() -> TestResult {
    let sources = callers(TRAITS, "Services", EdgeKind::Implements).await?;
    assert_eq!(
        sources,
        [
            ("AppState".into(), 1),
            ("regular::Regular".into(), 1),
            ("simple::Simple".into(), 1),
            ("tests::Accepting".into(), 1),
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_resolution_is_worker_invariant() {
    let root = Path::new(WORKSPACE);
    let serial = build(root, 1).await;
    for workers in [2, 4, 8, 16] {
        let parallel = build(root, workers).await;
        assert_eq!(serial.facts().digest(), parallel.facts().digest());
    }
}

#[test]
fn local_visibility_excludes_initializers_siblings_and_else_blocks() {
    let path = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[(
        path,
        r"
fn deadline() -> u32 { 1 }
fn before() {
    let deadline = { deadline(); || 2 };
    deadline();
}
fn branches(callback: Option<fn() -> u32>) {
    if let Some(deadline) = callback { deadline(); } else { deadline(); }
    match callback { Some(deadline) => deadline(), None => deadline() };
}
fn captured() {
    let deadline = || 2;
    let nested = || deadline();
    self::deadline();
}
fn chains(callback: Option<fn() -> u32>) {
    if let Some(deadline) = callback && deadline() > 0 { deadline(); }
    while let Some(deadline) = callback { deadline(); break; }
    match callback { _ if let Some(deadline) = callback => deadline(), _ => deadline() };
}
fn parameter(deadline: fn() -> u32) { deadline(); }
fn raw_parameter(r#deadline: fn() -> u32) { deadline(); }
",
    )]);
    let target = capability_symbol(&facts, path, "deadline");
    for (name, expected) in [
        ("before", &[true, false][..]),
        ("branches", &[false, true, false, true]),
        ("captured", &[false, true]),
        ("chains", &[false, false, false, false, true]),
        ("parameter", &[false]),
        ("raw_parameter", &[false]),
    ] {
        let owner = capability_symbol(&facts, path, name);
        let mut sites = facts
            .references()
            .iter()
            .filter(|r| {
                r.owner_symbol_id.as_ref() == Some(&owner.symbol_id) && r.reference_kind == "calls"
            })
            .collect::<Vec<_>>();
        sites.sort_by_key(|r| r.start_byte);
        let actual = sites
            .iter()
            .map(|r| r.target_symbol_id.as_ref() == Some(&target.symbol_id))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{name}: {sites:?}");
    }
}

#[test]
fn cargo_exposes_only_the_effective_library_name_of_a_proven_path() {
    let root = "src/lib.rs";
    let dependency = "other/src/lib.rs";
    let lib = "[package]\nname = 'utility'\nversion = '1.0.0'\n[lib]\nname = 'engine'\n";
    for (dependencies, visible) in [
        ("utility = { path = 'other' }", Some("engine")),
        (
            "utility = { package = 'utility', path = 'other' }",
            Some("utility"),
        ),
        (
            "tools = { package = 'utility', path = 'other' }",
            Some("tools"),
        ),
        ("utility = { workspace = true }", Some("engine")),
        ("tools.workspace = true", Some("tools")),
        ("utility = { path = 'missing' }", None),
        ("engine = { package = 'other', path = 'other' }", None),
        ("utility = { path = 'other' }\nengine = '1'", None),
    ] {
        let cargo = format!(
            "[workspace]\nmembers = ['other']\n[workspace.dependencies]\nutility = {{ path = 'other' }}\ntools = {{ package = 'utility', path = 'other' }}\n[package]\nname = 'app'\nversion = '1.0.0'\n[dependencies]\n{dependencies}\n"
        );
        let facts = super::unqual_resolution::generation(&[
            ("Cargo.toml", &cargo),
            ("other/Cargo.toml", lib),
            (dependency, "pub fn run() {} fn private() {}"),
            (
                root,
                "fn use_it() { engine::run(); tools::run(); utility::run(); engine::private(); }",
            ),
        ]);
        let target = capability_symbol(&facts, dependency, "run");
        for head in ["engine", "tools", "utility"] {
            let site = super::unqual_resolution::call(&facts, root, &format!("{head}::run"));
            assert_eq!(
                site.target_symbol_id.as_ref(),
                (visible == Some(head)).then_some(&target.symbol_id),
                "{dependencies}: {site:?}"
            );
        }
        assert!(
            super::unqual_resolution::call(&facts, root, "engine::private")
                .target_symbol_id
                .is_none()
        );
    }
}

#[test]
fn trait_imports_use_the_impl_module_and_abstain_on_conflicts() {
    let root = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\nedition = '2024'\n",
        ),
        (
            root,
            r"
mod first { pub trait Service {} }
mod second { pub trait Service {} }
mod private { trait Service {} }
struct State;
mod client {
    use crate::{first::Service as Selected, second::Service};
    impl Selected for State {}
    struct State;
}
mod ambiguous {
    #[cfg(a)] use crate::first::Service;
    #[cfg(b)] use crate::second::Service;
    struct State;
    impl Service for State {}
}
mod hidden {
    use crate::private::Service;
    struct State;
    impl Service for State {}
}
mod missing {
    use crate::absent::Service;
    struct State;
    impl Service for State {}
}
",
        ),
    ]);
    let source = capability_symbol(&facts, root, "client::State");
    let target = capability_symbol(&facts, root, "first::Service");
    let edges = facts
        .edges()
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Implements)
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(edges[0].source_symbol_id, source.symbol_id);
    assert_eq!(edges[0].target_symbol_id, target.symbol_id);
    assert_eq!(edges[0].provenance, "native-import-binding");
    let site = super::CapabilityReferenceQuery::new(&facts, source)
        .named("Selected", super::ReferenceKind::Implements);
    assert_eq!(site.target_symbol_id.as_ref(), Some(&target.symbol_id));
}

#[test]
fn a_free_import_cannot_capture_a_method_in_a_binding_initializer() {
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\nedition = '2024'\n",
        ),
        ("src/lib.rs", "mod api; mod store; mod client;"),
        ("src/api.rs", "pub fn current() {}"),
        (
            "src/store.rs",
            "pub struct Store; impl Store { pub fn current(&self) -> Option<u32> { Some(1) } }",
        ),
        (
            "src/client.rs",
            r"
use crate::{api::current, store::Store};
fn use_it(store: &Store) {
    current();
    let Some(current) = store.current() else { return };
    let _ = current;
}
",
        ),
    ]);
    let site = super::unqual_resolution::call(&facts, "src/client.rs", "store.current");
    let method = capability_symbol(&facts, "src/store.rs", "Store::current");
    assert_eq!(
        site.target_symbol_id.as_ref(),
        Some(&method.symbol_id),
        "{site:?}"
    );
    assert_eq!(site.resolution_provenance, "native-dynamic-dispatch");
    let free = super::unqual_resolution::call(&facts, "src/client.rs", "current");
    let function = capability_symbol(&facts, "src/api.rs", "current");
    assert_eq!(free.target_symbol_id.as_ref(), Some(&function.symbol_id));
    assert_eq!(free.resolution_provenance, "native-import-binding");
}

#[test]
fn receiver_lookup_keeps_a_same_file_method_out_of_unrelated_imports() {
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\nedition = '2024'\n",
        ),
        ("src/lib.rs", "mod install; mod other; mod client;"),
        ("src/install.rs", "pub struct Options;"),
        (
            "src/other.rs",
            "pub struct Other; impl Other { pub fn install(&mut self) {} }",
        ),
        (
            "src/client.rs",
            r"
use crate::install::{self, Options};
struct Layout;
impl Layout { fn install(self, _: Options) {} }
fn use_it(layout: Layout) { layout.install(install::Options); }
",
        ),
    ]);
    let site = super::unqual_resolution::call(&facts, "src/client.rs", "layout.install");
    let unrelated = capability_symbol(&facts, "src/other.rs", "Other::install");
    assert_ne!(
        site.target_symbol_id.as_ref(),
        Some(&unrelated.symbol_id),
        "{site:?}"
    );
}

#[test]
fn tuple_patterns_preserve_local_constructors() {
    assert_pattern_constructors("src/lib.rs", "pub struct Meters(pub u32);");
}

#[test]
fn tuple_patterns_preserve_imported_constructors() {
    assert_pattern_constructors("src/units.rs", "mod units; use crate::units::Meters;");
}

fn assert_pattern_constructors(declaration: &str, prefix: &str) {
    let source = format!(
        "{prefix}\n{}",
        r"
fn add(Meters(a): Meters, Meters(b): Meters) -> Meters { Meters(a + b) }
fn unpack(m: Meters) -> Meters { let Meters(x) = m; Meters(x + 1) }
fn arm(m: Meters) -> Meters { match m { Meters(x) => Meters(x) } }
fn closure(m: Meters) -> Meters { let copy = |Meters(x): Meters| Meters(x); copy(m) }
fn inferred(m: Meters) -> Meters { let copy = |Meters(x)| Meters(x); copy(m) }
"
    );
    let mut files = vec![("src/lib.rs", source.as_str())];
    if declaration != "src/lib.rs" {
        files.push((declaration, "pub struct Meters(pub u32);"));
    }
    let facts = super::unqual_resolution::generation(&files);
    let target = capability_symbol(&facts, declaration, "Meters");
    let missing = ["add", "unpack", "arm", "closure", "inferred"]
        .into_iter()
        .filter(|name| {
            let owner = capability_symbol(&facts, "src/lib.rs", name);
            let call = super::CapabilityReferenceQuery::new(&facts, owner)
                .named("Meters", super::ReferenceKind::Calls);
            call.target_symbol_id.as_ref() != Some(&target.symbol_id)
        })
        .collect::<Vec<_>>();
    assert!(missing.is_empty(), "lost constructor calls in {missing:?}");
}

#[test]
fn match_constructors_retain_intrinsic_provenance() {
    let path = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[(
        path,
        r"
fn use_it(input: Result<u32, ()>, value: Option<u32>) {
    let _ = match input { Ok(x) => Ok(x), Err(e) => Err(e) };
    let _ = match value { Some(x) => Some(x), None => None };
}
",
    )]);
    for name in ["Ok", "Err", "Some"] {
        let call = super::unqual_resolution::call(&facts, path, name);
        assert!(call.target_symbol_id.is_none());
        assert_eq!(
            call.resolution_provenance, "native-rust-intrinsic",
            "{name}"
        );
    }
}

#[test]
fn pattern_paths_leave_functions_visible_and_nested_bindings_shadow_them() {
    let path = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[(
        path,
        r"
mod types { pub mod units { pub struct Pair { pub callback: fn() } } }
fn units() {}
fn callback() {}
fn use_it(mut pair: types::units::Pair) {
    let crate::types::units::Pair { ref mut callback } = pair;
    units();
    callback();
}
fn slices(values: [fn(); 1]) { let [mut callback] = values; callback(); }
fn either(values: Result<fn(), fn()>) {
    match values { Ok(ref callback) | Err(ref callback) => callback() }
}
",
    )]);
    let function = capability_symbol(&facts, path, "units");
    assert_eq!(
        super::unqual_resolution::call(&facts, path, "units")
            .target_symbol_id
            .as_ref(),
        Some(&function.symbol_id)
    );
    for name in ["use_it", "slices", "either"] {
        let owner = capability_symbol(&facts, path, name);
        let site = super::CapabilityReferenceQuery::new(&facts, owner)
            .named("callback", super::ReferenceKind::Calls);
        assert!(site.target_symbol_id.is_none(), "{name}: {site:?}");
        assert_eq!(
            site.resolution_provenance, "native-rust-local-call",
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_closures_leave_unrelated_exported_methods_unused() -> TestResult {
    let facts = super::unqual_resolution::generation(&[
        (
            "src/lib.rs",
            "mod storage; fn run() { let read = || 42; read(); }",
        ),
        (
            "src/storage.rs",
            "struct Store; impl Store { pub(crate) fn read(&self) {} pub(crate) fn spare(&self) {} }",
        ),
    ]);
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let request = StorageRequest::new(Duration::from_secs(60))?;
    let generation = GenerationId::from_uuid_v8([1; 16]);
    let database = publish(facts, root.path(), &runtime, &request, &generation).await?;
    database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(60))
        .await?;
    let findings = database
        .current_structural_findings(database.project_id(), 100)
        .await?;
    runtime.shutdown(&request).await?;
    let mut unused = findings
        .iter()
        .filter(|finding| finding.finding() == "unused_export")
        .map(codevetra_db::StructuralFinding::qualified_name)
        .collect::<Vec<_>>();
    unused.sort_unstable();
    assert_eq!(unused, ["Store::read", "Store::spare"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dependency_enum_constructors_target_the_variant() -> TestResult {
    let sources = callers(TRAITS, "Anchor::Symbol", EdgeKind::Calls).await?;
    assert_eq!(sources, [("direct".into(), 1), ("imported".into(), 1)]);
    assert_eq!(
        callers(TRAITS, "Anchor", EdgeKind::Calls).await?,
        Vec::<(String, u32)>::new()
    );
    Ok(())
}

#[test]
fn inherited_explicit_package_uses_the_dependency_key_even_when_equal() {
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['app', 'other']\n[workspace.dependencies.utility]\npackage = 'utility'\npath = 'other'\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\n[dependencies]\nutility.workspace = true\n",
        ),
        (
            "other/Cargo.toml",
            "[package]\nname = 'utility'\nversion = '1.0.0'\n[lib]\nname = 'engine'\n",
        ),
        ("other/src/lib.rs", "pub fn run() {}"),
        (
            "app/src/lib.rs",
            "fn use_it() { utility::run(); engine::run(); }",
        ),
    ]);
    let target = capability_symbol(&facts, "other/src/lib.rs", "run");
    let site = |name: &str| super::unqual_resolution::call(&facts, "app/src/lib.rs", name);
    assert_eq!(
        site("utility::run").target_symbol_id.as_ref(),
        Some(&target.symbol_id)
    );
    assert!(site("engine::run").target_symbol_id.is_none());
}

#[test]
fn variant_lookup_requires_a_visible_unambiguous_enum_and_member() {
    let path = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\n[dependencies]\napi = { path = 'api' }\n",
        ),
        (
            "api/Cargo.toml",
            "[package]\nname = 'api'\nversion = '1.0.0'\n",
        ),
        (
            "api/src/lib.rs",
            r"
enum Hidden { Symbol(u32) }
pub enum Visible { Symbol(u32) }
#[cfg(a)] pub enum Duplicate { Symbol(u32) }
#[cfg(b)] pub enum Duplicate { Symbol(u64) }
",
        ),
        (
            path,
            r"
use api::Visible as Alias;
fn use_it() { api::Hidden::Symbol(0); api::Duplicate::Symbol(0); Alias::Missing(0); Alias::Symbol(0); }
",
        ),
    ]);
    for name in [
        "api::Hidden::Symbol",
        "api::Duplicate::Symbol",
        "Alias::Missing",
    ] {
        let site = super::unqual_resolution::call(&facts, path, name);
        assert!(site.target_symbol_id.is_none(), "{name}: {site:?}");
    }
    let target = capability_symbol(&facts, "api/src/lib.rs", "Visible::Symbol");
    let site = super::unqual_resolution::call(&facts, path, "Alias::Symbol");
    assert_eq!(site.target_symbol_id.as_ref(), Some(&target.symbol_id));
}

#[test]
fn derived_default_construction_keeps_the_imported_struct_caller() {
    let path = "src/lib.rs";
    let facts = super::unqual_resolution::generation(&[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '1.0.0'\n[dependencies]\napi = { path = 'api' }\n",
        ),
        (
            "api/Cargo.toml",
            "[package]\nname = 'api'\nversion = '1.0.0'\n",
        ),
        ("api/src/lib.rs", "#[derive(Default)] pub struct Options;"),
        (
            path,
            "use api::Options; fn use_it() -> Options { Options::default() }",
        ),
    ]);
    let target = capability_symbol(&facts, "api/src/lib.rs", "Options");
    let site = super::unqual_resolution::call(&facts, path, "Options::default");
    assert_eq!(site.target_symbol_id.as_ref(), Some(&target.symbol_id));
}
