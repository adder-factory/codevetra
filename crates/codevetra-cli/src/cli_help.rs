//! Short command listings and runnable examples for the combined clap tree.
use clap::Command;

const OPERATOR_EXAMPLES: &[(&str, &str)] = &[
    ("codevetra", "status --format json"),
    ("codevetra index", ". --workers 4"),
    ("codevetra status", "--project-path . --format json"),
    ("codevetra embed", ". --workers 2"),
    (
        "codevetra embedding-status",
        "--project-path . --format json",
    ),
    (
        "codevetra show",
        "11111111-1111-4111-8111-111111111111 --context-lines 5",
    ),
    ("codevetra export", "--format dot --limit 100"),
    ("codevetra similar", "entry --top-k 3"),
    ("codevetra sync-if-dirty", ". --quiet"),
    ("codevetra install-hooks", "--dry-run"),
    ("codevetra mcp-budget", "--profile coding --format json"),
    ("codevetra completions", "bash"),
    ("codevetra man", ""),
    ("codevetra guide", "--format text"),
    ("codevetra doctor", "--project-path . --format json"),
    ("codevetra backend", "status"),
    ("codevetra backend status", "--project-path . --format json"),
    ("codevetra backend start", "--dry-run"),
    ("codevetra backend restart", "--dry-run --tier embed"),
    ("codevetra backend stop", "--project-path ."),
    ("codevetra backend logs", "--lines 20 --tier embed"),
    ("codevetra backend cleanup", "--minimum-age-hours 24"),
    ("codevetra llm", "smoke --format json"),
    ("codevetra llm setup", "--preset skip"),
    ("codevetra llm smoke", "--project-path . --format json"),
    ("codevetra llm install", "--minimal"),
    ("codevetra llm migrate-credentials", "--format json"),
    ("codevetra upgrade", "--project-path . --format json"),
    ("codevetra install", "--print-config codex --location local"),
    ("codevetra uninstall", "--target codex --location local"),
    ("codevetra serve", "--mcp --project-path . --profile coding"),
    ("codevetra watch", "--project-path . --idle-exit 30m"),
    ("codevetra service", "list"),
    (
        "codevetra service install",
        "--project-path . --idle-exit 30m",
    ),
    ("codevetra service start", "--project-path ."),
    ("codevetra service stop", "--project-path ."),
    ("codevetra service disable", "--project-path ."),
    ("codevetra service status", "--project-path . --format json"),
    ("codevetra service list", "--format json"),
    ("codevetra db", "usage"),
    ("codevetra db usage", "--project-path . --format json"),
    ("codevetra db migrate", "--to rocksdb --project-path ."),
    (
        "codevetra db prune",
        "--maximum-deletions 1 --confirm prune-old-generations",
    ),
    ("codevetra migrate-name", "--project-path ."),
    (
        "codevetra relocate",
        "--project-path . --from-project-path /srv/projects/app",
    ),
];

pub(super) fn operator(command: Command) -> Command {
    operator_help(command, "codevetra")
}

fn operator_help(command: Command, path: &str) -> Command {
    let Some((_, arguments)) = OPERATOR_EXAMPLES.iter().find(|(name, _)| *name == path) else {
        return command;
    };
    command
        .after_long_help(example(path, arguments))
        .mut_subcommands(|child| {
            let name = format!("{path} {}", child.get_name());
            operator_help(child, &name)
        })
}

// Keep the full tool contract in long help and use a short summary in the parent listing.
const TOOL_HELP: &[(&str, &str, &str)] = &[
    (
        "admin",
        "Manage indexes, models and project maintenance.",
        "embedding-status --format json",
    ),
    (
        "affected",
        "Select tests for changed files or symbols.",
        "src/lib.rs --format json",
    ),
    (
        "ask",
        "Ask a question with repository evidence or use local chat.",
        "entry --retrieval-mode deterministic",
    ),
    (
        "at-range",
        "Find declarations that overlap a source range.",
        "src/lib.rs 1 20",
    ),
    (
        "biomarkers",
        "Inspect code health findings and detector statistics.",
        "--mode stats --format json",
    ),
    (
        "blame",
        "Trace changes to a symbol or source lines in Git.",
        "entry --limit 5",
    ),
    (
        "changed-since",
        "List source changes since indexing or a timestamp.",
        "--format json",
    ),
    (
        "compare-to-ref",
        "Compare the checkout or a second Git revision with a base.",
        "--ref HEAD",
    ),
    (
        "context",
        "Build a coding task packet with ranked evidence.",
        "entry --mode deterministic --format json",
    ),
    (
        "coverage",
        "Inspect or manage test coverage for the indexed project.",
        "--mode stats",
    ),
    (
        "dead-code",
        "Identify possibly unreachable declarations.",
        "--via rule --limit 10",
    ),
    (
        "deps",
        "Check for unused dependencies or gaps in resolution.",
        "--mode coverage",
    ),
    (
        "digest",
        "Summarize entry points, hotspots and project health.",
        "--format json",
    ),
    (
        "entry-points",
        "List public interfaces, commands and routes.",
        "--bucket public-exports --limit 10",
    ),
    (
        "explore",
        "Follow a question through related code.",
        "entry",
    ),
    (
        "files",
        "Browse indexed files, dependencies, symbols and source.",
        "src/lib.rs --format read --json",
    ),
    (
        "find",
        "Search names, references, paths or indexed source.",
        "entry --by name --mode fuzzy --format text",
    ),
    (
        "graph",
        "Follow calls, dependencies, impact or similarity.",
        "entry --direction callers --depth 2",
    ),
    (
        "history",
        "Inspect Git history and files that change together.",
        "--file src/lib.rs --mode commits",
    ),
    (
        "host",
        "Inspect the host or discover project roots.",
        "--mode diagnostics",
    ),
    (
        "hotspots",
        "Rank symbols by risk, maintenance cost or brittleness.",
        "--category risk --limit 10",
    ),
    (
        "imports",
        "Audit import sites and unresolved targets.",
        "--target unresolvable",
    ),
    (
        "navigate",
        "Resolve a source position or follow references.",
        "definition --file src/lib.rs --line 1 --column 1",
    ),
    (
        "node",
        "Inspect one declaration or a batch of names.",
        "entry --kind function --format json",
    ),
    (
        "note",
        "List, create or delete project and symbol notes.",
        "list",
    ),
    (
        "numerical",
        "Inspect numerical sites, hazards and coverage.",
        "sites --limit 10",
    ),
    (
        "playbook",
        "Read the coding workflow and tool selection guide.",
        "--format text",
    ),
    (
        "propose-rename",
        "Preview the references and conflicts for a rename.",
        "entry start",
    ),
    (
        "review",
        "Review changes, code health or project readiness.",
        "context --ref HEAD --format json",
    ),
    (
        "role",
        "Inspect or classify symbol roles.",
        "--symbol entry --via rule",
    ),
    (
        "session",
        "Manage investigations, usage records and macros.",
        "list",
    ),
    (
        "summaries",
        "List pending summaries or save completed ones.",
        "pending --limit 5",
    ),
    (
        "tests-for",
        "Find tests related to a symbol.",
        "entry --limit 10",
    ),
    (
        "trace-to-culprits",
        "Trace stack frames to candidate Git commits.",
        "src/lib.rs:12",
    ),
    (
        "verify",
        "Plan verification commands and tests for a change.",
        "--ref HEAD --format json",
    ),
];

pub(super) fn tool(command: Command) -> Command {
    let Some(&(name, summary, arguments)) = TOOL_HELP
        .iter()
        .find(|(name, ..)| *name == command.get_name())
    else {
        return command;
    };
    let path = format!("codevetra {name}");
    let details = command.get_long_about().map_or_default(ToString::to_string);
    command
        .about(summary)
        .long_about(format!("{summary}\n\n{details}"))
        .after_long_help(example(&path, arguments))
}

fn example(path: &str, arguments: &str) -> String {
    format!("Example\n  {path} {arguments}")
        .trim_end()
        .to_owned()
}

pub(super) fn argument(command: &str, name: &str) -> Option<&'static str> {
    Some(match (command, name) {
        ("changed-since", "since") => "Use a timestamp in ISO 8601 or Unix milliseconds.",
        ("graph", "since") => "Cursor returned by a previous graph request.",
        ("note", "since") => "Show notes since this Unix time in milliseconds.",
        ("note", "kind") => "Choose the type of note.",
        ("node", "deep") => "Record a deep inspection request in the result.",
        ("files", "symbols") => "Include symbols with the file listing.",
        ("host", "path") => "Start discovery at this directory.",
        ("numerical", "path") => "Restrict sites to this project-relative source file.",
        ("coverage", "source") => "Select a named coverage dataset.",
        ("coverage", "includeTests") => "Exclude tests from coverage results.",
        ("admin", "dir") => "Directory for downloaded models.",
        ("admin", "force") => "Force an index even when the source digest matches.",
        ("admin", "fix") => "Repair safe local state gaps during the doctor check.",
        ("admin", "maxAgeDays") => "Compatibility option. Omit for current actions.",
        _ => return shared_argument(name),
    })
}

fn shared_argument(name: &str) -> Option<&'static str> {
    Some(match name {
        "excludeFixtures" => "Include fixtures in the results.",
        "includeInstallTargets" => "Omit install targets from diagnostics.",
        "suppressLineRangeOnly" => "Keep changes that affect only line ranges.",
        "allowStale" => "Permit explicitly labeled stale index evidence.",
        "lowTokens" => "Use a compact response.",
        "symbol" => "Declaration name or qualified name.",
        "symbolId" => "Exact declaration ID from find or node.",
        "kind" => "Filter by declaration kind.",
        "detail" => "Select a source preview or the full declaration.",
        "direction" => "Choose which relationships to follow.",
        "edgeKind" => "Restrict traversal to one kind of edge.",
        "language" | "languageFilter" => "Limit results to this language.",
        "sameLanguage" => "Require the same language as the starting symbol.",
        "differentLanguage" => "Require a different language from the starting symbol.",
        "code" => "Include source when available.",
        "includeCallers" => "Include callers of the selected declaration.",
        "includeCallees" => "Include declarations called by this symbol.",
        "includeBiomarkers" => "Include code health findings.",
        "includeTests" => "Include related tests.",
        "baseRef" | "ref" => "Git revision to compare against.",
        "file" => "Project-relative file path.",
        "overlayPath" => "Read live changes from a linked Git worktree.",
        "mode" => "Select the operation to run.",
        "start" => "Starting symbol name or ID.",
        "to" => "Destination symbol for --direction path.",
        "toSymbolId" => "Destination ID for --direction path.",
        "compact" => "Return a smaller projection of each result.",
        "modelId" => "Embedding model ID for similarity search.",
        "includeRoles" => "Include symbol roles.",
        "includeBetweenness" => "Include sampled betweenness centrality.",
        "liveSource" => "Request live source with --code and report its availability.",
        "filter" => "Filter test paths with a glob.",
        "pattern" => "Filter indexed paths with a glob.",
        "metadata" | "includeMetadata" => "Include file metadata.",
        "includeImports" => "Include imports in the symbol outline.",
        "includeParameters" => "Include parameters in the symbol outline.",
        "dirPath" => "Directory for the module view.",
        "pathFilter" => "Restrict results to matching project paths.",
        "exactName" => "Anchor the task at an exact declaration name.",
        "exactPath" => "Anchor the task at a project-relative path.",
        "exactReference" => "Anchor the task at an exact reference.",
        "after" => "Continue from the previous response cursor.",
        "query" => "Question or identifier to explore.",
        "summary" => "Return a summary without source excerpts.",
        "diff" => "Select ranges from a unified diff.",
        "head" => "Compare --ref with this revision instead of the working tree.",
        "findingsDelta" => "Report changes in code health findings.",
        "includeEdges" => "Include graph edge changes.",
        "newName" => "Proposed replacement name.",
        "trace" => "Stack trace containing project-relative file and line locations.",
        "system" => "System prompt for the model.",
        "dynamic" => "Select dynamic import sites.",
        "extMissing" => "Select import targets missing a file extension.",
        "hazard" => "Restrict sites to a hazard category.",
        "hazardsOnly" => "Show only sites with a reported hazard.",
        "operation" => "Select the operation to inspect.",
        "precision" => "Filter by numerical precision.",
        "minCommits" => "Minimum commit count for a hotspot.",
        "recencyDays" => "Recency window in days.",
        "clear" => "Compatibility flag. Loading already replaces the named dataset.",
        "reportPath" => "LCOV report to load.",
        "text" => "Note body.",
        "author" => "Author of the note.",
        "id" => "Session ID.",
        "name" => "Macro name.",
        "label" => "Session label.",
        "objective" => "Investigation objective.",
        "model" => "Model identifier.",
        "modelHint" => "Model hint for pending summaries.",
        "jobId" => "Job ID for status or cancellation.",
        "in" => "Project-relative SCIP input path.",
        "out" => "Project-relative SCIP output path.",
        "kinds" => "Comma-separated symbol kinds.",
        "edgeKinds" => "Comma-separated graph edge kinds.",
        "filePrefix" => "Project path prefix for graph export.",
        "languages" => "Comma-separated languages for graph export.",
        "preset" => "Model configuration preset.",
        "minimal" => "Select the minimal model set.",
        "writeConfig" => "Write project configuration after installing models.",
        "endpoint" => "Model provider endpoint.",
        "apiKeyEnv" => "Name of the environment variable holding the provider key.",
        _ => return None,
    })
}

/// A valid find selector in the wrong field cannot be corrected by edit distance.
/// Check the parser's actual choices so unrelated mode flags retain their own hints.
pub(super) fn parse_error(command: &Command, mut error: clap::Error) -> clap::Error {
    use clap::error::{ContextKind, ContextValue};

    if let (Some(ContextValue::String(value)), Some(ContextValue::Strings(choices))) = (
        error.get(ContextKind::InvalidValue),
        error.get(ContextKind::ValidValue),
    ) && let Some(tip) = search_tip(command, value, choices)
    {
        error.insert(
            ContextKind::Suggested,
            ContextValue::StyledStrs(vec![tip.into()]),
        );
    }
    error
}

fn search_tip(command: &Command, value: &str, choices: &[String]) -> Option<String> {
    let find = command.find_subcommand("find")?;
    let values = |flag| {
        find.get_arguments()
            .find(|arg| arg.get_long() == Some(flag))
            .map(clap::Arg::get_possible_values)
    };
    let by = values("by")?;
    let mode = values("mode")?;
    let selected = |options: &[clap::builder::PossibleValue]| {
        options
            .iter()
            .map(clap::builder::PossibleValue::get_name)
            .eq(choices.iter().map(String::as_str))
    };
    if selected(&by) && mode.iter().any(|v| v.get_name() == value) {
        Some(format!("use --by name --mode {value}"))
    } else if selected(&mode) && by.iter().any(|v| v.get_name() == value) {
        Some(format!("use --by {value}"))
    } else {
        None
    }
}
