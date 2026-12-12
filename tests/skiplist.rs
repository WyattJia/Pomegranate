use pomegranate::{SkipList, ValueKind::*};
use std::collections::BTreeMap;
use std::ops::Bound::*;

#[test]
fn versions_and_seek() {
    let mut list = SkipList::new();
    assert!(list.is_empty());
    list.insert(b"a", 7, Delete, b"");
    list.insert(b"a", 4, Put, b"v1");
    list.insert(b"a", u64::MAX, Put, b"v2");
    list.insert(b"c", 0, Put, b"");
    assert!(list.get(b"a", 3).is_none());
    assert_eq!(list.get(b"a", 6).unwrap().value, b"v1");
    assert_eq!(list.get(b"a", 7).unwrap().kind, Delete);
    assert_eq!(list.get(b"a", u64::MAX).unwrap().value, b"v2");
    assert!(list.get(b"b", 9).is_none());
    let mut iter = list.iter();
    iter.seek(b"b");
    assert_eq!(iter.next().unwrap().key, b"c");
    assert_eq!(iter.next(), None);
    iter.seek(b"a");
    assert_eq!(iter.map(|r| r.seq).collect::<Vec<_>>(), [u64::MAX, 7, 4, 0]);
    assert_eq!(list.len(), 4);
    assert!(list.approx_bytes() > 4);
}

#[test]
fn all_bounds() {
    let mut list = SkipList::new();
    let keys: &[&[u8]] = &[b"", b"a", b"b", b"b", b"c", b"d"];
    for (seq, key) in keys.iter().enumerate() {
        list.insert(key, seq as u64, Put, b"value");
    }
    for lo in [Included(&b"b"[..]), Excluded(&b"b"[..]), Unbounded] {
        for hi in [Included(&b"c"[..]), Excluded(&b"c"[..]), Unbounded] {
            let want: Vec<_> = keys
                .iter()
                .copied()
                .filter(|k| std::ops::RangeBounds::<&[u8]>::contains(&(lo, hi), k))
                .collect();
            assert_eq!(list.range((lo, hi)).map(|r| r.key).collect::<Vec<_>>(), want);
        }
    }
}

#[test]
fn differential_20000_operations() {
    use std::cmp::Reverse;
    let mut list = SkipList::new();
    let mut model = BTreeMap::new();
    let mut x = 407_u64;
    for seq in 1..=20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let key = ((x % 617) as u16).to_be_bytes();
        let kind = if x.is_multiple_of(3) { Delete } else { Put };
        let value = x.to_le_bytes();
        list.insert(&key, seq, kind, &value);
        model.insert((key, Reverse(seq)), (kind, value));
        let read_seq = (x >> 16) % (seq + 1);
        let expected = model
            .range((key, Reverse(read_seq))..)
            .next()
            .filter(|((k, _), _)| k == &key)
            .map(|((_, Reverse(s)), (t, v))| (*s, *t, v.as_slice()));
        assert_eq!(list.get(&key, read_seq).map(|r| (r.seq, r.kind, r.value)), expected);
    }
    assert_eq!(model.len(), list.len());
    for (r, ((k, Reverse(s)), (kind, v))) in list.iter().zip(model) {
        assert_eq!((r.key, r.seq, r.kind, r.value), (k.as_slice(), s, kind, v.as_slice()));
    }
}
