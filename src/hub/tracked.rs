use std::collections::{HashMap, HashSet};
use std::ops::Deref;

/* A map that remembers which keys changed since the last write. Reads go through Deref to
the map. There is no DerefMut, so every change goes through a method here and none can
skip the record. */
pub(super) struct Tracked<V> {
    map: HashMap<String, V>,
    changed: HashSet<String>,
}

impl<V> Default for Tracked<V> {
    fn default() -> Self {
        Self::restored(HashMap::new())
    }
}

impl<V> Deref for Tracked<V> {
    type Target = HashMap<String, V>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<V> Tracked<V> {
    /* What a load or a rollback hands over is what the store holds, so nothing in it is
    owed. Replacing a whole map goes through here and nowhere else, because it drops the
    record of every change made to the map it replaces. */
    pub(super) fn restored(map: HashMap<String, V>) -> Self {
        Self {
            map,
            changed: HashSet::new(),
        }
    }

    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        let value = self.map.get_mut(key)?;
        if !self.changed.contains(key) {
            self.changed.insert(key.to_string());
        }
        Some(value)
    }

    pub(super) fn insert(&mut self, key: String, value: V) -> Option<V> {
        self.changed.insert(key.clone());
        self.map.insert(key, value)
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<V> {
        let old = self.map.remove(key)?;
        self.changed.insert(key.to_string());
        Some(old)
    }

    /* a caller that walks every value may change any of them */
    #[cfg(test)]
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.changed.extend(self.map.keys().cloned());
        self.map.values_mut()
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.changed.extend(self.map.keys().cloned());
        self.map.clear();
    }

    pub(super) fn changed(&self) -> &HashSet<String> {
        &self.changed
    }

    pub(super) fn written(&mut self) {
        self.changed.clear();
    }

    pub(super) fn to_map(&self) -> HashMap<String, V>
    where
        V: Clone,
    {
        self.map.clone()
    }
}

#[cfg(test)]
impl<V: serde::Serialize> serde::Serialize for Tracked<V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.map.serialize(serializer)
    }
}

#[cfg(test)]
mod tests;
