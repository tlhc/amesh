use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::{Deref, Index};
use std::sync::Arc;

const SHARDS: usize = 256;

type Shard<V> = HashMap<String, Arc<V>>;

/* Rows by key, cheap to hand out as they stand. A copy shares every row with the table it
was taken from. A change to the table then copies the list of shards, the keys of the one
shard the row is in and the row itself, so a change after a copy costs rows/256 keys. */
pub(super) struct Rows<V> {
    shards: Arc<[Arc<Shard<V>>; SHARDS]>,
}

impl<V> Clone for Rows<V> {
    fn clone(&self) -> Self {
        Self {
            shards: self.shards.clone(),
        }
    }
}

impl<V> Default for Rows<V> {
    fn default() -> Self {
        let empty = Arc::new(Shard::new());
        Self {
            shards: Arc::new(std::array::from_fn(|_| empty.clone())),
        }
    }
}

fn shard<Q: Hash + ?Sized>(key: &Q) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish() as usize % SHARDS
}

impl<V> Rows<V> {
    pub(super) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        String: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.shards[shard(key)].get(key).map(|row| &**row)
    }

    pub(super) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        String: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.shards[shard(key)].contains_key(key)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.shards
            .iter()
            .flat_map(|shard| shard.iter())
            .map(|(key, row)| (key, &**row))
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(key, _)| key)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, row)| row)
    }

    pub(super) fn len(&self) -> usize {
        self.shards.iter().map(|shard| shard.len()).sum()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.shards.iter().all(|shard| shard.is_empty())
    }

    pub(super) fn to_map(&self) -> HashMap<String, V>
    where
        V: Clone,
    {
        let mut map = HashMap::with_capacity(self.len());
        map.extend(self.iter().map(|(key, row)| (key.clone(), row.clone())));
        map
    }

    fn shard_mut(&mut self, key: &str) -> &mut Shard<V> {
        Arc::make_mut(&mut Arc::make_mut(&mut self.shards)[shard(key)])
    }
}

impl<Q, V> Index<&Q> for Rows<V>
where
    String: Borrow<Q>,
    Q: Hash + Eq + ?Sized,
{
    type Output = V;

    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no row for the key")
    }
}

/* Rows that remember which keys changed since the last write. Reads go through Deref to
the rows. There is no DerefMut, so every change goes through a method here and none can
skip the record. */
pub(super) struct Tracked<V> {
    rows: Rows<V>,
    changed: HashSet<String>,
}

impl<V> Default for Tracked<V> {
    fn default() -> Self {
        Self::restored(HashMap::new())
    }
}

impl<V> Deref for Tracked<V> {
    type Target = Rows<V>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl<V> Tracked<V> {
    /* What a load or a rollback hands over is what the store holds, so nothing in it is
    owed. Replacing a whole map goes through here and nowhere else, because it drops the
    record of every change made to the map it replaces. */
    pub(super) fn restored(map: HashMap<String, V>) -> Self {
        let mut rows = Rows::default();
        for (key, row) in map {
            rows.shard_mut(&key).insert(key, Arc::new(row));
        }
        Self {
            rows,
            changed: HashSet::new(),
        }
    }

    /* the rows as they stand, for a reader to keep */
    pub(super) fn share(&self) -> Rows<V> {
        self.rows.clone()
    }

    pub(super) fn changed(&self) -> &HashSet<String> {
        &self.changed
    }

    pub(super) fn written(&mut self) {
        self.changed.clear();
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.changed.extend(self.rows.keys().cloned());
        self.rows = Rows::default();
    }
}

impl<V: Clone> Tracked<V> {
    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        /* a key that is not there copies nothing */
        if !self.rows.contains_key(key) {
            return None;
        }
        if !self.changed.contains(key) {
            self.changed.insert(key.to_string());
        }
        self.rows.shard_mut(key).get_mut(key).map(Arc::make_mut)
    }

    pub(super) fn insert(&mut self, key: String, value: V) -> Option<V> {
        self.changed.insert(key.clone());
        let old = self.rows.shard_mut(&key).insert(key, Arc::new(value));
        old.map(Arc::unwrap_or_clone)
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<V> {
        if !self.rows.contains_key(key) {
            return None;
        }
        self.changed.insert(key.to_string());
        let old = self.rows.shard_mut(key).remove(key);
        old.map(Arc::unwrap_or_clone)
    }

    /* a caller that walks every value may change any of them */
    #[cfg(test)]
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.changed.extend(self.rows.keys().cloned());
        Arc::make_mut(&mut self.rows.shards)
            .iter_mut()
            .flat_map(|shard| Arc::make_mut(shard).values_mut())
            .map(Arc::make_mut)
    }
}

#[cfg(test)]
impl<V: serde::Serialize> serde::Serialize for Tracked<V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.rows.iter())
    }
}

#[cfg(test)]
mod tests;
