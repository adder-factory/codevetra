use crate::{generated_cli, mcp_handler};
use clap::Command;

const REFERENCE: &str = include_str!("../../../../docs/CLI-REFERENCE.md");

fn public_commands(command: &Command) -> impl Iterator<Item = &Command> {
    command
        .get_subcommands()
        .filter(|child| !child.is_hide_set() && child.get_name() != "help")
}

#[test]
fn public_help_examples_match_the_reference_and_parse() -> Result<(), String> {
    let mut root = generated_cli::command()?;
    root.build();
    check_help(&root, "codevetra")
}

fn check_help(command: &Command, path: &str) -> Result<(), String> {
    let summary = command
        .get_about()
        .ok_or_else(|| format!("missing summary for {path}"))?
        .to_string();
    assert_eq!(summary.lines().count(), 1, "{path}");
    let help = command.clone().render_long_help().to_string();
    assert!(
        help.starts_with(&summary),
        "{path} needs its short summary first"
    );
    let example = help
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("codevetra "))
        .ok_or_else(|| format!("missing example for {path}"))?;
    assert!(
        example == path || example.starts_with(&format!("{path} ")),
        "{example}"
    );
    assert!(
        REFERENCE.contains(&format!("| `{path}` | `{example}` |")),
        "{path}: {example}"
    );
    generated_cli::parse_from(example.split_whitespace())
        .map_err(|error| format!("{example}: {error}"))?;
    for child in public_commands(command) {
        check_help(child, &format!("{path} {}", child.get_name()))?;
    }
    Ok(())
}

#[test]
fn reference_flags_belong_to_the_documented_commands() -> Result<(), String> {
    let mut root = generated_cli::command()?;
    root.build();
    // Join indented synopsis and shell continuation lines. Inline code spans
    // can wrap across lines too, including inside the command examples table.
    let reference = REFERENCE.replace("\r\n", "\n").replace("\n  ", " ");
    for (index, block) in reference.split("```").enumerate() {
        let forms = if index % 2 == 0 {
            block.split('`').skip(1).step_by(2).collect::<Vec<_>>()
        } else {
            block.lines().collect()
        };
        for form in forms {
            check_reference_form(&root, form).map_err(|error| format!("{form}: {error}"))?;
        }
    }
    Ok(())
}

fn check_reference_form(root: &Command, form: &str) -> Result<(), String> {
    // Keep both flags in [--stdin | --files ...], but stop at shell
    // pipelines such as "codevetra man | man -l -".
    let alternatives = form.replace(" | --", " --");
    for stage in alternatives.split(" | ") {
        if let Some((_, invocation)) = stage.split_once("codevetra ") {
            let words = invocation
                .split_whitespace()
                .take_while(|w| *w != "#")
                .collect::<Vec<_>>();
            check_reference_command(root, &words)?;
        }
    }
    Ok(())
}

fn check_reference_command(command: &Command, words: &[&str]) -> Result<(), String> {
    if let ["<command>", rest @ ..] = words {
        for child in public_commands(command) {
            check_reference_command(child, rest)?;
        }
        return Ok(());
    }
    if let [next, rest @ ..] = words
        && command.has_subcommands()
        && !next.starts_with(['-', '['])
    {
        // Each branch in "service install|start" must accept all following flags.
        for name in next.split('|') {
            let child = command
                .get_subcommands()
                .filter(|child| !child.is_hide_set())
                .find(|child| child.get_name_and_visible_aliases().contains(&name))
                .ok_or_else(|| format!("unknown command {name}"))?;
            check_reference_command(child, rest)?;
        }
        return Ok(());
    }
    for word in words.iter().flat_map(|word| word.split('|')) {
        let flag = word
            .trim_matches(['[', ']'])
            .split('=')
            .next()
            .unwrap_or_default();
        if flag.starts_with('-') && flag != "-" && !has_visible_flag(command, flag) {
            return Err(format!("{} has no {flag}", command.get_name()));
        }
    }
    Ok(())
}

fn has_visible_flag(command: &Command, flag: &str) -> bool {
    command
        .get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .any(|arg| {
            if let Some(long) = flag.strip_prefix("--") {
                arg.get_long_and_visible_aliases()
                    .is_some_and(|names| names.contains(&long))
            } else {
                arg.get_short_and_visible_aliases()
                    .is_some_and(|names| names.iter().any(|name| flag == format!("-{name}")))
            }
        })
}

fn has_long(command: &Command, name: &str) -> bool {
    command
        .get_arguments()
        .any(|arg| arg.get_long() == Some(name))
}

#[test]
fn every_tool_documents_its_cli_route_and_exposes_the_declared_worktree_inputs()
-> Result<(), String> {
    let root = generated_cli::command()?;
    for tool in mcp_handler::tool_definitions().map_err(|_| "missing definitions")? {
        let name = tool
            .name()
            .trim_start_matches("codevetra_")
            .replace('_', "-");
        let command = root
            .find_subcommand(&name)
            .ok_or_else(|| format!("missing {name}"))?;
        assert!(
            REFERENCE.contains(&format!("| `{}` | `codevetra {name}` |", tool.name())),
            "{name}"
        );
        assert!(has_long(command, "project-path"), "{name}");
        let properties = &tool.input_schema()["properties"];
        for (flag, field) in [
            ("scope-label", "scope"),
            ("scope-changed-paths-file", "scope"),
            ("overlay-path", "overlayPath"),
        ] {
            assert_eq!(
                has_long(command, flag),
                properties.get(field).is_some(),
                "{name} --{flag}"
            );
        }
    }
    Ok(())
}

#[test]
fn every_report_accepts_explicit_json() -> Result<(), String> {
    let mut root = generated_cli::command()?;
    root.build();
    for command in
        public_commands(&root).flat_map(|cmd| std::iter::once(cmd).chain(public_commands(cmd)))
    {
        if command.has_subcommands()
            || matches!(
                command.get_name(),
                "watch" | "serve" | "sync-if-dirty" | "install-hooks"
            )
        {
            continue;
        }
        let format = command
            .get_arguments()
            .find(|arg| arg.get_long() == Some("format"))
            .ok_or_else(|| format!("missing --format for {}", command.get_name()))?;
        assert!(
            format
                .get_possible_values()
                .iter()
                .any(|value| value.get_name() == "json"),
            "{}",
            command.get_name()
        );
    }
    Ok(())
}

#[test]
fn hook_commands_document_their_fixed_output() -> Result<(), String> {
    let root = generated_cli::command()?;
    for form in ["install-hooks --dry-run", "sync-if-dirty"] {
        let command = form.split_whitespace().next().ok_or("missing command")?;
        assert!(!has_long(
            root.find_subcommand(command).ok_or(command)?,
            "format"
        ));
        assert!(
            REFERENCE.contains(&format!("| `{form}` | No `--format`")),
            "{form}"
        );
    }
    Ok(())
}

#[test]
fn operator_commands_accept_named_project_roots_without_ambiguous_positionals() -> Result<(), String>
{
    for path in [
        "index",
        "embed",
        "embedding-status",
        "doctor",
        "sync-if-dirty",
        "install-hooks",
        "backend status",
        "backend logs",
        "llm smoke",
        "llm install",
    ] {
        let parse = |args: &[&str]| {
            generated_cli::parse_from(
                std::iter::once("codevetra")
                    .chain(path.split_whitespace())
                    .chain(args.iter().copied()),
            )
        };
        for flag in ["--project-path", "-p"] {
            parse(&[flag, "app"]).map_err(|error| format!("{path}: {error}"))?;
            assert!(parse(&["other", flag, "app"]).is_err(), "{path}");
        }
        parse(&["app"]).map_err(|error| format!("{path}: {error}"))?;
    }
    Ok(())
}

#[test]
fn output_choices_preserve_the_mcp_argument_contract() -> Result<(), String> {
    for (path, format, wire) in [
        ("graph entry", "json", None),
        ("affected src/lib.rs", "text", None),
        ("files src", "json", None),
        ("files src/lib.rs", "read", Some("read")),
        ("context entry", "text", Some("markdown")),
        ("context entry", "handoff", Some("handoff")),
        ("verify", "text", Some("markdown")),
        ("biomarkers", "json", Some("json")),
    ] {
        let args = std::iter::once("codevetra")
            .chain(path.split_whitespace())
            .chain(["--format", format]);
        let generated_cli::ParsedCli::Tool(tool) =
            generated_cli::parse_from(args).map_err(|error| format!("{path}: {error}"))?
        else {
            return Err(format!("missing tool for {path}"));
        };
        assert_eq!(
            tool.arguments()
                .get("format")
                .and_then(serde_json::Value::as_str),
            wire,
            "{path}"
        );
    }
    Ok(())
}

#[test]
fn exit_status_table_distinguishes_usage_from_readiness() {
    use crate::error_codes::{EXIT_FAILURE, EXIT_NOT_INITIALIZED, EXIT_NOT_READY};
    for (status, meaning) in [
        (0, "Success, including help and version output"),
        (
            EXIT_FAILURE,
            "Rejected command line or input, or failed operation",
        ),
        (
            EXIT_NOT_READY,
            "Readiness report failed for `doctor`, `setup` or `llm install`",
        ),
        (
            EXIT_NOT_INITIALIZED,
            "Required index missing, no state created",
        ),
    ] {
        assert!(REFERENCE.contains(&format!("| {status} | {meaning} |")));
    }
}

#[test]
fn important_query_flags_explain_what_they_select() -> Result<(), String> {
    let mut root = generated_cli::command()?;
    root.build();
    for (name, options) in [
        ("node", &["deep", "live-source", "include-betweenness"][..]),
        ("context", &["exact-name", "exact-reference", "no-code"]),
        (
            "graph",
            &["to", "to-symbol-id", "include-roles", "no-compact"],
        ),
        ("files", &["pattern", "symbols", "metadata", "no-metadata"]),
        (
            "compare-to-ref",
            &["head", "findings-delta", "include-edges"],
        ),
        ("affected", &["filter"]),
        ("tests-for", &["filter"]),
        ("admin", &["in", "out", "job-id", "api-key-env"]),
    ] {
        let command = root.find_subcommand(name).ok_or(name)?;
        for option in options {
            assert!(
                command.get_arguments().any(|arg| {
                    arg.get_long() == Some(*option)
                        && arg
                            .get_help()
                            .is_some_and(|help| !help.to_string().trim().is_empty())
                }),
                "missing help for {name} --{option}"
            );
        }
    }
    Ok(())
}

#[test]
fn generated_help_uses_public_option_names_in_place_of_internal_ids() -> Result<(), String> {
    let mut root = generated_cli::command()?;
    root.build();
    for child in public_commands(&root) {
        let help = child.clone().render_long_help().to_string();
        assert!(
            !help.contains("__generated") && !help.contains("__compat"),
            "{}",
            child.get_name()
        );
        assert!(
            !help.contains("CodeVetra tool argument"),
            "{}",
            child.get_name()
        );
    }
    Ok(())
}

#[test]
fn completion_keeps_canonical_commands_alongside_aliases() -> Result<(), String> {
    let root = generated_cli::command()?;
    let names = crate::completions::complete(root.clone(), &[String::new()]);
    for command in public_commands(&root) {
        for name in command.get_name_and_visible_aliases() {
            assert!(names.iter().any(|value| value == name), "missing {name}");
        }
    }
    assert!(
        !names
            .iter()
            .any(|name| name == "__complete" || name == "find-native")
    );
    let service =
        crate::completions::complete(root.clone(), &["service".to_owned(), String::new()]);
    assert!(service.iter().any(|name| name == "uninstall"));
    Ok(())
}

#[test]
fn help_completion_offers_canonical_commands_and_aliases() -> Result<(), String> {
    let root = generated_cli::command()?;
    let names = crate::completions::complete(root.clone(), &["help".to_owned(), String::new()]);
    for name in public_commands(&root).flat_map(Command::get_name_and_visible_aliases) {
        assert!(
            names.iter().any(|value| value == name),
            "missing help {name}"
        );
    }
    let nested = crate::completions::complete(
        root,
        &["help".to_owned(), "service".to_owned(), "un".to_owned()],
    );
    assert_eq!(nested, ["uninstall"]);
    Ok(())
}

#[test]
fn completion_handles_attached_values_actions_and_profiles() -> Result<(), String> {
    let root = generated_cli::command()?;
    for (line, expected) in [
        ("find --by=hy", "--by=hybrid"),
        ("find --mode fu", "fuzzy"),
        ("serve --profile read", "read-only"),
        ("admin scip-i", "scip-import"),
        ("llm setup --preset je", "jev"),
        ("service sta", "status"),
        ("review --re", "--ref"),
    ] {
        let words = line
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert!(
            crate::completions::complete(root.clone(), &words)
                .iter()
                .any(|value| value == expected),
            "{line}"
        );
    }
    Ok(())
}
