use crate::{Bytes, Error, Result};

pub struct Bloom {
    bits: Bytes,
    k: u8,
}

fn probes(hash: u64, k: u8, size: usize) -> impl Iterator<Item = (usize, u8)> {
    let step = (hash >> 32) | 1;
    (0..k).map(move |i| {
        let bit = ((hash as u32 as u64 + i as u64 * step) % (size as u64 * 8)) as usize;
        (bit / 8, 1 << (bit % 8))
    })
}

impl Bloom {
    pub(crate) fn hash(key: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in key {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
        h = (h ^ (h >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ (h >> 33)
    }

    pub fn build<K: AsRef<[u8]>>(keys: impl IntoIterator<Item = K>, bits_per_key: usize) -> Bytes {
        let hashes: Vec<_> = keys.into_iter().map(|k| Self::hash(k.as_ref())).collect();
        Self::encode(&hashes, bits_per_key)
    }

    // CRC32 covers the bitmap and the trailing probe count.
    pub(crate) fn encode(hashes: &[u64], bits_per_key: usize) -> Bytes {
        let size = (hashes.len() * bits_per_key).div_ceil(8).max(8);
        let k = ((bits_per_key as f64 * std::f64::consts::LN_2).round() as u8).clamp(1, 30);
        let mut buf = vec![0; 4 + size];
        for &h in hashes {
            for (byte, mask) in probes(h, k, size) {
                buf[4 + byte] |= mask;
            }
        }
        buf.push(k);
        let crc = crc32fast::hash(&buf[4..]);
        buf[..4].copy_from_slice(&crc.to_le_bytes());
        buf.into()
    }

    pub fn from_bytes(data: Bytes) -> Result<Self> {
        if data.len() < 13 || data[..4] != crc32fast::hash(&data[4..]).to_le_bytes() {
            return Err(Error::Corruption("bloom checksum or length"));
        }
        let k = data[data.len() - 1];
        if !(1..=30).contains(&k) {
            return Err(Error::Corruption("bloom probe count"));
        }
        Ok(Self { bits: data.slice(4..data.len() - 1), k })
    }

    pub fn may_contain(&self, key: &[u8]) -> bool {
        probes(Self::hash(key), self.k, self.bits.len())
            .all(|(byte, mask)| self.bits[byte] & mask != 0)
    }
}
