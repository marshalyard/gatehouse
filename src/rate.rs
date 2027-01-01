//! How fast each client, and all together, may ask a route.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::config::Limit;

/// The most clients whose rates are counted.
const MOST: usize = 100_000;

/// A customer usually has all the IPv6 addresses that begin with the same 64 bits.
pub fn client(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let bits = u128::from(address) & !u128::from(u64::MAX);
            IpAddr::V6(Ipv6Addr::from(bits))
        }
        other => other,
    }
}

/// What is left of a limit. It fills again as time passes.
struct Bucket {
    left: f64,
    seen: Instant,
    limit: Limit,
}

impl Bucket {
    fn left_at(&self, now: Instant, limit: Limit) -> f64 {
        let filled = now.duration_since(self.seen).as_secs_f64() * limit.a_second();
        (self.left + filled).min(f64::from(limit.count))
    }
}

/// By route, and by client or `None` for all together. Kept over reloads, and empty after a restart.
#[derive(Default)]
pub struct Rates(Mutex<HashMap<(String, Option<IpAddr>), Bucket>>);

impl Rates {
    /// Counts one request, or says in how many seconds there is room for it.
    pub fn take(&self, route: &str, client: Option<IpAddr>, limit: Limit) -> Result<(), u64> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let key = (route.to_string(), client);
        if all.len() >= MOST && !all.contains_key(&key) {
            forget(&mut all, now);
        }
        let bucket = all.entry(key).or_insert(Bucket {
            left: f64::from(limit.count),
            seen: now,
            limit,
        });
        let left = bucket.left_at(now, limit);
        (bucket.seen, bucket.limit) = (now, limit);
        if left >= 1.0 {
            bucket.left = left - 1.0;
            return Ok(());
        }
        bucket.left = left;
        let wait = Duration::from_secs_f64((1.0 - left) / limit.a_second());
        Err(wait.as_secs() + u64::from(wait.subsec_nanos() > 0))
    }
}

/// Drops those that are full again, which changes nothing, and if that is too few, the longest quiet.
fn forget(all: &mut HashMap<(String, Option<IpAddr>), Bucket>, now: Instant) {
    all.retain(|_, bucket| bucket.left_at(now, bucket.limit) < f64::from(bucket.limit.count));
    // A tenth at once, so that this does not run for each new client.
    let over = all.len().saturating_sub(MOST - MOST / 10);
    if over > 0 {
        let mut seen: Vec<Instant> = all.values().map(|bucket| bucket.seen).collect();
        seen.sort_unstable();
        let oldest = seen[over - 1];
        all.retain(|_, bucket| bucket.seen > oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_more_than_so_many_clients_are_remembered() {
        let rates = Rates::default();
        let limit = Limit {
            count: 1,
            per: Duration::from_secs(3600),
        };
        for n in 0..u32::try_from(MOST).unwrap() + 5 {
            let client = IpAddr::V4(std::net::Ipv4Addr::from(n));
            assert!(rates.take("shop/a", Some(client), limit).is_ok());
        }
        let remembered = rates.0.lock().unwrap().len();
        assert!(remembered <= MOST, "{remembered}");
    }
}
