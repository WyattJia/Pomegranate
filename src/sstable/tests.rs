use super::*;
use std::fs;
use ValueKind::{Delete, Put};

fn build(dir: &Path) -> Result<()> {
    let mut out = Builder::new(dir, 42, 256, 10)?;
    for i in 0..2500u64 {
        out.add(&(2 * i).to_be_bytes(), i + 1, Put, &i.to_le_bytes())?;
    }
    assert!(out.size() > 2500 * 16);
    out.finish()
}

#[test]
fn reopen_fences_cache_and_bloom() -> Result<()> {
    let dir = tempfile::tempdir()?;
    build(dir.path())?;
    let cache = BlockCache::new(1 << 20, 256);
    let table = SsTable::open(dir.path(), 42, cache.clone())?;
    assert_eq!((table.min_seq, table.max_seq), (1, 2500));
    assert_eq!(table.size, fs::metadata(dir.path().join("42.sst"))?.len());
    assert!(table.index.len() > 100);
    let negative = (0..2500u64)
        .map(|i| (2 * i + 1).to_be_bytes())
        .find(|k| !table.bloom.may_contain(k))
        .unwrap();
    for key in [&negative[..], b"", &[255; 8]] {
        assert!(table.get(key, u64::MAX)?.is_none());
    }
    assert_eq!(cache.misses.load(Relaxed), 0);
    for f in &table.index {
        for key in [&f.first, &f.last] {
            let i = (&key[..]).get_u64() / 2;
            assert_eq!(&table.get(key, u64::MAX)?.unwrap().1[..], &i.to_le_bytes());
        }
    }
    assert!(cache.hits.load(Relaxed) > 0);
    let start = Bytes::copy_from_slice(&995u64.to_be_bytes());
    let rows = table.iter(start, &Bound::Unbounded).collect::<Result<Vec<_>>>()?;
    assert_eq!(rows.len(), 2500 - 498);
    for (pos, row) in rows.iter().enumerate() {
        let i = pos as u64 + 498;
        assert_eq!(row.key[..], (2 * i).to_be_bytes());
        assert_eq!(row.value[..], i.to_le_bytes());
    }
    Ok(())
}

#[test]
fn versions_span_blocks_and_oversize_values() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut out = Builder::new(dir.path(), 1, 96, 10)?;
    for seq in (1..=200).rev() {
        let kind = if seq == 90 { Delete } else { Put };
        out.add(b"k", seq, kind, &[seq as u8])?;
    }
    out.add(b"x", 201, Put, &[8; 100_000])?;
    out.add(b"y", 202, Put, b"")?;
    out.finish()?;
    let table = SsTable::open(dir.path(), 1, BlockCache::new(0, 256))?;
    for seq in 1..=200 {
        let (kind, value) = table.get(b"k", seq)?.unwrap();
        assert_eq!(kind, if seq == 90 { Delete } else { Put });
        assert_eq!(value[..], [seq as u8]);
    }
    assert!(table.get(b"k", 0)?.is_none());
    assert_eq!(table.get(b"x", 201)?.unwrap().1.len(), 100_000);
    assert_eq!(table.get(b"y", 202)?.unwrap().1.len(), 0);
    Ok(())
}

#[test]
fn corrupt_blocks_and_metadata() -> Result<()> {
    let dir = tempfile::tempdir()?;
    build(dir.path())?;
    let path = dir.path().join("42.sst");
    let bytes = fs::read(&path)?;
    let footer = bytes.len() - FOOTER as usize;
    let index = (&bytes[footer..]).get_u64_le() as usize;
    let bloom = (&bytes[footer + 12..]).get_u64_le() as usize;
    for pos in [1, index, bloom + 4, footer, bytes.len() - 1] {
        let mut broken = bytes.clone();
        broken[pos] ^= 1;
        fs::write(&path, broken)?;
        let table = SsTable::open(dir.path(), 42, BlockCache::new(0, 256));
        if pos == 1 {
            let table = table?;
            assert!(matches!(table.get(&[0; 8], 10), Err(Error::Corruption(_))));
            assert!(matches!(
                table.iter(Bytes::new(), &Bound::Unbounded).next(),
                Some(Err(Error::Corruption(_)))
            ));
        } else {
            assert!(matches!(table, Err(Error::Corruption(_))));
        }
    }
    Ok(())
}

#[test]
fn clock_respects_byte_budget() -> Result<()> {
    let dir = tempfile::tempdir()?;
    build(dir.path())?;
    let cache = BlockCache::new(512, 256);
    let table = SsTable::open(dir.path(), 42, cache.clone())?;
    for f in &table.index {
        for _ in 0..2 {
            table.get(&f.first, u64::MAX)?;
        }
        assert!(cache.shards[0].lock().used <= 512);
    }
    let misses = cache.misses.load(Relaxed);
    table.get(&table.min, u64::MAX)?;
    assert_eq!(cache.misses.load(Relaxed), misses + 1);
    Ok(())
}
