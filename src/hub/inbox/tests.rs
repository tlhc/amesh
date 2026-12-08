use super::*;
use serde_json::json;
use std::time::Duration;

#[test]
fn stuck_below_two_seconds_and_at_boundary() {
    let mut inbox = Inbox::default();
    assert_eq!(inbox.stuck("p", 100), None);
    inbox.put("p", vec![]);
    assert_eq!(inbox.stuck("p", 100), None);
    inbox.put("p", vec![QueuedRecord::new(json!({"id": "a"}), 100)]);
    assert_eq!(inbox.stuck("p", 101), None);
    assert_eq!(inbox.stuck("p", 102), Some((1, 100)));
}

#[test]
fn stuck_counts_recent_records_with_oldest() {
    let mut inbox = Inbox::default();
    inbox.put(
        "p",
        vec![
            QueuedRecord::new(json!({}), 100),
            QueuedRecord::new(json!({}), 102),
        ],
    );
    assert_eq!(inbox.stuck("p", 102), Some((2, 100)));
}

#[test]
fn stuck_uses_minimum_timestamp_not_front() {
    let mut inbox = Inbox::default();
    inbox.put(
        "p",
        vec![
            QueuedRecord::new(json!({}), 102),
            QueuedRecord::new(json!({}), 100),
        ],
    );
    assert_eq!(inbox.stuck("p", 102), Some((2, 100)));
}

#[test]
fn stuck_future_timestamp_saturates() {
    let mut inbox = Inbox::default();
    inbox.put("p", vec![QueuedRecord::new(json!({}), 103)]);
    assert_eq!(inbox.stuck("p", 102), None);
}

#[test]
fn enqueue_never_drops_a_record() {
    let mut inbox = Inbox::default();
    inbox.enqueue(
        "p",
        (0..super::super::INBOX_MAX + 2).map(|i| QueuedRecord::new(json!({"id": i}), 0)),
    );
    assert_eq!(inbox.count("p"), super::super::INBOX_MAX + 2);
    assert_eq!(inbox.records("p")[0].event()["id"], 0);
}

#[test]
fn new_handoff_supersedes_same_topic() {
    let mut inbox = Inbox::default();
    inbox.enqueue(
        "p",
        [
            QueuedRecord::new(json!({"handoff": true, "topic": "a", "id": "old"}), 0),
            QueuedRecord::new(json!({"handoff": true, "topic": "b", "id": "other"}), 0),
            QueuedRecord::new(json!({"handoff": true, "topic": "a", "id": "new"}), 0),
        ],
    );
    assert_eq!(
        inbox.records("p"),
        &[
            QueuedRecord::new(json!({"handoff": true, "topic": "b", "id": "other"}), 0),
            QueuedRecord::new(json!({"handoff": true, "topic": "a", "id": "new"}), 0)
        ]
    );
}

#[test]
fn acknowledge_matches_id_and_cleans_empty_queue() {
    let mut inbox = Inbox::default();
    inbox.enqueue(
        "p",
        [
            QueuedRecord::new(json!({"id": "a"}), 0),
            QueuedRecord::new(json!({"id": "b"}), 0),
        ],
    );
    assert!(!inbox.acknowledge("p", "unknown"));
    assert!(inbox.acknowledge("p", "a"));
    assert_eq!(
        inbox.records("p"),
        &[QueuedRecord::new(json!({"id": "b"}), 0)]
    );
    assert!(inbox.acknowledge("p", "b"));
    assert_eq!(inbox.iter().count(), 0);
    assert!(!inbox.acknowledge("p", "b"));
}

#[test]
fn transfer_deduplicates_against_target_and_preserves_order() {
    let mut inbox = Inbox::default();
    inbox.put(
        "to",
        vec![
            QueuedRecord::new(json!({"id": "target"}), 90),
            QueuedRecord::new(json!({"id": "duplicate"}), 91),
        ],
    );
    inbox.put(
        "from",
        vec![
            QueuedRecord::new(json!({"id": "duplicate"}), 91),
            QueuedRecord::new(json!({"id": "moved"}), 100),
            QueuedRecord::new(json!({"id": "moved"}), 101),
        ],
    );
    inbox.transfer_owed("from", "to");
    assert_eq!(
        inbox.records("to"),
        &[
            QueuedRecord::new(json!({"id": "target"}), 90),
            QueuedRecord::new(json!({"id": "duplicate"}), 91),
            QueuedRecord::new(json!({"id": "moved"}), 100),
            QueuedRecord::new(json!({"id": "moved"}), 101)
        ]
    );
    assert_eq!(inbox.count("from"), 0);
}

#[test]
fn retain_all_cleans_empty_queues() {
    let mut inbox = Inbox::default();
    inbox.put("drop", vec![QueuedRecord::new(json!({"keep": true}), 100)]);
    inbox.put(
        "keep",
        vec![
            QueuedRecord::new(json!({"keep": true}), 100),
            QueuedRecord::new(json!({"keep": false}), 100),
        ],
    );
    inbox.retain_all(|peer, record| peer == "keep" && record.event()["keep"] == true);
    assert_eq!(inbox.iter().count(), 1);
    assert_eq!(
        inbox.records("keep"),
        &[QueuedRecord::new(json!({"keep": true}), 100)]
    );
}

#[test]
fn a_lease_ends_once_none_of_its_records_is_queued() {
    let mut inbox = Inbox::default();
    let now = Instant::now();
    let until = now + std::time::Duration::from_secs(60);
    let records = ["a", "b", "c"].map(|id| QueuedRecord::new(json!({"id": id}), 100));
    inbox.put("p", records.to_vec());
    inbox.lease("p", "lease", vec!["a".into(), "b".into()], until);
    assert!(inbox.acknowledge("p", "a"));
    assert_eq!(
        inbox.lease_end("p", now),
        Some(until),
        "a lease holds while one of its records is queued"
    );
    assert!(inbox.acknowledge("p", "b"));
    assert_eq!(
        inbox.lease_end("p", now),
        None,
        "with its records gone another way it holds nothing back, whatever else is queued"
    );
}

type Told = HashMap<String, Vec<(Option<String>, u64)>>;

fn told(inbox: &mut Inbox) -> Told {
    let queues = inbox.share();
    queues
        .iter()
        .map(|(peer, queue)| (peer.clone(), queue.to_vec()))
        .collect()
}

/* the same, read off the queues themselves */
fn held(inbox: &Inbox) -> Told {
    let id = |record: &QueuedRecord| record.event()["id"].as_str().map(str::to_string);
    inbox
        .queues()
        .iter()
        .map(|(peer, queue)| {
            let queue = queue.iter().map(|r| (id(r), r.queued_at())).collect();
            (peer.clone(), queue)
        })
        .collect()
}

fn two_queues() -> Inbox {
    let mut inbox = Inbox::default();
    inbox.put(
        "p",
        vec![
            QueuedRecord::new(json!({"id": "p1"}), 10),
            QueuedRecord::new(json!({"text": "no id yet"}), 20),
        ],
    );
    inbox.put("q", vec![QueuedRecord::new(json!({"id": "q1"}), 30)]);
    inbox
}

/* runs one change on queues readers were already told of, then checks they are told of it */
fn told_after(change: impl FnOnce(&mut Inbox)) {
    let mut inbox = two_queues();
    let before = told(&mut inbox);
    assert_eq!(before, held(&inbox));
    change(&mut inbox);
    assert_ne!(
        held(&inbox),
        before,
        "the change left the queues as they were"
    );
    assert_eq!(
        told(&mut inbox),
        held(&inbox),
        "readers were not told of the change"
    );
}

#[test]
fn a_loaded_inbox_tells_readers_all_of_it() {
    let mut inbox = Inbox::from_map(two_queues().to_map());
    assert_eq!(told(&mut inbox).len(), 2);
    assert_eq!(told(&mut inbox), held(&inbox));
}

#[test]
fn readers_are_told_of_a_record_added_to_a_queue() {
    told_after(|inbox| inbox.enqueue("p", [QueuedRecord::new(json!({"id": "p3"}), 40)]));
}

#[test]
fn readers_are_told_of_a_first_record() {
    told_after(|inbox| inbox.enqueue("new", [QueuedRecord::new(json!({"id": "n1"}), 40)]));
}

#[test]
fn readers_are_told_of_a_queue_taken() {
    told_after(|inbox| assert_eq!(inbox.take("p").len(), 2));
}

#[test]
fn readers_are_told_of_a_queue_put_back() {
    told_after(|inbox| inbox.put("p", vec![QueuedRecord::new(json!({"id": "other"}), 5)]));
}

#[test]
fn readers_are_told_of_a_queue_put_back_empty() {
    told_after(|inbox| inbox.put("p", vec![]));
}

#[test]
fn readers_are_told_of_an_acknowledged_record() {
    told_after(|inbox| assert!(inbox.acknowledge("p", "p1")));
}

#[test]
fn readers_are_told_of_a_settled_lease() {
    told_after(|inbox| {
        let now = Instant::now();
        inbox.lease(
            "q",
            "lease",
            vec!["q1".into()],
            now + Duration::from_secs(60),
        );
        assert!(inbox.settle("q", "lease", now));
    });
}

#[test]
fn readers_are_told_of_records_dropped_from_every_queue() {
    told_after(|inbox| inbox.retain_all(|_, record| record.event()["id"] == "p1"));
}

#[test]
fn readers_are_told_of_an_id_given_to_a_record() {
    told_after(|inbox| inbox.ensure_ids("p"));
}

#[test]
fn readers_are_told_of_a_rollback() {
    told_after(|inbox| {
        let queue = vec![QueuedRecord::new(json!({"id": "r1"}), 7)];
        inbox.restore(HashMap::from([("r".to_string(), queue)]));
    });
}

#[test]
fn readers_are_told_of_a_removed_peer() {
    told_after(|inbox| inbox.remove_peer("q"));
}

#[test]
fn readers_are_told_of_a_backlog_moved_to_another_peer() {
    told_after(|inbox| inbox.transfer_owed("p", "q"));
}

#[test]
fn a_queue_that_did_not_change_is_told_as_the_copy_readers_have() {
    let mut inbox = two_queues();
    let first = inbox.share();
    assert!(
        Arc::ptr_eq(&first, &inbox.share()),
        "nothing changed, and readers were handed new queues"
    );
    inbox.enqueue("p", [QueuedRecord::new(json!({"id": "p3"}), 40)]);
    let second = inbox.share();
    assert!(
        Arc::ptr_eq(&first["q"], &second["q"]),
        "a change to one queue copied another"
    );
    assert_eq!((first["p"].len(), second["p"].len()), (2, 3));
}

#[test]
fn inboxes_with_the_same_queues_are_equal_whatever_readers_were_told() {
    let (mut told, untold) = (two_queues(), two_queues());
    told.share();
    assert_eq!(told, untold);
    told.acknowledge("p", "p1");
    assert_ne!(told, untold);
}

#[test]
fn a_lease_settles_only_its_ids_and_keeps_queue_order() {
    let mut inbox = Inbox::default();
    let now = Instant::now();
    let records: Vec<_> = (0..1000)
        .map(|i| QueuedRecord::new(json!({"id": format!("id-{i}")}), i))
        .chain([QueuedRecord::new(json!({"message": "no id"}), 1000)])
        .collect();
    inbox.put("p", records.clone());
    inbox.put("q", records.clone());
    let ids = (0..1000)
        .step_by(2)
        .map(|i| format!("id-{i}"))
        .chain(["id-0".into(), "absent".into()])
        .collect();
    inbox.lease("p", "lease", ids, now + Duration::from_secs(60));
    assert!(!inbox.settle("q", "lease", now));
    assert!(inbox.settle("p", "lease", now));
    let expected: Vec<_> = records
        .iter()
        .skip(1)
        .step_by(2)
        .cloned()
        .chain([records.last().unwrap().clone()])
        .collect();
    assert_eq!(inbox.records("p"), expected);
    assert_eq!(inbox.records("q"), records);
    assert_eq!(inbox.lease_end("p", now), None);
    assert!(!inbox.settle("p", "lease", now));
}
