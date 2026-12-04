use super::*;

#[test]
fn a_fact_hands_out_one_copy_until_it_changes() {
    let mut fact: Fact<Vec<u32>> = Fact::default();
    fact.push(1);
    let first = fact.share(Clone::clone);
    assert_eq!(fact.len(), 1);
    assert!(
        Arc::ptr_eq(&first, &fact.share(Clone::clone)),
        "a read made a new copy"
    );
    fact.push(2);
    let second = fact.share(Clone::clone);
    assert_eq!((&*first, &*second), (&vec![1], &vec![1, 2]));
}

#[test]
fn a_fact_is_copied_the_way_its_reader_needs_it() {
    let mut fact: Fact<Vec<u32>, usize> = Fact::default();
    fact.extend([4, 5, 6]);
    assert_eq!(*fact.share(Vec::len), 3);
    fact.pop();
    assert_eq!(*fact.share(Vec::len), 2);
}
