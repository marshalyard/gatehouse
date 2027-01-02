//! The bodies that are held in memory. Each tenant has its own share, and each client a part of that, so
//! that the slow uploads of some cannot keep the others from being served.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Of all tenants together, of one, and of one client of it, in KiB.
const ALL: usize = 64 << 10;
const EACH: usize = 16 << 10;
const CLIENT: usize = 4 << 10;

pub struct Held {
    all: Arc<Semaphore>,
    tenants: Shares<String>,
    clients: Shares<(String, IpAddr)>,
}

impl Default for Held {
    fn default() -> Self {
        Self {
            all: Arc::new(Semaphore::new(ALL)),
            tenants: Shares::new(EACH),
            clients: Shares::new(CLIENT),
        }
    }
}

/// What one body holds. Freed when dropped.
pub struct Room {
    _taken: [OwnedSemaphorePermit; 3],
}

impl Held {
    /// Waits until there is room for a body of this size. One that is larger than a share has all of it.
    pub async fn room(&self, tenant: &str, client: IpAddr, bytes: usize) -> Room {
        let kib = bytes.div_ceil(1024);
        // The smallest first, so that one that waits for its own share keeps nothing of the others'.
        let client = self.clients.of((tenant.into(), client));
        let client = take(client, kib.min(CLIENT)).await;
        let tenant = take(self.tenants.of(tenant.into()), kib.min(EACH)).await;
        let all = take(self.all.clone(), kib.min(ALL)).await;
        Room {
            _taken: [client, tenant, all],
        }
    }
}

async fn take(of: Arc<Semaphore>, kib: usize) -> OwnedSemaphorePermit {
    let kib = u32::try_from(kib).expect("no share is so large");
    let permit = of.acquire_many_owned(kib).await;
    permit.expect("it is never closed")
}

struct Shares<K> {
    size: usize,
    all: Mutex<(HashMap<K, Arc<Semaphore>>, usize)>,
}

/// How many are remembered before those that nobody uses are forgotten.
const MANY: usize = 1024;

impl<K: Hash + Eq> Shares<K> {
    fn new(size: usize) -> Self {
        Self {
            size,
            all: Mutex::new((HashMap::new(), MANY)),
        }
    }

    fn of(&self, key: K) -> Arc<Semaphore> {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        let (shares, many) = &mut *all;
        if shares.len() >= *many {
            // Whoever has room, or waits for it, has a copy.
            shares.retain(|_, share| Arc::strong_count(share) > 1);
            *many = (shares.len() * 2).max(MANY);
        }
        let new = || Arc::new(Semaphore::new(self.size));
        shares.entry(key).or_insert_with(new).clone()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    const MIB: usize = 1 << 20;

    fn client(n: usize) -> IpAddr {
        IpAddr::V4(u32::try_from(n).unwrap().into())
    }

    async fn room(held: &Held, tenant: &str, from: usize, bytes: usize) -> Option<Room> {
        let room = held.room(tenant, client(from), bytes);
        timeout(Duration::from_millis(20), room).await.ok()
    }

    #[tokio::test]
    async fn one_tenant_cannot_take_the_room_of_another() {
        let held = Held::default();
        // As many slow uploads to one tenant as there is room for in all, each from someone else.
        let mut taken = Vec::new();
        for from in 0..ALL / 1024 {
            taken.extend(room(&held, "noisy", from, MIB).await);
        }
        assert_eq!(taken.len(), EACH / 1024);
        assert!(room(&held, "quiet", 0, MIB).await.is_some());
        // What is done with is free again.
        taken.pop();
        assert!(room(&held, "noisy", 1000, MIB).await.is_some());
    }

    #[tokio::test]
    async fn one_client_cannot_take_the_room_of_another() {
        let held = Held::default();
        let mut taken = Vec::new();
        for _ in 0..EACH / 1024 {
            taken.extend(room(&held, "a", 1, MIB).await);
        }
        assert_eq!(taken.len(), CLIENT / 1024);
        assert!(room(&held, "a", 2, MIB).await.is_some());
        // To another tenant it is someone else.
        assert!(room(&held, "b", 1, MIB).await.is_some());
    }

    #[tokio::test]
    async fn a_body_larger_than_a_share_is_still_held() {
        let held = Held::default();
        let large = room(&held, "a", 1, 2 * ALL * 1024).await;
        assert!(large.is_some());
        assert!(room(&held, "b", 1, 1).await.is_none());
        drop(large);
        assert!(room(&held, "b", 1, 1).await.is_some());
    }

    #[tokio::test]
    async fn clients_that_are_done_are_forgotten() {
        let held = Held::default();
        let kept = room(&held, "a", 0, CLIENT * 1024).await;
        for from in 1..5 * MANY {
            assert!(room(&held, "a", from, 1).await.is_some());
        }
        assert!(held.clients.all.lock().unwrap().0.len() <= MANY);
        // But not one that still has room.
        assert!(room(&held, "a", 0, 1).await.is_none());
        drop(kept);
    }
}
