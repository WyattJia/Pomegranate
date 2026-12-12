use super::*;
use std::time::{Duration, Instant};

fn versions(db: &Lsm) -> Result<Vec<(u64, ValueKind)>> {
    let view = db.inner.current.read();
    MergeIter::tables(&view.levels, &Bytes::new(), &Bound::Unbounded)?
        .map(|row| row.map(|r| (r.seq, r.kind)))
        .collect()
}

#[test]
fn compact_keeps_the_snapshot_base_and_newer_versions_on_disk() -> Result<()> {
    use ValueKind::*;
    let dir = tempfile::tempdir()?;
    let opts = Options { target_sst_size_bytes: 1, ..Options::default() };
    let db = Lsm::open(dir.path(), opts)?;
    db.write_batch(WriteBatch::new().put("k", "1").put("k", "2"))?;
    let snap = db.snapshot();
    db.write_batch(WriteBatch::new().put("k", "3").delete("k"))?;
    db.compact()?;
    assert_eq!(versions(&db)?, [(4, Delete), (3, Put), (2, Put)]);
    assert_eq!(db.stats().level_files.iter().sum::<usize>(), 1);
    drop(snap);
    db.compact()?;
    assert!(versions(&db)?.is_empty());
    Ok(())
}

#[test]
fn drop_drains_background_flush_and_releases_the_directory_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = Options { memtable_size_bytes: 1, ..Options::default() };
    let snap = {
        let db = Lsm::open(dir.path(), opts.clone())?;
        db.put("k", "v")?;
        db.snapshot()
    };
    let db = Lsm::open(dir.path(), opts)?;
    assert_eq!(db.stats().level_files[0], 1);
    db.delete("k")?;
    db.compact()?;
    assert_eq!(db.get("k")?, None);
    assert_eq!(snap.get("k")?.unwrap(), "v");
    Ok(())
}

#[test]
fn concurrent_writers_wait_for_immutable_space() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = Options { memtable_size_bytes: 1, ..Options::default() };
    let db = Arc::new(Lsm::open(dir.path(), opts)?);
    // Hold the worker at the manifest so even a fast disk fills the queue.
    let paused = db.inner.manifest.lock();
    for i in 0..MAX_IMMUTABLE {
        db.put([i as u8], [])?;
    }
    let (tx, rx) = mpsc::channel();
    for worker in 0..4 {
        let (db, tx) = (db.clone(), tx.clone());
        thread::spawn(move || {
            for i in 0..8 {
                db.put([worker, i], [i]).unwrap();
                assert!(db.stats().immutable_memtables <= MAX_IMMUTABLE);
            }
            tx.send(()).unwrap();
        });
    }
    drop(tx);
    let start = Instant::now();
    while db.stats().write_stalls < 4 {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::yield_now();
    }
    assert_eq!(db.stats().immutable_memtables, MAX_IMMUTABLE);
    drop(paused);
    for _ in 0..4 {
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
    }
    db.flush()?;
    assert_eq!(db.stats().immutable_memtables, 0);
    assert_eq!(db.scan(..)?.collect::<Result<Vec<_>>>()?.len(), MAX_IMMUTABLE + 32);
    Ok(())
}

#[test]
fn recovered_full_queue_wakes_on_background_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for i in 1..=MAX_IMMUTABLE {
        let mut wal = crate::Wal::create(dir.path().join(format!("{i}.wal")), false)?;
        wal.append(i as u64, WriteBatch::new().put([i as u8], []))?;
    }
    let db = Lsm::open(dir.path(), Options::default())?;
    assert_eq!(db.stats().immutable_memtables, MAX_IMMUTABLE);
    // Make the worker's first SST creation fail.
    fs::write(dir.path().join(format!("{}.sst", db.inner.next.load(Relaxed))), [])?;
    let (tx, rx) = mpsc::channel();
    let writer = thread::spawn(move || tx.send(db.put("k", "v")).unwrap());
    assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Err(Error::Io(_)))));
    writer.join().unwrap();
    Ok(())
}

#[test]
fn sorted_level_selects_largest_table() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = Options { target_sst_size_bytes: 64, ..Options::default() };
    let db = Lsm::open(dir.path(), opts)?;
    let mut levels = vec![vec![]; 3];
    for (key, size) in [(b"a", 10), (b"b", 1024), (b"c", 20)] {
        let (id, mut builder) = db.inner.builder()?;
        builder.add(key, 1, ValueKind::Put, &vec![0; size])?;
        levels[1].push(db.inner.finish((id, builder))?);
    }
    let (target, inputs) = db.inner.select(&levels).unwrap();
    assert_eq!(target, 2);
    assert_eq!(inputs[1].len(), 1);
    assert_eq!(inputs[1][0].min, "b");
    Ok(())
}
