//! Paths through facade modules' file-level `use` bindings: named and glob
//! re-exports, chains, and the abstentions that keep the result exact.
use std::fmt::Write as _;

use super::unqual_resolution::generation;
use super::{CanonicalGenerationFacts, CapabilityReferenceQuery, ReferenceKind, capability_symbol};

const QUALIFIED: &str = "native-rust-qualified-path";
const WORKSPACE: &str = "native-rust-workspace-crate";
const IMPORTED: &str = "native-import-binding";

/// A root package beside member crates whose directories differ from their
/// package names.
const FIXTURE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/basis\", \"crates/feature\"]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbase-kit = { path = \"crates/basis\" }\nfeature-kit = { path = \"crates/feature\" }\n",
    ),
    (
        "crates/basis/Cargo.toml",
        "[package]\nname = \"base-kit\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    (
        "crates/basis/src/lib.rs",
        "pub mod model;\npub mod numbers;\n",
    ),
    (
        "crates/basis/src/numbers.rs",
        "pub struct Dialed(pub u32);\npub fn classify(value: u32) -> Dialed { Dialed(value) }\n",
    ),
    (
        "crates/basis/src/model.rs",
        "pub fn parse(value: u32) -> u32 { value }\n",
    ),
    (
        "crates/feature/Cargo.toml",
        "[package]\nname = \"feature-kit\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbase-kit = { path = \"../basis\" }\n",
    ),
    (
        "crates/feature/src/lib.rs",
        "pub mod exports;\nmod facade;\npub mod hidden;\npub mod store;\npub fn member_glob() -> u32 { crate::facade::classify(1).0 }\npub fn member_named() -> u32 { crate::facade::callbacks::record(2) }\npub fn member_chain() -> u32 { facade::parse(3) }\n",
    ),
    (
        "crates/feature/src/facade.rs",
        "pub(crate) use base_kit::numbers::*;\npub(crate) use crate::store::callbacks;\npub use crate::exports::parse;\n",
    ),
    (
        "crates/feature/src/exports.rs",
        "pub use base_kit::numbers::*;\npub use base_kit::model::parse;\n",
    ),
    (
        "crates/feature/src/hidden.rs",
        "pub(crate) use base_kit::numbers::*;\n",
    ),
    (
        "crates/feature/src/store.rs",
        "pub mod callbacks;\npub fn load(value: u32) -> u32 { value }\n",
    ),
    (
        "crates/feature/src/store/callbacks.rs",
        "pub fn record(value: u32) -> u32 { value }\n",
    ),
    (
        "src/lib.rs",
        "pub mod caller;\nmod db;\nmod model;\nmod numbers;\nmod published;\npub(crate) use base_kit::model as kit_model;\n",
    ),
    ("src/numbers.rs", "pub(crate) use base_kit::numbers::*;\n"),
    ("src/db.rs", "pub(crate) mod store;\n"),
    (
        "src/db/store.rs",
        "pub(crate) use feature_kit::store::callbacks;\npub(crate) use feature_kit::store::load;\n",
    ),
    (
        "src/model.rs",
        "pub(crate) use crate::db::store::{load};\npub(crate) use base_kit::model::*;\n",
    ),
    (
        "src/published.rs",
        "pub use base_kit::numbers::*;\npub use feature_kit::store::callbacks;\n",
    ),
    (
        "src/caller.rs",
        "use crate::numbers::{self, Dialed};\npub fn glob_path() -> u32 { crate::numbers::classify(1).0 }\npub fn named_module() -> u32 { crate::db::store::callbacks::record(2) }\npub fn chained_named() -> u32 { crate::model::load(3) }\npub fn chained_glob() -> u32 { crate::model::parse(4) }\npub fn self_import(value: Dialed) -> u32 { numbers::classify(value.0).0 }\npub fn public_glob() -> u32 { crate::published::classify(6).0 }\npub fn public_named() -> u32 { crate::published::callbacks::record(7) }\npub fn root_alias() -> u32 { crate::kit_model::parse(8) }\npub fn dependency_facade() -> u32 { feature_kit::exports::classify(9).0 }\npub fn crate_only_facade() -> u32 { feature_kit::hidden::classify(10).0 }\n",
    ),
];

const CLASSIFY: (&str, &str) = ("crates/basis/src/numbers.rs", "classify");
const DIALED: (&str, &str) = ("crates/basis/src/numbers.rs", "Dialed");
const PARSE: (&str, &str) = ("crates/basis/src/model.rs", "parse");
const RECORD: (&str, &str) = ("crates/feature/src/store/callbacks.rs", "record");
const LOAD: (&str, &str) = ("crates/feature/src/store.rs", "load");

#[test]
fn rust_reexport_globs_resolve_through_root_package_facades() {
    let facts = generation(FIXTURE);
    for (owner, name, target, provenance) in [
        ("glob_path", "crate::numbers::classify", CLASSIFY, QUALIFIED),
        (
            "public_glob",
            "crate::published::classify",
            CLASSIFY,
            QUALIFIED,
        ),
        ("chained_glob", "crate::model::parse", PARSE, QUALIFIED),
    ] {
        resolved(
            &facts,
            (("src/caller.rs", owner), name, ReferenceKind::Calls),
            (target, provenance),
        );
    }
}

#[test]
fn rust_reexport_named_modules_and_chains_resolve_through_facades() {
    let facts = generation(FIXTURE);
    for (owner, name, target) in [
        (
            "named_module",
            "crate::db::store::callbacks::record",
            RECORD,
        ),
        (
            "public_named",
            "crate::published::callbacks::record",
            RECORD,
        ),
        ("chained_named", "crate::model::load", LOAD),
        ("root_alias", "crate::kit_model::parse", PARSE),
    ] {
        resolved(
            &facts,
            (("src/caller.rs", owner), name, ReferenceKind::Calls),
            (target, QUALIFIED),
        );
    }
}

#[test]
fn rust_reexport_self_imports_resolve_through_a_glob_facade() {
    let facts = generation(FIXTURE);
    resolved(
        &facts,
        (
            ("src/caller.rs", "self_import"),
            "numbers::classify",
            ReferenceKind::Calls,
        ),
        (CLASSIFY, IMPORTED),
    );
    resolved(
        &facts,
        (
            ("src/caller.rs", "self_import"),
            "Dialed",
            ReferenceKind::TypeOf,
        ),
        (DIALED, IMPORTED),
    );
}

#[test]
fn rust_reexport_member_crate_facades_resolve_like_the_root_package() {
    let facts = generation(FIXTURE);
    let lib = "crates/feature/src/lib.rs";
    resolved(
        &facts,
        (
            (lib, "member_glob"),
            "crate::facade::classify",
            ReferenceKind::Calls,
        ),
        (CLASSIFY, QUALIFIED),
    );
    resolved(
        &facts,
        (
            (lib, "member_named"),
            "crate::facade::callbacks::record",
            ReferenceKind::Calls,
        ),
        (RECORD, QUALIFIED),
    );
    // `facade::parse` -> `pub use crate::exports::parse` -> `pub use base_kit::model::parse`.
    resolved(
        &facts,
        ((lib, "member_chain"), "facade::parse", ReferenceKind::Calls),
        (PARSE, IMPORTED),
    );
}

#[test]
fn rust_reexport_dependency_paths_follow_only_public_facades() {
    let facts = generation(FIXTURE);
    resolved(
        &facts,
        (
            ("src/caller.rs", "dependency_facade"),
            "feature_kit::exports::classify",
            ReferenceKind::Calls,
        ),
        (CLASSIFY, WORKSPACE),
    );
    unresolved(
        &facts,
        (
            ("src/caller.rs", "crate_only_facade"),
            "feature_kit::hidden::classify",
            ReferenceKind::Calls,
        ),
    );
}

#[test]
fn rust_reexport_ambiguous_and_unproven_globs_abstain() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        (
            "src/lib.rs",
            "pub mod caller;\nmod local_numbers;\nmod mixed;\nmod missing;\nmod nested;\nmod opaque;\n",
        ),
        (
            "crates/basis/src/lib.rs",
            "pub mod model;\npub mod numbers;\npub fn classify(value: u32) -> u32 { value }\n",
        ),
        (
            "src/local_numbers.rs",
            "pub fn classify(value: u32) -> u32 { value }\n",
        ),
        // Two globs name different definitions.
        (
            "src/mixed.rs",
            "pub(crate) use base_kit::numbers::*;\npub(crate) use crate::local_numbers::*;\n",
        ),
        // No glob provides the name.
        ("src/missing.rs", "pub(crate) use base_kit::model::*;\n"),
        // A glob whose module is not proven may provide the name.
        (
            "src/opaque.rs",
            "pub(crate) use std::collections::*;\npub(crate) use base_kit::numbers::*;\n",
        ),
        // A glob inside a use list is not retained: its module is not exact.
        ("src/nested.rs", "pub(crate) use base_kit::{numbers::*};\n"),
        (
            "src/caller.rs",
            "pub fn run() { crate::mixed::classify(1); crate::missing::classify(2); crate::opaque::classify(3); crate::nested::classify(4); }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    for name in [
        "crate::mixed::classify",
        "crate::missing::classify",
        "crate::opaque::classify",
        "crate::nested::classify",
    ] {
        unresolved(
            &facts,
            (("src/caller.rs", "run"), name, ReferenceKind::Calls),
        );
    }
}

#[test]
fn rust_reexport_declarations_and_conflicts_shadow_imports() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        (
            "src/lib.rs",
            "pub mod caller;\nmod alternatives;\nmod hidden_item;\nmod shadow;\n",
        ),
        // A declared namesake shadows the glob.
        (
            "src/shadow.rs",
            "pub(crate) use base_kit::numbers::*;\npub(crate) fn classify(value: u32) -> u32 { value }\n",
        ),
        // A private namesake still shadows the glob for outside paths.
        (
            "src/hidden_item.rs",
            "pub(crate) use base_kit::numbers::*;\nfn classify(value: u32) -> u32 { value }\n",
        ),
        // Configuration alternatives bind one name twice.
        (
            "src/alternatives.rs",
            "#[cfg(feature = \"a\")]\npub(crate) use base_kit::model::parse as pick;\n#[cfg(not(feature = \"a\"))]\npub(crate) use base_kit::numbers::classify as pick;\n",
        ),
        (
            "src/caller.rs",
            "pub fn run() { crate::shadow::classify(1); crate::hidden_item::classify(2); crate::alternatives::pick(3); }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    resolved(
        &facts,
        (
            ("src/caller.rs", "run"),
            "crate::shadow::classify",
            ReferenceKind::Calls,
        ),
        (("src/shadow.rs", "classify"), QUALIFIED),
    );
    for name in ["crate::hidden_item::classify", "crate::alternatives::pick"] {
        unresolved(
            &facts,
            (("src/caller.rs", "run"), name, ReferenceKind::Calls),
        );
    }
}

#[test]
fn rust_reexport_private_uses_reach_only_the_facade_subtree() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        ("src/lib.rs", "pub mod caller;\npub mod facade;\n"),
        (
            "src/facade.rs",
            "pub mod child;\nuse base_kit::numbers::classify;\n",
        ),
        (
            "src/facade/child.rs",
            "pub fn run() -> u32 { crate::facade::classify(1).0 }\n",
        ),
        (
            "src/caller.rs",
            "pub fn run() -> u32 { crate::facade::classify(2).0 }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    resolved(
        &facts,
        (
            ("src/facade/child.rs", "run"),
            "crate::facade::classify",
            ReferenceKind::Calls,
        ),
        (CLASSIFY, QUALIFIED),
    );
    unresolved(
        &facts,
        (
            ("src/caller.rs", "run"),
            "crate::facade::classify",
            ReferenceKind::Calls,
        ),
    );
}

#[test]
fn rust_reexport_chains_and_glob_cycles_stay_bounded() {
    const MANIFEST: &str =
        "[package]\nname = \"chains\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    // Eight facades resolve; a ninth exceeds the hop bound and abstains.
    let mut files = vec![
        ("Cargo.toml".to_owned(), MANIFEST.to_owned()),
        (
            "src/target.rs".to_owned(),
            "pub fn item() {}\n".to_owned(),
        ),
        (
            "src/cycle_a.rs".to_owned(),
            "pub(crate) use crate::cycle_b::*;\n".to_owned(),
        ),
        (
            "src/cycle_b.rs".to_owned(),
            "pub(crate) use crate::cycle_a::*;\n".to_owned(),
        ),
        (
            "src/caller.rs".to_owned(),
            "pub fn within() { crate::f1::item(); }\npub fn beyond() { crate::f0::item(); }\npub fn cycle() { crate::cycle_a::item(); }\n".to_owned(),
        ),
    ];
    let mut root = String::from("pub mod caller;\nmod cycle_a;\nmod cycle_b;\nmod target;\n");
    for facade in 0..9 {
        writeln!(root, "mod f{facade};").unwrap_or_else(|error| panic!("facade module: {error}"));
        let next = if facade == 8 {
            "target".to_owned()
        } else {
            format!("f{}", facade + 1)
        };
        files.push((
            format!("src/f{facade}.rs"),
            format!("pub(crate) use crate::{next}::item;\n"),
        ));
    }
    files.push(("src/lib.rs".to_owned(), root));
    let fixture = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let facts = generation(&fixture);
    resolved(
        &facts,
        (
            ("src/caller.rs", "within"),
            "crate::f1::item",
            ReferenceKind::Calls,
        ),
        (("src/target.rs", "item"), QUALIFIED),
    );
    for (owner, name) in [
        ("beyond", "crate::f0::item"),
        ("cycle", "crate::cycle_a::item"),
    ] {
        unresolved(
            &facts,
            (("src/caller.rs", owner), name, ReferenceKind::Calls),
        );
    }
}

#[test]
fn rust_reexport_item_macros_fence_facade_globs() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        ("src/lib.rs", "pub mod caller;\nmod generated;\nmod plain;\n"),
        // The item macro declares a namesake that shadows the glob's item.
        (
            "src/generated.rs",
            "pub(crate) use base_kit::numbers::*;\nmacro_rules! define_items { ($($name:ident),*) => { $(pub(crate) fn $name(value: u32) -> u32 { value })* }; }\ndefine_items!(classify);\n",
        ),
        // The same glob without an item macro still resolves.
        ("src/plain.rs", "pub(crate) use base_kit::numbers::*;\n"),
        (
            "src/caller.rs",
            "pub fn run() { crate::generated::classify(1); crate::plain::classify(2); }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    resolved(
        &facts,
        (
            ("src/caller.rs", "run"),
            "crate::plain::classify",
            ReferenceKind::Calls,
        ),
        (CLASSIFY, QUALIFIED),
    );
    unresolved(
        &facts,
        (
            ("src/caller.rs", "run"),
            "crate::generated::classify",
            ReferenceKind::Calls,
        ),
    );
}

#[test]
fn rust_reexport_super_and_path_scoped_uses_reach_only_the_facade_subtree() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        ("src/lib.rs", "pub mod caller;\npub mod outer;\n"),
        (
            "src/outer.rs",
            "pub mod facade;\npub fn parent() -> u32 { crate::outer::facade::classify(5).0 + crate::outer::facade::parse(6) }\n",
        ),
        // `pub(super)` and `pub(in path)` bindings keep the module reach of a
        // private `use`, not the crate reach of `pub(crate)`.
        (
            "src/outer/facade.rs",
            "pub mod child;\npub(super) use base_kit::numbers::classify;\npub(in crate::outer) use base_kit::model::parse;\n",
        ),
        (
            "src/outer/facade/child.rs",
            "pub fn run() -> u32 { crate::outer::facade::classify(1).0 + crate::outer::facade::parse(2) }\n",
        ),
        (
            "src/caller.rs",
            "pub fn run() -> u32 { crate::outer::facade::classify(3).0 + crate::outer::facade::parse(4) }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    for (name, target) in [
        ("crate::outer::facade::classify", CLASSIFY),
        ("crate::outer::facade::parse", PARSE),
    ] {
        resolved(
            &facts,
            (
                ("src/outer/facade/child.rs", "run"),
                name,
                ReferenceKind::Calls,
            ),
            (target, QUALIFIED),
        );
        // Rust also admits the parent module, but module reach stays
        // conservative: the facade's own subtree at most.
        for owner in [("src/outer.rs", "parent"), ("src/caller.rs", "run")] {
            unresolved(&facts, (owner, name, ReferenceKind::Calls));
        }
    }
}

#[test]
fn rust_reexport_renamed_bindings_resolve_only_by_their_local_name() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        ("src/lib.rs", "pub mod caller;\nmod facade;\nmod relay;\n"),
        (
            "src/facade.rs",
            "pub(crate) use base_kit::numbers::classify as categorize;\npub(crate) use crate::relay::parse as decode;\n",
        ),
        ("src/relay.rs", "pub(crate) use base_kit::model::*;\n"),
        (
            "src/caller.rs",
            "pub fn renamed() -> u32 { crate::facade::categorize(1).0 + crate::facade::decode(2) }\npub fn original() -> u32 { crate::facade::classify(3).0 + crate::facade::parse(4) }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    // `decode` -> `crate::relay::parse` -> `pub(crate) use base_kit::model::*`.
    for (name, target) in [
        ("crate::facade::categorize", CLASSIFY),
        ("crate::facade::decode", PARSE),
    ] {
        resolved(
            &facts,
            (("src/caller.rs", "renamed"), name, ReferenceKind::Calls),
            (target, QUALIFIED),
        );
    }
    // A renamed binding does not bind the imported item's own name.
    for name in ["crate::facade::classify", "crate::facade::parse"] {
        unresolved(
            &facts,
            (("src/caller.rs", "original"), name, ReferenceKind::Calls),
        );
    }
}

/// An enum is not a module: a glob over its variants names no proven module,
/// so the facade abstains, even for a name only a module glob beside it provides.
#[test]
fn rust_reexport_enum_variant_globs_are_unproven_and_abstain() {
    let mut fixture = FIXTURE.to_vec();
    fixture.extend([
        (
            "src/lib.rs",
            "pub mod caller;\nmod kinds;\nmod mixed;\nmod states;\nmod variants;\n",
        ),
        ("src/kinds.rs", "pub enum Signal { Start(u32), Stop }\n"),
        ("src/variants.rs", "pub(crate) use crate::kinds::Signal::*;\n"),
        (
            "src/mixed.rs",
            "pub(crate) use crate::kinds::Signal::*;\npub(crate) use base_kit::numbers::*;\n",
        ),
        // A relative glob over the facade's own enum.
        (
            "src/states.rs",
            "pub enum Phase { Begin(u32), End }\npub(crate) use Phase::*;\n",
        ),
        (
            "src/caller.rs",
            "pub fn run() { crate::variants::Start(1); crate::mixed::classify(2); crate::states::Begin(3); }\n",
        ),
    ]);
    let facts = generation(&without_replaced(&fixture));
    for name in [
        "crate::variants::Start",
        "crate::mixed::classify",
        "crate::states::Begin",
    ] {
        unresolved(
            &facts,
            (("src/caller.rs", "run"), name, ReferenceKind::Calls),
        );
    }
}

/// Later entries replace earlier fixtures at the same path.
fn without_replaced<'a>(fixture: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut retained: Vec<(&str, &str)> = Vec::new();
    for (path, source) in fixture {
        if let Some(existing) = retained.iter_mut().find(|(existing, _)| existing == path) {
            existing.1 = source;
        } else {
            retained.push((path, source));
        }
    }
    retained
}

fn resolved(
    facts: &CanonicalGenerationFacts,
    source: ((&str, &str), &str, ReferenceKind),
    target: ((&str, &str), &str),
) {
    let ((path, owner), name, kind) = source;
    let ((target_path, target_name), provenance) = target;
    let owner = capability_symbol(facts, path, owner);
    let reference = CapabilityReferenceQuery::new(facts, owner).named(name, kind);
    let symbol = capability_symbol(facts, target_path, target_name);
    assert_eq!(
        reference.target_symbol_id.as_ref(),
        Some(&symbol.symbol_id),
        "{name}: {reference:?}"
    );
    assert_eq!(reference.resolution_provenance, provenance, "{name}");
    assert_eq!(reference.confidence, 1.0, "{name}");
}

fn unresolved(facts: &CanonicalGenerationFacts, source: ((&str, &str), &str, ReferenceKind)) {
    let ((path, owner), name, kind) = source;
    let owner = capability_symbol(facts, path, owner);
    let reference = CapabilityReferenceQuery::new(facts, owner).named(name, kind);
    assert!(
        reference.target_symbol_id.is_none(),
        "{name}: {reference:?}"
    );
}
