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
