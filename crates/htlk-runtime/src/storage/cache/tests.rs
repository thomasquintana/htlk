use super::*;

#[test]
fn decoded_budget_charges_nested_values_and_evicts_the_least_recent() {
    let first = hash_bytes(&[1]);
    let second = hash_bytes(&[2]);
    let third = hash_bytes(&[3]);
    let sample = EntityCache::new(Limits::default(), usize::MAX);
    sample.decode(first, &[1]).unwrap();
    let unit = sample.retained_bytes();
    assert!(unit >= size_of::<Value>() + 2 * size_of::<Entry>() + size_of::<[usize; 2]>());
    sample.decode(first, &[1]).unwrap();
    assert_eq!(sample.retained_bytes(), unit);
    let cache = EntityCache::new(Limits::default(), 2 * unit);
    let held = cache.decode(first, &[1]).unwrap();
    cache.decode(second, &[2]).unwrap();
    assert!(Arc::ptr_eq(&held, &cache.get(first).unwrap()));
    cache.decode(third, &[3]).unwrap();
    assert!(cache.get(second).is_none());
    assert_eq!(cache.retained_bytes(), 2 * unit);
    let nested = [0x88, 1, 2, 3, 4, 5, 6, 7, 8];
    cache.decode(hash_bytes(&nested), &nested).unwrap();
    assert!(cache.get(hash_bytes(&nested)).is_none());
    cache.invalidate(first);
    assert_eq!(*held, Value::Integer(1));
    assert!(cache.get(first).is_none());
    assert_eq!(cache.retained_bytes(), unit);
    let disabled = EntityCache::new(Limits::default(), 0);
    assert_eq!(disabled.decode(first, &[1]).unwrap(), held);
    assert!(disabled.get(first).is_none());
    assert!(cache.decode(first, &[2]).is_err());
    assert!(cache.decode(hash_bytes(&[0x18, 1]), &[0x18, 1]).is_err());
}

#[test]
fn large_map_keys_and_dynamic_leaves_must_not_fit_a_scalar_budget() {
    let limits = Limits::default();
    let value =
        Value::Map(cbor::Map::try_from_entries([("key".repeat(512), Value::Null)]).unwrap());
    let cache = EntityCache::new(limits.clone(), 1024);
    for item in [
        value,
        Value::Text("a".repeat(2048)),
        Value::Bytes(vec![5; 2048]),
    ] {
        let bytes = cbor::encode(&item, &limits).unwrap();
        let id = hash_bytes(&bytes);
        assert_eq!(*cache.decode(id, &bytes).unwrap(), item);
        assert_eq!(cache.retained_bytes(), 0);
        assert!(cache.get(id).is_none());
    }
}
