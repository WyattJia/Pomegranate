use pomegranate::{Error, ValueKind::*, Wal, WriteBatch};
use std::{fs, path::Path};

fn write_log(path: &Path) -> usize {
    let mut wal = Wal::create(path, true).unwrap();
    wal.append(1, WriteBatch::new().put(b"k", b"v1").put([], [])).unwrap();
    wal.append(3, WriteBatch::new().delete(b"k")).unwrap();
    let boundary = fs::metadata(path).unwrap().len() as usize;
    wal.append(4, WriteBatch::new().put("k", "v2").put("foo", "bar").delete("foo")).unwrap();
    boundary
}

#[test]
fn replay_batches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("1.wal");
    write_log(&path);
    let (rows, seq) = Wal::recover(&path).unwrap();
    assert_eq!(seq, 6);
    let actual: Vec<_> = rows.iter().map(|r| (r.seq, r.kind, &r.key[..], &r.value[..])).collect();
    let expected: &[(u64, _, &[u8], &[u8])] = &[
        (1, Put, b"k", b"v1"),
        (2, Put, b"", b""),
        (3, Delete, b"k", b""),
        (4, Put, b"k", b"v2"),
        (5, Put, b"foo", b"bar"),
        (6, Delete, b"foo", b""),
    ];
    assert_eq!(actual, expected);
}

#[test]
fn torn_tail_at_every_offset_and_bad_final_crc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("1.wal");
    let boundary = write_log(&path);
    let mut all = fs::read(&path).unwrap();
    *all.last_mut().unwrap() ^= 0xff;
    for end in boundary..=all.len() {
        fs::write(&path, &all[..end]).unwrap();
        let (rows, seq) = Wal::recover(&path).unwrap();
        assert_eq!((rows.len(), seq), (3, 3));
        assert_eq!(fs::read(&path).unwrap(), &all[..boundary]);
    }
}

#[test]
fn bad_middle_crc_or_invalid_record_fails_without_truncating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("1.wal");
    write_log(&path);
    let mut data = fs::read(&path).unwrap();
    data[20] = 12;
    let len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    for fix_crc in [false, true] {
        if fix_crc {
            let checksum = crc32fast::hash(&data[8..8 + len]);
            data[..4].copy_from_slice(&checksum.to_le_bytes());
        }
        fs::write(&path, &data).unwrap();
        assert!(matches!(Wal::recover(&path), Err(Error::Corruption(_))));
        assert_eq!(fs::read(&path).unwrap(), data);
    }
}
