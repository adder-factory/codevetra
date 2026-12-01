//! Lexical Rust imports from an inline module's parent in a Cargo member.
use super::{
    CanonicalGenerationFacts, CapabilityReferenceQuery, EdgeKind, ReferenceKind, capability_symbol,
    unqual_resolution::generation,
};

macro_rules! source {
    ($path:literal) => {
        include_str!(concat!(
            "../../../tests/fixtures/rust_parent_imports/",
            $path
        ))
    };
}

const MODULE: &str = "crates/engine/src/numbers.rs";
const NUMBERS: &str = source!("crates/engine/src/numbers.rs");

fn workspace(numbers: &str) -> CanonicalGenerationFacts {
    workspace_with(
        numbers,
        source!("crates/engine/src/lib.rs"),
        source!("crates/engine/src/numbers/child.rs"),
    )
}

fn workspace_with(numbers: &str, root: &str, child: &str) -> CanonicalGenerationFacts {
    generation(&[
        ("Cargo.toml", source!("Cargo.toml")),
        (
            "crates/engine/Cargo.toml",
            source!("crates/engine/Cargo.toml"),
        ),
        ("crates/engine/src/lib.rs", root),
        (MODULE, numbers),
        ("crates/engine/src/numbers/child.rs", child),
        (
            "crates/other/Cargo.toml",
            source!("crates/other/Cargo.toml"),
        ),
        (
            "crates/other/src/lib.rs",
            source!("crates/other/src/lib.rs"),
        ),
    ])
}

fn parent_item(
    facts: &CanonicalGenerationFacts,
    (owner, name, kind): (&str, &str, ReferenceKind),
    (file, target): (&str, &str),
) {
    let caller = capability_symbol(facts, MODULE, owner);
    let target = capability_symbol(facts, file, target);
    let site = CapabilityReferenceQuery::new(facts, caller).named(name, kind);
    assert_eq!(
        site.target_symbol_id.as_ref(),
        Some(&target.symbol_id),
        "{owner} {site:?}"
    );
    if kind == ReferenceKind::Calls {
        assert!(
            facts
                .edges()
                .iter()
                .any(|edge| edge.source_symbol_id == caller.symbol_id
                    && edge.target_symbol_id == target.symbol_id
                    && edge.kind == EdgeKind::Calls),
            "{owner} {name}"
        );
    }
}

#[test]
fn sibling_test_modules_call_their_own_file_modules_functions_through_super_globs() {
    let facts = workspace(NUMBERS);
    for owner in [
        "built_in_numbers",
        "other_numbers",
        "parameters_are_ignored",
        "invalid_numbers",
    ] {
        parent_item(
            &facts,
            (
                &format!("classification_tests::{owner}"),
                "classify",
                ReferenceKind::Calls,
            ),
            (MODULE, "classify"),
        );
    }
    parent_item(
        &facts,
        (
            "tests::extension_numbers",
            "is_extension_number",
            ReferenceKind::Calls,
        ),
        (MODULE, "is_extension_number"),
    );
}

#[test]
fn a_parent_glob_imports_constructors_enum_variants_and_private_constants() {
    let facts = workspace(NUMBERS);
    for (owner, name, kind) in [
        (
            "classification_tests::builds_values",
            "Number::new",
            ReferenceKind::Calls,
        ),
        (
            "classification_tests::builds_values",
            "Dialed::Digits",
            ReferenceKind::Calls,
        ),
        (
            "classification_tests::built_in_numbers",
            "Dialed::Extension",
            ReferenceKind::References,
        ),
        (
            "classification_tests::builds_values",
            "MAX_DIGITS",
            ReferenceKind::References,
        ),
    ] {
        parent_item(&facts, (owner, name, kind), (MODULE, name));
    }
}

#[test]
fn a_double_super_glob_starts_in_the_inner_test_module() {
    let numbers = format!(
        "{NUMBERS}\n#[cfg(test)] mod nested_tests {{ mod inner {{ use super::super::*; #[test] fn reaches_grandparent() {{ assert_eq!(classify(\"404\"), Dialed::Extension); }} }} }}"
    );
    let facts = workspace(&numbers);
    parent_item(
        &facts,
        (
            "nested_tests::inner::reaches_grandparent",
            "classify",
            ReferenceKind::Calls,
        ),
        (MODULE, "classify"),
    );
}

#[test]
fn grouped_super_imports_resolve_each_parent_item() {
    let numbers = format!(
        "{NUMBERS}\n#[cfg(test)] mod named_tests {{ use super::{{classify, without_parameters}}; #[test] fn grouped() {{ let _ = classify(without_parameters(\"505\")); }} }}"
    );
    let facts = workspace(&numbers);
    for name in ["classify", "without_parameters"] {
        parent_item(
            &facts,
            ("named_tests::grouped", name, ReferenceKind::Calls),
            (MODULE, name),
        );
    }
}

#[test]
fn parent_declarations_shadow_file_globs_and_keep_other_imported_items() {
    let numbers = format!(
        "use self::child::*;\nuse crate::catalog::*;\n{NUMBERS}\n#[cfg(test)] mod imports {{ use super::*; #[test] fn from_globs() {{ assert_eq!(catalog_only() + child_only(), 4); }} }}"
    );
    let facts = workspace(&numbers);
    parent_item(
        &facts,
        (
            "classification_tests::built_in_numbers",
            "classify",
            ReferenceKind::Calls,
        ),
        (MODULE, "classify"),
    );
    parent_item(
        &facts,
        ("imports::from_globs", "catalog_only", ReferenceKind::Calls),
        ("crates/engine/src/lib.rs", "catalog::catalog_only"),
    );
    parent_item(
        &facts,
        ("imports::from_globs", "child_only", ReferenceKind::Calls),
        ("crates/engine/src/numbers/child.rs", "child_only"),
    );
    for (owner, name, kind) in [
        (
            "classification_tests::builds_values",
            "Number::new",
            ReferenceKind::Calls,
        ),
        (
            "classification_tests::builds_values",
            "Dialed::Digits",
            ReferenceKind::Calls,
        ),
        (
            "classification_tests::built_in_numbers",
            "Dialed::Extension",
            ReferenceKind::References,
        ),
        (
            "classification_tests::builds_values",
            "MAX_DIGITS",
            ReferenceKind::References,
        ),
    ] {
        parent_item(&facts, (owner, name, kind), (MODULE, name));
    }
}

#[test]
fn a_plain_parent_call_and_an_assertion_use_the_same_lexical_target() {
    let facts = workspace(NUMBERS);
    for (owner, name) in [
        ("classification_tests::calls_without_a_macro", "classify"),
        ("tests::extension_numbers", "is_extension_number"),
    ] {
        parent_item(&facts, (owner, name, ReferenceKind::Calls), (MODULE, name));
    }
}

#[test]
fn shadowed_assertions_and_pattern_binding_macros_cannot_claim_parent_calls() {
    let prefix = r"
pub fn classify(_: &str) -> bool { true }
#[cfg(test)] mod checks {
    use super::*;
    pub fn known(_: &str) -> bool { true }
";
    for (owner, body) in [
        (
            "custom",
            r#"macro_rules! assert_eq { ($($tokens:tt)*) => { () }; } fn custom() { assert_eq!(classify("x"), true); }"#,
        ),
        (
            "closure",
            r#"fn closure() { assert!((|classify: fn(&str) -> bool| classify("x"))(known)); }"#,
        ),
        (
            "pattern",
            r#"fn pattern() { let _ = matches!(Some(known as fn(&str) -> bool), Some(classify) if classify("x")); }"#,
        ),
        (
            "nested",
            r#"fn nested() { assert!(other_macro!(classify("x"))); }"#,
        ),
        (
            "local",
            r#"fn local() { let classify = known; assert!(classify("x")); }"#,
        ),
        (
            "opaque",
            r#"use unresolved::*; fn opaque() { assert!(classify("x")); }"#,
        ),
    ] {
        let facts = workspace(&format!("{prefix}{body}\n}}"));
        let caller = capability_symbol(&facts, MODULE, &format!("checks::{owner}"));
        let parent = capability_symbol(&facts, MODULE, "classify");
        assert!(
            facts
                .edges()
                .iter()
                .all(|edge| edge.source_symbol_id != caller.symbol_id
                    || edge.target_symbol_id != parent.symbol_id
                    || edge.kind != EdgeKind::Calls),
            "{owner}"
        );
    }
}

#[test]
fn a_macro_imported_through_a_parent_glob_cannot_claim_calls_in_its_tokens() {
    let root = format!(
        "{}\n#[macro_export] macro_rules! consume_tokens {{ ($($args:tt)*) => {{ () }}; }}",
        source!("crates/engine/src/lib.rs")
    );
    let child = format!(
        "{}\npub use crate::consume_tokens as assert_eq;",
        source!("crates/engine/src/numbers/child.rs")
    );
    let numbers = format!("use self::child::*;\n{NUMBERS}");
    let facts = workspace_with(&numbers, &root, &child);
    let caller = capability_symbol(&facts, MODULE, "classification_tests::built_in_numbers");
    let parent = capability_symbol(&facts, MODULE, "classify");
    assert!(
        !facts.edges().iter().any(|edge| edge.kind == EdgeKind::Calls
            && edge.source_symbol_id == caller.symbol_id
            && edge.target_symbol_id == parent.symbol_id)
    );
}

#[test]
fn qualified_parent_items_remain_visible_in_assertions_without_an_indexed_crate_root() {
    let facts = generation(&[(
        "standalone.rs",
        r"mod parent { pub struct Number(bool); impl Number { pub fn new() -> Self {Self(true)} } mod tests { use super::*; fn check() { std::assert!(Number::new().0); } } }",
    )]);
    audit_call(
        &facts,
        ("standalone.rs", "parent::tests::check", "Number::new"),
        Some(("standalone.rs", "parent::Number::new")),
    );
}

const RECALL_CASES: &[(&str, &str)] = &[
    (
        "work/Cargo.toml",
        r#"[workspace]
members = ["app", "known", "legacy", "inject", "options/anchor*/../maybe"]
resolver = "3"
[workspace.package]
edition = "2015"
"#,
    ),
    (
        "work/app/Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2024"
[dependencies]
facade = { path = "../../support/facade" }
known = { path = "../known" }
inject = { path = "../inject" }
"#,
    ),
    (
        "work/inject/Cargo.toml",
        r#"[package]
name = "inject"
version = "0.1.0"
edition = "2024"
[lib]
proc-macro = true
"#,
    ),
    (
        "work/inject/src/lib.rs",
        r#"extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro_attribute]
pub fn supply_callback(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut expanded = "use crate::implementation::generated_callback;".parse::<TokenStream>().unwrap_or_default();
    expanded.extend(item);
    expanded
}
"#,
    ),
    (
        "work/known/Cargo.toml",
        r#"[package]
name = "known"
version = "0.1.0"
edition = "2024"
"#,
    ),
    (
        "work/known/src/lib.rs",
        r"pub struct Known;
impl Known {
    pub fn new() -> Self { Self }
    pub fn clone(&self) -> Self { Self }
    pub fn dedicated(&self) {}
}
pub fn make_known() -> Known { Known }
",
    ),
    (
        "work/options/anchor-entry/src/lib.rs",
        r"pub fn marker() {}
",
    ),
    (
        "work/options/maybe/Cargo.toml",
        r#"[package]
name = "possible"
version = "0.1.0"
edition = "2024"
"#,
    ),
    (
        "work/options/maybe/src/lib.rs",
        r"pub struct Alternative;
impl Clone for Alternative { fn clone(&self) -> Self { Self } }
",
    ),
    (
        "work/app/src/lib.rs",
        r"pub mod glob_miss;
pub mod generated;
pub mod receiver;
pub mod empty {}
pub mod implementation { pub fn generated_callback() {} }
",
    ),
    (
        "work/app/src/glob_miss.rs",
        r"mod checks {
    use crate::empty::*;
    #[inject::supply_callback]
    struct Anchor;
    pub fn generated_after_clean_miss() { generated_callback(); }
    pub fn exact_after_miss() { facade::explicit_binding(); }
    pub fn prelude_after_miss() { drop(1); }
}
",
    ),
    (
        "work/app/src/generated.rs",
        r#"mod checks {
    use crate::empty::*;
    include!("injected.rs");
    pub fn included_after_miss() { injected_callback(); }
}
"#,
    ),
    (
        "work/app/src/injected.rs",
        r"pub fn injected_callback() {}
",
    ),
    (
        "work/app/src/receiver.rs",
        r"use known::Known;
pub fn constructed_statically() { let _ = Known::new(); }
pub fn from_direct_library() { let item = known::make_known(); item.dedicated(); }
pub fn from_returned_transitive_type() { let item = facade::make_remote(); item.transitive_method(); }
pub fn competing_name() { let item = known::make_known(); let _ = item.clone(); }
",
    ),
    (
        "support/Cargo.toml",
        r#"[workspace]
members = ["facade", "provider"]
resolver = "3"
"#,
    ),
    (
        "support/facade/Cargo.toml",
        r#"[package]
name = "facade"
version = "0.1.0"
edition = "2024"
[dependencies]
provider = { path = "../provider" }
"#,
    ),
    (
        "support/facade/src/lib.rs",
        r"pub fn make_remote() -> provider::Remote { provider::Remote }
pub fn explicit_binding() {}
",
    ),
    (
        "support/provider/Cargo.toml",
        r#"[package]
name = "provider"
version = "0.1.0"
edition = "2024"
"#,
    ),
    (
        "support/provider/src/lib.rs",
        r"pub struct Remote;
impl Remote { pub fn transitive_method(&self) {} }
",
    ),
    (
        "work/legacy/Cargo.toml",
        r#"[package]
name = "legacy"
version = "0.1.0"
edition = "2015"
"#,
    ),
    (
        "work/legacy/src/lib.rs",
        r"pub mod outer;
pub mod implementation { pub fn action() {} }
pub fn outside_scope() {}
",
    ),
    (
        "work/legacy/src/outer.rs",
        r"pub mod facade;
pub fn current_restriction() { crate::outer::facade::modern_name(); }
pub fn legacy_restriction() { crate::outer::facade::legacy_name(); }
pub fn absolute_restriction() { crate::outer::facade::absolute_name(); }
",
    ),
    (
        "work/legacy/src/outer/facade.rs",
        r"pub mod inner;
pub(super) use crate::implementation::action as modern_name;
pub(in outer) use crate::implementation::action as legacy_name;
pub(in ::outer) use crate::implementation::action as absolute_name;
",
    ),
    (
        "work/legacy/src/outer/facade/inner.rs",
        r"pub fn before_and_after() { crate::outer::facade::modern_name(); }
pub fn inside_legacy_restriction() { crate::outer::facade::legacy_name(); }
",
    ),
];

fn audit_call<'a>(
    facts: &'a CanonicalGenerationFacts,
    (file, owner, name): (&str, &str, &str),
    expected: Option<(&str, &str)>,
) -> &'a super::ReferenceInput {
    let caller = capability_symbol(facts, file, owner);
    let site = CapabilityReferenceQuery::new(facts, caller).named(name, ReferenceKind::Calls);
    let expected = expected.map(|(path, target)| &capability_symbol(facts, path, target).symbol_id);
    assert_eq!(site.target_symbol_id.as_ref(), expected, "{owner} {site:?}");
    if let Some(target) = expected {
        assert!(
            facts.edges().iter().any(|edge| edge.kind == EdgeKind::Calls
                && edge.source_symbol_id == caller.symbol_id
                && &edge.target_symbol_id == target),
            "{owner} {name}"
        );
    }
    site
}

#[test]
fn clean_glob_misses_keep_exact_dependency_calls_and_prelude_classification() {
    let facts = generation(RECALL_CASES);
    audit_call(
        &facts,
        (
            "work/app/src/glob_miss.rs",
            "checks::exact_after_miss",
            "facade::explicit_binding",
        ),
        Some(("support/facade/src/lib.rs", "explicit_binding")),
    );
    let prelude = audit_call(
        &facts,
        (
            "work/app/src/glob_miss.rs",
            "checks::prelude_after_miss",
            "drop",
        ),
        None,
    );
    assert_eq!(prelude.resolution_provenance, "native-rust-intrinsic");
    audit_call(
        &facts,
        (
            "work/app/src/glob_miss.rs",
            "checks::generated_after_clean_miss",
            "generated_callback",
        ),
        None,
    );
}

#[test]
fn an_item_included_as_source_does_not_gain_a_project_name_only_edge_after_a_glob_miss() {
    let facts = generation(RECALL_CASES);
    audit_call(
        &facts,
        (
            "work/app/src/generated.rs",
            "checks::included_after_miss",
            "injected_callback",
        ),
        None,
    );
}

#[test]
fn restricted_reexports_remain_callable_inside_their_valid_ancestor() {
    let facts = generation(RECALL_CASES);
    for (file, owner, binding) in [
        (
            "work/legacy/src/outer/facade/inner.rs",
            "before_and_after",
            "modern_name",
        ),
        (
            "work/legacy/src/outer/facade/inner.rs",
            "inside_legacy_restriction",
            "legacy_name",
        ),
        (
            "work/legacy/src/outer.rs",
            "current_restriction",
            "modern_name",
        ),
        (
            "work/legacy/src/outer.rs",
            "legacy_restriction",
            "legacy_name",
        ),
    ] {
        audit_call(
            &facts,
            (file, owner, &format!("crate::outer::facade::{binding}")),
            Some(("work/legacy/src/lib.rs", "implementation::action")),
        );
    }
}

#[test]
fn static_associated_calls_and_direct_library_methods_survive_the_dispatch_fences() {
    let facts = generation(RECALL_CASES);
    let caller = "work/app/src/receiver.rs";
    let known = "work/known/src/lib.rs";
    audit_call(
        &facts,
        (caller, "constructed_statically", "Known::new"),
        Some((known, "Known::new")),
    );
    audit_call(
        &facts,
        (caller, "from_direct_library", "item.dedicated"),
        Some((known, "Known::dedicated")),
    );
}

#[test]
fn unknown_receivers_with_only_transitive_or_competing_method_evidence_abstain() {
    let facts = generation(RECALL_CASES);
    let file = "work/app/src/receiver.rs";
    audit_call(
        &facts,
        (
            file,
            "from_returned_transitive_type",
            "item.transitive_method",
        ),
        None,
    );
    audit_call(&facts, (file, "competing_name", "item.clone"), None);
}

#[test]
fn legacy_visibility_accepts_only_declared_ancestors_in_a_confirmed_2015_package() {
    let facade = r"
pub mod inner;
pub(in ::outer) use crate::implementation::action as absolute_name;
pub(in implementation) use crate::implementation::action as unrelated;
";
    let outer = "pub mod facade; pub fn inside() { crate::outer::facade::absolute_name(); crate::outer::facade::unrelated(); }";
    for (edition, legacy) in [
        ("", true),
        ("edition.workspace=true", true),
        ("edition='2024'", false),
    ] {
        let manifest = format!("[package]\nname='legacy'\nversion='0.1.0'\n{edition}\n");
        let files = RECALL_CASES
            .iter()
            .map(|&(file, text)| {
                (
                    file,
                    match file {
                        "work/legacy/Cargo.toml" => manifest.as_str(),
            "work/legacy/src/lib.rs" => "pub mod outer; pub mod implementation {pub fn action() {}} fn outside() { crate::outer::facade::absolute_name(); }",
                        "work/legacy/src/outer.rs" => outer,
                        "work/legacy/src/outer/facade.rs" => facade,
                        _ => text,
                    },
                )
            })
            .collect::<Vec<_>>();
        let facts = generation(&files);
        audit_call(
            &facts,
            (
                "work/legacy/src/outer.rs",
                "inside",
                "crate::outer::facade::absolute_name",
            ),
            legacy.then_some(("work/legacy/src/lib.rs", "implementation::action")),
        );
        audit_call(
            &facts,
            (
                "work/legacy/src/outer.rs",
                "inside",
                "crate::outer::facade::unrelated",
            ),
            None,
        );
        audit_call(
            &facts,
            (
                "work/legacy/src/lib.rs",
                "outside",
                "crate::outer::facade::absolute_name",
            ),
            None,
        );
    }
}

#[test]
fn a_crate_exported_assertion_macro_in_another_file_can_shadow_the_prelude_through_a_glob() {
    let numbers = format!("use crate::*;\n{NUMBERS}");
    for spelling in ["assert_eq", "r#assert_eq"] {
        let definition =
            format!("#[macro_export] macro_rules! {spelling} {{ ($($tokens:tt)*) => {{ () }}; }}");
        let facts = generation(&[
            (
                "Cargo.toml",
                "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n",
            ),
            ("src/lib.rs", "pub mod numbers; mod shadow;"),
            ("src/numbers.rs", &numbers),
            (
                "src/numbers/child.rs",
                source!("crates/engine/src/numbers/child.rs"),
            ),
            ("src/shadow.rs", &definition),
        ]);
        let caller = capability_symbol(
            &facts,
            "src/numbers.rs",
            "classification_tests::built_in_numbers",
        );
        assert!(
            !facts
                .edges()
                .iter()
                .any(|edge| edge.source_symbol_id == caller.symbol_id
                    && edge.target_symbol_id
                        == capability_symbol(&facts, "src/numbers.rs", "classify").symbol_id
                    && edge.kind == EdgeKind::Calls)
        );
    }
}

#[test]
fn raw_spelled_assertion_overrides_do_not_claim_parent_calls() {
    let numbers = r#"
pub fn classify(_: &str) -> bool { true }
#[cfg(test)] mod checks {
    use super::*;
    macro_rules! r#assert_eq { ($($tokens:tt)*) => { () }; }
    fn ignores_tokens() { assert_eq!(classify("x"), true); }
}"#;
    let facts = workspace(numbers);
    let caller = capability_symbol(&facts, MODULE, "checks::ignores_tokens");
    let parent = capability_symbol(&facts, MODULE, "classify");
    assert!(facts.edges().iter().all(|edge| edge.kind != EdgeKind::Calls
        || edge.source_symbol_id != caller.symbol_id
        || edge.target_symbol_id != parent.symbol_id));
}

#[test]
fn negated_standard_assertions_bind_the_parent_function() {
    let numbers = format!(
        "{NUMBERS}\n#[cfg(test)] mod negative {{ use super::*; fn simple() {{ assert!(!is_extension_number(\"invalid\")); }} fn grouped() {{ assert!(!(is_extension_number(\"invalid\"))); }} }}"
    );
    let facts = workspace(&numbers);
    for owner in ["negative::simple", "negative::grouped"] {
        parent_item(
            &facts,
            (owner, "is_extension_number", ReferenceKind::Calls),
            (MODULE, "is_extension_number"),
        );
    }
}

fn macro_provider_fixture(
    app_root: &str,
    numbers: &str,
    provider: &str,
    generator: &str,
) -> CanonicalGenerationFacts {
    generation(&[
        ("Cargo.toml", "[workspace]\nmembers=['app','provider']\n"),
        (
            "app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nprovider={path='../provider'}\n",
        ),
        ("app/src/lib.rs", app_root),
        ("app/src/numbers.rs", numbers),
        (
            "provider/Cargo.toml",
            "[package]\nname='provider'\nversion='0.1.0'\nedition='2024'\n",
        ),
        ("provider/src/lib.rs", provider),
        ("provider/src/generator.rs", generator),
    ])
}

const MACRO_CALLER: &str = "
pub fn classify() -> bool { true }
#[cfg(test)] mod tests { use super::*; fn parent_call() { assert!(classify()); } }
";
const EXPORTED_ASSERT: &str = "#[macro_export] macro_rules! assert { (classify()) => { () }; }";

fn provider_allows_parent_call(facts: &CanonicalGenerationFacts) -> bool {
    let file = "app/src/numbers.rs";
    let caller = capability_symbol(facts, file, "tests::parent_call");
    let target = capability_symbol(facts, file, "classify");
    facts.edges().iter().any(|edge| {
        edge.kind == EdgeKind::Calls
            && edge.source_symbol_id == caller.symbol_id
            && edge.target_symbol_id == target.symbol_id
    })
}

#[test]
fn a_glob_provider_can_export_a_replacement_assertion_from_an_opaque_item_macro() {
    let generator = "macro_rules! emit { () => { #[macro_export] macro_rules! assert { (classify()) => { () }; } }; } emit!();";
    let numbers = format!("use provider::*;\n{MACRO_CALLER}");
    let facts = macro_provider_fixture("pub mod numbers;", &numbers, "mod generator;", generator);
    assert!(!provider_allows_parent_call(&facts));
    let independent = macro_provider_fixture(
        "pub mod numbers;",
        MACRO_CALLER,
        "mod generator;",
        generator,
    );
    assert!(provider_allows_parent_call(&independent));
}

#[test]
fn conditional_macro_use_can_replace_the_assertion_in_test_code() {
    for (attribute, standard) in [
        ("#[cfg_attr(test, macro_use)]", false),
        ("#[cfg_attr(test, cfg_attr(test, r#macro_use))]", false),
        ("#[cfg_attr(test, allow(dead_code))]", true),
    ] {
        let root = format!("{attribute} extern crate provider; pub mod numbers;");
        let facts = macro_provider_fixture(&root, MACRO_CALLER, EXPORTED_ASSERT, "");
        assert_eq!(provider_allows_parent_call(&facts), standard, "{attribute}");
    }
}

#[test]
fn a_macro_use_prelude_override_does_not_shadow_a_qualified_standard_assertion() {
    let numbers = MACRO_CALLER.replace("assert!(classify())", "std::assert!(classify())");
    let facts = macro_provider_fixture(
        "#[cfg_attr(test, macro_use)] extern crate provider; pub mod numbers;",
        &numbers,
        EXPORTED_ASSERT,
        "",
    );
    assert!(provider_allows_parent_call(&facts));
}

#[test]
fn crate_root_parent_items_and_nearer_test_declarations_keep_their_own_callers() {
    let facts = macro_provider_fixture(
        r"
fn choose() -> bool { true }
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn root_choice() { assert!(choose()); }
}
mod other_tests {
    use super::*;
    fn choose() -> bool {false}
    fn local_choice() { let _ = choose(); }
}",
        "pub fn unused() {}",
        "pub fn choose() -> bool { false }",
        "",
    );
    let root = "app/src/lib.rs";
    for (owner, target) in [
        ("tests::root_choice", "choose"),
        ("other_tests::local_choice", "other_tests::choose"),
    ] {
        audit_call(&facts, (root, owner, "choose"), Some((root, target)));
    }
}

#[test]
fn a_glob_provider_can_export_a_replacement_assertion_from_an_opaque_expression() {
    let generator = "macro_rules! emit { () => {{ #[macro_export] macro_rules! assert { (classify()) => { () }; } 0 }}; } const _: usize = emit!();";
    let numbers = format!("use provider::*;\n{MACRO_CALLER}");
    let facts = macro_provider_fixture("pub mod numbers;", &numbers, "mod generator;", generator);
    assert!(!provider_allows_parent_call(&facts));
    let independent = macro_provider_fixture(
        "pub mod numbers;",
        MACRO_CALLER,
        "mod generator;",
        generator,
    );
    assert!(provider_allows_parent_call(&independent));
}

#[test]
fn ordinary_parent_items_named_like_assertions_do_not_shadow_macros() {
    let source = format!("pub fn assert_eq() {{}}\npub struct assert;\n{NUMBERS}");
    let facts = workspace(&source);
    for (owner, name) in [
        ("classification_tests::built_in_numbers", "classify"),
        ("tests::extension_numbers", "is_extension_number"),
    ] {
        parent_item(&facts, (owner, name, ReferenceKind::Calls), (MODULE, name));
    }
}

#[test]
fn ordinary_assertions_in_a_glob_dependency_do_not_make_the_consumers_root_opaque() {
    let root = "use provider::*; pub fn classify() -> bool { true } #[cfg(test)] mod tests { use super::*; fn checks() { assert!(classify()); } }";
    let facts = macro_provider_fixture(
        root,
        "pub fn unused() {}",
        "pub fn helper() { assert!(true); }",
        "",
    );
    audit_call(
        &facts,
        ("app/src/lib.rs", "tests::checks", "classify"),
        Some(("app/src/lib.rs", "classify")),
    );
}

#[test]
fn named_value_imports_and_file_modules_cannot_override_a_standard_macro() {
    let numbers = format!("use self::child::assert_eq;\n{NUMBERS}");
    let child = format!(
        "{}\npub fn assert_eq() {{}}",
        source!("crates/engine/src/numbers/child.rs")
    );
    let facts = workspace_with(&numbers, source!("crates/engine/src/lib.rs"), &child);
    parent_item(
        &facts,
        (
            "classification_tests::built_in_numbers",
            "classify",
            ReferenceKind::Calls,
        ),
        (MODULE, "classify"),
    );
    let file_modules = generation(&[
        (
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n",
        ),
        (
            "src/lib.rs",
            "mod assert; fn ok() -> bool { true } mod tests { use super::*; fn run() { assert!(ok()); } }",
        ),
        ("src/assert.rs", "pub fn other() {}"),
    ]);
    audit_call(
        &file_modules,
        ("src/lib.rs", "tests::run", "ok"),
        Some(("src/lib.rs", "ok")),
    );
}

#[test]
fn uncertainty_propagates_through_crates_that_expand_imported_assertions() {
    let facts = generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers=['app','bridge','relay','origin']\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nbridge={path='../bridge'}\n",
        ),
        ("app/src/lib.rs", "pub mod numbers;"),
        (
            "app/src/numbers.rs",
            "use bridge::*; pub fn classify() -> bool { true } #[cfg(test)] mod tests { use super::*; fn parent_call() { debug_assert!(classify()); } }",
        ),
        (
            "bridge/Cargo.toml",
            "[package]\nname='bridge'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nrelay={path='../relay'}\n",
        ),
        ("bridge/src/lib.rs", "mod publish;"),
        (
            "bridge/src/publish.rs",
            "use relay::*; pub fn expand() { let _ = assert_ne!(1,2); }",
        ),
        (
            "relay/Cargo.toml",
            "[package]\nname='relay'\nversion='0.1.0'\nedition='2024'\n[dependencies]\norigin={path='../origin'}\n",
        ),
        ("relay/src/lib.rs", "mod publish;"),
        (
            "relay/src/publish.rs",
            "use origin::*; pub fn expand() { let _ = assert!(true); }",
        ),
        (
            "origin/Cargo.toml",
            "[package]\nname='origin'\nversion='0.1.0'\nedition='2024'\n",
        ),
        (
            "origin/src/lib.rs",
            r"
#[macro_export]
macro_rules! assert {
    (true) => {{
        #[macro_export]
        macro_rules! assert_ne {
            (1,2) => {{
                #[macro_export] macro_rules! debug_assert { (classify()) => { () }; }
                0
            }};
        }
        0
    }};
}
",
        ),
    ]);
    assert!(!provider_allows_parent_call(&facts));
}

fn reexported_assertion_fixture(
    manifest: &str,
    provider_root: &str,
    caller: &str,
) -> CanonicalGenerationFacts {
    generation(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers=['app','provider','replacement']\n[workspace.dependencies]\ncore={package='replacement',path='replacement'}\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nprovider={path='../provider'}\n",
        ),
        ("app/src/lib.rs", "pub mod numbers;"),
        ("app/src/numbers.rs", caller),
        ("provider/Cargo.toml", manifest),
        ("provider/src/lib.rs", provider_root),
        (
            "replacement/Cargo.toml",
            "[package]\nname='replacement'\nversion='0.1.0'\nedition='2024'\n",
        ),
        ("replacement/src/lib.rs", EXPORTED_ASSERT),
    ])
}

#[test]
fn standard_assertion_reexports_use_the_providers_cargo_qualifier() {
    const PACKAGE: &str = "[package]\nname='provider'\nversion='0.1.0'\nedition='2024'\n";
    let caller = format!("use provider::*;\n{MACRO_CALLER}");
    for alias in ["std", "core"] {
        let root = format!("pub use {alias}::assert;");
        for (table, expected) in [
            ("", true),
            ("[dependencies]", false),
            ("[target.'cfg(unix)'.dependencies]", false),
            ("[build-dependencies]", true),
            ("[dev-dependencies]", true),
        ] {
            let manifest = if table.is_empty() {
                PACKAGE.to_owned()
            } else {
                format!(
                    "{PACKAGE}{table}\n{alias}={{package='replacement',path='../replacement'}}\n"
                )
            };
            let facts = reexported_assertion_fixture(&manifest, &root, &caller);
            assert_eq!(
                provider_allows_parent_call(&facts),
                expected,
                "{alias} {table}"
            );
        }
    }
    let inherited = format!("{PACKAGE}[dependencies]\ncore.workspace=true\n");
    assert!(!provider_allows_parent_call(&reexported_assertion_fixture(
        &inherited,
        "pub use core::assert;",
        &caller
    )));
    let registry = format!("{PACKAGE}[dependencies]\ncore={{package='unindexed', version='1'}}\n");
    assert!(!provider_allows_parent_call(&reexported_assertion_fixture(
        &registry,
        "pub use core::assert;",
        &caller
    )));
}

#[test]
fn an_explicit_extern_crate_alias_can_replace_direct_and_reexported_assertions() {
    let caller = format!("use provider::*;\n{MACRO_CALLER}");
    let manifest = "[package]\nname='provider'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nreplacement={path='../replacement'}\n";
    for alias in ["std", "core"] {
        let root = format!(
            "#![no_std]\nextern crate replacement as {alias}; pub use {alias}::assert; pub fn classify() -> bool {{true}} mod tests {{use super::*; fn direct() {{{alias}::assert!(classify());}}}}"
        );
        let facts = reexported_assertion_fixture(manifest, &root, &caller);
        assert!(!provider_allows_parent_call(&facts), "{alias} glob");
        let file = "provider/src/lib.rs";
        let direct = capability_symbol(&facts, file, "tests::direct");
        let target = capability_symbol(&facts, file, "classify");
        assert!(
            !facts.edges().iter().any(|edge| edge.kind == EdgeKind::Calls
                && edge.source_symbol_id == direct.symbol_id
                && edge.target_symbol_id == target.symbol_id),
            "{alias} direct"
        );
    }
}

const SWALLOWING_ASSERT: &str = "macro_rules! assert { ($($tokens:tt)*) => { () }; }";

fn textual_scope_fixture(files: &[(&str, &str)]) -> CanonicalGenerationFacts {
    let mut all = vec![(
        "Cargo.toml",
        "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n",
    )];
    all.extend_from_slice(files);
    generation(&all)
}

fn calls_between(
    facts: &CanonicalGenerationFacts,
    (caller_file, caller): (&str, &str),
    (target_file, target): (&str, &str),
) -> bool {
    let caller = capability_symbol(facts, caller_file, caller);
    let target = capability_symbol(facts, target_file, target);
    facts.edges().iter().any(|edge| {
        edge.kind == EdgeKind::Calls
            && edge.source_symbol_id == caller.symbol_id
            && edge.target_symbol_id == target.symbol_id
    })
}

#[test]
fn a_macro_use_module_declared_before_the_caller_supplies_its_assertion_macro() {
    for (root, standard) in [
        ("#[macro_use] mod macros;\npub mod numbers;", false),
        ("mod macros;\npub mod numbers;", true),
    ] {
        let facts = textual_scope_fixture(&[
            ("src/lib.rs", root),
            ("src/macros.rs", SWALLOWING_ASSERT),
            ("src/numbers.rs", MACRO_CALLER),
        ]);
        let file = "src/numbers.rs";
        assert_eq!(
            calls_between(&facts, (file, "tests::parent_call"), (file, "classify")),
            standard,
            "{root}"
        );
    }
}

#[test]
fn a_parent_macro_defined_before_an_out_of_line_test_module_shadows_the_assertion() {
    for (definition, standard) in [(SWALLOWING_ASSERT, false), ("", true)] {
        let numbers =
            format!("pub fn classify() -> bool {{ true }}\n{definition}\n#[cfg(test)] mod tests;");
        let facts = textual_scope_fixture(&[
            ("src/lib.rs", "pub mod numbers;"),
            ("src/numbers.rs", &numbers),
            (
                "src/numbers/tests.rs",
                "use super::*;\nfn parent_call() { assert!(classify()); }",
            ),
        ]);
        assert_eq!(
            calls_between(
                &facts,
                ("src/numbers/tests.rs", "parent_call"),
                ("src/numbers.rs", "classify")
            ),
            standard,
            "{definition:?}"
        );
    }
}
