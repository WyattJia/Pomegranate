use crate::memtable::MemTables;
use crate::sstable::{past, SsTable};
use crate::{Bytes, Record, Result, ValueKind};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

pub(crate) type Levels = Vec<Vec<Arc<SsTable>>>;
type Source = Box<dyn Iterator<Item = Result<Record<Bytes>>> + Send>;
type Head = (Reverse<Bytes>, u64, usize, ValueKind, Bytes);

#[derive(Default)]
pub(crate) struct MergeIter {
    sources: Vec<Source>,
    heap: BinaryHeap<Head>,
    refill: Option<usize>,
}

impl MergeIter {
    fn pull(&mut self, i: usize) -> Result<()> {
        if let Some(r) = self.sources[i].next().transpose()? {
            self.heap.push((Reverse(r.key), r.seq, i, r.kind, r.value));
        }
        Ok(())
    }

    fn add(&mut self, src: Source) -> Result<()> {
        self.sources.push(src);
        self.pull(self.sources.len() - 1)
    }

    pub fn tables(levels: &Levels, start: &Bytes, end: &Bound<Bytes>) -> Result<Self> {
        let mut merge = Self::default();
        for t in &levels[0] {
            if t.max >= *start && !past(&t.min, end) {
                merge.add(Box::new(t.iter(start.clone(), end)))?;
            }
        }
        for level in &levels[1..] {
            let lo = level.partition_point(|t| t.max < *start);
            let run: Vec<_> =
                level[lo..].iter().take_while(|t| !past(&t.min, end)).cloned().collect();
            if !run.is_empty() {
                let from = start.clone();
                let end = end.clone();
                merge
                    .add(Box::new(run.into_iter().flat_map(move |t| t.iter(from.clone(), &end))))?;
            }
        }
        Ok(merge)
    }
}

impl Iterator for MergeIter {
    type Item = Result<Record<Bytes>>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(i) = self.refill.take() {
            if let Err(e) = self.pull(i) {
                self.heap.clear();
                return Some(Err(e));
            }
        }
        let (Reverse(key), seq, i, kind, value) = self.heap.pop()?;
        self.refill = Some(i);
        Some(Ok(Record { key, seq, kind, value }))
    }
}

pub struct LsmIter {
    merge: MergeIter,
    seq: u64,
    seen: Option<Bytes>,
    end: Bound<Bytes>,
}

impl LsmIter {
    pub(crate) fn new<'a>(
        seq: u64,
        mem: &MemTables,
        levels: &Levels,
        range: impl RangeBounds<&'a [u8]>,
    ) -> Result<Self> {
        let start = range.start_bound().cloned().map(Bytes::copy_from_slice);
        let end = range.end_bound().cloned().map(Bytes::copy_from_slice);
        let seen = if let Bound::Excluded(k) = &start { Some(k.clone()) } else { None };
        let from = match start {
            Bound::Included(k) | Bound::Excluded(k) => k,
            Bound::Unbounded => Bytes::new(),
        };
        let mut merge = MergeIter::tables(levels, &from, &end)?;
        for table in mem.iter().cloned() {
            let mut cursor = table.list.read().cursor(&from);
            let iter = std::iter::from_fn(move || {
                let list = table.list.read();
                let r = list.advance(&mut cursor)?;
                Some(Ok(Record {
                    key: Bytes::copy_from_slice(r.key),
                    seq: r.seq,
                    kind: r.kind,
                    value: Bytes::copy_from_slice(r.value),
                }))
            });
            merge.add(Box::new(iter))?;
        }
        Ok(Self { merge, seq, seen, end })
    }
}

impl Iterator for LsmIter {
    type Item = Result<(Bytes, Bytes)>;

    fn next(&mut self) -> Option<Self::Item> {
        for row in &mut self.merge {
            let r = match row {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            if past(&r.key, &self.end) {
                self.merge = MergeIter::default();
                return None;
            }
            if r.seq <= self.seq && self.seen.as_ref() != Some(&r.key) {
                self.seen = Some(r.key.clone());
                if r.kind == ValueKind::Put {
                    return Some(Ok((r.key, r.value)));
                }
            }
        }
        None
    }
}
