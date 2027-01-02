//! Measures what the tool list costs a host at startup, and its limits.

use std::{collections::BTreeSet, process::ExitCode};

mod arithmetic;
use arithmetic::estimate_tokens;

use crate::guidance::Guidance;
use codevetra_mcp::{ToolDefinition, ToolProfile};
use num_traits::ToPrimitive as _;
use serde::Serialize;

/// Characters the server instructions may add to the tool list.
const INSTRUCTIONS_CHARACTER_LIMIT: usize = 3_000;
/// How far below each limit a release should stay.
const TARGET_MARGIN: usize = 2_500;
/// Characters of the tools that hosts are asked to load at startup.
const UP_FRONT_CHARACTER_LIMIT: usize = 20_000;

/// The most tools and `tools/list` characters one profile may advertise: one
/// tool and about a tenth of its size above what it measured when set. This is
/// the only place the per-profile limits are set; `docs/PERF-TUNING.md` gives
/// the measurements behind them.
const fn profile_limits(profile: ToolProfile) -> (usize, usize) {
    match profile {
        ToolProfile::Full | ToolProfile::Core => (37, 86_000),
        ToolProfile::ReadOnly => (30, 66_000),
        ToolProfile::Review => (19, 48_000),
        ToolProfile::Coding => (16, 41_000),
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct LoadMetric {
    chars: usize,
    estimated_tokens: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Contributor {
    name: String,
    chars: usize,
    estimated_tokens: usize,
    share_of_tools_list: f64,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    tool_count: usize,
    tools_list_chars: usize,
    combined_chars: usize,
    up_front_chars: usize,
}

impl Limits {
    const fn of(profile: ToolProfile) -> Self {
        let (tool_count, tools_list_chars) = profile_limits(profile);
        Self {
            tool_count,
            tools_list_chars,
            combined_chars: tools_list_chars.saturating_add(INSTRUCTIONS_CHARACTER_LIMIT),
            up_front_chars: UP_FRONT_CHARACTER_LIMIT,
        }
    }

    const fn targets(self) -> Self {
        Self {
            tool_count: self.tool_count,
            tools_list_chars: self.tools_list_chars.saturating_sub(TARGET_MARGIN),
            combined_chars: self.combined_chars.saturating_sub(TARGET_MARGIN),
            up_front_chars: self.up_front_chars.saturating_sub(TARGET_MARGIN),
        }
    }
}

/// The tools a host loads together, and their `tools/list` size.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolGroup {
    tool_count: usize,
    #[serde(flatten)]
    load: LoadMetric,
}

/// One measured value above its limit.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OverLimit {
    measure: &'static str,
    measured: usize,
    limit: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct McpBudgetReport {
    profile: String,
    write_tools: bool,
    disabled_tools: Vec<String>,
    tool_count: usize,
    tools_list: LoadMetric,
    up_front_tools: ToolGroup,
    deferred_tools: ToolGroup,
    initialize: LoadMetric,
    combined_startup: LoadMetric,
    full_playbook: LoadMetric,
    limits: Limits,
    targets: Limits,
    over_limit: Vec<OverLimit>,
    top_schema_contributors: Vec<Contributor>,
}

impl McpBudgetReport {
    const fn within_limits(&self) -> bool {
        self.over_limit.is_empty()
    }

    /// A check fails on any value above its limit; a plain report never does.
    pub(super) const fn exit_code(&self, check: bool) -> ExitCode {
        if check && !self.within_limits() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }
}

pub(super) struct McpBudgetInput<'value> {
    pub(super) definitions: Vec<ToolDefinition>,
    pub(super) profile: ToolProfile,
    pub(super) read_only_only: bool,
    pub(super) disabled: &'value [String],
    pub(super) top: usize,
}

pub(super) fn measure(input: McpBudgetInput<'_>) -> Result<McpBudgetReport, String> {
    let McpBudgetInput {
        definitions,
        profile,
        read_only_only,
        disabled,
        top,
    } = input;
    let read_only_only = read_only_only || profile == ToolProfile::ReadOnly;
    let disabled_set = disabled.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut tools = definitions
        .into_iter()
        .filter(|definition| definition.offered_in(profile, read_only_only))
        .filter(|definition| !disabled_set.contains(definition.name()))
        .collect::<Vec<_>>();
    tools.sort_by(|left, right| left.name().cmp(right.name()));
    let guidance = Guidance::new(&tools, read_only_only);
    let tools_list_chars = tools_list_chars(&tools)?;
    let (up_front, deferred) = tools
        .iter()
        .partition::<Vec<_>, _>(|definition| definition.always_load());
    let initialize_chars = serde_json::to_string(&serde_json::json!({
        "instructions": guidance.instructions()
    }))
    .map_err(|_| "could not measure MCP initialize payload".to_owned())?
    .len();
    let playbook_chars = serde_json::to_string(&serde_json::json!({
        "instructions": guidance.playbook()
    }))
    .map_err(|_| "could not measure MCP playbook payload".to_owned())?
    .len();
    let mut contributors = tools
        .iter()
        .map(|definition| {
            let chars = serde_json::to_string(definition).map_or(0, |value| value.len());
            Contributor {
                name: definition.name().to_owned(),
                chars,
                estimated_tokens: estimate_tokens(chars),
                share_of_tools_list: if tools_list_chars == 0 {
                    0.0
                } else {
                    chars.to_f64().unwrap_or(f64::MAX)
                        / tools_list_chars.to_f64().unwrap_or(f64::MAX)
                        * 100.0
                },
            }
        })
        .collect::<Vec<_>>();
    contributors.sort_by(|left, right| {
        right
            .chars
            .cmp(&left.chars)
            .then(left.name.cmp(&right.name))
    });
    contributors.truncate(top);
    let combined_chars = tools_list_chars.saturating_add(initialize_chars);
    let up_front_tools = tool_group(&up_front)?;
    let limits = Limits::of(profile);
    let over_limit = [
        ("toolCount", tools.len(), limits.tool_count),
        ("toolsListChars", tools_list_chars, limits.tools_list_chars),
        ("combinedChars", combined_chars, limits.combined_chars),
        (
            "upFrontChars",
            up_front_tools.load.chars,
            limits.up_front_chars,
        ),
    ]
    .into_iter()
    .filter(|(_, measured, limit)| measured > limit)
    .map(|(measure, measured, limit)| OverLimit {
        measure,
        measured,
        limit,
    })
    .collect();
    Ok(McpBudgetReport {
        profile: profile_name(profile).to_owned(),
        write_tools: !read_only_only,
        disabled_tools: disabled_set.into_iter().map(str::to_owned).collect(),
        tool_count: tools.len(),
        tools_list: metric(tools_list_chars),
        up_front_tools,
        deferred_tools: tool_group(&deferred)?,
        initialize: metric(initialize_chars),
        combined_startup: metric(combined_chars),
        full_playbook: metric(playbook_chars),
        limits,
        targets: limits.targets(),
        over_limit,
        top_schema_contributors: contributors,
    })
}

fn tools_list_chars<Tool: Serialize>(tools: &[Tool]) -> Result<usize, String> {
    serde_json::to_string(&serde_json::json!({"tools": tools}))
        .map(|list| list.len())
        .map_err(|_| "could not measure MCP tools/list".to_owned())
}

fn tool_group(tools: &[&ToolDefinition]) -> Result<ToolGroup, String> {
    Ok(ToolGroup {
        tool_count: tools.len(),
        load: metric(tools_list_chars(tools)?),
    })
}

/// One line that says whether the profile fits, naming every value that does not.
fn verdict(report: &McpBudgetReport) -> String {
    if report.within_limits() {
        return "Within every hard guard.".to_owned();
    }
    let values = report
        .over_limit
        .iter()
        .map(|over| format!("{} {} > {}", over.measure, over.measured, over.limit))
        .collect::<Vec<_>>();
    format!("OVER LIMIT: {}.", values.join(", "))
}

pub(super) fn render(report: &McpBudgetReport) -> String {
    let disabled = if report.disabled_tools.is_empty() {
        "none".to_owned()
    } else {
        report.disabled_tools.join(", ")
    };
    let mut lines = vec![
        "MCP Load Budget".to_owned(),
        String::new(),
        format!("Profile: {}", report.profile),
        format!(
            "Write tools: {}",
            if report.write_tools {
                "enabled"
            } else {
                "disabled"
            }
        ),
        format!("Disabled tools: {disabled}"),
        "Token counts are estimated as characters / 4.".to_owned(),
        String::new(),
        "| Payload | Chars | Est. tokens |".to_owned(),
        "|---|---:|---:|".to_owned(),
        format!(
            "| tools/list ({} tools) | {} | ~{} |",
            report.tool_count, report.tools_list.chars, report.tools_list.estimated_tokens
        ),
        format!(
            "| - loaded at startup ({} tools) | {} | ~{} |",
            report.up_front_tools.tool_count,
            report.up_front_tools.load.chars,
            report.up_front_tools.load.estimated_tokens
        ),
        format!(
            "| - deferred where supported ({} tools) | {} | ~{} |",
            report.deferred_tools.tool_count,
            report.deferred_tools.load.chars,
            report.deferred_tools.load.estimated_tokens
        ),
        format!(
            "| initialize instructions | {} | ~{} |",
            report.initialize.chars, report.initialize.estimated_tokens
        ),
        format!(
            "| combined startup load | {} | ~{} |",
            report.combined_startup.chars, report.combined_startup.estimated_tokens
        ),
        format!(
            "| full playbook (on demand) | {} | ~{} |",
            report.full_playbook.chars, report.full_playbook.estimated_tokens
        ),
        String::new(),
        format!(
            "Hard guard: <= {} tools, <= {} tools/list chars, <= {} combined startup chars, <= {} chars loaded at startup.",
            report.limits.tool_count,
            report.limits.tools_list_chars,
            report.limits.combined_chars,
            report.limits.up_front_chars
        ),
        format!(
            "Release target: <= {} tools/list chars, <= {} combined startup chars.",
            report.targets.tools_list_chars, report.targets.combined_chars
        ),
        verdict(report),
        String::new(),
        format!(
            "Top schema contributors ({}):",
            report.top_schema_contributors.len()
        ),
        "| Tool | Chars | Est. tokens | Share of tools/list |".to_owned(),
        "|---|---:|---:|---:|".to_owned(),
    ];
    for contributor in &report.top_schema_contributors {
        lines.push(format!(
            "| {} | {} | ~{} | {:.1}% |",
            contributor.name,
            contributor.chars,
            contributor.estimated_tokens,
            contributor.share_of_tools_list
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

const fn metric(chars: usize) -> LoadMetric {
    LoadMetric {
        chars,
        estimated_tokens: estimate_tokens(chars),
    }
}

const fn profile_name(profile: ToolProfile) -> &'static str {
    match profile {
        ToolProfile::Full => "full",
        ToolProfile::Core => "core",
        ToolProfile::Coding => "coding",
        ToolProfile::ReadOnly => "read-only",
        ToolProfile::Review => "review",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codevetra_mcp::{ToolAnnotations, ToolDefinitionInput, ToolProfiles};
    use serde_json::{Value, json};

    const PROFILES: [ToolProfile; 5] = [
        ToolProfile::Full,
        ToolProfile::Core,
        ToolProfile::Coding,
        ToolProfile::ReadOnly,
        ToolProfile::Review,
    ];

    fn tool(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition::new(
            ToolDefinitionInput::new(name, description, json!({"type":"object","properties":{}}))
                .with_profiles(ToolProfiles::CORE),
        )
        .unwrap_or_else(|error| panic!("{name} contract failed: {error}"))
    }

    fn report(
        definitions: Vec<ToolDefinition>,
        profile: ToolProfile,
        read_only_only: bool,
        disabled: &[String],
    ) -> McpBudgetReport {
        measure(McpBudgetInput {
            definitions,
            profile,
            read_only_only,
            disabled,
            top: 3,
        })
        .unwrap_or_else(|error| panic!("budget failed: {error}"))
    }

    fn json_report(report: &McpBudgetReport) -> Value {
        serde_json::to_value(report).unwrap_or_else(|error| panic!("report: {error}"))
    }

    fn same_exit(actual: ExitCode, expected: ExitCode) {
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }

    #[test]
    fn every_profile_of_the_real_tool_list_fits_its_startup_limits() {
        let mut over = Vec::new();
        for profile in PROFILES {
            let definitions = crate::mcp_handler::tool_definitions()
                .unwrap_or_else(|error| panic!("tool list: {error}"));
            let report = report(definitions, profile, false, &[]);
            println!("{}", render(&report));
            if !report.within_limits() {
                over.push(format!("{profile}: {}", verdict(&report)));
            }
            assert_eq!(report.up_front_tools.tool_count, 6, "{profile}");
            assert_eq!(
                report.up_front_tools.tool_count + report.deferred_tools.tool_count,
                report.tool_count,
                "{profile}"
            );
        }
        assert!(over.is_empty(), "{}", over.join("\n"));
    }

    #[test]
    fn values_above_a_limit_are_named_and_fail_only_a_check() {
        let many = (0..38)
            .map(|index| tool(&format!("codevetra_tool_{index}"), &"x".repeat(3_000)))
            .collect::<Vec<_>>();
        let over = report(many, ToolProfile::Core, false, &[]);
        let limits = json_report(&over)["limits"].clone();
        let named = json_report(&over)["overLimit"].clone();
        assert_eq!(
            named
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| (row["measure"].clone(), row["limit"].clone()))
                .collect::<Vec<_>>(),
            [
                (json!("toolCount"), limits["toolCount"].clone()),
                (json!("toolsListChars"), limits["toolsListChars"].clone()),
                (json!("combinedChars"), limits["combinedChars"].clone()),
            ]
        );
        assert!(render(&over).contains("OVER LIMIT: toolCount 38 > 37, toolsListChars "));
        same_exit(over.exit_code(true), ExitCode::FAILURE);
        same_exit(over.exit_code(false), ExitCode::SUCCESS);

        let small = report(
            vec![tool("codevetra_read", "Read evidence.")],
            ToolProfile::Core,
            false,
            &[],
        );
        assert_eq!(json_report(&small)["overLimit"], json!([]));
        assert!(render(&small).contains("Within every hard guard."));
        same_exit(small.exit_code(true), ExitCode::SUCCESS);
    }

    #[test]
    fn tools_loaded_at_startup_are_measured_apart_from_deferred_ones() {
        let early = tool("codevetra_find", &"x".repeat(1_000)).with_always_load();
        let late = tool("codevetra_later", "Later.");
        let measured = json_report(&report(vec![early, late], ToolProfile::Core, false, &[]));
        assert_eq!(measured["upFrontTools"]["toolCount"], 1);
        assert_eq!(measured["deferredTools"]["toolCount"], 1);
        let chars = |group: &str| measured[group]["chars"].as_u64().unwrap_or_default();
        assert!(chars("upFrontTools") > 1_000);
        assert!(chars("deferredTools") < 1_000);
        assert!(chars("upFrontTools") < chars("toolsList"));
    }

    #[test]
    fn budget_filters_profiles_write_tools_and_exact_disabled_names() {
        let read = tool("codevetra_read", "Read evidence.").with_annotations(ToolAnnotations {
            read_only_hint: Some(true),
            ..ToolAnnotations::default()
        });
        let write = tool("codevetra_write", "Write evidence.");
        let definitions = vec![read, write];
        let count = |profile, read_only_only, disabled: &[String]| {
            report(definitions.clone(), profile, read_only_only, disabled).tool_count
        };
        assert_eq!(count(ToolProfile::Core, false, &[]), 2);
        assert_eq!(count(ToolProfile::Core, true, &[]), 1);
        assert_eq!(count(ToolProfile::Coding, false, &[]), 0);
        assert_eq!(
            count(ToolProfile::Core, false, &["codevetra_read".to_owned()]),
            1
        );
    }
}
