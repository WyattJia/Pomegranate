use super::*;
use crate::WriteBatch;

#[test]
fn freeze_and_recover_newest_first() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let create = |id| MemTable::create(dir.path(), id, false);
    let mut mem = MemTables { active: create(1)?, immutable: vec![] };
    let bytes = mem.active.write(1, WriteBatch::new().put("k", "v1").put("k", "v2").entries())?;
    assert!(bytes > 6);
    mem.rotate(create(2)?);
    mem.active.write(3, WriteBatch::new().delete("k").entries())?;
    mem.rotate(create(3)?);
    assert_eq!(mem.iter().map(|m| m.id).collect::<Vec<_>>(), [3, 2, 1]);
    assert_eq!(mem.iter().find_map(|m| m.get(b"k", 3)).unwrap().0, ValueKind::Delete);
    assert_eq!(mem.iter().find_map(|m| m.get(b"k", 2)).unwrap().1, "v2");
    let (recovered, seq) = MemTable::recover(dir.path(), 1)?;
    assert_eq!(seq, 2);
    assert_eq!(recovered.get(b"k", 1).unwrap().1, "v1");
    Ok(())
}
