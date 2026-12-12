use crate::wal::Format;
use crate::{Error, Result};
use bytes::{Buf, BufMut};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

const MAGIC: u32 = u32::from_le_bytes(*b"POM1");

#[derive(Default)]
pub(crate) struct Catalog {
    pub tables: BTreeMap<u64, usize>,
    pub next: u64,
    pub seq: u64,
    pub retired: u64,
}

pub(crate) struct Manifest(File);

impl Manifest {
    pub fn open(dir: &Path) -> Result<(Self, Catalog)> {
        let path = dir.join("MANIFEST");
        let file = File::options().create(true).append(true).read(true).open(&path)?;
        file.try_lock().map_err(io::Error::from)?;
        let mut state = Catalog::default();
        Format::Manifest.replay(&file, |mut buf| {
            if buf.try_get_u32_le()? != MAGIC {
                return Err(Error::Corruption("manifest magic"));
            }
            let next = buf.try_get_u64_le()?;
            if next < state.next || next == 0 {
                return Err(Error::Corruption("manifest file id"));
            }
            state.next = next;
            state.seq = buf.try_get_u64_le()?;
            state.retired = state.retired.max(buf.try_get_u64_le()?);
            for _ in 0..buf.try_get_u32_le()? {
                let level = buf.try_get_u32_le()? as usize;
                let id = buf.try_get_u64_le()?;
                if id >= state.next || state.tables.insert(id, level).is_some() {
                    return Err(Error::Corruption("manifest addition"));
                }
            }
            for _ in 0..buf.try_get_u32_le()? {
                let level = buf.try_get_u32_le()? as usize;
                let id = buf.try_get_u64_le()?;
                if state.tables.remove(&id) != Some(level) {
                    return Err(Error::Corruption("manifest removal"));
                }
            }
            if !buf.is_empty() {
                return Err(Error::Corruption("manifest length"));
            }
            Ok(())
        })?;
        let mut manifest = Self(file);
        // An empty catalog cannot prove that existing SSTs are safe to unlink.
        if state.next == 0 {
            for entry in dir.read_dir()? {
                if entry?.path().extension().is_some_and(|ext| ext == "sst") {
                    return Err(Error::Corruption("missing manifest for existing tables"));
                }
            }
            state.next = 1;
            manifest.commit(1, 0, 0, &[], &[])?;
        }
        Ok((manifest, state))
    }

    // FIFO flush makes the retired WAL id a high-water mark.
    pub fn commit(
        &mut self,
        next: u64,
        seq: u64,
        retired: u64,
        added: &[(usize, u64)],
        removed: &[(usize, u64)],
    ) -> Result<()> {
        let mut buf = vec![0; Format::Manifest as usize];
        buf.put_u32_le(MAGIC);
        buf.put_u64_le(next);
        buf.put_u64_le(seq);
        buf.put_u64_le(retired);
        for entries in [added, removed] {
            buf.put_u32_le(entries.len() as u32);
            for &(level, id) in entries {
                buf.put_u32_le(level as u32);
                buf.put_u64_le(id);
            }
        }
        Format::Manifest.seal(&mut buf);
        self.0.write_all(&buf)?;
        self.0.sync_data()?;
        Ok(())
    }
}
