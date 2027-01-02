# RocksDB 11.12.0 store

A small project store written with rust-rocksdb 0.54.1 (RocksDB 11.12.0). The test
`store_written_by_rocksdb_11_12_opens_reads_and_publishes` in
`src/rocks/engine/tests/upgrade.rs` opens a copy, reads its three generations,
publishes a fourth and opens it again.

Generation 1 is in bottom-level Zstd tables, generation 2 in LZ4 tables and
generation 3 only in the write-ahead log.

| File | Why it differs from a live store |
| --- | --- |
| `*.wal` | The write-ahead log. RocksDB names it `*.log`, which this repository ignores |
| `CURRENT`, owner marker | Left out. The test writes them, so Git cannot change their line endings |
| `IDENTITY`, `LOG`, `OPTIONS-*` | Left out. RocksDB does not need them to open a store, and they can contain local paths |

Table properties record the name of the writing host. `write_sample` sets it to
`fixture`, so no real host name is stored.

To add a store for a later engine, build the test module with that engine, call
`write_sample` with a directory outside the repository, and copy the files from
its `.codevetra/data` directory under these rules. Keep this directory unchanged.
