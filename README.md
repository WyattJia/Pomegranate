![](./image/pomegranate.jpg)

# Pomegranate(石榴)

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![CI](https://github.com/WyattJia/Pomegranate/actions/workflows/rust.yml/badge.svg?branch=develop)](https://github.com/WyattJia/Pomegranate/actions/workflows/rust.yml)

Pomegranate is a tiny and fast log-structured merge-tree written in Safe Rust (`#![forbid(unsafe_code)]`).

## Design

#### Memory Buffer & WAL

The memory buffer consists of one active `MemTable` and a bounded queue of immutable `MemTable` runs. Only one `MemTable` is active for writes at any time. Every write batch is appended to a CRC32-framed write-ahead log (`WAL`) before becoming visible in memory, with automatic torn-tail recovery on restart.

#### Skiplist

Skiplists are probabilistic data structures that provide fast search within an ordered sequence of values. Pomegranate implements an arena-backed skiplist without raw pointers or per-node heap allocations, ordering MVCC entries by `(key ASC, sequence DESC)` to support point lookups, range scans, snapshots, and tombstone deletions.

#### Bloom Filter

Double-hashed Bloom filters are paired with SSTable runs on disk (alongside min/max key bounds) to prune negative point lookups before reading data blocks.

#### Disk Storage & Compaction

The disk-backed store organizes immutable `SSTable` runs across *L* leveled tiers (overlapping runs in `L0` and key-partitioned non-overlapping runs in `L1..Ln`). Each `SSTable` stores 4 KiB CRC32-checked data blocks, fence-pointer sparse indexes, and a Bloom filter, backed by positioned reads (`pread`) and a sharded Clock block cache. Background leveled compaction merges runs, tracks atomic version edits in `MANIFEST`, and reclaims obsolete versions and tombstones once no active snapshot needs them.

## Usage

```rust
use pomegranate::{Lsm, Options, Result, WriteBatch};

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), Options::default())?;

    db.put("k1", "v1")?;
    let snap = db.snapshot();

    let mut batch = WriteBatch::new();
    batch.put("k2", "v2").delete("k1");
    db.write_batch(&batch)?;

    assert_eq!(snap.get("k1")?.as_deref(), Some(&b"v1"[..]));
    assert_eq!(db.get("k1")?, None);
    assert_eq!(db.get("k2")?.as_deref(), Some(&b"v2"[..]));

    drop(snap);
    db.close()
}
```

## How to run

*Note: before you run, you should install Rust and Cargo first.*

```bash
git clone https://github.com/WyattJia/Pomegranate.git

cd /path/to/Pomegranate

cargo build
cargo test
cargo run --release --example bench
```

## Reference

* [Log-structured merge-tree](https://en.wikipedia.org/wiki/Log-structured_merge-tree)
* [The Skiplist-Based LSM Tree](https://arxiv.org/pdf/1809.03261.pdf)
* [Rust-lang](https://www.rust-lang.org/)

