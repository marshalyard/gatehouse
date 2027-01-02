//! Takes hosts, routes, APIs and keys from signalbox, one item at a time. telegraph holds a copy on disk and
//! tells signalbox what became of each.
//!
//! An API's document is first read by another process, which may take only so long. Whatever a tenant
//! writes there, at worst that process ends, and not the one that serves everyone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use telegraph::connection::{Apply, Follower, Health, Id, Item, Progress, Usage};
use telegraph::identity::Identity;
use telegraph::outside::Origin;
use telegraph::{info, tenant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::{timeout, Instant};

use crate::config::{
    clashing, is_host, read_item, read_key, same_key, Around, Config, Defaults, Key, Kind, Route,
};
use crate::server::State;

/// How many documents are checked at once. Each tenant has one of these at most.
const AT_ONCE: usize = 4;
/// How long all documents of one tenant may hold up a start. The rest of them is served later.
const AT_START: Duration = Duration::from_secs(5);
/// How long a document that could not be checked is not tried again.
const PAUSE: Duration = Duration::from_secs(300);
/// The most memory of the process that checks a document. The largest ones need less than 64 MiB.
#[cfg(target_os = "linux")]
const MEMORY: u64 = 256 << 20;
/// The most bytes of a reason. All of them go to signalbox in one report.
const REASON: usize = 1000;

/// What reads a document first, which is this program itself outside of tests.
#[derive(Debug, Clone)]
pub struct Checking {
    pub program: PathBuf,
    pub time: Duration,
}

/// Serves what signalbox says, from its copy at first. The future goes on with that until it is
/// dropped.
pub async fn follow(
    config: &Config,
    state: Arc<State>,
    own: Identity,
    checking: Checking,
) -> io::Result<(Served, impl Future<Output = ()> + Send + 'static)> {
    let signalbox = config.signalbox.as_ref();
    let signalbox = signalbox.ok_or_else(|| io::Error::other("there is no signalbox"))?;
    let server = signalbox.to_follow(own)?;
    let served = Served(Arc::new(Mutex::new(Table {
        base: config.clone(),
        state: state.clone(),
        hosts: BTreeMap::new(),
        items: BTreeMap::new(),
        keys: BTreeMap::new(),
        known: false,
    })));
    let (known, is_known) = watch::channel(false);
    let told = Told::new(served.clone(), checking, is_known);
    let copy = config.storage.join("signalbox.json");
    let follower = Follower::open(server, copy.clone(), told).await;
    let follower =
        follower.map_err(|problem| io::Error::other(format!("{}: {problem}", copy.display())))?;
    let health = move || {
        let reason = state.readiness().err();
        Health {
            ready: reason.is_none(),
            reason: reason.unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    };
    let follower = follower.telling(health, Usage::default());
    let mut status = follower.status();
    let begun = served.clone();
    let begin = async move {
        if status.borrow().revision.is_none() {
            info!("waiting for signalbox to say what is served");
        }
        // It is known once a list has arrived, now or before.
        if status.wait_for(|now| now.revision.is_some()).await.is_ok() {
            begun.begin();
            let _ = known.send(true);
        }
        std::future::pending::<()>().await;
    };
    let following = async move {
        tokio::select! {
            () = follower.run() => {}
            () = begin => {}
        }
    };
    Ok((served, following))
}

/// What is served by what signalbox said so far.
#[derive(Clone)]
pub struct Served(Arc<Mutex<Table>>);

struct Table {
    /// The config of the file, which says nothing of tenants.
    base: Config,
    state: Arc<State>,
    /// The names that were given to a tenant.
    hosts: BTreeMap<String, String>,
    items: BTreeMap<Id, Held>,
    /// Each with its tenant and its hash.
    keys: BTreeMap<Id, (String, String, Key)>,
    /// Whether all is there, so that it can be served.
    known: bool,
}

struct Held {
    kind: Kind,
    tenant: String,
    name: String,
    spec: Value,
    routes: Vec<Route>,
}

impl Served {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self) {
        let mut table = self.table();
        table.known = true;
        table.publish();
    }

    /// Goes on with another config of the file.
    pub fn rebase(&self, base: Config) {
        let mut table = self.table();
        let around = Around::of(&base);
        for held in table.items.values_mut() {
            let name = (held.tenant.as_str(), held.name.as_str());
            // It was read before, and no default makes an item wrong.
            if let Ok(routes) = read_item(&base.defaults, &around, held.kind, name, &held.spec) {
                held.routes = routes;
            }
        }
        table.base = base;
        table.publish();
    }
}

/// What of the file matters to how an item is read.
type With = (Defaults, Around);

impl Table {
    fn reads_with(&self) -> With {
        (self.base.defaults, Around::of(&self.base))
    }

    /// Whose name this is. One right below the domain is its tenant's, whether it exists or not.
    fn owner<'a>(&'a self, host: &'a str) -> Option<&'a str> {
        let label = self.label(host);
        label.or_else(|| self.hosts.get(host).map(String::as_str))
    }

    fn label<'a>(&self, host: &'a str) -> Option<&'a str> {
        let below = host.strip_suffix(self.base.domain.as_deref()?)?;
        let label = below.strip_suffix('.')?;
        (!label.contains('.')).then_some(label)
    }

    fn publish(&self) {
        if !self.known {
            return;
        }
        let mut config = self.base.clone();
        let hosts = self.hosts.iter();
        let hosts = hosts.filter(|(host, tenant)| self.owner(host) == Some(tenant));
        config.hosts = hosts.map(|(h, t)| (h.clone(), t.clone())).collect();
        for held in self.items.values() {
            if let Some(domain) = &self.base.domain {
                let name = format!("{}.{domain}", held.tenant);
                config.hosts.insert(name, held.tenant.clone());
            }
            let own = held.routes.iter();
            let own = own.filter(|route| self.owner(&route.host) == Some(&held.tenant));
            config.routes.extend(own.cloned());
        }
        for (tenant, hash, key) in self.keys.values() {
            let own = config.keys.entry(tenant.clone()).or_default();
            own.insert(hash.clone(), key.clone());
        }
        self.state.reload(config);
    }
}

/// What an item is by its name, such as `gatehouse:shop:route/orders`.
fn parts<'a>(id: &'a Id, kind: &str) -> Option<(&'a str, &'a str)> {
    let (owner, rest) = id.name.strip_prefix("gatehouse:")?.split_once(':')?;
    Some((owner, rest.strip_prefix(kind)?.strip_prefix('/')?))
}

fn kind_of(id: &Id) -> Option<Kind> {
    match id.kind.as_str() {
        "route" => Some(Kind::Route),
        "api" => Some(Kind::Api),
        _ => None,
    }
}

fn short(mut reason: String) -> String {
    if reason.len() > REASON {
        let end = (0..=REASON).rev().find(|end| reason.is_char_boundary(*end));
        reason.truncate(end.unwrap_or(0));
        reason.push('…');
    }
    reason
}

struct Told {
    served: Served,
    checks: Checks,
    is_known: watch::Receiver<bool>,
    /// What another item or the lack of a host kept out.
    kept_out: BTreeSet<Id>,
    /// What has to be tried again, because that may have passed.
    again: BTreeSet<Id>,
    /// How long the documents of a tenant held up the start.
    waited: HashMap<String, Duration>,
}

impl Told {
    fn new(served: Served, checking: Checking, is_known: watch::Receiver<bool>) -> Self {
        Self {
            served,
            checks: Checks::new(checking),
            is_known,
            kept_out: BTreeSet::new(),
            again: BTreeSet::new(),
            waited: HashMap::new(),
        }
    }

    fn changed(&mut self) {
        self.again.append(&mut self.kept_out);
    }

    fn host(&mut self, item: &Item) -> Result<Progress, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Spec {
            tenant: String,
        }
        let host = parts(&item.id, "host").filter(|(owner, _)| owner.is_empty());
        let host = host.map(|(_, host)| host).filter(|host| is_host(host));
        let host = host.ok_or("its name does not say a host")?;
        let spec = Spec::deserialize(&item.spec).map_err(|problem| problem.to_string())?;
        tenant::check_name(&spec.tenant).map_err(|problem| format!("tenant: {problem}"))?;
        let mut table = self.served.table();
        if table.label(host).is_some_and(|label| label != spec.tenant) {
            return Err("belongs to another tenant by the `domain`".into());
        }
        table.hosts.insert(host.into(), spec.tenant);
        table.publish();
        drop(table);
        self.changed();
        Ok(Progress::Done)
    }

    fn key(&mut self, item: &Item) -> Result<Progress, String> {
        let id = &item.id;
        let (tenant, name) = parts(id, "key").ok_or("its name does not say what it is")?;
        tenant::check_name(tenant).map_err(|problem| format!("tenant: {problem}"))?;
        let (hash, key) = read_key(name, &item.spec)?;
        let mut table = self.served.table();
        let mut others = table.keys.iter().filter(|(other, _)| *other != id);
        let same = others.find(|(_, (owner, other, _))| owner == tenant && *other == hash);
        if let Some((_, (_, _, other))) = same {
            let problem = same_key(&other.name);
            drop(table);
            self.kept_out.insert(id.clone());
            return Err(problem);
        }
        table.keys.insert(id.clone(), (tenant.into(), hash, key));
        table.publish();
        drop(table);
        self.kept_out.remove(id);
        self.changed();
        Ok(Progress::Done)
    }

    async fn item(&mut self, kind: Kind, item: &Item) -> Result<Progress, String> {
        let id = &item.id;
        let name = parts(id, &id.kind).ok_or("its name does not say what it is")?;
        tenant::check_name(name.0).map_err(|problem| format!("tenant: {problem}"))?;
        let (mut routes, with) = match kind {
            Kind::Route => {
                let with = self.reads_with();
                (read_item(&with.0, &with.1, kind, name, &item.spec)?, with)
            }
            Kind::Api => match self.document(item, name).await {
                Some((read, with)) => (read?, with),
                None => return Ok(Progress::Working("checking its document".into())),
            },
        };
        let mut table = self.served.table();
        // The file may have changed since, and nothing would put the old defaults right later.
        let now = table.reads_with();
        if with != now {
            routes = read_item(&now.0, &now.1, kind, name, &item.spec)?;
        }
        let host = item.spec["host"].as_str().unwrap_or_default();
        let host = host.to_ascii_lowercase();
        let has_host = table.owner(&host) == Some(name.0);
        // While starting, its host may only come later.
        if !has_host && table.known {
            if table
                .items
                .get(id)
                .is_some_and(|held| held.spec == item.spec)
            {
                table.items.remove(id);
            }
            drop(table);
            self.kept_out.insert(id.clone());
            return Err("host: is not a host of this tenant".into());
        }
        let others = table.items.iter();
        let mut others = others.filter(|(other, held)| *other != id && held.tenant == name.0);
        let clash = others.find(|(_, held)| {
            let mut own = routes.iter();
            own.any(|route| clashing(&held.routes, route).is_some())
        });
        if let Some((_, other)) = clash {
            let problem = format!("fits the same requests as `{}`", other.name);
            drop(table);
            self.kept_out.insert(id.clone());
            return Err(problem);
        }
        let held = Held {
            kind,
            tenant: name.0.into(),
            name: name.1.into(),
            spec: item.spec.clone(),
            routes,
        };
        table.items.insert(id.clone(), held);
        table.publish();
        drop(table);
        self.checks.forget(id);
        if !has_host {
            self.again.insert(id.clone());
            return Ok(Progress::Working("waiting for its host".into()));
        }
        self.kept_out.remove(id);
        self.changed();
        Ok(Progress::Done)
    }

    fn reads_with(&self) -> With {
        self.served.table().reads_with()
    }

    /// What is in an API's document, or `None` while that is checked.
    async fn document(&mut self, item: &Item, name: (&str, &str)) -> Option<(Read, With)> {
        let with = self.reads_with();
        if let Some(read) = self.checks.ask(item, name, with.clone()) {
            return Some(read);
        }
        // What is served is decided only once all is known, so a start waits, but not for long.
        let waited = self.waited.get(name.0).copied().unwrap_or_default();
        if *self.is_known.borrow() || waited >= AT_START {
            return None;
        }
        let start = Instant::now();
        let wait = async {
            loop {
                let ended = self.checks.ended().await;
                if ended == item.id {
                    return;
                }
                self.again.insert(ended);
            }
        };
        let in_time = timeout(AT_START - waited, wait).await.is_ok();
        *self.waited.entry(name.0.into()).or_default() += start.elapsed();
        in_time.then(|| self.checks.ask(item, name, with))?
    }
}

impl Apply for Told {
    async fn set(&mut self, item: &Item) -> Result<Progress, String> {
        let result = match kind_of(&item.id) {
            Some(kind) => self.item(kind, item).await,
            None if item.id.kind == "host" => self.host(item),
            None if item.id.kind == "key" => self.key(item),
            None => Err(format!("this gatehouse knows no `{}`", item.id.kind)),
        };
        result.map_err(short)
    }

    async fn remove(&mut self, id: &Id) -> Result<Progress, String> {
        self.checks.forget(id);
        self.kept_out.remove(id);
        self.again.remove(id);
        let mut table = self.served.table();
        table.items.remove(id);
        table.keys.remove(id);
        if let Some((_, host)) = parts(id, "host") {
            table.hosts.remove(host);
        }
        table.publish();
        drop(table);
        self.changed();
        Ok(Progress::Done)
    }

    // Dropped and called again often, so nothing is taken before it is returned.
    async fn ended(&mut self) -> Id {
        // Before all is known, it would be tried in vain.
        if self.is_known.wait_for(|known| *known).await.is_err() {
            std::future::pending::<()>().await;
        }
        match self.again.pop_first() {
            Some(id) => id,
            None => self.checks.ended().await,
        }
    }
}

/// Checks documents, each in a process of its own.
struct Checks {
    checking: Checking,
    places: Arc<Semaphore>,
    /// One place for each tenant.
    tenants: HashMap<String, Arc<Semaphore>>,
    all: HashMap<Id, Check>,
    tell: mpsc::UnboundedSender<Ended>,
    told: mpsc::UnboundedReceiver<Ended>,
    /// Tells one check of an item from the next.
    count: u64,
}

/// The routes of a document, or what is wrong with it.
type Read = Result<Vec<Route>, String>;

struct Check {
    spec: Value,
    with: With,
    number: u64,
    running: AbortHandle,
    /// Once it has ended, and until when that counts.
    verdict: Option<(Read, Option<Instant>)>,
}

struct Ended {
    id: Id,
    number: u64,
    verdict: Read,
    /// Whether that is so for sure, and not only this time.
    sure: bool,
}

impl Drop for Check {
    fn drop(&mut self) {
        self.running.abort();
    }
}

impl Checks {
    fn new(checking: Checking) -> Self {
        let (tell, told) = mpsc::unbounded_channel();
        Self {
            checking,
            places: Arc::new(Semaphore::new(AT_ONCE)),
            tenants: HashMap::new(),
            all: HashMap::new(),
            tell,
            told,
            count: 0,
        }
    }

    /// What came of the check of this very item. It is begun if it was not.
    fn ask(
        &mut self,
        item: &Item,
        (tenant, name): (&str, &str),
        with: With,
    ) -> Option<(Read, With)> {
        if let Some(check) = self
            .all
            .get(&item.id)
            .filter(|check| check.spec == item.spec)
        {
            match &check.verdict {
                None => return None,
                Some((verdict, until)) if until.is_none_or(|until| Instant::now() < until) => {
                    return Some((verdict.clone(), check.with.clone()));
                }
                Some(_) => {}
            }
        }
        self.count += 1;
        let (id, number) = (item.id.clone(), self.count);
        self.tenants.retain(|_, place| Arc::strong_count(place) > 1);
        let place = self.tenants.entry(tenant.into());
        let place = place.or_insert_with(|| Arc::new(Semaphore::new(1)));
        let (place, places) = (place.clone(), self.places.clone());
        let (checking, tell) = (self.checking.clone(), self.tell.clone());
        let asked = Asked {
            connected: with.1.stationmaster,
            internal: with.1.internal.iter().map(Origin::to_string).collect(),
            tenant: tenant.into(),
            name: name.into(),
            spec: item.spec.clone(),
        };
        let reading = with.clone();
        let check = async move {
            let _one = place.acquire().await;
            let _places = places.acquire().await;
            let first = match timeout(checking.time, elsewhere(&checking, &asked)).await {
                Ok(result) => result,
                Err(_) => Err("it took too long".into()),
            };
            let (verdict, sure) = match first {
                Ok(Answer { problem: None }) => {
                    let read = tokio::task::spawn_blocking(move || {
                        let name = (asked.tenant.as_str(), asked.name.as_str());
                        read_item(&reading.0, &reading.1, Kind::Api, name, &asked.spec)
                    });
                    let read = read.await;
                    (
                        read.unwrap_or_else(|_| Err("it cannot be read".into())),
                        true,
                    )
                }
                Ok(Answer {
                    problem: Some(problem),
                }) => (Err(problem), true),
                Err(why) => (
                    Err(format!("its document could not be checked: {why}")),
                    false,
                ),
            };
            let _ = tell.send(Ended {
                id,
                number,
                verdict,
                sure,
            });
        };
        let check = Check {
            spec: item.spec.clone(),
            with,
            number,
            running: tokio::spawn(check).abort_handle(),
            verdict: None,
        };
        self.all.insert(item.id.clone(), check);
        None
    }

    fn forget(&mut self, id: &Id) {
        self.all.remove(id);
    }

    async fn ended(&mut self) -> Id {
        loop {
            let Some(ended) = self.told.recv().await else {
                return std::future::pending().await;
            };
            let check = self.all.get_mut(&ended.id);
            // Another version may be wanted by now.
            if let Some(check) = check.filter(|check| check.number == ended.number) {
                let until = (!ended.sure).then(|| Instant::now() + PAUSE);
                check.verdict = Some((ended.verdict, until));
                return ended.id;
            }
        }
    }
}

/// What the other process is asked.
#[derive(Serialize, Deserialize)]
struct Asked {
    connected: bool,
    /// What the operator allows, as in the config.
    internal: Vec<String>,
    tenant: String,
    name: String,
    spec: Value,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    problem: Option<String>,
}

/// Has the document read by another process, which knows nothing of this one's environment.
async fn elsewhere(checking: &Checking, asked: &Asked) -> Result<Answer, String> {
    let asked = serde_json::to_vec(asked).map_err(|problem| problem.to_string())?;
    let mut child = Command::new(&checking.program)
        .arg("check-api")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|problem| problem.to_string())?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
        return Err("it cannot be spoken to".into());
    };
    let write = async move {
        // It may end before it has read all of it, which its answer tells.
        let _ = stdin.write_all(&asked).await;
    };
    let mut answer = Vec::new();
    let mut stdout = stdout.take(64 << 10);
    let (_, read) = tokio::join!(write, stdout.read_to_end(&mut answer));
    read.map_err(|problem| problem.to_string())?;
    let status = child.wait().await.map_err(|problem| problem.to_string())?;
    if !status.success() {
        return Err(format!("the check ended with {status}"));
    }
    serde_json::from_slice(&answer).map_err(|_| "the check said nothing".into())
}

/// Lets this process have only so much memory. Asking for more ends it.
#[cfg(target_os = "linux")]
fn limit_memory() -> Result<(), String> {
    use rustix::process::{setrlimit, Resource, Rlimit};
    let limit = Rlimit {
        current: Some(MEMORY),
        maximum: Some(MEMORY),
    };
    setrlimit(Resource::As, limit).map_err(|problem| problem.to_string())
}

/// Only Linux, where gatehouse is served, keeps to such a limit.
#[cfg(not(target_os = "linux"))]
fn limit_memory() -> Result<(), String> {
    Ok(())
}

/// What the other process does: reads the document from `input`, and says what is wrong with it.
pub fn check_api(input: impl io::Read) -> Result<String, String> {
    limit_memory()?;
    let asked: Asked = serde_json::from_reader(input).map_err(|problem| problem.to_string())?;
    let defaults = Defaults::default();
    let name = (asked.tenant.as_str(), asked.name.as_str());
    let around = Around {
        stationmaster: asked.connected,
        // No operation of an API needs it.
        pointsman: false,
        internal: asked.internal.iter().flat_map(|one| one.parse()).collect(),
    };
    let read = read_item(&defaults, &around, Kind::Api, name, &asked.spec);
    let problem = read.err().map(short);
    serde_json::to_string(&Answer { problem }).map_err(|problem| problem.to_string())
}
