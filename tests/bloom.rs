use pomegranate::{Bloom, Bytes, Error};

#[test]
fn persistent_filter_and_false_positives() {
    let data = Bloom::build((0u64..10_000).map(u64::to_le_bytes), 10);
    assert_eq!(data.last(), Some(&7));
    let filter = Bloom::from_bytes(data.clone()).unwrap();
    let reopened = Bloom::from_bytes(Bytes::copy_from_slice(&data)).unwrap();
    for n in 0u64..10_000 {
        assert!(filter.may_contain(&n.to_le_bytes()));
    }
    let mut false_positives = 0;
    for n in 10_000u64..110_000 {
        let key = n.to_le_bytes();
        let hit = filter.may_contain(&key);
        assert_eq!(hit, reopened.may_contain(&key));
        false_positives += usize::from(hit);
    }
    println!("{false_positives} false positives in 100000 probes");
    assert!(false_positives < 2000);
}

#[test]
fn empty_and_corrupt_filters() {
    let data = Bloom::build(std::iter::empty::<&[u8]>(), 10);
    assert!(!Bloom::from_bytes(data.clone()).unwrap().may_contain(b""));
    for i in 0..data.len() {
        let mut corrupt = data.to_vec();
        corrupt[i] ^= 0xff;
        assert!(matches!(Bloom::from_bytes(corrupt.into()), Err(Error::Corruption(_))));
        assert!(Bloom::from_bytes(data.slice(..i)).is_err());
    }
}
