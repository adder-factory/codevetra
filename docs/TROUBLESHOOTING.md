# Troubleshooting CodeVetra v4

[Documentation home](README.md) · [CLI reference](CLI-REFERENCE.md) ·
[Native storage](STORAGE-BACKENDS.md)

These commands describe the RocksDB backend of v4. Earlier v2 binaries
use PostgreSQL. Install v4 and rebuild the graph from source before using
the native commands below.

## Fast diagnosis

Use the same absolute executable and checkout as the failing host:

```sh
/absolute/path/to/codevetra --version
/absolute/path/to/codevetra doctor /absolute/path/to/project --json
/absolute/path/to/codevetra status /absolute/path/to/project --json
/absolute/path/to/codevetra db usage --project-path /absolute/path/to/project --format json
```

Capability readiness, a published graph, current source, model readiness, and
the host's loaded MCP process are independent checks. Retain the reported
failure, generation, freshness, truncation, and cleanup fields.

| Symptom | Action |
| --- | --- |
| `find` rejects a search selector | Use `--by name --mode fuzzy` for approximate names or `--by bm25` for lexical queries. See `codevetra find --help` for valid combinations. |
| The CLI rejects a second project path | Pass the root once, either as a positional where supported or with `--project-path`. Use `--overlay-path` for a linked worktree. |
| Completion misses values after an upgrade | Reload the [completion script](CLI-REFERENCE.md#command-help-and-shell-setup) from the same executable on your PATH. |
| `db start`, SQL, or managed-port options are unknown | Use the native CLI built from this checkout; server/container/SQL commands are retired |
| Native primary is occupied | On Unix CLI routes to the same-user project owner; otherwise wait for that process to close. Windows currently supports one process per project |
| A command exits with status 3 and says the project is not initialized | Run it in an indexed project, or ask the owner of the checkout and run `codevetra admin init -i` in its root. In a linked Git worktree, index the main checkout. Queries and maintenance commands such as `embed` and `db prune` create nothing. See [exit statuses](CLI-REFERENCE.md#exit-and-error-behavior) for scripts |
| A linked worktree refuses a command | It uses the main checkout's index read-only. Run `index`, `embed`, `watch` and other changes in the main checkout |
| `worktreeOverlay.state` is `scope_only` | The worktree changes more than one request reads, or Git was too slow. Read files marked `changed` in the worktree, or give a long-lived worktree its own index with `codevetra index` |
| `worktreeOverlay.differencesComplete` is `false` | Other files can differ from the index too. For `indexed_commit_unknown`, run `codevetra index` in the main checkout once. For `changes_not_listed`, repeat the query or read the worktree |
| `Index generation changed` in a worktree query | A new index was published during the call. Repeat it |
| Status is stale | Run a bounded index or inspect the owning MCP server's `autoSync` failure and retry counters |
| `lease_busy` | Another native writer is admitted; wait or cancel that exact job |
| Cancelled job remains `cancelling` | Actual native/source work is still draining; the owner retains admission |
| Owner changed during job polling | The previous job outcome is unverified; inspect current status with the new owner before starting new work |
| Missing `CURRENT` or no published generation | Run the explicit native migration or first index |
| `operation_deadline` or byte/row budget reached | Inspect the specific bound and reduce the requested work; never remove all bounds |
| `written by a newer CodeVetra` or `violates its revision contract` | See [rollback](#an-older-executable-cannot-open-a-project-after-a-rollback). Do not delete the store |
| Native ownership or format check fails | Preserve `.codevetra`; use the matching binary and inspect the safe error. Do not remove locks or edit RocksDB files |
| A tool call returns `unknown_tool` | The message says whether the server's `--profile` or its options leave that tool out, and which profiles have it. Since v4.0.17 `coding`, `review` and `read-only` list fewer tools; choose a [profile](MCP-USAGE.md#profiles) that has it, such as `core`, and add `--no-write-tools` if it must not change anything |
| A read-only server says the owner closed without a frame | The project's owner runs an older version that cannot promise to store nothing, so the call is refused. Update CodeVetra and restart the process that owns the project |
| A batch gets `server_busy` | The client has 32 batches whose answers it has not read; read them first. See [JSON-RPC batches](MCP-USAGE.md#json-rpc-batches) |
| A strict MCP client reports an unsupported protocol version | Error `-32022` lists the supported revisions, newest first; see [protocol revisions](MCP-USAGE.md#protocol-revisions) |
| `mcp-budget --check` exits with status 1 | The `OVER LIMIT` line names each value and its limit. Shorten descriptions or move detail to the docs; see [startup payload limits](PERF-TUNING.md#mcp-startup-payload-limits) |
| Vectors are unavailable | Configure the intended model and run an explicit embedding sweep; structural retrieval remains useful |

## Doctor works in a shell but MCP cannot connect

An already-attached host may still run an older executable. Verify the exact
absolute command in its project registration. Install the chosen local native
binary's registration, restart that host, then prove a fresh MCP status and
real query. A successful CLI call alone does not prove an attached host loaded
this source cutover.

```sh
/absolute/path/to/codevetra install --yes --target codex --location local \
  --project-path /absolute/path/to/project
```

Native projects do not use database URLs or managed ports. Old environment
variables cannot select the PostgreSQL backend because that runtime is removed.
Install v4 with the release installer before migrating a v2 project. The
`upgrade --apply` command then reconciles native state and recognized host pins.

## Index is stale

Compare status with the actual source. A complete manifest includes supported
source and source-admission policy; edits to either make a previous generation
stale. A new extractor contract can also require a new publication on unchanged
source. Run `codevetra index <project>` and require `live_source: matched`,
then a fresh status and generation-scoped query.

A serving MCP owner watches edits and periodically reconciles missed events.
Inspect `autoSync.active`, events, attempts, publications, errors, retry time,
and `autoSyncSuspension`. Check `project.fresh` before trusting any generation.
Five [generation capacity failures](#native-generation-reaches-its-capacity-bound)
or five persistent failures with the same code across revisions pause fast
retries. For the latter, look for `autoSync.repeatedFailureRetrySuppressed`
and the repeated code in `recentFailures`. Both guards retry after 1 hour,
then 6 hours, then every 24 hours. A failed freshness check leaves the guard
in place. Checks continue, so a successful explicit index can clear the
warning on the next fresh observation.

Five persistent failures with a mix of codes can also stop retries for a single
unchanged revision. If `nextRetryAt` is null and no attempt is running,
correct the reported condition and run `codevetra index .`. A new source
revision also permits an attempt in this case. `--no-auto-sync` disables
the watcher. `--no-startup-sync` disables startup reconciliation.

## Is a watcher running?

Read `watcherService` in `codevetra status --json`. A running watcher can
be waiting for a retry. Check `autoSync.nextRetryAt` separately.

| Registration | What to check |
| --- | --- |
| `installed` | CodeVetra found its saved launchd or systemd user unit. If `running` is false, the watcher can be parked. Use `codevetra service start --project-path .` to resume it. |
| `unmanaged` | The owner is watching without a CodeVetra registration. Check its `pid` and the process or service that started it. This includes external systemd units and MCP session watchers. |
| `absent` | No saved registration and no live watcher. A lock file can remain after exit. Leave it in place. An owner with `--no-auto-sync` can still answer queries. |
| `legacy` or `removing` | Inspect the older or partially removed registration with `codevetra service status` before changing it. |
| `unavailable` or `unsupported` | Inspection failed or the platform lacks managed registration. A null `running` means activity is unknown. |

Use `service status` to distinguish the service manager's top-level `running`
from `watcherService.running` and socket availability (`ownerAvailable`).
An older or unresponsive owner may provide no watcher evidence.

## Upgrade reports `watcher_pending`

If a managed watcher closes its socket during a restart, upgrade keeps checking
the replacement within the original five-second wait. If verification is still
pending, run `codevetra service status --project-path . --format json`.
Once the watcher is serving or parked, rerun
[`codevetra upgrade --apply --project-path .`](CLI-REFERENCE.md#upgrade).
Leave the socket and storage lock files in place.

## A watcher reports `status_failed` while the index is fresh

Check `autoSync.recentFailures` in `codevetra status --json`. A watcher
can fail before an index attempt if it reads a partially written file.
A later check can find the complete published bytes again. Discovery uses
live files, skips missing tracked entries and reapplies ignore rules.
A dirty Git checkout alone does not indicate a scan failure.

For `status_failed` and `parse_source_read_failed`, inspect `stage`,
`errorClass` and `path`. Check encoding for persistent `invalid_snapshot`,
access for `file_unavailable`, and owner load for `storage_timeout`.
For `file_missing`, check whether a writer is replacing the file. If possible,
publish complete files by atomic rename. Check `retrySucceeded` and
`autoSync.transientReadFailures` before intervening. Each failure emits one
JSON warning with the outcome known at that point. Later recovery appears
in status. A successful retry after 60 seconds leaves the interrupted reads
in `errors`. Check for a persistent file or encoding problem. Paths are
project-relative and can be null for a project-wide error.
For `verify_source`, `recoveredSourceChanges` counts changes that settled on
retry. Check the error class for a failed verification read, which can have
a different cause even with the same retry code.

## Biomarkers show stale findings

Check `reason`, the two generation IDs and `changedFilesTruncated`. When
`reason` is `inputs_changed`, the files can be unchanged while vectors,
coverage or other detector inputs have changed. Wait for an active embedding
sweep to finish. For `generation_changed`, an incomplete path list can
indicate pruning of old paths or a gap after a rollback. Refresh with
`codevetra admin biomarkers-refresh --no-dry-run --confirm` before acting
on current code. Automatic refresh defaults off. If enabled, check
`featureReadiness.biomarkerAutoRefresh`, `autoSync.biomarkerRefreshFailures`
and `autoSync.biomarkerRefreshCancellations`. Check `lastBiomarkerErrorClass`
and the `biomarker_failure` warning for storage or admission issues.
`biomarkerRefreshAlreadyRunning` or a manual `refreshOutcome: alreadyRunning`
means another computation has the per-project slot. Check status again
after that run finishes. A manual refresh waits for watcher catch-up. If
it times out, inspect `nextEmbeddingAt` and `lastEmbeddingErrorClass`,
resolve any provider failure and retry after the sweep. A changed input triggers one retry under the
original deadline. If inputs change again, wait for catch-up to settle
and refresh. A new publication cancels work for the earlier generation.
During continuous edits, a manual refresh after
writes settle can complete the analysis. Detector failures leave the published
graph and last complete findings intact.

## Index reports `lease_busy` or `index_cleanup_failed`

`lease_busy` is the retained public category for another admitted native writer.
Readers continue against the complete current revision. Cancel only the exact
admin job you intended, or wait for it to finish. CLI job polling is fenced to
the owner instance, so a restarted owner cannot receive an old cancellation for
a reused numeric job ID.

The first index SIGINT/SIGTERM requests cooperative cancellation. A second one
ends the process immediately. A pending native call keeps its task and writer
admission until actual completion. The WAL and atomic current-revision pointer
preserve a complete graph after crash/reopen. A commit that already completed
is reported independently of post-publication freshness and maintenance.

`cleanup_failure` or MCP `cleanupFailure` describes a secondary cleanup failure
and never replaces the original failure. A timeout is unverified cleanup, not
proof that work stopped. Preserve those diagnostics before retrying.

## An older executable cannot open a project after a rollback

Two messages can appear when a newer CodeVetra has already indexed the project:

| Message | Meaning |
| --- | --- |
| `written by a newer CodeVetra (contract V<n>)`, code `schema_version_ahead` | This executable recognized the newer generation contract and changed nothing in the store |
| `RocksDB stored value violates its revision contract` | v4.0.16 and earlier print this for a contract they do not know, such as V40. They print the same text for a damaged store, so it does not prove that the store is intact |

1. Run `codevetra doctor .` and `codevetra status .` with the newer executable. If
   both can read the project, the store is usable. The simplest fix is to keep the
   newer executable.
2. To stay on the older executable, stop the project owner and move the whole
   `.codevetra` directory to another place. Do not delete it: it holds notes,
   sessions, summaries and embeddings that a rebuild does not restore.
3. Restore the copy of `.codevetra` that you made before the upgrade. Without a
   copy, run `codevetra index .` with the older executable to rebuild the graph
   from source. Copy `.codevetra/config.json` back first if the project has one.

If the newer executable cannot read the project either, keep the moved directory
for diagnosis and use step 3.

See [engine updates and rollback](STORAGE-BACKENDS.md#engine-updates-and-rollback).

## Source scan reports `owner_busy`

The scan ran out of time waiting for its owner's source scan slot.
For a forwarded call this can happen just before the caller's timeout
because the owner [reserves up to 25 ms for the reply](PERF-TUNING.md#owner-memory).
The MCP error is retryable. Wait one second, then retry the scan.
Use `pathFilter` or `language` to narrow it. Exact and BM25 lookups,
`node`, `graph`, `files`, `context` and `status` bypass scan admission.
Check `autoSync.heavyReadLimit` on an active watcher. Index jobs wait
separately for a host slot and consume no failure attempts while queued.

## Memory peak or OOM kill

Run `codevetra watch --managed-log` or use the managed service. Match the
OS exit time to `atUnixMillis` in `.codevetra/logs/watch.log` and
`watch.log.1`. Group records by `operationId` within one watcher run.
An `owner_read` identifies a scan. For `auto_sync` or `explicit_index`,
look for the last `stage` before termination. `waiting` means another
job had priority. `preparation` and pipeline stages identify admitted work.
A missing final sample does not rule out an OOM. Check
`watcherService.logUnavailableReason` if logs are missing.

On an 8 GB host start with [both concurrency settings](PERF-TUNING.md#owner-memory)
at 1 and `CODEVETRA_ROCKSDB_MEMORY_MIB=64`. Park idle watchers and check model
memory. For host admission errors, verify that each process can create and
lock private files under
`~/.codevetra/index-slots`. Never delete live lock files. If one publication
alone exhausts memory, review the admitted sources and generation budget.
After restart, check `codevetra_status`. A surviving session can make fresh
calls. Discard old job and task IDs, cursor and source tokens on `ownerChanged`.
A previous job's outcome is unverified. Check [rollback guidance](MCP-USAGE.md)
if the replacement owner is 4.0.16.

### RocksDB memory pressure

Check `autoSync.rocksdbMemoryMiB` in `codevetra status --format json`
or `codevetra_status`. It reports only the serving process's soft block-cache
target. A warning about `CODEVETRA_ROCKSDB_MEMORY_MIB` means the owner used
64 MiB. Set a whole number from 8 through 4096 without a unit suffix, or
remove the override. Restart that owner and check status again.

A full cache evicts blocks. Pinned blocks can take the cache above its target.
Memtables consume additional RAM outside the cache. Each database's
write-buffer manager targets half the configured cache size, up to 32 MiB
(384 MiB across twelve projects at defaults). A batch can exceed that target.
Compare `databaseStorage.native.memtableBytes`
across projects and check the [owner RSS records](PERF-TUNING.md#owner-memory).
Smaller caches can increase disk reads. Separate watcher processes each have
their own cache. For a managed watcher that should stay parked, use
`codevetra service disable --project-path .`.

A writer can wait while its own database flushes or compacts. This wait does
not count as a generation capacity failure. For persistent storage errors
check available disk space, permissions, pending compaction bytes and owner
logs. Preserve the WAL and lock files. Library callers seeing
`process_memory_policy` must set the same cache capacity on concurrent opens.

## Native storage keeps growing

Start with `db usage`. Compare allocated database/SST/WAL bytes, live logical
payload, pending compaction bytes, cache use, and retained revisions. Repeated
unchanged indexing should reuse the existing revision. Changed publications
write changed records under a new atomic revision pointer.

Automatic bounded collection retains the current and protected reader
snapshots and two superseded revisions. Auxiliary data uses cursor-based
collection and a grace interval. Explicit bounded pruning can advance eligible
work; inspect the report before requesting another batch. Old SST files are
reclaimed by RocksDB compaction after obsolete versions and snapshots permit
it. No command deletes PostgreSQL volumes or legacy data as a side effect.

There is currently no online native backup/restore or user-triggered compaction
CLI. Close the project owner before a complete directory copy. Do not copy an
actively changing directory and call it a verified backup.

## Native generation reaches its capacity bound

After five capacity failures, `autoSync.capacityRetrySuppressed` means fast
retries have paused. The watcher tries once after 1 hour, then after 6 hours,
then every 24 hours while it stays active. `autoSyncSuspension` gives the
reason, start time and next retry in Unix milliseconds. The last complete
generation stays readable and may be stale.

1. In `codevetra status --json`, check the latest `autoSync.recentFailures`
   and `project.snapshot.last_failed_generation`. For a measured rejection,
   compare `capacity.neededBytes` with `capacity.limitBytes` at that stage.
   The count includes the first rejected charge. More work may remain.
   A parse location names the file that crossed the limit, which can be small.
2. Review `capacity.largestSources` for languages with many admitted files or
   bytes. Generated JSON caches can add many file records even when they
   contribute few symbols. JSON admission is unchanged. If the cache can be
   omitted, put a pattern such as `generated/cache/*.json` in the project's
   `.codevetraignore`, set `"exclude": ["generated/cache/**"]` in
   `.codevetra/config.json`, or run
   `codevetra index . --exclude 'generated/cache/**'`. Keep authored JSON.
3. Changing effective source settings, editing `.codevetraignore` or legacy
   `.cartographignore`, or adding, removing or renaming an admitted file
   lets the watcher retry immediately.
   Edits to file contents and saves of identical settings keep the slow
   schedule. These rules also apply to repeated errors across revisions.
   A new watcher starts with fresh counters and can suspend again. When the mirror
   has settled, run `codevetra index .` for immediate verification, repeating
   any run-scoped `--exclude` patterns you want to retain. Confirm
   `project.fresh` and a real query. The saved failure can remain visible
   with `superseded: true`.

Check host headroom before changing `maxGenerationBytes`. Independent
publication, queue and worker bounds still apply. See the
[retry schedule](PERF-TUNING.md#persistent-autosync-and-longer-workloads).

## A query reports a native limit

In CodeVetra v4, read the named resource in CLI or MCP error text. The shared MCP
`native_limit_exceeded` diagnostic also supplies `cause`, `retryable` and
`nextAction`. A context request can instead report `context_retrieval_failed`
with the resource in the message.

- For `lexical_query_terms`, use 1 to 32 distinct terms. Whole identifiers
  and their split parts count, so `user_id` contributes three terms.
- For `read_bytes`, `read_rows` or `lexical_workspace_bytes` during search,
  use fewer or rarer terms or try exact name lookup. Lowering the result
  count alone cannot avoid reading matching postings. See
  [retrieval limits](PERF-TUNING.md#current-retrieval-limits).
- For a graph read, reduce the number of roots or traversal depth.
  A required whole-project inventory still reads the entire inventory
  when you filter the displayed rows.
- For `finding_computation`, wait for the active computation to finish
  and retry. Changing query terms has no effect on that lock.

## A single symbol is missing or ambiguous

In CodeVetra v4, use exact case and the intended declaration kind, for example
`codevetra node gate --kind function`. Changed paths only break ties after
kind and case. If ambiguity remains, inspect a listed candidate with
`codevetra node --symbol-id <ID>` or `codevetra_node` with `symbolId`.
`truncated` means that labels were shortened or candidates omitted.
For a missing name verify the generation and spelling. A single missing
name exits with status 1 on the CLI. A batch lists missing names under
`unresolved`.

## Semantic search is skipped

Read the model-scoped readiness and reason. Exact model identity, dimensions,
current document content, and embeddings must agree. Configure the desired
embedding endpoint/model and run `embed`, then check `embedding-status`.
This native implementation computes cosine similarity through a bounded exact
scan; it does not provide pgvector/HNSW acceleration. A missing model is an
explicit unavailable state, not a silent substitute model.

## SCIP import reports `overlayRollbackFailure`

**What it means:** `overlayRollbackFailure` (`code: scip_overlay_rollback_failed`)
in the admin job status means `scip-import` could not restore the previous
overlay after its forced index failed or was cancelled. Nothing retries the
restore, so the requested artifact may still be installed and the next index,
including an automatic sync, would use it.

**What to do:**

1. Handle the job's `failure`, or its `cancelled` status, and any
   `cleanupFailure` as described above; they still describe the forced index.
2. Fix the directory or path, for example because `.codevetra/scip/` is not
   writable or `overlay.scip` is no longer a regular file.
3. Restore the overlay you want, delete `.codevetra/scip/overlay.scip` to
   return to native extraction, or run `scip-import` again.

<details>
<summary>Details: how the overlay is installed and rolled back</summary>

`scip-import` installs the requested artifact at `.codevetra/scip/overlay.scip`
before its forced index. When that index fails or is cancelled, the import puts
the previous overlay back, or removes the new one if there was none.
`overlayRollbackFailure` means that restore failed too.

</details>

## Index fails during the parse stage

**What it means:** File-local parse failures name one escaped normalized
project-relative input and a fixed reason. The prior generation remains
queryable throughout.

**What to do:**

1. For automation, request structured stderr (the text form is concise):

   ```sh
   codevetra index /absolute/path/to/project --format json
   ```

2. For `source_changed_during_parse`, let rapid writes settle and retry.
3. A stable repeated reason points to the named source/extractor boundary; fix
   or deliberately ignore that input, then rerun the ordinary index.

| `file_failure.reason` | `error.code` | Meaning |
| --- | --- | --- |
| `source_changed_during_parse` | `parse_source_changed` | The named file no longer matches the exact manifest entry read at the start of that attempt. |
| `extraction_grammar_unavailable` | `parse_grammar_unavailable` | The statically linked parser grammar was unavailable. |
| `extraction_parser_stopped` | `parse_parser_stopped` | The parser stopped before producing a syntax tree. |
| `extraction_invalid_span` | `parse_invalid_span` | The parser produced a source span outside the durable contract. |
| `extraction_output_limit_exceeded` | `parse_extraction_output_limit_exceeded` | The extracted file facts exceeded the configured output limit. |

<details>
<summary>Details: structured failure fields</summary>

The nonzero result contains `error.code`, `error.stage`, and an
`error.file_failure` object with `path`, `reason`, and a credential-safe
`description`. The path is relative to the project; absolute roots, source
text, literals, database URLs, and raw parser/driver messages remain omitted.
MCP admin status exposes the same evidence as `fileFailure`.

</details>

## A deeply nested file degrades extraction

**What it means:** Grammar-backed extraction defaults to `maxAstDepth: 256`.
Exceeding the bound is recoverable: the report names up to 32 exact normalized
degraded paths, reports how many additional paths were truncated, retains each
affected file as partial, and continues the rest of the generation.

**What to do:**

1. Prefer ignore rules or project `exclude` globs for generated/build output.
2. Configure a value from 64 through 1024 only when authored source
   legitimately needs it:

   ```json
   {
     "maxAstDepth": 512
   }
   ```

A larger global bound should not be used to hide an unexpected generated-source
tree.

## Source excerpt is omitted

**What it means:** `codevetra node/show` returns source only when the complete
live manifest still matches the generation owning the symbol's line range. On
stale or racing source, metadata remains but the excerpt is omitted rather than
slicing the wrong bytes.

**What to do:** Re-index and retry.

## Native stage reports `progress_stalled`

The native build stops a stage after ten minutes without genuine progress
and reports `<stage>_progress_stalled`. Progress is a stage entry, a completed
item or its bytes, or a completed unit of work inside a long item, such as one
source file whose references were resolved; a liveness probe does not count.
A stage that keeps progressing is bounded by its own stage and item deadlines
and the index operation budget instead. Inspect the named stage, progress
counters, finite queue/memory/byte budgets, and host resource pressure before
retrying. A running admin job reports stages, completed items/bytes, work
units, elapsed and idle time, and cancellation state without exposing source
text.

An item or stage `*_deadline_exceeded` means its finite execution horizon
elapsed. A storage bound that expires inside a stage is reported for the stage
the attempt had reached; before the native pipeline starts that is `discover`.
A progress heartbeat proves liveness, not completed work. A cancelling
or wedged native operation remains owned until its actual tasks finish; writer
admission is not released merely because a grace or shutdown timer expired.
The previous complete graph remains readable while an unpublished attempt
reconciles. Inspect independent cleanup diagnostics before another attempt.

## Index reports `index_deadline_exceeded`

**What it means:** One index request has a whole-operation deadline of two
hours. It covers the source scan, every native stage, graph preparation,
publication and source verification; each storage call inside it keeps its own
five-minute bound. The attempt ran out of that budget; the recorded failure's
`stage` names where it was running when it did. No item or stage horizon of that
stage elapsed, so this is not `<stage>_deadline_exceeded`. The previous complete
generation remains current. An admin job, a project owner or another caller with
a shorter deadline of its own bounds the request by that deadline instead.

**What to do:** Run the index again. Files parsed before the deadline are kept
in the parse cache, so a repeated full rebuild spends less time in the parse
stage. If it keeps failing, exclude machine-generated, vendored or build output
through `.codevetraignore` or `--exclude`.

## An LLM credential is missing from doctor's shell

**What it means:** `doctor` reads the project configuration in its own shell,
but the MCP server reads a tier's `apiKeyEnv` variable from its own
environment. A variable that is unset in doctor's shell is reported as
`llm-<tier>-credential`.

**What to do:**

1. Confirm that the MCP server's own environment supplies the named variable;
   doctor's shell can differ from it.
2. To supply the key to the server without a plaintext secret in a host
   configuration and without wrapping `codevetra serve` in a secret-manager
   launcher, configure a [credential command](CONFIGURATION.md#credential-sources):

   ```sh
   codevetra llm setup . --preset jev \
     --api-key-command /path/to/secret-helper --api-key-arg get --api-key-arg typesafe-api-key
   ```

| Check | Severity |
| --- | --- |
| `llm-<tier>-credential` for an optional tier (decision/Jev, summarize, local, ask, classify, reranker) | Warning; never makes doctor or onboarding unready. The message names the configured variable. |
| `llm-<tier>-credential` for the required embedding tier | Failure. |
| Invalid tier, for example `llm-decision-config` for an unversioned Jev model (such as `jev-latest`), another endpoint or an excessive timeout | Failure. Any exact release `jev-X.Y.Z` is valid; the message says why another name is not. |

<details>
<summary>Details: how the credential command runs</summary>

`doctor` and `llm smoke` then run that command, bounded and without a shell,
and report only whether it produced a credential, naming the program and exit
status on failure. The server runs the same command on the tier's first use. If
it fails there, Jev reports `providerError: "credential_unavailable"` and
explore keeps native retrieval. The server tries the command again 30 seconds
later, without a host restart.

`providerError: "model_mismatch"` means the endpoint answered with another Jev
release than the configured one. `codevetra llm smoke` names both. Configure the
release you want with `codevetra llm setup . --preset jev --model jev-X.Y.Z`.

</details>

## Git review is unavailable

**What it means:** Review requires a Git worktree and a valid non-option
revision. Git execution is shell-free, output-bounded, deadline-bounded, and
noninteractive. A missing/invalid ref, unavailable Git, output limit, and
timeout are distinct redacted failures.

**What to do:** Confirm the ref exists locally and the project root is a
repository.

## Release archive or install checksum fails

**What it means:** The downloaded archive does not match the published
`SHA256SUMS` entry.

**What to do:** Do not bypass a mismatch.

1. Download `SHA256SUMS` and the archive from the same immutable release.
2. Verify the tag/version/asset name.
3. Retry the download.

Release archives should contain only the native binary and allowlisted notices/
documentation—never PostgreSQL, ParadeDB, pgvector, SQLite, or credentials.
