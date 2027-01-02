# MCP usage for coding agents

[Documentation home](README.md) · [Project overview](../README.md) ·
[CLI reference](CLI-REFERENCE.md) · [Troubleshooting](TROUBLESHOOTING.md)

Last release audit: 2027-01-02 (`v4.0.17`).

CodeVetra exposes a compact native stdio MCP server. Its core returns
bounded, generation-scoped evidence and never makes the database a source of
truth over the live checkout. The optional `codevetra_ask`, role, summary, and
dead-code-judge branches, and the optional decision-tier (Jev) calls in
`codevetra_explore`, `codevetra_context`, and `codevetra_propose_rename`
(see [Optional Jev navigation](CONFIGURATION.md#optional-jev-navigation)), can
call configured LLM tiers; their model/evidence provenance, failure, and
fallback states remain explicit.

**On this page:** [Fast path](#fast-path) · [Registration](#registration) ·
[Auto-sync and admin jobs](#auto-sync-and-admin-job-reporting) ·
[Profiles](#profiles) ·
[Protocol revisions](#protocol-revisions) ·
[Startup size](#startup-size-and-tool-loading) ·
[Selected high-use tools](#selected-high-use-tools) ·
[Reliable agent loop](#reliable-agent-loop) ·
[Transport contract](#transport-contract) ·
[Protocol features left out](#protocol-features-left-out) ·
[Tool and argument details](#tool-and-argument-details)

For MCP over SSH with a server-side mirror, see [Central server](CENTRAL-SERVER.md).

## Fast path

1. Register the project with `codevetra install --yes --target <HOST>
   --location local --project-path .`.
2. Reopen the host so it starts the newly registered MCP child.
3. Call `codevetra_status` and require a fresh current generation.
4. Call `codevetra_context` or `codevetra_find` once and require real
   generation-scoped evidence. Registration and CLI success alone do not prove
   the attached transport.

## Registration

Prefer the native installer because it writes project-local configuration and
pins the absolute stable launcher path for versioned native installs:

```sh
codevetra install --yes --target codex --location local --project-path .
codevetra install --yes --target claude --location local --project-path .
codevetra install --yes --target cursor --location local --project-path .
```

### Manual server definition

```json
{
  "command": "/absolute/path/to/codevetra",
  "args": [
    "serve",
    "--mcp",
    "--project-path",
    "/absolute/path/to/project"
  ]
}
```

Each project opens its own `.codevetra/data`; no database credentials or port
are required. On Unix another CLI or MCP process routes through that project's
same-user owner endpoint. Windows currently requires one process per project.

### Restart and prove the transport

> [!IMPORTANT]
> Restart the host after installation. An already-open host is not assumed to
> hot-reload an upgraded MCP process.

`codevetra doctor --json` keeps on-disk registration and live MCP transport as
separate readiness states. The CLI does not claim either one from a successful
database or generation check: inspect the project-local registration, restart
the host when it changes, then make a fresh MCP status and real query call to
prove the loaded transport.

## Auto-sync and admin job reporting

### Native owner and source catch-up

The server opens one per-project RocksDB primary and starts source catch-up
through its bounded watcher. Source synchronization does not delay the MCP
handshake for an entire initial index. Other Unix CLI/MCP processes reuse the
same-user owner IPC service rather than opening another primary. Windows
currently requires one primary process at a time for a project.

During a Unix owner transition, `serve --mcp` reports a held storage lease on
stderr and waits up to its five-minute startup deadline. It attaches when the
owner's listener appears or opens the store when the lease is released.
After admission, a server launched with SIGINT ignored continues serving
when it receives a terminal interrupt.

When the Unix owner restarts, the next successful fresh call (including
`codevetra_status`) adopts the replacement and reports
`result._meta.ownerChanged: "true"`. If that call started a job that is
returned as a [task](#background-jobs-as-tasks), the task handle carries the
same field. Keep the MCP connection open. No in-flight operation is
replayed. While the listener is down, a call can still report unavailable.

Discard prior job IDs, delta cursors and source handles. Continuing them
returns `conflict`, even after a successful status call. A prior task ID gets
`unknown_task`. Check `codevetra_status` before starting new work. The
previous job outcome is unverified. Poll or cancel new jobs using the ID
from the same MCP session. After a handoff those IDs are session-local
because native owners can reuse the same number. Repeat delta queries
without `since` and read source again by path or use `sourceReuse: "full"`
without `knownSources`. Date and time filters named `since` still work.

After an owner change, `codevetra_admin` also refuses `cancel` without a
`jobId`. A new job ID from this session is required for cancellation.
`codevetra_session` checks every `macro_run` step after positional
substitution. A stale step fails with an explanation in its output. Other
steps can still run. Use the session-local job ID in successful step output
when polling. Check `failedSteps` before trusting the macro result.

**Rollback to 4.0.16.** Once a surviving session has adopted a replacement,
it refuses untagged cursors and source handles, including newly issued ones
from a 4.0.16 owner. Use full requests. To use untagged continuations again,
start a fresh MCP session once after rollback. A 4.0.16 owner also cannot
decode the replacement job range sent with a macro after a handoff.

Only `codevetra_find` by `content`, `env`, `sql` or `build` shares the
owner's [source scan limit](CONFIGURATION.md#auto-sync-and-mcp-routing).
A queued scan honors cancellation and shares the tool's work deadline.
If time runs out in that queue, `result._meta.code` is `unavailable`,
`structuredContent.error.code` is `owner_busy` and `retryable` is true.
Wait one second before retrying the scan. Other lookups, provider calls
and job controls bypass this queue. An active watcher reports
`autoSync.heavyReadLimit` and `autoSync.hostIndexSlots`. Automatic and
explicit indexes share the host slots with automatic biomarker refreshes.
Reads can still use the last
complete generation with the usual freshness checks.

`codevetra_status` reports `autoSync.rocksdbMemoryMiB` even when auto-sync
is off. This integer is the serving process's effective soft RocksDB cache
target in MiB across its projects. A proxy reports the owner's setting.
See [owner memory](PERF-TUNING.md#owner-memory) for the separate per-database
memtable targets and RSS measurements.

A secondary project opened through `projectPath` gets its own same-user Unix
IPC endpoint for the lifetime of that cached runtime. CLI calls and additional
MCP hosts connect to the correct project's owner. The serving host's profile,
write restrictions, request deadlines and concurrent connection limit also
apply to those endpoints. Each project socket accepts a `projectPath` only
when it resolves to its own project, including during macro replay.

A project whose state a newer CodeVetra wrote is refused as `not_ready`, and the
message names the contract. Nothing in that state is changed. See
[rollback](TROUBLESHOOTING.md#an-older-executable-cannot-open-a-project-after-a-rollback).

A forwarded tool failure carries the same text, error code, and optional
`structuredContent.error` diagnostic as a direct call. Each received diagnostic
string (`code`, `stage`, `cause`, and `nextAction`) must contain 1–1,024 UTF-8
bytes. An invalid field rejects the owner reply. Tool calls require
compatible owner and client binaries. After an owner protocol mismatch,
restart the project owner and reconnect the client using matching binaries.
Caller-supplied discovery roots, files, directories and report paths on a
project socket must stay inside its checkout after client path mapping and
symlink resolution. Relative filesystem arguments use the socket's project
root. The owning stdio connection can route to other allowed projects.
Poll or cancel an admin job with the same
`projectPath` used to start it. A connected MCP proxy keeps the corresponding
watcher or cached project available until the session disconnects.

On macOS and Linux, `codevetra service start --project-path .` runs the
watcher independently of MCP stdin. It parks after 30 minutes of source and
client inactivity by default. Use `service start` to resume it or open an MCP
session to start catch-up. Status reports the running headless idle window in
`autoSync.idleExitSeconds`. Status and admin doctor expose the saved
registration in `watcherService`, including the project-relative log path.
`running` reports the active watcher for the selected project, with `pid` when
available. A live owner with auto-sync disabled reports false. A missing
observation reports null. `registration` is `unmanaged` for a running watcher
without a saved unit and `absent` when neither exists. Managed installations
retain `installed`, `legacy` or `removing`, even while parked. Inspection can
also be `unavailable` or `unsupported`. `executableCurrent` refers to the saved
definition. `idleExitSeconds` reports the live headless policy when available,
otherwise the saved policy or null.
A managed watcher that encounters a log write failure continues serving and
reports `watcherService.logUnavailableReason: "log_write_failed"`.

Status and admin doctor report `project.fresh` for the live source comparison
and `project.complete` for coverage of every admitted source file and
canonical item. Failed or skipped parses, unindexable files, and skipped items
each make a published graph incomplete, even when it is fresh. The project
object reports `failed_parse_count`, `skipped_parse_count`,
`unindexable_file_count`, and `skipped_item_count`. The skipped-item total
includes unindexable files and items beyond the sample bound.
`project.snapshot.current.skipped_items` contains the bounded examples.
With an unreadable or invalid project configuration, a call on the current
project can still return its stored snapshot and a `pathMapping.reason`.

Status exposes index attempts, publications, no-ops, errors, backoff, capacity
suppression, and independent maintenance outcomes. Native capability readiness
and graph freshness remain separate. Require exact current evidence before
using a result as source truth.

`autoSync.recentFailures` retains the latest 16 redacted failure events across
recovery. Each event includes `code`, `cleanupCode`, `at` (Unix milliseconds),
`stage`, `path` (project-relative or null), `errorClass` and `retrySucceeded`.
A managed index also includes its `operationId`. A fresh recheck or successful
sync marks the outstanding events recovered. A read interrupted by a write
moves from `errors` to `transientReadFailures` if the watcher recovers within
60 seconds of the first interrupted read. Reads recovered within a scan
also count as transient. Later recovery leaves the failures in `errors`.
`recoveredSourceChanges` counts resolved source drift separately. Recovery
accounts for all outstanding edit interruptions, including those that have
left the 16-entry history. Storage, policy and cleanup failures stay in
`errors`. A failed post-publication check retains
the `source_changed_during_index` retry policy and reports the underlying
`errorClass` and path when known.
`failureActive` reports a current retry condition. `lastErrorCode`,
`lastCleanupFailureCode`, and `lastFailureAt` retain the latest historical event.
`lastIndexProfile` reports the latest successful preparation, pipeline, per-stage,
history, and total timings separately from debounce and query latency.
`sourceManifestReused` means discovery and byte hashing occurred during
preparation and were admitted by the pipeline's read stage; no second discover
stage is reported.

### Automatic retry policy

Structured results from a project with a watcher carry
`autoSyncSuspension` beside the existing freshness fields. It is null
outside suspension and omitted without a watcher. While suspended, the
object contains the stable `reason` code, `since` and `nextRetryAt` in Unix
milliseconds. A short additional text block also reaches text-only clients.
A failed project call includes the notice in its error text when it fits.
Internal errors stay redacted. The original code and diagnostic still apply.
Use `project.fresh` or the tool's `freshness` to judge the returned evidence.
`autoSync.retrySuppressed` means fast retries are paused.
`autoSync.nextRetryAt` in status is null while an attempt runs or when
there is no scheduled retry. A notice with no deadline names
`codevetra index` for manual recovery.

Two guards follow the project across source revisions. Both schedule one
index attempt after 1 hour, another after 6 hours and then one every 24 hours
while the watcher stays active. Editing the contents of admitted files keeps
the deadline, backoff step and original `since`. Adding, removing or renaming
an admitted file, changing effective source settings (including
`maxGenerationBytes`), editing `.codevetraignore` or legacy
`.cartographignore`, or starting a new watcher re-arms fast retries.
Rewriting the same settings has no effect.

Freshness checks continue during suspension. A failed check appears in
`recentFailures` and preserves the guard and last known revision. After an
explicit successful index, the next fresh observation clears the guard.

When a generation stage measures the charge that crossed its limit,
`recentFailures[].capacity` and `project.snapshot.last_failed_generation.capacity`
give `neededBytes`, `limitBytes` and `largestSources`. Up to three languages
are ranked by admitted `sourceBytes`, with `language` and `files` for each.
A parse rejection names the crossing input in `path` and `location.path`
respectively. Older records and failures without a measured charge omit
`capacity`.

| Outcome | Code | Handling |
| --- | --- | --- |
| Five persistent failures confined to one revision, with different codes | — | After exponential backoff, that revision waits for changed inputs or an explicit index. A new content revision can retry. |
| Five persistent index failures with the same non-capacity code across one or more revisions | The repeated code | `autoSync.repeatedFailureRetrySuppressed` starts the slow schedule. Check `autoSync.repeatedFailureAttempts`. |
| Concurrent edits | `source_changed_during_index` or `parse_source_changed` | Recovery scheduled after 2–30 seconds; does not exhaust the persistent-failure circuit |
| Another admitted native writer | `lease_busy`, before admitting a competing writer | Recovery scheduled after 2–30 seconds; does not exhaust the persistent-failure circuit |
| Obsolete revisions or auxiliary data awaiting a bounded collection batch | `retention_backlog` | Bounded exponential backoff from 30 seconds to 15 minutes; does not exhaust the persistent-failure circuit |
| Generation-capacity failure | `parse_generation_capacity_exceeded`, `resolve_generation_capacity_exceeded` or `reduce_generation_capacity_exceeded` | Five failures across one or more revisions set `autoSync.capacityRetrySuppressed` and start the slow schedule. Check `autoSync.capacityFailureAttempts`. |
| Native storage unavailable before a revision can be recovered | — | Watcher events share an unknown-revision backoff bucket and retain a capped recovery probe rather than retrying every event or becoming permanently suppressed |

- A retry timer runs even when no new filesystem event arrives; it does not wait
  for the 30-second missed-event reconciliation.
- Every automatic failure also attempts bounded cleanup of terminal failed
  generations.
- When an attempt's own staging cleanup fails after another failure,
  `lastErrorCode` keeps the first failure's code and its retry policy, and the
  additive `lastCleanupFailureCode` reports `index_cleanup_failed`; it is
  omitted otherwise.

`autoSync.lastSyncDurationMillis` reports the last successful structural index
through its awaited maintenance/source checks, excluding debounce and query
transport. `autoSync.lastIncrementalFiles` is positive for a proven local
replacement and zero for full/no-op reconciliation. These fields distinguish
watcher detection time from actual index work.

### Semantic coverage after automatic sync

Hybrid retrieval uses semantic evidence only while every current document has
a vector for the configured embedding model. A project opts in by running one
explicit `embed` (or an MCP admin index whose enrichment embeds), which
registers that model. After each successful automatic sync, and once after
startup reconciliation, the watcher checks that model's coverage and runs one
bounded catch-up that sends only documents without a matching vector.
Unchanged documents keep their content-addressed vectors.

- A project that never opted in, a retired model, or a missing embedding
  configuration is answered from local state; no endpoint is contacted.
- The catch-up runs beside the watcher. It never holds the index writer lease,
  never delays a publication, and keeps the five-minute ceiling of an explicit
  `embed` job. A headless watcher cancels it on shutdown and waits for admitted
  work to drain, and does not park in the middle of one. An MCP host stops it
  with the watcher; the next catch-up resumes from the vectors already written.
- Syncs within one second share one catch-up (a continuous burst starts it
  within ten seconds). Syncs during a running catch-up share one follow-up.
- A failed catch-up never fails or retries the sync. It is reported as
  `autoSync.embeddingFailures` (consecutive), `lastEmbeddingErrorCode`, the
  underlying `lastEmbeddingErrorClass`, and
  `nextEmbeddingAt`, with backoff from 30 seconds doubling to 4 minutes. After
  five consecutive failures only the next sync starts another attempt.
  A read limit during the pre-sweep project status check keeps the code
  `status_failed` and reports `native_capacity_exceeded` or `storage_timeout`
  as the class.
- `embeddingAttempts` counts sweeps that ran; a check that found complete
  coverage is not an attempt. `lastEmbeddingEndpointDocuments` reports the
  documents the latest successful catch-up sent.

### Watcher timing and sync flags

Watcher events use a 150 ms quiet window with a default two-second hard
coalescing deadline, then call the indexer's own manifest/no-op fence directly.
Automatic attempts cap native extraction at four workers and omit independent
Git-history enrichment; explicit indexing refreshes those auxiliary channels.
Periodic retention runs concurrently with this event loop under the same
supervised host lifetime. It drains generations and parse-cache rows while
source is unchanged, with independent capped failure backoff and exact native writer
fences. `--no-auto-sync` also disables this periodic maintenance owner.

| `serve` flag | Effect |
| --- | --- |
| `--no-startup-sync` | Suppresses only the initial reconciliation |
| `--no-auto-sync` | Disables both native watching and periodic reconciliation for an operator-controlled recovery host while leaving explicit MCP/CLI operations available |

### Admin index job failures

Index and sync results include `skipped_items` for the published graph.
`codevetra_status` exposes the same report at
`project.snapshot.current.skipped_items` and the last failed attempt at
`project.snapshot.last_failed_generation`. The admin `doctor` action uses
the same project snapshot. The failure's `superseded` field reports whether
a later generation was published. Status omits the field if a recorded sequence
is ahead of the current pointer or legacy timestamps leave the order unknown.
Cancellation, lease contention and abandoned
writer cleanup preserve the recorded failure. An `embed` job with no published
generation returns `no_published_generation` before probing its model.

A failed admin job's terminal status keeps the failure that ended it in
`failure`. Additive objects sit beside it:

| Object | When it appears | Contents |
| --- | --- | --- |
| `fileFailure` | A non-recoverable file-local admin index failure; the terminal job still exposes its stable failure category and the previous published generation remains untouched | The project-relative `path`, fixed `reason`, and credential-safe `description`. Ignore-marker diagnostics preserve the physical spelling. |
| `cleanupFailure` | An `index`, `sync`, `embed-only`, `scip-import`, or indexing `init` job failed and the bounded cleanup of its own staging generation also failed, or a cancelled job's cleanup was not confirmed by the native owner (see details) | `code: index_cleanup_failed` and `message` |
| `overlayRollbackFailure` | A `scip-import` job's forced index failed or was cancelled and restoring the previous SCIP overlay failed too | `code: scip_overlay_rollback_failed` and `message` |
| `failureDetail` | A terminal generation-capacity or ignore-marker size failure | Generation capacity names `maxGenerationBytes`, its `codevetra_process` scope, the `stage` and, when measured, a byte-count `message` and the same `capacity` object. For `ignore_marker_too_large`, the action identifies the marker to shorten to 1 MiB. |

Absolute checkout paths, source/parser text, literals, database URLs, and driver
messages are not part of the MCP result. An invalid parser-recovery span or
parser stop without cancellation is a successful partial-file outcome with
`extraction_invalid_span` or `extraction_parser_stopped` in the bounded
degraded-file report.

A cancellation is nonterminal while admitted work is draining. The owner keeps
its source tasks, native futures, and writer admission until actual completion.
A failed cleanup is independent of the original failure and remains explicit;
no timeout is reported as successful cleanup. Atomic publication and the WAL
preserve the last complete graph if an unpublished attempt stops.


> [!WARNING]
> A `scip-import` job whose forced index fails or is cancelled restores the
> project's previous SCIP overlay. When that restore fails too, its terminal
> status adds an optional `overlayRollbackFailure` object of the same shape,
> with `code: scip_overlay_rollback_failed` and `message`. It sits beside
> `failure`, or the cancellation, and any `cleanupFailure`, and replaces none of
> them; a cancelled import still gets the native cleanup check above.
> Nothing retries the restore: `.codevetra/scip/overlay.scip` may still hold
> the requested artifact, which the next index, including an automatic one,
> would use.

## Profiles

Select a profile with `codevetra serve --mcp --profile <PROFILE>`; `core` is
the default. [Profile membership](cli-mcp-alignment.md#profile-membership) lists
the exact tools.

| Profile | Advertised tools | Intended use |
| --- | --- | --- |
| `full` | All 36 | Every tool, including bounded administration |
| `core` (default) | All 36 | The same tools; the default for hosts that index and maintain the project |
| `coding` | 15 | The minimal coding loop: context, discovery, source, graph, tests and review |
| `review` | 18 | Comparing and verifying a change, plus navigation |
| `read-only` | 29 | Every tool that changes nothing; `serve` also refuses every mutating call |

`read-only` leaves out every tool that can change stored state: `admin`,
`coverage`, `history`, `note`, `role`, `session` and `summaries`. To keep the
reading actions of those tools, use `serve --no-write-tools` with another
profile. It keeps them listed and refuses their mutating actions.

The server instructions and `codevetra_playbook` name only the tools that the
client's server lists. `codevetra guide` prints the playbook for the full list.
With `codevetra_status`, the playbook explains `watcherService.running`,
`autoSyncSuspension`, capacity recovery, `autoSync.recentFailures`,
recovered reads and the optional `biomarkerAutoRefresh` thresholds. Profiles
with `codevetra_biomarkers` also explain historical queries. Only clients
with write access to `codevetra_admin` get refresh instructions.

### What a read-only server stores

A server that is read-only in either way stores nothing for its client, whether it
owns the project or forwards to another server that may write:

- Calls are not recorded for `codevetra_session`, and `session` `action: resume`
  returns the session without attaching later calls to it.
- A search does not queue symbols for summarization. Its
  `summaryPriority.state` is `not_queued_read_only`.
- The cursors of `codevetra_find` and other tools stay in the server's memory, in
  every profile: at most 256 cursors and 50,000 row keys, each for 15 minutes.

Automatic sync is separate: it keeps the index current for every client. Add
`--no-auto-sync` when the index must not change either.

A server that is read-only in either way and also runs with `--no-auto-sync`
never creates an index. In a project without one it exits with status 3.

> [!NOTE]
> Before v4.0.17, `coding`, `review` and `read-only` all advertised the same 35
> tools: all 36 except `codevetra_admin`. If a workflow needs a tool that its
> profile no longer lists, use `core`, and add `--no-write-tools` when it must
> not change anything.

Profiles are immutable authorization ceilings for one server process. Tool
lists are deterministic, and a tool hidden by the selected profile or an exact
`--disable-tool` cannot be called by name. Use the narrowest ceiling that
supports the workflow.

When a second MCP process uses the project's active RocksDB owner, its tool
ceiling also applies to every saved-macro step and project-routed call. The
proxy and owner limits intersect; forwarding cannot enable a tool hidden by
either process. Read-only branch checks still apply before dispatch.

## Protocol revisions

CodeVetra speaks these MCP revisions, and lists them in this order wherever it
reports them:

| Revision | How a client uses it |
| --- | --- |
| `2026-07-28` | Stateless: `server/discover`, then the revision and client capabilities in every request |
| `2025-11-25` | `initialize` handshake |
| `2025-06-18` | `initialize` handshake |
| `2025-03-26` | `initialize` handshake; also accepts [JSON-RPC batches](#json-rpc-batches) |
| `2024-11-05` | `initialize` handshake |

- `initialize` answers with the requested revision when it is in the list and has
  a handshake. Any other request gets `2025-11-25`, the newest revision with one.
- A stateless request that names any other revision gets error `-32022`, whose
  `data` holds `supported`, newest first, and `requested`.
- Each client receives only fields its revision defines. Tool `annotations` start
  with `2025-03-26`. Tool `title`, `outputSchema`, `_meta` and
  `structuredContent` start with `2025-06-18`. Older clients get the answer as text
  and, when that text is not JSON already, a second text block with the short
  structured facts as JSON: freshness, counts, positions such as
  `excerpt.endByte`, and cursors. The block is at most 4 KiB and leaves out lists
  and strings above 256 bytes.
- `ping` belongs to the four revisions with a handshake. `2026-07-28` removed it, so
  a stateless `ping` gets error `-32601`; use `server/discover` instead.
- Under every revision after `2024-11-05`, a cancelled request gets no answer.
- `tools/list` may be cached privately for one hour. The list is sorted by name
  and does not change for the lifetime of the process.

MCP `2026-07-28` forbids changing `tools/list` per connection or as a side effect
of another request. CodeVetra therefore has no hidden-tool dispatcher and no
activate/deactivate tool. Selecting tools for one task belongs in the host, which
can keep the complete list and put only the relevant schemas in the model's
context. The profile stays the call-time ceiling either way.

### JSON-RPC batches

A batch holds at most 100 messages. Its answers come back as one line, which is
bounded like any other response; a batch whose answers do not fit gets one short
error per request. At most 32 batches can be open on a connection, and a batch stays
open until its answers have been written. While a client does not read them, further
batches are refused with `server_busy` instead of running.

### Tool metadata

Every tool has a `title` and all four behavior hints:

| Hint | True when |
| --- | --- |
| `readOnlyHint` | No action of the tool changes stored state, starts a job or changes configuration |
| `destructiveHint` | An action can delete or replace stored state, even state that CodeVetra could compute again: `admin`, `coverage`, `history`, `note`, `role`, `session`, `summaries` |
| `idempotentHint` | Repeating a call changes nothing more. False for `admin`, `note`, `role` and `session` |
| `openWorldHint` | The tool can contact a configured model endpoint: `admin`, `ask`, `context`, `dead_code`, `explore`, `find`, `propose_rename`, `review`, `role`, `session` |

A hint covers the whole tool. `codevetra_note` is not read-only although its
`list` action is, because hosts may approve read-only tools without asking.
CodeVetra also records a redacted trace of every call for `codevetra_session`;
that trace alone does not make a tool a writing one. Read-only servers
[record nothing](#what-a-read-only-server-stores).

Every tool except `codevetra_playbook`, which returns only text, has an
`outputSchema`. It gives the type of the `structuredContent` fields a caller starts
from, such as `freshness` and `evidence`. Results can hold more fields, and the
content of `evidence` depends on the mode: it is an object, or an array in modes that
return only rows. Most results hold only some of the fields, so none is required,
except that a `codevetra_status` result has either `project` or `error`. A failed
call (`isError: true`) holds at most an `error` object with `code`, `stage`,
`cause`, `retryable` and `nextAction`.

### Background jobs as tasks

Clients that declare the `io.modelcontextprotocol/tasks` extension in a
`2026-07-28` request get a task for a `codevetra_admin` action that starts a job,
such as `index`. The task result has `resultType: "task"` and a `taskId`; poll
`tasks/get` every two seconds and stop the job with `tasks/cancel`. The final
task carries the result that `action: "status"` returns. A failed job completes
with `isError: true`. A cancelled task has no result: when cancelling left
something behind, its `statusMessage` names it, such as an
`overlayRollbackFailure` with its code.

`ttlMs` counts from the task's creation and states how long it can really be read:
ten minutes after the job ends. It grows while the job runs and then stays. The
project owner keeps four finished or running jobs for that time. A job started
while all four places are taken runs normally, but is returned as a plain result
with its `jobId` and no task.

Other clients keep receiving the `jobId` and poll `action: "status"`; those
actions work for everyone. While a job runs, `retainedForMs` says how long its
report can be read after it ends; then it counts down. Without it, the report can
be dropped as soon as eight newer jobs have finished. Tasks end with their server
process, while the job belongs to the project owner and continues. When that owner
restarts, its earlier tasks are gone: the next `tasks/get` or `tasks/cancel` for one
fails with `-32602`, `unknown_task` and a message that the job's outcome is
unverified. It never reaches a job of the new owner. Check `codevetra_status` before
starting the work again. While no owner can be reached, a read fails with an internal
error and the task remains. A `tasks/*` request without the extension gets error
`-32021`, which names it.

`action: "embedding-status"` starts no job. It probes the configured endpoint within
the request, for at most 45 seconds, and returns `status` and `report` at once, also
on a read-only server with `--no-write-tools`.

## Startup size and tool loading

Hosts that defer tools, such as Claude Code, show the model only tool names until
it searches for one. CodeVetra asks them to load six navigation tools at startup:
`codevetra_status`, `codevetra_context`, `codevetra_find`, `codevetra_node`,
`codevetra_graph` and `codevetra_files`. Each carries this key in `tools/list`:

```json
{"name": "codevetra_find", "_meta": {"anthropic/alwaysLoad": true}}
```

The other tools stay deferred. To defer these six as well, set
`"alwaysLoad": false` on the server entry in the Claude Code configuration
(version 2.1.287 or later). Hosts that do not know the key ignore it. See the
[Claude Code documentation](https://code.claude.com/docs/en/mcp#per-tool-alwaysload).

`codevetra mcp-budget --profile <PROFILE>` measures a profile and names every
value above its limit; `--check` then exits with status 1. Continuous integration
runs that check for every profile. [Startup payload
limits](PERF-TUNING.md#mcp-startup-payload-limits) gives the limits and the
measurements behind them.

## Selected high-use tools

The full profile advertises 36 tools. The table below highlights the normal
coding loop; see the [complete CLI/MCP alignment inventory](cli-mcp-alignment.md#public-mcp-tools)
for all 36 wire contracts and their CLI families.

| Tool | Purpose |
| --- | --- |
| `codevetra_status` | Current generation, row counts, compact database/schema storage as exact bytes plus readable IEC units, complete supported-source freshness, and auto-sync state |
| `codevetra_context` | Intent-aware exact/BM25/hybrid packet, typed primary edit candidates, graph evidence, affected tests, trust, and live overlay |
| `codevetra_find` | Exact name/path/reference, bounded live-source regex, or BM25/hybrid candidates |
| `codevetra_files` | Bounded current-generation file inventory filtered by directory or language |
| `codevetra_entry_points` | Typed routes, CLI commands, MCP tools, CLI declarations, and public API boundaries with exact totals |
| `codevetra_at_range` | Exact symbols overlapping one source range or diff hunk |
| `codevetra_node` | Exact symbol metadata and bounded source only when indexed line provenance is fresh; batches retain partial results and identify unresolved or ambiguous inputs |
| `codevetra_graph` | Bounded callers/callees/impact, exact edge filters, shortest paths, or model-scoped vector symbol neighbors |
| `codevetra_affected` | Structurally connected test candidates; file and symbol modes both enforce `depth`, `maxNodes`, and `limit`, and file mode reports `impact.nodesTruncated` when its traversal budget is reached |
| `codevetra_numerical` | Generation-scoped static numerical sites, coverage, explanation, and non-executing probe plans with explicit evidence levels and unknowns |
| `codevetra_review` | Git-ref plus committed/staged/unstaged/untracked review packet |
| `codevetra_playbook` | Complete agent workflow, tool-routing map, evidence discipline, and anti-patterns |
| `codevetra_admin` | Start, inspect, or cancel bounded lifecycle, index, semantic, model, and SCIP interchange work |

### Argument limits and recovery

Numeric ranges and batch-size bounds are included in argument descriptions as
well as JSON Schema constraints, so hosts that display simplified tool
signatures retain this guidance. Mode-specific limits can be narrower than
the overall schema range. Invalid integer arguments name the expected field
and its applicable range without echoing submitted values.

For example, `codevetra_biomarkers` ranked queries accept `limit` from 1 to 500
(default 30). Use `mode: "stats"` for complete counts, or narrow ranked results
with detector and metric filters. A request with `limit: 1000` returns
`limit must be an integer from 1 to 500 (inclusive)`.

Admin limits depend on `action`: `graph-export` accepts an integer from 1 to
50,000 (default 1,000), and `classify` accepts an integer from 1 to 1,000,000
(default 100,000). For `summarize`, prefer `summarizeLimit`; its legacy `limit`
alias retains the same fractional, zero, and negative-value semantics. The
schema includes these action-specific constraints as well as descriptions.
Omit `limit` for other admin actions.

The `timeoutMs` range also depends on the action: `biomarkers-refresh` accepts
1–300,000 milliseconds, `llm-apply` accepts 1–600,000, and `scip-export` accepts
100–300,000 (default 120,000) for its snapshot read, the limit of one storage call.
The whole admin job, including the artifact write, is cancelled after five minutes.
For biomarkers, prefer
`databaseQueryTimeoutMs`; passing both names is rejected. Other admin actions
do not accept `timeoutMs`.

Review field descriptions list the modes that accept them, from the same
allowlists as request validation. For example, `codevetra_review` accepts `timeoutMs` and
`deep` only with `mode: "trust"`; omit both from a context review such as
`{"mode":"context","baseRef":"HEAD"}`. The `limit` field is accepted in
`risk` and `numerical` modes. Mode inference and numeric limits are unchanged.

For exact-name projections, request the supported combination:

```json
{"by":"name","query":"target","compact":true,"fields":["id","path","line"]}
```

`fields` requires exact name mode and `compact: true` or `lowTokens: true`.
Bounds are still enforced; requests are not silently clamped or coerced.

### Querying an indexed checkout from a different worktree

The query input contract adds an optional `scope` argument. Supply it when the caller's files differ
from the indexed checkout. For example, this request looks for a name that may
exist only in the caller's worktree.

```json
{"name":"codevetra_find","arguments":{"by":"name","query":"caller_only_symbol","scope":{"label":"worktree topic/framing","changedPaths":["src/framing.rs","src/codec/","docs/old-name.md"]}}}
```

An exact path marks that file. A trailing slash marks descendants of that
directory on a component boundary. Include added and deleted paths and both
sides of renames. Supply at most 2,000 entries, including duplicates. Each
path must be a nonempty UTF-8 string relative to the indexed project root, up to 4,096 bytes. Use
forward slashes, with no drive prefix, control characters, empty components,
`.` or `..`. Use the case, whitespace and Unicode normalization Git reports for the path. Matching compares those exact bytes. The optional label accepts
200 UTF-8 bytes. The complete compact JSON encoding of `scope`, including
escapes and duplicates, must fit in 32,768 bytes. A proxied request including
its other arguments and owner envelope must fit in 65,536 bytes.

For `codevetra_node`, `scope` also affects which declaration a name selects.
For each name, the tool filters by `kind` if supplied, prefers exact case,
then prefers matches in `scope.changedPaths` among equally exact candidates.
For example, asking for `Config` still selects the only `Config` when a
changed file contains `config`. If two files declare `Config` and only one
is marked changed, that declaration wins. An empty or unrelated path list
leaves the candidates unchanged. A symbol ID selects its own declaration.

A matching item carries `"scope":"changed"` and retains its identity and
location. For a marked record, projection keeps structural metadata and withholds unrecognized text, including nested descriptions, code, commit subjects and generated explanations. Read that path in your worktree for the current source. A withheld
source window keeps its excerpt coordinates in `sourceRange`. A symbol window
reports its full declaration span in `omitted_ranges`. Source reuse offers
handles only for delivered source. A generated `ask` answer can quote any of
its grounding, so its answer text is withheld if the grounding includes a
marked result. A cached module paragraph is withheld when its directory contains a
declared file or overlaps a declared prefix. The returned directory keeps the
`changed` mark. Git edge deltas retain both endpoint names. A name alone cannot
locate a target in another file. Nested router identities keep their original
`scope`. If a file-bearing record itself needs both scopes, `indexedScope`
retains its original value. The existing tool and transport byte limits still apply.

A marked relationship can also carry `changedEndpointPaths` when its endpoints were
represented by symbol IDs. Each request resolves at most four batches of 500 distinct
IDs from its opening generation. Further IDs set `scope.edgeMarkingIncomplete`
to true and add a notice to the note. A non-symbol or live-overlay ID has no
indexed endpoint to mark. A concurrent generation change during lookup returns
`conflict` and asks the caller to repeat the query. A marked item in a list of plain paths becomes
`{"path":"src/framing.rs","scope":"changed"}`. Marking results preserves
their order and index counts. The `node` preference applies before marking.
A successful structured response includes a top-level
`scope` summary alongside the evidence, including on an empty result.

```json
{"scope":{"label":"worktree topic/framing","changedPathCount":3,"markedItemCount":0,"note":"Results marked changed come from the indexed checkout and may differ in your worktree. Read those files locally. Files added only in your worktree are absent from the index. Counts, rankings and absence claims may be incomplete for changed files. Absence is not proven for changed files."}}
```

`changedPathCount` counts distinct declarations. `markedItemCount` counts
marked records in this response, including nested records and marked edges.
Only declared paths represented in the results can be identified for local
reading. The marking step leaves errors, cancellations, deadlines and
text-only results unchanged. Omitting `scope` disables both marking and the
`node` path preference.

The query tools accept scope, including the read branches of `coverage`,
`history` and `summaries`. The server rejects it on `status`, `host`,
`admin` (including doctor), `note`, `role`, `session`, `playbook`, `ask` in
`local_chat` mode and mutating branches. An invalid or unsupported declaration
returns the tool error code `scope_invalid` before the operation runs.

### Querying a linked Git worktree

A linked worktree does not need its own index. When `projectPath` is inside a
linked Git worktree that has no index of its own, or `serve --mcp` was started in
one, the server answers from the index of the main checkout and adds the
worktree's own changes. To ask about another worktree of the connected project,
pass its absolute path as `overlayPath`:

```json
{"name":"codevetra_node","arguments":{"symbol":"new_function","overlayPath":"/srv/projects/app-topic"}}
```

`overlayPath` is available on `codevetra_status` and on every query tool that
accepts `scope`. The server checks as Git does that the directory is registered as
a linked worktree of the indexed repository. A path through a symbolic link is
resolved first and then names the worktree it leads to. Use project-relative paths
in the other arguments.

The compared files are the worktree's differences from its merge base with the
commit the index was built from, plus untracked files that Git does not ignore.
Renames count as both names. The normal extractors parse those files for this one
request. Nothing is written in the worktree, the index does not change, and no
watcher starts for the worktree.

`codevetra_status` reports the main checkout's watcher and refresh policy.
Paths in `autoSync.recentFailures` are relative to that checkout. A read
failure there can make `project.freshness_state` unavailable even when the
worktree files are readable. [Saved biomarkers](#biomarkers) retain their
own generation and list the indexed changes since computation in `changedFiles`.
The separate `worktreeOverlay` describes the worktree relative to the current
index. Direct refresh requests to the main checkout.

Each index generation records the commit and the uncommitted paths of the checkout
it was built from. The main checkout can therefore move to another commit without
making the comparison wrong. An index from an earlier version has no such record.
Then `differencesComplete` is `false`, files are compared with the worktree's own
commit, and the next `index` or sync adds the record. The overlay and the
current indexed rows use one generation. If a new one is published meanwhile,
the call fails with `conflict` and can be repeated.

Indexed results keep their format. Results from changed files carry
`"scope":"changed"` with their text withheld, as described for `scope` above. A
client can still send `scope`; its paths are added. Only the paths a client sends
affect which declaration `codevetra_node` prefers. At most 2,000 entries are
marked. If the changes do not fit, whole directories are marked, and if that is not
enough either, or not every difference is known, `scope.markingIncomplete` is
`true`. The top-level
`worktreeOverlay` object holds everything that was read from the worktree:

| Field | Content |
| --- | --- |
| `state` | `live`, or `scope_only` when a limit was exceeded |
| `limit` | With `scope_only`: `file_limit`, `byte_limit`, `time_limit` or `listing_unavailable` |
| `relation` | Both checkout paths, `worktreeCommit`, `indexedCommit` and `comparedWithCommit` |
| `differencesComplete` | Whether `files` and the marked paths cover every difference from the index |
| `uncertainty` | Without complete differences: `indexed_commit_unknown`, `checkout_changes_unknown` or `changes_not_listed` |
| `index` | Generation and source revision of the index that answered |
| `files` | Up to 50 changed files with Git's change kind, freshness and content hash |
| `changedFileCounts` | Number of changed files in each freshness state |
| `changedOnlyInCheckoutCount` | Files that only the main checkout changed |
| `evidence` | Matching declarations, references and source lines, each labelled `overlay` |
| `affectedTests` | For `codevetra_affected` and `codevetra_tests_for` with files: direct tests of changed files |

A file's `state` is `fresh` when it was parsed for this request, `same_as_index`
when the index already holds that content, `deleted`, `not_indexed` for a file the
project does not index, `unreadable`, or `not_read` when a limit was exceeded.

One request reads at most 200 changed files and 8 MiB of source. Git, reading and
parsing share five seconds, or half of the caller's remaining time if that is
less. File count and sizes are checked before anything is read, and files that turn
out to match the index count too. Over any of these limits no changed file is used
as evidence: `state` is `scope_only` and the reply only marks the changed files.
If Git does not list the changes in time, no changed file is known and
`uncertainty` is `changes_not_listed`. `codevetra_context` and `codevetra_ask` use the same files
and do not read the worktree again. Evidence is limited to 50
declarations, 100 references and 50 source lines, with `truncated` set when more
exist. Declarations include at most 8 KiB of source each and 48 KiB together.

Overlay evidence is not resolved like the index:

- References are matched by name. `to.candidates` lists possible targets, and
  `origin` says whether each was found in the `overlay` or the `index`.
- `codevetra_graph` adds direct references only. Multi-level traversal, ranking
  and semantic search use the index.
- A lookup whose subject exists only in the worktree returns
  `indexed.state` `not_found` together with the overlay evidence.
- Free text is compared with declaration names only. The `kind`, `languageFilter`
  and `pathFilter` arguments and the `kind:`, `lang:`, `path:`, `name:` and `sig:`
  qualifiers apply as in the index. A query with `callers-of:`, `callees-of:`,
  `depends-on:` or `centrality:` gets no overlay evidence, because these need the
  graph of the whole project.
- `codevetra_node` selects worktree declarations by its usual rules: kind, then
  exact case, then the paths the client sent in `scope`.
- `affectedTests` holds tests from changed worktree files that are selected
  themselves or that call a declaration of a selected file by name. `state` is
  `direct`, or `abstained` when there is none. `withoutEvidence` lists the selected
  files without a direct test. Such a file can still have tests that the worktree
  did not change.
- Tools that look up neither a symbol, a file nor text report the changed files
  and mark indexed results without adding evidence.

`serve --mcp` started in such a worktree serves the main checkout's project, or
joins its running owner, as if it had been started there. Only the main checkout
is watched. Calls without `projectPath` are about the worktree. If the main
checkout has no index, `serve --mcp` exits with status 3 and a `projectPath` in the
worktree returns `not_found`, both with the remedy.

Calls that change state are refused with `invalid_arguments` when they are
addressed to such a worktree. Read-only tools without indexed file evidence answer
for the main checkout and say so in an additional text block. Run
`codevetra index` in a worktree only if it should have its own index.

### Graph traversal fields

Edge-kind, confidence and test-target filters run before retaining the bounded
candidate page. The default calls and impact relation sets follow the same
policy as explicit `edgeKind` filters. Unrelated edges cannot consume the
2,000 matching-edge budget; storage reads still obey their independent work,
deadline and cancellation limits. The current vector-returning storage API
cannot distinguish an exactly full page from an omitted matching candidate,
so reaching 2,000 matching edges conservatively sets `truncated: true`.
Fewer matching edges do not become partial solely because filtered edges exist.


Graph `via.from_symbol_id` and `via.to_symbol_id` describe traversal order:
the preceding and discovered symbols. `via.edge_source_symbol_id` and
`via.edge_target_symbol_id` always describe the stored relation direction.
For `A calls B`, an incoming traversal from B discovers A while retaining
edge source A and edge target B. These endpoint fields also appear in Jev
navigation graph results.

### Numerical analysis

`codevetra_numerical` currently uses the `rust_ast_v1` static analyzer for
parsed or partial Rust files.

| Mode | Returns |
| --- | --- |
| `sites` | Exact source spans and bounded categories without persisting expressions or literal values |
| `coverage` | Supported, analyzed, skipped/failed, and site-bearing files, separately |
| `explain` | Can attach graph-selected tests for one exact owner |
| `plan` | Probe steps without executing project code |

Static `heuristic`, future runtime observation, and formal-proof evidence remain
separate. Observation and formal adapters currently report `not_configured`, and
stale generations report `stale_static_evidence` even when stale reads are
explicitly allowed.

### Review lenses and context mode

`codevetra_review` risk mode binds every lens to the current generation and
returns a `lensStatus` for findings, hotspots, dead-code candidates, and
coverage. Each lens is independently bounded and reports `ready`, `timeout`, or
`unavailable` with stage, limit, and retry guidance. Counts derived from the
returned window are labeled `returned_rows_only`; partial non-Git or large
project evidence is never presented as a complete scan. The structural-findings
lens additionally reports `not_computed` with the explicit refresh action when
its exact relation is absent; an empty result is therefore never mislabeled as
a clean ready lens.

`codevetra_review` context mode accepts the shared `pathFilter` and
`allowStale` fields advertised by its schema:

- `pathFilter` is a validated project-relative segment prefix for both live Git
  comparison and supplied-diff evidence; sibling prefixes do not match.
- `allowStale` is a compatibility no-op in context mode because the Git review
  packet already reports immutable graph freshness separately, while non-Git
  review lenses continue to use it as an explicit stale-evidence opt-in.

`agent-audit` also accepts `pathFilter` as a project-relative segment prefix.
Filtering happens before detector counts and per-detector limits; complete
project totals remain separately labeled as unfiltered. Readiness, totals, and
rows share one native snapshot with its generation and input fingerprint.
Missing biomarker data returns top-level `state: not_computed`, null findings/counts, and the confirmed
refresh action. `state: ready` with zero counts means the computation completed.
An argument unsupported by a review mode names that argument, the selected mode,
and its allowed arguments.

### Biomarkers

- `codevetra_biomarkers` is read-only. After publication, the last complete
  computation is available with `freshness: stale`, `evidence.state: stale`,
  `stale: true`, the original `generationId`, the `currentGenerationId`,
  `changedFiles` and `changedFilesTruncated`. The reason is
  `generation_changed` for another graph or `inputs_changed` for changed
  detector inputs on the same graph. The latter has equal generation IDs
  and no changed files. The same provenance appears in
  `featureReadiness.biomarkers`. Requested stale rollups report
  `biomarkerRollupState: stale` and `biomarkerProvenance`. In that case
  `readinessCountsAreCurrentGenerationFenced` is false. Current layer analysis
  and current symbols never augment these results. Treat old paths and line
  numbers as historical. `allowStale` independently controls a stale live index.
- Historical ranked filters apply before the limit. Historical symbol mode
  returns `findings` for matching qualified or simple names in the saved rows,
  up to 500 across all requested names. An empty result cannot establish symbol
  absence. Stats and coverage use the saved counts only. Review and audit
  continue to require the current fingerprint.
- `featureReadiness.biomarkerAutoRefresh` reports active thresholds or null.
  `autoSync.biomarkerRefreshes`, `biomarkerRefreshFailures` and
  `biomarkerRefreshCancellations` count independent watcher outcomes.
  `biomarkerRefreshRetries` counts successful refreshes that required
  a retry. `biomarkerRefreshAlreadyRunning` counts overlaps with an
  active computation. A watcher waits for two seconds without a publication
  and for automatic embedding catch-up to settle before requesting a slot.
  `lastBiomarkerErrorClass` retains the last failed refresh category.
  [Configure thresholds](CONFIGURATION.md#auto-sync-and-mcp-routing) to opt in.
- With no saved computation, `codevetra_biomarkers` returns
  `state: not_computed`, `findings: []`, and
  the exact confirmed refresh action without starting detector computation.
- `codevetra_status` preserves the rest of its payload in that state and
  reports an empty inline rollup with `biomarkerRollupState: not_computed`.
- The `codevetra_admin` `biomarkers-refresh` action is dry-run-first; execution
  requires `dryRun: false`, `confirm: true`, and optionally accepts
  `databaseQueryTimeoutMs` from 1 through 300000 as the native operation
  deadline. `timeoutMs` remains an exclusive legacy alias.
- Results name the effective timeout and its source; the MCP client deadline
  always bounds the native operation, including its inner deadline.
- Confirmed execution waits for the watcher's sync and embedding catch-up
  within the requested deadline. Dry runs inspect the existing cache immediately.
  A changed input triggers one retry on the same generation and deadline.
  A successful retry reports `refreshOutcome: recomputedAfterRetry`.
  An overlapping request reports `refreshOutcome: alreadyRunning` without
  statistics. Check status after the active computation finishes.
- Source-rule contract `source_rules_v4` retains raw cyclomatic complexity but
  excludes a narrowly recognized Rust value mapping from `complex_method` and
  `brain_method`. The whole body must be one match with unguarded, qualified
  enum-style patterns and literal, path, member, or cast values. That match may
  be the sole argument to one unconditional identifier/scoped-name call.
  Per-arm calls, computed callees, method receivers, nested calls, extra
  arguments, guards, destructuring, executable statements, malformed syntax,
  and analysis-budget exhaustion retain ordinary detector eligibility. This is
  a structural classification; it proves neither callee purity nor lossless
  conversion. Other detectors, including numeric literals and large methods,
  still apply. Raw health counters use 32-bit values so admitted large bodies
  retain counts above 65,535; the credential score remains bounded to 100.
- Near-clone shapes for these mappings preserve exact syntactic arm patterns and
  the optional uniform outer callee. Output values and declaration names remain
  normalized, so a copied table with changed outputs still qualifies. This is
  syntactic identity, not resolved type equivalence; exact, partial, and semantic
  clone passes keep their existing eligibility rules.
- Detector coverage counts these mappings as intentionally excluded for those
  two rules. Missing mapping metadata is conservative; an empty finding list
  never substitutes for evaluated coverage. Native queries and Git comparisons
  use the same policy.
- Rust test ownership recognizes exact test and Kani harness attributes. A
  `cfg(all(...))` condition must contain a test-only requirement; every branch of
  `cfg(any(...))` must require tests. `cfg(not(test))`, `cfg(feature = "test")`,
  and similarly named attributes do not hide production findings. Kani proof
  fixtures retain their independent constants and assertions.
  Shared test-path recognition also covers Rust `*_tests.rs` modules and Python
  `test-*.py` executable harnesses, alongside the existing language-specific test
  filenames. Names such as `contests.rs` and `latest-worker.py` remain production.

### Dead code and digest

`codevetra_dead_code` materializes its deterministic, exempted
`maxCandidates` orphan window before bounded edge/source enrichment. A database
statement timeout is a typed `dead_code_query_timeout`. `codevetra_digest`
isolates all five concurrent sections: `sectionStatus` records `ready`,
`timeout`, or `unavailable`, safe fallback values replace only failed sections,
and `degraded` states whether any section was incomplete.

### Hotspots

`codevetra_hotspots` joins durable Git churn to a structural inventory of the
current generation. The inventory (declarations, centrality, relationship
sites, dependents and unresolved references per file) is computed once per
generation in separately admitted, generation-fenced stages that share one
deadline, then reused by every lens, digest, status rollup and risk review of
that generation; churn rows are joined on each call. `category: "all"` ranks
its three lenses from one inventory. Every response carries `state` and
`history`. Without a stored churn snapshot, `minCommits` above zero (the
default is 3) and `recencyDays` match no file: the tool returns
`state: "history_not_indexed"` at once, without reading the graph, and names
the `codevetra_history` refresh call and the structural-only `minCommits: 0`
alternative. With `minCommits: 0` it ranks structure alone as
`ready_without_history`. A stopped inventory reports its deadline, read or
workspace bound, or generation change instead of a generic failure.

### Find content and source references

`codevetra_find` content mode treats `query` as a bounded Rust regular
expression. Its optional `pathFilter` is a case-sensitive literal substring of
the normalized project-relative path, not a glob or another regular
expression; a basename such as `lib.rs`, a directory segment, or a longer path
fragment therefore scopes the scanned inventory directly. Invalid expressions
return a safe parser category and zero-based byte offset without echoing the
query text. The `env`, `sql` and `build` axes accept the same `pathFilter` and
`language` filters. For example, `{"by":"env","key":"EXAMPLE_SETTING","pathFilter":"src"}`
searches indexed paths containing `src`.

The search reads file metadata in pages from one generation. It applies path
and language filters before opening source, and skips file contents when the
live byte length is shorter than any possible regex match. Other candidates,
including those for expressions without a required literal, receive a bounded
live line scan. BM25 documents contain selected extracted terms and cannot
establish absence from comments, strings or arbitrary substrings.

Inspect `evidence.warnings` on all four axes. These messages
identify the 256 MiB byte budget, the result limit, the 1,000,000-byte per-file
limit or unavailable files. An empty partial response describes only the source
the scan covered. `indexedFiles` counts all indexed files matching the scope,
`filesScanned` counts files read and searched, and `filesPrunedBySize` counts
files ruled out by length. `bytesConsidered` charges live bytes admitted for
reading. Reference responses retain the scan counters under `scan` and also
set `truncated` when source coverage or the returned references are incomplete.
A matching line longer than the 200-character snippet can hide a reference
from extraction. The warning identifies a project-relative path and line to inspect.
A deadline or native read-capacity error includes guidance to retry with a
narrower scope.

### Search and native limits

In CodeVetra v4, fuzzy `codevetra_find` compares declaration-name tokens.
BM25 scores all matching documents before returning the requested prefix.
Lexical queries
require 1 to 32 distinct lowercased terms, including whole identifiers and
their split parts. This also applies to the lexical channel in hybrid
search and `codevetra_context`. Shorten the query on `lexical_query_terms`.

The shared native limit diagnostic uses `structuredContent.error` with
`code: native_limit_exceeded`, `stage: storage`, the resource in `cause`,
`retryable` and `nextAction`. Text also names the limit. Query text and
paths are omitted. Review, diff review, rename, coverage, import and
dependency audits, layer analysis, drift, symbol issue history and test
evidence preserve named read limits.
Partial sections can include `resource` and `retryGuidance`. Context keeps
its `context_retrieval_failed` diagnostic and names the resource in text.
The same diagnostic applies when a project snapshot read hits a budget
during `codevetra_status`. If the watcher hits that limit on its own status
probe, it records `code: status_failed`, `stage: status` and the underlying
`errorClass`.

For `read_bytes`, `read_rows` or `lexical_workspace_bytes` in search, use
fewer or rarer terms or an exact name. Reduce graph depth or roots for
traversal limits. Output filters cannot shrink a required inventory.
`finding_computation` is retryable once the active computation finishes.

### Node and graph batches

`codevetra_node` accepts one `symbolId`, one `symbol` or a batch of up to 20
`symbols`. For example, `{"symbol":"gate","kind":"function"}` (CLI
`codevetra node gate --kind function`) selects a function even if a type
alias has the same name. Name resolution checks
simple and qualified names, applies the optional `kind` filter, prefers
exact case, then uses `scope.changedPaths` to break ties. These choices
precede the result limit. A single missing name fails with `not_found`.
A single ambiguous name returns an `invalid_arguments`
error with candidate IDs, kinds, qualified names, project-relative paths
and lines ordered by path, start line and ID. The 1,024-byte message marks
omitted rows or shortened labels with `truncated`. Inspect a returned
`symbolId` with `codevetra_node`. Other single-name lookups, including
`codevetra_graph`, `codevetra_blame` and `codevetra_tests_for`, return
the same candidate fields on ambiguity. Use a unique qualified name for
name-only inputs. Graph endpoints also accept IDs.

A batch preserves every resolvable result, lists missing inputs in
`unresolved`, and lists each ambiguous input in `ambiguous` with up to ten
candidate identities and an explicit `truncated` flag.

Traversal `codevetra_graph` batches use the same bounded candidate diagnostics
and retain every uniquely resolved root. `resolutionState` is `complete` or
`partial`; an entirely unresolved batch returns `unresolved` with `graph: null`
and instructions to select an exact candidate identity. Path and similarity
queries continue to require unambiguous endpoints.

File-based `codevetra_affected` and `codevetra_tests_for` preserve admitted tests
when traversal is partial. `countsComplete: false` labels incomplete counts.
If the node budget runs out before any test is found, they return
`truncated_before_any_result` with guidance to increase `maxNodes` or split the
input files. A truncated empty search does not establish that no tests are
affected. Rust callers identified as test-owned can appear in production files with
reason `test-symbol`. Distinct test-owned callers in the same file retain their
symbol identities up to the requested limit. For these files, test-name lookup returns test-owned
declarations and omits ordinary production declarations.

### Context intents, Jev ranking, and the live overlay

`codevetra_context` classifies deterministic task intents such as symbol
lookup, implementation trace, change planning, test selection, error diagnosis,
architecture survey, and documentation lookup. Intent selects bounded candidate,
graph, evidence, and affected-test policy and is returned in the packet. For an
implementation trace, relevant functions and methods with a known implementation body take priority over fields
in edit candidates. The `ranked_implementation` basis identifies a task-matched file
and its highest-ranked eligible callable. Fields remain in the evidence, and explicit anchors retain
priority.

When the project's Jev decision tier lists the `context` feature, the packet's
BM25/semantic candidates are reordered by one metadata-only relevance request
(no source is sent). Anchors and graph expansion keep their positions; judged
items carry an advisory `decision_relevance`, primary edit candidates follow the
relevant judged files (basis `decision_relevance`), and `decision_rank` reports
the model, outcome and judged count in every output format. A provider failure
rebuilds the packet through the configured reranker.
`mode: deterministic` never consults the provider.

Required context failures return `context_retrieval_failed` in text and
`structuredContent.error`, with a redacted `stage`, `cause`, `retryable`, and
`nextAction`. Generation changes, storage timeouts, unavailable storage, invalid
requests, and invalid evidence remain distinct. These diagnostics omit source,
query text, credentials, driver messages, and absolute checkout paths.

When the durable generation is stale, supported changed/untracked files may
contribute a separate live working-tree overlay. Overlay items include path,
Git change kind, exact content digest, line-bounded excerpt, matched terms, and
truncation. They are never relabeled as durable graph evidence.

## Reliable agent loop

1. `codevetra_status`.
2. `codevetra_context` with the concrete coding task and any known exact
   name/path/reference anchors.
3. Orient with `entry_points`, then focus with `files`, `at_range`, `find`,
   `node`, or `graph`; use
   `direction: path` with `toSymbolId` when the question is how two exact
   symbols connect; use `direction: similar` for stored-vector peers and keep
   the returned model ID and score provenance, then read the exact files before
   editing.
4. Make the change.
5. `codevetra_review` against the intended base and `codevetra_affected` for
   verification candidates.
6. Run the project's actual formatter, linter, type, test, and security gates.
7. Re-index only when current graph evidence is needed after source changes.

The `server/discover` and `initialize` results contain the compact version of
this loop. Call `codevetra_playbook` for the complete on-demand
guide, or run `codevetra guide` outside MCP.

> [!IMPORTANT]
> Always preserve generation ID, freshness, confidence, abstention, component
> ranks, coarse reference precision, multiplicity, truncation, and overlay
> status in downstream reasoning. A candidate is evidence to inspect, not proof
> that a change is correct.

## Transport contract

The server uses newline-delimited JSON-RPC over stdio and writes no diagnostic
text to stdout. It enforces:

- bounded input and serialized output bytes;
- bounded concurrent requests;
- a hard wall-clock request deadline;
- cancellation with worker abort/reaping;
- stable public error codes and redacted internal failures;
- deterministic tool/schema ordering;
- the rules of the revision each client negotiated;
- private one-hour caching of a tool list that never changes per connection.

The default tool deadline is 60 seconds. From this release on, Unix owners
[reserve up to 25 ms](PERF-TUNING.md#owner-memory) of a forwarded call's
remaining budget to return the result before the client signals a timeout.
Restart a v4.0.16 owner with the updated binary to get the reserve. The client
forwards explicit cancellation immediately and waits for the owner's final reply.

> [!WARNING]
> Do not retry by removing bounds or wrapping the server with an unbounded
> queue.

### Long-running admin jobs

For long index work, use `codevetra_admin` to start a job and poll status;
cancel explicitly when the host/user abandons it. While an index job is running,
its job view includes a live `progress` packet with:

- the current stage;
- monotonic completed items/bytes;
- heartbeat count and progress-idle time;
- completed-stage timings and total elapsed time;
- cancellation state.

These counters expose actual work without source paths, source text, SQL, or
database settings.

### Deferred retention

Index reports retain graph, parse-cache, and auxiliary maintenance outcomes.
Busy snapshots and finite row/byte/time budgets may defer work for a later
batch. Phase errors remain visible and contribute to maintenance failure
telemetry; successful publication does not imply successful cleanup. Recheck
usage and reports before requesting another bounded prune. Never steal a live
writer or delete native lock files.

### SCIP interchange jobs

SCIP interchange is also job-based. Use `action: "scip-export"` with a
project-relative `out`, or `action: "scip-import"` with a project-relative
`in`. Import persists a digest-fenced overlay, forces indexing, preserves files
the SCIP artifact does not cover, and reports exact typed-edge versus unresolved
foreign-link counts. The browser visualizer is intentionally absent; graph and
interchange data remain available to agents.

Export accepts `maximumRows` from 1 to 5,000,000; import accepts 1 to
10,000,000. Each defaults to its maximum. Import additionally accepts
`maximumSourceBytes` from 1 to 268,435,456, defaulting to that maximum. These
bounds are shared by the parsers and action-specific tool schemas.

### When the transport closes

If the MCP transport closes, report that limitation and use the equivalent
native CLI as a control path. CLI success alone does not prove the host's MCP
registration or running process was refreshed.

## Protocol features left out

These parts of the protocol have no use in CodeVetra today:

| Feature | Reason |
| --- | --- |
| `notifications/progress` | A tool call ends within 60 seconds, and longer work is a job with its own progress |
| Tasks of `2025-11-25` | Experimental there and replaced by the extension above |
| Resources and resource links | Results already name the path and line, and `codevetra_files` reads them with freshness checks |
| `subscriptions/listen` and list-changed notices | The tool list never changes while a process runs |
| Elicitation | Destructive actions take an explicit `confirm` argument, which also works in scripts |
| Completions | They cover prompts and resource templates, and CodeVetra has neither |
| Icons | They add to every tool list and change nothing for the model |
| Logging, roots and sampling | Deprecated in `2026-07-28`; diagnostics go to stderr |
| Streamable HTTP and OAuth | CodeVetra is a private stdio server; [remote use](CENTRAL-SERVER.md) goes through SSH |

Protocol references: [versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning),
[tools](https://modelcontextprotocol.io/specification/2026-07-28/server/tools),
[tasks extension](https://modelcontextprotocol.io/extensions/tasks/overview), and
[deprecated features](https://modelcontextprotocol.io/seps/2577-deprecate-roots-sampling-and-logging).

## Tool and argument details

Tool schemas are part of every model request on hosts that load them, so they
state what each tool is for, its accepted values and its bounds. This section
holds the rest. Arguments not listed here behave as their schema says.

### Arguments shared by many tools

| Argument | Detail |
| --- | --- |
| `projectPath` | A server directory, or a client path that `pathMap` translates, of another initialized project. The server checks `CODEVETRA_ALLOWED_PROJECTS` after the translation, then walks up to the nearest validated `.codevetra` directory or migration alias. Open projects stay in a bounded cache |
| `scope` | See [querying from a different worktree](#querying-an-indexed-checkout-from-a-different-worktree) |
| `allowStale` | Returns indexed evidence that is labeled stale instead of an error. It has no effect on `playbook`, `compare_to_ref`, `trace_to_culprits` and the `context` mode of `review`, which do not read stale graph facts |
| `lowTokens` | Returns a smaller projection. Omitted items are counted, and identities for follow-up calls stay |
| `sourceReuse`, `knownSources` | See [source reuse](#explicit-source-reuse-and-byte-recovery). List only handles whose exact text the client still holds; the server keeps no history |
| `sourceDetail` | See [source body allocation](#source-body-allocation) |
| `limit` and other result caps | Filters run before the cap, and a cut result says so. Ask for totals with the `stats` mode where a tool has one |

### Discovery and source

| Tool | Detail |
| --- | --- |
| `codevetra_context` | `task` is the request text and `query` is its alias; `mode` is an alias of `retrievalMode`, and `code` wins over its alias `includeCode`. Source windows are on by default except in the `plan`, `handoff` and low-token forms. `maxNodes` bounds the returned evidence, tests, source windows and graph walk, not the candidates that are ranked. `workingTree: "auto"` overlays changed source when needed, `live` always does, and `off` or `indexed` keep to the index. `explain` keeps the full ranking trace. `localLearning` reports this project's recorded tool usage; plan and low-token requests collect it only for an explicit `auto` |
| `codevetra_explore` | `summary` leaves out source and model navigation. `lowTokens` returns at most eight rows within 16 KiB. With a configured decision tier, `decision: "auto"` may run up to seven further read, graph, name or outline operations and sends the question, candidate metadata and bounded source to that provider; `native` never calls it. `since` takes the call id of an equivalent earlier exploration and returns only new rows |
| `codevetra_find` | `by` selects names, paths, references, source text (`content`), environment variables (`env`), SQL relations (`sql`), build modules (`build`) or ranked search. Exact-name queries accept the qualifiers `kind:`, `lang:`, `path:`, `name:`, `sig:`, `callers-of:`, `callees-of:`, `depends-on:`, `centrality:` and `sort:`; an unknown qualifier is searched as text. `pathFilter` is a case-sensitive literal part of a project-relative path, not a glob. Exact names check freshness after reading the page; fuzzy, semantic and intent modes report the check made before retrieval. `symbol` finds stored-vector peers of one symbol in semantic mode. `since` continues an exact-name or content result |
| `codevetra_node` | Batches keep the names that resolve and list the unresolved and ambiguous ones. Low-token batches return at most eight symbols and say how many were left out. Live source that no longer matches the index is refused, not relabeled |
| `codevetra_files` | `byteOffset` is a UTF-8 byte offset; continue a long line from `excerpt.endByte`. `sourceHandle` recovers the exact delivered bytes after checking generation and hash, and cannot be combined with a file, range or stale option. `path` is a retired alias and is always rejected |
| `codevetra_entry_points` | Public exports include constants and type declarations |
| `codevetra_at_range` | Takes one range, up to 100 ranges, or a unified diff whose new-side hunks are resolved. The smallest enclosing symbol comes first |
| `codevetra_navigate` | See [cursor navigation](#cursor-navigation-and-symbol-references). `focusSymbolId` marks a target in `trace` without hiding the guards on its path |

### Graph, tests and review

| Tool | Detail |
| --- | --- |
| `codevetra_graph` | In `via`, `from` and `to` are in walking order; `edge_source_symbol_id` and `edge_target_symbol_id` keep the stored edge direction |
| `codevetra_affected` | `includeCommands` suggests repository commands and applies to `files` only; `true` together with `symbolId` is rejected |
| `codevetra_tests_for` | Takes exactly one symbol or a list of changed files. File mode starts from every symbol in every matched file, counts all dependents and tests, and names unmatched paths |
| `codevetra_verify` | Commands are suggestions; the tool never runs them |
| `codevetra_review` | The mode is inferred from mode-specific arguments and defaults to `risk`. In `context`, a missing `diff` compares the live checkout with `baseRef`. `maxCoChangeWarnings` caps, per changed file, the files that usually change with it and are absent from the patch. `minDiffMagnitude` suppresses those warnings for patches with fewer added and removed body lines. Zero disables the warnings or the threshold. `dedupeByName` keeps the strongest of several neighbors with one name. `topN` wins over its alias `limit` |
| `codevetra_compare_to_ref` | Reads both sides from immutable Git blobs with two-dot semantics and no checkout. Line-number-only changes are left out unless `suppressLineRangeOnly` is false. `lowTokens` returns totals and at most 20 file summaries |
| `codevetra_changed_since` | Without `since`, compares content with the indexed generation. With `since` (ISO 8601 or Unix milliseconds), `modified` means a file time after it. Use `compare_to_ref` for branches |
| `codevetra_blame` | `symbol` gives a `git log -L` timeline; two more commits than `limit` are read to anchor the earliest and latest author. `file` with `startLine` gives exact line blame. `perCommitPeers` lists symbols changed in the same issue-tagged commit, or changed paths when there are none |
| `codevetra_trace_to_culprits` | Reads at most 50 frames and blames up to eight at a time. Missing frames are listed |

### Reports and audits

| Tool | Detail |
| --- | --- |
| `codevetra_hotspots` | Keeps sampled betweenness, external dependents, structural pressure, Git churn and recency as separate values |
| `codevetra_biomarkers` | Ranked results start at `warning`. Their degree value counts incoming edge sites; it is not PageRank. `stats` accepts no filters, and `coverage` accepts only `biomarker` |
| `codevetra_dead_code` | `rule` uses no model. `llm` and `auto` judge dynamic reachability from metadata without source secrets; a malformed or failed answer becomes `uncertain`. No result authorizes a deletion |
| `codevetra_deps` | Reads root, npm, Bun, Yarn and pnpm workspace manifests. `unused` also counts scripts, package binaries, providers, allowlists and ambient types as use |
| `codevetra_imports` | `allowStale` returns the pinned generation with state `source_changed` when live lines cannot be verified |
| `codevetra_propose_rename` | Never applies a change. It reports counts before the limits, collisions with the current name, and skipped large files. With `rename` enabled for the decision tier, each text mention has an advisory probability |
| `codevetra_numerical` | Static evidence; it is neither a runtime observation nor a proof. `plan` returns probes and runs nothing |
| `codevetra_status` | `topHotspots` and `topBiomarkers` are rounded down and capped at 30; a value below 1 leaves the list out. `verbose` means five of each plus `summaryBreakdown`, unless those are given |
| `codevetra_host` | `discover` looks for `.codevetra` directories and does not open those projects |

### Stored state, models and administration

| Tool | Detail |
| --- | --- |
| `codevetra_coverage` | Loading a report replaces the earlier snapshot of the same `source` in one step. `structural` works without a report |
| `codevetra_history` | `refresh` reports shallow clones, truncation and very large commits. Symbol queries fall back to file history and say so |
| `codevetra_note` | `delete` accepts the numeric `id` from `add` or `list`, or the `artifactId` UUID. A symbol name must resolve to one symbol |
| `codevetra_role` | `auto` uses the configured classify tier, otherwise the decision tier when `roles` is enabled. Prompts contain metadata only |
| `codevetra_session` | Sessions and macros are stored with the project and survive a restart. Macro arguments replace positional placeholders at any depth |
| `codevetra_summaries` | `save` stores a summary only when the returned structural hash still matches; other items are skipped |
| `codevetra_ask` | `code` answers from an evidence packet that is part of the result and needs `question`, up to 4 KiB. `local_chat` needs `prompt` and reads neither the index nor source. `endpoint` and `model` override the ask tier for one `code` call |

`codevetra_admin` arguments belong to specific actions:

| Argument | Actions and detail |
| --- | --- |
| `path`, `index` | `init`: an absolute directory, created when absent; `index` also publishes the first generation |
| `exclude`, `preserveCurrentExcludes` | `index`, `sync`: extra exclusion globs for this run, or the ones already in use when none are given |
| `baseOnly` | `index`, `sync`: no summaries, classification or model enrichment |
| `singlePublication` | Reports source edits made after a successful publication instead of rebuilding again |
| `clearParseCache`, `clearParseCacheLanguage` | `index`: parse everything again. A language id is validated, and the response says that the whole generation was parsed again |
| `maxFileSize` | `init`, `index`, `sync`, `embed`: bytes, or a `kb` or `mb` suffix, up to `10mb`. Larger files are skipped and counted |
| `summarizeLimit` | `summarize`: omit for the ranked default, `0` for on-demand only, a positive cap, or a negative value for no cap |
| `dryRun`, `confirm` | `biomarkers-refresh` plans unless `dryRun` is false together with `confirm: true`. Other guarded actions need `confirm` as well |
| `maximumCascadeRows` | Graph versions visited by one resumable retention batch |
| `maximumRows`, `maximumSourceBytes` | `scip-export` up to 5,000,000 rows; `scip-import` up to 10,000,000 rows and 256 MiB |
| `apiKeyCommand` | `llm-apply`, remote presets: helper argv, run without a shell on first use. Its output is the key; only the argv is stored. Exclusive with `apiKeyEnv` |
| `command`, `args`, `input`, `promptTemplate`, `responseFormat`, `responsePath` | `cli-bridge` preset: `command` runs without a shell, `args` may contain `{model}` and `{prompt}`, and the template contains one `{system}` and one `{user}` |
| `skipProjectChecks` | `doctor`: checks the executable and native storage only |
| `profile`, `verbose` | `profile` adds phase timings to `index` and `sync`; `verbose` keeps the complete worker metrics of `init`, `index` and `embed` |

## Cursor navigation and symbol references

`codevetra navigate definition --file src/app.ts --line 12 --column 8`
uses the same contract as `codevetra_navigate` with `operation`, `file`, `line`
and `column`. Lines start at one; columns start at zero and count **UTF-8 bytes**,
not UTF-16 code units. CRLF terminators are excluded from columns. A column in
the middle of a multibyte character is invalid. Occurrence byte ranges are
start-inclusive and end-exclusive; a cursor at the end of a token does not
select that token.

Use `navigate references --symbol-id <ID> --limit 50` after resolution, or
pass the same cursor anchor. Results only include references whose resolved
target is that identity. Definitions and usage spans remain separate; coarse
legacy/SCIP anchors retain their precision and represented site count and never
identify a cursor token by containment alone. Ambiguous resolution returns its
candidate definitions without starting a reference query. Whitespace/comments
have no exact occurrence; an enclosing function is never a replacement target.

For Rust, `native-rust-local-call` in an occurrence's `resolution_provenance`
means a local value such as a closure shadows an item with the same name.
The occurrence has no declaration target, so a callers query on that item
omits the local call. For a resolved `Anchor::Symbol(id)` constructor, query
the `Symbol` variant for callers. See [Rust resolution](v2/EXTRACTION.md#resolution)
for Cargo names and trait implementation ownership.

`navigate implementation` follows indexed `implements` and `overrides`
relationships, preserving confidence and provenance. Without those relationships
the result explicitly reports unsupported evidence, not proof that no
implementation exists. Resolution depends on the native or imported SCIP
language evidence; unresolved receivers and overloads remain unresolved or
ambiguous.

Reference pages return at most 100 matches and inspect at most 16,384 retained
records per call. A short or empty page can still have `next`; continue with
`--after '<next>'` and the same anchor. The continuation binds the canonical
project, generation and selector. A changed generation rejects it; restart the
lookup. Results include generation, freshness and explicit truncation. Stale
source yields a `stale` disposition and no cursor results. Ordinary source
retrieval remains available through `files` and `node`.

Exploration diagnostics preserve lexical failures when no semantic channel can
answer. Native capacity, stored-record, candidate-metadata, candidate-ranking
and channel-identity failures have distinct source-free cause codes. Check the
code, stage and generation alongside read-only status/doctor before choosing a
repair; an otherwise healthy store can still reject a particular bounded query.

## Source body allocation

Context, exploration and context review share `sourceDetail` (`--source-detail`):
`adaptive` keeps task-selected bodies and their evidenced call-path ancestors,
`full` attempts every selected body, `focused` requests bounded prefixes, and
`outline` returns indexed identities/signatures. Selection uses resolved IDs;
a shared method name does not promote every implementation. Multiple relevant
symbols in the same file remain eligible. Existing `code`, `summary`, and
`lowTokens` source-suppression behavior still applies.

Each source window reports `representation`: `full`, `focused`, `outline`,
`truncated`, or `unavailable`, its indexed file content hash, and half-open UTF-8
`omitted_ranges`. An outline is metadata, not transformed source presented as a
complete body. Verbatim excerpts now carry exact file-byte bounds as well as
line ranges. A focused prefix does not establish that omitted guards or cleanup
were inspected.

Context admits a 128 KiB source-allocation budget; exploration and context review
admit 512 KiB. A body capture has a separate 256 KiB ceiling (8 KiB for focused
prefixes). Selection and allocation are deterministic and require no model.
Accounting measures serialized allocation JSON, including escaped source,
metadata and outlines; it is distinct from the enclosing evidence packet and
MCP text/structured envelope. Protocol and owner output limits remain enforced.
If a required body cannot fit, `incompletePriority` names its identity and
`requiredBodiesComplete` is false. No review should interpret an omitted body as safe.
Review source is labeled as the indexed live generation or the verified patch
base; a supplied patch's post-image is not mislabeled as indexed source.

Expand a body with `codevetra node --symbol-id <ID> --detail full --max-bytes
262144`; use `files --format read --file <path> --line-offset <offset>
--line-limit 500` for subsequent line windows. The allocation's completeness
concerns its selected source bodies; graph/review truncation and unresolved
relationships remain separate limitations.

Optional exploration navigation consumes at most 20 native source windows and
16 KiB of serialized seed evidence. Larger allocations remain in the native
response; active navigation reports omitted seeds as `nativeSourcesTruncated`.

### Explicit source reuse and byte recovery

`context`, `explore`, context `review`, `node`, and `files` accept an optional
`sourceReuse` mode. Ordinary calls retain their normal source behavior. Opted-in
calls use JSON and account for the complete serialized MCP `ToolResult`, including
both text and structured content; the transport envelope remains separately
bounded. Source-allocation accounting describes allocation before this projection.

1. Request `sourceReuse: "offer"` to receive source plus `sourceHandle` identifiers.
2. On another call, pass `sourceReuse: "reuse"` and `knownSources: ["<handle>"]`
   only for exact source text the current client still holds. Unchanged exact
   ranges may become explicit `sourceReference` objects. New or overlapping but
   unequal ranges are returned normally. Small excerpts remain inline when the
   reference would cost more bytes.
3. After context compaction, reconnect, or transfer to another agent, request
   `sourceReuse: "full"` or `"reset"`, without relying on old acknowledgements.
   Both ignore acknowledgements and emit requested source within normal bounds.
4. Recover an individual handle using
   `files {"format":"read","sourceHandle":"<handle>"}`. Recovery revalidates
   canonical project, generation, content hash, exact half-open UTF-8 byte range,
   and text digest. Expired handles can be renewed through this full read only
   while those identities still match. Changed or evicted generations require a
   current `files` read by path; old coordinates are never silently moved.

Handles are bounded source identifiers, not authorization credentials. The same
project access checks apply to recovery. A call accepts/offers at most 64 handles,
with 8 KiB per handle and a 30-minute acknowledgement lifetime. The daemon retains
**zero consumption history**: two clients cannot suppress each other's source,
failed/capped responses cannot mark source as delivered, and project notes and
sessions do not store this transient state. Only fresh, exact excerpts surviving
final line/byte projection receive handles. Approximate live source, outlines,
and unavailable source do not.

`newSourceBytes` and `reusedSourceBytes` count eligible excerpt UTF-8 bytes;
`emittedResultBytes` counts actual JSON bytes including handles and reference
metadata. `totalResponseBytesSaved`/`Added` compare against the original result
(including its original rendering), so reduced source duplication and reduced
whole-response size remain separate. The opted-in result ceiling is 1.5 MiB;
exceeding it returns an explicit error and retains no history. Reduce symbols or
window size and retry. A source reference asserts client possession, never that
an omitted implementation was inspected or found safe.

For precise recovery of an omitted body or a very long single line:

```sh
codevetra files --format read --file src/example.ts --byte-offset 0 --byte-limit 65536
```

Continue from `excerpt.endByte`. Byte windows are at most 256 KiB and are mutually
exclusive with line windows. The starting offset must be a UTF-8 boundary; the
end rounds down to a boundary. These are current indexed file bytes, not patch
post-image coordinates. CLI equivalents are `--source-reuse`, `--known-sources`,
and `--source-handle`.

### Possible static execution paths

`codevetra_navigate {"operation":"trace","symbolId":"<exact-id>"}` (CLI:
`codevetra navigate trace --symbol-id <id>`) returns a bounded source-backed
trace for JavaScript, JSX, TypeScript and TSX callable bodies. Resolve the entry
identity with `find`/`node` first. `focusSymbolId` marks an exact changed/target
identity without removing surrounding guards, error paths or cleanup.

The result is **possible static execution paths**, never an observed execution
or proof of branch feasibility. `functions` is a definition table, not one linear
journey. Each function's ordered `syntax.steps` has local `id`/`parent` links,
exact half-open UTF-8 byte spans, one-based lines, a bounded verbatim preview and
an explicit preview-truncation flag. These links preserve nested guards, cases,
loops, catch paths and finally cleanup. Source order does not establish expression
evaluation order, loop iteration counts, or ordering between concurrent tasks.
Return/throw/break/continue remain explicit abrupt exits; statements later in the
source are not assertions that execution reaches them.

`calls` attaches exact indexed occurrence evidence, including resolver confidence
and provenance. A unique exact target can link to another entry in `functions`;
`expanded` says whether that source is present. Repeated definitions and recursion
stop at explicit table links instead of unrolling indefinitely. Unresolved,
ambiguous, coarse and truncated occurrence scans never select an arbitrary target.
An awaited call is labeled separately. Callback declarations are deferred and
not executed inline by this trace. Scheduler bindings, callback invocation order,
dynamic dispatch and unsupported constructs remain unknown.

The initial slice covers conditionals, switch cases (with possible fallthrough),
loops, abrupt exits, await and try/catch/finally. Other languages return explicit
unsupported coverage. Limits are 512 syntax steps total, 16 definitions, call
depth 4, syntax depth 24, 64 resolved call sites per definition, 256 KiB source per
body, and 16–512 KiB serialized report JSON. Defaults are 128 steps, call depth 2,
and 128 KiB. Step/depth/byte limits return explicit partial evidence. Cancellation
uses the request's native-worker cancellation and reaping boundary. A changed
source manifest returns no trace; a publication race fails instead of mixing
generations. Review/context clients can use the same structured report and concise
text summary for a selected changed function; graph depth is never substituted
for statement order.

### Application boundaries and navigation

Graph callers/callees/path/impact and affected-test selection include `http_request`,
`queue_dispatch`, `event_dispatch`, and `navigates` relations by default. An explicit
`edgeKind: "calls"` still requests only call relations. Boundary resource nodes retain
channel, operation, adapter, scope, destination, and generation-owned resolution state.
The path is owner → source site → registration → handler. Named callback bindings may
use an ordinary call edge on the final hop; edge provenance distinguishes that binding
from the inferred boundary. Coordinates are original UTF-8 byte ranges and one-based
lines, including route registration and navigation sites. These are possible static
relationships, not observed execution, delivery guarantees, path feasibility, or test
coverage. A reverse impact query finds evidenced sources and their callers.

| Adapter | Supported evidence | Explicit limits and unsupported forms |
| --- | --- | --- |
| `next-app-v1` HTTP | Client-module literal `fetch` methods; imported Axios constant client created with exact `baseURL: '/'`; exported App Router HTTP handlers | Same application only; per-call Axios configuration, server-relative requests, arbitrary bases, rewrites and Next configuration abstain |
| `next-app-v1` navigation | Imported Link, anchor href, imported router push/replace and redirects; default App Router page declarations; route groups and simple `[parameter]` segments | Catch-all/parallel routes, unknown configuration, computed/external paths and ambiguous routes do not resolve |
| `react-router-jsx-v1` | Imported BrowserRouter/Routes/Route, Link/NavLink/Navigate, locally bound useNavigate; nested literal paths, literal basename, simple parameters; imported `lazy(() => import('./Screen'))` to an executable default export | Explicit JSX router instance; source must be inside that router or a uniquely registered local function component. Multiple scopes, data routers, cross-file source-component propagation, relative navigation, optional/splat/named routes, spreads and dynamic attributes abstain |
| `node-events-v1` | Imported EventEmitter constant instance, literal emit/on/once/addListener and exact callback binding | Same receiver instance and lexical scope; reassignment, aliases, cross-file identity and dynamic names unproved |
| `bull-instance-v1` | Imported Bull constant Queue instance, named add/process jobs | Both instance and job name must match; BullMQ and separate Redis-backed instances are not inferred |
| `set-observer-v1` | Native constant Set, add(callback), narrow forEach callback invocation | No custom observer abstractions, alias propagation or arbitrary iteration inference |

`boundaryCoverage` accompanies graph/context/explore/review/affected cursor packets.
Resolution states distinguish unknown identity, external destinations, absent supported
registrations, ambiguous registrations, routing configuration and fan-out limits.
Publication derives sites and edges together; editing either endpoint re-derives them.
There are at most 512 optional sites per file, 256 receiver bindings, 64 JSX routers,
8 event subscribers and 64 parameterized route patterns per application/method group.
Overflow abstains or reports the existing optional-facts omission diagnostic; empty
results never imply complete runtime coverage. Vue/Nuxt, SvelteKit, Angular, Expo and
TanStack navigation joins remain unsupported; their existing route facts are separate
from a proven navigation connection. Adapter extensions must supply scoped registration,
source evidence, matching semantics and independent negative fixtures.

For example, use `codevetra_graph` with `start: "Checkout"`, `direction: "callees"`
and `depth: 6`, or reverse `direction: "impact"` from a handler or screen. Path queries
retain intermediate source/registration nodes, confidence and provenance. Review and
context evidence retains boundary metadata on admitted nodes; normal budgets still
apply. Expand an omitted path explicitly rather than interpreting omission as absence.
Static traces attach exact boundary sites to each selected body without placing the
subscriber/worker in the caller's execution order. Syntax cancellation retains a
partial prefix. Agent-level cancellation retains completed definitions with `partial`
set and `fresh` false because the final generation check was not completed. Transport
cancellation returns the protocol's cancelled request after native work is reaped;
clients must not interpret either outcome as a complete trace.

### Context diagnostics and affected command suggestions

Normal JSON and Markdown context responses with `explain: false` keep the full
selected evidence and source allocation, including omitted source ranges. The
`packet.retrieval` summary retains mode, execution, semantic readiness, reranker,
fallback, generation and truncation. It reports `candidateCount` and
`omittedCandidates` instead of repeating `items`; selected evidence carries
`channels` and `rerankScore`. Use `explain: true` for complete candidate records.
`maxNodes` bounds selected evidence and source windows, independently of the
wider internal retrieval window. Omitted diagnostics do not mean no candidates
were retrieved.

Implementation questions that also request regression tests prefer production
definitions. Test-selection and explicit fixture, parameter, field or enum-member
queries retain neutral ordering; exact-identifier lookup remains unchanged.
Plain BM25 searches apply the preference over a bounded 100-candidate window
before limiting the result. Hybrid fusion keeps raw lexical channel ranks and
applies its preference after channel fusion; this is not a semantic-model change.

`codevetra_affected` accepts omitted or false `includeCommands` in symbol mode.
`includeCommands: true`, `files` and `filter` require files mode without `symbolId`;
invalid combinations identify the field and correction without echoing values.
