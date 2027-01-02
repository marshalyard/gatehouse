//! Answers that are given again without the function, by the rules of RFC 9111.
//!
//! Whatever could change an answer is part of its key, or the function does not get it. So nobody can have
//! an answer kept that others should not see.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use http::header::{AGE, CACHE_CONTROL, ETAG, IF_NONE_MATCH, SET_COOKIE, VARY};
use http::{HeaderMap, Method, StatusCode};
use tokio::sync::watch;
use tokio::time::Instant;

/// The largest answer that is kept, the most of one tenant, and of all.
pub const LARGEST: u64 = 1 << 20;
const EACH: usize = 16 << 20;
const ALL: usize = 64 << 20;
/// What keeping an answer takes besides what is in it, roughly.
const AROUND: usize = 512;

/// What an answer is kept under. Hashes, which nobody outside can aim at: their keys are made when
/// gatehouse starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    /// The address, whose answers one that changes something there makes old.
    place: (u64, u64),
    /// All else that decides about the answer.
    variant: (u64, u64),
}

#[derive(Debug, Clone)]
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    until: Instant,
    /// When it would have been new.
    made: Instant,
}

impl Answer {
    /// What may be kept of an answer, if it says so itself. At most for `max`.
    pub fn from(
        status: StatusCode,
        headers: &HeaderMap,
        max: Duration,
    ) -> Option<impl FnOnce(Bytes) -> Self> {
        let (life, age) = life(status, headers)?;
        let left = life.checked_sub(age)?.min(max);
        if left.is_zero() {
            return None;
        }
        let mut headers = headers.clone();
        headers.remove(AGE);
        let now = Instant::now();
        Some(move |body| Self {
            status,
            headers,
            body,
            until: now + left,
            made: now.checked_sub(age).unwrap_or(now),
        })
    }

    pub fn age(&self) -> Duration {
        self.made.elapsed()
    }

    pub fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Whether the client has it already, as its `If-None-Match` says.
    pub fn is_had(&self, client: &HeaderMap) -> bool {
        let Some(tag) = self.headers.get(ETAG).and_then(|tag| tag.to_str().ok()) else {
            return false;
        };
        let plain = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
        let asked = client.get_all(IF_NONE_MATCH).iter();
        let asked = asked.filter_map(|value| value.to_str().ok());
        let mut asked = asked.flat_map(|value| value.split(','));
        self.status == StatusCode::OK
            && asked.any(|one| one.trim() == "*" || plain(one) == plain(tag))
    }

    fn size(&self) -> usize {
        let headers = self.headers.iter();
        let headers = headers.map(|(name, value)| name.as_str().len() + value.len() + 64);
        self.body.len() + headers.sum::<usize>() + AROUND
    }
}

/// For how long an answer is good, and how old it is already.
fn life(status: StatusCode, headers: &HeaderMap) -> Option<(Duration, Duration)> {
    if !matches!(status.as_u16(), 200 | 204 | 301 | 308 | 404 | 410) {
        return None;
    }
    if headers.contains_key(SET_COOKIE) {
        return None;
    }
    let all = |name| {
        let values = headers.get_all(name).iter();
        let values = values.map(|value| value.to_str().map(str::to_ascii_lowercase));
        values.collect::<Result<Vec<_>, _>>().ok()
    };
    if all(VARY)?.iter().any(|value| value.contains('*')) {
        return None;
    }
    let (mut own, mut shared) = (None, None);
    for said in all(CACHE_CONTROL)?.iter().flat_map(|all| all.split(',')) {
        let (name, value) = said.split_once('=').unwrap_or((said, ""));
        let value = value.trim();
        let place = match name.trim() {
            "no-store" | "no-cache" | "private" => return None,
            "s-maxage" => &mut shared,
            "max-age" => &mut own,
            _ => continue,
        };
        // Whoever says it twice, or not as a number, may mean anything.
        let seconds: u32 = value.parse().ok()?;
        if place.replace(seconds).is_some() {
            return None;
        }
    }
    let seconds = |count: u32| Duration::from_secs(count.into());
    let age = all(AGE)?;
    let age = match age.as_slice() {
        [] => 0,
        [one] => one.trim().parse().ok()?,
        _ => return None,
    };
    Some((seconds(shared.or(own)?), seconds(age)))
}

struct Entry {
    tenant: String,
    kept: Arc<Answer>,
    size: usize,
    used: Instant,
}

/// One that asks the function, for all who want the same.
struct Flight {
    number: u64,
    over: watch::Receiver<bool>,
}

#[derive(Default)]
struct All {
    entries: HashMap<(u64, u64), HashMap<(u64, u64), Entry>>,
    sizes: HashMap<String, usize>,
    flights: HashMap<Key, Flight>,
    next: u64,
}

/// Kept over reloads, and forgotten at a restart.
#[derive(Clone, Default)]
pub struct Cache {
    hashers: (RandomState, RandomState),
    all: Arc<Mutex<All>>,
}

pub enum Found {
    Kept(Arc<Answer>),
    /// Nobody asks the function yet, so whoever gets this does.
    Missing(Asking),
    /// Someone does. It is over once this is true, or its sender gone.
    Asked(watch::Receiver<bool>),
}

/// The right to ask the function for all who want the same. Who leaves before the answer is there passes
/// it on.
pub struct Asking {
    cache: Cache,
    key: Key,
    number: u64,
    over: watch::Sender<bool>,
}

impl Cache {
    pub fn key(&self, place: &impl Hash, variant: &impl Hash) -> Key {
        let hash = |of: &dyn Fn(&RandomState) -> u64| (of(&self.hashers.0), of(&self.hashers.1));
        Key {
            place: hash(&|hasher| hasher.hash_one(place)),
            variant: hash(&|hasher| hasher.hash_one(variant)),
        }
    }

    fn all(&self) -> MutexGuard<'_, All> {
        // Nothing can panic while it is held.
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn find(&self, key: Key) -> Found {
        let mut all = self.all();
        let now = Instant::now();
        let entry = all.entries.get_mut(&key.place);
        let entry = entry.and_then(|variants| variants.get_mut(&key.variant));
        if let Some(entry) = entry.filter(|entry| entry.kept.until > now) {
            entry.used = now;
            return Found::Kept(entry.kept.clone());
        }
        if let Some(flight) = all.flights.get(&key) {
            return Found::Asked(flight.over.clone());
        }
        let (over, is_over) = watch::channel(false);
        all.next += 1;
        let number = all.next;
        let flight = Flight {
            number,
            over: is_over,
        };
        all.flights.insert(key, flight);
        Found::Missing(Asking {
            cache: self.clone(),
            key,
            number,
            over,
        })
    }

    /// Forgets what was kept for an address, as something there has changed. What is being asked for now
    /// may be from before that.
    pub fn forget(&self, key: Key) {
        let mut all = self.all();
        all.flights.retain(|other, _| other.place != key.place);
        for entry in all.entries.remove(&key.place).into_iter().flatten() {
            all.shrink(&entry.1);
        }
    }

    /// How many bytes it takes, roughly.
    pub fn size(&self) -> usize {
        self.all().sizes.values().sum()
    }

    pub fn forget_tenant(&self, tenant: &str) {
        self.all().retain(|entry| entry.tenant != tenant);
    }

    pub fn forget_all(&self) {
        let mut all = self.all();
        all.flights.clear();
        all.entries.clear();
        all.sizes.clear();
    }
}

impl Asking {
    /// Keeps the answer, unless it may be old already.
    pub fn keep(self, tenant: &str, kept: Arc<Answer>) {
        let mut all = self.cache.all();
        let flight = all.flights.get(&self.key);
        if flight.is_some_and(|flight| flight.number == self.number) {
            all.put(self.key, tenant, kept);
        }
        drop(all);
        self.done();
    }

    /// The answer is there, whether it was kept or not.
    pub fn done(self) {
        let _ = self.over.send(true);
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut all = self.cache.all();
        let flight = all.flights.get(&self.key);
        if flight.is_some_and(|flight| flight.number == self.number) {
            all.flights.remove(&self.key);
        }
    }
}

impl All {
    fn shrink(&mut self, gone: &Entry) {
        if let Some(size) = self.sizes.get_mut(&gone.tenant) {
            *size -= gone.size;
            if *size == 0 {
                self.sizes.remove(&gone.tenant);
            }
        }
    }

    fn retain(&mut self, stays: impl Fn(&Entry) -> bool) {
        let sizes = &mut self.sizes;
        sizes.clear();
        self.entries.retain(|_, variants| {
            variants.retain(|_, entry| stays(entry));
            for entry in variants.values() {
                *sizes.entry(entry.tenant.clone()).or_default() += entry.size;
            }
            !variants.is_empty()
        });
    }

    fn put(&mut self, key: Key, tenant: &str, kept: Arc<Answer>) {
        let entry = Entry {
            tenant: tenant.into(),
            size: kept.size(),
            kept,
            used: Instant::now(),
        };
        let size = entry.size;
        let variants = self.entries.entry(key.place).or_default();
        if let Some(before) = variants.insert(key.variant, entry) {
            self.shrink(&before);
        }
        *self.sizes.entry(tenant.into()).or_default() += size;
        if self.sizes[tenant] > EACH {
            self.make_room(EACH, |entry| entry.tenant == tenant);
        }
        if self.sizes.values().sum::<usize>() > ALL {
            self.make_room(ALL, |_| true);
        }
    }

    /// Drops those of `these` whose time is over, and then the longest unused, until an eighth of `most`
    /// is free. So this does not run for each new answer.
    fn make_room(&mut self, most: usize, these: impl Fn(&Entry) -> bool) {
        let now = Instant::now();
        let all = self.entries.values().flat_map(HashMap::values);
        let all = all.filter(|entry| these(entry) && entry.kept.until > now);
        let mut used: Vec<(Instant, usize)> = all.map(|entry| (entry.used, entry.size)).collect();
        used.sort_unstable_by(|a, b| b.cmp(a));
        let mut size = 0;
        // The newest that does not fit any more.
        let over = used.iter().find(|(_, its)| {
            size += its;
            size > most - most / 8
        });
        let over = over.map(|(used, _)| *used);
        self.retain(|entry| {
            !these(entry) || entry.kept.until > now && over.is_none_or(|over| entry.used > over)
        });
    }
}

/// Whether the answer to a request may come from the cache, or else why not.
pub fn may_answer(
    method: &Method,
    headers: &HeaderMap,
    has_body: bool,
) -> Result<(), &'static str> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return Err("method");
    }
    // It may be for one person, or depend on what the key does not have.
    let named = |name: &str| headers.contains_key(name);
    match has_body || named("authorization") || named("cookie") {
        true => Err("bypass"),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue};

    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn headers(text: &str) -> HeaderMap {
        let lines = text.split('\n').filter(|line| !line.is_empty());
        let pairs = lines.map(|line| line.split_once(": ").unwrap());
        let pairs = pairs.map(|(name, value)| {
            let name = name.parse::<HeaderName>().unwrap();
            (name, HeaderValue::from_str(value).unwrap())
        });
        let mut all = HeaderMap::new();
        for (name, value) in pairs {
            all.append(name, value);
        }
        all
    }

    fn kept(size: usize) -> Arc<Answer> {
        let keep = Answer::from(
            StatusCode::OK,
            &headers("cache-control: max-age=60"),
            MINUTE,
        );
        Arc::new(keep.unwrap()(Bytes::from(vec![0; size])))
    }

    fn asking(cache: &Cache, key: Key) -> Asking {
        match cache.find(key) {
            Found::Missing(asking) => asking,
            _ => panic!("it is there, or someone asks"),
        }
    }

    fn has(cache: &Cache, key: Key) -> bool {
        matches!(cache.find(key), Found::Kept(_))
    }

    #[test]
    fn an_answer_says_itself_how_long_it_is_good() {
        let seconds = |text: &str| {
            let kept = Answer::from(StatusCode::OK, &headers(text), Duration::from_secs(300));
            kept.map(|kept| kept(Bytes::new()).left().as_secs_f64().ceil() as u32)
        };
        for (said, left) in [
            ("cache-control: max-age=60", Some(60)),
            (
                "cache-control: public, Max-Age=60 , must-revalidate",
                Some(60),
            ),
            ("cache-control: public\ncache-control: max-age=60", Some(60)),
            ("cache-control: max-age=60, s-maxage=10", Some(10)),
            ("cache-control: max-age=9999", Some(300)),
            ("cache-control: max-age=60\nage: 20", Some(40)),
            ("cache-control: max-age=60\nvary: accept", Some(60)),
            ("cache-control: max-age=60\nage: 60", None),
            ("cache-control: max-age=60\nage: young", None),
            ("", None),
            ("expires: Thu, 01 Jan 2099 00:00:00 GMT", None),
            ("cache-control: public", None),
            ("cache-control: max-age=0", None),
            ("cache-control: max-age=60, s-maxage=0", None),
            ("cache-control: max-age=-1", None),
            ("cache-control: max-age=\"60\"", None),
            ("cache-control: max-age=60, max-age=10", None),
            ("cache-control: max-age=60, private", None),
            ("cache-control: max-age=60, private=\"x\"", None),
            ("cache-control: max-age=60, NO-STORE", None),
            ("cache-control: max-age=60\ncache-control: no-store", None),
            ("cache-control: no-cache, max-age=60", None),
            ("cache-control: max-age=60\nset-cookie: a=1", None),
            ("cache-control: max-age=60\nvary: accept, *", None),
        ] {
            assert_eq!(seconds(said), left, "{said}");
        }
        for (status, is_kept) in [
            (204, true),
            (404, true),
            (206, false),
            (302, false),
            (500, false),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            let kept = Answer::from(status, &headers("cache-control: max-age=60"), MINUTE);
            assert_eq!(kept.is_some(), is_kept, "{status}");
        }
    }

    #[test]
    fn a_client_that_has_it_need_not_get_it_again() {
        let said = headers("cache-control: max-age=60\netag: W/\"a\"");
        let kept = Answer::from(StatusCode::OK, &said, MINUTE).unwrap()(Bytes::new());
        for (asked, had) in [
            ("if-none-match: \"a\"", true),
            ("if-none-match: \"b\", W/\"a\"", true),
            ("if-none-match: *", true),
            ("if-none-match: \"b\"", false),
            ("if-match: \"a\"", false),
        ] {
            assert_eq!(kept.is_had(&headers(asked)), had, "{asked}");
        }
    }

    #[test]
    fn a_change_forgets_the_address_and_what_is_on_its_way() {
        let cache = Cache::default();
        let (one, two) = (cache.key(&"/a", &"en"), cache.key(&"/a", &"de"));
        let other = cache.key(&"/b", &"en");
        for key in [one, other] {
            asking(&cache, key).keep("shop", kept(10));
        }
        let old = asking(&cache, two);
        cache.forget(one);
        old.keep("shop", kept(10));
        assert!(!has(&cache, one) && !has(&cache, two) && has(&cache, other));
        cache.forget_all();
        assert!(!has(&cache, other));
    }

    #[test]
    fn who_asks_for_all_says_when_it_is_over() {
        let cache = Cache::default();
        let key = cache.key(&"/a", &"");
        let first = asking(&cache, key);
        let Found::Asked(over) = cache.find(key) else {
            panic!("two ask");
        };
        // It left, so the next one asks.
        drop(first);
        assert!(!*over.borrow() && over.has_changed().is_err());
        let second = asking(&cache, key);
        let Found::Asked(over) = cache.find(key) else {
            panic!("two ask");
        };
        second.done();
        assert!(*over.borrow());
        assert!(matches!(cache.find(key), Found::Missing(_)));
    }

    /// What one tenant has kept never pushes out more than its own share, and what is used stays.
    #[test]
    fn a_tenant_has_only_so_much() {
        let cache = Cache::default();
        let quiet = cache.key(&"quiet", &"");
        asking(&cache, quiet).keep("quiet", kept(1000));
        let used = cache.key(&"used", &"");
        asking(&cache, used).keep("noisy", kept(1000));
        for number in 0..40 {
            let key = cache.key(&number, &"");
            asking(&cache, key).keep("noisy", kept(1 << 20));
            assert!(cache.all().sizes["noisy"] <= EACH);
            assert!(has(&cache, key), "{number}");
            assert!(has(&cache, used), "{number}");
        }
        assert!(!has(&cache, cache.key(&0, &"")));
        assert!(has(&cache, quiet));
        let all = cache.all();
        let entries = all.entries.values().flat_map(HashMap::values);
        let noisy = entries.filter(|entry| entry.tenant == "noisy");
        assert_eq!(
            noisy.map(|entry| entry.size).sum::<usize>(),
            all.sizes["noisy"]
        );
    }

    #[test]
    fn what_is_over_goes_before_what_is_good() {
        let cache = Cache::default();
        let good = cache.key(&"good", &"");
        asking(&cache, good).keep("shop", kept(1000));
        let brief = Duration::from_millis(1);
        for number in 0..15 {
            let keep = Answer::from(StatusCode::OK, &headers("cache-control: max-age=60"), brief);
            let over = keep.unwrap()(Bytes::from(vec![0; 1 << 20]));
            asking(&cache, cache.key(&number, &"")).keep("shop", Arc::new(over));
        }
        std::thread::sleep(brief * 5);
        for number in 20..22 {
            asking(&cache, cache.key(&number, &"")).keep("shop", kept(1 << 20));
        }
        assert!(has(&cache, good));
        assert!(cache.size() < 3 << 20, "{}", cache.size());
    }

    #[test]
    fn all_together_have_only_so_much() {
        let cache = Cache::default();
        for tenant in 0..8 {
            for number in 0..12 {
                let key = cache.key(&(tenant, number), &"");
                asking(&cache, key).keep(&format!("t{tenant}"), kept(1 << 20));
            }
            assert!(cache.all().sizes.values().sum::<usize>() <= ALL);
        }
        cache.forget_tenant("t7");
        assert!(!cache.all().sizes.contains_key("t7"));
        assert!(!has(&cache, cache.key(&(7, 11), &"")));
        assert!(has(&cache, cache.key(&(6, 11), &"")));
    }
}
