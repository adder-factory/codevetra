# Configuration

[Documentation home](README.md) · [Project overview](../README.md) ·
[Storage and operations](STORAGE-BACKENDS.md) · [Troubleshooting](TROUBLESHOOTING.md)

CodeVetra keeps non-secret project policy in `.codevetra/config.json`.
API credentials belong in the process environment or private
managed state, never in a committed file. This page is the reference for every
project-configuration key and environment variable; read it before you change
source admission, capacity limits, native storage, or optional model
tiers.

**On this page:** [Settings at a glance](#settings-at-a-glance) ·
[Where settings live](#where-settings-live) ·
[Project configuration example](#project-configuration-example) ·
[Source and evidence policy](#source-and-evidence-policy) ·
[Native storage](#native-storage) ·
[Auto-sync and MCP routing](#auto-sync-and-mcp-routing) ·
[Optional LLM tiers](#optional-llm-tiers)

## Settings at a glance

### Project configuration keys

Every key is optional. Byte values are plain integers in the file.

| Key | Default | Accepted values | Details |
| --- | --- | --- | --- |
| `version` | `2` when CodeVetra writes a file | `2` for new files; below `2` is a legacy v1 file | [Legacy v1 files](#legacy-v1-files) |
| `languages` | all supported modes | Stable language-mode allowlist; empty means all | [Source policy](#source-and-evidence-policy) |
| `include` | omitted (all admitted paths) | At most 4,096 globs of at most 4,096 bytes each | [Excluding paths](#excluding-paths) |
| `exclude` | `[]` plus built-in exclusions | At most 4,096 globs of at most 4,096 bytes each; `!` re-includes | [Excluding paths](#excluding-paths) |
| `pathMap` | empty | Absolute server checkout prefixes mapped to client prefixes, up to 16 pairs | [Central server](CENTRAL-SERVER.md#map-checkout-paths) |
| `maxFileSize` | 32 MiB | 1 byte through 32 MiB | [Source policy](#source-and-evidence-policy) |
| `maxAstDepth` | `256` | 64 through 1024 | [Source policy](#source-and-evidence-policy) |
| `maxGenerationBytes` | 1 GiB | 1 byte through 8 GiB | [Generation storage](#generation-storage) |
| `generationStorage` | legacy input | Accepted for old configuration compatibility; no runtime backend selection | [Generation storage](#generation-storage) |
| `maxSpillBytes` | legacy input | Retired spill setting; no effect in native generation construction | [Generation storage](#generation-storage) |
| `maxSpillRows` | legacy input | Retired spill setting; no effect in native generation construction | [Generation storage](#generation-storage) |
| `extractDocstrings`, `trackCallSites`, `indexSubmodules`, `indexEmbeddedRepos` | `true` | boolean | [Source policy](#source-and-evidence-policy) |
| `enableCentrality`, `enableBetweenness`, `enableChurn`, `enableCoChange`, `enableBiomarkers`, `enableIssueHistory` | `true` | boolean | [Source policy](#source-and-evidence-policy) |
| `biomarkerAutoRefresh` | off | Object with `publications`, `minutes` or both. Each accepts 1 through 65,535. | [Auto-sync and MCP routing](#auto-sync-and-mcp-routing) |
| `enableConfigRefs`, `enableSqlRefs`, `enableBuildContextRefs`, `enableStringImports` | `true` | boolean | [Source policy](#source-and-evidence-policy) |
| `duplicateCodePartialClones` | `false` | boolean | [Source policy](#source-and-evidence-policy) |
| `duplicateCodeAllowlist` | `[]` | At most 4,096 globs of at most 4,096 bytes each | [Source policy](#source-and-evidence-policy) |
| `dependenciesAllowlist` or `analysis.dependenciesAllowlist` | none | See command help | [Analysis policy](#analysis-policy) |
| `layers`, `layerExceptions` | none | Bounded schema; see command help | [Analysis policy](#analysis-policy) |
| `llm.enabled` | `true` | boolean; `false` disables every project tier | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.summarize` | `true` | boolean | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.summarizeEagerLimit` | `600` | Negative means uncapped; at most 10,000,000 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.minBodyLines` | `4` | 0 through 1,000,000 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.minBodyLinesByKind` | `{"route": 1}` | At most 128 kinds of at most 64 bytes; values 0 through 1,000,000 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.embeddingLlm`, `summarizeLlm`, `localLlm`, `askLlm`, `classifyLlm`, `rerankerLlm` | absent | Tier object or `null` | [Model tiers](#embedding-reranker-and-chat-tiers) |
| `llm.decisionLlm` | absent | Typesafe Jev tier | [Jev navigation](#optional-jev-navigation) |
| Tier `timeoutMs` | 120,000 (embedding; chat except `anthropic-api`); 60,000 (`anthropic-api` chat, reranker); 5,000 (`decisionLlm`) | 1 through 600,000; `decisionLlm` at most 30,000 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| Tier `concurrency` | operation default | 1 through 16 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| Tier `summaryBatchSize` | 1 (`openai-compat`); 3 (bridges, `anthropic-api`) | 1 through 16 | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| Tier `askModel` | none | Model used when the ask tier falls back to this tier | [LLM policy keys](#llm-policy-keys-and-tier-limits) |
| `llm.decisionLlm.features` | absent (exploration only) | At most 16 names | [Jev features](#jev-features) |

### Environment variables

| Variable | Default | Accepted values | Details |
| --- | --- | --- | --- |
| `CODEVETRA_OWNER_HEAVY_READS` | 1 | 1..4 source scans per owner | [Owner memory](PERF-TUNING.md#owner-memory) |
| `CODEVETRA_HOST_INDEX_SLOTS` | 1 | 1..4 slots shared by indexing and automatic biomarker refreshes under the same home | [Owner memory](PERF-TUNING.md#owner-memory) |
| `CODEVETRA_ROCKSDB_MEMORY_MIB` | 64 | 8..4096 MiB for the shared block cache per process | [Owner memory](PERF-TUNING.md#owner-memory) |
| `CODEVETRA_WATCH_DEBOUNCE_MS` | 150 | 50..60000 ms; an invalid value uses 150 | [Auto-sync and MCP routing](#auto-sync-and-mcp-routing) |
| `CODEVETRA_DISABLE_TIERS` | unset | Comma-separated tier names, up to 128 bytes; applied before provider credentials, endpoint overrides and summarize fallback | [Central server](CENTRAL-SERVER.md#disable-optional-tiers-on-the-server) |
| `CODEVETRA_ALLOWED_PROJECTS` | unset (no extra restriction) | OS path list of project directories | [Auto-sync and MCP routing](#auto-sync-and-mcp-routing) |
| `CODEVETRA_EMBEDDING_ENDPOINT`, `CODEVETRA_EMBEDDING_MODEL` | unset | Set both or neither; base URL or complete `/v1/embeddings` URL; model at most 256 bytes | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_EMBEDDING_API_KEY` | unset | At most 8 KiB | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_EMBEDDING_TIMEOUT_MS` | 120000 | 1..600000 | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_EMBEDDING_MAX_BATCH` | 32 | 1..128 inputs per request | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_EMBEDDING_MAX_INPUT_BYTES` | 2 MiB | 1 byte..16 MiB per request | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_EMBEDDING_MAX_RESPONSE_BYTES` | 16 MiB | 1 byte..64 MiB | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_ENDPOINT`, `CODEVETRA_CHAT_MODEL` | unset | Set both or neither; model at most 256 bytes | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_API_KEY` | unset | At most 8 KiB | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_TIMEOUT_MS` | 120000 | 1..600000 | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_MAX_INPUT_BYTES` | 512 KiB | 1 byte..4 MiB | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_MAX_RESPONSE_BYTES` | 2 MiB | 1 byte..16 MiB | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `CODEVETRA_CHAT_MAX_OUTPUT_TOKENS` | 4096 | 1..32768 | [Environment overrides](#environment-overrides-for-embeddings-and-chat) |
| `TYPESAFE_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` | unset | Default credential variables when a tier names no source | [Credential sources](#credential-sources) |

## Where settings live

| Concern | Location | Commit it? |
| --- | --- | ---: |
| Shared source admission, extraction, graph, and capacity policy | `.codevetra/config.json` | Yes, when the team shares the policy |
| Additional Git-style source exclusions | `.codevetraignore` | Yes |
| Native graph and agent state | `.codevetra/data` | No |
| Optional embedding, reranking, and chat credentials | Process environment or CodeVetra-managed private state | No |
| One-command experiment or recovery override | The exact CLI flag shown by command help | No persistent change unless documented |

## Project configuration example

The file is optional. A representative v2 configuration is:

```json
{
  "version": 2,
  "languages": ["typescript", "python", "rust"],
  "include": ["src/**", "tests/**"],
  "exclude": ["vendor/**", "generated/**"],
  "reuseQueryDirectoryListings": true,
  "maxFileSize": 5242880,
  "maxAstDepth": 256,
  "maxGenerationBytes": 1073741824,
  "extractDocstrings": true,
  "trackCallSites": true,
  "enableCentrality": true,
  "enableBetweenness": true,
  "enableChurn": true,
  "enableCoChange": true,
  "enableBiomarkers": true,
  "enableIssueHistory": true,
  "enableConfigRefs": true,
  "enableSqlRefs": true,
  "enableBuildContextRefs": true,
  "enableStringImports": true,
  "duplicateCodePartialClones": false,
  "duplicateCodeAllowlist": ["generated/**"]
}
```

### Concurrent edits and file limits

- CodeVetra rewrites `.codevetra/config.json` (for example during
  `codevetra llm setup`) while holding a lock on `.codevetra/config.lock`. A
  second writer waits up to 2 seconds for that lock, then fails with
  `CodeVetra project configuration changed concurrently`.
- The same error is returned, and nothing is written, when the file changed on
  disk after CodeVetra read it. Re-run the command to apply your change on top
  of the new content.
- The file is capped at 1 MiB; a larger file fails with
  `CodeVetra project configuration is too large`.
- Writes are atomic (a synced temporary file replaces the original) and leave
  the file with mode `0600`.

## Source and evidence policy

| Option | Meaning | Default |
| --- | --- | --- |
| `version` | Config contract version. Use `2` for new files | `2` when CodeVetra writes a file |
| `languages` | Stable language-mode allowlist; empty means every supported mode | all |
| `include` | Project-relative glob allowlist; omitted means all admitted paths. At most 4,096 patterns of at most 4,096 bytes each | omitted |
| `exclude` | Additional project-relative glob exclusions. At most 4,096 patterns of at most 4,096 bytes each | `[]` plus built-in exclusions |
| `reuseQueryDirectoryListings` | Boolean. Set to `false` to force full directory reads for query freshness on filesystems with unreliable directory timestamps. Takes effect on the next query. See [performance tuning](PERF-TUNING.md) | `true` |
| `maxFileSize` | Per-source byte ceiling, 1 byte through 32 MiB | 32 MiB (the maximum) |
| `maxAstDepth` | Defensive syntax-tree depth ceiling, 64 through 1024; overflow retains a partial file and reports its exact path | `256` |
| `maxGenerationBytes` | CodeVetra-process canonical/resolver ceiling, 1 byte through the hard maximum of 8 GiB; out-of-range errors name this field and range | 1 GiB |
| `generationStorage` | Legacy compatibility input; ignored by the native builder | retired |
| `maxSpillBytes` | Legacy compatibility input; no native spill quota is selected | retired |
| `maxSpillRows` | Legacy compatibility input; no native spill row quota is selected | retired |
| `extractDocstrings` | Retain safe structural documentation evidence | `true` |
| `trackCallSites` | Retain reference-site provenance | `true` |
| `indexSubmodules` | Include Git submodules | `true` |
| `indexEmbeddedRepos` | Include detected nested repositories; disabled when submodules are disabled | `true` |
| `enableCentrality` | Compute native PageRank | `true` |
| `enableBetweenness` | Compute bounded sampled Brandes betweenness | `true` |
| `enableChurn` | Derive bounded Git churn evidence | `true` |
| `enableCoChange` | Derive bounded Git co-change evidence | `true` |
| `enableBiomarkers` | Compute deterministic code-health findings | `true` |
| `enableIssueHistory` | Derive issue-tagged symbol history | `true` |
| `enableConfigRefs` | Add configuration/environment-reference evidence | `true` |
| `enableSqlRefs` | Add embedded SQL relation evidence | `true` |
| `enableBuildContextRefs` | Add build/container context evidence | `true` |
| `enableStringImports` | Add bounded import-shaped literal evidence | `true` |
| `duplicateCodePartialClones` | Enable the wider Type-3 partial-clone band | `false` |
| `duplicateCodeAllowlist` | Globs exempt from duplicate-code findings. At most 4,096 patterns of at most 4,096 bytes each | `[]` |

### Legacy v1 files

V1 config files remain readable. For a legacy `version` below 2, CodeVetra
adds `.pyi` and `.toml` admission when an old explicit include list would
otherwise hide v2's additive coverage. New configuration should use version 2.

### Excluding paths

Discovery follows Git-compatible ignore behavior, then applies explicit
CodeVetra policy. There are three ways to exclude a path, and all of them apply
to `sync-if-dirty` and the managed Git hooks, because an exclusion that stops
holding the moment the index refreshes is not an exclusion. A linked Git worktree
without its own index is read with the exclusions of its main checkout's index.

| Form | Scope | Semantics |
| --- | --- | --- |
| `exclude` array in `.codevetra/config.json` | Durable, shared | Globs; `!` re-includes |
| `codevetra index --exclude <GLOB>` (repeatable) | The generation it publishes | Globs; `!` re-includes |
| `.codevetraignore` carrying patterns | Its directory tree | gitignore semantics |

- `--exclude` is scoped to the generation it publishes. That generation stores
  the policy privately so status, `changed-since`, source reads, auto-sync, and
  upgrade reconcile the same admitted tree. A later explicit index without
  `--exclude` clears the generation-scoped list; automatic reconciliation
  inherits it.
- Both `exclude` forms take globs — `benches/**`, `**/*_generated.rs` — and a
  `!` prefix re-includes a path an earlier exclusion matched, so excluding a
  directory to dodge one file does not throw away everything else in it:

  ```json
  { "exclude": ["benches/**", "!benches/src/lib.rs"] }
  ```

- Each `.codevetraignore` or legacy `.cartographignore` that discovery reads
  is limited to **1 MiB (1,048,576 bytes)**. Discovery skips markers in directory
  trees pruned by project exclusions. Directories visited for a configured
  re-inclusion still apply their markers. An oversized marker in scope stops indexing,
  sync and query freshness checks. Index diagnostics use `ignore_marker_too_large`.
  Shorten the named file to the limit and retry. The previous published generation stays available.
  v4.0.12 could silently prune a tree under an oversized controlling marker or
  apply patterns from an oversized secondary marker. v4.0.13 reports the error
  in both cases.
- An *empty* `.codevetraignore` keeps its original meaning: it excludes its
  whole directory tree, and at the project root it opts the entire checkout out
  of indexing.
- A `.codevetraignore` with patterns is instead a gitignore-semantics ignore
  file, which means it also inherits git's own rule that a file cannot be
  re-included once a parent directory has been excluded — use the `exclude`
  array when you need that re-include.

Built-in output-directory names can also name handwritten source. For example,
CodeVetra's own `crates/codevetra-db/src/artifacts/` contains production Rust
modules. When indexing this repository, append
`!crates/codevetra-db/src/artifacts/**` to the existing `exclude` array in
`.codevetra/config.json`. Keep the other settings and patterns intact. This
re-includes the source namespace while generated `artifacts/` output elsewhere
still follows the default exclusions. Confirm a known declaration from that
namespace with `codevetra find pending_neighbor_summaries` after indexing.

Exclusions are never silent. Native index metrics report `excluded_paths`, the
files a configured exclusion skipped, and `excluded_trees`, the directory
subtrees skipped without being descended into. A pruned tree is deliberately not
expanded into a file count: walking it to produce one would defeat the pruning
that keeps discovery bounded on vendored and generated directories.

### Generation storage

RocksDB is the only durable runtime. `maxGenerationBytes` bounds canonical
construction; resolve and validation have separate finite working allowances.
Native queue, request, record, and mutation budgets remain independent, so an
8 GiB accepted configuration ceiling is not a promise that every such graph
fits the runtime. Oversized work fails explicitly without replacing current
published evidence.

`generationStorage`, `maxSpillBytes`, and `maxSpillRows` are accepted only for
legacy configuration compatibility. They no longer select PostgreSQL spill or
change the native generation builder. Remove them from new configurations.
`storageBackend: "rocksdb"` records a verified migration, not a backend choice.

See [storage operations](STORAGE-BACKENDS.md) for the per-project directory,
worker/cache budgets, retention, and current scan-based retrieval limits.

### Analysis policy

Dependency audit allowlists are read from `dependenciesAllowlist` or
`analysis.dependenciesAllowlist`. Architecture-layer policy uses `layers` and
`layerExceptions`; see command help and emitted validation errors for its
bounded schema.

## Native storage

An explicit `codevetra relocate --from-project-path <previous-root>` operation
can add a `nativeRootIdentity` record after validating the original native store
under exclusive ownership. It binds the new canonical-root digest to the original
storage identity, preserving project IDs and mutable state. Do not edit this
internal record manually. A path mismatch or malformed binding fails closed;
see [directory relocation](CODEVETRA-MIGRATION.md#physically-moved-project-directories).

Every project uses `.codevetra/data` with one primary owner. There is no SQL
connection, schema, port, connection pool, or TLS configuration. Retired
`CODEVETRA_DATABASE_*` and `CODEVETRA_MANAGED_DATABASE_PORT` variables do not
select a backend. Old database CLI flags are rejected.

On Unix, clients reuse a live MCP primary through its private same-user owner
socket. During an ownership transition, `index`, `watch` and `serve --mcp`
retry after 100, 200 and 400 ms, then every 500 ms, for up to five minutes
while waiting for the listener or the project's storage lease. Windows
currently requires one process at a time for a given project.
Native I/O uses bounded dedicated workers with finite deadlines/cancellation.
Set `CODEVETRA_ROCKSDB_MEMORY_MIB` in the process environment for all projects
that owner opens. The [owner settings](#auto-sync-and-mcp-routing) apply to
local storage owners as well as watchers.
See [storage operations](STORAGE-BACKENDS.md) for policy values and limits.

The interactive lexical search limits are fixed. Each request admits 1 to 32
distinct query tokens, a 32 MiB candidate workspace, 2,000,000 native rows
and 192 MiB of reads. A shorter result list reduces final document reads,
but scoring still needs every matching posting. Use fewer or rarer terms
when a query reaches a limit. An exact name lookup avoids a fuzzy vocabulary
walk. These limits are independent of `maxFileSize` and `maxGenerationBytes`.

## Auto-sync and MCP routing

Automatic biomarker refresh is off by default. To enable it, set
`biomarkerAutoRefresh` in `.codevetra/config.json` with either or both
positive integer thresholds, each between 1 and 65,535.

```json
{"biomarkerAutoRefresh":{"publications":5,"minutes":30}}
```

An active watcher checks after each new graph publication, including an
explicit index through the owner. The first publication with no saved
computation triggers a refresh. Subsequently the example refreshes after
five publications since computation or on the next publication at least
30 minutes after computation, whichever comes first. A no-op, failed
reservation or time passing alone does not trigger work. The watcher waits
for two seconds without a publication and for automatic embedding catch-up
to settle. It then shares a host index slot with native indexing. A newer
publication resets the quiet window, cancels an unfinished refresh and
uses the newest policy. Setting
`enableBiomarkers` to `false` disables reads and automatic work. Remove
`biomarkerAutoRefresh` to turn automatic work off for future publications.
See [refresh limits](PERF-TUNING.md#persistent-autosync-and-longer-workloads).

When the filesystem watcher reports missed events, the owner reloads the
project's source filters and queues a project-wide source check, even if the
notification carries no paths. Repeated notifications share the existing
single-slot queue, debounce deadline and retry limits.

`watch --idle-exit` and `service install|start --idle-exit` accept a positive
whole number of seconds or a duration ending in `s`, `m` or `h`. The default
is `30m` and the range is one second through seven days. A service keeps its
configured value when restarted or upgraded. Use `service disable` to park it
immediately. A connected MCP proxy keeps its owner available for that session. Linux user units accept `--requires-mounts-for` with the absolute
mount point of a required volume. Managed watcher logs rotate at 1 MiB and
retain one previous file beside `.codevetra/logs/watch.log`.

| Variable | Effect |
| --- | --- |
| `CODEVETRA_OWNER_HEAVY_READS` | Concurrent source scans (`find` by `content`, `env`, `sql` or `build`) across one owner's projects. Accepts 1 through 4. Missing or invalid values use 1. Each project still runs one source scan at a time. |
| `CODEVETRA_HOST_INDEX_SLOTS` | Concurrent native index jobs and automatic biomarker refreshes across processes sharing one user's home on the host. Accepts 1 through 4. Missing or invalid values use 1. Covers automatic and explicit indexing, including forced publication. |
| `CODEVETRA_ROCKSDB_MEMORY_MIB` | Soft target for the process's shared block cache only (data, index and Bloom filter blocks). Accepts whole MiB from 8 through 4096. Unset uses 64. Invalid values warn once on stderr and use 64. Each database manages memtables separately with a target of half the configured cache size, up to 32 MiB per database. |
| `CODEVETRA_WATCH_DEBOUNCE_MS` | MCP auto-sync quiet window, 50 through 60,000 ms; an unset, unparsable, or out-of-range value uses the 150 ms default. See [Performance tuning](PERF-TUNING.md#auto-sync-watcher) for the coalescing deadline |
| `CODEVETRA_ALLOWED_PROJECTS` | Restricts the MCP `projectPath` argument. When set, it is an OS path list (`:`-separated on Unix, `;` on Windows) of directories; a routed project must be the server's own project, a directory below it, or one of the listed directories or below it. Entries that do not resolve to an existing directory are ignored. Other projects fail with `projectPath is outside CODEVETRA_ALLOWED_PROJECTS`. `codevetra_admin` `init` is checked before it creates a directory or changes a setting. A linked Git worktree without its own index is allowed when the project of its main checkout is. When unset, any initialized project can be routed |

On an 8 GB host, start with both concurrency limits at 1 and the RocksDB
cache at 64 MiB. Twelve open projects have a combined memtable target
of 384 MiB at defaults. Each separate owner has its own cache. The process reads
the budget on first use. See [owner memory](PERF-TUNING.md#owner-memory)
for allocation overhead and cache measurements. Set the same host slot count
for every watcher, CLI and MCP service account process sharing that home.
Restart running owners to apply changes. Check `autoSync.rocksdbMemoryMiB`
in status alongside an active watcher's `autoSync.heavyReadLimit` and
`autoSync.hostIndexSlots`. Increasing one process's slot
count lets it use additional slots even if other processes use the default.

A scan waits within its request deadline. Indexing has a separate queue
and leaves the last complete revision available to readers. The settings
control overlap. One project's publication can still exhaust memory.
See [owner memory](PERF-TUNING.md#owner-memory) for measurements and limits.

## Optional LLM tiers

The project `llm` object controls optional embeddings, reranking, generated
summaries/roles, ask, and local chat. Structural graph and retrieval features
remain usable without it.

### Optional Jev navigation

Jev can choose retrieval actions for `codevetra explore` / `codevetra_explore`.
The calling assistant sends the code question to CodeVetra; CodeVetra asks
Jev to select bounded source, callers, callees, exact-name and file-outline
lookups, executes those lookups locally, and returns the evidence to the
assistant. Jev does not generate the final answer or replace the code index.

Bring your own Typesafe API key through the environment of the CLI or MCP host:

```sh
# Supply TYPESAFE_API_KEY through your shell or secret manager first.
codevetra llm setup . --preset jev --api-key-env TYPESAFE_API_KEY
codevetra explore 'how is request cancellation handled?'
codevetra explore 'how is request cancellation handled?' --decision native
```

Setup writes only an environment-variable reference. It preserves existing
embedding, reranker and chat settings, and adds this optional tier:

```json
{
  "llm": {
    "decisionLlm": {
      "provider": "typesafe",
      "endpoint": "https://api.typesafe.ai/v1/systemone",
      "model": "jev-1.16.0",
      "apiKeyEnv": "TYPESAFE_API_KEY"
    }
  }
}
```

Without `decisionLlm`, exploration stays native. `--decision native`, summary
and low-token exploration also skip Jev.

#### Choosing the Jev release

The preset pins `jev-1.16.0`. Name another release with `--model`:

```sh
codevetra llm setup . --preset jev --model jev-1.17.0
```

- Only an exact release name `jev-X.Y.Z` is accepted. The moving aliases
  `jev-latest` and `jev-preview` are refused: they can start answering from a
  newer release without notice, and then cached decisions, stored roles and the
  thresholds on this page would mix answers from two releases.
- A tier configured with another release, such as `jev-1.13.0` from an earlier
  setup, stays valid. Running `llm setup --preset jev` without `--model` moves it
  to the preset's release.
- CodeVetra names the configured release in every request and accepts answers
  only from it. Another answer is reported as `model_mismatch`, and the surface
  keeps its native result.
- Cached decisions and stored roles are kept apart by release, so a new release
  judges roles again.
- `codevetra llm smoke` reports the release that answered as `answeredModel`,
  and fails when it is not the configured one.
- Diagnostics in `smoke`, `doctor` and job reports show a model name only when it is
  an exact release or a known alias. Anything else, such as a key pasted into the
  `model` field, is reported as `an unrecognized model name`.
- One sweep or request uses one release: changing the settings while it runs takes
  effect with the next one, so stored roles always name the release that judged them.

> [!IMPORTANT]
> The decision thresholds on this page (0.6 for roles, 0.3 for rename triage) were
> measured on `jev-1.13.0`. They have not been verified on the preset's `jev-1.16.0`
> or on a release you choose with `--model`. Review a sample of its decisions before
> you rely on them.

#### Supplying the key to an MCP host

MCP hosts start `codevetra serve --mcp` without your interactive shell's
environment. Instead of putting the key in the host's `env` block or wrapping the
server in a secret-manager launcher, you can let the server fetch it with a
[credential command](#credential-sources):

```sh
codevetra llm setup . --preset jev \
  --api-key-command /path/to/secret-helper --api-key-arg get --api-key-arg typesafe-api-key
```

```json
"decisionLlm": {
  "provider": "typesafe",
  "endpoint": "https://api.typesafe.ai/v1/systemone",
  "model": "jev-1.16.0",
  "apiKeyCommand": ["/path/to/secret-helper", "get", "typesafe-api-key"]
}
```

The host registration then stays a plain `codevetra serve --mcp`. If the
helper fails (a locked store, an expired session), only Jev is affected.

### Jev data sharing and navigation bounds

> [!NOTE]
> Enabling the tier permits sending the exploration question, candidate metadata
> (name, kind, bounded signature, path and lines) and bounded source excerpts to
> Typesafe.

Each request asks Jev's parallel questions against shared state:

- one chooses the next allowed operation;
- one assesses source sufficiency; and
- one judges each unread candidate's relevance (up to 24 per round).

Candidates judged relevant are read together in the same round as the chosen
operation, and navigation finishes as soon as sufficiency reaches 0.85 with
source present. Most explorations therefore need one or two provider round
trips. The model and endpoint are pinned; Jev uses its typed decision API, not a
chat endpoint.

| Bound | Value |
| --- | --- |
| Candidates judged per round | Up to 24 |
| Relevance that triggers a read | Probability at least 0.5 |
| Relevant candidates read per round | Up to four |
| Sufficiency that ends navigation | 0.85, with source present |
| Request timeout (`timeoutMs`) | Five seconds by default; at most 30,000 |
| Provider state | Under 60 KiB |
| Operations | Seven |
| Candidate identities | 40 |
| Additional source window | 4 KiB each |
| Native windows passed to navigation | Up to 16 KiB |
| Deadline | 30 seconds, covering navigation and its freshness checks |

<details>
<summary>Details: reranking, freshness, cancellation, and the <code>navigation</code> object</summary>

When navigation will consult a usable decision tier, exploration skips the local
cross-encoder reranker: Jev judges and reads the candidates itself, and the
packet reports reranking as not requested. If the provider then fails, the
packet keeps its unreranked vector order and navigation reports
`provider_unavailable`. `--decision native`, summary and low-token exploration
keep the configured reranker. Navigation discloses evidence captured under the
exploration request's own freshness check; its closing source check rejects the
result if files changed while it ran. Provider state is kept under 60 KiB by
first omitting signatures and then older additional source windows.

Exploration always retains its native packet and source windows. The additional
`navigation` object records the model, generation, decisions (each with its
provider `round`), confidence, candidate truncation, source windows and stop
reason. Candidates carry the latest advisory `relevance` probability once
judged. Assistance is bounded to seven operations, 40 candidate identities,
4 KiB per additional source window and a 30-second deadline covering navigation
and its freshness checks. On expiry, CodeVetra cancels and joins
navigation-owned work; joining an active filesystem read may add cleanup
latency. `maxFiles` bounds the original source windows; the separate navigation
supplement has its own seven-operation bound.

Navigation receives up to 16 KiB of the native windows already returned to the
caller and reports `nativeSourceWindows` (the included count) and
`nativeSourcesTruncated`. Complete included windows are not offered for a
redundant read. Candidates include current-generation kinds and line ranges;
callers/callees actions are offered only for functions and methods. Native
windows and additional windows both contribute to the sufficiency question.

</details>

### Jev failures and diagnostics

| Outcome | Cause | What to do |
| --- | --- | --- |
| `provider_unavailable` with a redacted `providerError` | Missing keys, invalid responses, HTTP failures and rate limits | Check the key and provider status; native evidence is still returned |
| `providerError: "credential_missing"` | The key is absent; the safe `providerErrorDetail` names the configured environment variable | Set that variable in the MCP server process (or its secret-manager launcher), not only an unrelated shell, or use a credential command |
| `providerError: "credential_unavailable"` | A credential command failed; its detail names only the program and exit status | Fix the helper (for example unlock the store) |
| Step limit or abstention | Navigation stopped before sufficiency | Evidence already captured is retained |
| Request aborted | Source or generation changes, or a deadline that prevents final freshness verification | Retry after the change settles |

- Model confidence and sufficiency are advisory scores, not proof that the
  question is answered.
- Smoke output retains the configured model and endpoint on failure.
- `codevetra doctor` reports a configured variable that is unset in its own
  shell as a warning, because the server reads its own environment; an invalid
  tier still fails.

### Jev features

The tier's optional `features` list selects which surfaces may consult Jev.
Without it, only exploration does. Add `context` to let `context` rank its
retrieval candidates, `roles` to classify symbol roles, and `rename` to triage
rename mentions:

```sh
codevetra llm setup . --preset jev --api-key-env TYPESAFE_API_KEY \
  --jev-features explore,context
```

```json
"decisionLlm": {
  "provider": "typesafe",
  "model": "jev-1.16.0",
  "apiKeyEnv": "TYPESAFE_API_KEY",
  "features": ["explore", "context"]
}
```

| Feature | Surface | What is sent |
| --- | --- | --- |
| `explore` | `explore` / `codevetra_explore` (the default when `features` is absent) | Question, candidate metadata, bounded source excerpts |
| `context` | [Context ranking](#jev-context-ranking) | Task text and candidate metadata; never indexed source |
| `roles` | [Role classification](#jev-role-classification) | Symbol metadata with signatures up to 160 bytes; never function bodies |
| `rename` | [Rename triage](#jev-rename-triage) | Source text: each mention's source line up to 200 bytes |

The list holds at most 16 names of at most 64 bytes (lowercase ASCII letters
and `_`); unknown names are kept so a newer configuration stays readable, and
are ignored. An empty `features` list disables every surface while keeping the
tier configured. `find`, `graph`, indexing and test selection keep their
existing policies.

### Jev context ranking

Context ranking sends the task text (up to 1,024 bytes, which can include
anything pasted into the task) and, for up to 24 BM25/semantic candidates, their
qualified name, document kind, path and line range; it never sends indexed
source. One request judges every candidate's relevance in parallel. When
context ranking is enabled the local cross-encoder is skipped.
`mode: deterministic` never consults Jev.

<details>
<summary>Details: reordering, reported fields, and provider failure</summary>

Candidates are reordered by that advisory probability within the positions
retrieval candidates already occupied, so exact anchors and graph expansion keep
their places, and each judged item reports `decision_relevance`. The packet's
`decision_rank` block records the model, outcome (`applied`, `no_candidates`
or `provider_unavailable` with a redacted `provider_error`) and judged count.
Unless an exact anchor selected them, primary edit candidates become the files of
the relevant judged items (probability at least 0.5) in ranked order, with basis
`decision_relevance`. Compact and plan projections report `decisionRank` and a
per-item `relevance`; their `rank` remains the retrieval fusion rank. If the
provider then fails, the packet is rebuilt through the configured reranker and
keeps the `provider_unavailable` outcome, so an outage adds at most the request
timeout (`timeoutMs`, five seconds by default) to the default ranking.

</details>

### Jev decision reuse and accounting

Project-scoped decision clients share a process-local cache of validated
responses. It retains at most 256 entries and 4 MiB of response bytes for five
minutes from insertion; reads do not extend expiry. Nothing is written to the
project database or disk. Keys privately hash the canonical project scope,
endpoint, effective credential identity, and complete versioned request,
including instructions and criteria. Context and navigation requests also
include their generation identity. Source validation still runs independently
when cached decisions are used. A changed model, credential, question, or
supplied evidence cannot match the old key.

At most 32 in-flight producers and 32 coalesced waiters are retained.
Excess requests bypass reuse and remain subject to ordinary transport admission.
Failures are not cached. A cancelled producer closes its flight and releases
waiters to the normal explicit fallback; it never starts detached provider work.
One request timeout covers credentials, cache waiting, transport queueing and
HTTP. A coalesced waiter keeps its own deadline. Clients constructed directly
from `JevSettings::from_config`, without a project scope, bypass the cache;
the provider smoke continues to make a real request.

Successful responses expose locally measured accounting through
`decision_rank.request_metrics` for context, `decisionRequests` for navigation,
`decisionTriage.requests` for rename plans, and `jevUsage.samples` for bulk role
classification. Each record includes `cache` (`miss`, `hit`, `coalesced`, or
`bypassed`), `elapsedMs`, `providerRequests`, `inputTokens`, `outputTokens`, and
`background`. Hits and coalesced waiters report zero provider requests and null
token counts, so they do not duplicate the producer's billed usage. Missing
provider token counts remain null. Credential renewal can make two HTTP
attempts; usage describes the successful response, not an estimated invoice.
Bulk reports cover validated responses observed in their returned batch prefix;
cancelled or failed requests have no invented token counts.
Bulk `jevUsage` retains at most 64 request samples and reports `sampleLimit`
and `omittedSamples`. Aggregate decision, HTTP-attempt and cache-outcome counts
cover all observed responses. Input and output token totals separately report
known tokens, provider responses with and without usage, and any numeric
saturation; reuse is not counted as an unknown provider response.

Bulk Jev role classification uses background transport admission: at most three
background requests occupy an origin's four active slots. Interactive decisions
use foreground admission. Decision reuse and background enrichment do not gate
native graph publication or structural freshness.

The opt-in Rust test `live_fixed_candidate_context_ranking_pilot` compares Jev
ordering with the current native ordering on the same retrieval candidate pool
for 24 frozen repository questions. It requires `CODEVETRA_JEV_EVAL_ALLOW_METADATA=1`,
`CODEVETRA_JEV_EVAL_PROJECT`, `CODEVETRA_JEV_EVAL_BINARY`, and a new private
`CODEVETRA_JEV_EVAL_OUTPUT` path. Run it with
`cargo test --locked -p codevetra-agent --lib live_fixed_candidate_context_ranking_pilot -- --ignored --nocapture`.
The project must be fresh, have Jev configured, and keep `context` decisions
disabled for its native control. The pilot sends task text and candidate metadata
under the explicit test opt-in without changing configuration. It records
generation and case fingerprints, expected implementation ranks, provider usage,
and cold/warm decision timings. Those timings measure the added decision,
separately from the complete native query; the pilot does not measure a full
replacement pipeline or establish thresholds for enabling a default.

### Jev role classification

Add `roles` to let role classification consult Jev when no `classify` chat
tier is configured.

- High-confidence structural rules still decide test code (test directories,
  test file names and `tests` modules), routes, framework declarations and data
  declarations (types, enum members, fields and constants).
- For every other symbol, `admin classify` and post-index enrichment send its
  qualified name, kind, project-relative path, language, declaration signature
  (up to 160 bytes, which can contain literals such as default values) and
  export flag, in requests of 24 symbols. Function bodies and other source are
  never sent.
- A role is accepted only when Jev gives it at least 0.6 probability (measured on
  `jev-1.13.0`, [unverified on other releases](#choosing-the-jev-release));
  otherwise the name, location and export heuristics apply, then `unknown`.
- Accepted roles record `via: jev`, the probability and the configured release
  with the question design, such as `jev-1.16.0+roles-v1`; `role` with
  `via: auto` uses the same path for symbols without a structural role.

<details>
<summary>Details: retries, rejected batches, and measured accuracy</summary>

A failed request is retried once. If the provider still rejects a batch (an
HTTP 4xx or an invalid answer set) while other batches were judged, its symbols
keep the heuristic role with a `jev_rejected_` reason and the sweep continues.
If every batch is rejected, or the provider is unavailable (including HTTP 5xx),
the sweep keeps what it judged, reports `jevError`, and leaves the rest for the
next sweep. A rules-only sweep never replaces roles that Jev or a chat model
already judged, so turning a model off keeps its results; a different model
re-judges them. On this repository, structural rules alone cut unknown roles
from 61% to 25% of 24,369 symbols, and `jev-1.13.0` cut them to 9.5%; 58 of 60
sampled Jev roles were correct on review.

</details>

### Jev rename triage

Add `rename` to let `propose_rename` triage its textual mentions. Word-boundary
mentions outside the graph's exact references are review-only; with `rename`,
Jev judges whether each returned mention refers to the renamed symbol.

> [!NOTE]
> Unlike the other surfaces, this sends source text: the symbol's qualified
> name, kind, path, line and signature (up to 160 bytes), and for each mention
> its path, line, enclosing symbol and source line (up to 200 bytes), in
> requests of 24.

Each mention gains `decisionProbability` and `triage`: `likely_other` at 0.3 or
below (measured on `jev-1.13.0`, [unverified on other
releases](#choosing-the-jev-release)), otherwise `textual_review_required`.

<details>
<summary>Details: why only the negative label is offered, and reported fields</summary>

Only the negative label is offered: on hand-labelled plans judged by
`jev-1.13.0`, mentions at 0.3 or below were other symbols or generic words in
29 of 30 cases, while high probabilities mixed the renamed symbol with same-named helpers and string
labels. The plan's `decisionTriage` records the model, outcome (`applied`,
`no_mentions` or `provider_unavailable` with a redacted `providerError`) and
judged count; a failed request is retried once, and on failure mentions keep
only their review label.

</details>

### Verify or disable Jev

`llm smoke` can verify the configured key with a small real request. Disable
Jev with:

```sh
codevetra llm setup . --preset jev --clear-credentials
```

This removes the decision tier. It does not clear other provider tiers.

### Low-token exploration

Low-token exploration reports `low_tokens_requested` and returns a minified
packet with at most eight evidence items and a 16 KiB evidence budget. It
retains generation, confidence, abstention, retrieval/fallback/reranker status,
and explicit omission counts, without repeating the full retrieval candidate
list or source windows. `summary` remains a separate source-free presentation.

### Embedding, reranker and chat tiers

```json
{
  "version": 2,
  "llm": {
    "enabled": true,
    "summarize": true,
    "summarizeEagerLimit": 600,
    "minBodyLines": 4,
    "minBodyLinesByKind": { "route": 1 },
    "embeddingLlm": {
      "provider": "openai-compat",
      "endpoint": "http://127.0.0.1:8080",
      "model": "jina-embeddings-v2-base-code"
    },
    "summarizeLlm": {
      "provider": "openai-compat",
      "endpoint": "http://127.0.0.1:8081",
      "model": "/absolute/path/to/chat.gguf",
      "concurrency": 1,
      "summaryBatchSize": 4,
      "llamaServerArgs": ["-c", "8192"]
    },
    "askLlm": {
      "provider": "anthropic-api",
      "endpoint": "https://api.anthropic.com",
      "model": "claude-sonnet-4-6",
      "apiKeyEnv": "ANTHROPIC_API_KEY"
    },
    "rerankerLlm": {
      "provider": "openai-compat",
      "endpoint": "http://127.0.0.1:8083",
      "model": "local-cross-encoder"
    }
  }
}
```

Tier keys retained from v1.1.33 are `embeddingLlm`, `summarizeLlm`, `localLlm`,
`askLlm`, `classifyLlm`, and `rerankerLlm`. Ask/local/classify may fall back to
the summarize tier. Chat providers are:

| Provider | Use |
| --- | --- |
| `openai-compat` | Local or cloud OpenAI-compatible HTTP |
| `anthropic-api` | The Anthropic Messages API |
| `cli-bridge` | A bounded shell-free local command |
| `claude-bridge` | Backward-compatible legacy Claude CLI configuration |

Embedding and reranker tiers require OpenAI-compatible HTTP. Optional tier
fields include bounded `timeoutMs`, `concurrency`, `summaryBatchSize`,
`apiKeyEnv` or `apiKeyCommand`, legacy `claudeBin`, generic `command`/`args`/`input`/
`promptTemplate`/`responseFormat`/`responsePath`, `llamaServerArgs`, and
`externallyManaged` where applicable. Inline legacy keys are read for
compatibility but an environment reference or credential command is the safe
configuration.

#### Generic CLI bridge

A generic bridge names an executable and an ordered argv template. Only
`{model}` and `{prompt}` are substituted, directly into argv without a shell.

- `input: "stdin"` writes the rendered prompt to stdin and forbids `{prompt}` in
  argv; `input: "arg"` requires exactly one `{prompt}` token.
- `promptTemplate` is optional and defaults to
  `# System\n{system}\n\n# User\n{user}`.
- Bounded stdout can be decoded as trimmed `raw` text, through a validated
  `json-path` such as `.messages[-1].content`, or through the legacy `claude`
  envelope:

```json
{
  "summarizeLlm": {
    "provider": "cli-bridge",
    "command": "some-agent-cli",
    "args": ["-p", "{prompt}", "--model", "{model}"],
    "input": "arg",
    "responseFormat": "raw",
    "model": "some-model",
    "timeoutMs": 60000
  }
}
```

The bridge retains kill-on-drop, a wall-clock deadline, bounded stdout and
stderr, response-size checks, and nonzero-exit rejection. Existing
`claude-bridge`/`claudeBin` blocks continue to load. The
`hybrid-claude-bridge` preset now writes the generic bridge with the historical
Claude argv, stdin prompt bytes, and Claude response decoder.

### LLM policy keys and tier limits

| Key | Default | Bound and meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` disables every project-configured tier |
| `summarize` | `true` | Generated summaries; also off when `enabled` is `false`. Without any `llm` object, summaries are off |
| `summarizeEagerLimit` | `600` | Symbols summarized per post-index enrichment sweep, and the limit of a summary sweep that names none; `0` skips post-index summaries; a negative value means uncapped; at most 10,000,000 |
| `minBodyLines` | `4` | Minimum body lines for a symbol to be a summary candidate, 0 through 1,000,000 |
| `minBodyLinesByKind` | `{"route": 1}` | Per-kind overrides of `minBodyLines`: at most 128 kinds, each name at most 64 bytes, values 0 through 1,000,000 |
| Tier `timeoutMs` | 120,000 (embedding; chat except `anthropic-api`); 60,000 (`anthropic-api` chat, reranker); 5,000 (`decisionLlm`) | 1 through 600,000; `decisionLlm` accepts at most 30,000 |
| Tier `concurrency` | operation default | 1 through 16 |
| Tier `summaryBatchSize` | 1 (`openai-compat`); 3 (`cli-bridge`, `claude-bridge`, `anthropic-api`) | 1 through 16 |
| Tier `embeddingBatchSize` | 32 | 1 through 128; lower this for providers with a padded batch context limit |
| Tier `askModel` | none | Model used when the ask tier falls back to this (summarize) tier. Without it, `anthropic-api` and `claude-bridge` use `claude-sonnet-4-6` and other providers use the tier's `model` |
| `decisionLlm.features` | absent (exploration only) | At most 16 names; see [Jev features](#jev-features) |

When `model` is omitted, `anthropic-api` and `claude-bridge` default to
`claude-haiku-4-5` for `summarizeLlm` and `claude-sonnet-4-6` for other tiers;
`openai-compat` and `cli-bridge` require a model. When `endpoint` is omitted,
`openai-compat` uses `https://api.openai.com` and `anthropic-api` uses
`https://api.anthropic.com`.

### Environment overrides for embeddings and chat

The serving owner's `CODEVETRA_DISABLE_TIERS` takes precedence over endpoint/model
pairs and project tiers. For example, `decision,rerank` skips both providers and
their credential commands on this host. [Central server](CENTRAL-SERVER.md#disable-optional-tiers-on-the-server)


The process environment can supply an OpenAI-compatible embedding or chat
endpoint without editing the project file. The environment pair is read before
the project `llm` object.

- Setting both `CODEVETRA_EMBEDDING_ENDPOINT` and `CODEVETRA_EMBEDDING_MODEL`
  overrides the project `embeddingLlm` tier.
- Setting both `CODEVETRA_CHAT_ENDPOINT` and `CODEVETRA_CHAT_MODEL` overrides
  every chat tier (`summarizeLlm`, `localLlm`, `askLlm`, `classifyLlm`). It does
  not affect `rerankerLlm` or `decisionLlm`.
- Setting only one variable of a pair fails closed with an incomplete
  configuration error.
- Endpoints must use HTTPS, or HTTP to a loopback host, and must not contain
  user information, a query, or a fragment.
- The `*_API_KEY`, `*_TIMEOUT_MS`, and `*_MAX_*` variables are read only with an
  environment endpoint/model pair; a project tier uses its own `timeoutMs` and
  credential source and the default request limits. Numeric values must be
  integers from 1 through the maximum in the
  [environment variable table](#environment-variables); anything else fails
  closed.

### HTTPS connections to providers

HTTPS clients use the bundled AWS-LC cryptography library, not the system's
OpenSSL. They offer the hybrid post-quantum X25519MLKEM768 key exchange first,
then SECP384R1, X25519 and SECP256R1, so an endpoint without post-quantum support
still connects. There is no setting for this. A middlebox that drops large TLS
ClientHello messages can make a remote tier time out while loopback tiers keep
working; update or bypass that device.

### Credential sources

A remote tier (`openai-compat`, `anthropic-api` or `typesafe`) takes its
credential from at most one source. Configuration naming more than one is
rejected, and the shell-free bridges accept none:

| Source | Behavior |
| --- | --- |
| `apiKeyEnv` | Names an environment variable read by the process that uses the tier: the MCP server for `codevetra_*` tools, your shell for CLI commands. Without it, Jev reads `TYPESAFE_API_KEY`, `anthropic-api` reads `ANTHROPIC_API_KEY`, and `openai-compat` without an `endpoint` reads `OPENAI_API_KEY` |
| `apiKeyCommand` | An argv array, for example `["/path/to/secret-helper", "get", "typesafe-api-key"]`. Only the argv is stored. The serving process runs it directly, without a shell, the first time the tier needs a credential, not at startup |
| Legacy inline `apiKey` | Still read; move it with `codevetra llm migrate-credentials` |

`apiKeyCommand` bounds:

- The argv has the CLI-bridge bounds: a non-empty program and at most 128
  arguments of up to 4 KiB each and 32 KiB in total.
- The command gets no stdin, its stderr is discarded, and it must finish within
  10 seconds and print at most 4 KiB.
- Trailing whitespace is trimmed; the rest must be non-empty, control-free
  UTF-8.

> [!WARNING]
> Like a CLI-bridge command, a credential command is trusted project
> configuration: CodeVetra and `doctor` run whatever program
> `.codevetra/config.json` names, so review that file before using a checkout
> you do not trust.

<details>
<summary>Details: how a command credential is cached, rotated, and reported</summary>

A resolved command credential is kept only in that process's memory. It is
never written to configuration, logs, session history or diagnostics. When the
provider rejects it (HTTP 401 or 403), the command runs once more and the
request is resent only if the value changed, so a rotated key is picked up
without a restart. Such a re-run happens at most once every 30 seconds, even
when each run prints a new value. A failed run reports `credential_unavailable`
with the program's file name and exit status, never its output, and is
remembered for 30 seconds before a later use runs the command again. A failure
affects only that tier: Jev falls back to native retrieval exactly as for a
missing variable, and every other tool keeps working.

</details>

Setup preserves the configured source while the provider/endpoint origin is
unchanged, clears it when the origin changes, and removes it with
`--clear-credentials`. `codevetra doctor` and `codevetra llm smoke` run a
configured command with the same bounds and report only whether it produced a
credential.

### Low-load deployments

A low-load deployment may configure only `embeddingLlm` and `rerankerLlm` and
set `summarizeLlm`, `askLlm`, `localLlm`, and `classifyLlm` to `null`.
`codevetra llm smoke` tests configured tiers and reports those absent
generative tiers as explicit skips. Reranking scores the deduplicated lexical and
eligible semantic shortlist after reciprocal-rank fusion, up to 100 candidates.
Each source-bearing input is capped at 1,536 UTF-8 bytes, with name and intent
before code, and is never included in CodeVetra's serialized search response.
Original channel scores remain visible beside the separate `rerank_score`.
Reranker failure retains fusion ordering and reports the exact outcome.

### Migrate inline credentials

Audit and migrate legacy inline tier keys without printing them:

```sh
codevetra llm migrate-credentials . --json
codevetra llm migrate-credentials . \
  --tier-env summarize=MY_CHAT_API_KEY \
  --apply \
  --confirm migrate-inline-credentials \
  --json
```

The dry run defaults OpenAI-compatible tiers to `OPENAI_API_KEY` and Anthropic
tiers to `ANTHROPIC_API_KEY`; `--tier-env tier=NAME` overrides one tier. Apply
removes an inline value only when the current process proves the named variable
contains the exact same value. The atomic report contains tier, variable name,
and status, never credential material.

### Setup wizard and presets

Use the native planner/wizard instead of hand-writing provider details:

```sh
codevetra llm setup
codevetra llm smoke .
codevetra doctor .
```

Without `--preset`, the planner detects available endpoints and recommends a
configuration. `--preset` applies one of these non-interactively:

| `--preset` | Configures |
| --- | --- |
| `jev` | The optional Jev decision tier ([Optional Jev navigation](#optional-jev-navigation)) |
| `install-llama-cpp` (alias `local-llama-cpp`) | llama.cpp |
| `install-ollama` (alias `ollama`) | Ollama |
| `install-mlx` | An MLX OpenAI-compatible endpoint, from `--tier`, `--endpoint`, and `--model` |
| `cloud-open-ai` | Cloud OpenAI |
| `cloud-open-ai-compat` | A cloud OpenAI-compatible endpoint, from `--tier`, `--endpoint`, and `--model` |
| `cli-bridge` | The generic CLI bridge |
| `hybrid-claude-bridge` | Hybrid Claude bridge |
| `hybrid-anthropic-api` | Hybrid Anthropic API |
| `custom` | A custom OpenAI-compatible endpoint, from `--tier`, `--endpoint`, and `--model` |
| `skip` | Skips provider setup |

`codevetra backend` manages only explicitly configured local `llama-server`
processes; external providers remain operator-owned.

The MCP process reloads LLM configuration at the next LLM operation. Agent-host
MCP registration or binary replacement still requires a host restart.
