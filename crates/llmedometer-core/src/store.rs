//! A thread-safe snapshot of the latest reading per provider.
//!
//! The polling loop writes here; display modules read the latest. Reads never
//! block on a slow fetch, and a stale value is always available.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::meter::MeterReading;

#[derive(Debug, Default)]
pub struct MeterStore {
    inner: RwLock<HashMap<String, MeterReading>>,
}

impl MeterStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the reading for `id`.
    pub fn insert(&self, id: &str, reading: MeterReading) {
        let mut m = self.inner.write().expect("store poisoned");
        m.insert(id.to_string(), reading);
    }

    /// Latest reading for `id`, if any.
    pub fn latest(&self, id: &str) -> Option<MeterReading> {
        self.inner.read().expect("store poisoned").get(id).cloned()
    }

    /// Drop the stored reading for `id` (used when a provider has been pruned
    /// or logged out, so it stops showing a stale value).
    pub fn remove(&self, id: &str) {
        let mut m = self.inner.write().expect("store poisoned");
        m.remove(id);
    }

    /// Drop every stored reading. Used at the start of each live cycle so a
    /// provider that has disappeared (e.g. logged out in auto mode) does not
    /// keep showing a stale reading.
    pub fn clear(&self) {
        self.inner.write().expect("store poisoned").clear();
    }

    /// A snapshot of all readings, sorted by provider id for stable rendering.
    pub fn snapshot(&self) -> Vec<MeterReading> {
        let mut v: Vec<MeterReading> = self
            .inner
            .read()
            .expect("store poisoned")
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.provider.cmp(&b.provider));
        v
    }

    /// Number of providers with a reading.
    pub fn len(&self) -> usize {
        self.inner.read().expect("store poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
