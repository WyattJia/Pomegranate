use std::ops::{Bound, RangeBounds};

const MAX_HEIGHT: usize = 20;
const NIL: u32 = u32::MAX;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u8)]
pub enum ValueKind {
    Delete = 0,
    Put = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record<B> {
    pub key: B,
    pub seq: u64,
    pub kind: ValueKind,
    pub value: B,
}

struct Node {
    seq_and_kind: u64,
    seq_hi: u8,
    height: u8,
    start: u32,
    key_len: u32,
    value_len: u32,
    tower: u32,
}

impl Node {
    fn seq(&self) -> u64 {
        (self.seq_and_kind >> 1) | ((self.seq_hi as u64) << 63)
    }
}

pub struct SkipList {
    arena: Vec<u8>,
    nodes: Vec<Node>,
    towers: Vec<u32>,
    height: usize,
    seed: u64,
}

impl Default for SkipList {
    fn default() -> Self {
        Self::new()
    }
}

impl SkipList {
    pub fn new() -> Self {
        Self {
            arena: Vec::new(),
            nodes: Vec::new(),
            towers: vec![NIL; MAX_HEIGHT],
            height: 1,
            seed: 0xbac0_ffee_5eed_1234,
        }
    }

    fn random_height(&mut self) -> usize {
        self.seed ^= self.seed >> 12;
        self.seed ^= self.seed << 25;
        self.seed ^= self.seed >> 27;
        let rnd = self.seed.wrapping_mul(0x2545_f491_4f6c_dd1d);
        (rnd.trailing_zeros() as usize / 2 + 1).min(MAX_HEIGHT)
    }

    fn key(&self, n: &Node) -> &[u8] {
        &self.arena[n.start as usize..(n.start + n.key_len) as usize]
    }

    fn record(&self, id: u32) -> Record<&[u8]> {
        let n = &self.nodes[id as usize];
        let value = (n.start + n.key_len) as usize;
        Record {
            key: self.key(n),
            seq: n.seq(),
            kind: if n.seq_and_kind & 1 == 0 { ValueKind::Delete } else { ValueKind::Put },
            value: &self.arena[value..value + n.value_len as usize],
        }
    }

    // Internal order is (key ascending, sequence descending). Tower zero is the head.
    fn locate(&self, key: &[u8], seq: u64, mut visit: impl FnMut(usize, usize)) -> u32 {
        let mut base = 0;
        for level in (0..self.height).rev() {
            loop {
                let id = self.towers[base + level];
                if id == NIL {
                    break;
                }
                let n = &self.nodes[id as usize];
                if !self.key(n).cmp(key).then_with(|| seq.cmp(&n.seq())).is_lt() {
                    break;
                }
                base = n.tower as usize;
            }
            visit(level, base + level);
        }
        self.towers[base]
    }

    pub fn insert(&mut self, key: &[u8], seq: u64, kind: ValueKind, value: &[u8]) {
        let height = self.random_height();
        self.height = self.height.max(height);
        let mut prev = [0; MAX_HEIGHT];
        self.locate(key, seq, |level, slot| prev[level] = slot);
        let node = Node {
            start: self.arena.len() as u32,
            key_len: key.len() as u32,
            value_len: value.len() as u32,
            seq_and_kind: seq << 1 | kind as u64,
            seq_hi: (seq >> 63) as u8,
            tower: self.towers.len() as u32,
            height: height as u8,
        };
        self.arena.extend_from_slice(key);
        self.arena.extend_from_slice(value);
        for &slot in &prev[..node.height as usize] {
            self.towers.push(self.towers[slot]);
            self.towers[slot] = self.nodes.len() as u32;
        }
        self.nodes.push(node);
    }

    pub fn get(&self, key: &[u8], seq: u64) -> Option<Record<&[u8]>> {
        let id = self.locate(key, seq, |_, _| {});
        (id != NIL).then(|| self.record(id)).filter(|r| r.key == key)
    }

    pub(crate) fn cursor(&self, key: &[u8]) -> u32 {
        self.locate(key, u64::MAX, |_, _| {})
    }

    pub(crate) fn advance(&self, id: &mut u32) -> Option<Record<&[u8]>> {
        let current = *id;
        if current == NIL {
            return None;
        }
        *id = self.towers[self.nodes[current as usize].tower as usize];
        Some(self.record(current))
    }

    pub fn iter(&self) -> Iter<'_> {
        Iter { list: self, id: self.towers[0] }
    }

    pub fn range<'a>(
        &'a self,
        range: impl RangeBounds<&'a [u8]> + 'a,
    ) -> impl Iterator<Item = Record<&'a [u8]>> {
        let mut iter = self.iter();
        if let Bound::Included(key) | Bound::Excluded(key) = range.start_bound() {
            iter.seek(key);
        }
        let start = range.start_bound().cloned();
        iter.skip_while(move |r| start == Bound::Excluded(r.key)).take_while(move |r| {
            match range.end_bound() {
                Bound::Included(k) => r.key <= *k,
                Bound::Excluded(k) => r.key < *k,
                Bound::Unbounded => true,
            }
        })
    }

    pub fn approx_bytes(&self) -> usize {
        self.arena.len() + self.nodes.len() * std::mem::size_of::<Node>() + self.towers.len() * 4
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

pub struct Iter<'a> {
    list: &'a SkipList,
    id: u32,
}

impl Iter<'_> {
    pub fn seek(&mut self, key: &[u8]) {
        self.id = self.list.cursor(key);
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = Record<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        self.list.advance(&mut self.id)
    }
}
