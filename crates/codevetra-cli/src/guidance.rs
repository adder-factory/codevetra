//! The guidance an agent reads: the server instructions and the playbook. Both
//! name only tools the caller has, so that no step sends it to an unknown one.

use codevetra_mcp::ToolDefinition;
use std::collections::BTreeSet;

const PREFIX: &str = "codevetra_";

/// Tools that narrow a task to its exact code, in the order to try them.
const NARROWING: [&str; 6] = ["entry_points", "files", "at_range", "find", "node", "graph"];

/// The question each tool answers.
const ROUTES: [(&str, &str); 11] = [
    (
        "status",
        "Project generation, counts, freshness, or job readiness: `codevetra_status`.",
    ),
    (
        "biomarkers",
        "Use `codevetra_biomarkers` for ranked findings, symbols, stats or coverage. Ranked results use normalized incoming edge site counts. Historical results omit live layer analysis and match only stored finding names in symbol mode. `allowStale` applies to the source index separately.",
    ),
    (
        "context",
        "Route an unfamiliar bug, feature, refactor, architecture, docs, or test task: `codevetra_context`.",
    ),
    (
        "find",
        "Find an exact qualified name, path, reference, fuzzy name, BM25 result or hybrid result with `codevetra_find`. Lexical search accepts 1 to 32 distinct terms including identifier parts. For a named read limit try fewer or rarer terms, or exact name lookup.",
    ),
    (
        "entry_points",
        "Discover typed routes, commands, MCP tools, CLI declarations, and public API boundaries: `codevetra_entry_points`.",
    ),
    (
        "files",
        "List files by directory/language: `codevetra_files`.",
    ),
    (
        "at_range",
        "Resolve symbols overlapping a diff hunk or source range: `codevetra_at_range`.",
    ),
    (
        "node",
        "Use `codevetra_node` to inspect a symbol with bounded live source. It filters by `kind`, prefers exact case, then breaks ties with `scope.changedPaths`. Inspect any ambiguous symbol with a listed `symbolId`.",
    ),
    (
        "graph",
        "Callers, callees, symmetric/reverse blast radius, exact edge filtering, shortest dependency paths, and stored-vector peers: `codevetra_graph` (`direction: path` plus `toSymbolId`, or `direction: similar` with model/score provenance).",
    ),
    (
        "affected",
        "Select tests through reverse structural impact: `codevetra_affected`.",
    ),
    (
        "review",
        "Review committed, staged, unstaged, and untracked changes against a ref: `codevetra_review`.",
    ),
];

const SEARCH_RULE: &str = "To find or trace code (symbols, callers, impact, tests), query CodeVetra before a text search. Use text search for exact text it did not return, non-code files, or when CodeVetra is stale or unavailable.";

/// Guidance for a caller that has exactly these tools.
pub(crate) struct Guidance {
    tools: BTreeSet<String>,
    read_only: bool,
}

/// The playbook for a server that lists every tool.
pub(crate) fn full_playbook() -> Result<String, String> {
    let tools = crate::mcp_handler::tool_definitions()
        .map_err(|_| "MCP tool contracts are invalid".to_owned())?;
    Ok(Guidance::new(&tools, false).playbook())
}

impl Guidance {
    /// `read_only` callers keep `codevetra_admin` for its diagnostics only.
    pub(crate) fn new<'tool>(
        offered: impl IntoIterator<Item = &'tool ToolDefinition>,
        read_only: bool,
    ) -> Self {
        Self {
            tools: offered
                .into_iter()
                .filter_map(|tool| tool.name().strip_prefix(PREFIX))
                .map(str::to_owned)
                .collect(),
            read_only,
        }
    }

    fn has(&self, tool: &str) -> bool {
        self.tools.contains(tool)
    }

    /// The offered ones of `tools`, as code when `quote` is set.
    fn named(&self, tools: &[&str], quote: &str) -> Vec<String> {
        tools
            .iter()
            .filter(|tool| self.has(tool))
            .map(|tool| format!("{quote}{PREFIX}{tool}{quote}"))
            .collect()
    }

    /// The text every client receives when it connects.
    pub(crate) fn instructions(&self) -> String {
        let narrowing = one_of(&self.named(&[&NARROWING[..], &["affected"]].concat(), ""));
        let mut sentences = vec![SEARCH_RULE.to_owned()];
        sentences.push(if self.has("status") {
            "Start with codevetra_status and do not treat stale or unknown-freshness graph evidence as current.".to_owned()
        } else {
            "Do not treat stale or unknown-freshness graph evidence as current.".to_owned()
        });
        sentences.extend(match (self.has("context"), narrowing) {
            (true, Some(tools)) => Some(format!(
                "Use codevetra_context for the concrete coding task, then narrow with {tools}."
            )),
            (true, None) => Some("Use codevetra_context for the concrete coding task.".to_owned()),
            (false, Some(tools)) => Some(format!("Narrow the task with {tools}.")),
            (false, None) => None,
        });
        sentences.push("Read live source before editing.".to_owned());
        sentences.push(if self.has("review") {
            "After changes, use codevetra_review against the intended base and run the repository's real quality gates.".to_owned()
        } else {
            "After changes, run the repository's real quality gates.".to_owned()
        });
        sentences.push("Preserve generation, freshness, confidence, abstention, provenance, multiplicity, and truncation in your reasoning.".to_owned());
        if self.has("admin") && !self.read_only {
            sentences
                .push("Use codevetra_admin only for explicit bounded lifecycle work.".to_owned());
        }
        if self.has("playbook") {
            sentences.push(
                "Call codevetra_playbook when you need the full workflow and tool-routing guide."
                    .to_owned(),
            );
        }
        sentences.join(" ")
    }

    /// The full workflow and tool-routing guide.
    pub(crate) fn playbook(&self) -> String {
        let steps = self
            .steps()
            .into_iter()
            .zip(1..)
            .map(|(step, number): (_, usize)| format!("{number}. {step}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut routes = ROUTES
            .iter()
            .filter(|(tool, _)| self.has(tool))
            .map(|(_, route)| (*route).to_owned())
            .collect::<Vec<_>>();
        if self.has("admin") {
            routes.push(
                if self.read_only {
                    "Read index, model and job diagnostics: `codevetra_admin`."
                } else {
                    "Use `codevetra_admin` to start, poll or cancel bounded index and embedding jobs. Its `biomarkers-refresh` action plans by default. Execution requires `dryRun: false` and `confirm: true`. For `refreshOutcome: alreadyRunning`, wait for completion and recheck the result. `recomputedAfterRetry` means a changed input was retried within the original deadline."
                }
                .to_owned(),
            );
        }
        let routes = routes
            .iter()
            .map(|route| format!("- {route}\n"))
            .collect::<Vec<_>>()
            .concat();
        let affected_tests = if self.has("affected") {
            AFFECTED_IN_WORKTREES
        } else {
            ""
        };
        let recovery = self.recovery();
        format!(
            "{INTRODUCTION}{steps}\n\n{recovery}\n\n## Which tool answers which question\n\n{SEARCH_RULE}\n\n{routes}{WORKTREES}{affected_tests}{DISCIPLINE}"
        )
    }

    /// What to do when the owner restarts, is busy or reports stale evidence.
    fn recovery(&self) -> String {
        let mut restart = vec![
            "After a Unix owner restart, keep the session open.",
            if self.has("status") {
                "Check `codevetra_status` on `_meta.ownerChanged`."
            } else {
                "The first reply from the new owner carries `_meta.ownerChanged`."
            },
            "Discard prior delta cursors and source handles.",
        ];
        if self.has("admin") {
            restart.push("Discard prior job and task IDs: the previous job outcome is unverified.");
            restart.push(if self.read_only {
                "Poll only with a current session job ID."
            } else {
                "Poll or cancel only with a current session job ID."
            });
        }
        if self.has("session") {
            restart.push("These checks also apply to macro steps. Inspect `failedSteps`.");
        }
        let mut load = Vec::new();
        if self.has("find") {
            load.push("On `owner_busy`, wait one second before retrying the source scan.");
        }
        if self.has("status") {
            load.push("Status reports the serving process's soft RocksDB block cache target in `autoSync.rocksdbMemoryMiB`.");
            load.push("Active watcher status reports `autoSync.heavyReadLimit` and `autoSync.hostIndexSlots`.");
        }
        load.push("Lookups can use the last complete revision during indexing.");
        let mut recovery = format!("{}\n\n{}", restart.join(" "), load.join(" "));
        if self.has("status") {
            recovery.push_str(WATCHER_STATUS);
        }
        if self.has("status") || self.has("biomarkers") {
            recovery.push_str(SAVED_FINDINGS);
        }
        recovery
    }

    fn steps(&self) -> Vec<String> {
        let freshness = if self.has("admin") && !self.read_only {
            "If freshness is stale or unknown, synchronize before trusting graph evidence, or opt into `allowStale` and label the limitation."
        } else {
            "If freshness is stale or unknown, have the index refreshed with `codevetra index` before trusting graph evidence, or opt into `allowStale` and label the limitation."
        };
        let mut steps = vec![if self.has("status") {
            format!("Call `codevetra_status`. {freshness}")
        } else {
            freshness.to_owned()
        }];
        if self.has("context") {
            steps.push("Call `codevetra_context` with the concrete coding task and any exact symbol, path, or reference anchors you know.".to_owned());
        }
        steps.push(self.narrowing_step());
        steps.push("Make the smallest coherent change.".to_owned());
        steps.extend(match (self.has("review"), self.has("affected")) {
            (true, true) => Some("Call `codevetra_review` against the intended base and `codevetra_affected` for structurally related tests."),
            (true, false) => Some("Call `codevetra_review` against the intended base."),
            (false, true) => Some("Call `codevetra_affected` for structurally related tests."),
            (false, false) => None,
        }.map(str::to_owned));
        steps.push(
            "Run the repository's real formatter, linter, type, test, security, and release gates."
                .to_owned(),
        );
        steps
    }

    fn narrowing_step(&self) -> String {
        let narrowing = one_of(&self.named(&NARROWING[1..], "`"));
        match (self.has(NARROWING[0]), narrowing) {
            (true, Some(tools)) => format!(
                "Orient with `codevetra_entry_points`, then narrow with {tools}; read the exact live source before editing."
            ),
            (true, None) => {
                "Orient with `codevetra_entry_points`; read the exact live source before editing."
                    .to_owned()
            }
            (false, Some(tools)) => {
                format!("Narrow with {tools}; read the exact live source before editing.")
            }
            (false, None) => "Read the exact live source before editing.".to_owned(),
        }
    }
}

/// `a`, `a or b`, or `a, b, or c`.
fn one_of(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [only] => Some(only.clone()),
        [first, second] => Some(format!("{first} or {second}")),
        [first @ .., last] => Some(format!("{}, or {last}", first.join(", "))),
    }
}

const INTRODUCTION: &str = r"# CodeVetra coding-agent playbook

CodeVetra is generation-scoped evidence over per-project RocksDB, code-aware BM25, model-scoped vectors, and a typed code graph. It helps you navigate and verify code; it does not replace reading current source, compiling, or testing.

## Reliable default loop

";

const WATCHER_STATUS: &str = r"

Check `watcherService.running` for a live watcher, including an `unmanaged` one. On `autoSyncSuspension`, check `reason`, `since` and `nextRetryAt` (Unix ms). Five capacity failures or five persistent failures with the same code pause fast retries across content edits. Check `capacityRetrySuppressed` and `repeatedFailureRetrySuppressed` in `autoSync`. Compare `capacity.neededBytes` with `limitBytes` and review `largestSources` before excluding generated caches. If no attempt is running or scheduled, fix the cause and have the project indexed with `codevetra index`. Verify freshness after recovery.

Inspect `autoSync.recentFailures` for `stage`, project-relative `path`, `errorClass` and `retrySucceeded`. Check `operationId` against the managed log when present. `transientReadFailures` counts reads recovered during a scan or within 60 seconds of the first interrupted read. Later recoveries stay in `errors`. `recoveredSourceChanges` counts verification drift resolved on retry.

Check `featureReadiness.biomarkers` before using a rollup. `featureReadiness.biomarkerAutoRefresh` shows the publication or minute thresholds (off by default). When due, the watcher waits for two quiet seconds and embedding catch-up before taking a host index slot. A new publication cancels an unfinished refresh. Check `autoSync` for `biomarkerRefreshes`, `biomarkerRefreshRetries`, `biomarkerRefreshAlreadyRunning`, `biomarkerRefreshFailures`, `biomarkerRefreshCancellations`, `lastBiomarkerErrorClass` and `lastEmbeddingErrorClass`.";

const SAVED_FINDINGS: &str = r"

Biomarkers can be stale even on a fresh index. When `stale: true`, keep the saved `generationId` separate from `currentGenerationId`. Check `reason` (`generation_changed` or `inputs_changed`), `changedFiles` and `changedFilesTruncated`. Inputs can change on the same graph. Use findings as current evidence only after refresh. In a linked worktree, the findings describe the main checkout. Read `worktreeOverlay` for worktree changes.";

const WORKTREES: &str = r"
## Linked Git worktrees

A worktree made with `git worktree add` needs no index of its own. Query it as usual, or name it in `overlayPath`, and do not index it. Indexed evidence then comes from the main checkout, and `worktreeOverlay` holds what the worktree changed.

- Results marked `changed` describe the main checkout's version of a file. Use the evidence under `worktreeOverlay` for the worktree's version.
- `state: scope_only` means the changed files were not read. Read them yourself.
- `differencesComplete: false` means other files can differ too. `uncertainty` says why, and indexing the main checkout again usually resolves it.
";

const AFFECTED_IN_WORKTREES: &str = r"- `codevetra_affected` lists direct tests of changed files in `affectedTests`. A file under `withoutEvidence` has no known direct test, which does not prove it is untested.
";

const DISCIPLINE: &str = r"- If neither checkout has an index, ask the user, then index the main checkout.

## Evidence discipline

Preserve the generation ID, freshness, confidence, abstention, search-channel ranks, edge/reference provenance, exact-versus-coarse precision, represented site count, and truncation flags. A candidate is a reason to inspect code, not proof. Ambiguous and unresolved references stay ambiguous; do not promote them by intuition.

Graph edges point source to target: caller to callee, importer to import, subtype to supertype, accessor to field, declaration to type/return type, test to subject, and container to child. Reverse impact walks incoming dependency edges.

## Profiles

- `coding`: context, discovery, source, graph, tests, and review.
- `core` and `full`: every tool, including bounded administration.
- `read-only`: every tool that changes nothing.
- `review`: comparing and verifying a change, plus navigation.

## Anti-patterns

- Do not present stale graph evidence as current.
- Do not use broad text scans when exact symbol/path/reference or graph evidence answers the question.
- Do not dump large source bodies when metadata and a narrow excerpt suffice.
- Do not retry by removing limits, deadlines, cancellation, or generation fences.
- Do not claim a change is safe because CodeVetra found no edge; run the real gates.
- Do not mutate the database or index merely to answer a read-only question.
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_handler::tool_definitions;
    use codevetra_mcp::ToolProfile;

    fn every_tool() -> Vec<ToolDefinition> {
        tool_definitions().unwrap_or_else(|error| panic!("tool list: {error}"))
    }

    fn named_tools(text: &str) -> BTreeSet<String> {
        text.split(|byte: char| !(byte.is_ascii_lowercase() || byte == '_'))
            .filter(|word| word.starts_with(PREFIX))
            .map(str::to_owned)
            .collect()
    }

    fn names<'tool>(tools: impl IntoIterator<Item = &'tool ToolDefinition>) -> BTreeSet<String> {
        tools
            .into_iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    fn assert_names_only(offered: &[ToolDefinition], read_only: bool, case: &str) {
        let guidance = Guidance::new(offered, read_only);
        let offered = names(offered);
        assert_eq!(
            guidance.playbook().contains("`autoSync.rocksdbMemoryMiB`"),
            offered.contains("codevetra_status"),
            "{case}"
        );
        for text in [guidance.instructions(), guidance.playbook()] {
            let missing = named_tools(&text)
                .difference(&offered)
                .cloned()
                .collect::<Vec<_>>();
            assert!(missing.is_empty(), "{case} names {missing:?}");
            assert!(text.contains(SEARCH_RULE), "{case}");
        }
    }

    #[test]
    fn guidance_names_only_the_tools_a_profile_has() {
        for profile in ToolProfile::EVERY {
            let offered = every_tool()
                .into_iter()
                .filter(|tool| tool.included_in(profile))
                .collect::<Vec<_>>();
            assert_names_only(
                &offered,
                profile == ToolProfile::ReadOnly,
                &format!("{profile}"),
            );
        }
    }

    #[test]
    fn guidance_drops_any_tool_that_is_turned_off() {
        let all = every_tool();
        assert_names_only(&[], false, "no tools");
        for hidden in names(&all) {
            let offered = all
                .iter()
                .filter(|tool| tool.name() != hidden)
                .cloned()
                .collect::<Vec<_>>();
            assert_names_only(&offered, false, &format!("without {hidden}"));
        }
    }

    #[test]
    fn the_full_guide_routes_to_every_core_navigation_tool() {
        let guidance = Guidance::new(&every_tool(), false);
        let playbook = guidance.playbook();
        for (tool, _) in ROUTES.iter().chain(&[("admin", "")]) {
            assert!(playbook.contains(&format!("`{PREFIX}{tool}`")), "{tool}");
        }
        assert!(playbook.contains("\n6. Run the repository's real formatter"));
        assert!(guidance.instructions().contains(
            "codevetra_entry_points, codevetra_files, codevetra_at_range, codevetra_find, codevetra_node, codevetra_graph, or codevetra_affected."
        ));
    }

    #[test]
    fn a_read_only_caller_is_not_told_to_change_the_index() {
        let guidance = Guidance::new(&every_tool(), true);
        for text in [guidance.instructions(), guidance.playbook()] {
            assert!(!text.contains("lifecycle work"), "{text}");
            assert!(!text.contains("synchronize"), "{text}");
        }
    }

    #[test]
    fn watcher_and_biomarker_guidance_follows_the_offered_tools() {
        let all = every_tool();
        for profile in ToolProfile::EVERY {
            let offered = all.iter().filter(|tool| tool.included_in(profile));
            check_watcher_guidance(&Guidance::new(offered, profile == ToolProfile::ReadOnly));
        }
        for hidden in [
            "codevetra_status",
            "codevetra_biomarkers",
            "codevetra_admin",
        ] {
            let offered = all.iter().filter(|tool| tool.name() != hidden);
            check_watcher_guidance(&Guidance::new(offered, false));
        }
        check_watcher_guidance(&Guidance::new(&all, true));
    }

    fn check_watcher_guidance(guide: &Guidance) {
        let playbook = guide.playbook();
        let instructions = guide.instructions();
        for (fact, visible) in [
            ("autoSyncSuspension", guide.has("status")),
            ("watcherService.running", guide.has("status")),
            ("autoSync.recentFailures", guide.has("status")),
            ("retrySucceeded", guide.has("status")),
            ("transientReadFailures", guide.has("status")),
            ("recoveredSourceChanges", guide.has("status")),
            ("biomarkerAutoRefresh", guide.has("status")),
            ("lastBiomarkerErrorClass", guide.has("status")),
            ("codevetra_biomarkers", guide.has("biomarkers")),
            ("stored finding names", guide.has("biomarkers")),
            ("biomarkers-refresh", guide.has("admin") && !guide.read_only),
            (
                "recomputedAfterRetry",
                guide.has("admin") && !guide.read_only,
            ),
            ("alreadyRunning", guide.has("admin") && !guide.read_only),
        ] {
            assert_eq!(playbook.contains(fact), visible, "{fact}");
            assert!(!instructions.contains(fact), "{fact}");
        }
    }

    #[test]
    fn every_profile_learns_to_recover_from_an_owner_restart_with_its_own_tools() {
        const FOR_ALL: [&str; 7] = [
            "keep the session open",
            "Check `codevetra_status` on `_meta.ownerChanged`",
            "Discard prior delta cursors and source handles",
            "On `owner_busy`, wait one second",
            "`autoSync.heavyReadLimit`",
            "`autoSync.hostIndexSlots`",
            "Lookups can use the last complete revision during indexing",
        ];
        const WITH_JOBS: [&str; 2] = [
            "the previous job outcome is unverified",
            "Poll or cancel only with a current session job ID",
        ];
        const WITH_MACROS: [&str; 2] = ["also apply to macro steps", "Inspect `failedSteps`"];
        for profile in ToolProfile::EVERY {
            let offered = every_tool()
                .into_iter()
                .filter(|tool| tool.included_in(profile))
                .collect::<Vec<_>>();
            let has = |name: &str| offered.iter().any(|tool| tool.name() == name);
            let playbook = Guidance::new(&offered, profile == ToolProfile::ReadOnly).playbook();
            for (facts, expected) in [
                (&FOR_ALL[..], true),
                (&WITH_JOBS[..], has("codevetra_admin")),
                (&WITH_MACROS[..], has("codevetra_session")),
            ] {
                for fact in facts {
                    assert_eq!(playbook.contains(fact), expected, "{profile}: {fact}");
                }
            }
        }
        let gated = Guidance::new(&every_tool(), true).playbook();
        assert!(gated.contains("Poll only with a current session job ID"));
        assert!(!gated.contains("Poll or cancel"));
    }

    /// The skill is installed without knowing the host's profile, so its tool
    /// table says which profiles have each tool, and the rest of it and the
    /// installed instructions name only tools that every profile has.
    #[test]
    fn installed_guidance_says_which_profiles_have_each_tool() {
        let all = every_tool();
        let in_every_profile = names(all.iter().filter(|tool| {
            ToolProfile::EVERY
                .iter()
                .all(|profile| tool.included_in(*profile))
        }));
        let skill = crate::install::SKILL_TEMPLATE;
        let (rows, prose): (Vec<_>, Vec<_>) =
            skill.lines().partition(|line| line.starts_with("| `"));
        for row in &rows {
            let cells = row.split('|').map(str::trim).collect::<Vec<_>>();
            let tool = all
                .iter()
                .find(|tool| cells[1] == format!("`{}`", tool.name()))
                .unwrap_or_else(|| panic!("unknown tool in {row}"));
            assert_eq!(cells[3], profiles_cell(tool), "{row}");
        }
        assert_eq!(rows.len(), 10, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.starts_with("| `codevetra_biomarkers` |"))
        );
        let conditional = BTreeSet::from(["codevetra_admin".to_owned()]);
        let elsewhere = named_tools(&prose.join("\n"));
        assert!(
            elsewhere
                .difference(&in_every_profile)
                .all(|tool| conditional.contains(tool)),
            "{elsewhere:?}"
        );
        assert!(
            prose
                .join(" ")
                .contains("`codevetra_admin` (`core` and `full` only)")
        );
        let rules = named_tools(crate::install::INSTRUCTIONS);
        assert!(rules.is_subset(&in_every_profile), "{rules:?}");
    }

    fn profiles_cell(tool: &ToolDefinition) -> String {
        let profiles = ToolProfile::EVERY
            .iter()
            .filter(|profile| tool.included_in(**profile))
            .map(|profile| format!("`{profile}`"))
            .collect::<Vec<_>>();
        if profiles.len() == ToolProfile::EVERY.len() {
            "all".to_owned()
        } else {
            profiles.join(", ")
        }
    }
}
