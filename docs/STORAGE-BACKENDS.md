# Native RocksDB storage

CodeVetra v4 uses RocksDB exclusively. Earlier v2 releases used
PostgreSQL; install v4 and follow the source-rebuild migration below.

CodeVetra stores each project's graph and agent state in its own
`.codevetra/data` RocksDB database. RocksDB **11.14.0** is compiled into the
Rust executable through the pinned `rust-rocksdb` binding. There is no database
server, Docker requirement, SQL runtime, or selectable PostgreSQL backend.

## Ownership and concurrency

Use one database per project, shared by every command serving that project.
RocksDB permits one primary process. On macOS/Linux, an MCP owner exposes a
same-user private Unix socket so other CLI/MCP clients reuse that primary.
Clients never bypass its lock by deleting files. Cross-process owner routing
is currently Unix-only; on Windows, close the existing primary before opening
another command for the same project.

Opening a project creates missing storage only for commands that ask for an index:
`index`, `admin init`, `watch`, `install`, `db migrate`, `serve --mcp` and
`sync-if-dirty`. Queries and maintenance such as `status`, `embed` and `db prune`
open existing storage only. If it is missing, or was removed after the command
started, they report that and do not create it again. The same applies to a server
that can only read. See
[exit behavior](CLI-REFERENCE.md#exit-and-error-behavior).

A linked Git worktree uses the storage of its main checkout and gets its own only
through an explicit `index` or `admin init`.

On Unix, native admission requires state and data directories owned by the
current effective user. It makes owned directories private (`0700`), including
existing directories, and refuses foreign ownership and symlinks. Owner routing
checks the state directory, socket, and peer against the actual effective user.

Native index attempts also share a per-user set of file locks in
`~/.codevetra/index-slots`. The locks limit concurrent index jobs across
project owners, independently of the RocksDB primary and snapshot leases.
The OS releases the locks on process exit. Leave the files in place.
Readers continue using complete revisions while writers wait or publish.
See [owner memory](PERF-TUNING.md#owner-memory).

Four dedicated foreground storage workers isolate native blocking calls from
Tokio. Admission bounds jobs and bytes, and reserves capacity for reads during
writes. The CLI reserves 512 MiB of pending request buffers; the lower-level
worker default is 256 MiB. These are admission limits, not total RSS ceilings.

One process shares a four-shard LRU block cache across its project primaries.
Read-only catalog validation runs without a block cache. Refusing a newer
generation contract leaves the store unchanged and adds no blocks to the
process cache. The last primary close releases the cache.
Overlapping library opens must agree on cache capacity. The
default soft target is 64 MiB. `CODEVETRA_ROCKSDB_MEMORY_MIB` sets the
target for the block cache only. It holds data blocks, SST indexes and
Bloom filters. Level-zero metadata has no special pin. Large blocks and pinned
entries can take a shard above its target, so a full cache can still
admit a read or a newly flushed table.

Each database has its own write-buffer manager for all its column families.
It accounts for memtables separately so a write in one database cannot
reserve another project's cache space. Its target is half the configured
cache size up to 32 MiB per database. As in v4.0.16, twelve projects at
the default can hold 384 MiB in memtables alone. A writer waits for its own
database to flush or compact when RocksDB throttles it. Idle databases retain
their memtables without blocking other projects' writes or opens. Ordinary
slowdowns do not count toward auto-sync capacity suppression. The WAL and
publication fences apply to every batch as before.

Allow RAM for all projects' live memtables, batches crossing a target,
table readers, filter construction, iterators and request buffers. Read-only
WAL replay cannot flush recovered data. See [owner memory](PERF-TUNING.md#owner-memory)
for measurements and tuning.

In the [twelve-project comparison](PERF-TUNING.md#lookups-after-publication),
the databases held 120.19 MiB of memtables after publication. Charging
them to the shared cache pinned all available space and caused 6,504 index
misses over 48 lookups. With separate accounting the same lookups recorded
zero index misses.

Each graph view reuses at most four point-read iterators tied to its exact
immutable snapshot. Every lookup re-seeks and checks the logical key and
published revision. Each iterator remembers the most recent sequence's
publication check in its own snapshot. Read budgets include adjacent
records inspected while seeking a missing key.

Paged table and posting scans share one range-iterator slot on the graph view.
The iterator is released when its range is exhausted or replaced, or when the
view drops. Interleaved multi-page scans on different prefixes can displace
each other's iterator. Resuming then reopens the range and seeks the same
exclusive cursor on the same snapshot. Row and byte allowances, deadlines,
cancellation, and the order of results apply to every continuation. Scans leave
data blocks out of the shared block cache. Forward scans with an upper
bound use RocksDB's automatic readahead. A versioned graph key can inherit
an older value, so a lookup still seeks across versions.

Exact state reads for vectors and artifact readiness use pinned MultiGet
with one native result owner per batch. The engine can reuse the memtable
search path between keys. CodeVetra marks a batch sorted only after checking
the encoded keys. The 128-key and 8 MiB limits, transaction-local overrides
and input order still apply.

Graph queries check the requested generation when they acquire the snapshot.
A publication during a single query leaves its pages and results tied to the
admitted generation. A later request using that old generation receives a
generation conflict. Status rechecks the live publication when joining its
separately admitted reads and before returning the assembled response.

Status counts each declaration once for file inventory, summary coverage and
roles. An empty artifact scope index proves that every candidate role and
summary lookup would miss in that snapshot. Numerical readiness uses the Rust
parse counts collected during the project file summary. Requested biomarker
rows and their full totals come from the same stored relation. Only status
and dedicated biomarker reads may use a superseded head. They return its
original generation and explicit stale provenance even if only an auxiliary
input changed. Current-only consumers continue checking the full input fingerprint.

Each publication commits a bounded metadata record with the current pointer.
It counts successful publications and records the last change to each of up
to 64 indexed paths (8 KiB of names). The detector head records its publication
count and the sequence at which that counter began. This lets changed-file evidence survive normal graph pruning without
pinning historical graphs. Older stores need no rebuild. A missing baseline
or evicted path makes the history explicitly partial. If an older writer
skipped recording a publication, the next writer preserves the known count
and starts a partial path list. An undecodable history record starts a new
counter. This leaves publication and findings available and prevents counts
from different windows being compared. Both gaps set `changedFilesTruncated`
for older findings. The next completed refresh sets a new baseline.

The concurrent inventory and readiness workers can retain both per-file maps
until their results are joined. Per status request, the file inventory charges
up to 32 MiB for file entries and their path and language bytes. Declaration
counts can add 131,072 distinct file IDs, another 32 MiB at the inventory's
256-byte accounting rate. The two maps together therefore represent up to
64 MiB of modeled workspace. Language aggregates, readiness accumulators, and
the shared RocksDB block cache have separate budgets. Actual process memory
also depends on allocator and hash-table overhead.

The ignored `measure_compacted_status_and_review_scans` database test times
both read shapes against the same flushed, compacted graph. Each sample
reopens the database with a cold block cache. The test reports time, native
iterator opens, SST index bytes read, and cache bytes still pinned after the
view is dropped. Run it with
`python3 scripts/rust-dev.py test --locked -p codevetra-db --lib measure_compacted_status_and_review_scans -- --ignored --nocapture`.

Async calls carry deadlines and cooperative cancellation through queue wait
and execution. A WAL sync already in progress cannot be interrupted safely;
the owner retains that work and reports its actual commit outcome. These Rust
async APIs do not enable Linux io_uring or RocksDB native AsyncIO.

## Graph publication and freshness

The metadata record `last_failed_generation` retains a diagnosed failure
and its ordering against publication. A measured generation bound adds
`capacity` with the first rejected charge, stage limit and up to three
languages by admitted source bytes. File-local admission preserves the
normalized input in `location.path`. Older records without measurements
remain readable. Retry counters and timers belong to the running watcher.
Reopening storage never restores them from this record.

Typed graph format 2 stores each symbol's PageRank and sampled betweenness in
a separate eight-byte versioned record. A full rebuild compares declaration
contents and scores independently. Reads join both records under one immutable
revision. Structural inventory and coverage scans read declarations directly
under their original row budgets. Format 1 snapshots retain their inline scores. The next full
publication upgrades the layout atomically.

Private graph staging batches append to the WAL. The synchronous seal makes
all preceding batches durable before the independent synchronous commit moves
the current pointer. Standalone staging calls retain synchronous acknowledgement.
All staging column families share WAL-enabled writes and RocksDB's automatic
WAL flushing. Staging issues no manual WAL or column-family flush. The crash
regression exits the child process before or after publication and reopens the
store while the operating system and its page cache are still running. Its
scope is process-crash recovery.
`index --format json` reports newly encoded graph-version bytes in
`changed_bytes`. Status retains the publication's total under
`project.snapshot.current.changed_bytes`. WAL framing, metadata writes,
compression and compaction affect physical device writes separately.

Canonical extraction, identities, and generation digests remain deterministic.
Revisions store only changed records; packed adjacency blocks support bounded
graph traversal. Generation-scoped name postings seek directly to simple or
qualified declaration names, with the existing Unicode case/filter semantics
applied before limiting results. Old manifests and graphs too large for the
admitted posting workspace use bounded symbol scans; `name_index_version`
reports this derived capability without changing the canonical digest. Publication atomically changes the current revision pointer
with synchronous WAL durability. Snapshot readers see a complete revision and
remain protected while obsolete versions are collected.

The watcher uses a 150 ms quiet window for supported-source changes, coalesces
bursts, and retries bounded failures. After one complete build in the same owner,
proven local edits can reuse the validated graph and publish sparse file
replacements. Declaration, resolution, clone and policy
changes retain full reconciliation; see [freshness tuning](PERF-TUNING.md#freshness). Status still compares the live supported source with the
published generation. Each generation also stores the Git commit and uncommitted
paths its sources came from, as optional metadata outside the generation digest.
A running watcher does not prove freshness: require `codevetra status .` and a
real query to report current evidence. A source edit
during indexing is reported explicitly and schedules another reconciliation.
Use `--no-auto-sync` on a host only when intentionally keeping it quiescent.

For autosync across MCP sessions, use `codevetra service start --project-path .`
on macOS or Linux. Each canonical project has a private registration and uses
the same native owner IPC as a foreground watcher. The owner drains work and
parks after its idle window. `service status` reports registration, loaded
state, running state and IPC availability. Use `service disable` to park
immediately and `service uninstall` to remove the registration.

## Migration and first use

```sh
codevetra db migrate --to rocksdb --project-path . --format json
codevetra doctor . --format json
codevetra status . --format json
codevetra find ProjectRuntime --project-path . --format json
```

Migration rebuilds graph facts from the current checkout, verifies destination
freshness and retrieval, and only then records `storageBackend: "rocksdb"`.
It preserves unrelated project configuration and all old PostgreSQL files,
containers, and volumes. It does not copy PostgreSQL-only notes, sessions,
embeddings, or generated artifacts. Keep legacy state if those records matter;
there is no SQL importer in this checkout. `storageBackend` is a completed
migration marker, not an engine-selection switch.

New projects can run `codevetra index .` directly. Doctor reports native
capabilities separately from index freshness, model readiness, registration,
and live MCP transport. Re-running an unchanged index should skip publication.

### Engine updates and rollback

A CodeVetra release can include a newer RocksDB. It opens an existing store in
place, without a rebuild or a migration command. The store format version and the
RocksDB table format are separate from the engine version, and neither changed
between RocksDB 11.12.0 and 11.14.0. RocksDB 11.12.0 can therefore open, read and
write a store that 11.14.0 has written.

The generation contract limits rollback, not the engine. Once a newer CodeVetra
has indexed a project under a newer contract, an older executable cannot read
that generation or publish after it. V40 has this effect for v4.0.16 and earlier,
which report `RocksDB stored value violates its revision contract`.

Later releases recognize a newer contract before they open the store for writing.
Every command then fails with `written by a newer CodeVetra (contract V<n>)` and
changes no file in the store, `index --force` included.

To keep a way back, before an upgrade:

1. Stop the project owner and its agent hosts.
2. Copy the whole `.codevetra` directory.
3. Replace the executable, then index.

To roll back, stop the owner again and move the current `.codevetra` directory
aside. Then restore the copy and the older executable. Without a copy, see
[Troubleshooting](TROUBLESHOOTING.md#an-older-executable-cannot-open-a-project-after-a-rollback).

## Usage and bounded maintenance

```sh
codevetra db usage --project-path . --format json
codevetra db prune --project-path . --keep-superseded 2 \
  --maximum-deletions 4 --maximum-cascade-rows 10000 \
  --confirm prune-old-generations --format json
```

Usage reports allocated/native file bytes, WAL, SSTs, memtables, and pending
compaction. Logical record bytes are a different measure from disk allocation.
RocksDB automatically flushes and compacts its LSM tree. Deleting obsolete
logical versions does not promise immediate filesystem reclamation.

Successful index and no-op reconciliations attempt bounded graph, parse-cache,
and auxiliary cleanup. Reports preserve deferred work and phase errors; inspect
them before repeating explicit maintenance. Current snapshots and their
required record versions remain protected. Auxiliary orphan cleanup uses a
grace period and persisted markers so successive batches can resume.

The former `db start`, `stop`, `backup`, `restore`, `upgrade`, `import-v1`,
`derived-index`, and SQL compaction commands are retired. Never copy a live
RocksDB directory as though it were an atomic backup. A supported online
checkpoint/restore command is not implemented in this checkout.

## Retrieval and capacity limits

Exact and graph queries use native keyed records. BM25 uses atomic field-aware
postings and corpus statistics with bounded forward records for document
updates and deletion. Legacy generations or a document exceeding the optional
vocabulary workspace use complete corpus search. The candidate workspace is
32 MiB and exhaustion remains explicit. Statistics cover the complete corpus;
result limits do not change ranking. Fuzzy name lookup seeks past each token's
document suffix to the next distinct token. It reads the matching posting
lists using only the name counts. All indexed flavors merge posting lists
in document order and keep compact candidates for scoring with exact
document frequencies. Only a candidate overflow requires replaying those
lists. Replay shares the same snapshot, deadline and remaining read budget.
Only the best results are hydrated from that snapshot.

Semantic search retains exact cosine scoring. A single optional packed corpus
of at most 64 MiB and readiness results are fenced by generation, model, vector
writes, and summary writes. Snapshot-scoped native MultiGet batches cold vector
reads; oversized or busy cache builds use bounded streaming. There is no HNSW
index or engine AsyncIO claim. Both search paths fail explicitly on row, byte,
or time exhaustion and never search only an arbitrary prefix.

Native BM25 uses `k1 = 1.2`, `b = 0.75`, and token weights of four for
qualified names, one for code, and two for natural text. It retains complete
identifier tokens plus snake-case or camel-case parts, uses corpus-wide
weighted document lengths, and breaks equal scores by stable document ID.
Its ranking can differ from ParadeDB's per-field scorer. The frozen source
corpus keeps the same facts and digest; its native ranking pins are checked
against independently calculated corpus statistics.

This removes PostgreSQL service/WAL/index overhead but does not establish a
universal speedup. Common-term search and high-cardinality semantic workloads
need measured native indexes before stronger scaling claims are justified.
Use paired identical-corpus benchmarks for comparisons with PostgreSQL.
Historical PostgreSQL benchmark reports under `v2/benchmarks/` remain historical.

See [migration](v2/ROCKSDB-MIGRATION.md), [performance](PERF-TUNING.md), and
[architecture](v2/ARCHITECTURE.md) for the implementation and verification scope.

Projects with an explicit `maxGenerationBytes` always use complete generation
admission, including the parse and resolve stages, for changed source.
