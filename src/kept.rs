//! The answers of authorizers that a route may use again.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::authorizer::Verdict;

/// The most answers that are kept.
const MOST: usize = 100_000;

/// What an answer is kept under: a hash of all that decides, which nobody outside can aim at, as the
/// keys of it are made when gatehouse starts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(u64, u64);

struct Entry {
    verdict: Verdict,
    until: Instant,
    used: Instant,
}

/// Forgotten at a reload and a restart.
#[derive(Default)]
pub struct Kept {
    keys: (RandomState, RandomState),
    all: Mutex<HashMap<Key, Entry>>,
}

impl Kept {
    pub fn key(&self, of: &impl Hash) -> Key {
        Key(self.keys.0.hash_one(of), self.keys.1.hash_one(of))
    }

    pub fn get(&self, key: Key) -> Option<Verdict> {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let entry = all.get_mut(&key).filter(|entry| entry.until > now)?;
        entry.used = now;
        Some(entry.verdict.clone())
    }

    pub fn put(&self, key: Key, verdict: Verdict, keep: Duration) {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if all.len() >= MOST && !all.contains_key(&key) {
            forget(&mut all, now);
        }
        let until = now + keep;
        let entry = Entry {
            verdict,
            until,
            used: now,
        };
        all.insert(key, entry);
    }

    pub fn clear(&self) {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        all.clear();
    }
}

/// Drops those whose time is over, and if that is too few, the longest unused.
fn forget(all: &mut HashMap<Key, Entry>, now: Instant) {
    all.retain(|_, entry| entry.until > now);
    // A tenth at once, so that this does not run for each new answer.
    let over = all.len().saturating_sub(MOST - MOST / 10);
    if over > 0 {
        let mut used: Vec<Instant> = all.values().map(|entry| entry.used).collect();
        used.sort_unstable();
        let oldest = used[over - 1];
        all.retain(|_, entry| entry.used > oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_more_than_so_many_answers_are_kept() {
        let kept = Kept::default();
        let minute = Duration::from_secs(60);
        for n in 0..MOST + 5 {
            kept.put(kept.key(&n), Verdict::Refused(401), minute);
        }
        let held = kept.all.lock().unwrap().len();
        assert!(held <= MOST, "{held}");
        assert!(kept.get(kept.key(&(MOST + 4))).is_some());
    }
}
