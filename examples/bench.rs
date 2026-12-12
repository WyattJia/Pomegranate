#![forbid(unsafe_code)]

use pomegranate::{Lsm, LsmIter, Options, Result, WriteBatch};
use std::hint::black_box;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

const KEY: usize = 16;
const VALUE: usize = 80;
const KV: usize = KEY + VALUE;
const WORKERS: usize = 4;
const WAL_CHILD: &str = "POME_BENCH_WAL_DIR";

// Even keys leave gaps for negative probes inside the same SST ranges.
fn key(i: usize) -> [u8; KEY] {
    (2 * i as u128).to_be_bytes()
}

fn random(seed: &mut u64, n: usize) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as usize % n
}

fn shuffle(ids: &mut [usize]) {
    let mut seed = 0x4da1_c931_1876_31ef;
    for i in (1..ids.len()).rev() {
        ids.swap(i, random(&mut seed, i + 1));
    }
}

#[derive(Default)]
struct Samples {
    ns: Vec<u64>,
    ops: usize,
    bytes: usize,
}

struct Summary {
    rate: f64,
    mean: f64,
    p99: f64,
}

impl Samples {
    fn record(&mut self, start: Instant, ops: usize, bytes: usize) {
        self.ns.push(start.elapsed().as_nanos() as u64);
        self.ops += ops;
        self.bytes += bytes;
    }

    fn merge(&mut self, other: &Self) {
        self.ns.extend_from_slice(&other.ns);
        self.ops += other.ops;
        self.bytes += other.bytes;
    }

    fn report(&mut self, name: &str, duration: Duration) -> Summary {
        self.ns.sort_unstable();
        let n = self.ns.len();
        let pct = |p: usize| self.ns[(n * p).div_ceil(100) - 1] as f64 / 1e3;
        let mean = self.ns.iter().sum::<u64>() as f64 / n as f64 / 1e3;
        let secs = duration.as_secs_f64();
        let rate = self.ops as f64 / secs;
        println!(
            "{name:<24} {n:>8} {:>9} {:>10.0} {rate:>11.0} {:>8.2} {mean:>10.2} {:>10.2} {:>10.2} {:>10.2}",
            self.ops, n as f64 / secs, self.bytes as f64 / secs / 1e6, pct(50), pct(95), pct(99)
        );
        Summary { rate, mean, p99: pct(99) }
    }
}

#[derive(Default)]
struct Footprint {
    files: u64,
    #[cfg(unix)]
    allocated: u64,
    wal: u64,
}

fn footprint(dir: &Path) -> Result<Footprint> {
    let mut size = Footprint::default();
    for file in dir.read_dir()? {
        let file = file?;
        let meta = file.metadata()?;
        size.files += meta.len();
        if file.path().extension().is_some_and(|ext| ext == "wal") {
            size.wal += meta.len();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            size.allocated += meta.blocks() * 512;
        }
    }
    Ok(size)
}

// A zero in the reference model is a tombstone. Check every visible key and value.
fn verify(db: &Lsm, model: &[u8]) -> Result<()> {
    let mut rows = db.scan(..)?;
    for (i, &v) in model.iter().enumerate().filter(|&(_, &v)| v != 0) {
        let (k, value) = rows.next().expect("missing row")?;
        assert_eq!(k[..], key(i));
        assert_eq!(value[..], [v; VALUE]);
    }
    assert!(rows.next().is_none());
    Ok(())
}

fn load(db: &Lsm, dir: &Path, n: usize) -> Result<()> {
    println!("\n1. Sustained load, background flush and leveled compaction");
    let mut singles: Vec<_> = (7..n).step_by(8).collect();
    shuffle(&mut singles);
    let mut batches = Samples::default();
    let mut puts = Samples::default();
    let start = Instant::now();
    for base in (0..n - singles.len()).step_by(512) {
        let mut batch = WriteBatch::new();
        for i in base..base + 512 {
            batch.put(key(i + i / 7), [1; VALUE]);
        }
        let t = Instant::now();
        db.write_batch(&batch)?;
        batches.record(t, batch.len(), batch.len() * KV);
    }
    let batched = start.elapsed();
    let start = Instant::now();
    for i in singles {
        let t = Instant::now();
        db.put(key(i), [1; VALUE])?;
        puts.record(t, 1, KV);
    }
    let single = start.elapsed();
    let background = db.stats();
    assert!(background.flushes >= 10 && background.compactions > 0);
    db.flush()?;
    let total = batched + start.elapsed();
    batches.report("WriteBatch x512", batched);
    puts.report("Random put", single);
    batches.merge(&puts);
    batches.report("Load incl. drain", total);

    let s = db.stats();
    assert_eq!(s.last_seq, n as u64);
    assert!(s.level_files[1] > 0 && s.level_files[2] > 0);
    let disk = footprint(dir)?;
    let raw = (n * KV) as f64;
    println!(
        "  {:.3}s, flushes={} ({} before drain), compactions={}, waits={}, level_files={:?}, files={} B ({:.2}x live KV), SST writes={} B ({:.2}x input)",
        total.as_secs_f64(), s.flushes, background.flushes, s.compactions, s.write_stalls, s.level_files,
        disk.files, disk.files as f64 / raw, s.sst_bytes_written, s.sst_bytes_written as f64 / raw
    );
    Ok(())
}

fn commits(rounds: usize) -> Result<()> {
    println!("\n2. WAL commits (calls/s = commits/s), identical inputs, no rotation");
    for sync_writes in [false, true] {
        let dir = tempfile::tempdir()?;
        let opts = Options { sync_writes, memtable_size_bytes: 32 << 20, ..Options::default() };
        let db = Lsm::open(dir.path(), opts)?;
        let mut samples = Samples::default();
        let start = Instant::now();
        for i in 0..rounds {
            let mut batch = WriteBatch::new();
            for j in 0..256 {
                batch.put(key(i * 256 + j), [1; VALUE]);
            }
            let t = Instant::now();
            db.write_batch(&batch)?;
            samples.record(t, 256, 256 * KV);
        }
        samples.report(&format!("Batch x256 sync={sync_writes}"), start.elapsed());
        let mut samples = Samples::default();
        let start = Instant::now();
        for i in 0..rounds {
            let t = Instant::now();
            db.put(key(rounds * 256 + i), [1; VALUE])?;
            samples.record(t, 1, KV);
        }
        samples.report(&format!("Put sync={sync_writes}"), start.elapsed());
        assert_eq!(db.stats().last_seq, (257 * rounds) as u64);
        assert_eq!(db.stats().flushes, 0);
        db.close()?;
    }
    Ok(())
}

fn scan(rows: LsmIter) -> Result<usize> {
    let mut bytes = 0;
    for row in rows {
        let (k, v) = black_box(row?);
        bytes += k.len() + v.len();
    }
    Ok(bytes)
}

fn gets(
    db: &Lsm,
    label: &str,
    queries: impl Iterator<Item = ([u8; KEY], u8)>,
) -> Result<(Summary, u64, u64)> {
    let before = db.stats();
    let mut times = Samples::default();
    let start = Instant::now();
    for (key, expected) in queries {
        let t = Instant::now();
        let v = db.get(key)?;
        times.record(t, 1, if v.is_some() { KV } else { KEY });
        if expected == 0 {
            assert!(v.is_none());
        } else {
            assert_eq!(v.unwrap()[..], [expected; VALUE]);
        }
    }
    let summary = times.report(label, start.elapsed());
    let after = db.stats();
    let hits = after.block_cache_hits - before.block_cache_hits;
    let misses = after.block_cache_misses - before.block_cache_misses;
    println!(
        "  block hits={hits}, preads={misses}, {:.3} block lookups per 100 queries",
        (hits + misses) as f64 * 100. / times.ops as f64
    );
    Ok((summary, hits, misses))
}

fn reads(db: &Lsm, model: &[u8], ids: &[usize], stage: &str) -> Result<[Summary; 2]> {
    verify(db, model)?; // Warm both views and validate the entire merge before timing.
    let queries = ids.iter().map(|&i| (key(i), model[i]));
    let (get, _, _) = gets(db, &format!("Get {stage}"), queries)?;
    let mut scans = Samples::default();
    let start = Instant::now();
    for _ in 0..4 {
        for lo in (0..ids.len()).step_by(1024) {
            let (a, b) = (key(lo), key(lo + 1024));
            let t = Instant::now();
            let bytes = scan(db.scan(&a[..]..&b[..])?)?;
            scans.record(t, 1, bytes);
        }
    }
    let ranges = scans.report(&format!("Scan 1024 {stage}"), start.elapsed());
    assert_eq!(scans.bytes, 4 * 3 * ids.len() / 4 * KV);
    Ok([get, ranges])
}

fn churn(db: &Lsm, dir: &Path, model: &mut [u8]) -> Result<()> {
    println!("\n3. Overwrites, tombstones and identical reads before/after compact()");
    let n = model.len();
    let mut ids: Vec<_> = (0..n).collect();
    shuffle(&mut ids);
    let pin = db.snapshot(); // Keep obsolete versions through automatic compactions.
    let mut updates = Samples::default();
    let start = Instant::now();
    for &i in &ids[..n / 2] {
        let t = Instant::now();
        db.put(key(i), [2; VALUE])?;
        updates.record(t, 1, KV);
        model[i] = 2;
    }
    updates.report("Update 50%", start.elapsed());
    let mut deletes = Samples::default();
    let mut flushed_deletes = 0;
    let start = Instant::now();
    for (j, &i) in ids[n / 2..3 * n / 4].iter().enumerate() {
        // Drain pending work, then leave a small tail in L0 and the active WAL.
        if j == n / 4 - n / 64 || (j == n / 4 - n / 128 && db.stats().level_files[0] == 0) {
            db.flush()?;
            flushed_deletes = j;
        }
        let t = Instant::now();
        db.delete(key(i))?;
        deletes.record(t, 1, KEY);
        model[i] = 0;
    }
    deletes.report("Delete 25% incl. drain", start.elapsed());
    drop(pin);
    let s = db.stats();
    assert!(s.level_files.iter().all(|&x| x > 0) && s.immutable_memtables == 0);
    let before = footprint(dir)?;
    assert!(before.wal > 0);
    println!(
        "  active WAL={} B, level_files={:?}, files={} B",
        before.wal, s.level_files, before.files
    );
    shuffle(&mut ids);
    let old = reads(db, model, &ids, "before")?;
    let mut compact = Samples::default();
    let t = Instant::now();
    db.compact()?;
    compact.record(t, 3 * n / 4, 3 * n / 4 * KV);
    compact.report("Compact (live keys)", Duration::from_nanos(compact.ns[0]));
    let after = footprint(dir)?;
    let s = db.stats();
    assert_eq!(&s.level_files[..2], [0, 0]);
    assert_eq!(after.wal, 0);
    println!("  level_files={:?}, files={} B", s.level_files, after.files);
    // SST: key length + key + sequence + tag + u16 offset. The final WAL only holds deletes.
    let tombstone_bytes = flushed_deletes as u64 * (4 + KEY as u64 + 8 + 1 + 2) + before.wal;
    println!(
        "  {} tombstones ({} B encoded), net savings={} B including old values, WAL and metadata",
        n / 4,
        tombstone_bytes,
        before.files - after.files
    );
    #[cfg(unix)]
    println!("  Allocated space reclaimed={} B", before.allocated as i64 - after.allocated as i64);
    let new = reads(db, model, &ids, "after")?;
    for (i, op) in ["Get", "Scan"].iter().enumerate() {
        println!(
            "  {op}: throughput {:+.1}%, mean latency {:+.1}%, P99 {:+.1}%",
            (new[i].rate / old[i].rate - 1.) * 100.,
            (new[i].mean / old[i].mean - 1.) * 100.,
            (new[i].p99 / old[i].p99 - 1.) * 100.,
        );
    }
    Ok(())
}

fn recover(db: Lsm, dir: &Path, opts: &Options, model: &mut Vec<u8>, rounds: usize) -> Result<Lsm> {
    println!("\n4. MANIFEST + active WAL recovery");
    let n = model.len();
    let live: Vec<_> = (0..n).filter(|&i| model[i] != 0).collect();
    // compact() left only L2. Overlay sparse, overlapping L1 and L0 runs.
    for offset in 0..=opts.l0_compaction_trigger {
        let mut batch = WriteBatch::new();
        for &i in live.iter().skip(offset).step_by(32) {
            batch.put(key(i), [model[i]; VALUE]);
        }
        db.write_batch(&batch)?;
        db.flush()?;
    }
    let state = db.stats();
    assert!(state.level_files.iter().all(|&x| x > 0));
    db.close()?;
    let status = Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .env(WAL_CHILD, dir)
        .status()?;
    assert!(status.success());
    let hot = n / 32;
    model.resize(n + hot, 3);
    let wal = footprint(dir)?.wal;
    assert!(wal > 0);
    println!(
        "  level_files={:?}, WAL={} B ({} keys), {} opens",
        state.level_files, wal, hot, rounds
    );
    let mut opens = Samples::default();
    let mut open = || -> Result<Lsm> {
        let t = Instant::now();
        let db = Lsm::open(dir, opts.clone())?;
        opens.record(t, hot, wal as usize);
        let s = db.stats();
        assert_eq!(s.last_seq, state.last_seq + hot as u64);
        assert_eq!(s.level_files, state.level_files);
        assert_eq!(s.immutable_memtables, 1);
        assert_eq!((s.block_cache_hits, s.block_cache_misses), (0, 0));
        Ok(db)
    };
    let mut db = open()?;
    for _ in 1..rounds {
        db.close()?;
        db = open()?;
    }
    println!("  First open after process exit: {:.3} ms", opens.ns[0] as f64 / 1e6);
    opens.report("Open (WAL keys)", Duration::from_nanos(opens.ns.iter().sum()));
    cache_reads(&db, &live, model, n)?;
    Ok(db)
}

fn cache_reads(db: &Lsm, live: &[usize], model: &[u8], n: usize) -> Result<()> {
    println!("\n5. Cold BlockCache, warm BlockCache, replayed MemTable, negative Bloom probes");
    // A 4 KiB block holds at most 36 rows. Skip the sparse overlays and
    // visit distinct L2 blocks in random order before repeating those keys.
    let mut cold: Vec<_> = live.iter().skip(16).step_by(64).copied().collect();
    shuffle(&mut cold);
    let mut seed = 0xf47e_a532_41cd_7451;
    let query = |i: usize| (key(i), model[i]);
    let probes = cold.iter().copied().map(query);
    let (_, _, misses) = gets(db, "Cold get (pread + CRC)", probes)?;
    assert!(misses >= cold.len() as u64);

    let count = 2 * n;
    let warm = (0..count).map(|_| query(cold[random(&mut seed, cold.len())]));
    let (_, hits, misses) = gets(db, "Warm get (BlockCache)", warm)?;
    assert!(hits >= count as u64 && misses == 0);
    let hot = (0..count).map(|_| query(n + random(&mut seed, model.len() - n)));
    let (_, hits, misses) = gets(db, "Hot get (MemTable)", hot)?;
    assert_eq!(hits + misses, 0);

    let missing = (0..count).map(|_| {
        let mut k = key(n / 8 + random(&mut seed, 3 * n / 4));
        k[KEY - 1] |= 1;
        (k, 0)
    });
    let (_, hits, misses) = gets(db, "Missing get (Bloom)", missing)?;
    assert!(hits + misses < count as u64 / 10);
    verify(db, model)
}

fn mixed(db: Lsm, dir: &Path, opts: Options, model: &mut [u8], per_worker: usize) -> Result<()> {
    println!("\n6. {WORKERS} workers, 70% get / 20% put / 5% delete / 5% snapshot scan (16 keys)");
    let seq = db.stats().last_seq;
    let db = Arc::new(db);
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let n = model.len();
    let mut threads = vec![];
    for id in 0..WORKERS {
        let db = db.clone();
        let barrier = barrier.clone();
        // Reads span all keys. A single writer owns each key, so the final
        // state can be verified independently without a lock in the workload.
        let mut local: Vec<_> = model.iter().skip(id).step_by(WORKERS).copied().collect();
        threads.push(thread::spawn(move || -> Result<_> {
            let mut seed = 0x5d1f_eb1a_5876_ede1 + id as u64;
            let mut kinds: [Samples; 4] = Default::default();
            barrier.wait();
            let start = Instant::now();
            for step in 0..per_worker {
                match random(&mut seed, 100) {
                    0..70 => {
                        let i = random(&mut seed, n);
                        let t = Instant::now();
                        let v = db.get(key(i))?;
                        kinds[0].record(t, 1, if v.is_some() { KV } else { KEY });
                        if i % WORKERS == id {
                            assert_eq!(v.as_ref().map_or(0, |v| v[0]), local[i / WORKERS]);
                        }
                    }
                    op @ 70..95 => {
                        let slot = random(&mut seed, local.len());
                        let k = key(slot * WORKERS + id);
                        let v = (step % 251 + 4) as u8;
                        let t = Instant::now();
                        if op < 90 {
                            db.put(k, [v; VALUE])?;
                            kinds[1].record(t, 1, KV);
                            local[slot] = v;
                        } else {
                            db.delete(k)?;
                            kinds[2].record(t, 1, KEY);
                            local[slot] = 0;
                        }
                    }
                    _ => {
                        let lo = random(&mut seed, n - 15);
                        let (a, b) = (key(lo), key(lo + 16));
                        let t = Instant::now();
                        let bytes = scan(db.snapshot().scan(&a[..]..&b[..])?)?;
                        kinds[3].record(t, 1, bytes);
                    }
                }
            }
            Ok((kinds, local, start.elapsed()))
        }));
    }
    let start = Instant::now();
    barrier.wait();
    let mut results = vec![];
    for worker in threads {
        results.push(worker.join().unwrap()?);
    }
    let elapsed = start.elapsed();
    let s = db.stats();
    assert!(s.flushes > 0 && s.compactions > 0);
    let mut combined: [Samples; 4] = Default::default();
    for (id, (kinds, local, duration)) in results.into_iter().enumerate() {
        for (slot, value) in model.iter_mut().skip(id).step_by(WORKERS).zip(local) {
            *slot = value;
        }
        let mut worker = Samples::default();
        for (total, part) in combined.iter_mut().zip(kinds) {
            worker.merge(&part);
            total.merge(&part);
        }
        worker.report(&format!("Worker {id}"), duration);
    }
    let writes = combined[1].ops + combined[2].ops;
    let mut all = Samples::default();
    for (name, mut times) in
        ["Mixed get", "Mixed put", "Mixed delete", "Mixed snapshot scan"].into_iter().zip(combined)
    {
        times.report(name, elapsed);
        all.merge(&times);
    }
    all.report("Mixed aggregate", elapsed);
    println!(
        "  flushes={}, compactions={}, waits={}, level_files={:?}",
        s.flushes, s.compactions, s.write_stalls, s.level_files
    );
    Arc::into_inner(db).unwrap().close()?;
    let db = Lsm::open(dir, opts)?;
    assert_eq!(db.stats().last_seq, seq + writes as u64);
    verify(&db, model)?;
    println!("  Reopen verified {} keys including deletions, seq={}", n, db.stats().last_seq);
    db.close()
}

fn main() -> Result<()> {
    let start = Instant::now();
    let quick = std::env::args().any(|arg| arg == "--quick");
    let (n, rounds, opens, per_worker) =
        if quick { (16_384, 12, 3, 10_000) } else { (262_144, 512, 100, 500_000) };
    let opts = Options {
        background_compaction: true,
        memtable_size_bytes: n * 8,
        target_sst_size_bytes: n * 8,
        block_cache_bytes: 128 << 20,
        l0_compaction_trigger: 3,
        max_levels: 3,
        ..Options::default()
    };
    if let Some(path) = std::env::var_os(WAL_CHILD) {
        let db = Lsm::open(path, Options { sync_writes: true, ..opts })?;
        let mut batch = WriteBatch::new();
        for i in n..n + n / 32 {
            batch.put(key(i), [3; VALUE]);
        }
        db.write_batch(&batch)?;
        std::process::exit(0); // No close(), Drop or MemTable flush.
    }
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), opts.clone())?;
    let mut model = vec![1; n];
    println!("Pomegranate | {n} keys | 16 B + 80 B | memtable/SST target={} B | us/call", n * 8);
    println!("Workload                    Calls       Ops    Calls/s       Ops/s     MB/s       Mean        P50        P95        P99");
    load(&db, dir.path(), n)?;
    verify(&db, &model)?;
    commits(rounds)?;
    churn(&db, dir.path(), &mut model)?;
    let db = recover(db, dir.path(), &opts, &mut model, opens)?;
    mixed(db, dir.path(), opts, &mut model, per_worker)?;
    println!("Total {:.3}s", start.elapsed().as_secs_f64());
    Ok(())
}
