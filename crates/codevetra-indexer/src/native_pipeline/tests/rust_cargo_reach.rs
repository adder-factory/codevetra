//! Cargo target ownership, dependency classes and module-local glob fallthrough.
use super::{
    CanonicalGenerationFacts, CapabilityReferenceQuery, ReferenceKind, capability_symbol,
    unqual_resolution::generation,
};

const APP: &str = "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n";
const ENGINE: &str = "[package]\nname='engine'\nversion='0.1.0'\n";
const DEV: &str = "[package]\nname='testing'\nversion='0.1.0'\n";
const BUILD: &str = "[package]\nname='tools'\nversion='0.1.0'\n";
const PEER: &str = "[package]\nname='peer'\nversion='0.1.0'\n";
const ENGINE_LIB: &str = "pub struct Engine; impl Engine { pub fn ordinary(&self) {} }";
const DEV_LIB: &str = "pub struct Dev; impl Dev { pub fn verify(&self) {} }";
const BUILD_LIB: &str = "pub struct Tool; impl Tool { pub fn generate(&self) {} }";
const LIB: &str = "pub struct Local; impl Local { pub fn own_lib(&self) {} }";
const RUN: &str =
    "fn run() { let v = obtain(); v.ordinary(); v.verify(); v.generate(); v.own_lib(); }";

fn target<'a>(
    facts: &'a CanonicalGenerationFacts,
    (file, owner, name): (&str, &str, &str),
    expected: Option<(&str, &str)>,
) -> &'a super::ReferenceInput {
    let caller = capability_symbol(facts, file, owner);
    let call = CapabilityReferenceQuery::new(facts, caller).named(name, ReferenceKind::Calls);
    let expected = expected.map(|(file, name)| &capability_symbol(facts, file, name).symbol_id);
    assert_eq!(
        call.target_symbol_id.as_ref(),
        expected,
        "{file} {owner}: {call:?}"
    );
    if expected.is_some() && name.starts_with("v.") {
        assert_eq!(call.resolution_provenance, "native-dynamic-dispatch");
        assert_eq!(call.confidence, 0.65);
    }
    call
}

fn package_fixture(extra: &str, sources: &[(&str, &str)]) -> CanonicalGenerationFacts {
    let manifest = format!(
        "{APP}\n[dependencies]\nengine={{path='../engine'}}\n[dev-dependencies]\ntesting={{path='../testing'}}\n[build-dependencies]\ntools={{path='../tools'}}\n{extra}"
    );
    let mut files = vec![
        ("app/Cargo.toml", manifest.as_str()),
        ("engine/Cargo.toml", ENGINE),
        ("engine/src/lib.rs", ENGINE_LIB),
        ("testing/Cargo.toml", DEV),
        ("testing/src/lib.rs", DEV_LIB),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", BUILD_LIB),
    ];
    files.extend_from_slice(sources);
    generation(&files)
}

#[test]
fn static_dependency_on_the_repository_root_uses_the_manifest_directory() {
    let child = "[package]\nname='child'\nversion='0.1.0'\n[dependencies]\nroot_alias={package='app',path='..'}\n";
    let facts = generation(&[
        ("Cargo.toml", APP),
        ("src/lib.rs", "pub fn rooted() {}"),
        ("child/Cargo.toml", child),
        ("child/src/lib.rs", "fn run() { root_alias::rooted(); }"),
        ("__root__/Cargo.toml", ENGINE),
        ("__root__/src/lib.rs", "pub fn rooted() {}"),
        ("tests/check.rs", "fn run() { app::rooted(); }"),
    ]);
    for (file, name) in [
        ("child/src/lib.rs", "root_alias::rooted"),
        ("tests/check.rs", "app::rooted"),
    ] {
        target(&facts, (file, "run", name), Some(("src/lib.rs", "rooted")));
    }
}

#[test]
fn static_imports_use_the_declaring_manifest_for_relocated_targets_and_their_modules() {
    let owner = format!(
        "{APP}[[bin]]\nname='worker'\npath='../peer/shared/main.rs'\n[dependencies]\nchoice={{package='engine',path='../engine'}}\n"
    );
    let nearest = format!("{PEER}[dependencies]\nchoice={{package='tools',path='../tools'}}\n");
    let facts = generation(&[
        ("app/Cargo.toml", &owner),
        ("peer/Cargo.toml", &nearest),
        (
            "peer/shared/main.rs",
            "mod child; use choice::pick; fn main() { pick(); }",
        ),
        (
            "peer/shared/child.rs",
            "use choice::pick; pub fn run() { pick(); }",
        ),
        ("engine/Cargo.toml", ENGINE),
        ("engine/src/lib.rs", "pub fn pick() {}"),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", "pub fn pick() {}"),
    ]);
    for (file, owner) in [
        ("peer/shared/main.rs", "main"),
        ("peer/shared/child.rs", "run"),
    ] {
        target(
            &facts,
            (file, owner, "pick"),
            Some(("engine/src/lib.rs", "pick")),
        );
    }
}

#[test]
fn dev_dependencies_reach_test_bench_and_example_files_only() {
    let facts = package_fixture(
        "",
        &[
            ("app/src/lib.rs", RUN),
            ("app/tests/check.rs", RUN),
            ("app/benches/clock.rs", RUN),
            ("app/examples/demo/main.rs", RUN),
        ],
    );
    target(&facts, ("app/src/lib.rs", "run", "v.verify"), None);
    for path in [
        "app/tests/check.rs",
        "app/benches/clock.rs",
        "app/examples/demo/main.rs",
    ] {
        target(
            &facts,
            (path, "run", "v.verify"),
            Some(("testing/src/lib.rs", "Dev::verify")),
        );
        target(
            &facts,
            (path, "run", "v.ordinary"),
            Some(("engine/src/lib.rs", "Engine::ordinary")),
        );
        target(&facts, (path, "run", "v.generate"), None);
    }
}

#[test]
fn cfg_test_dispatch_uses_dev_dependencies_only_inside_test_owned_items() {
    let source = r"
fn normal() { let v = obtain(); v.verify(); }
#[cfg(test)] fn checked() { let v = obtain(); v.verify(); }
#[cfg(test)] mod checks { pub fn nested() { let v = obtain(); v.verify(); } }
mod test_support { pub fn normal() { let v = obtain(); v.verify(); } }
";
    let facts = package_fixture("", &[("app/src/lib.rs", source)]);
    for owner in ["checked", "checks::nested"] {
        target(
            &facts,
            ("app/src/lib.rs", owner, "v.verify"),
            Some(("testing/src/lib.rs", "Dev::verify")),
        );
    }
    for owner in ["normal", "test_support::normal"] {
        target(&facts, ("app/src/lib.rs", owner, "v.verify"), None);
    }
}

#[test]
fn build_script_dispatch_reaches_only_build_dependencies() {
    let facts = package_fixture(
        "[workspace]\nmembers=['member']\n",
        &[
            ("app/src/lib.rs", LIB),
            (
                "app/build.rs",
                "mod build_helper; fn main() { let v=obtain(); v.generate(); v.ordinary(); v.verify(); v.own_lib(); v.peer(); }",
            ),
            ("app/build_helper.rs", RUN),
            ("app/member/Cargo.toml", PEER),
            (
                "app/member/src/lib.rs",
                "pub struct Peer; impl Peer { pub fn peer(&self) {} }",
            ),
        ],
    );
    for (file, owner) in [("app/build.rs", "main"), ("app/build_helper.rs", "run")] {
        target(
            &facts,
            (file, owner, "v.generate"),
            Some(("tools/src/lib.rs", "Tool::generate")),
        );
        for name in ["v.ordinary", "v.verify", "v.own_lib"] {
            target(&facts, (file, owner, name), None);
        }
    }
    target(&facts, ("app/build.rs", "main", "v.peer"), None);
}

#[test]
fn target_specific_dependency_tables_contribute_candidates_without_selecting_a_platform() {
    let extra = r#"
[target.'cfg(unix)'.dependencies]
peer = { path = "../peer" }
[target.'cfg(windows)'.dependencies]
other = { path = "../other" }
[target.'cfg(unix)'.dev-dependencies]
dev_target = { package = "extra", path = "../extra" }
[target.'cfg(unix)'.build-dependencies]
build_target = { package = "builder", path = "../builder" }
"#;
    let src =
        "fn run() { let v=obtain(); v.platform(); v.tied(); v.special_dev(); v.special_build(); }";
    let facts = package_fixture(
        extra,
        &[
            ("app/src/lib.rs", src),
            ("app/tests/check.rs", src),
            ("app/build.rs", src),
            ("peer/Cargo.toml", PEER),
            (
                "peer/src/lib.rs",
                "pub struct Peer; impl Peer { pub fn platform(&self) {} pub fn tied(&self) {} }",
            ),
            (
                "other/Cargo.toml",
                "[package]\nname='other'\nversion='0.1.0'\n",
            ),
            (
                "other/src/lib.rs",
                "pub struct Other; impl Other { pub fn tied(&self) {} }",
            ),
            (
                "extra/Cargo.toml",
                "[package]\nname='extra'\nversion='0.1.0'\n",
            ),
            (
                "extra/src/lib.rs",
                "pub struct Extra; impl Extra { pub fn special_dev(&self) {} }",
            ),
            (
                "builder/Cargo.toml",
                "[package]\nname='builder'\nversion='0.1.0'\n",
            ),
            (
                "builder/src/lib.rs",
                "pub struct Builder; impl Builder { pub fn special_build(&self) {} }",
            ),
        ],
    );
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.platform"),
        Some(("peer/src/lib.rs", "Peer::platform")),
    );
    target(&facts, ("app/src/lib.rs", "run", "v.tied"), None);
    target(&facts, ("app/src/lib.rs", "run", "v.special_dev"), None);
    target(
        &facts,
        ("app/tests/check.rs", "run", "v.special_dev"),
        Some(("extra/src/lib.rs", "Extra::special_dev")),
    );
    target(
        &facts,
        ("app/build.rs", "run", "v.special_build"),
        Some(("builder/src/lib.rs", "Builder::special_build")),
    );
}

#[test]
fn bin_test_example_and_bench_targets_reach_their_own_library() {
    let extra = "[[example]]\nname='custom'\npath='custom/demo.rs'\n";
    let facts = package_fixture(
        extra,
        &[
            ("app/src/lib.rs", LIB),
            ("app/src/bin/worker.rs", RUN),
            ("app/tests/check/main.rs", RUN),
            ("app/examples/example.rs", RUN),
            ("app/benches/once.rs", RUN),
            ("app/custom/demo.rs", RUN),
        ],
    );
    for file in [
        "app/src/bin/worker.rs",
        "app/tests/check/main.rs",
        "app/examples/example.rs",
        "app/benches/once.rs",
        "app/custom/demo.rs",
    ] {
        target(
            &facts,
            (file, "run", "v.own_lib"),
            Some(("app/src/lib.rs", "Local::own_lib")),
        );
    }
}

#[test]
fn workspace_path_dependencies_become_implicit_members_to_a_fixed_point() {
    let app = format!("{APP}[dependencies]\nhelper={{package='engine',path='../internal'}}\n");
    let lib = format!("{ENGINE}[dependencies]\nleaf={{package='tools',path='../leaf'}}\n");
    let facts = generation(&[
        ("group/Cargo.toml", "[workspace]\nmembers=['app','peer']\n"),
        ("group/app/Cargo.toml", &app),
        ("group/app/src/lib.rs", "pub fn app() {}"),
        ("group/internal/Cargo.toml", &lib),
        ("group/internal/src/lib.rs", ENGINE_LIB),
        ("group/leaf/Cargo.toml", BUILD),
        ("group/leaf/src/lib.rs", BUILD_LIB),
        ("group/peer/Cargo.toml", PEER),
        ("group/peer/src/lib.rs", RUN),
    ]);
    target(
        &facts,
        ("group/peer/src/lib.rs", "run", "v.ordinary"),
        Some(("group/internal/src/lib.rs", "Engine::ordinary")),
    );
    target(
        &facts,
        ("group/peer/src/lib.rs", "run", "v.generate"),
        Some(("group/leaf/src/lib.rs", "Tool::generate")),
    );
}

#[test]
fn transitive_dependencies_outside_the_workspace_are_not_dispatch_candidates() {
    let app = format!("{APP}[dependencies]\nengine={{path='../engine'}}\n");
    let lib = format!("{ENGINE}[dependencies]\ntools={{path='../tools'}}\n");
    let facts = generation(&[
        ("app/Cargo.toml", &app),
        ("app/src/lib.rs", RUN),
        ("engine/Cargo.toml", &lib),
        ("engine/src/lib.rs", ENGINE_LIB),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", BUILD_LIB),
    ]);
    target(&facts, ("app/src/lib.rs", "run", "v.generate"), None);
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.ordinary"),
        Some(("engine/src/lib.rs", "Engine::ordinary")),
    );
}

#[test]
fn excluded_and_nested_nonmember_packages_cannot_leak_workspace_dispatch() {
    let app = format!("{APP}[workspace]\nmembers=['members/*']\nexclude=['members/foreign']\n");
    let excluded = format!("{PEER}[dependencies]\ntools={{path='nested'}}\n");
    let facts = generation(&[
        ("group/Cargo.toml", &app),
        ("group/src/lib.rs", RUN),
        ("group/members/foreign/Cargo.toml", &excluded),
        ("group/members/foreign/src/lib.rs", ENGINE_LIB),
        ("group/members/foreign/nested/Cargo.toml", BUILD),
        ("group/members/foreign/nested/src/lib.rs", BUILD_LIB),
    ]);
    for name in ["v.ordinary", "v.generate"] {
        target(&facts, ("group/src/lib.rs", "run", name), None);
    }
}

#[test]
fn pub_self_reexports_reach_the_declaring_module_and_descendants_only() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
pub mod engine { pub fn item() {} }
pub mod facade {
    pub(self) use crate::engine::item as restricted;
    pub fn own() { self::restricted(); }
    pub mod child { pub fn run() { super::restricted(); } }
}
fn parent() { crate::facade::restricted(); }
mod sibling { fn run() { crate::facade::restricted(); } }
",
        ),
    ]);
    for (owner, name) in [
        ("facade::own", "self::restricted"),
        ("facade::child::run", "super::restricted"),
    ] {
        target(
            &facts,
            ("src/lib.rs", owner, name),
            Some(("src/lib.rs", "engine::item")),
        );
    }
    for owner in ["parent", "sibling::run"] {
        target(
            &facts,
            ("src/lib.rs", owner, "crate::facade::restricted"),
            None,
        );
    }
}

#[test]
fn inline_globs_preserve_unique_exports_and_prelude_classification_on_proven_misses() {
    let facts = generation(&[
        ("src/one.rs", "pub fn select() {} pub fn contested() {}"),
        ("src/two.rs", "pub fn other() {} pub fn contested() {}"),
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
pub mod one; pub mod two;
#[cfg(test)] mod checks {
    use crate::one::*; use crate::two::*;
    fn run() { select(); drop(0); std::mem::drop(1); }
}
",
        ),
    ]);
    let call = target(
        &facts,
        ("src/lib.rs", "checks::run", "select"),
        Some(("src/one.rs", "select")),
    );
    assert_eq!(call.resolution_provenance, "native-import-binding");
    assert_eq!(call.confidence, 1.0);
    let caller = capability_symbol(&facts, "src/lib.rs", "checks::run");
    for name in ["drop", "std::mem::drop"] {
        let call = CapabilityReferenceQuery::new(&facts, caller).named(name, ReferenceKind::Calls);
        assert_eq!(
            call.resolution_provenance, "native-rust-intrinsic",
            "{call:?}"
        );
        assert!(call.target_symbol_id.is_none());
    }
}

#[test]
fn conflicting_or_unproven_inline_glob_candidates_still_abstain() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
pub mod one { pub fn select() {} }
pub mod two { pub fn select() {} }
mod ambiguous { use crate::one::*; use crate::two::*; fn run() { select(); } }
mod opaque { use crate::one::*; use unknown::*; fn run() { select(); } }
",
        ),
    ]);
    for owner in ["ambiguous::run", "opaque::run"] {
        target(&facts, ("src/lib.rs", owner, "select"), None);
    }
}

#[test]
fn clean_inline_glob_miss_keeps_a_callable_imported_inside_the_function() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            "pub mod one; pub mod two; pub mod engine; #[cfg(test)] mod checks { use crate::one::*; use crate::two::*; fn run() { use crate::engine::perform; perform(); } }",
        ),
        ("src/one.rs", "pub fn select() {}"),
        ("src/two.rs", "pub fn other() {}"),
        ("src/engine.rs", "pub fn perform() {}"),
    ]);
    let call = target(
        &facts,
        ("src/lib.rs", "checks::run", "perform"),
        Some(("src/engine.rs", "perform")),
    );
    assert_eq!(call.resolution_provenance, "native-import-binding");
    assert_eq!(call.confidence, 1.0);
}

#[test]
fn a_test_only_file_module_and_its_children_can_use_dev_dependencies() {
    let facts = package_fixture(
        "",
        &[
            (
                "app/src/lib.rs",
                r#"#[cfg(test)] mod checks;
#[cfg(any(test, feature="extra"))] mod optional; mod inner_gate;"#,
            ),
            (
                "app/src/checks.rs",
                "pub mod child; fn run() { let v=obtain(); v.verify(); }",
            ),
            ("app/src/checks/child.rs", RUN),
            ("app/src/optional.rs", RUN),
            (
                "app/src/inner_gate.rs",
                "#![cfg(test)] fn run() { let v=obtain(); v.verify(); }",
            ),
        ],
    );
    for file in [
        "app/src/checks.rs",
        "app/src/checks/child.rs",
        "app/src/inner_gate.rs",
    ] {
        target(
            &facts,
            (file, "run", "v.verify"),
            Some(("testing/src/lib.rs", "Dev::verify")),
        );
    }
    target(&facts, ("app/src/optional.rs", "run", "v.verify"), None);
}

#[test]
fn inherited_dev_and_build_dependencies_obey_the_calling_context() {
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app']\n[workspace.dependencies]\ncheck={package='testing',path='../testing'}\nsetup={package='tools',path='../tools'}\n",
        ),
        (
            "group/app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\nbuild='custom/setup.rs'\n[target.'cfg(unix)'.dev-dependencies]\ncheck.workspace=true\n[build-dependencies]\nsetup.workspace=true\n",
        ),
        ("group/app/custom/setup.rs", RUN),
        ("group/app/build.rs", RUN),
        ("group/app/src/lib.rs", RUN),
        ("group/app/examples/demo.rs", RUN),
        ("testing/Cargo.toml", DEV),
        ("testing/src/lib.rs", DEV_LIB),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", BUILD_LIB),
    ]);
    target(
        &facts,
        ("group/app/custom/setup.rs", "run", "v.generate"),
        Some(("tools/src/lib.rs", "Tool::generate")),
    );
    target(
        &facts,
        ("group/app/examples/demo.rs", "run", "v.verify"),
        Some(("testing/src/lib.rs", "Dev::verify")),
    );
    for file in ["group/app/build.rs", "group/app/src/lib.rs"] {
        for name in ["v.verify", "v.generate"] {
            target(&facts, (file, "run", name), None);
        }
    }
}

#[test]
fn an_excluded_path_dependency_stays_direct_without_joining_its_callers_workspace() {
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','peer']\nexclude=['private']\n",
        ),
        (
            "group/app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nprivate={package='engine',path='../private'}\n",
        ),
        ("group/app/src/lib.rs", RUN),
        ("group/peer/Cargo.toml", PEER),
        ("group/peer/src/lib.rs", RUN),
        (
            "group/private/Cargo.toml",
            "[package]\nname='engine'\nversion='0.1.0'\n[dependencies]\nchild={package='tools',path='child'}\n",
        ),
        ("group/private/src/lib.rs", ENGINE_LIB),
        ("group/private/child/Cargo.toml", BUILD),
        ("group/private/child/src/lib.rs", BUILD_LIB),
    ]);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.ordinary"),
        Some(("group/private/src/lib.rs", "Engine::ordinary")),
    );
    target(&facts, ("group/app/src/lib.rs", "run", "v.generate"), None);
    target(&facts, ("group/peer/src/lib.rs", "run", "v.ordinary"), None);
    target(&facts, ("group/peer/src/lib.rs", "run", "v.generate"), None);
}

#[test]
fn the_static_compatibility_tier_cannot_restore_a_relocated_targets_foreign_dependency() {
    let app = format!("{APP}[[bin]]\nname='worker'\npath='../peer/custom/worker.rs'\n");
    let peer = format!("{PEER}[dependencies]\nengine={{path='../engine'}}\n");
    let facts = generation(&[
        ("app/Cargo.toml", &app),
        ("peer/Cargo.toml", &peer),
        ("engine/Cargo.toml", ENGINE),
        ("engine/src/lib.rs", "pub fn foreign() {}"),
        (
            "peer/custom/worker.rs",
            "use engine::foreign; fn main() { foreign(); }",
        ),
    ]);
    target(&facts, ("peer/custom/worker.rs", "main", "foreign"), None);
}

#[test]
fn disabled_or_replaced_automatic_targets_do_not_acquire_dependency_scope() {
    let manifest = "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\nbuild=false\nautobenches=false\n[[example]]\nname='demo'\npath='custom/run.rs'\n[dev-dependencies]\ntesting={path='../testing'}\n[build-dependencies]\ntools={path='../tools'}\n";
    let facts = generation(&[
        ("app/Cargo.toml", manifest),
        ("app/src/lib.rs", LIB),
        ("app/build.rs", RUN),
        ("app/benches/unused.rs", RUN),
        ("app/examples/demo.rs", RUN),
        ("app/custom/run.rs", RUN),
        ("testing/Cargo.toml", DEV),
        ("testing/src/lib.rs", DEV_LIB),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", BUILD_LIB),
    ]);
    target(
        &facts,
        ("app/custom/run.rs", "run", "v.verify"),
        Some(("testing/src/lib.rs", "Dev::verify")),
    );
    for file in [
        "app/build.rs",
        "app/benches/unused.rs",
        "app/examples/demo.rs",
    ] {
        for name in ["v.generate", "v.verify", "v.own_lib"] {
            target(&facts, (file, "run", name), None);
        }
    }
}

#[test]
fn test_only_library_methods_are_hidden_from_production_and_separate_test_targets() {
    let source = "pub struct Local; impl Local { #[cfg(test)] pub fn case_method(&self) {} } fn production() { let v=obtain(); v.case_method(); } #[cfg(test)] fn checked() { let v=obtain(); v.case_method(); }";
    let facts = package_fixture(
        "",
        &[
            ("app/src/lib.rs", source),
            (
                "app/tests/api.rs",
                "fn run() { let v=obtain(); v.case_method(); }",
            ),
        ],
    );
    target(
        &facts,
        ("app/src/lib.rs", "production", "v.case_method"),
        None,
    );
    target(&facts, ("app/tests/api.rs", "run", "v.case_method"), None);
    // A separate module in the same unit-test build can use the method.
    let lib = "pub mod caller; pub struct Local; impl Local { #[cfg(test)] pub fn case_method(&self) {} }";
    let facts = package_fixture(
        "",
        &[
            ("app/src/lib.rs", lib),
            (
                "app/src/caller.rs",
                "#[cfg(test)] fn run() { let v=obtain(); v.case_method(); }",
            ),
        ],
    );
    target(
        &facts,
        ("app/src/caller.rs", "run", "v.case_method"),
        Some(("app/src/lib.rs", "Local::case_method")),
    );
}

#[test]
fn a_proven_glob_miss_cannot_redirect_a_rust_prelude_call_to_a_project_namesake() {
    let facts = generation(&[
        (
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\ndrop={package='tools',path='tools'}\n",
        ),
        ("tools/Cargo.toml", BUILD),
        ("tools/src/lib.rs", BUILD_LIB),
        (
            "src/lib.rs",
            "mod outside; mod empty {} mod client { use crate::empty::*; fn run() { drop(1); } }",
        ),
        ("src/outside.rs", "pub fn drop(_: u32) {}"),
    ]);
    let caller = capability_symbol(&facts, "src/lib.rs", "client::run");
    let site = CapabilityReferenceQuery::new(&facts, caller).named("drop", ReferenceKind::Calls);
    assert!(site.target_symbol_id.is_none(), "{site:?}");
    assert_eq!(site.resolution_provenance, "native-rust-intrinsic");
}

#[test]
fn an_explicit_dev_target_sharing_the_auto_binary_uses_their_common_dependency_scope() {
    let facts = package_fixture(
        "[[example]]\nname='demo'\npath='src/main.rs'\n",
        &[("app/src/lib.rs", LIB), ("app/src/main.rs", RUN)],
    );
    target(
        &facts,
        ("app/src/main.rs", "run", "v.ordinary"),
        Some(("engine/src/lib.rs", "Engine::ordinary")),
    );
    for name in ["v.verify", "v.generate"] {
        target(&facts, ("app/src/main.rs", "run", name), None);
    }
}

#[test]
fn an_excluded_directory_blocks_implicit_membership_of_directly_referenced_descendants() {
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','peer','private/explicit']\nexclude=['private']\n",
        ),
        (
            "group/app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nengine={path='../private/nested'}\ntools={path='../private_sibling'}\n",
        ),
        ("group/app/src/lib.rs", RUN),
        ("group/peer/Cargo.toml", PEER),
        ("group/peer/src/lib.rs", RUN),
        ("group/private/nested/Cargo.toml", ENGINE),
        ("group/private/nested/src/lib.rs", ENGINE_LIB),
        ("group/private_sibling/Cargo.toml", BUILD),
        ("group/private_sibling/src/lib.rs", BUILD_LIB),
        ("group/private/explicit/Cargo.toml", DEV),
        ("group/private/explicit/src/lib.rs", DEV_LIB),
    ]);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.ordinary"),
        Some(("group/private/nested/src/lib.rs", "Engine::ordinary")),
    );
    target(&facts, ("group/peer/src/lib.rs", "run", "v.ordinary"), None);
    target(
        &facts,
        ("group/peer/src/lib.rs", "run", "v.generate"),
        Some(("group/private_sibling/src/lib.rs", "Tool::generate")),
    );
    target(
        &facts,
        ("group/peer/src/lib.rs", "run", "v.verify"),
        Some(("group/private/explicit/src/lib.rs", "Dev::verify")),
    );
}

#[test]
fn external_path_dependency_with_the_same_explicit_workspace_can_become_a_member() {
    let facts = generation(&[
        ("group/Cargo.toml", "[workspace]\nmembers=['app','peer']\n"),
        (
            "group/app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nengine={path='../../engine'}\n",
        ),
        ("group/app/src/lib.rs", RUN),
        ("group/peer/Cargo.toml", PEER),
        ("group/peer/src/lib.rs", RUN),
        (
            "engine/Cargo.toml",
            "[package]\nname='engine'\nversion='0.1.0'\nworkspace='../group'\n",
        ),
        ("engine/src/lib.rs", ENGINE_LIB),
    ]);
    target(
        &facts,
        ("group/peer/src/lib.rs", "run", "v.ordinary"),
        Some(("engine/src/lib.rs", "Engine::ordinary")),
    );
}

#[test]
fn relocated_target_children_use_the_owning_cargo_macro_namespace() {
    for shadowed in [true, false] {
        let alias = "[dependencies]\nstd={package='tools',path='../tools'}\n";
        let owner = format!(
            "{APP}[[bin]]\nname='worker'\npath='../peer/shared/main.rs'\n{}",
            if shadowed { alias } else { "" }
        );
        let nearest = format!("{PEER}{}", if shadowed { "" } else { alias });
        let facts = generation(&[
            ("app/Cargo.toml", &owner),
            ("peer/Cargo.toml", &nearest),
            ("tools/Cargo.toml", BUILD),
            (
                "tools/src/lib.rs",
                "#[macro_export] macro_rules! compile_error { () => { fn helper() {} } }",
            ),
            ("peer/shared/main.rs", "mod api; mod child; fn main() {}"),
            ("peer/shared/api.rs", "pub fn helper() {}"),
            ("peer/shared/decoy.rs", "pub fn helper() {}"),
            (
                "peer/shared/child.rs",
                "std::compile_error!(); use crate::api::helper; pub fn run() { helper(); }",
            ),
        ]);
        target(
            &facts,
            ("peer/shared/child.rs", "run", "helper"),
            (!shadowed).then_some(("peer/shared/api.rs", "helper")),
        );
    }
}

#[test]
fn inherited_edition_controls_automatic_examples_alongside_declared_targets() {
    for (edition, allow) in [("2024", true), ("2015", false)] {
        let root =
            format!("[workspace]\nmembers=['app']\n[workspace.package]\nedition='{edition}'\n");
        let app = "[package]\nname='app'\nversion='0.1.0'\nedition.workspace=true\n[[example]]\nname='custom'\npath='custom.rs'\n[dev-dependencies]\ntesting={path='../../testing'}\n";
        let facts = generation(&[
            ("group/Cargo.toml", &root),
            ("group/app/Cargo.toml", app),
            ("group/app/src/lib.rs", LIB),
            ("group/app/custom.rs", RUN),
            ("group/app/examples/other.rs", RUN),
            ("testing/Cargo.toml", DEV),
            ("testing/src/lib.rs", DEV_LIB),
        ]);
        target(
            &facts,
            ("group/app/examples/other.rs", "run", "v.verify"),
            allow.then_some(("testing/src/lib.rs", "Dev::verify")),
        );
        target(
            &facts,
            ("group/app/examples/other.rs", "run", "v.own_lib"),
            allow.then_some(("group/app/src/lib.rs", "Local::own_lib")),
        );
        target(
            &facts,
            ("group/app/custom.rs", "run", "v.verify"),
            Some(("testing/src/lib.rs", "Dev::verify")),
        );
    }
}

#[test]
fn relocated_integration_tests_and_their_modules_resolve_the_owning_library() {
    let owner = format!("{APP}[[test]]\nname='case'\npath='../peer/check/main.rs'\n");
    let facts = generation(&[
        ("app/Cargo.toml", &owner),
        ("app/src/lib.rs", "pub fn exported() {}"),
        ("peer/Cargo.toml", PEER),
        ("peer/src/lib.rs", "pub fn exported() {}"),
        (
            "peer/check/main.rs",
            "mod inner; fn run() { ::app::exported(); }",
        ),
        ("peer/check/inner.rs", "fn run() { ::app::exported(); }"),
    ]);
    for file in ["peer/check/main.rs", "peer/check/inner.rs"] {
        target(
            &facts,
            (file, "run", "::app::exported"),
            Some(("app/src/lib.rs", "exported")),
        );
    }
}

#[test]
fn an_inner_block_import_shadows_the_prelude_only_inside_its_block() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        ("src/outside.rs", "pub fn drop(_: u32) {}"),
        (
            "src/lib.rs",
            "mod outside; mod empty {} mod client { use crate::empty::*; fn run() { { use crate::outside::drop; drop(1); } drop(2); } }",
        ),
    ]);
    let caller = capability_symbol(&facts, "src/lib.rs", "client::run");
    let expected = capability_symbol(&facts, "src/outside.rs", "drop");
    let mut calls = facts
        .references()
        .iter()
        .filter(|r| {
            r.owner_symbol_id.as_ref() == Some(&caller.symbol_id)
                && r.reference_kind == "calls"
                && r.reference_name == "drop"
        })
        .collect::<Vec<_>>();
    calls.sort_by_key(|r| r.start_byte);
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].target_symbol_id.as_ref(),
        Some(&expected.symbol_id)
    );
    assert_eq!(calls[1].target_symbol_id, None);
    assert_eq!(calls[1].resolution_provenance, "native-rust-intrinsic");
}

#[test]
fn proven_glob_misses_yield_to_evidence_without_project_wide_namesake_calls() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/outside.rs",
            "pub fn elsewhere() {} pub struct Default; impl Default { pub fn default() -> u32 { 0 } }",
        ),
        (
            "src/lib.rs",
            "pub mod outside; pub mod empty {} mod client { use crate::empty::*; fn run() -> u32 { elsewhere(); Default::default() } }",
        ),
    ]);
    for name in ["elsewhere", "Default::default"] {
        target(&facts, ("src/lib.rs", "client::run", name), None);
    }
}

#[test]
fn block_imports_beat_enclosing_module_items_and_keep_nearer_callable_parameters() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
mod empty {}
pub mod engine { pub fn pick(_: u32) {} }
mod client {
    use crate::empty::*;
    fn pick(_: u32) {}
    fn caller() { { use crate::engine::pick; pick(1); } pick(2); }
    fn parameter(pick: fn(u32)) { pick(3); }
}
",
        ),
    ]);
    let caller = capability_symbol(&facts, "src/lib.rs", "client::caller");
    let mut calls = facts
        .references()
        .iter()
        .filter(|r| {
            r.owner_symbol_id.as_ref() == Some(&caller.symbol_id)
                && r.reference_kind == "calls"
                && r.reference_name == "pick"
        })
        .collect::<Vec<_>>();
    calls.sort_by_key(|r| r.start_byte);
    assert_eq!(calls.len(), 2);
    for (site, name) in calls.iter().zip(["engine::pick", "client::pick"]) {
        assert_eq!(
            site.target_symbol_id.as_ref(),
            Some(&capability_symbol(&facts, "src/lib.rs", name).symbol_id),
            "{site:?}"
        );
    }
    target(
        &facts,
        ("src/lib.rs", "client::parameter", "pick"),
        Some(("src/lib.rs", "client::parameter::pick")),
    );
}

#[test]
fn nearer_block_globs_are_checked_before_outer_block_named_imports() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
pub mod first { pub fn f() {} } pub mod second { pub fn f() {} } pub mod empty {}
mod client {
    use crate::empty::*;
    fn closer() { use crate::first::f; { use crate::second::*; f(); } }
    fn missing() { use crate::first::f; { use crate::empty::*; f(); } }
    fn opaque() { use crate::first::f; { use unknown::*; f(); } }
    fn explicit() { { use unknown::*; use crate::second::f; f(); } }
}
",
        ),
    ]);
    for (caller, dest) in [
        ("closer", Some("second::f")),
        ("missing", Some("first::f")),
        ("opaque", None),
        ("explicit", Some("second::f")),
    ] {
        target(
            &facts,
            ("src/lib.rs", &format!("client::{caller}"), "f"),
            dest.map(|name| ("src/lib.rs", name)),
        );
    }
}

#[test]
fn a_nested_block_import_shadows_an_outer_parameter_only_until_the_block_ends() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
mod empty {}
pub mod engine { pub fn pick(_: u32) {} }
mod client {
    use crate::empty::*;
    fn run(pick: fn(u32)) { { use crate::engine::pick; pick(1); } pick(2); }
}
",
        ),
    ]);
    let caller = capability_symbol(&facts, "src/lib.rs", "client::run");
    let mut calls = facts
        .references()
        .iter()
        .filter(|r| {
            r.owner_symbol_id.as_ref() == Some(&caller.symbol_id)
                && r.reference_kind == "calls"
                && r.reference_name == "pick"
        })
        .collect::<Vec<_>>();
    calls.sort_by_key(|r| r.start_byte);
    assert_eq!(calls.len(), 2);
    for (site, name) in calls.iter().zip(["engine::pick", "client::run::pick"]) {
        assert_eq!(
            site.target_symbol_id.as_ref(),
            Some(&capability_symbol(&facts, "src/lib.rs", name).symbol_id),
            "{site:?}"
        );
    }
}

#[test]
fn block_imports_preserve_closer_local_items_and_expire_sibling_locals() {
    let facts = generation(&[
        ("Cargo.toml", APP),
        (
            "src/lib.rs",
            r"
mod empty {}
pub mod engine { pub fn pick(_: u32) {} }
mod client {
    use crate::empty::*;
    fn functions() { use crate::engine::pick; { fn pick(_: u32) {} pick(1); } pick(2); }
    fn outer_let() { let pick = |_: u32| {}; { use crate::engine::pick; pick(3); } }
    fn local_let() { use crate::engine::pick; { let pick = |_: u32| {}; pick(4); } pick(5); }
}
",
        ),
    ]);
    let imported = capability_symbol(&facts, "src/lib.rs", "engine::pick");
    let inside = capability_symbol(&facts, "src/lib.rs", "client::functions::pick");
    for (owner, local) in [
        ("client::functions", Some(&inside.symbol_id)),
        ("client::local_let", None),
    ] {
        let caller = capability_symbol(&facts, "src/lib.rs", owner);
        let mut calls = facts
            .references()
            .iter()
            .filter(|r| {
                r.owner_symbol_id.as_ref() == Some(&caller.symbol_id)
                    && r.reference_kind == "calls"
                    && r.reference_name == "pick"
            })
            .collect::<Vec<_>>();
        calls.sort_by_key(|r| r.start_byte);
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].target_symbol_id.as_ref(),
            local,
            "{owner}: {:?}",
            calls[0]
        );
        assert_eq!(
            calls[1].target_symbol_id.as_ref(),
            Some(&imported.symbol_id),
            "{owner}: {:?}",
            calls[1]
        );
    }
    target(
        &facts,
        ("src/lib.rs", "client::outer_let", "pick"),
        Some(("src/lib.rs", "engine::pick")),
    );
}

#[test]
fn a_literal_workspace_member_does_not_admit_its_excluded_vendored_dependency_to_peers() {
    let facts = generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers=['crates/foo','crates/peer']\nexclude=['crates/foo/vendored']\ndefault-members=['crates/foo']\n",
        ),
        (
            "crates/foo/Cargo.toml",
            "[package]\nname='foo'\nversion='0.1.0'\n[dependencies]\nengine={path='vendored'}\n",
        ),
        (
            "crates/foo/src/lib.rs",
            "fn run() { let v=obtain(); v.ordinary(); v.peer(); }",
        ),
        ("crates/foo/vendored/Cargo.toml", ENGINE),
        ("crates/foo/vendored/src/lib.rs", ENGINE_LIB),
        ("crates/peer/Cargo.toml", PEER),
        (
            "crates/peer/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn peer(&self) {} } fn run() { let v=obtain(); v.ordinary(); }",
        ),
    ]);
    target(
        &facts,
        ("crates/foo/src/lib.rs", "run", "v.ordinary"),
        Some(("crates/foo/vendored/src/lib.rs", "Engine::ordinary")),
    );
    target(
        &facts,
        ("crates/foo/src/lib.rs", "run", "v.peer"),
        Some(("crates/peer/src/lib.rs", "Peer::peer")),
    );
    target(
        &facts,
        ("crates/peer/src/lib.rs", "run", "v.ordinary"),
        None,
    );
}

#[test]
fn cargo_manifest_member_edges_honor_excluded_subtrees_and_exact_member_overrides() {
    let facts = generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers=['crates/*','crates/foo/bundled/*','crates/foo/bundled/allowed','crates/*/kept']\nexclude=['crates/foo/bundled','crates/foo/bundled/allowed','crates/skip?','crates/literal[ab]','crates/named/Cargo.toml','crates/missing/../plain']\n",
        ),
        ("crates/foo/Cargo.toml", APP),
        ("crates/skip1/Cargo.toml", DEV),
        ("crates/skip1/kept/Cargo.toml", BUILD),
        ("crates/literal[ab]/Cargo.toml", ENGINE),
        ("crates/literal[ab]/kept/Cargo.toml", BUILD),
        ("crates/literala/Cargo.toml", PEER),
        ("crates/named/Cargo.toml", APP),
        ("crates/plain/Cargo.toml", APP),
        ("crates/foo/bundled/hidden/Cargo.toml", ENGINE),
        ("crates/foo/bundled/allowed/Cargo.toml", PEER),
        ("crates/foo/src/lib.rs", LIB),
        ("crates/foo/bundled/hidden/src/lib.rs", ENGINE_LIB),
        (
            "crates/foo/bundled/allowed/src/lib.rs",
            "pub fn exported() {}",
        ),
    ]);
    let member = |pattern| {
        capability_symbol(
            &facts,
            "Cargo.toml",
            &format!("Cargo.toml::manifest-workspace-member-cargo::.::pattern::{pattern}"),
        )
    };
    let package = |directory, name| {
        capability_symbol(
            &facts,
            &format!("{directory}/Cargo.toml"),
            &format!(
                "{directory}/Cargo.toml::manifest-package-cargo::{name}::manifest-dir::{directory}"
            ),
        )
    };
    let linked = |pattern, directory, name| {
        let source = member(pattern);
        let target = package(directory, name);
        facts.edges().iter().any(|edge| {
            edge.source_symbol_id == source.symbol_id
                && edge.target_symbol_id == target.symbol_id
                && edge.provenance == super::MANIFEST_WORKSPACE_PROVENANCE
        })
    };
    assert!(linked("crates/*", "crates/foo", "app"));
    assert!(linked("crates/*", "crates/skip1", "testing"));
    assert!(linked("crates/*/kept", "crates/skip1/kept", "tools"));
    assert!(!linked("crates/*", "crates/literal[ab]", "engine"));
    assert!(!linked("crates/*/kept", "crates/literal[ab]/kept", "tools"));
    assert!(linked("crates/*", "crates/literala", "peer"));
    assert!(!linked("crates/*", "crates/named", "app"));
    assert!(linked("crates/*", "crates/plain", "app"));
    assert!(!linked("crates/*", "crates/foo/bundled/hidden", "engine"));
    assert!(!linked(
        "crates/foo/bundled/*",
        "crates/foo/bundled/hidden",
        "engine"
    ));
    for pattern in ["crates/foo/bundled/*", "crates/foo/bundled/allowed"] {
        assert!(linked(pattern, "crates/foo/bundled/allowed", "peer"));
    }
}

#[test]
fn an_exactly_listed_package_can_also_be_named_in_exclude() {
    let facts = generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers=['app','peer']\nexclude=['app']\n",
        ),
        ("app/Cargo.toml", ENGINE),
        ("app/src/lib.rs", ENGINE_LIB),
        ("peer/Cargo.toml", PEER),
        ("peer/src/lib.rs", RUN),
    ]);
    target(
        &facts,
        ("peer/src/lib.rs", "run", "v.ordinary"),
        Some(("app/src/lib.rs", "Engine::ordinary")),
    );
}

#[test]
fn a_literal_member_directory_cannot_match_the_root_manifest_identity_marker() {
    let manifest = format!("{APP}[workspace]\nmembers=['__root__']\n");
    let facts = generation(&[("Cargo.toml", &manifest), ("__root__/Cargo.toml", ENGINE)]);
    let member = capability_symbol(
        &facts,
        "Cargo.toml",
        "Cargo.toml::manifest-workspace-member-cargo::.::pattern::__root__",
    );
    let root = capability_symbol(
        &facts,
        "Cargo.toml",
        "Cargo.toml::manifest-package-cargo::app::manifest-dir::__root__",
    );
    let child = capability_symbol(
        &facts,
        "__root__/Cargo.toml",
        "__root__/Cargo.toml::manifest-package-cargo::engine::manifest-dir::__root__",
    );
    let destinations = facts
        .edges()
        .iter()
        .filter(|edge| {
            edge.source_symbol_id == member.symbol_id
                && edge.provenance == super::MANIFEST_WORKSPACE_PROVENANCE
        })
        .map(|edge| &edge.target_symbol_id)
        .collect::<Vec<_>>();
    assert!(destinations.contains(&&child.symbol_id));
    assert!(!destinations.contains(&&root.symbol_id));
}

#[test]
fn path_dependency_globs_follow_external_reexports_and_fence_project_namesakes() {
    let app = format!("{APP}[dependencies]\nfacade={{path='../provider'}}\n");
    let provider = "[package]\nname='facade'\nversion='0.1.0'\n[dependencies]\nengine={path='../engine'}\nregistry_only='1'\n";
    let facts = generation(&[
        ("app/Cargo.toml", &app),
        (
            "app/src/lib.rs",
            "#[cfg(test)] mod checks { use facade::*; fn run() { exported(); unavailable(); absent(); } }",
        ),
        ("provider/Cargo.toml", provider),
        (
            "provider/src/lib.rs",
            "pub use engine::api::exported; pub use registry_only::unavailable;",
        ),
        ("engine/Cargo.toml", ENGINE),
        ("engine/src/lib.rs", "pub mod api { pub fn exported() {} }"),
        ("decoy/Cargo.toml", PEER),
        (
            "decoy/src/lib.rs",
            "pub fn exported() {} pub fn unavailable() {} pub fn absent() {}",
        ),
    ]);
    let call = target(
        &facts,
        ("app/src/lib.rs", "checks::run", "exported"),
        Some(("engine/src/lib.rs", "api::exported")),
    );
    assert_eq!(call.resolution_provenance, "native-import-binding");
    assert_eq!(call.confidence, 1.0);
    for name in ["unavailable", "absent"] {
        target(&facts, ("app/src/lib.rs", "checks::run", name), None);
    }
}

#[test]
fn a_parent_traversal_across_a_glob_cannot_create_a_literal_workspace_override() {
    assert_workspace_dependency_reach(
        ("crates/*/../vendored", "crates/vendored", "crates/vendored"),
        false,
    );
}

#[test]
fn a_glob_spelling_in_a_cargo_exclusion_keeps_differently_named_members_reachable() {
    assert_workspace_dependency_reach(
        (
            "crates/**/vendored",
            "crates/**/../vendored",
            "crates/nested/vendored",
        ),
        true,
    );
}

fn assert_workspace_dependency_reach(
    (member, exclusion, directory): (&str, &str, &str),
    peer_reaches: bool,
) {
    let workspace = format!(
        "[workspace]\nmembers=['app','peer','helpers/*','{member}']\nexclude=['{exclusion}']\n"
    );
    let app = format!("{APP}[dependencies]\nengine={{path='../{directory}'}}\n");
    let manifest = format!("{directory}/Cargo.toml");
    let library = format!("{directory}/src/lib.rs");
    let facts = generation(&[
        ("Cargo.toml", &workspace),
        ("app/Cargo.toml", &app),
        (
            "app/src/lib.rs",
            "fn run() { let v=obtain(); v.ordinary(); v.peer(); v.generate(); }",
        ),
        ("peer/Cargo.toml", PEER),
        (
            "peer/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn peer(&self) {} } fn run() { let v=obtain(); v.ordinary(); }",
        ),
        ("helpers/kept/Cargo.toml", BUILD),
        ("helpers/kept/src/lib.rs", BUILD_LIB),
        (&manifest, ENGINE),
        (&library, ENGINE_LIB),
    ]);
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.ordinary"),
        Some((&library, "Engine::ordinary")),
    );
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.peer"),
        Some(("peer/src/lib.rs", "Peer::peer")),
    );
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.generate"),
        Some(("helpers/kept/src/lib.rs", "Tool::generate")),
    );
    target(
        &facts,
        ("peer/src/lib.rs", "run", "v.ordinary"),
        peer_reaches.then_some((library.as_str(), "Engine::ordinary")),
    );
    let package = capability_symbol(
        &facts,
        &manifest,
        &format!("{manifest}::manifest-package-cargo::engine::manifest-dir::{directory}"),
    );
    assert_eq!(
        facts.edges().iter().any(|edge| {
            edge.provenance == super::MANIFEST_WORKSPACE_PROVENANCE
                && edge.target_symbol_id == package.symbol_id
        }),
        peer_reaches
    );
}

#[test]
fn a_possible_workspace_member_and_its_path_dependency_veto_namesake_dispatch() {
    let possible = format!("{PEER}[dependencies]\ntools={{path='../leaf'}}\n");
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','known','options/anchor*/../maybe']\nexclude=['options/excluded/maybe']\n",
        ),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "pub struct Local; impl Local { pub fn local(&self) {} } fn run() { let v=obtain(); v.shared(); v.local(); v.indirect(); v.only_maybe(); v.stable(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn indirect(&self) {} pub fn stable(&self) {} }",
        ),
        (
            "group/options/anchor-folder/src/lib.rs",
            "pub fn marker() {}",
        ),
        ("group/options/maybe/Cargo.toml", &possible),
        (
            "group/options/maybe/src/lib.rs",
            "pub struct Maybe; impl Maybe { pub fn shared(&self) {} pub fn local(&self) {} pub fn only_maybe(&self) {} }",
        ),
        ("group/options/leaf/Cargo.toml", BUILD),
        (
            "group/options/leaf/src/lib.rs",
            "pub struct Leaf; impl Leaf { pub fn indirect(&self) {} }",
        ),
        ("group/options/excluded/maybe/Cargo.toml", DEV),
        (
            "group/options/excluded/maybe/src/lib.rs",
            "pub struct Excluded; impl Excluded { pub fn stable(&self) {} }",
        ),
        ("other/Cargo.toml", "[workspace]\nmembers=['member']\n"),
        ("other/member/Cargo.toml", ENGINE),
        (
            "other/member/src/lib.rs",
            "pub struct Other; impl Other { pub fn stable(&self) {} }",
        ),
    ]);
    let caller = "group/app/src/lib.rs";
    for name in ["v.shared", "v.local", "v.indirect", "v.only_maybe"] {
        target(&facts, (caller, "run", name), None);
    }
    target(
        &facts,
        (caller, "run", "v.stable"),
        Some(("group/known/src/lib.rs", "Known::stable")),
    );
}

#[test]
fn unknown_workspace_membership_can_veto_a_direct_dependency_namesake() {
    let app = format!("{APP}[dependencies]\nengine={{path='../../known'}}\n");
    let facts = generation(&[
        ("group/Cargo.toml", "[workspace]\nmembers='unknown'\n"),
        ("group/app/Cargo.toml", &app),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.proven(); v.only_maybe(); }",
        ),
        ("group/maybe/Cargo.toml", PEER),
        (
            "group/maybe/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn shared(&self) {} pub fn only_maybe(&self) {} }",
        ),
        ("known/Cargo.toml", ENGINE),
        (
            "known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn proven(&self) {} }",
        ),
    ]);
    for name in ["v.shared", "v.only_maybe"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.proven"),
        Some(("known/src/lib.rs", "Known::proven")),
    );
}

#[test]
fn an_unidentified_declared_workspace_can_only_block_a_namesake() {
    let facts = generation(&[
        ("group/Cargo.toml", "[workspace]\nmembers=['app','known']\n"),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.only_unknown(); v.stable(); v.receiver(); v.associated_only(); v.typed(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn stable(&self) {} pub fn receiver(&self) {} pub fn typed(&self) {} }",
        ),
        (
            "unplaced/Cargo.toml",
            "[package]\nname='unplaced'\nversion='0.1.0'\nworkspace=true\n",
        ),
        (
            "unplaced/src/lib.rs",
            "pub struct Unplaced; impl Unplaced { pub fn shared(&self) {} pub fn only_unknown(&self) {} pub(crate) fn stable(&self) {} pub fn receiver() {} pub fn associated_only() {} pub fn typed(self: Box<Self>) {} }",
        ),
    ]);
    for name in ["v.shared", "v.only_unknown", "v.associated_only", "v.typed"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("group/known/src/lib.rs", "Known::stable")),
    );
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.receiver"),
        Some(("group/known/src/lib.rs", "Known::receiver")),
    );
}

#[test]
fn a_proven_dev_dependency_remains_selectable_beside_possible_workspace_inheritance() {
    let app = format!(
        "{APP}[dependencies]\nengine.workspace=true\n[dev-dependencies]\nalias={{package='engine',path='../../../external'}}\n"
    );
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['options/anchor*/../maybe']\n[workspace.dependencies]\nengine={path='../external'}\n",
        ),
        ("group/options/anchor-dir/src/lib.rs", "pub fn marker() {}"),
        ("group/options/maybe/Cargo.toml", &app),
        ("group/options/maybe/src/lib.rs", RUN),
        ("group/options/maybe/tests/check.rs", RUN),
        ("external/Cargo.toml", ENGINE),
        ("external/src/lib.rs", ENGINE_LIB),
    ]);
    target(
        &facts,
        ("group/options/maybe/src/lib.rs", "run", "v.ordinary"),
        None,
    );
    target(
        &facts,
        ("group/options/maybe/tests/check.rs", "run", "v.ordinary"),
        Some(("external/src/lib.rs", "Engine::ordinary")),
    );
}

#[test]
fn a_package_with_an_unresolved_workspace_pointer_can_bring_a_local_namesake_into_scope() {
    let pointer = format!("../{}", "./".repeat(520));
    let maybe = format!("{PEER}workspace='{pointer}'\n[dependencies]\nleaf={{path='../leaf'}}\n");
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','known','maybe']\n",
        ),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.stable(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn stable(&self) {} }",
        ),
        ("group/maybe/Cargo.toml", &maybe),
        ("group/maybe/src/lib.rs", "pub fn marker() {}"),
        (
            "group/leaf/Cargo.toml",
            "[package]\nname='leaf'\nversion='0.1.0'\n",
        ),
        (
            "group/leaf/src/lib.rs",
            "pub struct Leaf; impl Leaf { pub fn shared(&self) {} }",
        ),
    ]);
    target(&facts, ("group/app/src/lib.rs", "run", "v.shared"), None);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("group/known/src/lib.rs", "Known::stable")),
    );
}

#[test]
fn exact_members_remain_proven_when_another_workspace_entry_exceeds_the_binding_bound() {
    let workspace = format!(
        "[workspace]\nmembers=['app','known']\nexclude=['{}']\n",
        "segment/".repeat(150)
    );
    let known = format!("{ENGINE}[dependencies]\ntools={{path='../leaf'}}\n");
    let facts = generation(&[
        ("group/Cargo.toml", &workspace),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.ordinary(); v.generate(); }",
        ),
        ("group/known/Cargo.toml", &known),
        ("group/leaf/Cargo.toml", BUILD),
        ("group/leaf/src/lib.rs", BUILD_LIB),
        ("group/known/src/lib.rs", ENGINE_LIB),
    ]);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.ordinary"),
        Some(("group/known/src/lib.rs", "Engine::ordinary")),
    );
    target(&facts, ("group/app/src/lib.rs", "run", "v.generate"), None);
}

#[test]
fn an_oversized_cargo_manifest_keeps_workspace_namesakes_in_the_uniqueness_count() {
    // A valid manifest just above the Cargo binding scanner's 256 KiB bound.
    let workspace = format!(
        "[workspace]\nmembers=['app','peer']\n#{}\n",
        "x".repeat(256 * 1024)
    );
    let app = format!("{APP}[dependencies]\nengine={{path='../../known'}}\n");
    let facts = generation(&[
        ("group/Cargo.toml", &workspace),
        ("group/app/Cargo.toml", &app),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.stable(); }",
        ),
        ("group/peer/Cargo.toml", PEER),
        (
            "group/peer/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn shared(&self) {} }",
        ),
        ("known/Cargo.toml", ENGINE),
        (
            "known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn stable(&self) {} }",
        ),
    ]);
    target(&facts, ("group/app/src/lib.rs", "run", "v.shared"), None);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("known/src/lib.rs", "Known::stable")),
    );
}

#[test]
fn only_visible_instance_methods_compete_for_cross_crate_unknown_receivers() {
    let facts = generation(&[
        ("group/Cargo.toml", "[workspace]\nmembers=['app','known']\n"),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "mod local; fn run() { let v=obtain(); v.private_member(); v.factory(); v.consume(); v.local_member(); }",
        ),
        (
            "group/app/src/local.rs",
            "pub struct Local; impl Local { pub(crate) fn local_member(&self) {} }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub mod engine { pub struct Known; impl Known { pub(super) fn private_member(&self) {} pub fn factory(_flag: bool) {} pub fn consume(self: Box<Self>) {} } }",
        ),
    ]);
    for name in ["v.private_member", "v.factory"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.consume"),
        Some(("group/known/src/lib.rs", "engine::Known::consume")),
    );
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.local_member"),
        Some(("group/app/src/local.rs", "Local::local_member")),
    );
}

#[test]
fn an_opaque_path_dependency_can_block_but_cannot_supply_a_receiver_target() {
    let app = format!(
        "{APP}[dependencies]\nknown={{package='engine',path='../known'}}\npeer={{path='../opaque'}}\n"
    );
    let opaque = format!("{PEER}#{}\n", "x".repeat(256 * 1024));
    let facts = generation(&[
        ("app/Cargo.toml", &app),
        (
            "app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.opaque_only(); v.proven(); }",
        ),
        ("known/Cargo.toml", ENGINE),
        (
            "known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn proven(&self) {} }",
        ),
        ("opaque/Cargo.toml", &opaque),
        (
            "opaque/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn shared(&self) {} pub fn opaque_only(&self) {} }",
        ),
    ]);
    for name in ["v.shared", "v.opaque_only"] {
        target(&facts, ("app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("app/src/lib.rs", "run", "v.proven"),
        Some(("known/src/lib.rs", "Known::proven")),
    );
}

#[test]
fn an_opaque_workspace_member_can_bring_an_unlisted_package_but_not_an_excluded_one() {
    let opaque = format!(
        "{PEER}[dependencies]\nleaf={{path='../leaf'}}\n#{}\n",
        "x".repeat(256 * 1024)
    );
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','known','relay']\nexclude=['excluded']\n",
        ),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.only_leaf(); v.stable(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn stable(&self) {} }",
        ),
        ("group/relay/Cargo.toml", &opaque),
        ("group/relay/src/lib.rs", "pub fn relay() {}"),
        ("group/leaf/Cargo.toml", BUILD),
        (
            "group/leaf/src/lib.rs",
            "pub struct Leaf; impl Leaf { pub fn shared(&self) {} pub fn only_leaf(&self) {} }",
        ),
        ("group/excluded/Cargo.toml", DEV),
        (
            "group/excluded/src/lib.rs",
            "pub struct Excluded; impl Excluded { pub fn stable(&self) {} }",
        ),
        ("separate/Cargo.toml", "[workspace]\nmembers=['other']\n"),
        ("separate/other/Cargo.toml", PEER),
        (
            "separate/other/src/lib.rs",
            "pub struct Other; impl Other { pub fn stable(&self) {} }",
        ),
    ]);
    for name in ["v.shared", "v.only_leaf"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("group/known/src/lib.rs", "Known::stable")),
    );
}

#[test]
fn an_unlocated_inherited_dependency_can_only_veto_matching_direct_and_workspace_candidates() {
    let pointer = format!("../{}", "./".repeat(520));
    let app = format!(
        "{APP}workspace='{pointer}'\n[dependencies]\nengine={{path='../../known'}}\nalt.workspace=true\nleaf.workspace=true\n"
    );
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','peer']\n[workspace.dependencies]\nalt={path='../alt'}\nleaf={path='leaf'}\nunused={path='../unused'}\n",
        ),
        ("group/app/Cargo.toml", &app),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.only_alt(); v.stable(); }",
        ),
        ("group/peer/Cargo.toml", PEER),
        (
            "group/peer/src/lib.rs",
            "pub struct Peer; impl Peer { pub fn indirect(&self) {} } fn run() { let v=obtain(); v.indirect(); }",
        ),
        (
            "group/leaf/Cargo.toml",
            "[package]\nname='leaf'\nversion='0.1.0'\n",
        ),
        (
            "group/leaf/src/lib.rs",
            "pub struct Leaf; impl Leaf { pub fn indirect(&self) {} }",
        ),
        ("known/Cargo.toml", ENGINE),
        (
            "known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn stable(&self) {} }",
        ),
        ("alt/Cargo.toml", "[package]\nname='alt'\nversion='0.1.0'\n"),
        (
            "alt/src/lib.rs",
            "pub struct Alt; impl Alt { pub fn shared(&self) {} pub fn only_alt(&self) {} }",
        ),
        (
            "unused/Cargo.toml",
            "[package]\nname='unused'\nversion='0.1.0'\n",
        ),
        (
            "unused/src/lib.rs",
            "pub struct Unused; impl Unused { pub fn stable(&self) {} }",
        ),
    ]);
    for name in ["v.shared", "v.only_alt"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("known/src/lib.rs", "Known::stable")),
    );
    target(&facts, ("group/peer/src/lib.rs", "run", "v.indirect"), None);
}

#[test]
fn a_trait_receiver_in_a_possible_crate_can_veto_but_cannot_supply_a_name_only_edge() {
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','known','options/anchor*/../maybe']\n",
        ),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.clone(); v.as_ref(); v.stable(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn clone(&self) {} pub fn stable(&self) {} }",
        ),
        ("group/options/anchor-dir/src/lib.rs", "pub fn anchor() {}"),
        ("group/options/maybe/Cargo.toml", PEER),
        (
            "group/options/maybe/src/lib.rs",
            "pub struct Maybe; impl Clone for Maybe { fn clone(&self) -> Self { Self } } impl AsRef<Self> for Maybe { fn as_ref(&self) -> &Self { self } } impl Maybe { fn stable(&self) {} }",
        ),
    ]);
    for name in ["v.clone", "v.as_ref"] {
        target(&facts, ("group/app/src/lib.rs", "run", name), None);
    }
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.stable"),
        Some(("group/known/src/lib.rs", "Known::stable")),
    );
}

#[test]
fn an_external_opaque_member_can_bring_a_workspace_local_dependency_into_scope() {
    let relay = format!(
        "{PEER}workspace='../group'\n[dependencies]\nleaf={{path='../group/leaf'}}\n#{}\n",
        "x".repeat(256 * 1024)
    );
    let facts = generation(&[
        (
            "group/Cargo.toml",
            "[workspace]\nmembers=['app','known','../relay']\n",
        ),
        ("group/app/Cargo.toml", APP),
        (
            "group/app/src/lib.rs",
            "fn run() { let v=obtain(); v.shared(); v.solo(); }",
        ),
        ("group/known/Cargo.toml", ENGINE),
        (
            "group/known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} pub fn solo(&self) {} }",
        ),
        ("group/leaf/Cargo.toml", BUILD),
        (
            "group/leaf/src/lib.rs",
            "pub struct Leaf; impl Leaf { pub fn shared(&self) {} }",
        ),
        ("relay/Cargo.toml", &relay),
        ("relay/src/lib.rs", "pub fn relay() {}"),
    ]);
    target(&facts, ("group/app/src/lib.rs", "run", "v.shared"), None);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.solo"),
        Some(("group/known/src/lib.rs", "Known::solo")),
    );
}

#[test]
fn an_unread_workspace_dependency_definition_can_veto_in_its_declared_class() {
    let workspace = format!(
        "[workspace]\nmembers=['app']\n[workspace.dependencies]\nalt={{path='../alt'}}\n#{}\n",
        "x".repeat(256 * 1024)
    );
    let app = format!(
        "{APP}[dependencies]\nengine={{path='../../known'}}\n[dev-dependencies]\nalt.workspace=true\n"
    );
    let run = "fn run() { let v=obtain(); v.shared(); v.only_alt(); }";
    let facts = generation(&[
        ("group/Cargo.toml", &workspace),
        ("group/app/Cargo.toml", &app),
        ("group/app/src/lib.rs", run),
        ("group/app/tests/check.rs", run),
        ("known/Cargo.toml", ENGINE),
        (
            "known/src/lib.rs",
            "pub struct Known; impl Known { pub fn shared(&self) {} }",
        ),
        ("alt/Cargo.toml", "[package]\nname='alt'\nversion='0.1.0'\n"),
        (
            "alt/src/lib.rs",
            "pub struct Alt; impl Alt { pub fn shared(&self) {} pub fn only_alt(&self) {} }",
        ),
    ]);
    target(
        &facts,
        ("group/app/src/lib.rs", "run", "v.shared"),
        Some(("known/src/lib.rs", "Known::shared")),
    );
    for name in ["v.shared", "v.only_alt"] {
        target(&facts, ("group/app/tests/check.rs", "run", name), None);
    }
}

#[test]
fn an_unindexed_explicit_workspace_keeps_inherited_and_possible_sibling_namesakes() {
    let long = format!("workspace='../../{}'\n", "./".repeat(520));
    for pointer in ["workspace='../..'\n", "", long.as_str()] {
        let app = format!(
            "{APP}{pointer}[dependencies]\nengine={{path='../known'}}\nalt.workspace=true\n"
        );
        let facts = generation(&[
            ("app/Cargo.toml", &app),
            (
                "app/src/lib.rs",
                "fn run() { let v=obtain(); v.shared(); v.only_alt(); v.sibling(); v.solo(); }",
            ),
            ("known/Cargo.toml", ENGINE),
            (
                "known/src/lib.rs",
                "pub struct Known; impl Known { pub fn shared(&self) {} pub fn sibling(&self) {} pub fn solo(&self) {} }",
            ),
            ("alt/Cargo.toml", "[package]\nname='alt'\nversion='0.1.0'\n"),
            (
                "alt/src/lib.rs",
                "pub struct Alt; impl Alt { pub fn shared(&self) {} pub fn only_alt(&self) {} }",
            ),
            ("peer/Cargo.toml", PEER),
            (
                "peer/src/lib.rs",
                "pub struct Peer; impl Peer { pub fn sibling(&self) {} }",
            ),
        ]);
        for name in ["v.shared", "v.only_alt", "v.sibling"] {
            target(&facts, ("app/src/lib.rs", "run", name), None);
        }
        target(
            &facts,
            ("app/src/lib.rs", "run", "v.solo"),
            Some(("known/src/lib.rs", "Known::solo")),
        );
    }
}

#[test]
fn an_external_workspace_peer_can_veto_without_a_direct_dependency_declaration() {
    for pointer in ["workspace='../..'\n", ""] {
        let app = format!("{APP}{pointer}[dependencies]\nengine={{path='../known'}}\n");
        let facts = generation(&[
            ("app/Cargo.toml", &app),
            (
                "app/src/lib.rs",
                "fn run() { let v=obtain(); v.shared(); v.solo(); }",
            ),
            ("known/Cargo.toml", ENGINE),
            (
                "known/src/lib.rs",
                "pub struct Known; impl Known { pub fn shared(&self) {} pub fn solo(&self) {} }",
            ),
            ("peer/Cargo.toml", PEER),
            (
                "peer/src/lib.rs",
                "pub struct Peer; impl Peer { pub fn shared(&self) {} }",
            ),
            (
                "independent/Cargo.toml",
                "[workspace]\nmembers=['member']\n",
            ),
            ("independent/member/Cargo.toml", BUILD),
            (
                "independent/member/src/lib.rs",
                "pub struct Other; impl Other { pub fn solo(&self) {} }",
            ),
        ]);
        target(&facts, ("app/src/lib.rs", "run", "v.shared"), None);
        target(
            &facts,
            ("app/src/lib.rs", "run", "v.solo"),
            Some(("known/src/lib.rs", "Known::solo")),
        );
    }
}

#[test]
fn an_over_bound_pointer_can_refer_past_an_intervening_workspace() {
    let ancestors = format!("../../../{}", "./".repeat(520));
    for pointer in [ancestors.clone(), format!("{ancestors}outer")] {
        let app = format!(
            "{APP}workspace='{pointer}'\n[dependencies]\nengine={{path='../../known'}}\nalt.workspace=true\n"
        );
        let facts = generation(&[
            (
                "group/Cargo.toml",
                "[workspace]\nmembers=['member']\nexclude=['app']\n[workspace.dependencies]\nalt={package='peer',path='member'}\n",
            ),
            ("group/member/Cargo.toml", PEER),
            ("group/member/src/lib.rs", "pub fn marker() {}"),
            ("group/app/Cargo.toml", &app),
            (
                "group/app/src/lib.rs",
                "fn run() { let v=obtain(); v.shared(); v.only_alt(); v.solo(); }",
            ),
            ("known/Cargo.toml", ENGINE),
            (
                "known/src/lib.rs",
                "pub struct Known; impl Known { pub fn shared(&self) {} pub fn solo(&self) {} }",
            ),
            ("alt/Cargo.toml", "[package]\nname='alt'\nversion='0.1.0'\n"),
            (
                "alt/src/lib.rs",
                "pub struct Alt; impl Alt { pub fn shared(&self) {} pub fn only_alt(&self) {} }",
            ),
        ]);
        for name in ["v.shared", "v.only_alt"] {
            target(&facts, ("group/app/src/lib.rs", "run", name), None);
        }
        target(
            &facts,
            ("group/app/src/lib.rs", "run", "v.solo"),
            Some(("known/src/lib.rs", "Known::solo")),
        );
    }
}
