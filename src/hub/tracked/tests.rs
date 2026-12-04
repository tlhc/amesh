use super::*;

fn map() -> Tracked<u32> {
    Tracked::restored(HashMap::from([("a".to_string(), 1), ("b".to_string(), 2)]))
}

#[test]
fn a_loaded_map_has_nothing_to_write() {
    assert!(map().changed().is_empty());
}

#[test]
fn every_change_names_its_key() {
    let mut map = map();
    *map.get_mut("a").unwrap() += 1;
    map.insert("c".into(), 3);
    map.remove("b");
    let changed: HashSet<String> = ["a", "b", "c"].into_iter().map(String::from).collect();
    assert_eq!(map.changed(), &changed);
    assert_eq!(map.get("a"), Some(&2));
    assert!(!map.contains_key("b"));
}

#[test]
fn a_missing_key_changes_nothing() {
    let mut map = map();
    assert!(map.get_mut("x").is_none());
    assert!(map.remove("x").is_none());
    assert!(map.changed().is_empty());
}

#[test]
fn a_write_clears_the_record() {
    let mut map = map();
    map.insert("c".into(), 3);
    map.written();
    assert!(map.changed().is_empty());
    assert_eq!(map.len(), 3);
}

fn numbered(count: u32) -> Tracked<u32> {
    Tracked::restored((0..count).map(|n| (format!("row-{n}"), n)).collect())
}

#[test]
fn a_copy_keeps_the_rows_it_was_handed() {
    let mut map = map();
    let copy = map.share();
    *map.get_mut("a").unwrap() += 10;
    map.insert("c".into(), 3);
    map.remove("b");
    assert_eq!(
        (copy.get("a"), copy.get("b"), copy.get("c"), copy.len()),
        (Some(&1), Some(&2), None, 2),
        "the copy changed with the table"
    );
    assert_eq!(
        (map.get("a"), map.get("b"), map.get("c"), map.len()),
        (Some(&11), None, Some(&3), 2)
    );
}

#[test]
fn a_copy_shares_its_rows_until_one_changes() {
    let mut map = numbered(2000);
    let copy = map.share();
    assert!(
        map.iter()
            .all(|(key, row)| std::ptr::eq(row, copy.get(key).unwrap())),
        "handing out a copy copied rows"
    );
    *map.get_mut("row-7").unwrap() += 1;
    let apart: Vec<&String> = map
        .iter()
        .filter(|(key, row)| !std::ptr::eq(*row, copy.get(*key).unwrap()))
        .map(|(key, _)| key)
        .collect();
    assert_eq!(apart, ["row-7"], "one change copied other rows");
}

#[test]
fn a_change_with_no_copy_out_stays_in_place() {
    let mut map = map();
    let before = map.get("a").unwrap() as *const u32;
    *map.get_mut("a").unwrap() += 1;
    assert!(
        std::ptr::eq(before, map.get("a").unwrap()),
        "a row nobody else holds was copied"
    );
}

#[test]
fn a_copy_of_a_copy_is_the_same_rows() {
    let map = numbered(10);
    let copy = map.share();
    let again = copy.clone();
    drop(map);
    assert_eq!(again.len(), 10);
    assert!(std::ptr::eq(
        copy.get("row-3").unwrap(),
        again.get("row-3").unwrap()
    ));
}

#[test]
fn every_row_is_read_once_whatever_shard_it_is_in() {
    let map = numbered(5000);
    assert_eq!(map.len(), 5000);
    assert!(!map.is_empty());
    let keys: HashSet<&String> = map.keys().collect();
    assert_eq!(keys.len(), 5000);
    assert_eq!(map.keys().count(), 5000, "a key was read twice");
    assert_eq!(
        map.values().map(|n| u64::from(*n)).sum::<u64>(),
        (0..5000u64).sum::<u64>()
    );
    assert!((0..5000).all(|n| map[&format!("row-{n}")] == n));
    assert!(map.contains_key("row-4999") && !map.contains_key("row-5000"));
    assert!(Tracked::<u32>::default().is_empty());
}

#[test]
fn a_replaced_or_removed_row_is_handed_back() {
    let mut map = map();
    let copy = map.share();
    assert_eq!(map.insert("a".into(), 5), Some(1));
    assert_eq!(map.remove("b"), Some(2));
    assert_eq!(map.insert("z".into(), 9), None);
    assert_eq!(
        copy.to_map(),
        HashMap::from([("a".into(), 1), ("b".into(), 2)])
    );
    assert_eq!(
        map.to_map(),
        HashMap::from([("a".into(), 5), ("z".into(), 9)])
    );
}

#[test]
fn a_walk_over_every_row_leaves_a_copy_alone() {
    let mut map = map();
    let copy = map.share();
    for row in map.values_mut() {
        *row += 100;
    }
    assert_eq!((copy.get("a"), copy.get("b")), (Some(&1), Some(&2)));
    assert_eq!((map.get("a"), map.get("b")), (Some(&101), Some(&102)));
    assert_eq!(map.changed().len(), 2);
    map.clear();
    assert!(map.is_empty());
    assert_eq!(copy.len(), 2);
}

#[test]
fn a_change_after_a_copy_copies_the_keys_of_one_shard() {
    let mut map = numbered(2000);
    let copy = map.share();
    let largest = copy.shards.iter().map(|shard| shard.len()).max().unwrap();
    assert!(largest < 40, "{largest} of 2000 rows are in one shard");
    *map.get_mut("row-7").unwrap() += 1;
    let shards = map.rows.shards.iter().zip(copy.shards.iter());
    assert_eq!(
        shards
            .filter(|(ours, theirs)| !Arc::ptr_eq(ours, theirs))
            .count(),
        1,
        "a change to one row copied the keys of other shards"
    );
}

#[test]
fn a_key_that_is_not_there_copies_nothing() {
    let mut map = numbered(10);
    let copy = map.share();
    assert!(map.get_mut("no such row").is_none());
    assert!(map.remove("no such row").is_none());
    assert!(
        Arc::ptr_eq(&map.rows.shards, &copy.shards),
        "a miss copied the list of shards"
    );
}
