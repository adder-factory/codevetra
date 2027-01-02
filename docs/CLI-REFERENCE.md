# Native CLI reference

[Documentation home](README.md) · [Project overview](../README.md) ·
[MCP usage](MCP-USAGE.md) · [Troubleshooting](TROUBLESHOOTING.md)

Last release audit: 2026-12-03 (`v4.0.16`).

The installed executable is `codevetra`. Run `codevetra <command> --help` for
the exact bounds in the installed version. Bounded maintenance and its
confirmation phrases are documented in
[Storage and operations](STORAGE-BACKENDS.md#usage-and-bounded-maintenance). This page
lists the complete top-level command inventory and selected high-use forms;
subcommand help remains the authority for every option and default.

**On this page:** [Find the right surface](#find-the-right-surface) ·
[High-use coding forms](#high-use-coding-forms) ·
[Command inventory](#complete-top-level-command-inventory) ·
[Shell setup and manual](#command-help-and-shell-setup) ·
[MCP equivalents](#mcp-tools-and-cli-equivalents) ·
[MCP and agent configuration](#mcp-and-agent-configuration) ·
[Upgrade](#upgrade) · [Database operations](#native-database-operations) ·
[LLM credentials](#llm-credentials-and-local-backend-state) ·
[Storage selection](#native-storage-selection) ·
[Exit and error behavior](#exit-and-error-behavior)

## Find the right surface

| Need | Use |
| --- | --- |
| Normal coding loop | [High-use coding forms](#high-use-coding-forms) |
| Read an index failure, cancellation, or JSON error object | [Index failure reporting](#index-failure-reporting) |
| Every public top-level command | [Complete command inventory](#complete-top-level-command-inventory) |
| Upgrade to a new release and read its report | [Upgrade](#upgrade) |
| Exact flags, defaults, or bounds | `codevetra <command> --help` from the installed version |
| Confirmation phrase for a destructive operation | [Bounded maintenance](STORAGE-BACKENDS.md#usage-and-bounded-maintenance) |
| Equivalent agent tools | [CLI and MCP alignment](cli-mcp-alignment.md) |
| Database ownership and lifecycle | [Native storage and operations](STORAGE-BACKENDS.md) |

## High-use coding forms

```text
codevetra index [PROJECT] [--exclude GLOB]...
codevetra sync-if-dirty [PROJECT] [--quiet] [--max-file-size SIZE]
codevetra status [PROJECT]
codevetra watch --project-path [PROJECT] [--idle-exit 30m] [--managed-log]
codevetra service install|start --project-path [PROJECT] [--idle-exit 30m] [--requires-mounts-for MOUNT]
codevetra service status|disable|stop|uninstall --project-path [PROJECT]
codevetra service list [--format json]
codevetra embedding-status [PROJECT]
codevetra embed [PROJECT]
codevetra find <QUERY> --by auto|name|content|env|sql|build|path|reference|bm25|hybrid
  [--mode exact|fuzzy|semantic|intent]  # --mode applies to --by name
  [--format text|json] [--compact]
codevetra find EXAMPLE_SETTING --by env --path-filter src --language typescript
codevetra context <TASK> [--exact-name NAME] [--exact-path PATH] [--exact-reference TEXT]
codevetra entry-points [--bucket routes|cli|cli-commands|mcp-tools|cli-files|public-exports]
  [--limit 20]
codevetra graph <SYMBOL_ID> --direction callers|callees|both|impact
codevetra graph <SYMBOL_ID> --direction path --to <TARGET_SYMBOL_ID>
  [--edge-kind calls|imports|references|implements|extends|tests|type-of|returns|instantiates|overrides|decorates|field-access|def-use|exports|contains|http-request|queue-dispatch|event-dispatch|navigates]
codevetra graph <SYMBOL_ID> --direction similar
  [--k 5] [--min-score 0.3] [--same-language] [--model-id <UUID>]
  [--edge-kind similar-to]   # similar-to is valid only with --direction similar
codevetra affected [CHANGED_FILE ...] [--stdin | --files CHANGED_FILE ...]
  [--depth 5] [--max-nodes 200] [--limit 50]
codevetra affected --symbol-id <SYMBOL_ID> [--depth 5] [--max-nodes 200]
  [--limit 50]
codevetra show <SYMBOL_ID>
codevetra review --ref <GIT_REF>
codevetra doctor [PROJECT]
codevetra admin biomarkers-refresh [--project-path <path>] [--no-dry-run --confirm] [--format json]
  [--database-query-timeout-ms 240000]
codevetra admin scip-export [--out index.scip] [--maximum-rows 5000000] [--timeout-ms 120000]
codevetra admin scip-import [--in index.scip] [--maximum-rows 10000000]
  [--maximum-source-bytes 268435456] [--workers 16]
```

### Retrieval and output formats

Retrieval inputs and result counts are bounded. `context` selects a deterministic
typed task intent and can use exact anchors, native BM25, a ready matching
semantic model, graph expansion, affected tests, and a separate stale
working-tree overlay. JSON is the stable automation format; text favors concise
operator output.

Pass `--project-path PATH` or `-p PATH` on commands that select a project.
The positional project remains available on `status`, `doctor`, `index`,
`embed`, `embedding-status`, `sync-if-dirty`, `install-hooks` and the
`backend` and `llm` subcommands. Use one spelling per invocation.
`export` retains its existing rule that a named project wins.

Use `--format json` for queries and structured reports. The Git hook commands
have fixed output, and the long-running `watch` and `serve` commands have no
`--format` option. Output defaults are unchanged. Where supported, `--json`
takes precedence over `--format text`.
`--format text` selects the command's normal display, which may itself be
JSON on tools with no separate text view. Existing view selectors still work.

| Command | Format behavior |
| --- | --- |
| `files` | `--format json` requests structured output for the default view (tree, or summary with `--low-tokens`). For another view, use e.g. `--format read --json`. |
| `context`, `verify`, `biomarkers` | `text` selects `markdown`. `context` also accepts `plan` and `handoff`. |
| `export` | The format selects the artifact. Use `json`, `dot`, `mermaid` or `cytoscape`. |
| `guide`, `playbook`, `completions`, `man` | Text is the document or script. JSON wraps the same content in a `text` field. |
| `install-hooks --dry-run` | No `--format` option. The preview lists planned hook changes as text. |
| `sync-if-dirty` | No `--format` option. Use `--quiet` to suppress successful hook output. |

The CLI keeps presentation flags local unless the tool defines the
corresponding field. For search, use `--by name --mode fuzzy` for fuzzy
matching and `--by bm25` for lexical retrieval. If the two selectors are
swapped, the diagnostic suggests the correct flag.

`find` retains JSON as its compatibility default and accepts the uniform
`--format json|text` selector. `--format text` renders bounded name/kind/path
rows with freshness and truncation; `--compact` remains an independent exact-
name JSON payload modifier and is still passed unchanged to the retrieval tool.

Content, environment, SQL and build-context searches page through the current
generation's indexed files. Use `--path-filter` for a case-sensitive literal
substring of the project-relative path and `--language` for the indexed language.
Content queries match Rust regular expressions one live source line at a time.
Searches retain up to 500 hits in a reproducible order, taking the first matching
line of each path in path order before the second matching line of any path.

The live read budget is 1,000,000 bytes per file and 256 MiB per search.
In JSON, `evidence.warnings` explains omissions and how to narrow the search.
Text output prints
the same guidance, including for empty partial results. `filesPrunedBySize`
counts files whose live length rules out a regex match. A reference warning
identifies the file and line when the 200-character display snippet clips evidence.
A request that exhausts
its deadline or native read allowance returns an error with narrowing guidance.

Exact-name find checks live source after reading the returned generation's
page. If publication changes the generation during the lookup, each retry
performs its own source check. For fuzzy, intent and semantic find, `freshness`
describes the observation taken before retrieval. Edits or publications during
retrieval can supersede that observation before the response arrives.

### Search and native limits

`find --by name --mode fuzzy` compares declaration-name tokens.
`find --by bm25` ranks matches across names, code and documentation.
Lexical search, including the lexical channel of `context` and hybrid
queries, requires 1 to 32 distinct lowercased terms. A compound identifier
such as `get_user_id` contributes four terms including the whole identifier.
An out-of-range query fails with `lexical_query_terms`.

Native budget errors name the resource and give a next step without
echoing the query or checkout path. For `read_bytes`, `read_rows` or
`lexical_workspace_bytes` in search, try fewer or rarer terms or an exact
name lookup. For a graph traversal reduce the depth or number of roots.
Filtering output cannot reduce a required full inventory. If
`finding_computation` is busy, retry after the active computation finishes.
See [retrieval limits](PERF-TUNING.md#current-retrieval-limits).

### Selecting a declaration

`codevetra node gate` and `codevetra node --symbol gate` resolve one simple
or qualified name. `codevetra node gate --kind function` filters by kind
first. Among the remaining declarations, exact case takes precedence.
Matching paths in `--scope-changed-paths-file` only break ties among
equally exact matches. An unrelated path list leaves those matches
unchanged. The same rules apply to each name in a batch.

**Exit status change.** `codevetra node missing` now exits with status 1.
Previously a single positional name could succeed with an `unresolved`
entry. A single ambiguous name also exits with status 1. Multiple
positional names retain partial results and report missing and ambiguous
names separately.

Single-name ambiguity errors from `node`, `graph`, `blame`, `tests-for` and
other exact-symbol commands list candidate IDs, kinds, qualified names,
relative paths and lines in path, start line and ID order. The 1,024-byte
message flags shortened labels or omitted candidates with `truncated`.
Inspect a candidate with `codevetra node --symbol-id <ID>`. Commands
requiring a name accept a unique qualified name.

### Worktree scope

On query commands, pass `--scope-changed-paths-file <PATH>` for an LF- or
CRLF-delimited UTF-8 list and `--scope-label <TEXT>` for an optional label.
An empty file or a label alone declares zero changed paths. A final newline
is optional. Blank path entries are invalid. Whitespace in a filename is
significant. Paths are relative to the indexed project root. Use the exact case and Unicode normalization Git reports. A directory prefix such as `src/codec/` covers its descendants.

```sh
codevetra find frame --by name --scope-changed-paths-file changed-files.txt --scope-label 'topic/framing'
printf '%s\n' src/framing.rs src/codec/ | codevetra find frame --by name --scope-changed-paths-file - --format text
```

Use a named scope file when the query itself consumes stdin, including
`affected --stdin`, a review diff supplied as `-`, or `trace-to-culprits`
with an implicit stack trace. The CLI rejects competing stdin consumers
before reading either input. Scoped query output marks returned changed
files, withholds their source and describes the limits of the indexed
answer. For `node`, changed paths also break name ties after kind and
exact case. The request limits, tool coverage and JSON summary are documented
in [MCP usage](MCP-USAGE.md#querying-an-indexed-checkout-from-a-different-worktree).

### Linked Git worktrees

Inside a linked Git worktree without its own index, the query commands and
`status` read the index of the main checkout and never change it. Files the
worktree changed since it diverged from the indexed commit, plus its untracked
files that Git does not ignore, are parsed for that one command. Their evidence
appears in
`worktreeOverlay`, separate from the indexed results, and indexed results from
changed files are marked `changed`. Nothing is written in the worktree.

`status --json` reports the main checkout's watcher, including
`autoSync.recentFailures`. The paths in those failures are relative to the
main checkout. For [stale biomarkers](#biomarker-statistics), `changedFiles`
tracks indexed changes since the last computation. Read `worktreeOverlay`
for the worktree's changes. Run `admin biomarkers-refresh` in the main checkout.

```sh
cd /srv/projects/app-topic
codevetra node new_function
codevetra find new_function --by name --overlay-path /srv/projects/app-topic --project-path /srv/projects/app
```

The second form names the worktree explicitly while you work in the indexed
project. `--overlay-path` accepts only a linked worktree of the same repository.
It can be spelled through a symbolic link, because the path is resolved before the
worktree's registration is checked. `affected` without files and `review` without
`--ref` start from the worktree's changes. `affected` also lists direct tests of
changed files in `worktreeOverlay.affectedTests`, or says that it found none.

Commands that change project state, such as `embed`, `db prune` and
`admin sync`, and the watcher are refused there with status 1; run them in the
main checkout. `sync-if-dirty` skips such a worktree, because Git runs shared
hooks in every worktree. `doctor` and `db usage` describe the main checkout.
`index` and `admin init` still give the named directory its own index.

If the main checkout has no index either, query commands, `serve --mcp`, `watch`
and `sync-if-dirty` exit with status 3 in the worktree and create nothing. Index
the main checkout, which then answers for all of its worktrees, or run
`codevetra index` in the worktree to give it its own index. A worktree is
recognised by its Git registration, so a committed `.codevetra/config.json` does
not count as an index.

Limits and the reply format are in
[MCP usage](MCP-USAGE.md#querying-a-linked-git-worktree).

### Index failure reporting

`index` shares `CODEVETRA_HOST_INDEX_SLOTS` with automatic indexing,
admin indexing and automatic biomarker refreshes under the same home.
Slot waits use the existing index deadline
and honor cancellation. Readers can still use the last complete generation.
The process opening storage reads `CODEVETRA_ROCKSDB_MEMORY_MIB` once
for its shared cache. See [owner memory](PERF-TUNING.md#owner-memory).
See [persistent project owner](#persistent-project-owner) for configuration.

A successful index lists omitted canonical source items in `skipped_items`.
Rejecting a declaration produces one entry and removes its dependent references
and numerical sites. A reference with an independently invalid name gets its own entry.
When an oversized signature is already ineligible for search, the declaration
and its search document survive with the signature omitted. The signature
entry gives its byte length and a redacted value. Rejecting a search document
retains its symbol and marks its otherwise parsed file `partial`, including
when the diagnostic sample is full. File details and the native file search
document report the same final `parse_status`.
The report includes up to 32 locations, the exact omitted example count, and
a recovery hint. Each example carries the normalized project-relative path,
one-based line, zero-based byte column, declaration kind, rejected field,
bounded value preview and original byte length for text fields. Structured
metadata and source-bearing search text are redacted. A no-op index returns the
same report. `status --format json` exposes it under
`project.snapshot.current.skipped_items`, and `doctor --format json` exposes
`skippedItems`. Status reports `project.complete: true` only when the published
graph represents every admitted source file and canonical item. The exact
counts in `project` are `skipped_item_count`, `failed_parse_count`,
`skipped_parse_count`, and `unindexable_file_count`. The last count is a
subset of skipped items. Doctor exposes these as `skippedItemCount`,
`failedParseCount`, `skippedParseCount`, and `unindexableFileCount`.
A failed parse can leave the generation fresh and incomplete with zero skipped
items. A partial parse that retains structural evidence and skips no canonical
items can be complete. Before the first publication both flags are false and
all four counts are zero.
`unindexable_files`, when present, counts discovered paths the canonical graph
cannot represent. The accompanying `observed_source_manifest` binds the complete
ordered path and hash set observed by the builder before it skipped those files.

After a failed index, `project.snapshot.last_failed_generation` in status and
`lastFailedGeneration` in doctor retain the time, stage, code and available
source location, including failures before storage could reserve a revision.
Cancellation, writer contention and abandoned-writer cleanup leave this history
untouched. A failed storage revision can still count toward retention.
`superseded` is true when the current generation was published after the
recorded failure. An equal pointer sequence, including zero before the first
publication, reports false. If the sequence captured with the failure is
ahead of the current pointer, status retains the failure and omits
`superseded` because the order is unknown. For older records, status and doctor compare the
failure and publication timestamps and omit `superseded` when the publication
time is missing or the two instants coincide.
An older `publication_interrupted` entry identifies a terminalized revision.
Its specific cause is unknown.
The previous publication keeps its own identity and skipped-item report.
If live-source verification fails, the durable snapshot remains available and
status reports `freshness_state: "unavailable"`.
Before the first publication, `embed` reports `no_published_generation` and
does not contact the model endpoint.

A non-recoverable file-local index failure keeps the previous generation visible
and reports a project-relative path plus an allowlisted reason. For an
oversized ignore marker, the diagnostic preserves the physical spelling,
including a literal Unix backslash. Text escapes control characters in the path. `index --format json` exits
nonzero and writes a structured `error` object to stderr:

| Field | Contents |
| --- | --- |
| `code` | Always the failure that ended the attempt |
| `message` | The failure message |
| `stage` | The index stage of the failure |
| `previous_generation_visible` | Read from the native current-revision pointer after the failure: `true` when a published generation is still current, `false` when the project has none (for example, before its first successful index), and `null` when that bounded lookup itself failed |
| `file_failure.path`, `file_failure.reason`, `file_failure.description` | The project-relative path, allowlisted reason, and description of a non-recoverable file-local failure |
| `capacity` | When measured, `neededBytes`, `limitBytes` and up to three `largestSources` by admitted bytes, each with `language`, `files` and `sourceBytes` |
| `failure_record_error` | Optional secondary error if native storage could not retain the failure diagnostic |
| `cleanup_failure` | Optional secondary failure; see [Cleanup failures](#cleanup-failures) |

The object never renders the absolute checkout root, source text, literal
values, database URL, or parser/driver internals. MCP admin job status uses the
same bounded `fileFailure` evidence.

Invalid parser-recovery spans and parser stops without cancellation are instead
retained as partial files and listed in a successful index report with degraded
reason `extraction_invalid_span` or `extraction_parser_stopped`.

For a generation-capacity failure, text and JSON name `maxGenerationBytes`, the
`codevetra_process` scope, its hard 8 GiB maximum, and the bounded
generated-artifact-exclusion and finite native-build limits. An out-of-range
configuration names the field and exact inclusive range. A measured rejection
reports the first charge over the stage limit. The same `capacity` object
appears in `autoSync.recentFailures` and the saved failure. For parse admission,
`file_failure.path`, the event's `path` and the saved `location.path` name the
file that crossed the bound. An index routed to an existing owner returns
the job's `failureDetail` with the stage, byte-count message and measurements
when available. Cleanup stays bounded after each attempt. See
[Native generation reaches its capacity bound](TROUBLESHOOTING.md#native-generation-reaches-its-capacity-bound).

#### Failure codes

| `code` | Meaning |
| --- | --- |
| `ignore_marker_too_large` | Shorten the named `.codevetraignore` or `.cartographignore` file to at most 1 MiB (1,048,576 bytes), then retry |
| `lease_busy` | Retryable. Another admitted native writer owns the project. Wait for it to finish or cancel its exact admin job; reads continue against the last complete revision |
| `index_failed` with message `CodeVetra project status is unavailable` | The bounded current-publication or live-source observation failed; freshness is unverified |
| `index_cleanup_failed` (as `code`, alone) | The pre-reservation recovery of abandoned staging generations itself failed for a reason other than contention |
| `schema_version_ahead` | Not retryable. A newer CodeVetra wrote the project's state, and nothing was changed, `--force` included. The index stops before it starts, so the code is the `(reason: ...)` at the end of the error line in both formats. See [rollback](TROUBLESHOOTING.md#an-older-executable-cannot-open-a-project-after-a-rollback) |
| `request_cancelled` | The index request was interrupted; see [Index cancellation](#index-cancellation) |
| `source_changed_during_index` | An ordinary index whose checkout kept changing after it published rebuilt a bounded number of times and then failed |



#### Cleanup failures

In the `index --format json` failure object, `code` is always the failure that
ended the attempt. When bounded cleanup of the attempt's own staging generation
also fails afterward, and the attempt's final native cleanup does not
terminalize that generation either, the object adds a separate
`cleanup_failure` (`code: index_cleanup_failed`, `message`) instead of replacing
`code`; the next index retries that cleanup. MCP admin job status reports the
same object as `cleanupFailure`. For a cancelled index, `cleanup_failure`
instead reflects reconciliation of admitted native work described in
[Index cancellation](#index-cancellation).

### Successful index report: `live_source`

A successful `index --format json` report includes `live_source`:

| `live_source` | Meaning |
| --- | --- |
| `matched` | The live checkout still matched the report's `source_revision` at the request's last source check (for an unchanged no-op, that check is the one made during preparation) |
| `changed_after_publication` | This request published a complete generation, but the checkout changed before the request finished, so that current generation is not fresh |
| `unverified` | Reported only by the supervised child of `upgrade --apply` when it published but cancellation or a scan failure cut the post-publication check short; the upgrade's next-process status then decides freshness |

An ordinary index never reports `changed_after_publication`: when the checkout
changes after it publishes, it rebuilds a bounded number of times and then fails
with `source_changed_during_index`. Only the supervised child of
`upgrade --apply` publishes once and reports the change.

### Index cancellation

When another process holds the project store during startup, `index` retries
after 100, 200 and 400 ms, then every 500 ms up to its five-minute deadline.
A deadline while the lease is held reports the active owner or writer and
the retryable `lease_busy` reason.

Once indexing starts, the first SIGINT or SIGTERM cancels it cooperatively.
Before publication, the previous complete graph remains visible. Native work
keeps its writer admission until the actual source, extractor, or storage task
finishes; a timeout is not evidence that a native operation has stopped. WAL
and the atomic current-revision pointer preserve a complete graph on reopen.
A publication that already committed remains current; its actual commit result
is preserved while post-publication freshness and maintenance are reported
independently. A second interrupt ends the process immediately.

CLI jobs routed to a Unix owner cancel and poll the same job on the same owner
instance. If that owner restarts, the old job outcome is unverified; a reused
numeric job ID cannot authorize cancellation on the replacement process.
MCP cancellation retains admission and drains actual native completion while
unrelated requests remain available. Background jobs have their own finite
controls, and cancelling the request that started a job does not replace the
explicit job cancellation action.


### Admin background jobs

Generated admin commands poll the admitted job until its terminal result.
Native jobs have a five-minute ceiling, except `init`, `index`, `sync` and
`scip-import`, which build a generation and receive the two-hour index
operation budget; each storage call inside a job keeps its own five-minute
bound, and shorter request and stage budgets still apply. Cancellation changes a running job to `cancelling`
until its actual work drains. A bounded shutdown wait that expires reports
unverified cleanup and retains the admitted operation instead of marking it
finished. Completed reports are retained in a bounded eight-job history. Up to four
jobs at a time also carry `retainedForMs`: their reports stay readable for ten
minutes after they end, however many jobs follow. `embedding-status` is not a job; it
answers within its own request.

Unix CLI polling and cancellation bind to the owner instance that started the
job. If a status poll fails with only the [reply reserve](PERF-TUNING.md#owner-memory)
left before the CLI deadline, the CLI requests cancellation and waits for
the job's terminal report under a 30-second cleanup budget. A standalone
`codevetra admin status` only observes the job.

Owner replacement is a conflict with an unverified prior result. It cannot
redirect an old cancellation to a new job with the same numeric ID.

### Embedding sweeps

`embed` carries forward matching content-addressed vectors before calling the
configured endpoint. Its report distinguishes:

| Field | Counts |
| --- | --- |
| `corpus_documents` | The complete corpus |
| `reused_documents` | Pre-existing vectors carried forward |
| `endpoint_documents` | Documents newly submitted to the endpoint |
| `documents` | Legacy field: remains the endpoint-work count for wire compatibility |

`reused_documents` and `endpoint_documents` together cover the corpus when
readiness is complete. `embedding-status` is read-only and should be used before
requesting an explicit sweep. After one explicit sweep registers the model, a
running watcher (`serve`, `watch` or `service start`) keeps its coverage complete
after each automatic sync; see
[semantic coverage after automatic sync](MCP-USAGE.md#semantic-coverage-after-automatic-sync).

### Hook-driven sync: `sync-if-dirty`

`sync-if-dirty` skips a clean, current checkout. Otherwise it runs a bounded
reconciliation. On Unix it routes through the running project owner when one
exists; otherwise it opens the native project itself. A competing writer is
never stolen. After contention, it checks whether the other writer already
published the exact current source before retrying its own index. SIGINT and
SIGTERM cancel an owner-routed job and wait for its actual terminal report.

In a [linked Git worktree](#linked-git-worktrees) without its own index it never
creates one: it succeeds without work when the main checkout is indexed, and exits
with status 3 otherwise.

Like `index`, a failure preserves the primary category and independent cleanup
diagnostics. `--quiet` suppresses successful hook output, not failures.

### SCIP import and export

- `scip-export` requires a fresh generation and writes atomically inside the
  project. It emits standard SCIP plus a forward-compatible CodeVetra extension
  for every exact edge kind and represented site count.
  `--timeout-ms` bounds its snapshot read: 100 to 300,000 ms, the limit of one
  storage call, default 120,000. A larger value is rejected before the job
  starts. The whole job, including the artifact write, is cancelled after five
  minutes.
- `scip-import` validates a bounded project-local artifact, installs it at
  `.codevetra/scip/overlay.scip`, and forces a new generation. Covered files use
  SCIP facts; uncovered files retain native extraction.
- The overlay digest participates in freshness, so changing it cannot leave an
  apparently current generation.

> [!WARNING]
> A forced index that fails or is cancelled restores the prior overlay when the
> importer still owns the installed bytes. If that restore fails as well, the
> job keeps its `failure` (or its `cancelled` status) and any `cleanupFailure`,
> and adds a separate `overlayRollbackFailure`
> (`code: scip_overlay_rollback_failed`, `message`): the requested artifact may
> still be installed, and the next index would use it.

### Entry points

`entry-points` reads typed structural facts rather than asking BM25 to infer an
API boundary. It returns stable pages for routes, CLI commands, exported MCP
tool definitions, conventional CLI source, and exported declarations with no
in-tree calls/references/type-use. Every page includes its exact pre-limit total
and truncation flag. V2 includes exported constants, types, enums, traits,
modules, components, and resources in the public surface in addition to v1's
function/class categories.

### Doctor JSON

`doctor --json` separates hard capability health from completed onboarding.

| Field | Contents |
| --- | --- |
| `ready` (legacy) and `capabilitiesReady` | Booleans that preserve the existing exit-code contract |
| `embedding` | Detailed model and generation, state, embedded and total document counts, measured shortfall in `missing_documents`, index and query probe readiness when observed. For partial coverage, run `codevetra embed <path>`. |
| `projectReadiness` | Independent `database`, `index`, `freshness`, `deterministicRetrieval`, `semanticRetrieval`, `registration`, `liveTransport`, and `overall` states |
| `nextActions` | Next steps that use placeholders rather than absolute paths or database settings |

- When the store cannot be opened, the `database-native` check gives the cause,
  for example a held lease or state from a newer CodeVetra.
- A missing generation is `not_indexed`; a published generation can be `stale`
  without being confused with absence.
- Optional semantic configuration does not gate deterministic retrieval.
- `--no-project-checks` returns `not_checked` for the skipped layers.

## Complete top-level command inventory

This inventory contains every non-hidden native top-level command advertised
by `codevetra --help`. Hidden compatibility adapters and Clap's generated
`help` command are intentionally excluded.

<!-- CODEVETRA_TOP_LEVEL_COMMANDS_START -->

- Project and runtime: `index`, `status`, `embed`, `embedding-status`, `show`,
  `export`, `similar`, `sync-if-dirty`, `install-hooks`, `mcp-budget`,
  `completions`, `man`, `guide`, `doctor`.
- Code intelligence and agent state: `ask`, `blame`, `changed-since`, `context`,
  `compare-to-ref`, `digest`, `explore`, `find`, `node`, `files`,
  `entry-points`, `at-range`, `graph`, `affected`, `tests-for`, `biomarkers`,
  `navigate`, `numerical`, `coverage`, `dead-code`, `deps`, `hotspots`, `host`, `history`,
  `imports`, `note`, `propose-rename`, `role`, `session`, `summaries`,
  `trace-to-culprits`, `verify`, `review`, `playbook`, `admin`.
- Configuration and lifecycle: `backend`, `llm`, `upgrade`, `install`,
  `uninstall`, `serve`, `watch`, `service`, `db`, `migrate-name`, `relocate`.

<!-- CODEVETRA_TOP_LEVEL_COMMANDS_END -->

### Command help and shell setup

Run `codevetra --help` to browse commands and `codevetra db usage --help`
for a specific example, flags and defaults. The command list also shows the
existing aliases `quickstart` for `index`, `completion` for `completions`
and `update` for `upgrade`. Help and parser diagnostics are
plain text at a stable width, including with `--no-color`, `NO_COLOR` or
`CLICOLOR=0`. Redirecting either stream never enables color. CLI flags have
no implicit environment defaults. Project and provider configuration still
use their documented [environment variables](CONFIGURATION.md).

Generate a completion script with the binary on your PATH. Each script asks
that binary for candidates as you type. This includes subcommands, options
and values such as `find --by`, `find --mode` and `serve --profile`. Press Tab
after `codevetra help` and a space to see command names and aliases. Loading
or using completions does not open a project. Reload the script after an
upgrade to pick up shell integration changes.

| Shell | Load in the current session |
| --- | --- |
| Bash | `codevetra completions bash > codevetra.bash && source ./codevetra.bash` |
| Zsh (after `compinit`) | `source <(codevetra completions zsh)` |
| Fish | `codevetra completions fish \| source` |
| PowerShell | `codevetra completions powershell > ./codevetra-completions.ps1` then `. ./codevetra-completions.ps1` |

`codevetra man` writes one section 1 manual covering the public command tree,
short and long flags, visible aliases and exit statuses. Its date comes from
the matching [release index](RELEASES.md#release-index) entry and stays blank
for an unlisted version. View it with `codevetra man | man -l -` on systems with
man-db, or write `codevetra man > codevetra.1` and open `man ./codevetra.1`.
Archives include the same page at `share/man/man1/codevetra.1`. No manual
viewer is needed to generate it.

### Operator examples

These examples match long help. Replace the example ID and paths with
values from your project. Commands such as `db prune`, `uninstall` and
`service stop` change state. Only use them for intended maintenance.

| Command | Example |
| --- | --- |
| `codevetra` | `codevetra status --format json` |
| `codevetra index` | `codevetra index . --workers 4` |
| `codevetra embed` | `codevetra embed . --workers 2` |
| `codevetra embedding-status` | `codevetra embedding-status --project-path . --format json` |
| `codevetra show` | `codevetra show 11111111-1111-4111-8111-111111111111 --context-lines 5` |
| `codevetra export` | `codevetra export --format dot --limit 100` |
| `codevetra similar` | `codevetra similar entry --top-k 3` |
| `codevetra sync-if-dirty` | `codevetra sync-if-dirty . --quiet` |
| `codevetra install-hooks` | `codevetra install-hooks --dry-run` |
| `codevetra mcp-budget` | `codevetra mcp-budget --profile coding --format json` |
| `codevetra completions` | `codevetra completions bash` |
| `codevetra man` | `codevetra man` |
| `codevetra guide` | `codevetra guide --format text` |
| `codevetra doctor` | `codevetra doctor --project-path . --format json` |
| `codevetra backend` | `codevetra backend status` |
| `codevetra backend status` | `codevetra backend status --project-path . --format json` |
| `codevetra backend start` | `codevetra backend start --dry-run` |
| `codevetra backend restart` | `codevetra backend restart --dry-run --tier embed` |
| `codevetra backend stop` | `codevetra backend stop --project-path .` |
| `codevetra backend logs` | `codevetra backend logs --lines 20 --tier embed` |
| `codevetra backend cleanup` | `codevetra backend cleanup --minimum-age-hours 24` |
| `codevetra llm` | `codevetra llm smoke --format json` |
| `codevetra llm setup` | `codevetra llm setup --preset skip` |
| `codevetra llm smoke` | `codevetra llm smoke --project-path . --format json` |
| `codevetra llm install` | `codevetra llm install --minimal` |
| `codevetra llm migrate-credentials` | `codevetra llm migrate-credentials --format json` |
| `codevetra upgrade` | `codevetra upgrade --project-path . --format json` |
| `codevetra install` | `codevetra install --print-config codex --location local` |
| `codevetra uninstall` | `codevetra uninstall --target codex --location local` |
| `codevetra serve` | `codevetra serve --mcp --project-path . --profile coding` |
| `codevetra watch` | `codevetra watch --project-path . --idle-exit 30m` |
| `codevetra service` | `codevetra service list` |
| `codevetra service install` | `codevetra service install --project-path . --idle-exit 30m` |
| `codevetra service start` | `codevetra service start --project-path .` |
| `codevetra service stop` | `codevetra service stop --project-path .` |
| `codevetra service disable` | `codevetra service disable --project-path .` |
| `codevetra service status` | `codevetra service status --project-path . --format json` |
| `codevetra service list` | `codevetra service list --format json` |
| `codevetra db` | `codevetra db usage` |
| `codevetra db usage` | `codevetra db usage --project-path . --format json` |
| `codevetra db migrate` | `codevetra db migrate --to rocksdb --project-path .` |
| `codevetra db prune` | `codevetra db prune --maximum-deletions 1 --confirm prune-old-generations` |
| `codevetra migrate-name` | `codevetra migrate-name --project-path .` |
| `codevetra relocate` | `codevetra relocate --project-path . --from-project-path /srv/projects/app` |

### MCP tools and CLI equivalents

The full catalog has 36 tools. The CLI exposes each independently of the
profile a host advertises. `status` has a dedicated renderer. The other
commands derive their arguments from the tool schemas. Use
`--project-path` for `projectPath`, `--overlay-path` for `overlayPath`,
and the [scope options](#worktree-scope) for `scope.changedPaths` and
`scope.label` where advertised. Multiword options use hyphens. For enum
values such as `type_alias`, both the wire spelling and `type-alias` work.

| MCP tool | CLI command | Example |
| --- | --- | --- |
| `codevetra_admin` | `codevetra admin` | `codevetra admin embedding-status --format json` |
| `codevetra_affected` | `codevetra affected` | `codevetra affected src/lib.rs --format json` |
| `codevetra_ask` | `codevetra ask` | `codevetra ask entry --retrieval-mode deterministic` |
| `codevetra_at_range` | `codevetra at-range` | `codevetra at-range src/lib.rs 1 20` |
| `codevetra_biomarkers` | `codevetra biomarkers` | `codevetra biomarkers --mode stats --format json` |
| `codevetra_blame` | `codevetra blame` | `codevetra blame entry --limit 5` |
| `codevetra_changed_since` | `codevetra changed-since` | `codevetra changed-since --format json` |
| `codevetra_compare_to_ref` | `codevetra compare-to-ref` | `codevetra compare-to-ref --ref HEAD` |
| `codevetra_context` | `codevetra context` | `codevetra context entry --mode deterministic --format json` |
| `codevetra_coverage` | `codevetra coverage` | `codevetra coverage --mode stats` |
| `codevetra_dead_code` | `codevetra dead-code` | `codevetra dead-code --via rule --limit 10` |
| `codevetra_deps` | `codevetra deps` | `codevetra deps --mode coverage` |
| `codevetra_digest` | `codevetra digest` | `codevetra digest --format json` |
| `codevetra_entry_points` | `codevetra entry-points` | `codevetra entry-points --bucket public-exports --limit 10` |
| `codevetra_explore` | `codevetra explore` | `codevetra explore entry` |
| `codevetra_files` | `codevetra files` | `codevetra files src/lib.rs --format read --json` |
| `codevetra_find` | `codevetra find` | `codevetra find entry --by name --mode fuzzy --format text` |
| `codevetra_graph` | `codevetra graph` | `codevetra graph entry --direction callers --depth 2` |
| `codevetra_history` | `codevetra history` | `codevetra history --file src/lib.rs --mode commits` |
| `codevetra_host` | `codevetra host` | `codevetra host --mode diagnostics` |
| `codevetra_hotspots` | `codevetra hotspots` | `codevetra hotspots --category risk --limit 10` |
| `codevetra_imports` | `codevetra imports` | `codevetra imports --target unresolvable` |
| `codevetra_navigate` | `codevetra navigate` | `codevetra navigate definition --file src/lib.rs --line 1 --column 1` |
| `codevetra_node` | `codevetra node` | `codevetra node entry --kind function --format json` |
| `codevetra_note` | `codevetra note` | `codevetra note list` |
| `codevetra_numerical` | `codevetra numerical` | `codevetra numerical sites --limit 10` |
| `codevetra_playbook` | `codevetra playbook` | `codevetra playbook --format text` |
| `codevetra_propose_rename` | `codevetra propose-rename` | `codevetra propose-rename entry start` |
| `codevetra_review` | `codevetra review` | `codevetra review context --ref HEAD --format json` |
| `codevetra_role` | `codevetra role` | `codevetra role --symbol entry --via rule` |
| `codevetra_session` | `codevetra session` | `codevetra session list` |
| `codevetra_status` | `codevetra status` | `codevetra status --project-path . --format json` |
| `codevetra_summaries` | `codevetra summaries` | `codevetra summaries pending --limit 5` |
| `codevetra_tests_for` | `codevetra tests-for` | `codevetra tests-for entry --limit 10` |
| `codevetra_trace_to_culprits` | `codevetra trace-to-culprits` | `codevetra trace-to-culprits src/lib.rs:12` |
| `codevetra_verify` | `codevetra verify` | `codevetra verify --ref HEAD --format json` |

## MCP and agent configuration

```text
codevetra serve --mcp [--profile coding|core|full|read-only|review] [--no-startup-sync] [--no-auto-sync]
codevetra install --yes --target <TARGET[,TARGET...]> --location local
codevetra uninstall --target <TARGET[,TARGET...]> --location local
```

The 19 concrete host target IDs are:

<!-- CODEVETRA_INSTALL_TARGETS_START -->

`claude`, `cursor`, `codex`, `codebuddy`, `copilot`, `codewhale`, `zed`,
`opencode`, `hermes`, `gemini`, `antigravity`, `kiro`, `factory`, `rovo`,
`qoder`, `bob`, `kimi`, `pi`, and `reasonix`.

<!-- CODEVETRA_INSTALL_TARGETS_END -->

### Target selectors and locations

- `--target` also accepts the selectors `auto`, `all`, and `none`.
- All concrete targets support global configuration. Project-local
  configuration is supported for every target except `hermes`, `antigravity`,
  and `reasonix`.
- A project-local selection skips those targets without writing elsewhere; text
  output prints a warning, while JSON omits a report for each skipped target.
- `uninstall` takes no `--yes` flag; without `--target` it removes entries for
  every known target.

### SSH project registration

`codevetra install --remote <ssh-host>` selects SSH stdio and defaults to
`--location local`. Use `--remote-project-path <absolute-server-path>` for a
mirror at another location, or configure `pathMap` in the client project. The
client registers `ssh` with noninteractive, no-PTY options and the remote
`codevetra serve --mcp --project-path` command. SSH project installs skip local
index and hook setup. `--remote` and `--command` are mutually exclusive.
[Central server](CENTRAL-SERVER.md)

### What install and uninstall change

- Install/uninstall preserves unrelated entries and pins the absolute native
  executable.
- A versioned native installation is registered through the stable
  `~/.codevetra-cli/current/bin/codevetra` launcher, whose target changes
  atomically on upgrade.
- With `--location local`, installation modifies only project-local agent
  configuration. Each project uses its own native storage owner.

- A local install using the native executable then indexes the project through its native storage owner
  and installs Git hooks unless
  `--no-hooks`. If that index fails or is interrupted, install exits nonzero
  before installing hooks, in either output format; with `--format json` the
  index failure object precedes install's own error line on stderr.

> [!IMPORTANT]
> Restart the host after a configuration or binary change.

### Merging an existing registration

Rewriting an existing `codevetra` entry merges instead of replacing it.

| CodeVetra owns and rewrites | Kept as written |
| --- | --- |
| `command`, its own server flags in `args` (`serve`, `--mcp`, `--project-path`, the native owner flags), and the target's transport keys | `env`, `cwd`, other host-specific keys, and extra server arguments such as `--profile` |

An entry that launches CodeVetra through a wrapper (`/usr/bin/env`,
`op run --`, `doppler run --`, `aws-vault exec`, `direnv exec`, or a custom
helper), meaning a non-CodeVetra `command` whose arguments name a CodeVetra
executable followed by `serve`, is never replaced: installation repins only that
embedded executable argument, and only when it is an absolute path. A `PATH`
name through a wrapper is left as written. To replace a wrapper with a direct
registration, uninstall first.

### Stdio protocol and profiles

The stdio server speaks MCP `2026-07-28` (stateless) and, through `initialize`,
`2025-11-25`, `2025-06-18`, `2025-03-26` and `2024-11-05`. See
[Protocol revisions](MCP-USAGE.md#protocol-revisions). Profiles and exact disabled
tools form a process-lifetime authorization ceiling (see
[MCP profiles](MCP-USAGE.md#profiles)). `tools/list` is stable, sorted by name and
privately cacheable for one hour. Selecting tools for one task belongs in the host.

### Measuring the startup payload

```text
codevetra mcp-budget [--profile coding|core|full|read-only|review] [--check] [--json]
                     [--no-write-tools] [--disable-tool <TOOL>...] [--top <N>]
```

The report gives the size of `tools/list`, of the tools that hosts are asked to
load at startup, of the deferred tools, and of the server instructions. Values
above a limit appear on an `OVER LIMIT` line and in the JSON array `overLimit`
(`measure`, `measured`, `limit`). The JSON objects `upFrontTools` and
`deferredTools` hold `toolCount`, `chars` and `estimatedTokens`.

Without `--check` the command reports and exits with status 0. With `--check` it
exits with status 1 when a value is above its limit. The limits are in
[MCP startup payload limits](PERF-TUNING.md#mcp-startup-payload-limits).

## Upgrade

`codevetra upgrade --project-path <PATH>` audits published release and host
registration state; `--apply` installs a checksum-verified published release
and reconciles the native project. For the v2-to-v3 cutover, first install
v3 and run `codevetra db migrate --to rocksdb --project-path <PATH>`; legacy
PostgreSQL user state is preserved separately, not imported into RocksDB.

Read `completed`, `projectReconciliation`, and `restartRequired` separately.
In `status --json`, `client.version` and `client.generationDigestVersion` come
from the invoked CLI. The top-level `version` and
`project.snapshot.current.digest_version` come from the process serving the
project. For a Unix socket response, `client.owner.pid` identifies that peer
when the operating system supplies a PID. A local response has `client.owner: null`.
Both `status --json` and `status --format json` print the same pretty-printed
JSON object with a trailing newline. The `client` field is additive.

| Reconciliation index state | Meaning and next action |
| --- | --- |
| `ready` | Next-process status confirmed the installed version and contract and reached a fresh or checkout-changed verdict. Read `verification` and `fresh` for the source result. |
| `source_changed` | The index observed a checkout change after publication. Status confirmed the contract of the currently visible generation. |
| `unverified` | The index returned a generation, but verification is blocked or timed out. This includes a superseded, stale generation or a stale result without a proven checkout change. |
| `owner_outdated` | An external owner, such as an agent host's MCP server, reported an older or unknown version or generation contract. Stop it or restart its host with the installed binary, then rerun the same upgrade command. |
| `owner_mismatch` | The serving version or generation contract is newer than the upgrade target. Check the intended binary, align the owner and rerun. |
| `generation_contract_mismatch` | Local status could not confirm the required generation contract. Rerun the upgrade to refresh and verify the generation. |

If an earlier upgrade client reports “The next-process version/freshness proof
did not pass,” invoke the newly installed binary's `upgrade --apply` command
to obtain the owner diagnosis.

On macOS and Linux, `upgrade --apply` repins the selected project's owned
watcher before indexing. When the manager's running PID matches the authenticated
project socket PID, upgrade checks the serving version and generation contract.
For managed owners from before v4.0.13, the installed CLI falls back to a full
`status --format json`. Its live-source scan on a large project can use the
ten-minute source-verification budget. Upgrade holds the watcher registration
directory lock during this check. Competing `codevetra service` changes return
`another service registration operation is active` and can be retried after
the lock is released. `service status` and `service list` can still inspect
registrations.

An older managed watcher restarts on the installed executable, even if it
reported a fresh graph. A newer managed watcher reports `owner_mismatch`
and keeps serving. A correctly pinned watcher already running the target
continues through reconciliation, including when its stored graph needs a new
contract. Upgrade runs one supervised index and verifies the result with doctor
and status. A project with no watcher registration proceeds directly to
reconciliation. If the unit directory cannot be inspected and no registration
was found, the upgrade includes a warning in `nextSteps` and continues. An existing
registration must pass the unit directory and file ownership checks.

If the old watcher closes its socket while upgrade connects to verify the
replacement, upgrade rechecks the manager and socket within the same five-second
startup deadline. Unsafe endpoints and user ID mismatches still block reconciliation.
If a running watcher's socket, PID, or build identity remains unverified,
reconciliation reports `state: watcher_pending` and `retryable: true`.
The database and index steps report why they were deferred. Rerun the same
command when the watcher begins serving or finishes its idle exit. A replacement
that is ready on retry keeps its PID. An idle or disabled watcher keeps its
registration and stays parked.
If an external owner passes graph verification while watcher repair is pending,
the report retains the verified index step, generation ID, and verification
message. Overall freshness is `false` until reconciliation finishes.
Upgrade a manually managed owner with a cooperative stop and start through its service
manager. When the upgrade was launched by v4.0.9 or earlier, run the newly
installed executable once to migrate an existing watcher registration:

```sh
~/.codevetra-cli/current/bin/codevetra upgrade --apply --project-path .
~/.codevetra-cli/current/bin/codevetra service status --project-path . --format json
```

A migrated watcher reports `watcherService.registration=installed` and
`watcherService.executableCurrent=true`. Verify the new owner's status version separately
from the client's `--version`.
A retryable reconciliation can be resumed with the same command. Reopen the
host after its executable/pin changes; a no-op later invocation cannot prove
that an already attached child has restarted.

## Native database operations

```sh
codevetra db migrate --to rocksdb --project-path . --format json
codevetra db usage --project-path . --format json
codevetra db prune --project-path . --keep-superseded 2 \
  --maximum-deletions 4 --maximum-cascade-rows 10000 \
  --confirm prune-old-generations --format json
```

Migration rebuilds source facts, verifies current native evidence, and records
a completion marker. It preserves old PostgreSQL resources; legacy-only user
state is not imported. Usage is read-only and does not initialize absent native
storage. It reports file allocation, SST, WAL, memtables, and pending compaction
separately from logical records.

Pruning is bounded, resumable, and protects current readers. Inspect phase
errors/deferred work before repeating it. `--maximum-deletions` admits 1..100,
`--keep-superseded` admits 0..32, and `--maximum-cascade-rows` admits 1..10000.
Automatic reconciliation also attempts smaller maintenance batches. Physical
reclamation depends on later native compaction.

Managed PostgreSQL lifecycle, SQL queries, v1 database imports, and SQL index
compaction are retired. No online checkpoint/restore CLI is implemented yet.
See [storage](STORAGE-BACKENDS.md) for ownership, bounds, and current limits.

### Biomarker statistics

Full-generation biomarker statistics are computed once per exact input
fingerprint and then served from generation-fenced storage, so `status` only
ever reads the stored relation and never evaluates the detector cascade behind
its five-second deadline. The fingerprint covers:

- the current generation;
- the superseded generation the growth detector compares against;
- imported coverage;
- materialised similarity, embedding vectors and summaries;
- the calendar day bounding the growth window;
- the detector contract compiled into the binary.

When the graph or detector inputs change, `codevetra biomarkers` and
`status` keep the earlier detector results, labeled `stale`. JSON includes
`stale: true`, `generationId`, `currentGenerationId`, `changedFiles` and
`changedFilesTruncated`. Text includes a stale warning. On active watchers,
`autoSync` reports `biomarkerRefreshes`,
`biomarkerRefreshFailures`, `lastBiomarkerErrorClass` and
`biomarkerRefreshCancellations`. `biomarkerRefreshRetries` counts successful
refreshes that needed a second attempt. `biomarkerRefreshAlreadyRunning`
counts overlaps with another detector run. The path list covers indexed additions,
edits and deletions since computation, including edits later reverted. Symbol mode filters historical finding names and returns matching
rows without resolving current symbols. Layer findings are omitted.
`reason: generation_changed` identifies a newer graph. For
`reason: inputs_changed` both generation IDs are equal and the changed-file
list is empty. An embedding sweep can cause this even with a fresh graph.
[Automatic refresh](CONFIGURATION.md#auto-sync-and-mcp-routing) is opt-in.

| State | Meaning |
| --- | --- |
| `featureReadiness.biomarkers` `state: pending`, `reason: not_computed` | No saved computation. `codevetra biomarkers` returns `state: not_computed` and `findings: []` without mutation. Requested status rollups return `biomarkers: []` and `biomarkerRollupState: not_computed`. |
| `featureReadiness.biomarkers` `state: stale` | The previous computation remains available. Requested rollups include `biomarkerRollupState: stale` and `biomarkerProvenance`. Review and audit require current findings. |
| `featureReadiness.biomarkers` `state: unavailable` with `reason: timeout` or `reason: database_error` | Remains reserved for a storage read that genuinely failed |
| `featureReadiness.biomarkers.projectLayerAnalysis` `state: unavailable`, `reason: source_changed` | Source changed during the layer check. Status still returns the indexed biomarker data and the other readiness fields |

When a CLI biomarker query needs an index or a refresh, its hint includes a
shell-quoted `--project-path` for the selected project. The `admin` command
accepts `--format json`. The same project-qualified refresh command appears
in pending biomarker details from `status`, `review risk` and `review agent-audit`.
For historical output, the CLI keeps the findings and supplies the same
project-qualified refresh command.

`codevetra admin biomarkers-refresh` is dry-run-first. Execute mode requires
`--no-dry-run --confirm` and accepts a native operation deadline through
`--database-query-timeout-ms`, from 1 through 300000. The old
`--timeout-ms` spelling remains an exclusive compatibility alias. Dry-run and
execution output report `statementTimeoutMs` and `statementTimeoutSource`; the
caller deadline bounds the operation even when the selected inner timeout is longer.
An executed refresh waits for the watcher's current sync and embedding
catch-up within that deadline. A dry run only inspects the current cache.

Refresh keeps packed document identities, reference counts, and clone keys in
bounded inventories. Input, reference, and clone stages receive separate native
read allowances; detector evaluation advances in batches of at most 4096 symbols.
Every stage requires the original generation, and publication rechecks the full
input fingerprint. A changed auxiliary input triggers one retry with the
same generation and deadline. The response reports
`refreshOutcome: recomputedAfterRetry` when it succeeds. A concurrent
computation returns `refreshOutcome: alreadyRunning` without statistics.
Wait for it to finish and recheck status. Each attempt retains the project's
single detector admission through publication. Existing per-request read
and workspace limits remain enforced. Embedded script metrics in Svelte, Vue, and Astro use their
JavaScript/TypeScript dialect for source-detector coverage while keeping host-file
locations. The CLI and MCP preserve distinct failures:

- `biomarker_refresh_capacity_exceeded`: native read or workspace capacity was
  exhausted; no complete result was published.
- `biomarker_refresh_generation_changed`: source or auxiliary inputs changed
  during computation; retry against the current generation.
- `biomarker_refresh_invalid_record`: detector inputs failed validation;
  no complete result was published.
- `biomarker_refresh_timeout`: the selected native deadline expired, including
  any wait for embedding catch-up.

An uncomputed relation is not a zero-finding result. Internal storage details
remain redacted, and refresh output identifies its detector authority as
`complete_generation_fenced_native_relation`.

### Dead code and digest

The deterministic dead-code query applies framework/test/fixture exemptions and
materializes a PageRank-prioritized `maxCandidates` orphan window before
outgoing-edge aggregation and source lookup.

- Test code includes Rust `tests` module segments and sibling `tests.rs` files.
- A symbol named as a parameter, return or field type counts as used.
- It is a one-hop orphan check: a cluster of symbols that only use each other is
  not reported, while functions passed as values and trait methods reached only
  through dispatch can still appear.
- A genuine statement timeout is reported as `dead_code_query_timeout` with
  bounded retry guidance instead of a generic tool failure.

`digest` runs its five bounded sections concurrently and returns each section's
`ready`, `timeout`, or `unavailable` status; one failed section receives a safe
empty/null fallback and sets `degraded: true` without discarding the other four.

## LLM credentials and local backend state

```text
codevetra llm migrate-credentials [PROJECT] [--tier-env TIER=ENV]
  [--apply --confirm migrate-inline-credentials]
codevetra llm setup [PROJECT] --preset custom --tier <TIER> --endpoint URL --model MODEL
  [--api-key-env ENV | --api-key-command EXE [--api-key-arg ARG]... | --clear-credentials]
codevetra llm setup [PROJECT] --preset jev [--model jev-X.Y.Z]
  [--api-key-env ENV | --api-key-command EXE [--api-key-arg ARG]...]
  [--jev-features explore,context,roles,rename] | [--clear-credentials]
codevetra llm setup [PROJECT] --preset cli-bridge --tier <chat|local|ask|classify>
  --model MODEL --command EXECUTABLE [--arg ARG]... --input <stdin|arg>
  [--prompt-template TEMPLATE] --response-format <raw|json-path|claude>
  [--response-path PATH]
codevetra backend cleanup [PROJECT] [--minimum-age-hours 24]
  [--apply --confirm cleanup-backend-junk]
```

`llm migrate-credentials` and `backend cleanup` are both dry-run-first, bounded,
and emit secret-free JSON. Credential migration requires an exact
environment-value match, serializes CodeVetra writers with a private lock, and
aborts if the config bytes changed after the proof was made.
`--preset cli-bridge` requires `--model MODEL`.

### Credential sources for setup

- Custom setup clears retained credentials automatically when the
  provider/endpoint origin changes; `--clear-credentials` is the explicit
  same-origin removal path and conflicts with `--api-key-env` and
  `--api-key-command`.
- `--api-key-command` stores a credential helper's argv (repeat `--api-key-arg`
  for each argument) instead of a variable name; the serving process runs it
  without a shell on the tier's first use, and the two sources are mutually
  exclusive.
- Every preset that accepts `--api-key-env` accepts it; the MCP
  `codevetra_admin` `llm-apply` action takes the same argv as `apiKeyCommand`.
  See [credential sources](CONFIGURATION.md#credential-sources).
- `doctor` and `llm smoke` run a configured command and report only whether it
  produced a credential.

### Jev release and features

`--preset jev` pins the decision tier to `jev-1.16.0`; `--model jev-X.Y.Z` pins
another exact release. The moving aliases `jev-latest` and `jev-preview`, and any
other unversioned name, are refused with the reason. `llm smoke` reports the
release that answered as `answeredModel` in the decision row and exits non-zero
when it is not the configured one. See
[choosing the Jev release](CONFIGURATION.md#choosing-the-jev-release).

`--jev-features` applies only to the Jev preset and writes the decision tier's
`features` list; without it an existing list is preserved and a new tier permits
exploration only. See
[Optional Jev navigation](CONFIGURATION.md#optional-jev-navigation).

### Backend cleanup

Backend cleanup considers only generated-name rotated logs and invalid
current-version PID state; it preserves current logs, valid or active
processes, and state written by an unsupported newer/older format. Cleanup JSON
exposes only validated project-relative entry names and stable path-free reason
codes; unsafe/control-character names are never echoed.

## Native storage selection

Every project uses `.codevetra/data` RocksDB 11.14.0. `storageBackend` is a
verified migration marker, not an optional backend. Retired database flags are
rejected, and old PostgreSQL environment variables do not choose a runtime.
One primary owns a project; Unix CLI/MCP clients route to the active MCP owner.
Windows currently requires closing the other primary before a new process opens
that project. Never delete locks or state to bypass ownership.

## Exit and error behavior

| Exit status | Meaning |
| --- | --- |
| 0 | Success, including help and version output |
| 1 | Rejected command line or input, or failed operation |
| 2 | Readiness report failed for `doctor`, `setup` or `llm install` |
| 3 | Required index missing, no state created |

The [CLI exit status definitions](../crates/codevetra-cli/src/error_codes.rs)
also supply the manual. In particular, an invalid option exits with status
1 and sends its diagnostic to standard error, even with `--format json`.

Read-only commands such as `status`, `context`, `find`, `node`, `graph`, `files`,
`affected` and `review` use the nearest initialized project at or above their
path. If there is none, they exit with status 3, point to
`codevetra admin init -i` and create nothing. Commands that maintain an index do
the same: `embed`, `db prune`, `admin sync`, `admin llm-apply` and
`admin install-models`. So does `serve --mcp` when it can only read, which is
`--no-auto-sync` together with `--profile read-only` or `--no-write-tools`.
`doctor` and `db usage` report the missing index instead, and `doctor --fix`
prepares the state directory without creating an index. `admin init`, `index`,
`watch`, `install` and any other `serve --mcp` create project state as before.

**Scripting change.** `codevetra status --format json` in a directory without an
index used to create an empty index, print a report and exit with status 0. It now
prints nothing on standard output and exits with status 3. Check for status 3, or
use `codevetra doctor --format json`, whose `projectReadiness.index` is
`not_indexed` in that case. `embed` and `db prune` changed in the same way.

Invalid inputs, missing capabilities, stale revision or ownership fences, unavailable
database/source/Git state, and operation failures return nonzero. Public errors
omit database URLs, query text, source literals, and absolute project paths.
Machine consumers should inspect JSON fields and stable MCP error codes rather
than parse human prose.

### Persistent project owner

`codevetra watch --project-path . --idle-exit 30m` serves Unix owner IPC and
synchronizes source independently of MCP stdin. Relevant source events and
client calls renew the idle timer. An attached MCP proxy keeps its owner
available until that session disconnects. After the idle window, the watcher drains
admitted work, releases the primary and exits successfully. If another watcher
or MCP process already serves the project, `watch` writes one line to stderr
identifying the owner responsible for synchronization and exits with status 0. The line includes
the peer PID when available and the version when the owner supports the bounded
version probe. Older owners can report an unknown version. This probe leaves
the owner's idle deadline intact and does not scan source.

If a Unix owner holds storage while its listener is absent, both `watch` and
`serve --mcp` report the wait on stderr. If a listener appears, `watch` reports
the serving owner and exits, and `serve --mcp` forwards calls to that owner.
If storage becomes free first, the waiting process opens it as primary. SIGINT
or SIGTERM ends the wait cleanly. After admission, a stdio MCP started with
SIGINT ignored resumes ignoring it. The five-minute startup deadline reports
the last storage contention if the lease stays held.

An attached MCP session resumes fresh requests when a compatible owner
restarts. The first such reply carries `_meta.ownerChanged: "true"`. Check
`codevetra_status` before starting new work. The previous job outcome is
unverified. Discard previous job IDs, delta cursors and source handles.

After a handoff, cancel using a current job ID from this session. Macros
enforce the same check on each step. See [MCP usage](MCP-USAGE.md) for
rollback to older owners.

Set `CODEVETRA_OWNER_HEAVY_READS` for source scans per owner and
`CODEVETRA_HOST_INDEX_SLOTS` for concurrent index jobs and automatic
biomarker refreshes across projects sharing the user's home. Both accept 1 through 4
and default to 1. Keep these defaults on an 8 GB host. Lookups and
snapshot reads remain available during indexing. On `owner_busy`, retry
the source scan after one second. Active watcher status includes
`autoSync.heavyReadLimit` and `autoSync.hostIndexSlots`.
Set `CODEVETRA_ROCKSDB_MEMORY_MIB` in the owner's environment to budget
the RocksDB cache across all projects in that process (8–4096 MiB, default
64). Invalid values warn once on stderr and use 64 MiB. Restart the owner
to change it. Proxy settings cannot resize a live cache. `codevetra status`
prints the serving process's cache target. In JSON use
`autoSync.rocksdbMemoryMiB` even when auto-sync is disabled.
See [owner memory](PERF-TUNING.md#owner-memory) for the stage and RSS
records written by `watch --managed-log`.

During an upgrade, plain `codevetra status --format json` can read a protocol
v4 owner's status and identify the responding process. This compatibility read
accepts the unfiltered status request only. For this read the CLI
[reserves up to 25 ms for the reply](PERF-TUNING.md#owner-memory) before
sending the request. With protocol 5, owners from this release on reserve
the time when admitting a forwarded tool call. A running v4.0.16 owner
already speaks protocol 5 and uses the full wire timeout. Restart it with
the updated binary to get the reserve.

| Service command | Effect on this user's project watcher |
| --- | --- |
| `service install` | Write the on-demand registration. A parked project stays parked. |
| `service start` | Install if needed and start or resume the watcher. |
| `service disable` | Park the watcher and retain its settings. |
| `service stop`, `service uninstall` | Stop the watcher and remove its verified registration. |
| `service status` | Show the registration, manager load and running state, and same-user IPC availability. |
| `service list` | List this user's registered project paths, including parked projects. |

macOS stores its background LaunchAgent definition in
`~/Library/Application Support/CodeVetra/Watchers`. Only an explicit bootstrap
loads it. While loaded, launchd retries unsuccessful exits. A clean idle exit
leaves the watcher parked, including at the next login. Linux uses a systemd user unit in
`$XDG_CONFIG_HOME/systemd/user`, defaulting to `~/.config/systemd/user`.
Run the command as the account that owns the project and has a user manager.
To require a mounted volume, pass its absolute mount point, for example
`service install --project-path /srv/projects/app --requires-mounts-for /srv/projects`.
The unit declares `RequiresMountsFor` and checks that the mount point is
mounted before executing the watcher. [systemd unit directives](https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html)

Both managers use the verified `current/bin/codevetra` launcher for a
versioned installation. Status and doctor report registration, idle policy,
pin status and the project-relative `watcherService.logPath`. Managed watcher
lifecycle events and redacted synchronization failures go to
`.codevetra/logs/watch.log`. Rotation retains one previous segment named
`watch.log.1`, with a 1 MiB limit per segment. If a write fails, the watcher
continues serving and parks at its normal idle deadline. While it is running,
status and doctor report the intended log path and
`watcherService.logUnavailableReason` of `log_write_failed`.

The first watcher line distinguishes activity from registration.
`watcherService.running` reports an active project watcher, `false` for an
inactive one or `null` when unknown. `pid` identifies its owner when available.
`idleExitSeconds` gives the live headless idle window or the saved service
setting. A session watcher has no independent idle window.
`registration` is `unmanaged` for a live watcher without a saved unit and
`absent` when both are missing. Saved units retain `installed`, `legacy` or
`removing`. Failed or unsupported inspection reports `unavailable` or
`unsupported`. `executableCurrent` checks the saved definition only.
On `service status`, the top-level `running` refers to the manager's unit,
while `ownerAvailable` reports a reachable socket.

Text status shows the latest failure and recovered read count while the watcher is active.
When fast retries are suspended, the CLI adds a short warning on stderr.
Structured results from a watched project include `autoSyncSuspension`
alongside freshness, null when clear. Unwatched projects omit the field. Its `reason` is the stable code. `since` and `nextRetryAt`
are Unix milliseconds. Status also reports `autoSync.nextRetryAt`, null
while an attempt runs or when no retry is scheduled. When no deadline is
available the warning names `codevetra index`. Missing-index errors from
biomarker commands keep the warning alongside the project-specific CLI command.

`autoSync.retrySuppressed` covers all pauses in fast retries. Five capacity
failures set `autoSync.capacityRetrySuppressed`. Five persistent failures with
the same non-capacity code set `autoSync.repeatedFailureRetrySuppressed`.
Both use the [slow retry schedule](PERF-TUNING.md#persistent-autosync-and-longer-workloads)
across content edits. A new watcher, changed effective source settings, an
ignore marker edit or a change in the set of admitted paths can bring the
next attempt forward. A fresh observation clears the pause, including after
an explicit index. A pause confined to one revision also clears on a new
source revision.

Use `status --json` to inspect the 16 latest `autoSync.recentFailures`
in chronological order. Embedding failures expose a separate
`lastEmbeddingErrorCode` and `lastEmbeddingErrorClass`.
If the project status read before a sweep hits a native limit, the code
stays `status_failed`. The class distinguishes `native_capacity_exceeded`
from `storage_timeout`.
Each history entry includes the stage, a relative path when
known, the typed `errorClass` and `retrySucceeded`. Compare `errors` with
`transientReadFailures` for reads recovered within a scan or within
60 seconds of the first interrupted read and
`recoveredSourceChanges` for source changes resolved on retry. Both include
recovered attempts beyond the 16 displayed events. An outage that lasts
longer stays in `errors` even after `retrySucceeded` becomes true.
Managed logs record one JSON warning per failed attempt. Other watchers
write the warning to stderr. The status history reflects subsequent retries.

### Cursor navigation

`codevetra navigate definition --file src/app.ts --line 12 --column 8`
resolves an indexed occurrence. `codevetra navigate references --symbol-id <ID>`
finds usages of that exact declaration; `codevetra navigate implementation
--symbol-id <ID>` follows supported implementation/override evidence. Lines are
one-based, columns are zero-based UTF-8 byte offsets, and ranges are half-open.
Use `--limit` (1–100) and the returned `--after` continuation for references.
See [the navigation evidence contract](MCP-USAGE.md#cursor-navigation-and-symbol-references)
for ambiguity, unsupported/coarse evidence, stale-source and continuation rules.

Rust calls through local values can carry `native-rust-local-call` with no
target. A namesake in another crate receives no caller from that site.
For a qualified tuple-variant constructor, look up the variant's callers.
The [Rust resolution rules](v2/EXTRACTION.md#resolution) explain Cargo names
and how to interpret `implements` edges from inline modules.

Source-bearing `context`, `explore`, `review`, `node`, and `files` commands support
`--source-reuse offer|reuse|full|reset` with explicit `--known-sources` handles.
No shared daemon consumption history exists. Recover a delivered exact range
with `files --format read --source-handle <handle>`, or read current bytes using
`files --format read --file <path> --byte-offset <offset> --byte-limit 65536`.
Continue at `excerpt.endByte`; source/index changes invalidate old handles.
See [source reuse](MCP-USAGE.md#explicit-source-reuse-and-byte-recovery) for bounds,
expiry, byte accounting and client-compaction recovery.

`codevetra navigate trace --symbol-id <id> --max-steps 128 --max-depth 2` exposes
possible static execution paths for JS/JSX/TS/TSX. `--focus-symbol-id <id>` annotates
an exact target; `--max-bytes` bounds report JSON. Nested branches, cleanup and
source spans remain separate from call-resolution confidence. Repeated/recursive
calls link to a bounded definition table. Unsupported syntax, unresolved calls,
stale source and limits are explicit. See the [trace contract](MCP-USAGE.md#possible-static-execution-paths).

### `migrate-name`

`codevetra migrate-name --project-path /absolute/project --format json` explicitly
moves existing Cartograph state into a real `.codevetra` directory. Stop
its current host first; the command refuses active primary/configuration locks,
independent old/new directories and conflicting ignore files. It preserves database,
configuration and overlay bytes. Repeating it is idempotent. Fresh initialization
requires no name migration. See [the CodeVetra migration guide](CODEVETRA-MIGRATION.md)
for host registration, interrupted-migration recovery and retiring old executables. Existing `--disable-tool cartograph_*` restrictions are translated to their
canonical tool names during server configuration; unknown names still fail closed.
