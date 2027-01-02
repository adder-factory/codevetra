# Performance and freshness tuning

This guide applies to CodeVetra `v3.0.3` and its native RocksDB backend.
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

### Comparing Rust resolver revisions

For a paired measurement, copy the root `Cargo.toml`, crate manifests and
Rust files under `crates/` from one commit into an empty
`.codevetra/resolution-proof/source/`, preserving paths and omitting
`fixtures/` directories. Use the same snapshot and host for each revision.

```sh
python3 scripts/rust-dev.py test --locked --release -p codevetra-indexer --lib workspace_inventory -- --ignored --nocapture --test-threads=1
```

Run three times per revision. The test uses four workers for extraction and
times the resolve stage between the `resolve start` and `resolve end` markers.
Sample the printed process ID's resident memory during that interval. Report
median elapsed time and peak RSS separately from the modeled byte count and
the build runner's peak, which includes compilation. Each run writes
`.codevetra/resolution-proof/edges.tsv` with caller, target, site count and
provenance for `calls` and `implements`. Keep a copy per revision to compare
distinct pairs independently of provenance.

## Workers and storage admission

`codevetra index . --workers 4` selects extraction parallelism (1..16).
Begin with defaults; extra workers can increase memory, I/O, and compaction
pressure without improving latency. Canonical counts and digests must remain
identical across worker counts.

Storage uses four dedicated foreground workers and finite task/byte admission.
Writes leave worker capacity for reads. Native caches and memtables are shared
across column families, not multiplied by each family. Admission reservations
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

CodeVetra asks Git for the commit and the uncommitted paths of the indexed checkout
and stores them with each generation. That is three short Git commands, about 50 ms
together in a repository with 1,800 files on an Apple silicon Mac. They run while
the generation is written, so they rarely make an index slower. They are limited to
five seconds, and the index succeeds without them. An index that finds nothing to do
asks only if the commit is not recorded yet. Queries about a
[linked Git worktree](MCP-USAGE.md#querying-a-linked-git-worktree) use the record.
Such a query runs at most six Git commands and parses up to 200 changed files and
8 MiB, all within five seconds or half of the caller's remaining time. A worktree
over those limits is only marked. Give a long-lived worktree with more changes its
own index.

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
search. The canonical graph digest is unchanged by this optional index.

In CodeVetra v4, interactive BM25, fuzzy name and intent queries have fixed
bounds. The lexical channel of hybrid and context requests also uses the
term bound.

| Resource | Bound | What to do |
| --- | --- | --- |
| `lexical_query_terms` | 1 to 32 distinct lowercased terms including split identifier parts | Remove words or split a large task into focused queries. No terms are silently dropped to fit the cap. |
| `read_bytes`, `read_rows` | 192 MiB and 2,000,000 native rows per interactive lexical search | Use fewer or rarer terms. Try exact name lookup to avoid the vocabulary walk or a full corpus scan. |
| `lexical_workspace_bytes` | 32 MiB for candidate data, tokens, posting cursors, pages and ranking | Reduce the number of fuzzy expansions with a more specific name. |
| Native deadline | 30 seconds by default for interactive search, subject to earlier caller deadlines | Narrow the request before retrying. |

Fuzzy search seeks between distinct tokens across all indexed fields.
It reads postings of matching tokens, including body-only matches, but
scores only declaration names. Short parts such as `id` and `is` can match
many tokens within two edits. The read limit measures cumulative key and
value bytes, including vocabulary probes, posting pages, any replay and
the final document and symbol reads. Reducing the result count saves
hydration work but does not reduce the postings needed to rank correctly.

The scorer merges matching postings in document order and retains compact
counts while they fit. If they overflow the workspace, it completes the
frequency count and replays the merge on the same snapshot with the
remaining read allowance. The best scores stay in a bounded heap.
Very broad queries can still exhaust a read or workspace bound. The error
names the resource and suggests a next step. Full inventories cannot be
reduced by output filters. For `finding_computation`, another computation
is active and the request can be retried when it finishes.

The ignored database test
`fuzzy_and_common_word_search_over_three_hundred_thousand_documents`
publishes 300,000 documents with varied body identifiers and more than
192 MiB of metadata. With two edits for fuzzy search and a 100-result
limit, it measured the following cumulative reads. The largest query
used 62.2% of its byte allowance. Vocabulary size and posting density
vary by project, so document count alone cannot predict this cost.

| Query | Read bytes | Hits |
| --- | ---: | ---: |
| Fuzzy `zzqqxx` | 34,511,724 | 0 |
| Fuzzy `handler_1_1` | 125,245,636 | 100 |
| Fuzzy `get_user_id` | 106,710,841 | 100 |
| BM25 `handler` | 31,788,781 | 100 |

For declaration lookup, `codevetra node gate --kind function` filters by
kind before preferring exact case and then changed paths. Use a candidate
ID to avoid repeating an ambiguous lookup.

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

On an 8 GB host serving about a dozen projects, start with both limits at
1 and use the same home and host setting for all CodeVetra processes.
Park unused watchers. Reserve memory for the OS, each active RocksDB instance
and any local model services.

| Setting | Default and range | Work it bounds |
| --- | --- | --- |
| `CODEVETRA_OWNER_HEAVY_READS` | 1, valid 1–4 | Concurrent `find` scans by `content`, `env`, `sql` and `build` in one owner, including cached projects |
| `CODEVETRA_HOST_INDEX_SLOTS` | 1, valid 1–4 | Concurrent native index jobs and automatic biomarker refreshes across processes sharing one user's host state |

For tool calls forwarded over a Unix socket, the client sends its remaining
time in whole milliseconds, capped at 300,000 ms. Primary and cached project
listeners reserve up to 25 ms for socket transit, scheduling and the terminal
reply. The reserve is at most half the budget, rounded down. A 500 ms wire
budget allows 475 ms of work and a 1 ms budget keeps its full millisecond.

On one development Mac with two tests running at once (a queued scan and
native indexing), replies without the reserve arrived up to 4.741 ms after
the 500 ms client deadline in 200 runs. With the reserve, all 200 replies
arrived within the deadline, taking at most 487.277 ms. In separate
oversubscribed macOS runs, the scan passed 60/60 times at 42 test threads
and 60/60 at 28 test threads. The longest round trip in those runs exceeded
the 475 ms work budget by 5.2 ms. Linux and CI runners were not measured.

The 25 ms reserve costs less than 0.05% of the default 60-second MCP
budget. If transit takes longer than the reserve, the client's stop signal
can still arrive first. Explicit cancellation signals the owner immediately.
The client waits for the actual outcome of admitted work, including cleanup.

Time waiting for a scan slot counts against the owner's work deadline.
If it expires in the queue, the owner returns `owner_busy` even when it
observes cancellation at the same time. Earlier cancellation stops the
wait without a retry hint. On `owner_busy`, wait one second and retry the
scan. An individual project still admits one scan at a time, with up to
eight workers, 1,000,000 bytes per file and 256 MiB of source in total.
Lookups and model calls bypass scan admission. Indexing does not reserve
read slots. Readers can use the last complete snapshot during a build.

An index waits for a slot within its existing operation deadline. The
watcher can leave the queue on shutdown without consuming a failure
attempt. An admitted publication still drains before shutdown. Independent hosts,
different user homes and older executables have separate budgets. A higher
slot count can increase peak memory. No setting here reduces the peak of
a single large publication or caps total RSS. The multi-gigabyte OOM on
a repository of about 24,000 files has not been reproduced. If a rebuild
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

## MCP startup payload limits

A host puts the `tools/list` result into the model's context, or keeps it for its
tool search. Its size therefore costs context in the client in every session, not
memory in the server. Measure it with
`codevetra mcp-budget --profile <PROFILE>`; sizes are in characters of compact JSON,
and about four characters make one token.

| Profile | Tools | v4.0.16 | v4.0.17 | Change | Limit |
| --- | ---: | ---: | ---: | ---: | ---: |
| `full`, `core` | 36 | 99,561 | 80,785 | -19% | 86,000 |
| `read-only` | 29 | 88,871 (35 tools) | 62,478 | -30% | 66,000 |
| `review` | 18 | 88,871 (35 tools) | 45,222 | -49% | 48,000 |
| `coding` | 15 | 88,871 (35 tools) | 38,789 | -56% | 41,000 |

On a host that defers tools, the six tools loaded at startup take
19,863 characters in every profile, with a limit of 20,000. The server instructions
take at most 921 characters, with a limit of 3,000 that is added to each profile's
limit for the combined size. Every limit allows one more tool than the profile has.

The profile limits are the measured sizes plus about a tenth. They live in
`profile_limits` in `crates/codevetra-cli/src/mcp_budget.rs`, and both a unit test and
the `mcp-budget --check` step in continuous integration enforce them.

Before v4.0.17 the report printed a limit of 65,000 characters for every profile but
never compared the size with it, and the real list was half as large again. The list
of 36 tools cannot reach that value without losing arguments or validation:

| Part of the `full` list | v4.0.16 | v4.0.17 | Can it shrink? |
| --- | ---: | ---: | --- |
| Argument names, types, bounds and accepted values | 38,562 | 39,787 | No: this is the contract that validates every call, now for 494 arguments instead of 463 |
| Result schemas | 1,244 | 8,761 | No. Every tool with a structured result declares it, and clients check results against it. |
| Names, titles, behavior hints and loading hints | 5,936 | 7,620 | No: hosts choose and approve tools by them |
| Tool and argument descriptions | 53,819 | 24,617 | Partly |

The first three rows take 56,168 characters. That leaves 8,832 below 65,000, so
fitting would mean deleting more than half of the remaining descriptions. They average
46 characters for each tool and argument, and about 3,000 of them repeat numeric
bounds for [hosts that show simplified signatures](MCP-USAGE.md#argument-limits-and-recovery).
Three arguments that nearly every tool accepts (`projectPath`, `overlayPath` and
`scope`) take 6,600.

To stay within a limit, shorten a description and move the detail to
[tool and argument details](MCP-USAGE.md#tool-and-argument-details). Do not remove an
argument or a bound. Raise a limit only for a part that cannot be shortened, and
record the new measurement here.

## Persistent autosync and longer workloads

Headless watchers run independently of MCP stdin. On macOS and Linux
`service start --project-path . --idle-exit 30m` starts a background watcher
on demand. Once source and client activity cease for the idle window, it
finishes admitted work and releases its memory and primary lease. Resume it
with `service start`. Check `service status` for the manager's running state,
and `.codevetra/logs/watch.log` for the last idle exit or sync failure.
The macOS LaunchAgent uses the background process type.

For unchanged inputs, persistent index failures retry after 30 seconds,
1 minute, 2 minutes and 4 minutes. Five generation capacity failures or
five persistent failures with the same code pause the fast loop across
source revisions.
The next attempts wait **1 hour, then 6 hours, then 24 hours** after each
failure, capped at one attempt per day. These are policy choices. An hour
gives a busy source mirror time to settle. A second probe fits in the same
working day. A persistent oversize project costs only one daily build after
that. Each probe still needs the usual index slot and byte admission.

During either suspension, edits that only change file contents or sizes
preserve the deadline, backoff step and suspension start. A change to the
set of admitted paths or to effective project source settings, including
`maxGenerationBytes` and exclusions, re-arms fast retries on observation.
An event for `.codevetraignore` or legacy `.cartographignore` does so even
when the admitted files are unchanged.
A new watcher starts its own reconciliation and retry count.

The watcher still coalesces events and checks for missed changes every
30 seconds. A failed freshness check keeps the last known revision. If a
check fails at the retry deadline, the watcher checks again in 30 seconds.
`autoSync.nextRetryAt` gives the scheduled retry in Unix milliseconds.
The watcher compares it with the host clock, so a backward clock adjustment
can delay the retry until that time. The timer does not keep an idle watcher
alive. An explicit index can restore freshness before the deadline.

A capacity report shows the first rejected charge and its ceiling. Parse
retention and canonical output use `maxGenerationBytes`. The resolver and
validation working sets each have a separate ceiling of four times that
value. These are modeled allocations. Compare the top three admitted
languages by source bytes with the file counts to find generated inputs
worth excluding. See [recovery](TROUBLESHOOTING.md#native-generation-reaches-its-capacity-bound).

`autoSync.recentFailures` retains the latest 16 redacted failure events even
after recovery. `failureActive` distinguishes a current retry condition from
historical `lastErrorCode`, `lastCleanupFailureCode`, and `lastFailureAt`.
Each event keeps at most one validated relative path (4,096 UTF-8 bytes).
`transientReadFailures` counts edit-interrupted reads recovered during
the two existing full-scan retries or by a successful watcher check within
60 seconds of the first interrupted read. This allows the normal 30-second
retry and one reconciliation interval. Repeated failures do not restart the
window. A later success sets `retrySucceeded` but leaves the outage in `errors`.
Inspect `errorClass` for persistent failures before changing source policy.
`recoveredSourceChanges` records verification drift resolved on retry.
Two counters track pending reads and drift independently of the 16 retained
events. Such changes retain the existing source reconciliation limits.
A managed index warning shares its `operationId` with the stage records.
`lastIndexProfile` retains preparation, pipeline, per-stage, history, and total
timings from the latest successful index/no-op. These exclude debounce and the
subsequent query's source verification and transport time.
When `sourceManifestReused` is true, preparation includes complete discovery
and byte hashing; the pipeline starts with admission of those observations in
the read stage and does not report a second discover stage. XML declaration-role
hints remain global resolver inputs, so changing a MyBatis template role selects
complete reconciliation.

A historical biomarker response reports at most 64 distinct changed files
and 8,192 UTF-8 path bytes. The publication metadata record is capped at
64 KiB including JSON escaping. Older entries drop first. A partial window or
missing baseline sets `changedFilesTruncated`, as does a gap in publication
history. Refresh for current evidence.
`biomarkerAutoRefresh` defaults off. With an active watcher, configure
`publications` or `minutes` from 1 to 65,535. Either threshold can trigger
one bounded refresh after publication. The watcher waits for two seconds
without a publication and for automatic embedding catch-up to settle.
It then takes a host index slot under the 240-second default admin deadline.
The wait, computation, one retry if inputs change, and publication all
share this deadline. A newer publication cancels work, drains it before
releasing the slot and retains only the latest request. With the default
one slot, automatic refreshes and native indexing run one at a time.
Confirmed manual refreshes wait for the watcher's current sync and embedding
catch-up inside their requested deadline (240 seconds by default, 300 seconds
maximum). They use the single per-project detector admission.
If a computation is already running, check status when it finishes.
Read [configuration](CONFIGURATION.md#auto-sync-and-mcp-routing) for an example.

The isolated macOS test below publishes 64 generated Rust files with
4,096 analyzed symbols, then measures one due automatic refresh in the
unoptimized test profile. It samples process RSS with `ps` at 10 ms
intervals plus probe time. The measurement includes the open database and
warm index. It excludes indexing, the quiet window and embedding catch-up.

| One automatic refresh | Starting RSS | Sampled peak RSS | Duration |
| --- | ---: | ---: | ---: |
| Before host admission | 236,064 KiB | 256,240 KiB | 4,747 ms |
| With one available host slot | 242,784 KiB | 263,856 KiB | 4,626 ms |

These single runs illustrate process cost on this fixture. Sampling can miss
short peaks. The host slot limits overlap across projects, and the memory
required for any single run still depends on the project.

```sh
cargo test --locked --all-features -p codevetra-cli --bin codevetra -- \
  --ignored measure_automatic_biomarker_refresh --nocapture --test-threads=1
```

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
exits. When a CLI command starts a job through a Unix owner and a status
poll fails, the CLI checks the time left in whole milliseconds, as on the
wire. With 25 ms or less remaining, it requests cancellation of that job
on the same owner. `admin cancel` waits for the requested cancellation to drain.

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
