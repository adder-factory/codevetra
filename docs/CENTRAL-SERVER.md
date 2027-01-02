# Central server

A laptop can run its coding agent against a source mirror on a Linux server. The server
owns the graph, watchers and optional model clients. The agent starts CodeVetra through
OpenSSH and exchanges MCP messages on the SSH process's standard input and output.

## Prepare the mirror

1. Install CodeVetra on the server and make `codevetra` available on the SSH account's
   noninteractive `PATH`. Configure an SSH host alias on the laptop, verify its host key,
   and verify that `ssh -T -o BatchMode=yes index-server codevetra --version` succeeds.
2. Use a one-way file sync from the laptop checkout to the mirror, for example from
   `/work/projects/app` to `/srv/mirror/app`. Include the source and the Git metadata
   needed by the review tools. Exclude `.codevetra/` and legacy `.cartograph/` state,
   client MCP registrations and client hooks. Each mirror owns its database, locks
   and sockets. Keep the server's project configuration in the mirror.
3. On the server run `codevetra index /srv/mirror/app`, then
   `codevetra status /srv/mirror/app --format json`. For continuous indexing between agent
   sessions, run `codevetra watch --project-path /srv/mirror/app --managed-log --idle-exit 168h` under the
   SSH account from a service manager that restarts it after any exit, for example a
   systemd unit with `Restart=always`. A watcher exits successfully once its idle window
   passes without source events or client calls: 30 minutes by default, at most 7 days
   (`168h`; the value takes `s`, `m` or `h`).
   A watcher registered with `codevetra service install` stays parked after such an exit.
   On Unix, SSH-launched MCP processes reuse that watcher through private same-user IPC.

## Check a systemd watcher

Run `codevetra status /srv/mirror/app --json` under the service account.
A system or template unit that invokes `codevetra watch` directly normally
shows `watcherService.registration: "unmanaged"` and `running: true`.
Compare `pid` and `idleExitSeconds` with the unit. A registered user unit
can remain installed while parked. In `codevetra service status`, the
top-level `running` refers to that managed unit. The nested
`watcherService.running` checks the project owner without starting it.

After a mirror outage, check `project.fresh` and `autoSyncSuspension`
before using the graph. Five capacity failures or five persistent index
failures with the same code pause fast retries. Writes to files already
admitted keep the slow schedule. Check `autoSync.nextRetryAt` on the owner.
Let the mirror settle and inspect `autoSync.recentFailures` for measured
bytes, the limit and large source groups. A new process retries on startup
and can hit the same limit again. See [capacity recovery](TROUBLESHOOTING.md#native-generation-reaches-its-capacity-bound).

## Sharing an 8 GB host

For about a dozen projects under one service account, start with
`CODEVETRA_HOST_INDEX_SLOTS=1` and `CODEVETRA_OWNER_HEAVY_READS=1`.
Use the same home and settings in service units and noninteractive shells.
Restart the owners after changing settings. The first limit serializes
automatic and explicit index jobs and automatic biomarker refreshes
across those processes. The second
allows one content or source-reference scan per owner. Multiple owners
can still scan at once. Lookups continue against the last complete
snapshot during indexing.

Keep `CODEVETRA_ROCKSDB_MEMORY_MIB=64` initially. **Cache savings require
one central server process owning several projects.** Route requests with
`projectPath` through one `serve --mcp` owner to share a single 64 MiB
cache target. One watcher process per project saves nothing from cache
sharing, even on the same server. Twelve watchers have twelve targets
totaling 768 MiB. The setting covers only the shared block cache for
data, SST indexes and Bloom filters.

Budget separately for memtables. Each database's write-buffer manager
targets half the configured cache size, up to 32 MiB. As in v4.0.16,
twelve open projects can hold twelve times that target (384 MiB at
defaults) even with one owner. Allow extra RAM for batches crossing those
targets, native metadata, concurrent requests, extraction and the OS.

Set the budget in the owner's environment, restart it and verify
`autoSync.rocksdbMemoryMiB` in `codevetra_status`. A proxy cannot resize
an existing owner's cache.

In the [lookup comparison](PERF-TUNING.md#lookups-after-publication),
12 projects retained 120.19 MiB of memtables after publishing. Separate
accounting avoided repeated index misses. The highest sampled RSS was
6,272 KiB (2.13%) below the per-database cache control, within the range
of that control's three runs. Use RSS and per-project `db usage` together
when sizing the owner.

The concurrency settings limit overlap. A single large publication can still exhaust
memory. The multi-gigabyte peak on a large repository has not been reproduced
in the [generated workload](PERF-TUNING.md#owner-memory). Leave memory for
RocksDB, the OS and local model services. Park unused watchers.

Use `--managed-log` on foreground watchers. Inspect
`.codevetra/logs/watch.log` and its rotated predecessor `watch.log.1`
for `owner_read`, `auto_sync` and `explicit_index`. Stage records precede
work, so an interrupted index leaves evidence of its last stage.
For `sync_failure`, `index_failure`, `embedding_failure` and
`biomarker_failure`, the warning
includes a typed `errorClass`, `stage` and a project-relative `path` when known.
Use `operationId` to locate the managed index stages. Watchers without a
managed log send warnings to stderr.
See [troubleshooting](TROUBLESHOOTING.md#memory-peak-or-oom-kill).

After a compatible watcher restarts, keep the MCP session open. On
`_meta.ownerChanged`, discard prior job and task IDs, delta cursors and source
handles. Check `codevetra_status` before starting work again. For
`owner_busy`, wait one second and retry only the source scan.

## Map checkout paths

In the server's `.codevetra/config.json`, map each absolute server prefix to the client's
corresponding prefix. Use `pwd -P` to get the server's physical checkout path. The suffix names the same files in both checkouts.

```json
{
  "pathMap": {
    "/srv/mirror": "/work/projects"
  }
}
```

With this configuration, a discovery result for `/srv/mirror/app` reports
`/work/projects/app`. A client can pass `projectPath: "/work/projects/app"` or find
`/work/projects/app/src/lib.rs` by path. Ordinary graph locations such as `src/lib.rs`
remain relative to the selected checkout and work on either machine. Server permissions,
routing allowlists, RocksDB identity and source freshness use the actual server checkout.

Filesystem arguments such as coverage `reportPath`, admin `dir`, SCIP `in`
and `out`, and review and file filters accept matching client prefixes.
Absolute checkout locations in reports use the client prefix in both MCP text
and structured content. SCIP reports give project-relative artifact names.
Coverage reports give ingestion counts. Index error locations, review changes
and file results use project-relative paths. Source excerpts, queries and
operator-supplied metadata preserve their literal text.

The owner loads one mapping for its client namespace, including explicitly routed
projects. Reopen the owner after changing the map. Up to 16 pairs are accepted.
Prefixes must be normalized absolute directories up to 4096 UTF-8 bytes, with a
directory below the filesystem root. Distinct prefixes must be disjoint on component boundaries across
both namespaces. A pair may map a directory to itself. Whole path translations also have a 4096-byte limit. Use forward slashes
in configuration, including for drive-qualified Windows client prefixes such as
`D:/work`. The drive letter matches in either case. Directory components keep
their configured case. Multiple clients sharing the same mirror share this mapping.

If a running owner cannot load the map, a request that supplies an absolute checkout
argument returns `invalid_arguments` with the configuration error. Run status
or admin doctor on the connected project without a path argument to inspect
`pathMapping.reason` and the stored generation. When a tool result contains
absolute server paths and the map cannot be loaded, its structured content
includes `pathMapping.state` set to `unavailable` and `pathMapping.reason`.
For non-diagnostic tools, a separate one-line MCP text block warns that the
paths use the server namespace. The primary Markdown or JSON result keeps its
usual format. The CLI prints the warning on stderr. A macro retains the warning
with the affected step, including when the step's output preview is truncated.

## Querying from another worktree

When a linked worktree shares an index, the main checkout owns auto-sync and
biomarker refreshes. Match `recentFailures` paths against the main checkout.
The files changed since a saved biomarker run and the worktree's live changes
are separate lists. See [biomarker provenance](MCP-USAGE.md#biomarkers).

A server that can read the worktree's files answers for a linked Git worktree
directly, see
[linked Git worktrees](MCP-USAGE.md#querying-a-linked-git-worktree). This
requires that the worktree exists on the server as a linked worktree of the
indexed repository. A central server cannot read a worktree that exists only on
the client's machine. Mirroring only the worktree's files is not enough either,
because Git registers a worktree by its absolute path in both directions: the
worktree names its directory below `worktrees/` in the repository, and that
directory names the worktree. Remote clients declare
their changes with `scope.changedPaths` instead, as follows.

Use the commit represented by the indexed checkout as the comparison base.
In the caller's worktree, a thin client can collect tracked differences and
untracked, nonignored files. Disabling rename detection includes both the old
and the new name. Run from the repository root.

```sh
git diff --no-renames --name-only -z "$indexed_commit" --
git ls-files --others --exclude-standard -z
```

Split the output on NUL, deduplicate, then send the project-relative names
relative to the indexed project root as `scope.changedPaths`. Preserve Git's exact case and Unicode normalization. For example, `["src/framing.rs","src/codec/"]`
covers an individual file and every file under the directory. Use directory
prefixes when the list would exceed the request bounds. The client is
responsible for supplying a complete comparison, including any uncommitted
differences in the indexed checkout if its commit alone is insufficient.

The server answers from its existing index. For single and batch
`codevetra_node` names, the server filters by kind, prefers exact case,
then uses changed paths to break ties. A changed file cannot displace a
unique exact-case match elsewhere. Read files marked `changed`
directly in the caller's worktree. Other file results keep their usual
evidence. Caller-only files have no indexed rows, so an empty caller or test
list cannot establish absence for the declared changes. See the request
and reply example in [MCP usage](MCP-USAGE.md#querying-an-indexed-checkout-from-a-different-worktree).

## Register the client

From the laptop checkout run

```sh
codevetra install --yes --target codex --remote index-server \
  --project-path /work/projects/app --remote-project-path /srv/mirror/app
```

The remote selection defaults to project-local installation. The SSH destination can
also be `user@host`. Configure ports, keys and jump hosts in the client's OpenSSH
configuration. To preview the entry, add `--print-config codex`. If the laptop has
the same `pathMap` in its project configuration, omit `--remote-project-path` to
derive the mirror from the client's canonical checkout. Without a matching prefix,
the default is the same absolute POSIX path on both hosts.

Reopen the agent and run `codevetra_status` and a file lookup against the mirror.
A fresh SSH registration performs registration and guidance setup on the client.
For an SSH-only project, subsequent project-local reinstalls and client upgrades
keep the SSH selection and skip local index setup. If the client
cannot resolve its host home through `HOME` or `USERPROFILE`, the upgrade
reports the incomplete inventory and checks the local watcher.
Upgrade the mirror separately, then reopen its owner and the client connection. Changing the destination with
`--remote` preserves ordinary server options such as the MCP profile. To switch
back to local operation, uninstall the project registration and install it locally.
Existing independently started watchers and previously installed Git hooks have
their own lifecycles.

## Disable optional tiers on the server

Set the process environment for the server-side owner. For example, when starting a watcher

```sh
CODEVETRA_DISABLE_TIERS=decision,rerank codevetra watch --project-path /srv/mirror/app
```

Set the same variable for noninteractive SSH launches that can become the owner. For a
service, configure its service environment and reopen the owner to apply the change.
Disabled tiers skip provider setup and credential resolution. An enabled tier can still
use its own credentials. The project configuration can be shared across hosts.

The comma-separated names are `embedding` (`embed`), `summarize` (`chat`), `local`,
`ask`, `classify`, `rerank` (`reranker`) and `decision`. An empty value enables the
project's normal tier selection. Unknown names, empty list items and settings over
128 bytes are configuration errors. A disabled tier takes precedence over endpoint/model
environment settings. A disabled summarize tier cannot supply a fallback.

CodeVetra does not ship a reranker image. Connect your own endpoint as described in
[Embedding, reranker and chat tiers](CONFIGURATION.md#embedding-reranker-and-chat-tiers).
