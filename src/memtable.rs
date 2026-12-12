use crate::wal::Entry;
use crate::{Bytes, Result, SkipList, ValueKind, Wal};
use parking_lot::{Mutex, RwLock};
use std::path::Path;
use std::sync::Arc;

pub(crate) struct MemTable {
    pub id: u64,
    pub list: RwLock<SkipList>,
    wal: Mutex<Option<Wal>>,
}

impl MemTable {
    pub fn create(path: &Path, id: u64, sync: bool) -> Result<Arc<Self>> {
        let wal = Wal::create(path.join(format!("{id}.wal")), sync)?;
        Ok(Arc::new(Self { id, list: RwLock::default(), wal: Mutex::new(Some(wal)) }))
    }

    pub fn recover(path: &Path, id: u64) -> Result<(Arc<Self>, u64)> {
        let (entries, seq) = Wal::recover(path.join(format!("{id}.wal")))?;
        let mut list = SkipList::new();
        for r in entries {
            list.insert(&r.key, r.seq, r.kind, &r.value);
        }
        Ok((Arc::new(Self { id, list: RwLock::new(list), wal: Mutex::new(None) }), seq))
    }

    pub fn write<'a>(
        &self,
        first: u64,
        entries: impl ExactSizeIterator<Item = Entry<'a>> + Clone,
    ) -> Result<usize> {
        self.wal.lock().as_mut().unwrap().append_entries(first, entries.clone())?;
        let mut list = self.list.write();
        for (i, (key, kind, value)) in entries.enumerate() {
            list.insert(key, first + i as u64, kind, value);
        }
        Ok(list.approx_bytes())
    }

    pub fn sync(&self) -> Result<()> {
        self.wal.lock().as_ref().unwrap().sync()
    }

    pub fn get(&self, key: &[u8], seq: u64) -> Option<(ValueKind, Bytes)> {
        self.list.read().get(key, seq).map(|r| (r.kind, Bytes::copy_from_slice(r.value)))
    }
}

#[derive(Clone)]
pub(crate) struct MemTables {
    pub active: Arc<MemTable>,
    pub immutable: Vec<Arc<MemTable>>,
}

impl MemTables {
    pub fn rotate(&mut self, next: Arc<MemTable>) {
        self.active.wal.lock().take();
        self.immutable.insert(0, std::mem::replace(&mut self.active, next));
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<MemTable>> {
        std::iter::once(&self.active).chain(&self.immutable)
    }
}

#[cfg(test)]
mod tests;
