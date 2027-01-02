# Rust build and test workflow

CodeVetra already separates ownership into 11 Cargo workspace members. Work on
the owning crate first, then run the complete gates before merging. Adding
crates solely to increase the count can increase linking and coordination cost.

Install the checksum-pinned prebuilt tools before the first build:

```sh
python3 scripts/setup-build-tools.py
python3 scripts/rust-dev.py nextest run --locked -p codevetra-domain
python3 scripts/rust-dev.py nextest run --locked -p codevetra-extract
python3 scripts/rust-dev.py clippy --locked -p codevetra-indexer --all-targets --all-features -- -D warnings
```

The installer checks SHA-256 and executable versions before replacing tools.
The reviewed versions and platform assets are in `scripts/build-tools.json`.
It needs Python 3.11 or newer and downloads release binaries instead of building
another toolchain. Windows uses `python` in place of `python3`.

All members inherit the workspace lints. A discarded `DropGuard` is an error.
Bind the guard for the lifetime of the work it protects. Clippy requires
`since` and `note` on deprecated items.

## Cache placement on the development Mac

Cargo home, Rustup home and this checkout's `target` are on the mounted
`/Volumes/RUST CACHE` drive. Keep them there. Do not create replacement Rust
caches on the main drive when the volume is absent. The checkout-local policy
also puts compiler caches, downloads, Linux build caches, staging and compiler
temporary files on that drive. Configure or re-establish the policy with:

```sh
python3 scripts/setup-build-tools.py \
  --require-volume '/Volumes/RUST CACHE' \
  --cache-root '/Volumes/RUST CACHE/codevetra-build'
```

This records the mounted volume UUID in ignored `.codevetra/build-tools-local.json`.
It validates the existing Cargo, Rustup and target paths; it does not move or
delete them. Local macOS builds require this explicit policy; a missing policy
is an error. The runner rejects an absent/replaced volume, escaping cache
symlinks, target/output overrides or inline configuration that could redirect
artifacts. A new worktree needs its own external target
directory and the same explicit volume policy. Share the compiler cache, not
one Cargo target directory between unrelated active checkouts.

Use `scripts/rust-dev.py` for local Cargo builds and tests. The runner checks
normal macOS memory pressure, admits one build per cache root, limits Cargo
and tests to two workers, owns its compiler server, and terminates that server
and the Cargo process group on cancellation or deadline. Its default deadline
is one hour (maximum two). Unix runs also sample aggregate descendant RSS and
stop above 8 GiB. This sampled guard is not a kernel memory limit; formal
verification must continue through the separate cgroup-limited
`scripts/verify-formal.sh` supervisor. Never run Kani or Verus directly on the
Mac. Hosted CI uses each runner's explicitly restored ephemeral cache.
On Unix, a compiler-server wrapper and Cargo retain the admission lock: killing the
supervisor cannot admit another build while those processes are still alive.
Inspect surviving owned work before retrying; never delete the lock file.
The owned server's idle timeout exceeds the admitted command deadline by
30 seconds, allowing long tests while keeping orphaned idle servers finite.

## Compiler caching

The repository Cargo configuration wraps Rust and native C/C++ compilers with
sccache, including RocksDB and grammar builds. Local compiler-cache storage is
capped at 8 GiB; CI uses 2 GiB. Cargo target artifacts have their usual lifecycle
and are not included in that compiler-cache cap.

The same configuration sets `AWS_LC_SYS_USE_SYSTEM = "0"`, so the HTTPS
cryptography library is compiled from the locked source even when the machine has
a compatible system copy. It needs only the C compiler that the other native
dependencies use: no CMake, Go or NASM.

That setting is a default for local builds. An `AWS_LC_SYS_*` variable in your
shell overrides it, and a target-specific form such as
`AWS_LC_SYS_USE_SYSTEM_aarch64_apple_darwin` has priority over the plain one. To
see what a build uses, list the variables and check the executable:

```sh
env | grep '^AWS_LC_SYS_'
scripts/verify-bundled-aws-lc.sh target/release/codevetra
```

Release builds remove every inherited `AWS_LC_SYS_*` variable and then set
`AWS_LC_SYS_USE_SYSTEM=0`. The release audit fails when the executable does not
contain the pinned AWS-LC version.

Normal local incremental Rust builds remain enabled. sccache 0.23 passes those
through; it caches eligible non-incremental libraries and C/C++ objects. CI
disables incremental compilation to use the shared compiler cache. Binaries,
procedural macros and crates needing system linking are not Rust cache hits.
Checkout paths and `CARGO_MANIFEST_DIR` are retained in keys, so a cache hit
cannot silently substitute a fixture path from another worktree. See the
[pinned sccache Rust limitations](https://github.com/mozilla/sccache/blob/v0.23.0/docs/Rust.md).

Ubuntu unit, quality, and native jobs share the same dependency-cache key and
fallback namespace. A workspace version bump changes the exact key but still
reuses compatible native build artifacts from the previous main cache. Cargo
fingerprints and compiler-cache inputs invalidate changed sources, dependencies,
and toolchains. Cache restoration never substitutes for executing the complete
tests, and the existing job deadlines and concurrency limits remain enforced.
The quality job remains the sole publisher of this Ubuntu cache after its
required checks pass.

Linux release builds persist registry, toolchain, target and compiler caches
under a key containing architecture, exact compiler and build-image digest.
Inside the bounded Linux release container, Rust uses Cargo's persistent target
cache and C/C++ uses sccache. Rust sccache is explicitly disabled there because
version 0.19 hashed Rust inputs through a blocking pool without a
configurable thread limit, which exhausted the 256-PID budget. Other builds
retain Rust sccache, except for Windows release builds described below. A real
compiler probe checks this split, native cache hits
and changed-input behavior; reaching the container's PID limit fails the build.
They stage public source without copying private graph or Git state, check for
source changes before publishing artifacts, and retain all archive/privacy
and Debian runtime checks. Identical public snapshots reuse a staged timestamp
bound to their content and executable permissions; changed snapshots must be
newer than cached artifacts. This avoids unnecessary binary rebuilds while
preserving [Cargo's source freshness checks](https://doc.rust-lang.org/stable/nightly-rustc/cargo/compiler/fingerprint/index.html#mtime-comparison).
Clock skew or filesystem precision that prevents proving freshness is an error.
A local Docker endpoint with cgroup v2 is required;
build containers have 4 GiB RAM, no swap, two CPUs, 256 PIDs and a 55-minute
deadline. A surviving build container fences the next run until inspected.

Windows release builds invoke Cargo without Rust compiler wrappers and reuse
Cargo's persisted target artifacts. The scoped build helper preserves compiler
flags, MSVC discovery, concurrency, and path remapping, and restores inherited
wrapper settings on success or failure. Windows CI requires error 206 when a
raw command exceeds the system limit. It then builds the fixture with sccache
0.23.0 and with the release helper in separate output directories. Both probes
must compile with the final flag intact past the 32,767-character limit and
execute successfully.

## Release paths

The release profile sets [`trim-paths = "all"`](https://doc.rust-lang.org/cargo/reference/profiles.html#trim-paths)
so even a direct Cargo release build remaps Rust source paths in objects and
diagnostics. A diagnostic can therefore name a path that an editor cannot
open directly. Development and test builds keep local paths for debugging.
Aborting on panic and stripping symbols still leave source locations in
the executable.

For distribution, the release helpers also map private roots such as runner
and temporary directories. They cover both slash styles and drive-letter
cases on Windows, set native compiler prefix maps for C and C++, and keep
the Windows linker from embedding the full PDB path. The final executable
must still pass the platform privacy audit. Keep debugger path maps
(`*.trim-paths.json`) out of archives because they contain local paths.

## CLI completion dependency

The exact `clap_complete` pin protects all four shells from unreviewed changes
to the [`unstable-dynamic` engine](https://docs.rs/clap_complete/latest/clap_complete/engine/fn.complete.html).
Even a patch update can change its API or the candidates returned to a shell.
On each bump, rerun the dynamic completion unit test and both `cli_surface`
suites. They check command aliases, option values, cursor handling and the
PowerShell `--new-word` path.

```sh
python3 scripts/rust-dev.py nextest run --locked -p codevetra-cli -E 'test(/dynamic_completion|cli_surface::/)'
```

## CLI release packaging

The native release builders run the staged version's `codevetra man` to
generate `share/man/man1/codevetra.1` on every platform. The exact archive
allowlists include this one page for the full public CLI. Generation uses
the same command tree as help and requires no project, index, build script
or external roff tools. It adds no step to ordinary development builds.

## Test execution

```sh
python3 scripts/rust-dev.py nextest run --locked --workspace --all-features --profile ci
python3 scripts/rust-dev.py test --locked --workspace --all-features --doc
```

Nextest runs individual tests in separate processes with two concurrent tests,
zero retries and a five-minute per-test deadline. Process/owner suites share
a one-test group. The explicitly selected 30-minute soak retains a 35-minute
deadline. Ordinary runs still skip ignored tests; CI's separate native live,
fault, determinism and soak commands remain required. Doctests always run
separately because nextest does not execute them. `cargo test-fast -p <crate>`
is a convenience alias; on the development Mac prefer the guarded runner.

CI restores and saves the existing Rust dependency/target cache and includes
the build-tool manifest in its cache key. Hosted CI keeps temporary files in
the runner's temporary directory outside the checkout, so Git test fixtures
cannot accidentally discover the parent repository. Tool and workflow contract tests
protect the unfiltered nextest suite, separate doctests, resource settings,
asset integrity and external-volume admission.

CI job time limits are 1.5 times the longest measured run with a cold
dependency cache, rounded up to five minutes. A dependency update changes
`Cargo.lock`, so the next run rebuilds most of the workspace from the fallback
cache. On `main`, the shared Ubuntu cache is saved only after the ordinary
tests pass. A limit below the cold run would therefore keep the cache cold.

| Job | Longest measured run | Limit |
|---|---:|---:|
| All-feature workspace unit tests | 29.5 min (about 16 min compiling; the rest runs about 3,500 tests) | 45 min |
| format + clippy + rustdoc + unit + RocksDB-only | 21.6 min | 35 min |
| Windows checks (clippy is the longer one) | 24.1 min, and one cold clippy run passed 25 min before it was cancelled | 40 min |
| RocksDB native shards (operations is the longest) | 61.6 min (including the 32-minute serial owner soak) | 95 min |
| Linux x64 Debian 13 release build | 33.9 min | 55 min |

The macOS compile check's longest run is 15.2 minutes, within its 25-minute
limit. The longest runs were measured across the pull requests and `main`
pushes that followed a `Cargo.lock` update. Warm runs of the Windows checks
take about 3 minutes. Nextest's per-test deadlines still stop a hung test long
before a job limit. A workflow contract test pins the unit, quality and Windows
limits.

## Linux linking

The reviewed Rust compiler already uses LLD by default on x86_64 Linux.
ARM Linux explicitly uses Clang with LLD; install both when building directly
on Linux. The release container installs them. macOS keeps Apple's linker and
Windows keeps its MSVC toolchain.

The pinned installer also supports `--tools mold wild` on Linux. To compare
them against BFD and LLD using the actual optimized CLI objects, set
`CODEVETRA_BENCHMARK_LINKERS=1` when invoking `scripts/build-linux-rust-release.sh`
with its usual pinned image arguments. The comparison runs three sequential
links per candidate, smoke-tests every successful output and records timings
in the persistent Linux cache's `linker-comparison.json`. It keeps the LLD
artifact for the normal archive/privacy/runtime gates. An alternative linker
must pass those gates and demonstrate a measured benefit before becoming the
default; installing a tool alone is not evidence of a faster build.
