---
name: codevetra
description: Explore a codebase through CodeVetra v4's native RocksDB code graph: intent-aware context, exact/BM25/hybrid search, callers/callees/impact, affected tests, live source, review, freshness, and bounded index administration.
---

# CodeVetra v4

CodeVetra is a native Rust MCP server for coding agents. Its durable graph lives
in each project's `.codevetra/data` RocksDB database. There is no SQLite
runtime, fallback, migration target, or optional feature.

## Existing project

For legacy `.cartograph/` state, stop the existing host and run
`codevetra migrate-name --project-path <project>` before indexing. Follow the
[name migration guide](https://github.com/adder-factory/codevetra/blob/main/docs/CODEVETRA-MIGRATION.md),
reinstall managed host registrations, and restart the host. Preserve the original
state and permission restrictions; never initialize a second index beside it.

When `.codevetra/` or a project-local CodeVetra MCP registration exists:

1. Call `codevetra_status` before trusting graph evidence.
2. Use `codevetra_context` for a coding task. It classifies a typed intent,
   returns immutable-generation provenance, and keeps any stale working-tree
   overlay visibly separate.
3. Narrow with exact `codevetra_find`, `codevetra_node`, or
   `codevetra_graph` calls.
4. After edits, use `codevetra_review` against the intended base and
   `codevetra_affected` for structurally related tests.
5. Run the repository's real test/quality commands; CodeVetra evidence guides
   verification but does not replace it.

Never present stale or unknown-freshness evidence as current. If the index is
stale, use the explicit `codevetra_admin` index/sync action and poll its job
status. Do not delete locks or database state while an owner is alive.

When a Unix owner restarts, keep the MCP session open. On
`_meta.ownerChanged: "true"`, discard earlier job IDs, delta cursors and
source handles. Check `codevetra_status` before starting work again. The
previous job outcome is unverified.
Use a current session job ID to cancel after a handoff. Macro steps check
continuations after substitution. Check `failedSteps` before using results.
On `owner_busy`, wait one second and retry the source scan. Check status for
freshness, `autoSync.heavyReadLimit` and `autoSync.hostIndexSlots`. Lookups
remain available during indexing.
Inspect `autoSync.recentFailures` for `stage`, relative `path`, `errorClass` and
`retrySucceeded`. `transientReadFailures` counts reads recovered in a scan
or within 60 seconds of the first interrupted read. Later recoveries stay in `errors`.
`recoveredSourceChanges` counts verification drift resolved on retry.
For stale biomarkers, check `reason`, `generationId`, `changedFiles` and
`changedFilesTruncated`. With `inputs_changed` the graph can be unchanged.
Refresh before using findings as current evidence. Opt-in `biomarkerAutoRefresh`
waits for two quiet seconds and embedding catch-up, then shares a host index slot.
A successful input retry reports `recomputedAfterRetry`. On `alreadyRunning`,
wait for completion and recheck status. Automatic counts are
`biomarkerRefreshRetries` and `biomarkerRefreshAlreadyRunning`.
On failure check `lastEmbeddingErrorClass` or `lastBiomarkerErrorClass`
under `autoSync`. A new publication cancels an unfinished detector refresh.

| Tool | Use |
| --- | --- |
| `codevetra_status` | Current generation, counts, and live-source freshness |
| `codevetra_biomarkers` | Current or explicitly stale structural findings and their generation |
| `codevetra_context` | Intent-aware exact/BM25/hybrid evidence, graph context, affected tests, and live overlay |
| `codevetra_find` | Exact name/path/reference, fuzzy name tokens, BM25, or hybrid candidates |
| `codevetra_node` | Select a declaration by ID or name, with optional `kind` and worktree path preferences |
| `codevetra_graph` | Bounded callers, callees, or reverse impact |
| `codevetra_affected` | Tests reachable through bounded reverse impact |
| `codevetra_numerical` | Generation-scoped static numerical evidence, coverage, explanation, and non-executing probe plans |
| `codevetra_review` | Git-ref plus staged/unstaged/untracked review evidence |
| `codevetra_admin` | Explicit index/sync/embed job start, status, and cancellation |

For single or batch names, `codevetra_node` filters by `kind`, prefers
exact case, then breaks ties with `scope.changedPaths`. For example, use
`codevetra node gate --kind function`. A single missing or ambiguous name
exits with status 1 on the CLI. Inspect an ambiguous candidate from any
symbol tool using `codevetra_node` with its listed `symbolId`.

Lexical search accepts 1 to 32 distinct terms, including identifier parts.
Shorten the query on `lexical_query_terms`. For `read_bytes`, `read_rows`
or `lexical_workspace_bytes`, try fewer or rarer search terms or exact
name lookup. For graph reads reduce depth or roots. Follow `nextAction`
on native limit diagnostics. Retry `finding_computation` after the active
computation finishes.

The MCP profiles are `coding`, `core`, `full`, `read-only`, and `review`. Use the
narrowest profile that supports the task. MCP requests have hard input/output
limits, deadlines, cancellation, and stable error codes; preserve those errors
rather than retrying an unbounded variant.

If MCP transport is unavailable, say so and use the equivalent native CLI as a
control path. A successful CLI call does not prove an already-open host has
hot-restarted its MCP process.

## New project

If no CodeVetra setup exists, ask:

> I notice this project does not have CodeVetra initialized. Would you like me
> to run `codevetra admin init -i` to build a code knowledge graph?

```sh
codevetra index .
codevetra doctor .
codevetra status .
codevetra context 'explain the primary request flow' --project-path .
codevetra install --yes --target codex --location local --project-path .
```

Setup is ready only after doctor, index, status/freshness, and one real context
or find query pass. Restart the agent host after writing MCP configuration.
One primary owns a project; on Unix other CLI/MCP clients reuse that owner.
Never remove database locks or files while an owner is alive.

## Earlier database cutover

`codevetra db migrate --to rocksdb --project-path .` rebuilds and verifies
source facts, then records migration completion. Legacy PostgreSQL data remains
untouched. Notes, sessions, embeddings, and other legacy-only state are not
imported. No PostgreSQL runtime or SQL query tool remains in this checkout.
