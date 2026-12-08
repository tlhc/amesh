use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use super::with_event_id;

#[derive(Clone, Debug)]
pub(super) enum Outbound {
    Record(QueuedRecord),
    Copy(QueuedRecord),
    Replay(QueuedRecord),
    Control(Value),
}

impl Outbound {
    pub(super) fn event(&self) -> &Value {
        match self {
            Self::Record(record) | Self::Copy(record) | Self::Replay(record) => record.event(),
            Self::Control(event) => event,
        }
    }
    pub(super) fn wire_text(&self, mark_replay: bool) -> String {
        if mark_replay && matches!(self, Self::Copy(_) | Self::Replay(_)) {
            let mut event = self.event().clone();
            event["replay"] = Value::Bool(matches!(self, Self::Replay(_)));
            event.to_string()
        } else {
            self.event().to_string()
        }
    }
}

const STUCK_SECS: u64 = 2;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct QueuedRecord {
    event: Value,
    queued_at: u64,
}

impl QueuedRecord {
    pub(super) fn new(event: Value, now: u64) -> Self {
        Self {
            event,
            queued_at: now,
        }
    }

    pub(super) fn event(&self) -> &Value {
        &self.event
    }

    pub(super) fn queued_at(&self) -> u64 {
        self.queued_at
    }

    fn told(&self) -> (Option<&str>, u64) {
        (self.event["id"].as_str(), self.queued_at)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Lease {
    peer: String,
    until: Instant,
    ids: HashSet<String>,
}

/* what a reader is told of the queues: each record's id and when it was queued, by peer */
pub(super) type Queues = HashMap<String, Arc<Vec<(Option<String>, u64)>>>;

#[derive(Clone, Debug, Default)]
pub(super) struct Inbox {
    queues: HashMap<String, Vec<QueuedRecord>>,
    /* records a pending read handed out, by lease id: kept out of the next read until the
    reader settles the lease or it runs out. Memory only, so a restart hands them out again */
    leases: HashMap<String, Lease>,
    /* what readers were last told, and the peers whose queue changed since */
    told: Arc<Queues>,
    changed: HashSet<String>,
}

impl PartialEq for Inbox {
    fn eq(&self, other: &Self) -> bool {
        self.queues == other.queues && self.leases == other.leases
    }
}

/* how many of a queue's records are stuck and since when, and how many wait for the peer
to confirm them; a record is one or the other */
pub(super) fn delivery_stats<'a>(
    records: impl Iterator<Item = (Option<&'a str>, u64)>,
    now: u64,
    awaiting: Option<&HashSet<String>>,
) -> (Option<(usize, u64)>, usize) {
    let (mut stuck, mut waiting) = (0, 0);
    let mut oldest = None::<u64>;
    for (id, queued_at) in records {
        if id.is_some_and(|id| awaiting.is_some_and(|ids| ids.contains(id))) {
            waiting += 1;
        } else {
            stuck += 1;
            oldest = Some(oldest.map_or(queued_at, |oldest| oldest.min(queued_at)));
        }
    }
    let stuck = oldest
        .filter(|since| now.saturating_sub(*since) >= STUCK_SECS)
        .map(|since| (stuck, since));
    (stuck, waiting)
}

impl Inbox {
    pub(super) fn records(&self, peer: &str) -> &[QueuedRecord] {
        self.queues.get(peer).map(Vec::as_slice).unwrap_or_default()
    }

    pub(super) fn count(&self, peer: &str) -> usize {
        self.records(peer).len()
    }

    pub(super) fn delivery_stats(
        &self,
        peer: &str,
        now: u64,
        awaiting: Option<&HashSet<String>>,
    ) -> (Option<(usize, u64)>, usize) {
        let records = self.records(peer).iter();
        delivery_stats(records.map(QueuedRecord::told), now, awaiting)
    }

    /* the queues as readers are told of them; a queue that did not change is the copy they
    already have */
    pub(super) fn share(&mut self) -> Arc<Queues> {
        if !self.changed.is_empty() {
            let told = Arc::make_mut(&mut self.told);
            for peer in self.changed.drain() {
                match self.queues.get(&peer) {
                    Some(queue) => {
                        let queue = queue.iter().map(QueuedRecord::told);
                        let queue = queue.map(|(id, at)| (id.map(str::to_string), at));
                        told.insert(peer, Arc::new(queue.collect()))
                    }
                    None => told.remove(&peer),
                };
            }
        }
        self.told.clone()
    }

    #[cfg(test)]
    pub(super) fn stuck(&self, peer: &str, now: u64) -> Option<(usize, u64)> {
        self.delivery_stats(peer, now, None).0
    }

    fn touch(&mut self, peer: &str) {
        if !self.changed.contains(peer) {
            self.changed.insert(peer.to_string());
        }
    }

    fn touch_all(&mut self) {
        self.changed.extend(self.queues.keys().cloned());
    }

    pub(super) fn enqueue(
        &mut self,
        peer_id: &str,
        events: impl IntoIterator<Item = QueuedRecord>,
    ) {
        self.touch(peer_id);
        let queue = self.queues.entry(peer_id.to_string()).or_default();
        for event in events {
            /* a newer handoff notice for a job replaces the one the queue holds: a link that
            drops hands its frames back oldest first, so the newest is the one kept */
            if event.event()["handoff"] == true {
                let topic = event.event()["topic"].clone();
                queue.retain(|held| {
                    held.event()["handoff"] != true || held.event()["topic"] != topic
                });
            }
            queue.push(event);
        }
        if queue.is_empty() {
            self.queues.remove(peer_id);
        }
    }

    pub(super) fn take(&mut self, peer: &str) -> Vec<QueuedRecord> {
        self.touch(peer);
        self.queues.remove(peer).unwrap_or_default()
    }

    pub(super) fn put(&mut self, peer: &str, records: Vec<QueuedRecord>) {
        self.touch(peer);
        if records.is_empty() {
            self.queues.remove(peer);
        } else {
            self.queues.insert(peer.to_string(), records);
        }
    }

    pub(super) fn acknowledge(&mut self, peer: &str, id: &str) -> bool {
        let before = self.count(peer);
        self.retain(peer, |held| held.event()["id"].as_str() != Some(id));
        before != self.count(peer)
    }

    pub(super) fn retain(&mut self, peer: &str, predicate: impl FnMut(&QueuedRecord) -> bool) {
        self.touch(peer);
        if let Some(queue) = self.queues.get_mut(peer) {
            queue.retain(predicate);
            if queue.is_empty() {
                self.queues.remove(peer);
            }
        }
    }

    pub(super) fn retain_all(&mut self, mut predicate: impl FnMut(&str, &QueuedRecord) -> bool) {
        self.touch_all();
        self.queues.retain(|peer, queue| {
            queue.retain(|record| predicate(peer, record));
            !queue.is_empty()
        });
    }

    pub(super) fn ensure_ids(&mut self, peer: &str) {
        self.touch(peer);
        if let Some(queue) = self.queues.get_mut(peer) {
            for record in queue {
                if record.event()["id"]
                    .as_str()
                    .map(str::is_empty)
                    .unwrap_or(true)
                {
                    record.event = with_event_id(record.event.take());
                }
            }
        }
    }

    /* the ids a live lease holds for this peer */
    pub(super) fn leased(&mut self, peer: &str, now: Instant) -> HashSet<String> {
        self.prune_leases(now);
        self.leases
            .values()
            .filter(|lease| lease.peer == peer)
            .flat_map(|lease| lease.ids.iter().cloned())
            .collect()
    }

    /* when the last live lease on this peer's records runs out */
    pub(super) fn lease_end(&mut self, peer: &str, now: Instant) -> Option<Instant> {
        self.prune_leases(now);
        self.leases
            .values()
            .filter(|lease| lease.peer == peer)
            .map(|lease| lease.until)
            .max()
    }

    pub(super) fn lease(&mut self, peer: &str, id: &str, ids: Vec<String>, until: Instant) {
        let peer = peer.to_string();
        self.leases.insert(
            id.to_string(),
            Lease {
                peer,
                until,
                ids: ids.into_iter().collect(),
            },
        );
    }

    /* the reader holds what the lease handed it, so those records go; the lease stays until
    release. An unknown or run-out lease, or another peer's, changes nothing */
    pub(super) fn settle(&mut self, peer: &str, id: &str, now: Instant) -> bool {
        self.prune_leases(now);
        let Some(lease) = self.leases.get(id).filter(|lease| lease.peer == peer) else {
            return false;
        };
        let ids = lease.ids.clone();
        let before = self.count(peer);
        self.retain(peer, |held| {
            !held.event()["id"]
                .as_str()
                .is_some_and(|id| ids.contains(id))
        });
        before != self.count(peer)
    }

    pub(super) fn release(&mut self, peer: &str, id: &str) {
        self.leases
            .retain(|key, lease| key != id || lease.peer != peer);
    }

    /* a rollback puts the queues back. Leases are memory only and change once a write lands,
    so they stay as they are */
    pub(super) fn restore(&mut self, queues: HashMap<String, Vec<QueuedRecord>>) {
        self.touch_all();
        self.queues = Self::from_map(queues).queues;
        self.touch_all();
    }

    /* a lease ends when it runs out, or once none of its records is queued, whichever path
    took them */
    fn prune_leases(&mut self, now: Instant) {
        let queues = &self.queues;
        self.leases.retain(|_, lease| {
            let queued = queues.get(&lease.peer).into_iter().flatten();
            lease.until > now
                && queued
                    .filter_map(|held| held.event()["id"].as_str())
                    .any(|id| lease.ids.contains(id))
        });
    }

    pub(super) fn transfer_owed(&mut self, from: &str, to: &str) {
        let moved = self.take(from);
        let mut target = self.take(to);
        let present: HashSet<String> = target
            .iter()
            .filter_map(|held| held.event()["id"].as_str().map(str::to_string))
            .collect();
        for mut record in moved {
            record.event = with_event_id(record.event);
            let id = record.event()["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if present.contains(&id) {
                for held in &mut target {
                    if held.event()["id"].as_str() == Some(&id) {
                        held.queued_at = held.queued_at.min(record.queued_at);
                    }
                }
                continue;
            }
            target.push(record);
        }
        self.put(to, target);
    }

    pub(super) fn remove_peer(&mut self, peer: &str) {
        self.touch(peer);
        self.queues.remove(peer);
    }

    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Vec<QueuedRecord>)> {
        self.queues.iter()
    }

    pub(super) fn from_map(mut queues: HashMap<String, Vec<QueuedRecord>>) -> Self {
        queues.retain(|_, records| !records.is_empty());
        Self {
            changed: queues.keys().cloned().collect(),
            queues,
            ..Self::default()
        }
    }

    pub(super) fn to_map(&self) -> HashMap<String, Vec<QueuedRecord>> {
        self.queues.clone()
    }

    pub(super) fn queues(&self) -> &HashMap<String, Vec<QueuedRecord>> {
        &self.queues
    }
}

#[cfg(test)]
mod tests;
