use crate::manifest::Manifest;
use crate::memtable::{MemTable, MemTables};
use crate::merge::{Levels, MergeIter};
use crate::sstable::{BlockCache, Builder, SsTable};
use crate::wal::Entry;
use crate::{Bytes, Error, LsmIter, Result, ValueKind, WriteBatch};
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};

const MAX_IMMUTABLE: usize = 4;

#[derive(Clone, Debug)]
pub struct Options {
    pub memtable_size_bytes: usize,
    pub block_size: usize,
    pub block_cache_bytes: usize,
    pub bloom_bits_per_key: usize,
    pub l0_compaction_trigger: usize,
    pub target_sst_size_bytes: usize,
    pub max_levels: usize,
    pub sync_writes: bool,
    pub background_compaction: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memtable_size_bytes: 4 << 20,
            block_size: 4096,
            block_cache_bytes: 32 << 20,
            bloom_bits_per_key: 10,
            l0_compaction_trigger: 4,
            target_sst_size_bytes: 4 << 20,
            max_levels: 6,
            sync_writes: false,
            background_compaction: true,
        }
    }
}

#[derive(Debug)]
pub struct LsmStats {
    pub last_seq: u64,
    pub memtable_bytes: usize,
    pub immutable_memtables: usize,
    /// Number of waits on the immutable queue since open, including retries.
    pub write_stalls: u64,
    pub flushes: u64,
    pub compactions: u64,
    /// Bytes in all SSTs installed since open, including compaction outputs.
    pub sst_bytes_written: u64,
    pub level_files: Vec<usize>,
    pub level_bytes: Vec<u64>,
    pub active_snapshots: usize,
    pub block_cache_hits: u64,
    pub block_cache_misses: u64,
}

#[derive(Clone)]
struct Version {
    seq: u64,
    mem: MemTables,
    levels: Arc<Levels>,
    flushes: u64,
    compactions: u64,
    sst_bytes_written: u64,
}

fn candidate<'a>(level: &'a [Arc<SsTable>], key: &[u8]) -> Option<&'a Arc<SsTable>> {
    level.get(level.partition_point(|t| t.max < key)).filter(|t| t.min <= key)
}

impl Version {
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        if let Some((kind, value)) = self.mem.iter().find_map(|m| m.get(key, self.seq)) {
            return Ok((kind == ValueKind::Put).then_some(value));
        }
        let runs = self.levels[1..].iter().filter_map(|level| candidate(level, key));
        for table in self.levels[0].iter().chain(runs) {
            if let Some((kind, value)) = table.get(key, self.seq)? {
                return Ok((kind == ValueKind::Put).then_some(value));
            }
        }
        Ok(None)
    }

    fn scan<'a>(&self, range: impl RangeBounds<&'a [u8]>) -> Result<LsmIter> {
        LsmIter::new(self.seq, &self.mem, &self.levels, range)
    }
}

type Snapshots = Arc<Mutex<BTreeMap<u64, usize>>>;

pub struct Snapshot {
    view: Arc<Version>,
    snapshots: Snapshots,
}

impl Snapshot {
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Bytes>> {
        self.view.get(key.as_ref())
    }

    pub fn scan<'a>(&self, range: impl RangeBounds<&'a [u8]>) -> Result<LsmIter> {
        self.view.scan(range)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let mut readers = self.snapshots.lock();
        let count = readers.get_mut(&self.view.seq).unwrap();
        *count -= 1;
        if *count == 0 {
            readers.remove(&self.view.seq);
        }
    }
}

struct Inner {
    dir: PathBuf,
    opts: Options,
    cache: Arc<BlockCache>,
    current: RwLock<Arc<Version>>,
    snapshots: Snapshots,
    next: AtomicU64,
    writer: Mutex<()>,
    space: Condvar,
    stalls: AtomicU64,
    manifest: Mutex<Manifest>,
    failure: OnceLock<String>,
}

pub struct Lsm {
    inner: Arc<Inner>,
    worker: Option<(mpsc::SyncSender<()>, JoinHandle<()>)>,
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn sort_level(i: usize, level: &mut [Arc<SsTable>]) {
    if i == 0 {
        level.sort_unstable_by_key(|t| std::cmp::Reverse(t.id));
    } else {
        level.sort_unstable_by(|a, b| a.min.cmp(&b.min));
    }
}

impl Lsm {
    pub fn open(path: impl AsRef<Path>, opts: Options) -> Result<Self> {
        if !(1..=i32::MAX as usize).contains(&opts.memtable_size_bytes)
            || !(21..=65536).contains(&opts.block_size)
            || !(1..=64).contains(&opts.bloom_bits_per_key)
            || !(2..=32).contains(&opts.max_levels)
            || opts.l0_compaction_trigger == 0
            || opts.target_sst_size_bytes == 0
        {
            return Err(Error::InvalidArgument("invalid size, level count or compaction trigger"));
        }
        let dir = path.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let (manifest, mut catalog) = Manifest::open(&dir)?;
        let cache = BlockCache::new(opts.block_cache_bytes, opts.block_size);
        let mut levels = vec![vec![]; opts.max_levels];
        for (&id, &level) in &catalog.tables {
            if level >= opts.max_levels {
                return Err(Error::InvalidArgument("max_levels excludes existing data"));
            }
            let table = SsTable::open(&dir, id, cache.clone())?;
            catalog.seq = catalog.seq.max(table.max_seq);
            levels[level].push(table);
        }
        for (i, level) in levels.iter_mut().enumerate() {
            sort_level(i, level);
            if i > 0 && level.windows(2).any(|p| p[0].max >= p[1].min) {
                return Err(Error::Corruption("overlapping tables in sorted level"));
            }
        }
        let mut immutable = vec![];
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(id) =
                path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            match path.extension().and_then(|s| s.to_str()) {
                Some("wal") if id > catalog.retired => {
                    let (table, seq) = MemTable::recover(&dir, id)?;
                    catalog.next = catalog.next.max(id + 1);
                    catalog.seq = catalog.seq.max(seq);
                    if !table.list.read().is_empty() {
                        immutable.push(table);
                        continue;
                    }
                }
                Some("sst") if !catalog.tables.contains_key(&id) => {}
                Some("wal") => {}
                _ => continue,
            }
            fs::remove_file(path)?;
        }
        immutable.sort_unstable_by_key(|m| std::cmp::Reverse(m.id));
        let active = MemTable::create(&dir, catalog.next, opts.sync_writes)?;
        sync_dir(&dir)?;
        let mem = MemTables { active, immutable };
        let view = Version {
            seq: catalog.seq,
            mem,
            levels: Arc::new(levels),
            flushes: 0,
            compactions: 0,
            sst_bytes_written: 0,
        };
        let inner = Arc::new(Inner {
            dir,
            opts,
            cache,
            current: RwLock::new(Arc::new(view)),
            snapshots: Snapshots::default(),
            next: AtomicU64::new(catalog.next + 1),
            writer: Mutex::new(()),
            space: Condvar::new(),
            stalls: AtomicU64::new(0),
            manifest: Mutex::new(manifest),
            failure: OnceLock::new(),
        });
        let worker = if inner.opts.background_compaction {
            let db = inner.clone();
            let (tx, rx) = mpsc::sync_channel(1);
            let handle = thread::Builder::new().name("pomegranate".into()).spawn(move || {
                while rx.recv().is_ok() {
                    if db.maintain(false).is_err() {
                        break;
                    }
                }
            })?;
            Some((tx, handle))
        } else {
            None
        };
        Ok(Self { inner, worker })
    }

    pub fn put(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.write(std::iter::once((key.as_ref(), ValueKind::Put, value.as_ref())))
    }

    pub fn delete(&self, key: impl AsRef<[u8]>) -> Result<()> {
        self.write(std::iter::once((key.as_ref(), ValueKind::Delete, &[][..])))
    }

    pub fn write_batch(&self, batch: &WriteBatch) -> Result<()> {
        self.write(batch.entries())
    }

    fn begin_write(&self) -> Result<(MutexGuard<'_, ()>, Arc<MemTable>, u64)> {
        let db = &self.inner;
        let mut guard = db.writer.lock();
        loop {
            db.check()?;
            let view = db.current.read();
            let tx = match &self.worker {
                Some((tx, _)) if view.mem.immutable.len() >= MAX_IMMUTABLE => tx,
                _ => return Ok((guard, view.mem.active.clone(), view.seq)),
            };
            drop(view);
            // Recovery may already have filled the queue before the first rotation.
            let _ = tx.try_send(());
            db.stalls.fetch_add(1, Relaxed);
            db.space.wait(&mut guard);
        }
    }

    fn write<'a>(&self, entries: impl ExactSizeIterator<Item = Entry<'a>> + Clone) -> Result<()> {
        let count = entries.len();
        if count == 0 {
            return Ok(());
        }
        let db = &self.inner;
        let (guard, active, seq) = self.begin_write()?;
        let size = active.write(seq + 1, entries).inspect_err(|e| db.fail(e))?;
        Arc::make_mut(&mut db.current.write()).seq = seq + count as u64;
        if size >= db.opts.memtable_size_bytes {
            db.rotate().inspect_err(|e| db.fail(e))?;
            drop(guard);
            if let Some((tx, _)) = &self.worker {
                let _ = tx.try_send(());
            } else {
                db.maintain(false)?;
            }
        }
        Ok(())
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Bytes>> {
        let view = self.inner.current.read().clone();
        view.get(key.as_ref())
    }

    pub fn scan<'a>(&self, range: impl RangeBounds<&'a [u8]>) -> Result<LsmIter> {
        let view = self.inner.current.read().clone();
        view.scan(range)
    }

    pub fn snapshot(&self) -> Snapshot {
        let view = self.inner.current.read();
        let snapshots = self.inner.snapshots.clone();
        *snapshots.lock().entry(view.seq).or_default() += 1;
        Snapshot { view: view.clone(), snapshots }
    }

    fn flush_to_disk(&self, all: bool) -> Result<()> {
        let db = &self.inner;
        {
            let (_guard, active, _) = self.begin_write()?;
            if !active.list.read().is_empty() {
                db.rotate()?;
            }
        }
        db.maintain(all)
    }

    pub fn flush(&self) -> Result<()> {
        self.flush_to_disk(false)
    }

    pub fn compact(&self) -> Result<()> {
        self.flush_to_disk(true)
    }

    pub fn stats(&self) -> LsmStats {
        let db = &self.inner;
        let v = db.current.read();
        let memtable_bytes = v.mem.active.list.read().approx_bytes();
        LsmStats {
            last_seq: v.seq,
            memtable_bytes,
            immutable_memtables: v.mem.immutable.len(),
            write_stalls: db.stalls.load(Relaxed),
            flushes: v.flushes,
            compactions: v.compactions,
            sst_bytes_written: v.sst_bytes_written,
            level_files: v.levels.iter().map(Vec::len).collect(),
            level_bytes: v.levels.iter().map(|l| l.iter().map(|t| t.size).sum()).collect(),
            active_snapshots: db.snapshots.lock().values().sum(),
            block_cache_hits: db.cache.hits.load(Relaxed),
            block_cache_misses: db.cache.misses.load(Relaxed),
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some((tx, handle)) = self.worker.take() {
            drop(tx);
            handle.join().map_err(|_| io::Error::other("compaction thread panicked"))?;
        }
        self.inner.check()
    }

    pub fn close(mut self) -> Result<()> {
        self.stop()?;
        self.inner.current.read().mem.active.sync()
    }
}

impl Drop for Lsm {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl Inner {
    fn check(&self) -> Result<()> {
        if let Some(message) = self.failure.get() {
            return Err(io::Error::other(message.clone()).into());
        }
        Ok(())
    }

    fn fail(&self, error: &Error) {
        if !matches!(error, Error::InvalidArgument(_)) {
            let _ = self.failure.set(error.to_string());
            self.space.notify_all();
        }
    }

    fn rotate(&self) -> Result<()> {
        let next =
            MemTable::create(&self.dir, self.next.fetch_add(1, Relaxed), self.opts.sync_writes)?;
        sync_dir(&self.dir)?;
        Arc::make_mut(&mut self.current.write()).mem.rotate(next);
        Ok(())
    }

    fn builder(&self) -> Result<(u64, Builder)> {
        let id = self.next.fetch_add(1, Relaxed);
        Ok((id, Builder::new(&self.dir, id, self.opts.block_size, self.opts.bloom_bits_per_key)?))
    }

    fn finish(&self, (id, out): (u64, Builder)) -> Result<Arc<SsTable>> {
        out.finish()?;
        SsTable::open(&self.dir, id, self.cache.clone())
    }

    fn maintain(&self, all: bool) -> Result<()> {
        let mut log = self.manifest.lock();
        self.check()?;
        self.flush_pending(&mut log).and_then(|_| self.compact(&mut log, all)).inspect_err(|e| {
            let _guard = self.writer.lock();
            self.fail(e);
        })
    }

    fn flush_pending(&self, log: &mut Manifest) -> Result<()> {
        let pending = self.current.read().mem.immutable.clone();
        for mem in pending.iter().rev() {
            let (id, mut out) = self.builder()?;
            for r in mem.list.read().iter() {
                out.add(r.key, r.seq, r.kind, r.value)?;
            }
            self.install(log, 0, vec![self.finish((id, out))?], &[], mem.id)?;
        }
        Ok(())
    }

    // Publish a synced edit before switching readers. Old readers own their open files.
    fn install(
        &self,
        log: &mut Manifest,
        target: usize,
        outputs: Vec<Arc<SsTable>>,
        inputs: &[Vec<Arc<SsTable>>],
        retired: u64,
    ) -> Result<()> {
        let added: Vec<_> = outputs.iter().map(|t| (target, t.id)).collect();
        let removed: Vec<_> = inputs
            .iter()
            .enumerate()
            .flat_map(|(i, level)| level.iter().map(move |t| (i, t.id)))
            .collect();
        sync_dir(&self.dir)?;
        let seq = self.current.read().seq;
        log.commit(self.next.load(Relaxed), seq, retired, &added, &removed)?;
        {
            let mut current = self.current.write();
            let view = Arc::make_mut(&mut current);
            if retired != 0 {
                view.mem.immutable.pop();
                view.flushes += 1;
            } else {
                view.compactions += 1;
            }
            view.sst_bytes_written += outputs.iter().map(|t| t.size).sum::<u64>();
            let levels = Arc::make_mut(&mut view.levels);
            let ids: HashSet<_> = removed.iter().map(|&(_, id)| id).collect();
            for (i, run) in inputs.iter().enumerate() {
                if !run.is_empty() {
                    levels[i].retain(|t| !ids.contains(&t.id));
                }
            }
            levels[target].extend(outputs);
            sort_level(target, &mut levels[target]);
        }
        if retired != 0 {
            fs::remove_file(self.dir.join(format!("{retired}.wal")))?;
            let _guard = self.writer.lock();
            self.space.notify_all();
        }
        for (_, id) in removed {
            fs::remove_file(self.dir.join(format!("{id}.sst")))?;
        }
        Ok(())
    }

    fn select(&self, levels: &Levels) -> Option<(usize, Levels)> {
        let mut budget = self.opts.target_sst_size_bytes as u64;
        for (i, level) in levels[..levels.len() - 1].iter().enumerate() {
            let selected = if i == 0 {
                if level.len() < self.opts.l0_compaction_trigger {
                    continue;
                }
                level.clone()
            } else {
                budget = budget.saturating_mul(10);
                if level.iter().map(|t| t.size).sum::<u64>() <= budget {
                    continue;
                }
                vec![level.iter().max_by_key(|t| t.size).unwrap().clone()]
            };
            let lo = selected.iter().map(|t| &t.min).min().unwrap();
            let hi = selected.iter().map(|t| &t.max).max().unwrap();
            let mut inputs = vec![vec![]; levels.len()];
            inputs[i + 1] = levels[i + 1].iter().filter(|t| t.overlaps(lo, hi)).cloned().collect();
            inputs[i] = selected;
            return Some((i + 1, inputs));
        }
        None
    }

    fn compact(&self, log: &mut Manifest, all: bool) -> Result<()> {
        loop {
            let view = self.current.read().clone();
            let levels = &*view.levels;
            let (target, inputs) = if all {
                if levels.iter().all(Vec::is_empty) {
                    return Ok(());
                }
                (levels.len() - 1, levels.clone())
            } else if let Some(job) = self.select(levels) {
                job
            } else {
                return Ok(());
            };
            let oldest = self.snapshots.lock().keys().next().copied().unwrap_or(view.seq);
            let mut outputs = vec![];
            let mut builder: Option<(u64, Builder)> = None;
            let mut last = None;
            let mut settled = None;
            for row in MergeIter::tables(&inputs, &Bytes::new(), &Bound::Unbounded)? {
                let r = row?;
                if settled.as_ref() == Some(&r.key) {
                    continue;
                }
                // Keep every version above the oldest snapshot, then one visible base per key.
                if r.seq <= oldest {
                    settled = Some(r.key.clone());
                    if r.kind == ValueKind::Delete
                        && levels[target + 1..].iter().all(|l| candidate(l, &r.key).is_none())
                    {
                        continue;
                    }
                }
                if last.as_ref() != Some(&r.key)
                    && builder
                        .as_ref()
                        .is_some_and(|(_, b)| b.size() >= self.opts.target_sst_size_bytes)
                {
                    outputs.push(self.finish(builder.take().unwrap())?);
                }
                if builder.is_none() {
                    builder = Some(self.builder()?);
                }
                builder.as_mut().unwrap().1.add(&r.key, r.seq, r.kind, &r.value)?;
                last = Some(r.key);
            }
            if let Some(out) = builder {
                outputs.push(self.finish(out)?);
            }
            self.install(log, target, outputs, &inputs, 0)?;
            if all {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests;
