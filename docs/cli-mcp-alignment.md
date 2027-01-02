# CLI and MCP alignment

[Documentation home](README.md) · [CLI reference](CLI-REFERENCE.md) ·
[MCP usage](MCP-USAGE.md) · [Project overview](../README.md)

Last release audit: 2026-12-03 (`v4.0.16`).

CodeVetra exposes one native Rust feature surface through human CLI commands
and 36 bounded MCP tools. Shared schemas generate ordinary CLI adapters where
possible; hand-curated family commands retain deliberate positional and
subcommand shapes.

**On this page:** [Public MCP tools](#public-mcp-tools) ·
[Family mappings](#family-mappings) ·
[Intentional CLI-only operations](#intentional-cli-only-operations) ·
[Verification](#verification)

The v1.1.33 public contracts are frozen in:

- `crates/codevetra-cli/src/v1_1_33_mcp_contract.json`;
- `crates/codevetra-cli/src/v1_1_33_cli_contract.json`.

Permanent Rust tests compare the retained v1 coding contracts with the native
surfaces. Explicit retirement exceptions cover the browser viewer, SQLite and
PostgreSQL lifecycle/connection options, SQL queries, old generation spill,
and pgvector-specific switches. Frozen captures are not rewritten to hide
these deliberate product changes.

## Public MCP tools

<!-- CODEVETRA_MCP_TOOLS_START -->

```text
admin              affected            ask
at_range           biomarkers          blame
changed_since      compare_to_ref       context
coverage           dead_code            deps
digest             entry_points         explore
files              find                 graph
history            host                 hotspots
imports            navigate             node
note
numerical          playbook             propose_rename
review             role                 session
status             summaries
tests_for          trace_to_culprits    verify
```

<!-- CODEVETRA_MCP_TOOLS_END -->

Each appears on the wire with the `codevetra_` prefix. The
[CLI mapping table](CLI-REFERENCE.md#mcp-tools-and-cli-equivalents) lists
all 36 commands with examples checked against the parser and long help.

### Profile membership

Profiles deliberately bound the surface; a hidden tool cannot be called by name, and
the `unknown_tool` error names the profiles that have it.
`full` and `core` (the default) advertise all 36 tools. The other profiles:

<!-- CODEVETRA_MCP_PROFILES_START -->

| Profile | Tools |
| --- | --- |
| `coding` | `status`, `playbook`, `context`, `explore`, `find`, `entry_points`, `files`, `node`, `at_range`, `navigate`, `graph`, `affected`, `tests_for`, `verify`, `review` |
| `review` | `status`, `playbook`, `context`, `find`, `files`, `node`, `at_range`, `navigate`, `graph`, `review`, `compare_to_ref`, `changed_since`, `affected`, `tests_for`, `verify`, `biomarkers`, `numerical`, `blame` |
| `read-only` | All except `admin`, `coverage`, `history`, `note`, `role`, `session`, `summaries` |

<!-- CODEVETRA_MCP_PROFILES_END -->

See [MCP profiles](MCP-USAGE.md#profiles) for the intended use of each.

## Family mappings

Mode/subcommand families preserve one coherent tool instead of multiplying MCP
startup schemas:

| MCP family | CLI family examples |
| --- | --- |
| `codevetra_admin` | `admin init/index/sync/summarize/embed/classify/scip-export/scip-import/...` |
| `codevetra_find` | `find --by name/path/reference/bm25/hybrid` plus source/env/SQL/build-context modes |
| `codevetra_graph` | `graph --direction callers/callees/both/impact/path/similar` |
| `codevetra_files` | `files --format tree/flat/grouped/summary/deps/symbols/module/read` |
| `codevetra_numerical` | `numerical sites/coverage/explain/plan` |
| `codevetra_review` | `review context/neighbors/risk/agent-audit/numerical/trust` |
| `codevetra_session` | investigation, audit/usage, and macro subcommands |
| `codevetra_summaries` | `summaries pending/save` |

The native CLI retains coding family actions and adds native generation,
retention, embedding-readiness, SCIP, and agent-workflow operations.

## Intentional CLI-only operations

- `serve` is the MCP transport itself.
- `install`, `uninstall`, and `install-hooks` mutate host/repository setup.
- `db` owns local database lifecycle and destructive confirmation boundaries.
- `llm setup/smoke/install/migrate-credentials` and `backend` are operator
  configuration/process checks. MCP `codevetra_admin` covers tier planning and
  application through `llm-plan`/`llm-apply` and the model download (with an
  optional config write) of `llm install` through `install-models`;
  `llm migrate-credentials` has no MCP action.
- `export` writes capped JSON, DOT, Mermaid, or Cytoscape graph artifacts.
  It uses the `codevetra_admin` action `graph-export` and can write the
  returned artifact to a local file with `--out`.
- `doctor`, `guide`, `mcp-budget`, `completions`, `man`, and `upgrade` are operator
  workflows; MCP uses admin/playbook/status equivalents where appropriate.
- `sync-if-dirty` is the Git-hook compatibility entry point. It never indexes a
  linked Git worktree that has no index of its own.
- `similar` is an ergonomic shortcut for graph direction `similar`.

These do not hide a coding capability from MCP. Long MCP admin operations use
bounded jobs with explicit status/cancel instead of blocking transport.

### Shared contracts across both surfaces

| Contract | Direct CLI JSON or output | MCP and admin job status |
| --- | --- | --- |
| Biomarker refresh native operation timeout (bounded by the request deadline) | Generated `--database-query-timeout-ms` flag | `databaseQueryTimeoutMs` field |
| Exclusive legacy timeout alias | `--timeout-ms` | `timeoutMs` |
| Non-recoverable file-local index error | `error.file_failure` | `fileFailure` |
| Failed cleanup of the attempt's own staging generation | `error.cleanup_failure` | `cleanupFailure` |
| SCIP import whose overlay restore also failed | The same-shaped (`code`/`message`) `overlayRollbackFailure` in the one job status that CLI `admin scip-import` shares | The same `overlayRollbackFailure` in the MCP `scip-import` job status |
| Generation-capacity failure | Direct CLI output | `failureDetail` |

- Biomarker reads are non-mutating on both surfaces; the explicit
  `biomarkers-refresh` admin action is dry-run-first and requires confirmation
  to compute the generation-fenced relation. Generated CLI execution extends its
  caller deadline beyond the selected statement timeout.
- Dead-code statement timeouts use the same typed error on CLI and MCP, while
  digest preserves successful sections and labels an incomplete section
  independently.
- Non-recoverable file-local index errors share the same typed project-relative
  path and fixed reason across both surfaces. A failed staging cleanup is the
  same secondary `code`/`message` object beside the primary failure, and the
  SCIP overlay restore failure is one shared job status.
- Invalid spans and non-cancelled parser stops instead publish an empty partial
  file with a stable degraded reason.
- Generation-capacity failures name `maxGenerationBytes`, its CodeVetra-process
  scope, and a bounded next action. Measured limits include `capacity.neededBytes`,
  `capacity.limitBytes` and `capacity.largestSources` on both surfaces.
- Text rendering escapes control characters, and neither surface accepts
  arbitrary parser/driver text at that boundary.
- Auto-sync status reports `capacityRetrySuppressed`,
  `repeatedFailureRetrySuppressed` and `nextRetryAt`. Both slow schedules
  survive content edits. Admitted path changes, effective settings changes
  and ignore marker edits permit an earlier attempt. Tool results include
  `autoSyncSuspension` alongside freshness. CLI missing-index hints keep
  the warning and give the project-specific command. Status and doctor distinguish
  a running unmanaged watcher from an absent registration and no watcher.
- `serve --no-auto-sync` provides the CLI process-lifetime recovery boundary; it
  does not mutate the MCP authorization profile or create a task-local tool
  mode.

## Verification

Run the actual native surfaces:

```sh
cargo test --locked -p codevetra-cli \
  v1_1_33_cli_tree_remains_available_except_browser_viewer
cargo test --locked -p codevetra-cli \
  v1_1_33_mcp_input_contract_remains_accepted_except_retired_storage_modes
cargo test --locked -p codevetra-mcp
target/debug/codevetra --help
target/debug/codevetra serve --help
```

Then run the full workspace and native RocksDB gates. Contract tests
catch accepted input shape; focused handler/live tests must still prove that
every mode consumes its arguments and produces real behavior.
