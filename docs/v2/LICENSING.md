# Native storage distribution notices

CodeVetra links RocksDB 11.14.0 through the `rust-rocksdb` 0.55.0 binding.
CodeVetra code remains MIT licensed. The executable also includes native
RocksDB, compression and AWS-LC cryptography libraries; their upstream terms
remain in force.

Each release archive contains exactly:

- `bin/codevetra` (`bin/codevetra.exe` on Windows)
- `LICENSE`
- `README.md`
- `ACKNOWLEDGEMENTS.md`
- `share/codevetra/NATIVE-STORAGE-NOTICE.md` (this document)
- `share/codevetra/THIRD-PARTY-STORAGE-LICENSES.txt`

## Dependency licenses

| Dependency | License | Use |
| --- | --- | --- |
| rust-rocksdb 0.55.0 | Apache-2.0 | Rust storage binding |
| RocksDB 11.14.0 | Apache-2.0 selected | Embedded database |
| LevelDB portions of RocksDB | BSD-3-Clause | Embedded database |
| LZ4 1.10.0 | BSD-2-Clause | Storage compression |
| Zstandard 1.6.0 | BSD-3-Clause | Storage compression |
| zstd-sys 2.2.1 | BSD-3-Clause AND BSD-2-Clause | Bindings and legacy decoders |
| lz4_flex 1.0.1 | MIT | Lossless publication blocks |
| xxhash-rust 0.8.21 | BSL-1.0 | Content hashing for notify's polling watcher |
| aws-lc-rs 1.20.0 | ISC AND (Apache-2.0 OR ISC) | Rust binding of the rustls cryptography provider |
| aws-lc-sys 0.48.0 (AWS-LC) | ISC, Apache-2.0, MIT and BSD-3-Clause parts | Native cryptography library |

The packaged license bundle reproduces the pinned database, compression,
xxhash-rust and AWS-LC license texts. The Boost Software License requires distributors of xxhash-rust
source to retain the copyright notices and license. Its notice requirement
exempts compiled object code, including the CodeVetra binary. [Boost Software License 1.0](https://opensource.org/license/BSL-1.0)

Disabled Snappy/bzip2/zlib features are not part of this
storage build. Other Rust dependencies retain their declared licenses and
remain subject to the strict dependency license/advisory gate.

The Rust binding is pinned to published version `0.55.0` in Cargo.toml, with
its registry checksum recorded in Cargo.lock. Build from
those reviewed sources and preserve notices when distributing the executable.

Release audits require the exact file allowlist, no private build-root paths,
no separate database-server/container artifacts, no SQLX/PostgreSQL or SQLite
runtime dependencies, and the pinned native engine in the dependency tree.
They also require the pinned AWS-LC code in the executable itself, because the
dependency tree is the same when a build links a system copy.
Compile, archive smoke, checksum, provenance, and independent review evidence
are required before a new release is published. Historical ParadeDB release
notices remain part of their original archives and release records.

Upstream sources:

- [rust-rocksdb](https://github.com/zaidoon1/rust-rocksdb)
- [RocksDB](https://github.com/meta/rocksdb)
- [LevelDB](https://github.com/google/leveldb)
- [LZ4](https://github.com/lz4/lz4)
- [lz4_flex](https://github.com/PSeitz/lz4_flex)
- [Zstandard](https://github.com/facebook/zstd)
- [aws-lc-rs](https://github.com/aws/aws-lc-rs)
- [AWS-LC](https://github.com/aws/aws-lc)
