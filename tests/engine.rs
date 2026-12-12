use pomegranate::{Bytes, Error, Lsm, Options, Result, WriteBatch};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::ops::Bound::*;
use std::process::Command;
use std::sync::Barrier;

fn opts() -> Options {
    Options {
        background_compaction: false,
        memtable_size_bytes: 4096,
        target_sst_size_bytes: 2048,
        block_size: 256,
        max_levels: 4,
        l0_compaction_trigger: 2,
        ..Options::default()
    }
}

#[test]
fn tombstone_over_a_deeper_run_survives_every_boundary() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), opts())?;
    db.put("k", "v1")?;
    db.flush()?;
    db.compact()?;
    assert_eq!(db.stats().level_files, [0, 0, 0, 1]);
    db.put("k", "v2")?;
    db.flush()?;
    db.delete("k")?;
    assert_eq!(db.get("k")?, None);
    db.flush()?;
    assert_eq!(db.stats().level_files, [0, 1, 0, 1]);
    assert_eq!(db.get("k")?, None);
    assert!(db.scan(..)?.next().is_none());
    db.compact()?;
    assert_eq!(db.get("k")?, None);
    assert_eq!(db.stats().level_files, [0, 0, 0, 0]);
    db.close()?;
    let reopened = Lsm::open(dir.path(), opts())?;
    assert_eq!(reopened.get("k")?, None);
    assert_eq!(reopened.stats().last_seq, 3);
    Ok(())
}

#[test]
fn snapshots_pin_files_versions_and_tombstones_until_last_release() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), Options { block_cache_bytes: 0, ..opts() })?;
    db.put("a", "old")?;
    db.flush()?;
    db.put("b", "old")?;
    let snap = db.snapshot();
    let twin = db.snapshot();
    let scan = db.scan(..)?;
    assert_eq!(db.stats().active_snapshots, 2);
    db.write_batch(WriteBatch::new().put("a", "new").delete("b"))?;
    let middle = db.snapshot();
    db.flush()?;
    db.delete("a")?;
    db.compact()?;
    assert_eq!(db.stats().level_files, [0, 0, 0, 1]);
    assert_eq!(snap.get("a")?.unwrap(), "old");
    assert_eq!(snap.get("b")?.unwrap(), "old");
    assert_eq!(middle.get("a")?.unwrap(), "new");
    assert_eq!(middle.get("b")?, None);
    assert!(db.scan(..)?.next().is_none());
    let old = vec![(Bytes::from("a"), Bytes::from("old")), (Bytes::from("b"), Bytes::from("old"))];
    assert_eq!(snap.scan(..)?.collect::<Result<Vec<_>>>()?, old);
    drop(middle);
    drop(snap);
    db.compact()?;
    assert_eq!(db.stats().active_snapshots, 1);
    assert_eq!(db.stats().level_files, [0, 0, 0, 1]);
    assert_eq!(twin.scan(..)?.collect::<Result<Vec<_>>>()?, old);
    drop(twin);
    db.compact()?;
    assert_eq!(db.stats().level_files, [0, 0, 0, 0]);
    assert_eq!(scan.collect::<Result<Vec<_>>>()?, old);
    Ok(())
}

fn compare(db: &Lsm, model: &BTreeMap<Bytes, Bytes>) -> Result<()> {
    for k in 0..400u32 {
        let key = k.to_be_bytes();
        assert_eq!(db.get(key)?.as_ref(), model.get(&key[..]));
    }
    let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(db.scan(..)?.collect::<Result<Vec<_>>>()?, expected);
    let (a, b) = (33u32.to_be_bytes(), 210u32.to_be_bytes());
    for start in [Included(&a[..]), Excluded(&a[..]), Unbounded] {
        for end in [Included(&b[..]), Excluded(&b[..]), Unbounded] {
            let bounds = (start, end);
            let slice: Vec<_> = expected
                .iter()
                .filter(|(k, _)| std::ops::RangeBounds::<[u8]>::contains(&bounds, k.as_ref()))
                .cloned()
                .collect();
            assert_eq!(db.scan(bounds)?.collect::<Result<Vec<_>>>()?, slice);
        }
    }
    Ok(())
}

#[test]
fn mixed_ssts_and_wals_match_model_across_reopens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut model = BTreeMap::new();
    let mut seed = 284_2575u64;
    for generation in 0..6 {
        let db = Lsm::open(dir.path(), opts())?;
        compare(&db, &model)?;
        for i in 0..55 {
            let mut batch = WriteBatch::new();
            for _ in 0..11 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let key = Bytes::copy_from_slice(&((seed % 400) as u32).to_be_bytes());
                if seed.is_multiple_of(3) {
                    batch.delete(&key);
                    model.remove(&key);
                } else {
                    let val = Bytes::copy_from_slice(&seed.to_le_bytes());
                    batch.put(&key, &val);
                    model.insert(key, val);
                }
            }
            db.write_batch(&batch)?;
            if i == 52 {
                db.flush()?;
            }
        }
        compare(&db, &model)?;
        assert!(db.stats().level_files.iter().sum::<usize>() > 0);
        if generation % 2 == 0 {
            db.close()?;
        }
    }
    let db = Lsm::open(dir.path(), opts())?;
    compare(&db, &model)?;
    db.compact()?;
    compare(&db, &model)?;
    Ok(())
}

#[test]
fn process_exit_with_live_wal() -> Result<()> {
    const CHILD: &str = "POME_CRASH_TEST_DIR";
    let options = Options { sync_writes: true, ..opts() };
    if let Some(path) = std::env::var_os(CHILD) {
        let db = Lsm::open(path, options)?;
        db.put("stable", "sst")?;
        db.put("gone", "obsolete")?;
        db.flush()?;
        db.write_batch(WriteBatch::new().put("fresh", "wal").delete("gone"))?;
        std::process::exit(0);
    }
    let dir = tempfile::tempdir()?;
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", "process_exit_with_live_wal"])
        .env(CHILD, dir.path())
        .status()?;
    assert!(status.success());
    let wal = fs::read_dir(dir.path())?
        .map(|p| p.unwrap().path())
        .find(|p| p.extension().is_some_and(|s| s == "wal"))
        .unwrap();
    fs::OpenOptions::new().append(true).open(wal)?.write_all(&[0, 1, 2])?;
    let db = Lsm::open(dir.path(), options)?;
    assert_eq!(db.get("stable")?.unwrap(), "sst");
    assert_eq!(db.get("fresh")?.unwrap(), "wal");
    assert_eq!(db.get("gone")?, None);
    assert_eq!(db.stats().last_seq, 4);
    db.close()
}

#[test]
fn manifest_atomicity_crc_and_orphan_cleanup() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), opts())?;
    assert!(matches!(Lsm::open(dir.path(), opts()), Err(Error::Io(_))));
    db.put("alive", "yes")?;
    db.flush()?;
    db.close()?;
    let path = dir.path().join("MANIFEST");
    let mut bytes = fs::read(&path)?;
    fs::OpenOptions::new().append(true).open(&path)?.write_all(&[0; 5])?;
    fs::write(dir.path().join("500.sst"), b"orphan")?;
    fs::write(dir.path().join("1.wal"), b"retired")?;
    let db = Lsm::open(dir.path(), opts())?;
    assert_eq!(db.get("alive")?.unwrap(), "yes");
    assert!(!dir.path().join("500.sst").exists());
    assert!(!dir.path().join("1.wal").exists());
    assert_eq!(fs::read(&path)?, bytes);
    db.close()?;
    *bytes.last_mut().unwrap() ^= 255;
    fs::write(&path, bytes)?;
    assert!(matches!(Lsm::open(dir.path(), opts()), Err(Error::Corruption(_))));
    Ok(())
}

#[test]
fn automatic_level_growth_splits_without_overlaps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = Options { target_sst_size_bytes: 512, l0_compaction_trigger: 1, ..opts() };
    let db = Lsm::open(dir.path(), options.clone())?;
    let mut batch = WriteBatch::new();
    for i in 0..1500u32 {
        batch.put(i.to_be_bytes(), [5; 40]);
    }
    db.write_batch(&batch)?;
    db.flush()?;
    let stats = db.stats();
    assert_eq!(stats.level_files[0], 0);
    assert!(stats.level_bytes[1] <= 5120);
    assert!(stats.level_bytes[2] <= 51200);
    assert!(stats.level_files[3] > 1);
    db.close()?;
    let db = Lsm::open(dir.path(), options)?;
    for i in 0..1500u32 {
        assert_eq!(db.get(i.to_be_bytes())?.unwrap()[..], [5; 40]);
    }
    assert_eq!(db.scan(..)?.collect::<Result<Vec<_>>>()?.len(), 1500);
    Ok(())
}

#[test]
fn empty_keys_values_batch_and_invalid_options() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for bad in [
        Options { max_levels: 1, ..opts() },
        Options { block_size: 65537, ..opts() },
        Options { l0_compaction_trigger: 0, ..opts() },
        Options { memtable_size_bytes: 0, ..opts() },
        Options { bloom_bits_per_key: 0, ..opts() },
        Options { target_sst_size_bytes: 0, ..opts() },
    ] {
        assert!(matches!(Lsm::open(dir.path(), bad), Err(Error::InvalidArgument(_))));
    }
    let db = Lsm::open(dir.path(), opts())?;
    db.write_batch(&WriteBatch::new())?;
    db.write_batch(WriteBatch::new().put([], []).delete([]).put([], []).put([0], [255]))?;
    assert_eq!(db.stats().last_seq, 4);
    db.compact()?;
    assert_eq!(db.get([])?, Some(Bytes::new()));
    assert_eq!(
        db.scan(&[][..]..=&[][..])?.collect::<Result<Vec<_>>>()?,
        [(Bytes::new(), Bytes::new())]
    );
    assert_eq!(db.scan(&[1][..]..&[0][..])?.next().transpose()?, None);
    Ok(())
}

#[test]
fn concurrent_writers_readers_flush_compact_and_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = Options { background_compaction: true, memtable_size_bytes: 8192, ..opts() };
    let db = Lsm::open(dir.path(), options.clone())?;
    let start = Barrier::new(7);
    std::thread::scope(|scope| {
        let db = &db;
        let start = &start;
        for writer in 0..4u32 {
            scope.spawn(move || {
                start.wait();
                for i in 0..300u32 {
                    let key = (writer * 1000 + i % 100).to_be_bytes();
                    let value = (writer * 1000 + i).to_le_bytes();
                    db.write_batch(
                        WriteBatch::new().put(key, value).put("head", value).put("tail", value),
                    )
                    .unwrap();
                }
            });
        }
        for _ in 0..2 {
            scope.spawn(move || {
                start.wait();
                for _ in 0..90 {
                    let snap = db.snapshot();
                    assert_eq!(snap.get("head").unwrap(), snap.get("tail").unwrap());
                    let rows = snap.scan(..).unwrap().collect::<Result<Vec<_>>>().unwrap();
                    assert!(rows.windows(2).all(|r| r[0].0 < r[1].0));
                    if let [.., head, tail] = &rows[..] {
                        assert_eq!(head.1, tail.1);
                    }
                }
            });
        }
        scope.spawn(move || {
            start.wait();
            for i in 0..20 {
                if i % 4 == 0 {
                    db.compact().unwrap();
                } else {
                    db.flush().unwrap();
                }
                std::thread::yield_now();
            }
        });
    });
    db.close()?;
    let db = Lsm::open(dir.path(), options)?;
    assert_eq!(db.stats().last_seq, 3600);
    for writer in 0..4u32 {
        for i in 0..100 {
            let key = (writer * 1000 + i).to_be_bytes();
            assert_eq!(db.get(key)?.unwrap()[..], (writer * 1000 + 200 + i).to_le_bytes());
        }
    }
    db.close()
}

#[test]
fn missing_manifest_never_discards_existing_tables() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), opts())?;
    db.put("k", "precious")?;
    db.flush()?;
    db.close()?;
    let path = dir.path().join("MANIFEST");
    let data = fs::read(&path)?;
    fs::remove_file(&path)?;
    assert!(matches!(Lsm::open(dir.path(), opts()), Err(Error::Corruption(_))));
    fs::write(path, data)?;
    let db = Lsm::open(dir.path(), opts())?;
    assert_eq!(db.get("k")?.unwrap(), "precious");
    Ok(())
}

#[test]
fn scan_ends_before_a_corrupt_block_and_unbounded_scan_reports_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = Options { block_size: 32, ..opts() };
    let db = Lsm::open(dir.path(), options.clone())?;
    db.write_batch(WriteBatch::new().put("a", "1").put("b", "2"))?;
    db.flush()?;
    db.close()?;
    let file = fs::read_dir(dir.path())?
        .map(|p| p.unwrap().path())
        .find(|p| p.extension().is_some_and(|s| s == "sst"))
        .unwrap();
    let mut data = fs::read(&file)?;
    data[23] ^= 1;
    fs::write(file, data)?;
    let db = Lsm::open(dir.path(), options)?;
    let rows = db.scan(..=&b"a"[..])?.collect::<Result<Vec<_>>>()?;
    assert_eq!(rows, [(Bytes::from("a"), Bytes::from("1"))]);
    assert_eq!(db.stats().block_cache_misses, 1);
    let mut all = db.scan(..)?;
    assert_eq!(all.next().unwrap()?.0, "a");
    assert!(matches!(all.next(), Some(Err(Error::Corruption(_)))));
    assert!(all.next().is_none());
    Ok(())
}

#[test]
fn corrupt_manifest_length_must_not_retire_a_live_table() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path(), opts())?;
    let path = dir.path().join("MANIFEST");
    let next_frame = fs::metadata(&path)?.len() as usize;
    db.put("key", "value")?;
    db.flush()?;
    db.close()?;
    let data = fs::read(&path)?;
    let mut broken = data.clone();
    broken[next_frame + 7] ^= 0x80;
    fs::write(&path, &broken)?;
    assert!(matches!(Lsm::open(dir.path(), opts()), Err(Error::Corruption(_))));
    assert_eq!(fs::read(&path)?, broken);
    fs::write(path, data)?;
    let db = Lsm::open(dir.path(), opts())?;
    assert_eq!(db.get("key")?.unwrap(), "value");
    Ok(())
}
