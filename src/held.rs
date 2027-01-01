//! The bodies that are held in memory to be checked. Each tenant has its own share, so that the
//! slow uploads of one tenant's clients cannot keep the others from being served.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Of all tenants together, and of one, in KiB.
const ALL: usize = 64 << 10;
const EACH: usize = 16 << 10;

pub struct Held {
    all: Arc<Semaphore>,
    tenants: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Default for Held {
    fn default() -> Self {
        Self {
            all: Arc::new(Semaphore::new(ALL)),
            tenants: Mutex::default(),
        }
    }
}

/// What one body holds. Freed when dropped.
pub struct Room {
    all: Arc<Semaphore>,
    tenant: Arc<Semaphore>,
    bytes: usize,
    taken: Vec<OwnedSemaphorePermit>,
    kib: usize,
}

impl Held {
    pub fn room(&self, tenant: &str) -> Room {
        let mut all = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        let share = || Arc::new(Semaphore::new(EACH));
        Room {
            all: self.all.clone(),
            tenant: all.entry(tenant.to_string()).or_insert_with(share).clone(),
            bytes: 0,
            taken: Vec::new(),
            kib: 0,
        }
    }
}

impl Room {
    /// Waits until there is room for this many bytes more.
    pub async fn take(&mut self, more: usize) {
        self.bytes += more;
        // A body that is larger than a share has all of it, and is held then.
        let wanted = self.bytes.div_ceil(1024).min(EACH);
        let more = u32::try_from(wanted - self.kib).unwrap_or(0);
        if more == 0 {
            return;
        }
        // The tenant's first, so that one that waits for its own share keeps nothing of the others'.
        for of in [&self.tenant, &self.all] {
            let permit = of.clone().acquire_many_owned(more).await;
            self.taken.push(permit.expect("it is never closed"));
        }
        self.kib = wanted;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    async fn fits(room: &mut Room, bytes: usize) -> bool {
        let taking = room.take(bytes);
        timeout(Duration::from_millis(50), taking).await.is_ok()
    }

    #[tokio::test]
    async fn one_tenant_cannot_take_the_room_of_another() {
        let held = Held::default();
        // As many slow uploads of one tenant as there is room for in all.
        let mut taken = Vec::new();
        for _ in 0..ALL / 1024 {
            let mut room = held.room("noisy");
            if fits(&mut room, 1 << 20).await {
                taken.push(room);
            }
        }
        assert_eq!(taken.len(), EACH / 1024);
        assert!(fits(&mut held.room("quiet"), 1 << 20).await);
        // What is done with is free again.
        taken.pop();
        assert!(fits(&mut held.room("noisy"), 1 << 20).await);
    }

    #[tokio::test]
    async fn a_body_larger_than_a_share_is_still_held() {
        let held = Held::default();
        let mut room = held.room("a");
        assert!(fits(&mut room, EACH * 1024).await);
        assert!(fits(&mut room, 1 << 20).await);
    }
}
