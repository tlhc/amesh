use super::inbox::Queues;
use super::tracked::Rows;
use super::{Activity, Ask, AwaitingConfirmation, Hub, Job, Peer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

/* A part of the hub's state that views are derived from, with the copy of it readers were
last given. A change drops the copy, so the next reader is given a new one, and a part
that did not change is the copy readers already have. */
pub(super) struct Fact<T, P = T> {
    value: T,
    copy: Option<Arc<P>>,
}

impl<T: Default, P> Default for Fact<T, P> {
    fn default() -> Self {
        Self {
            value: T::default(),
            copy: None,
        }
    }
}

impl<T, P> Deref for Fact<T, P> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T, P> DerefMut for Fact<T, P> {
    fn deref_mut(&mut self) -> &mut T {
        self.copy = None;
        &mut self.value
    }
}

impl<T, P> Fact<T, P> {
    pub(super) fn share(&mut self, copy: impl FnOnce(&T) -> P) -> Arc<P> {
        self.copy
            .get_or_insert_with(|| Arc::new(copy(&self.value)))
            .clone()
    }
}

/* What a view is derived from, as it stood when the hub lock was last let go after a
change. A reader takes it without the lock. Rows and the parts that did not change are
shared with the hub and with the facts before, not copied. */
pub(super) struct Facts {
    pub(super) peers: Rows<Peer>,
    pub(super) asks: Rows<Ask>,
    pub(super) jobs: Rows<Job>,
    pub(super) events: Arc<Vec<Arc<Value>>>,
    pub(super) event_seq: u64,
    pub(super) epoch: String,
    pub(super) activity: Arc<HashMap<String, Activity>>,
    pub(super) builds: Arc<HashMap<String, String>>,
    pub(super) recv_live: Arc<HashSet<String>>,
    pub(super) unloaded_threads: Arc<HashSet<String>>,
    pub(super) awaiting_confirmation: Arc<HashMap<String, AwaitingConfirmation>>,
    /* the generation of each peer's live link; the link itself stays with the hub */
    pub(super) sockets: Arc<HashMap<String, u64>>,
    pub(super) queues: Arc<Queues>,
}

impl Hub {
    pub(super) fn facts(&mut self) -> Facts {
        Facts {
            peers: self.peers.share(),
            asks: self.asks.share(),
            jobs: self.jobs.share(),
            events: self.events.share(Clone::clone),
            event_seq: self.event_seq,
            epoch: self.epoch.clone(),
            activity: self.activity.share(Clone::clone),
            builds: self.builds.share(Clone::clone),
            recv_live: self.recv_live.share(Clone::clone),
            unloaded_threads: self.unloaded_threads.share(Clone::clone),
            awaiting_confirmation: self.awaiting_confirmation.share(Clone::clone),
            sockets: self.sockets.share(|sockets| {
                let sockets = sockets.iter();
                let generations =
                    sockets.map(|(peer, (generation, _))| (peer.clone(), *generation));
                generations.collect()
            }),
            queues: self.inbox.share(),
        }
    }
}

/* The hub behind its lock, and beside it the facts a reader takes without the lock. A
guard that was used to change the hub hands out new facts as it lets the lock go, so
readers see what a request holding the lock would see, never a change still under it. */
pub(super) struct Shared {
    hub: Mutex<Hub>,
    facts: std::sync::Mutex<Arc<Facts>>,
}

impl Shared {
    pub(super) fn new(mut hub: Hub) -> Self {
        Self {
            facts: std::sync::Mutex::new(Arc::new(hub.facts())),
            hub: Mutex::new(hub),
        }
    }

    pub(super) async fn lock(&self) -> Guard<'_> {
        Guard {
            hub: self.hub.lock().await,
            facts: &self.facts,
            changed: false,
            replaced: None,
        }
    }

    pub(super) fn facts(&self) -> Arc<Facts> {
        self.facts.lock().unwrap().clone()
    }
}

pub(super) struct Guard<'a> {
    hub: MutexGuard<'a, Hub>,
    facts: &'a std::sync::Mutex<Arc<Facts>>,
    changed: bool,
    /* the facts this guard replaced: a field after the lock, so they are freed once the
    lock is let go */
    replaced: Option<Arc<Facts>>,
}

/* New facts go out while the lock is still held, so two guards cannot hand theirs out in
the wrong order. */
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.changed {
            let facts = Arc::new(self.hub.facts());
            #[cfg(test)]
            if !std::thread::panicking() {
                assert_same_views(&self.hub, &facts);
            }
            self.replaced = Some(std::mem::replace(&mut *self.facts.lock().unwrap(), facts));
        }
    }
}

impl Deref for Guard<'_> {
    type Target = Hub;

    fn deref(&self) -> &Hub {
        &self.hub
    }
}

impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Hub {
        self.changed = true;
        &mut self.hub
    }
}

/* What a reader derives from the facts must be what the hub derives from itself under its
lock, now and by a clock a day on: a reader asks later than the facts were handed out. It
runs each time a guard hands out facts and after every write that lands, so every test
checks it. */
#[cfg(test)]
pub(super) fn assert_same_views(hub: &Hub, facts: &Facts) {
    assert_eq!(hub.event_seq, facts.event_seq);
    let now = super::now_unix();
    assert_same_views_at(hub, facts, now);
    assert_same_views_at(hub, facts, now + 86400);
}

#[cfg(test)]
fn assert_same_views_at(hub: &Hub, facts: &Facts, now: u64) {
    use super::derive::ReadModel;
    let peers = hub.peers.values().map(|peer| &peer.circle);
    let jobs = hub.jobs.values().map(|job| &job.circle);
    let asks = hub.asks.values();
    let asks = asks.flat_map(|ask| [&ask.from_circle, &ask.to_circle]);
    let circles: std::collections::BTreeSet<_> = peers.chain(jobs).chain(asks).collect();
    for circle in circles.into_iter().map(Some).chain([None]) {
        let query = super::SnapshotQuery {
            circle: circle.cloned(),
            detail: hub.jobs.keys().min().cloned(),
            ask: hub.asks.keys().min().cloned(),
        };
        assert!(
            ReadModel::new(facts, now).snapshot(&query)
                == ReadModel::new(hub, now).snapshot(&query),
            "a reader's snapshot of circle {:?} at {now} is not the hub's",
            query.circle
        );
    }
}

#[cfg(test)]
mod tests;
