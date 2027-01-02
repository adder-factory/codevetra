# Performance and freshness tuning

This guide covers CodeVetra v4 and its native RocksDB backend.
Published PostgreSQL benchmarks remain historical; they do not prove native
performance. See [storage](STORAGE-BACKENDS.md) for exact limits and commands.

## Measure the user-visible result

Measure source edit to current-query latency, not only initial indexing time.
Record source size, admitted files/facts, dirty-file count, workers, build
profile, machine, sample count, median/p95/max, peak memory, WAL/SST bytes, and
compaction backlog. Verify each query's generation and exact freshness.

Run cold initial indexing, unchanged no-op indexing, one-file edits, batched
edits, deletes, concurrent readers/writers, and repeated replacement/retention.
Include common-term BM25 and semantic queries at real document/vector counts.
A failed or stale sample stays a failure; do not time only successful requests.
Use the same corpus and operations for PostgreSQL/RocksDB comparisons.

## Workers and storage admission

`codevetra index . --workers 4` selects extraction parallelism (1..16).
Begin with defaults; extra workers can increase memory, I/O, and compaction
pressure without improving latency. Canonical counts and digests must remain
identical across worker counts.

Storage uses four dedicated foreground workers and finite task/byte admission.
Writes leave worker capacity for reads. All projects and column families
in a process share [one native block cache](#owner-memory). Each database has
its own write-buffer manager. Admission reservations
are not a process RSS cap. Raising `maxGenerationBytes` does not raise every
independent native storage budget or eliminate global extraction working sets.

Native state reads derive their time budget from the caller's remaining original
request deadline before admission. Queue time counts against that deadline;
nested requests can shorten it and cannot renew it. Default state requests keep
their thirty-second limit, and every single storage call is admitted with at
most five minutes. Only a whole index operation may span up to two hours; each
storage call inside it still receives at most five minutes from its own
submission.

A parse stage writes its extraction cache through one queue bounded at 64 MiB
of queued and in-flight payload bytes, with a 512-entry channel (about 768
entries alive counting the batch being written): whatever accumulated while
the previous batch was being written becomes the next cache batch, so one
durable sync covers many files instead of several syncs per file. An interrupted batch leaves only marked, invisible rows for bounded
cleanup. Cancellation and row, byte, workspace,
and write limits remain enforced independently.

## Freshness

Keep the source watcher enabled on the project owner. Its default 150 ms quiet window coalesces
bursts, with a two-second maximum coalescing interval; indexing failures retain backoff and diagnostic state. `sync-if-dirty`
provides an explicit hook/CLI reconciliation. Require fresh status and real
find/context evidence after editing; server liveness alone is insufficient.
Keep benchmark output outside the indexed checkout so evidence files do not
continuously invalidate the graph being measured.

The existing project writer retains one bounded canonical graph after a complete
build. For up to 16 changed supported-language files of at most 256 KiB each, it tries a
conservative local replacement. It re-extracts changed files and compares all
resolution inputs, declaration identities and source spans. An accepted edit
reuses unchanged topology and centrality, validates all replacement relations,
recomputes the complete canonical digest, and stages only changed file records.
`incremental_files` reports how many files used this path; zero means a full
build or an unchanged index. The retained graph shares the admitted canonical
allocation and is released before a full rebuild.

This path currently covers edits such as literals, numerical evidence and
same-span documentation when they preserve call resolution and clone analysis.
New/deleted files or declarations, changed calls/imports, shifted spans,
ambiguous clone changes, SCIP overlays, extraction-policy changes, forced
rebuilds and missing/corrupt extraction cache entries use full reconciliation.
A configured `maxGenerationBytes` selects the complete builder, which measures
all parse, resolve, and reduction stages against that custom ceiling.
A new owner has no warm graph until its first complete build. Neither the
150 ms debounce nor the local replacement guarantees sub-second publication
for every edit or project size.

Large graphs can prepare lossless 64 KiB publication blocks under the existing
native task reservation. This reduces retained storage input without changing
the canonical digest, extraction ceiling, 32 MiB sorting workspace, 4 MiB staging
batches or 512 MiB pending pool. Rows can span blocks and keep their independent
record/batch limits. Packed inputs release their full canonical tables before
storage admission and do not warm the sparse local-edit cache; subsequent
changes use complete reconciliation. Preparation is included in the supervised
`copy` stage, with the original cancellation signals and deadline policy.

Each publication checks the complete live source before and after the write.
Query freshness reuses settled observations within the project owner. An
exact-name lookup checks the live source against the generation that supplied
the returned page. A generation change discards that attempt's freshness
observation. The retry observes source again after reading its own page.
Fuzzy, intent and semantic find report the freshness observed before retrieval.
A source edit or publication during retrieval can supersede that label.
A batch of symbol excerpts shares one source observation.

On Unix a directory listing can be reused when its device, inode, size,
modification time and status-change time match and both times preceded the
original scan by more than two seconds. Each directory has its own stamp.
Moving a file across directories refreshes both parents. Every observation
reloads Git, repository, parent and project ignore rules and the Git tracked
set. The cache holds names and source-policy decisions made independently of
those rules. Replacing the project policy or its limits starts a new observation.

Each full or query walk validates inherited ignore rules. When an entry needs
standard matching, directories share the repository's loaded rules for that
observation. Local rules are released when the walk leaves a sibling. A
CodeVetra rule that re-includes a directory can start a matcher there.
Closing freshness checks reload the rules from disk.

Directory reuse relies on POSIX directory timestamp behavior. Creating, deleting
or renaming an entry must update its parent's modification or status-change time.
Some overlayfs, FUSE and network mounts can expose unchanged or cached directory
times after an entry changes. A lagging file-server clock can also make a recent
change appear older than the two-second window. On such a checkout, set
`"reuseQueryDirectoryListings": false` in `.codevetra/config.json`. Each query
then reads directory entries from the filesystem, including during closing
checks. The default is `true`. File-content hash reuse has its own stamp checks.
Indexing, sync and publication verification always perform full discovery.

The owner charges up to 16 MiB for listings within its 64 MiB modeled source
observation budget. A directory costs 256 bytes plus its native path. Each
child entry costs 128 bytes plus its name and, for a file, its normalized path.
A retained file hash costs another 192 bytes plus its normalized path. Entries
outside the budget remain eligible for discovery. Platforms without reliable
inode and change times use full reads.

A discovery walk keeps at most 10 directories open. In a deeper tree it reads the
remaining entries of the shallowest open directory into memory, closes it and
continues, so a deep tree costs memory for those names instead of file
descriptors. Every file is still found. The number is fixed and needs no tuning.
The remaining entries are then opened by full path; the
[dependency audit](v2/DEPENDENCY-UPDATE-2027-01-01.md#directory-traversal) says
what that means when a directory is replaced during a walk.

Multi-step queries keep a request-local inventory of the directories used by
the original search. Source capture, layer analysis, navigation and a closing
drift check revisit those directories with fresh ignore matchers. A newly
eligible subtree or a different admitted path set invalidates the observation.
Git verifies its tracked input separately. If a committed tree proves the same
index paths they can be replayed. Staged or otherwise unproven indexes are
read again. The directory inventory charges 160 bytes plus the native path per
stored directory occurrence, within the existing discovery path-memory limit.
Optional tracked names use up to 16 MiB per query. Git tree proofs use local
objects and disable replacement lookups. Unsupported Git versions, replacement
refs and unproven indexes use the original tracked-file query. Ambiguous Unix
path spellings use up to 16 MiB of temporary ordering data per walk. Exhausting
that allowance selects the original sorted walk and preserves the result
manifest's file and byte limits. A query that needs a second
fence reports unavailable evidence if it could not retain a complete inventory.

Every observation checks live file sizes. An unchanged file below plain
directories can reuse its hash when its device, inode, size and both timestamps
match a settled pre-read stamp. A requested excerpt always reads the file.
Coarse timestamps on a filesystem whose clock lags the host by more than the
window, or delayed timestamp updates on a long-lived writable memory mapping,
can hide an edit. Indexing, publication verification and auto-sync status use
full discovery and read the source again. Optional post-index model and structural
enrichment has a separate completion time from the base graph. Measure the
watcher's structural edit-to-current-query latency separately from an explicit
admin job's enrichment completion.

Full scans can restart an incomplete source observation at most twice under the
original deadline and cancellation. A query retry uses its recorded directory
inventory. If a membership or policy change invalidates that inventory, indexed
reads with `allowStale: true` return their admitted generation with stale
freshness. A strict indexed read that requires current evidence returns
`not_ready`. The generation fence still applies. An invalidated inventory has
no verified live digest or excerpts. Context downgrades its packet and response
when a requested code window observes a change. Import classification and
rename planning report `source_changed` when the caller admits stale evidence
and the live corpus can no longer verify their results.

## Space and reclamation

Use `codevetra db usage --project-path . --format json` before attributing
space to records. Logical graph bytes, native allocated bytes, SSTs, WAL,
memtables, and pending compaction represent different quantities. Repeated
revisions store record changes and retain snapshot-visible versions. Bounded
pruning removes obsolete versions; LSM compaction reclaims physical files later.
Inspect deferred maintenance and phase failures before repeating a batch.

Completed graph retention records its last reserved revision, retained floor,
and keep policy in the same durable transaction as its final progress. Repeated
maintenance of an unchanged graph returns a complete zero-work report without
rescanning fact versions or syncing another WAL batch. New reservations,
policy changes and unfinished cursors invalidate reuse; live writers and
expired-writer cleanup still pass through the original fences. Mutable notes,
sessions and other feature state do not force a graph rescan. Parse-cache and
auxiliary retention remain independent and continue their bounded maintenance.
Partial scans bind their starting reservation and keep progressing while new
reservations arrive. At the end of a pass, a changed or unknown watermark
starts another traversal, so failed writes behind a saved position are
collected before completion can be reused without starving later records.

## Current retrieval limits

Exact symbol-name lookup uses generation-scoped postings when their workspace
fits the admitted budget; older or oversized graphs use bounded scans. Exact
file lookup currently scans file records. Packed graph adjacency uses keyed
native records. BM25 persists field-aware term postings and exact corpus
statistics in the same publication as its documents. Forward records remove
obsolete terms on replacement or deletion. Legacy generations and documents
whose vocabulary exceeds the optional workspace select complete bounded corpus
search. Common terms still require reading all matching postings; the candidate
workspace remains 32 MiB. The canonical graph digest is unchanged by this
optional index.

Vocabulary maps share the configured workspace with live table sort entries or
sparse replacement data. Old vocabulary keys stream from the bounded encoded
record, including after lowering the workspace policy; only the new vocabulary
map allocates. Insufficient remaining workspace selects the complete scan.

Semantic readiness and a packed vector corpus are cached by exact generation,
model identity, vector epoch, and summary epoch from the same native snapshot.
The owner retains at most one optional 64 MiB corpus, with one builder. Native
MultiGet loads vector batches under that snapshot, with a native soft value
limit and an 8 MiB limit on copied values. Warm queries retain exact cosine
scoring and stable ID ties. A busy or oversized cache uses the bounded exact
streaming path. Model, summary, vector, and generation changes invalidate the
corresponding evidence; there is no readiness TTL or HNSW claim.

Readiness retains an eligible packed corpus during its existing validation pass,
then publishes the complete report and corpus under the same input fence. The
first vector query can reuse those validated values. Incomplete, corrupt,
cancelled, or exhausted validation discards the partial allocation and releases
the single builder permit; the 64 MiB cache bound is unchanged.

Source-only freshness scans can hash four files concurrently, with at most four
8 MiB source buffers and bounded observation queues. Reduction preserves the
original path order and manifest digest. Captured source windows and larger
files use serial hashing. A complete index can reuse a bounded manifest from its
initial hash scan instead of repeating discovery and source reads. Parsing and
publication still verify source identities and the complete source fences.

## Owner memory

On an 8 GB host serving about a dozen projects, start with both concurrency
limits at 1 and a 64 MiB RocksDB cache target per process. Use the same home
and host slot setting for all CodeVetra processes.
Park unused watchers. Reserve memory for the OS, each active RocksDB instance
and any local model services.

| Setting | Default and range | Work it bounds |
| --- | --- | --- |
| `CODEVETRA_OWNER_HEAVY_READS` | 1, valid 1–4 | Concurrent `find` scans by `content`, `env`, `sql` and `build` in one owner, including cached projects |
| `CODEVETRA_HOST_INDEX_SLOTS` | 1, valid 1–4 | Concurrent automatic and explicit native index jobs across processes sharing one user's host state |
| `CODEVETRA_ROCKSDB_MEMORY_MIB` | 64, valid 8–4096 | Soft target in MiB for the shared block cache only. It holds data, SST index and Bloom filter blocks across all projects in one process. |

**Cache savings require one central server process owning several projects.**
Twelve projects routed through the same `serve --mcp` owner share a 64 MiB
target. One watcher process per project saves nothing from sharing. Twelve
watchers have twelve independent targets totaling 768 MiB. See
[central server](CENTRAL-SERVER.md#sharing-an-8-gb-host).

Set the budget on the process opening the stores and restart it. Unset uses
64 MiB. An invalid or out-of-range setting produces one warning on stderr
and uses 64 MiB. Verify `autoSync.rocksdbMemoryMiB` in status. Remove the
override and restart to roll back. No reindex is required.

The four-shard cache evicts blocks under pressure. Its capacity is a soft
target, so a large SST index can still load when other blocks are pinned.
Memtables use no cache space. This keeps a project's writes from reserving
space that other projects need for [lookups after publication](#lookups-after-publication).

Each database has a separate write-buffer manager across its column families.
Its target is half the configured cache size, up to 32 MiB **per database**.
As in v4.0.16, twelve open projects can retain up to twelve times the
per-database target in memtables (12 × 32 MiB = 384 MiB at defaults),
in addition to the shared cache. Idle projects can retain memtables too.
A batch can overshoot the target, and writers can wait for their own
database to flush or compact. Smaller settings can increase reads and flush
frequency. Allow additional memory for table readers, filter construction,
iterators, request workspaces and extraction.
See [RocksDB memory pressure](TROUBLESHOOTING.md#rocksdb-memory-pressure).

The scan queue honors the caller's cancellation and deadline. If the
deadline expires in the queue, wait one second after `owner_busy` and retry
the scan. An individual project still admits one scan at a time, with up
to eight workers, 1,000,000 bytes per file and 256 MiB of source in total.
Lookups and model calls bypass scan admission. Indexing does not reserve
read slots. Readers can use the last complete snapshot during a build.

An index waits for a slot within its existing operation deadline. The
watcher can leave the queue on shutdown without consuming a failure
attempt. An admitted publication still drains before shutdown. Independent hosts,
different user homes and older executables have separate budgets. A higher
slot count can increase peak memory. The cache budget leaves the working
set of a single large publication and total RSS outside its scope.
The multi-gigabyte OOM on a repository of about 24,000 files has not
been reproduced. If a rebuild
alone exhausts memory, review the source set and `maxGenerationBytes`.
A smaller ceiling can refuse publication. Always check freshness after a
capacity failure.

Managed services and `watch --managed-log` write source-free records in
`.codevetra/logs/watch.log`. Group records by `operationId` within one
watcher run. A record names the starting scan or index stage before work
begins. Index records also report waiting and completion. An `owner_read`
reports the scan code and samples RSS after releasing its permit. It logs
a new high for that scan type. `auto_sync` and `explicit_index` sample
about every 50 ms during the index, recording increases in each stage's
peak. `peakRssKiB` reports sampled process RSS and `stagePeakRssKiB`
groups index samples by stage. A null peak means no sample yet. Brief
peaks can escape sampling. Concurrent operations observe the same process,
so adding their values would double count memory.

To reproduce the comparison, run the ignored
`concurrent_content_scans_and_auto_sync_peak_rss` test in the CLI's
`rocks_owner` target with output capture disabled. It generates 128 Rust
files totaling 64 MiB, samples the watcher PID for one search, concurrent
searches and an automatic publication, and verifies completed scan bytes.
`CODEVETRA_RSS_CLIENTS` accepts 1 through 5 and defaults to 5.

One unoptimized macOS run on this corpus measured 94,096 KiB peak RSS
for one scan, 102,560 KiB for five concurrent requests and 240,416 KiB
for automatic publication. All five requests scanned the full 64 MiB.
The same host measured 87,040, 89,824 and 233,008 KiB respectively
before owner admission. Publication dominated both runs. Measure the actual
repository before sizing a production host.

### Measuring the shared cache

Use the unoptimized test profile and default settings. Run the database
library test `measure_cache_under_project_pressure` alone with
`--ignored --nocapture`. It writes six 2 MiB values per project
across twelve open projects, flushes them and checks all 144 MiB on readback.
On the same macOS host, the per-project caches retained 154,175,892 bytes
in total. The shared block cache with separate memtable accounting retained
**56,645,749 bytes** (54.02 MiB), a 63.3% reduction in cache charges.
The exact charge varies with how the blocks fall across shards.

The CLI `rocks_owner` tests sample the owner PID. The original per-project
cache and the shared control (A) were measured one test at a time. The
production design (B) ran with the other ignored owner tests at default
thread counts. These single runs show the scale of owner RSS. The
[three-run comparison](#lookups-after-publication) isolates the accounting
choice on a common read path.

| Test | Workload | Original peak RSS (KiB) | Shared A (KiB) | Shared B (KiB) |
| --- | --- | ---: | ---: | ---: |
| `concurrent_content_scans_and_auto_sync_peak_rss` | One project, one 64 MiB scan | 87,088 | 87,808 | 97,856 |
| Same test | Five concurrent requests for 64 MiB scans | 92,240 | 92,048 | 104,976 |
| Same test | Automatic publication after one edit | 230,832 | 236,496 | 240,496 |
| `concurrent_project_lookups_peak_rss` | One owner, 12 projects of 128 files and 4,096 declarations each, 48 name and BM25 lookups, four at once | 169,968 | 164,288 | 167,856 |

The owner tests show no consistent reduction in total RSS. The managed
watcher's stage records put publication highest in all three runs, at
230,672, 236,448 and 240,496 KiB respectively.

To isolate cache sharing, a separate control ran the same 48 concurrent
lookups with the new read path and a fresh four-shard cache per project.
It took 1,358 ms and peaked at 166,032 KiB. The shared four-shard control
(A) took 1,405 ms. These times include IPC and RSS sampling. One pair cannot
isolate cache lock contention from other timing variation.

### Idle memtables and publication time

The ignored database library tests `measure_idle_memtables_after_publication`
and `measure_idle_memtables_after_flush` each open 12 databases and publish
once per project. Each generated graph has 4,096 files, symbols and search
documents, with 4,095 edges. Run each test alone in a fresh process with
`--ignored --nocapture`. The tests sum the same `memtableBytes` estimate as
`db usage` and sample process RSS after all projects are idle. These
measurements used the shared cache with memtable reservations (A).

| Median of three unoptimized macOS runs | Idle memtables | Idle process RSS | Total validation and publication time including any flush |
| --- | ---: | ---: | ---: |
| Normal engine flushing | 201,523,200 bytes (192.19 MiB) | 256,256 KiB | 14.224 s |
| Synchronous flush after each publish | 196,608 bytes (0.19 MiB) | 113,072 KiB | 15.164 s |

A forced flush reduced idle RSS but slowed the twelve publications by
6.6%. The flush calls alone took a median 542 ms in total. CodeVetra
leaves flushing to RocksDB. The 64 MiB cache target cannot bound idle
memtables across many projects. Check each project's usage before adding
more projects to the same host.

### Lookups after publication

The 4,096-file graph above fit entirely in memtables. A pilot saw zero SST
bytes and zero block misses, so it could not measure block reuse. The
lookup test uses one 8,192-file graph per project with one symbol and one
search document per file. RocksDB flushes during publication. The test
keeps all 12 databases open without a manual flush or a reopen. The
remaining memtables totaled 126,025,728 bytes (120.19 MiB) in every run.

Four readers at a time run one exact name lookup per project, then one
BM25 search per project, and repeat the pair for 48 lookups. Both use
`module_0::inspect` and check the result. Times cover native reads only,
excluding publication and client IPC. Counters are the sums of per-database
RocksDB ticker deltas across those 48 lookups. Scans that bypass cache
insertion can still count data misses. Zero filter misses alone cannot
establish that a lookup used a Bloom filter.

Three fresh processes per design ran on the same macOS host in the
unoptimized test profile. Peak RSS is the highest lookup-phase sample
across the three runs, sampled about every 20 ms. All other columns show
medians. Cache usage includes its pinned subset. Each shared cache counts
once, and the per-database row sums twelve caches. All three use a 32 MiB
write-buffer target per database. **CodeVetra uses B**. The two controls,
A and C, reserve cache space for memtables. The environment setting
cannot switch between designs.

| Cache and memtable accounting | Median lookup time (ms) | Peak RSS (KiB) | Cache bytes | Pinned bytes | Index misses | Filter misses | Data misses |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| A · Shared cache, charged memtables | 960.463 | 285,120 | 129,017,739 | 129,017,739 | 384 | 0 | 6,864 |
| **B · Shared cache, separate memtables** | 925.191 | 286,368 | 7,642,935 | 87 | 0 | 0 | 6,096 |
| C · Per-database cache, charged memtables | 911.258 | 284,592 | 136,661,540 | 129,018,696 | 0 | 0 | 6,096 |

In A, memtable reservations pinned all 129,017,739 cache bytes before
and after the lookups, exceeding the 64 MiB target. A recorded 384 index
misses in every run and took 5.40% longer than C. B recorded zero index
misses and took 1.53% longer than C.

B's highest sampled RSS exceeded C's by 1,776 KiB (0.62%). This difference
was smaller than the spread of C's three peaks, 276,672 to 284,592 KiB
(2.9%). Median peaks for A, B and C were 265,328, 286,272 and 281,648 KiB.
Separate accounting preserves room for blocks while the memtables remain
resident. The cache savings do not imply the same reduction in RSS.

To reproduce, leave `CODEVETRA_ROCKSDB_MEMORY_MIB` unset. Run each
ignored database library test alone in a fresh process three times,
rotating the starting design between rounds. Use
`cargo test --locked --all-features -p codevetra-db --lib <test> -- --ignored --nocapture`
with each of the following names.

- `measure_published_lookups_shared_charged`
- `measure_published_lookups_shared_separate`
- `measure_published_lookups_private_charged`

### Snapshot reads

The database library test `measure_snapshot_point_and_batch_reads` checks
all returned values. In five unoptimized samples, median time for 4,096
file lookups fell from 43.24 to 38.96 ms as native publication checks
fell from 4,096 to one. For 256 batches of 128 ordered state keys, the
median fell from 27.67 to 21.11 ms with batch-owned pinned results and
memtable lookup reuse. Measure your own workload before setting latency
targets.

## Persistent autosync and longer workloads

Headless watchers run independently of MCP stdin. On macOS and Linux
`service start --project-path . --idle-exit 30m` starts a background watcher
on demand. Once source and client activity cease for the idle window, it
finishes admitted work and releases its memory and primary lease. Resume it
with `service start`. Check `service status` for the manager's running state,
and `.codevetra/logs/watch.log` for the last idle exit or sync failure.
The macOS LaunchAgent uses the background process type.

`autoSync.recentFailures` retains the latest 16 redacted failure events even
after recovery. `failureActive` distinguishes a current retry condition from
historical `lastErrorCode`, `lastCleanupFailureCode`, and `lastFailureAt`.
`lastIndexProfile` retains preparation, pipeline, per-stage, history, and total
timings from the latest successful index/no-op. These exclude debounce and the
subsequent query's source verification and transport time.
When `sourceManifestReused` is true, preparation includes complete discovery
and byte hashing; the pipeline starts with admission of those observations in
the read stage and does not report a second discover stage. XML declaration-role
hints remain global resolver inputs, so changing a MyBatis template role selects
complete reconciliation.

Run the sustained native workload explicitly:

```sh
cargo test --locked --release -p codevetra-cli --test rocks_owner \
  sustained_headless_owner_mixed_edits_and_mcp_readers -- --ignored --nocapture
```

Its default duration is 30 minutes. It mixes literal and Python body edits,
file/declaration additions, deletion, renames, and call-topology changes, with
three real MCP readers. It samples storage and failure history every minute,
measures edit-to-current MCP evidence, verifies each added/deleted declaration,
rename path and changed call target, and fences every cycle by changed generation,
source revision and content digest after completed autosync. It drains the owner
and compares the final graph with a forced cold rebuild. `CODEVETRA_MIXED_SOAK_SECONDS` accepts
10..7200 seconds for explicit harness validation or longer runs. A short harness
run does not count as sustained performance or storage evidence.

The frozen worker matrix and concurrent freshness tests are correctness and
workload-specific performance evidence. They are not proof of a universal
speedup or of unlimited graph capacity.

Direct `codevetra index` and `sync-if-dirty` publish the base graph and requested
history through one native owner. Their behavior is the same when a project service already owns
RocksDB. The owner request explicitly sets `baseOnly: true`; it does not start a
summary or classification sweep. MCP admin index/sync keeps its existing
structural enrichment by default. `enrich: false` skips configured model work;
`baseOnly: true` explicitly skips both structural and model enrichment. Optional
phase failures remain visible in the admin job, and a direct CLI cannot silently
render such a failed tail as a complete index report.

Structural file and module summaries save in atomic batches of at most sixteen
scopes with a combined 1 MiB input bound. Each batch streams the graph once,
collecting selected-scope inventory and bounded evidence together, then checks every
digest and preserves current model summaries before committing. A stale member
rejects the complete batch. Job status and cancellation bypass durable trace
initialization and recording so an unrelated state writer cannot hold their
acknowledgements behind trace I/O.

Structural role rules stream at most 320 declarations per native cursor page.
They read declaration metadata without loading source documents. The cursor is
pinned to its generation and producer model, advances through cached pages,
and rejects continuation after a publication. Saves from these pages require
the same generation and preserve a current judged role saved after page selection.
The rules commit at most sixteen roles per atomic native batch, with a combined
1 MiB input bound; one invalid member rejects the batch before publication.
Model-backed role sweeps retain their priority-ordered,
source-rich candidate API.

`codevetra admin status` returns one observation of a running or terminal job.
It does not wait for completion or cancel the observed job when the observer
exits. Commands that start jobs keep their polling and cancellation ownership;
`admin cancel` waits for the requested cancellation to drain.

Project status reads inventory and language totals together, and summary and role
counts together, each pinned to the observed generation. Artifact scope and value
lookups use native batches of at most 32 keys, with the existing physical read,
workspace and response-byte bounds. This avoids repeated scans and reduces the
number of large storage reservations waiting for admission. A failed aggregate
names its static phase, elapsed time and redacted failure category; a changed
generation cannot be reported with counts from a different publication. After
all aggregates and rollups finish, a bounded current-pointer read checks the
original generation under the original request deadline and cancellation. A
concurrent publication rejects the response with a conflict instead of mixing
generations or restarting the request.
