# Dependency update — 2026-11-28

[Documentation home](../README.md) · [Dependency audits](../RELEASES.md#dependency-audits)

The v4.0.10 dependency update selects Rust 1.100.1 with edition 2024. All 92
direct registry dependencies in the production workspace and both in the
separate Shuttle workspace select their latest non-yanked stable releases.
The production lockfile upgrades 34 packages and adds one. The Shuttle
lockfile upgrades 19 packages.

## Rust crates

| Package | Previous | Selected | Lockfile |
| --- | --- | --- | --- |
| arrayvec | 0.7.8 | 0.7.9 | Workspace |
| blake3 | 1.8.7 | 1.8.8 | Workspace |
| bstr | 1.13.1 | 1.14.0 | Workspace |
| bytes | 1.12.1 | 1.12.2 | Workspace |
| cc | 1.11.2 | 1.12.0 | Both |
| clap | 4.6.7 | 4.6.10 | Both |
| clap_builder | 4.6.7 | 4.6.10 | Both |
| clap_derive | 4.6.7 | 4.6.9 | Workspace |
| clap_lex | 1.1.1 | 1.1.2 | Both |
| constant_time_eq | 0.4.2 | 0.6.2 | Workspace |
| find-msvc-tools | 0.1.15 | 0.1.16 | Both |
| form_urlencoded | 1.2.2 | 1.2.3 | Workspace |
| globset | 0.4.21 | 0.4.22 | Workspace |
| hashbrown | 0.17.1 | 0.17.2 | Both |
| hyper | 1.12.0 | 1.13.0 | Workspace |
| ignore | 0.4.34 | 0.4.35 | Workspace |
| jiff | 1.0.0 | 1.0.3 | Workspace |
| jiff-core | 1.0.0 | 1.0.2 | Workspace |
| jiff-static | 1.0.0 | 1.0.3 | Workspace |
| notify | 8.2.2 | 9.0.0 | Workspace |
| owo-colors | 4.4.0 | 4.4.2 | Shuttle |
| pin-project | 1.1.13 | 1.2.0 | Shuttle |
| pin-project-internal | 1.1.13 | 1.2.0 | Shuttle |
| pin-project-lite | 0.2.17 | 0.2.18 | Both |
| regex | 1.13.1 | 1.13.2 | Both |
| regex-automata | 0.4.18 | 0.4.19 | Both |
| regex-syntax | 0.8.11 | 0.8.12 | Both |
| rust-librocksdb-sys | 0.49.0+11.12.0 | 0.49.1+11.12.0 | Workspace |
| rust-rocksdb | 0.54.0 | 0.54.1 | Workspace |
| sha2 | 0.11.1 | 0.11.2 | Workspace |
| smallvec | 1.16.5 | 1.16.6 | Both |
| toml_edit | 0.25.19+spec-1.1.0 | 0.25.21+spec-1.1.0 | Both |
| toml_parser | 1.1.5+spec-1.1.0 | 1.1.7+spec-1.1.0 | Both |
| url | 2.5.8 | 2.5.9 | Workspace |
| walkdir | 2.5.0 | 2.5.1 | Both |
| xxhash-rust | Added | 0.8.21 | Workspace |
| zerocopy | 0.8.63 | 0.8.66 | Shuttle |
| zerocopy-derive | 0.8.63 | 0.8.66 | Shuttle |
| zeroize | 1.9.1 | 1.9.2 | Workspace |
| zstd-sys | 2.1.3+zstd.1.5.7 | 2.2.0+zstd.1.6.0 | Workspace |

PR #238 requested clap 4.6.9, Jiff 1.0.1, regex 1.13.2 and regex-syntax 0.8.12.
The newer clap and Jiff patches include those updates. BLAKE3 1.8.8 also moves
its internal constant-time comparison dependency to 0.6.2. CodeVetra uses the
same BLAKE3 and Jiff APIs. [PR #238](https://github.com/adder-factory/codevetra/pull/238)

The latest published Rust RocksDB binding, 0.54.1, bundles RocksDB 11.12.0.
Upstream RocksDB has released 11.13.2. Selecting that engine requires a
compatible binding release. Zstandard moves to 1.6.0 via zstd-sys 2.2.0.
The shipped notice contains the published license texts for the new versions.
The BSD-2-Clause exception in the dependency policy applies to zstd-sys 2.2.0
alone. [Rust binding](https://crates.io/crates/rust-rocksdb/0.54.1) · [Bundled engine](https://crates.io/crates/rust-librocksdb-sys/0.49.1+11.12.0) · [Upstream engine](https://github.com/meta/rocksdb/releases/tag/v11.13.2)

Tree-sitter 0.27.2, its local ABAP compatibility facade, and all grammar
versions retain their existing pins. There are no changes to the frozen v1
corpus, alignment tables, storage format v1, or generation digest version V36
in this update. The separately keyed parse cache incorporates the compiler
manifest and lockfile, so its fingerprint changes.

### File watching and license review

notify 9.0.0 retains the recursive native and polling watcher APIs used by
CodeVetra. Its event types come from notify-types 2.3.1. CodeVetra owns the
debounce loop. When a backend signals missed events, the dispatcher handles
the rescan flag before filtering by event kind or path, reloads the source
filters and wakes the existing project-wide sync worker. Pathless rescans
share the one-slot queue and the same debounce, cancellation and retry limits
as other source changes. [notify 9 migration guide](https://github.com/notify-rs/notify/blob/notify-9.0.0/docs/UPGRADING_V8_TO_V9.md)

notify requires xxhash-rust for its polling backend's optional file-content
comparison. Version 0.8.21 was published on November 15, has a 24,141-byte
crate archive and declares no normal dependencies. The license exception is
limited to this package and exact version. [Published crate](https://crates.io/crates/xxhash-rust/0.8.21) · [Dependency manifest](https://docs.rs/crate/notify/9.0.0/source/Cargo.toml)

The Open Source Initiative approved the Boost Software License 1.0 (BSL-1.0).
The Free Software Foundation recognizes it as a permissive, GPL-compatible
free software license. Distributors of source copies must retain the
copyright notices and license. Compiled CodeVetra binaries have no notice
obligation under BSL-1.0. The archive includes the verbatim license from the
checksummed crate in its existing third-party license bundle. [OSI license text](https://opensource.org/license/BSL-1.0) · [FSF classification](https://www.gnu.org/licenses/license-list.html#boost)

### Compatibility holds

- In the production graph, rust-rocksdb requires parking_lot 0.12 and its
  lock_api 0.4, parking_lot_core 0.9 and redox_syscall 0.5 chain. Bindgen's
  clang-sys and cexpr dependencies require libloading 0.8 and nom 7.
  reqwest requires tower-http 0.6 and wasm-streams 0.5. Ring requires
  getrandom 0.2 and a target-specific windows-sys 0.52. The getrandom and
  mio branches also constrain r-efi and wasi. JNI macros retain syn 2.
- In Shuttle's graph, its scheduler crates require rand 0.8, rand_chacha 0.3,
  rand_core 0.6, rand_pcg 0.3 and getrandom 0.2. Bitvec requires radium 0.7
  and wyz 0.5. Criterion requires anes 0.1 and itertools 0.13.
  The macro crates still consume syn 2. Corosensei requires windows-sys 0.59.
  Target-specific parents in both lockfiles constrain windows-link,
  windows-targets and its architecture crates to their compatible series.

## Compiler, build tools and CI

| Pin | Previous | Selected |
| --- | --- | --- |
| Production and Shuttle Rust | 1.100.0 | 1.100.1 |
| sccache | 0.19.0 | 0.20.1 |
| cargo-deny-action / cargo-deny | 2.1.2 / 0.21.0 | 2.1.5 / 0.22.2 |
| cargo-llvm-cov | 0.9.1 | 0.9.2 |
| Verus | 0.2026.11.02.8bf68ee | 0.2026.11.22.1ce6a59 |
| Compiler libraries for Verus | 1.99.1 | 1.100.0 |

Both dependency audit jobs use commit `bb119f768ea239e765aeaef5769558d4f21213aa`,
which includes the 2.1.3 requested in PR #239. Cargo-deny 0.22 changed the
default scope of unmaintained advisories to direct dependencies. The workspace
contract checks that both policies explicitly include transitive dependencies.
Checkout 7.0.1, cache 6.1.0, upload-artifact 7.0.2, download-artifact 8.0.2
and attest-build-provenance 4.2.2 match their latest release commits.
[PR #239](https://github.com/adder-factory/codevetra/pull/239) · [Action release](https://github.com/EmbarkStudios/cargo-deny-action/releases/tag/v2.1.5)

sccache 0.20 restores Windows response-file handling for long rustc arguments.
The Windows regression requires a raw command above 32,767 characters to fail
with native error 206. It then requires both the pinned wrapper and the direct
release build to compile and execute a fixture whose final flag is required.
Separate output directories force both compilers to process the fixture.
[Upstream response-file fix](https://github.com/mozilla/sccache/pull/3026)

The five sccache archives were downloaded and hashed against the release
digests and checksum files. Cargo-nextest 0.9.152, mold 3.0.0 and wild 0.11.0
also matched their latest releases and every configured platform digest.
[Build-tool pins](../../scripts/build-tools.json)

Both new Verus Linux archives matched their published SHA-256 digests. Their
embedded version manifests identify Rust 1.100.0 on amd64 and arm64. The
sandbox installs that toolchain for Verus while production and Shuttle use
1.100.1. Kani 0.68.0, Rustup 1.29.3, Shuttle 0.9.10 and shuttle-tokio 1.0.0
remain current. Proof sources and resource limits retain their existing
contracts. [Rust release](https://blog.rust-lang.org/2026/11/27/Rust-1.100.1/) · [Verus release](https://github.com/verus-lang/verus/releases/tag/release%2F0.2026.11.22.1ce6a59)

| Image | Platform | Selected digest |
| --- | --- | --- |
| `rust:1.100.0-trixie` | amd64 | `sha256:1e626a07e55b67d7fe19de7a590519e0cf4b75cf3788b058fa75cf4d599d9b5a` |
| `rust:1.100.0-trixie` | arm64 | `sha256:5e152e7f94073f13c31dfe32c7ae396116ca0735eb1ae4096f62ea86a7d4de73` |
| `debian:13-slim` | amd64 | `sha256:ab3b3c8c5159eebfca4376430132d53c4d425f869c765ecbe47177a030da575d` |
| `debian:13-slim` | arm64 | `sha256:65d15c0ac2dd6639a130a05ffaf36b9d60697ef8d07125d79aecaaa9871bc97b` |
| `ubuntu:24.04` | Multi-platform index | `sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b` |

The Docker Official Images catalog published `rust:1.100.0-trixie` as its
latest Trixie builder on the audit date. The registry returned
`MANIFEST_UNKNOWN` for `1.100.1-trixie`. Both Linux builders use refreshed
platform digests and install and verify the exact compiler from
`rust-toolchain.toml`. Windows and macOS resolve the checkout toolchain.
[Official Rust image catalog](https://github.com/docker-library/official-images/blob/master/library/rust)

## Audit results

- All 361 distinct locked registry name/version pairs across 357 package names
  matched the published checksums and downloaded crate archives. None was
  yanked or declared an MSRV above Rust 1.100.1.
- A second Cargo resolution reported zero updates for both lockfiles. Both
  locked all-target, all-feature dependency trees and both lockfiles contained
  zero SQLite packages. The inheritance and dependency-direction contract
  passed for all 11 workspace members. Repository formatting passed.
- On the guarded release host, the integrated release tree passed formatting,
  workspace Clippy with `-D warnings` for all targets and features, rustdoc with
  `-D warnings`, the complete workspace test suite including the frozen v1
  parity oracle (2,928 passed), doctests, `cargo deny --all-features check` for
  the workspace and for `verification/shuttle` (advisories, bans, licenses and
  sources clean, including the `unmaintained = "all"` scope and both exact
  license exceptions), the workspace-dependency and release-workflow contracts,
  and every native live shard of `.github/workflows/v2-rust.yml`, including the
  frozen 1/2/4/8/16-worker corpus matrix and the index-scaling benchmark. Formal
  verification, platform builds and native Windows execution run in CI.
