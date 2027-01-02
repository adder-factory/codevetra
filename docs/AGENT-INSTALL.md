# Install and use CodeVetra v4

CodeVetra v4 is a native Rust CLI and MCP server with a per-project RocksDB
code graph. Install the native release with the [quick start](../README.md#quick-start),
or build from source with the pinned toolchain. No database server or Docker
bootstrap is needed.

## Copy-paste task

> Install CodeVetra v4, initialize the project's
> native graph, run doctor and status, prove one real current context query,
> and register the built executable with my coding host. Preserve old database
> files, containers, and user configuration.

## Build and index

Rust, a C/C++ compiler, and libclang are build prerequisites. RocksDB 11.14.0,
LZ4, and Zstandard compile into the executable; no database server is needed.

```sh
cargo build --locked --release -p codevetra-cli
export PATH="$PWD/target/release:$PATH"
codevetra --version
codevetra index /absolute/path/to/project
codevetra doctor /absolute/path/to/project --format json
codevetra status /absolute/path/to/project --format json
codevetra context 'explain the primary request flow' \
  --project-path /absolute/path/to/project
```

Require a complete fresh generation and nonempty generation-scoped evidence.
Doctor separates native capabilities, freshness, optional semantic models,
registration, and transport. A skipped/no-op second publication is expected.

## Migrate an existing project

Cartograph v3 projects already use RocksDB. Stop the owner and follow the
[name migration guide](CODEVETRA-MIGRATION.md) before reconnecting clients.
For a PostgreSQL-era v2 project, also rebuild the graph from source:

```sh
codevetra db migrate --to rocksdb --project-path /absolute/path/to/project
```

The source rebuild verifies destination freshness and retrieval before writing
its migration marker. It preserves legacy PostgreSQL resources and does not
copy legacy-only notes, sessions, embeddings, or artifacts. See
[migration](v2/ROCKSDB-MIGRATION.md) and [storage](STORAGE-BACKENDS.md).

## Upgrade an existing installation

Run `codevetra upgrade --apply --project-path . --json` from the project.
Upgrade restarts an outdated registered watcher when the service manager and
the project socket identify the same process. If reconciliation reports
`watcher_pending`, rerun the command after the watcher starts or parks.
If `projectReconciliation.index.state` is `owner_outdated`, use the PID and
version in the verification message to identify the serving process. Stop it
or restart its agent host with the installed binary. Rerun the same upgrade
command and check `completed` and `projectReconciliation.fresh`.
See the [CLI upgrade reference](CLI-REFERENCE.md#upgrade) for the other states.

## Register an agent host

```sh
codevetra install --yes --target codex --location local --project-path .
codevetra install --yes --target claude --location local --project-path .
codevetra install --yes --target cursor --location local --project-path .
```

The installer pins the absolute executable and preserves unrelated MCP entries.
Restart the agent host after replacing an executable or registration. An already
attached child cannot hot-load a new binary. Installation alone does not prove
indexing or live transport readiness.

The stdio server command is:

```sh
codevetra serve --mcp --project-path /absolute/path/to/project
```

Profiles are `coding`, `core`, `full`, `read-only`, and `review`; each has its own
[tool list](MCP-USAGE.md#profiles). The managed instruction block and the skill
tell the agent to query CodeVetra before a text search when it looks for symbols,
callers, impact or tests, and to use text search for exact text, for files that are
not code, and when CodeVetra is stale or unavailable. One native
primary owns each project. Unix clients reuse it through private same-user IPC;
Windows currently requires closing another primary process for that project.
Do not delete lock files or state to bypass ownership.

The installed skill lists the profiles that offer each tool. For watcher
failures and stale biomarker results, use the guidance in
[`codevetra_playbook`](MCP-USAGE.md#profiles) for the connected client.
When a linked worktree shares the main index, check the main checkout's
watcher and refresh findings there.

## Keep the graph current

Use the owner's watcher and check status after edits. Explicitly reconcile with
`codevetra index .` or `codevetra sync-if-dirty --project-path .`. Do this in the
main checkout: linked Git worktrees read its index and need none of their own.
Report stale or incomplete evidence plainly. Graph storage uses bounded
multithreaded async Rust calls; this does not imply RocksDB native AsyncIO.

`maxGenerationBytes` and independent native admission limits still apply.
Historical PostgreSQL performance reports, including
[LARGE-PUBLIC-CORPUS-STREAMING.md](v2/benchmarks/LARGE-PUBLIC-CORPUS-STREAMING.md),
are not native performance claims. See [performance tuning](PERF-TUNING.md).

## Optional models

Exact, BM25, graph, review, and affected-test queries need no LLM. Configure
embedding, reranking, summary, chat, or Jev tiers only when needed, using the
[configuration guide](CONFIGURATION.md). Keep credentials in environment or
private state. Native semantic retrieval currently uses exact cosine scanning;
its readiness remains separate from structural graph readiness.
