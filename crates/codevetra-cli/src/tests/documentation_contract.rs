use super::super::*;

#[path = "cli_surface.rs"]
mod cli_surface;

fn marked_section<'document>(document: &'document str, start: &str, end: &str) -> &'document str {
    document
        .split_once(start)
        .and_then(|(_, remainder)| remainder.split_once(end))
        .map_or_else(
            || panic!("documentation markers `{start}` / `{end}` were missing"),
            |(section, _)| section,
        )
}

fn backtick_values(section: &str) -> std::collections::BTreeSet<String> {
    section
        .split('`')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, value)| value.to_owned())
        .collect()
}

fn fenced_words(section: &str) -> std::collections::BTreeSet<String> {
    section
        .lines()
        .filter(|line| !line.trim_start().starts_with("```"))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

#[test]
fn public_cli_reference_tracks_commands_targets_and_affected_forms() {
    const README: &str = include_str!("../../../../README.md");
    const CLI_REFERENCE: &str = include_str!("../../../../docs/CLI-REFERENCE.md");

    let mut command = generated_cli::command()
        .unwrap_or_else(|error| panic!("generated CLI command failed: {error}"));
    command.build();
    let expected_commands = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
        .map(|subcommand| subcommand.get_name().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let documented_commands = backtick_values(marked_section(
        CLI_REFERENCE,
        "<!-- CODEVETRA_TOP_LEVEL_COMMANDS_START -->",
        "<!-- CODEVETRA_TOP_LEVEL_COMMANDS_END -->",
    ));
    assert_eq!(documented_commands, expected_commands);

    let expected_targets = InstallTarget::ALL
        .into_iter()
        .map(|target| target.label().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let documented_targets = backtick_values(marked_section(
        CLI_REFERENCE,
        "<!-- CODEVETRA_INSTALL_TARGETS_START -->",
        "<!-- CODEVETRA_INSTALL_TARGETS_END -->",
    ));
    assert_eq!(documented_targets, expected_targets);

    for document in [README, CLI_REFERENCE] {
        assert!(!document.contains("codevetra affected <SYMBOL_ID>"));
        assert!(document.contains("codevetra affected --symbol-id <SYMBOL_ID>"));
    }
    assert!(
        generated_cli::parse_from(["codevetra", "affected", "src/lib.rs"]).is_ok(),
        "documented file-driven affected form did not parse"
    );
    assert!(
        generated_cli::parse_from([
            "codevetra",
            "affected",
            "--symbol-id",
            "11111111-1111-4111-8111-111111111111",
        ])
        .is_ok(),
        "documented symbol-driven affected form did not parse"
    );
}

#[test]
fn public_mcp_inventory_and_bundled_skill_track_current_contracts() {
    const MCP_USAGE: &str = include_str!("../../../../docs/MCP-USAGE.md");
    const MCP_ALIGNMENT: &str = include_str!("../../../../docs/cli-mcp-alignment.md");
    const BUNDLED_SKILL: &str = include_str!("../../assets/codevetra-skill.md");

    let definitions = mcp_handler::tool_definitions()
        .unwrap_or_else(|error| panic!("MCP definitions failed: {error}"));
    let expected_tools = definitions
        .iter()
        .map(|definition| {
            definition
                .name()
                .strip_prefix("codevetra_")
                .unwrap_or_else(|| panic!("tool name lacked CodeVetra prefix"))
                .to_owned()
        })
        .collect::<std::collections::BTreeSet<_>>();
    let documented_tools = fenced_words(marked_section(
        MCP_ALIGNMENT,
        "<!-- CODEVETRA_MCP_TOOLS_START -->",
        "<!-- CODEVETRA_MCP_TOOLS_END -->",
    ));
    assert_eq!(documented_tools, expected_tools);
    assert_eq!(expected_tools.len(), 36);
    assert!(MCP_USAGE.contains("Selected high-use tools"));
    assert!(MCP_USAGE.contains("full profile advertises 36 tools"));
    assert!(MCP_USAGE.contains(&format!("for all {} wire contracts", definitions.len())));

    for profile in McpProfile::value_variants() {
        let spelling = profile
            .to_possible_value()
            .unwrap_or_else(|| panic!("MCP profile had no CLI spelling"));
        let documented = format!("`{}`", spelling.get_name());
        let row = MCP_USAGE
            .lines()
            .find(|line| line.starts_with(&format!("| {documented}")))
            .unwrap_or_else(|| panic!("missing profile row {documented}"));
        let advertised = row.split('|').nth(2).and_then(|column| {
            column
                .split_whitespace()
                .find_map(|word| word.trim_end_matches(',').parse::<usize>().ok())
        });
        let actual = definitions
            .iter()
            .filter(|definition| definition.included_in((*profile).into()))
            .count();
        assert_eq!(
            advertised,
            Some(actual),
            "profile count differs for {documented}"
        );
        assert!(
            BUNDLED_SKILL.contains(&documented),
            "bundled skill omitted MCP profile {documented}"
        );
    }
}

#[test]
fn documented_profile_members_are_the_advertised_tools() {
    const MCP_ALIGNMENT: &str = include_str!("../../../../docs/cli-mcp-alignment.md");
    let definitions = mcp_handler::tool_definitions()
        .unwrap_or_else(|error| panic!("MCP definitions failed: {error}"));
    let section = marked_section(
        MCP_ALIGNMENT,
        "<!-- CODEVETRA_MCP_PROFILES_START -->",
        "<!-- CODEVETRA_MCP_PROFILES_END -->",
    );
    for (profile, lists_members) in [
        (McpProfile::Coding, true),
        (McpProfile::Review, true),
        (McpProfile::ReadOnly, false),
    ] {
        let spelling = profile
            .to_possible_value()
            .unwrap_or_else(|| panic!("MCP profile had no CLI spelling"));
        let prefix = format!("| `{}` |", spelling.get_name());
        let listed = section
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no members documented for {prefix}"));
        let expected = definitions
            .iter()
            .filter(|definition| definition.included_in(profile.into()) == lists_members)
            .filter_map(|definition| definition.name().strip_prefix("codevetra_"))
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(backtick_values(listed), expected, "{prefix}");
    }
}

#[test]
fn package_descriptions_name_the_current_codevetra_major() -> Result<(), Box<dyn std::error::Error>>
{
    let mcp: toml_edit::DocumentMut = include_str!("../../../codevetra-mcp/Cargo.toml").parse()?;
    let major = format!("CodeVetra v{}", env!("CARGO_PKG_VERSION_MAJOR"));
    for description in [
        env!("CARGO_PKG_DESCRIPTION"),
        mcp["package"]["description"]
            .as_str()
            .ok_or("missing MCP description")?,
    ] {
        assert!(description.contains(&major), "{description}");
    }
    Ok(())
}

#[test]
fn serve_help_names_the_current_stdio_transport() -> Result<(), String> {
    let mut command = generated_cli::command()?;
    let help = command
        .find_subcommand_mut("serve")
        .ok_or("missing serve command")?
        .render_long_help()
        .to_string();
    assert!(
        help.contains("stdio") && help.contains("CodeVetra v4") && !help.contains("v2"),
        "{help}"
    );
    Ok(())
}

#[test]
fn rocksdb_pin_tracks_the_actual_native_engine_contract() {
    const MANIFEST: &str = include_str!("../../../../Cargo.toml");
    const STORAGE: &str = include_str!("../../../../docs/STORAGE-BACKENDS.md");
    assert_eq!(codevetra_db::rocks::ENGINE_VERSION, "11.14.0");
    assert!(MANIFEST.contains("rocksdb ="));
    assert!(STORAGE.contains("RocksDB"));
    assert!(STORAGE.contains(codevetra_db::rocks::ENGINE_VERSION));
}

#[test]
fn contributor_architecture_identifies_the_project_native_store() {
    let rules = include_str!("../../../../docs/ARCHITECTURE.md");
    assert!(rules.split("\n- ").any(|rule| {
        rule.contains("RocksDB") && rule.contains(".codevetra/data") && rule.contains("fallback")
    }));
}

#[test]
fn native_storage_references_identify_engine_and_binding() {
    const ARCHITECTURE: &str = include_str!("../../../../docs/v2/ARCHITECTURE.md");
    let (_, references) = ARCHITECTURE
        .split_once("Primary upstream references")
        .unwrap_or_else(|| panic!("architecture is missing its upstream references"));
    assert!(references.contains("](https://github.com/meta/rocksdb)"));
    assert!(references.contains("](https://github.com/zaidoon1/rust-rocksdb)"));
    assert!(!references.contains("github.com/paradedb/paradedb"));
}

#[test]
fn release_docs_identify_current_audit_and_historical_benchmarks() {
    const README: &str = include_str!("../../../../README.md");
    const AGENT_INSTALL: &str = include_str!("../../../../docs/AGENT-INSTALL.md");
    const CONFIGURATION: &str = include_str!("../../../../docs/CONFIGURATION.md");
    const PERFORMANCE: &str = include_str!("../../../../docs/PERF-TUNING.md");
    const LARGE_CORPUS_BENCHMARK: &str =
        include_str!("../../../../docs/v2/benchmarks/LARGE-PUBLIC-CORPUS-STREAMING.md");
    const VERSIONED_DOCS: [&str; 7] = [
        include_str!("../../../../docs/CLI-REFERENCE.md"),
        include_str!("../../../../docs/MCP-USAGE.md"),
        include_str!("../../../../docs/SUPPORT-MATRIX.md"),
        include_str!("../../../../docs/LANGUAGE-COVERAGE-REPORT.md"),
        include_str!("../../../../docs/cli-mcp-alignment.md"),
        include_str!("../../../../docs/v2/ARCHITECTURE.md"),
        include_str!("../../../../docs/v2/GAME-SCRIPTING-LANGUAGES.md"),
    ];
    const HISTORICAL_BENCHMARKS: [&str; 3] = [
        include_str!("../../../../docs/v2/benchmarks/INDEX-SCALING.md"),
        include_str!("../../../../docs/v2/benchmarks/NATIVE-CORPUS-SCALING.md"),
        include_str!("../../../../docs/v2/benchmarks/PATCH-TASK-EVALUATION.md"),
    ];

    let release = format!("`v{}`", env!("CARGO_PKG_VERSION"));
    for document in VERSIONED_DOCS {
        assert!(
            document.contains(&release),
            "release-audited documentation omitted {release}"
        );
    }
    for document in HISTORICAL_BENCHMARKS {
        assert!(document.contains("Historical benchmark:"));
        assert!(document.contains("`pg_search` 0.25.0"));
        assert!(document.contains("pgvector 0.8.4+"));
    }

    for document in [README, AGENT_INSTALL] {
        assert!(document.contains("RocksDB"));
        assert!(document.contains("LARGE-PUBLIC-CORPUS-STREAMING.md"));
        assert!(document.contains("v3"));
        assert!(!document.contains("unreleased"));
    }
    assert!(CONFIGURATION.contains("## Native storage"));
    assert!(CONFIGURATION.contains("legacy configuration compatibility"));
    assert!(PERFORMANCE.contains("source edit to current-query latency"));
    assert!(LARGE_CORPUS_BENCHMARK.contains("Status: published `v2.1.11` benchmark record"));
    assert!(!LARGE_CORPUS_BENCHMARK.contains("release-candidate evidence"));
    assert!(LARGE_CORPUS_BENCHMARK.contains("not an exact tagged-binary rerun"));
}
