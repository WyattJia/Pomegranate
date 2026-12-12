use crate::wal::{blob, put_blob};
use crate::{Bloom, Bytes, Error, Record, Result, ValueKind};
use bytes::{Buf, BufMut};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

const MAGIC: &[u8] = b"POMESST1";
const FOOTER: u64 = 52;

fn read(file: &File, offset: u64, len: usize) -> Result<Bytes> {
    let mut buf = vec![0; len];
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(file, &mut buf, offset)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < len {
            let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(Error::Corruption("short block"));
            }
            done += n;
        }
    }
    Ok(buf.into())
}

fn checked(mut bytes: Bytes) -> Result<Bytes> {
    let end = bytes.len().saturating_sub(4);
    if bytes[end..] != crc32fast::hash(&bytes[..end]).to_le_bytes() {
        return Err(Error::Corruption("sst checksum"));
    }
    bytes.truncate(end);
    Ok(bytes)
}

pub(crate) struct Builder {
    writer: BufWriter<File>,
    block_size: usize,
    bits: usize,
    data: Vec<u8>,
    offsets: Vec<u16>,
    index: Vec<u8>,
    hashes: Vec<u64>,
    last: Vec<u8>,
    last_seq: u64,
    min_seq: u64,
    max_seq: u64,
    offset: u64,
}

impl Builder {
    pub fn new(dir: &Path, id: u64, block_size: usize, bits: usize) -> Result<Self> {
        let file = File::create_new(dir.join(format!("{id}.sst")))?;
        Ok(Self {
            writer: BufWriter::new(file),
            block_size,
            bits,
            data: Vec::with_capacity(block_size),
            offsets: vec![],
            index: vec![],
            hashes: vec![],
            last: vec![],
            last_seq: 0,
            min_seq: u64::MAX,
            max_seq: 0,
            offset: 0,
        })
    }

    pub fn size(&self) -> usize {
        self.offset as usize + self.data.len() + 2 * self.offsets.len() + self.index.len()
    }

    // Data block: (key length, key, seq, kind, value)*, u16 offsets, u16 count, CRC32.
    pub fn add(&mut self, key: &[u8], seq: u64, kind: ValueKind, value: &[u8]) -> Result<()> {
        let len = self.data.len() + 2 * self.offsets.len() + 21 + key.len() + value.len();
        if !self.data.is_empty() && len > self.block_size {
            self.flush_block()?;
        }
        if self.data.is_empty() {
            put_blob(&mut self.index, key);
        }
        if self.hashes.is_empty() || key != self.last {
            self.hashes.push(Bloom::hash(key));
            self.last.clear();
            self.last.extend_from_slice(key);
        }
        self.last_seq = seq;
        self.min_seq = self.min_seq.min(seq);
        self.max_seq = self.max_seq.max(seq);
        self.offsets.push(self.data.len() as u16);
        put_blob(&mut self.data, key);
        self.data.put_u64_le(seq);
        self.data.put_u8(kind as u8);
        self.data.extend_from_slice(value);
        Ok(())
    }

    fn flush_block(&mut self) -> Result<()> {
        for &offset in &self.offsets {
            self.data.put_u16_le(offset);
        }
        self.data.put_u16_le(self.offsets.len() as u16);
        self.data.put_u32_le(crc32fast::hash(&self.data));
        self.writer.write_all(&self.data)?;
        put_blob(&mut self.index, &self.last);
        self.index.put_u64_le(self.last_seq);
        self.index.put_u64_le(self.offset);
        self.index.put_u32_le(self.data.len() as u32);
        self.offset += self.data.len() as u64;
        self.data.clear();
        self.offsets.clear();
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.flush_block()?;
        self.index.put_u32_le(crc32fast::hash(&self.index));
        let bloom = Bloom::encode(&self.hashes, self.bits);
        self.writer.write_all(&self.index)?;
        self.writer.write_all(&bloom)?;
        let mut footer = Vec::with_capacity(FOOTER as usize);
        footer.put_u64_le(self.offset);
        footer.put_u32_le(self.index.len() as u32);
        footer.put_u64_le(self.offset + self.index.len() as u64);
        footer.put_u32_le(bloom.len() as u32);
        footer.put_u64_le(self.min_seq);
        footer.put_u64_le(self.max_seq);
        footer.extend_from_slice(MAGIC);
        footer.put_u32_le(crc32fast::hash(&footer));
        self.writer.write_all(&footer)?;
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Block {
    data: Bytes,
    end: usize,
    count: usize,
}

impl Block {
    fn decode(data: Bytes) -> Result<Self> {
        let data = checked(data)?;
        let len = data.len();
        if len < 2 {
            return Err(Error::Corruption("short block"));
        }
        let count = (&data[len - 2..]).get_u16_le() as usize;
        if count == 0 || 2 * count + 2 > len {
            return Err(Error::Corruption("offset count"));
        }
        let block = Self { data, end: len - 2 - 2 * count, count };
        let mut end = block.end;
        for i in (0..count).rev() {
            let start = block.offset(i);
            if start + 13 > end {
                return Err(Error::Corruption("record offset"));
            }
            let key_len = (&block.data[start..]).get_u32_le() as usize;
            if start + 13 + key_len > end || block.data[start + 12 + key_len] > 1 {
                return Err(Error::Corruption("record header"));
            }
            end = start;
        }
        if end != 0 {
            return Err(Error::Corruption("first offset"));
        }
        Ok(block)
    }

    fn offset(&self, i: usize) -> usize {
        if i == self.count {
            self.end
        } else {
            (&self.data[self.end + 2 * i..]).get_u16_le() as usize
        }
    }

    fn row(&self, i: usize) -> Record<&[u8]> {
        let mut data = &self.data[self.offset(i)..self.offset(i + 1)];
        let len = data.get_u32_le() as usize;
        let (key, mut tail) = data.split_at(len);
        let seq = tail.get_u64_le();
        let kind = if tail.get_u8() == 0 { ValueKind::Delete } else { ValueKind::Put };
        Record { key, seq, kind, value: tail }
    }

    fn seek(&self, key: &[u8], seq: u64) -> usize {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let r = self.row(mid);
            if r.key.cmp(key).then_with(|| seq.cmp(&r.seq)).is_lt() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn entry(&self, i: usize) -> Record<Bytes> {
        let r = self.row(i);
        Record {
            key: self.data.slice_ref(r.key),
            value: self.data.slice_ref(r.value),
            seq: r.seq,
            kind: r.kind,
        }
    }
}

type CacheKey = (u64, u64);

#[derive(Default)]
struct Shard {
    blocks: HashMap<CacheKey, (Block, bool)>,
    clock: VecDeque<CacheKey>,
    used: usize,
}

pub(crate) struct BlockCache {
    shards: Vec<Mutex<Shard>>,
    budget: usize,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
}

impl BlockCache {
    pub fn new(bytes: usize, block_size: usize) -> Arc<Self> {
        let n = (bytes / block_size.max(4096)).clamp(1, 16);
        Arc::new(Self {
            shards: (0..n).map(|_| Mutex::default()).collect(),
            budget: bytes / n,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    fn load(&self, table: &SsTable, fence: &Fence) -> Result<Block> {
        let key = (table.id, fence.offset);
        let index =
            (table.id ^ (fence.offset >> 6) ^ (fence.offset >> 12)) as usize % self.shards.len();
        let shard = &self.shards[index];
        if let Some((block, referenced)) = shard.lock().blocks.get_mut(&key) {
            *referenced = true;
            self.hits.fetch_add(1, Relaxed);
            return Ok(block.clone());
        }
        self.misses.fetch_add(1, Relaxed);
        let len = fence.len as usize;
        let block = Block::decode(read(&table.file, fence.offset, len)?)?;
        let mut shard = shard.lock();
        if len <= self.budget && !shard.blocks.contains_key(&key) {
            while shard.used + len > self.budget {
                let old = shard.clock.pop_front().unwrap();
                let (_, referenced) = shard.blocks.get_mut(&old).unwrap();
                if std::mem::take(referenced) {
                    shard.clock.push_back(old);
                } else {
                    let (evicted, _) = shard.blocks.remove(&old).unwrap();
                    shard.used -= evicted.data.len() + 4;
                }
            }
            shard.used += len;
            shard.clock.push_back(key);
            shard.blocks.insert(key, (block.clone(), false));
        }
        Ok(block)
    }
}

pub(crate) fn past(key: &Bytes, end: &Bound<Bytes>) -> bool {
    match end {
        Bound::Included(k) => key > k,
        Bound::Excluded(k) => key >= k,
        Bound::Unbounded => false,
    }
}

struct Fence {
    first: Bytes,
    last: Bytes,
    last_seq: u64,
    offset: u64,
    len: u32,
}

pub(crate) struct SsTable {
    pub id: u64,
    pub size: u64,
    pub min: Bytes,
    pub max: Bytes,
    pub min_seq: u64,
    pub max_seq: u64,
    file: File,
    index: Vec<Fence>,
    bloom: Bloom,
    cache: Arc<BlockCache>,
}

impl SsTable {
    pub fn open(dir: &Path, id: u64, cache: Arc<BlockCache>) -> Result<Arc<Self>> {
        let file = File::open(dir.join(format!("{id}.sst")))?;
        let size = file.metadata()?.len();
        let footer = size.checked_sub(FOOTER).ok_or(Error::Corruption("short sst"))?;
        let mut buf = checked(read(&file, footer, FOOTER as usize)?)?;
        let (io, il) = (buf.get_u64_le(), buf.get_u32_le());
        let (bo, bl) = (buf.get_u64_le(), buf.get_u32_le());
        let (min_seq, max_seq) = (buf.get_u64_le(), buf.get_u64_le());
        if buf != MAGIC
            || min_seq > max_seq
            || io.checked_add(il as u64) != Some(bo)
            || bo.checked_add(bl as u64) != Some(footer)
        {
            return Err(Error::Corruption("sst footer"));
        }
        let mut buf = checked(read(&file, io, il as usize)?)?;
        let mut index: Vec<Fence> = vec![];
        let mut pos = 0;
        while !buf.is_empty() {
            let first = blob(&mut buf)?;
            let last = blob(&mut buf)?;
            let last_seq = buf.try_get_u64_le()?;
            let offset = buf.try_get_u64_le()?;
            let len = buf.try_get_u32_le()?;
            if offset != pos
                || len < 21
                || first > last
                || index.last().is_some_and(|f| f.last > first)
            {
                return Err(Error::Corruption("sst fence"));
            }
            index.push(Fence { first, last, last_seq, offset, len });
            pos += len as u64;
        }
        if pos != io || index.is_empty() {
            return Err(Error::Corruption("sst index"));
        }
        let bloom = Bloom::from_bytes(read(&file, bo, bl as usize)?)?;
        let min = index[0].first.clone();
        let max = index.last().unwrap().last.clone();
        Ok(Arc::new(Self { id, size, min, max, min_seq, max_seq, file, index, bloom, cache }))
    }

    pub fn overlaps(&self, lo: &[u8], hi: &[u8]) -> bool {
        self.min <= hi && self.max >= lo
    }

    pub fn get(&self, key: &[u8], seq: u64) -> Result<Option<(ValueKind, Bytes)>> {
        if seq < self.min_seq || !self.overlaps(key, key) || !self.bloom.may_contain(key) {
            return Ok(None);
        }
        // The last sequence disambiguates blocks split inside a long version chain.
        let i = self.index.partition_point(|f| f.last < key || (f.last == key && f.last_seq > seq));
        if let Some(f) = self.index.get(i).filter(|f| f.first <= key) {
            let block = self.cache.load(self, f)?;
            let pos = block.seek(key, seq);
            if pos < block.count {
                let r = block.row(pos);
                if r.key == key {
                    return Ok(Some((r.kind, block.data.slice_ref(r.value))));
                }
            }
        }
        Ok(None)
    }

    pub fn iter(
        self: &Arc<Self>,
        start: Bytes,
        end: &Bound<Bytes>,
    ) -> impl Iterator<Item = Result<Record<Bytes>>> + Send + 'static {
        let table = self.clone();
        let mut next = self.index.partition_point(|f| f.last < start);
        let limit = self.index.partition_point(|f| !past(&f.first, end));
        let mut block = Block::default();
        let mut pos = 0;
        std::iter::from_fn(move || {
            if pos == block.count {
                let fence = table.index[..limit].get(next)?;
                next += 1;
                block = match table.cache.load(&table, fence) {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                pos = if fence.first < start { block.seek(&start, u64::MAX) } else { 0 };
            }
            let r = block.entry(pos);
            pos += 1;
            Some(Ok(r))
        })
    }
}

#[cfg(test)]
mod tests;
