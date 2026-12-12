use crate::{Bytes, Error, Record, Result, ValueKind};
use bytes::{Buf, BufMut};
use std::fs::File;
use std::io::{Read, Write};
use std::ops::Range;
use std::path::Path;

pub(crate) type Entry<'a> = (&'a [u8], ValueKind, &'a [u8]);

#[derive(Default)]
pub struct WriteBatch {
    data: Vec<u8>,
    entries: Vec<(Range<usize>, ValueKind, Range<usize>)>,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> &mut Self {
        self.add(key.as_ref(), ValueKind::Put, value.as_ref())
    }

    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> &mut Self {
        self.add(key.as_ref(), ValueKind::Delete, &[])
    }

    fn add(&mut self, key: &[u8], kind: ValueKind, value: &[u8]) -> &mut Self {
        let start = self.data.len();
        let mid = start + key.len();
        self.data.extend_from_slice(key);
        self.data.extend_from_slice(value);
        self.entries.push((start..mid, kind, mid..self.data.len()));
        self
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn entries(&self) -> impl ExactSizeIterator<Item = Entry<'_>> + Clone {
        self.entries
            .iter()
            .map(|(key, kind, value)| (&self.data[key.clone()], *kind, &self.data[value.clone()]))
    }
}

pub(crate) fn put_blob(buf: &mut Vec<u8>, blob: &[u8]) {
    buf.put_u32_le(blob.len() as u32);
    buf.extend_from_slice(blob);
}

pub(crate) fn blob(buf: &mut Bytes) -> Result<Bytes> {
    let len = buf.try_get_u32_le()? as usize;
    if len > buf.len() {
        return Err(Error::Corruption("string length"));
    }
    Ok(buf.split_to(len))
}

// Little-endian frames contain CRC32(payload) and length. A second, inverted
// length prevents a damaged MANIFEST header from looking like a torn append.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Format {
    Wal = 8,
    Manifest = 12,
}

impl Format {
    pub fn seal(self, buf: &mut [u8]) {
        let (mut header, payload) = buf.split_at_mut(self as usize);
        let len = payload.len() as u32;
        header.put_u32_le(crc32fast::hash(payload));
        header.put_u32_le(len);
        if self == Self::Manifest {
            header.put_u32_le(!len);
        }
    }

    pub fn replay(self, mut file: &File, mut apply: impl FnMut(Bytes) -> Result<()>) -> Result<()> {
        let mut bytes = Vec::with_capacity(file.metadata()?.len() as usize);
        file.read_to_end(&mut bytes)?;
        let size = bytes.len() as u64;
        let mut data = Bytes::from(bytes);
        let mut valid = 0;
        while data.len() >= self as usize {
            let crc = data.get_u32_le();
            let len = data.get_u32_le();
            if self == Self::Manifest && data.get_u32_le() != !len {
                return Err(Error::Corruption("manifest frame length"));
            }
            if len as usize > data.len() {
                break;
            }
            let payload = data.split_to(len as usize);
            if crc != crc32fast::hash(&payload) {
                if self == Self::Wal && data.is_empty() {
                    break;
                }
                return Err(Error::Corruption("frame checksum"));
            }
            apply(payload)?;
            valid = size - data.len() as u64;
        }
        if valid < size {
            file.set_len(valid)?;
            file.sync_data()?;
        }
        Ok(())
    }
}

pub struct Wal {
    file: File,
    buf: Vec<u8>,
    sync: bool,
}

impl Wal {
    pub fn create(path: impl AsRef<Path>, sync: bool) -> Result<Self> {
        let file = File::create_new(path)?;
        Ok(Self { file, buf: Vec::new(), sync })
    }

    pub(crate) fn sync(&self) -> Result<()> {
        Ok(self.file.sync_data()?)
    }

    pub fn append(&mut self, first: u64, batch: &WriteBatch) -> Result<()> {
        self.append_entries(first, batch.entries())
    }

    pub(crate) fn append_entries<'a>(
        &mut self,
        first: u64,
        entries: impl ExactSizeIterator<Item = Entry<'a>> + Clone,
    ) -> Result<()> {
        let size = entries
            .clone()
            .map(|(key, kind, value)| {
                13 + key.len() + if kind == ValueKind::Put { 4 + value.len() } else { 0 }
            })
            .sum::<usize>();
        if size > i32::MAX as usize {
            return Err(Error::InvalidArgument("batch larger than 2 GiB"));
        }
        let buf = &mut self.buf;
        buf.clear();
        buf.reserve(12 + size);
        buf.resize(Format::Wal as usize, 0);
        buf.put_u32_le(entries.len() as u32);
        for (i, (key, kind, value)) in entries.enumerate() {
            buf.put_u64_le(first + i as u64);
            buf.put_u8(kind as u8);
            put_blob(buf, key);
            if kind == ValueKind::Put {
                put_blob(buf, value);
            }
        }
        Format::Wal.seal(buf);
        self.file.write_all(buf)?;
        if self.sync {
            self.file.sync_data()?;
        }
        Ok(())
    }

    pub fn recover(path: impl AsRef<Path>) -> Result<(Vec<Record<Bytes>>, u64)> {
        let mut entries = Vec::new();
        let mut max = 0;
        let file = File::options().read(true).write(true).open(path)?;
        Format::Wal.replay(&file, |mut buf| {
            for _ in 0..buf.try_get_u32_le()? {
                let seq = buf.try_get_u64_le()?;
                let kind = ValueKind::try_from(buf.try_get_u8()?)?;
                let key = blob(&mut buf)?;
                let value = if kind == ValueKind::Put { blob(&mut buf)? } else { Bytes::new() };
                entries.push(Record { key, seq, kind, value });
                max = max.max(seq);
            }
            if !buf.is_empty() {
                return Err(Error::Corruption("wal batch count"));
            }
            Ok(())
        })?;
        Ok((entries, max))
    }
}
