//! gatehouse's config file.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, COOKIE};
use http::{HeaderName, Method, Uri};
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
pub use telegraph::config::Errors;
use telegraph::config::{
    address, duration, parse, size, Check, Logbook, LogbookFile, Signalbox, SignalboxFile,
    StationmasterFile, Tracing, TracingFile,
};
use telegraph::guard::Settings;
use telegraph::issuer::Issuer;
use telegraph::outside::Origin;
use telegraph::secret;

use crate::jwt::Jwt;
use crate::openapi::{Document, Operation};
use crate::{forward, route};

#[derive(Debug, Clone)]
pub struct Config {
    pub server: Server,
    pub roundhouse: Roundhouse,
    /// Who keeps what is answered later. Without it, no route can do that.
    pub pointsman: Option<Uri>,
    pub routes: Vec<Route>,
    pub keys: Keys,
    /// What documents of APIs only describe, for `check`.
    pub notes: Vec<String>,
    /// The names that are served, each with its tenant.
    pub hosts: BTreeMap<String, String>,
    /// Where its key is kept, and the copy of the policies.
    pub storage: PathBuf,
    /// Who says who may call. Without it, only open routes are possible.
    pub stationmaster: Option<Settings>,
    /// Who says what is served. Without it, the file does.
    pub signalbox: Option<Signalbox>,
    /// With it, each tenant has `<tenant>.<domain>` too.
    pub domain: Option<String>,
    /// For what a route does not say itself.
    pub defaults: Defaults,
    /// Where its lines go, besides standard error.
    pub logbook: Option<Logbook>,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
}

/// The keys of each tenant, by the hash of their secret.
pub type Keys = BTreeMap<String, BTreeMap<String, Key>>;

/// What a tenant gave to a program of someone else, so that it may call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    /// For all routes together.
    pub rate: Option<Limit>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Defaults {
    pub timeout: Duration,
    pub concurrency: u32,
    pub rate: Rate,
}

impl Default for Defaults {
    fn default() -> Self {
        let second = |count| Limit {
            count,
            per: Duration::from_secs(1),
        };
        Self {
            timeout: Duration::from_secs(30),
            concurrency: 32,
            rate: Rate {
                per_client: second(20),
                all: second(200),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Server {
    /// For clients.
    pub listen: SocketAddr,
    /// For health and metrics.
    pub manage: SocketAddr,
    /// Proxies whose `X-Forwarded-For` is believed.
    pub behind: Vec<Network>,
    pub max_request_size: usize,
    /// Requests at once, of all routes. One tenant gets half.
    pub max_concurrency: u32,
    /// Issuers of tokens that may be inside the network, and use `http`.
    pub allow_internal: Arc<[Origin]>,
}

#[derive(Debug, Clone)]
pub struct Roundhouse {
    pub url: Uri,
    pub token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Route {
    pub tenant: String,
    pub name: String,
    /// Where the tenant wrote it, such as `routes.all`, or `apis.catalog` for each of an API's.
    pub item: String,
    /// In lowercase.
    pub host: String,
    /// Without the `/*` that `below` stands for: empty for `/*`.
    pub path: String,
    /// Whether everything below `path` is meant too.
    pub below: bool,
    /// All, if `None`.
    pub methods: Option<Vec<Method>>,
    /// A function of this tenant.
    pub to: String,
    /// If there is one, pointsman gets the request as this event, and `to` is empty.
    pub event: Option<Event>,
    pub access: Access,
    /// The only addresses that may call. Any, if empty.
    pub allow_from: Vec<Network>,
    pub rate: Rate,
    pub cors: Option<Cors>,
    pub timeout: Duration,
    pub concurrency: u32,
    /// Whether the client gets an answer as the function writes it. `timeout` is then for its start.
    pub stream: bool,
    /// Whether answers are given again.
    pub cache: Option<Cache>,
    /// For an operation of an API, what is checked of its requests. Its path may have parameters.
    pub operation: Option<Arc<Operation>>,
    /// If there is one, no function is called, and `to` is empty.
    pub own: Option<Own>,
}

/// Which answers of a route are given again without its function, if it allows that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    /// The longest, whatever the function says.
    pub max: Duration,
    /// In lowercase: the only headers of a client that the function gets.
    pub vary: Vec<HeaderName>,
    /// Which version of the function signalbox knows, so that a new one begins anew.
    pub version: Option<u64>,
}

/// What a request becomes that is answered later.
#[derive(Debug, Clone)]
pub struct Event {
    pub kind: String,
    /// Headers of the client, each with the header that says its attribute, such as `ce-signature`.
    pub keep_headers: Vec<(HeaderName, HeaderName)>,
}

/// What gatehouse answers itself.
#[derive(Debug, Clone)]
pub enum Own {
    /// An API's document.
    Document(Bytes),
    /// What is written for this path is wrong, so there is nothing that could be served.
    Unavailable,
    /// The events that are sent to this route, as they come.
    Channel(Channel),
}

/// Who gets an event that is sent to a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Everyone who listens.
    All,
    /// Only the user that it names as its subject.
    Own,
}

impl Route {
    /// As `shop/orders`.
    pub fn label(&self) -> String {
        format!("{}/{}", self.tenant, self.name)
    }

    pub fn channel(&self) -> Option<Channel> {
        match self.own {
            Some(Own::Channel(channel)) => Some(channel),
            _ => None,
        }
    }

    /// Whether who was let in by `before` would be by this, and gets the same.
    pub fn lets_in_as(&self, before: &Route) -> bool {
        let of = |route: &Route| (route.channel(), route.below);
        of(self) == of(before)
            && (&self.host, &self.path) == (&before.host, &before.path)
            && (&self.access, &self.cors) == (&before.access, &before.cors)
            && self.allow_from == before.allow_from
    }
}

/// How fast a route may be asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub per_client: Limit,
    pub all: Limit,
}

/// So many in a time, which may all come at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub count: u32,
    pub per: Duration,
}

impl Limit {
    pub fn a_second(self) -> f64 {
        f64::from(self.count) / self.per.as_secs_f64()
    }
}

fn limit(text: &str) -> Result<Limit, String> {
    let (count, per) = text.split_once('/').unwrap_or((text, ""));
    let per = match per {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err("must be such as 20/s, 100/m or 1000/h".into()),
    };
    let count = count.parse().ok().filter(|count| *count > 0);
    Ok(Limit {
        count: count.ok_or("needs a number above zero, as in 20/s")?,
        per: Duration::from_secs(per),
    })
}

/// Which pages of other addresses may use a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cors {
    /// In lowercase, or `*`.
    pub origins: Vec<String>,
    pub headers: Vec<String>,
    /// Whether a page may send the user's cookies.
    pub credentials: bool,
    pub max_age: Option<Duration>,
}

/// Who may call a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// Anyone.
    Public,
    /// Anyone, as far as gatehouse is concerned: the function checks.
    Function,
    /// Whom stationmaster's policies let.
    Stationmaster,
    /// Whom a function of the tenant lets.
    Authorizer(Authorizer),
    /// Users of an application, by their tokens.
    Jwt(Jwt),
    /// Programs that have a key of the tenant.
    Key,
}

impl Access {
    pub fn name(&self) -> String {
        match self {
            Self::Public => "public".into(),
            Self::Function => "function".into(),
            Self::Stationmaster => "stationmaster".into(),
            Self::Authorizer(authorizer) => format!("authorizer {}", authorizer.function),
            Self::Jwt(jwt) => format!("jwt {}", jwt.issuer),
            Self::Key => "key".into(),
        }
    }
}

/// A function that decides who may call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Authorizer {
    pub function: String,
    /// In lowercase: the headers that say who calls.
    pub identity: Vec<String>,
    /// How long an answer is used again. Not at all, if zero.
    pub keep: Duration,
    pub timeout: Duration,
}

/// An address, or all that begin with the same bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    bits: u32,
}

impl Network {
    pub fn parse(text: &str) -> Option<Self> {
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, Some(bits)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().ok()?;
        let most = if address.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            Some(bits) => bits.parse().ok().filter(|bits| *bits <= most)?,
            None => most,
        };
        Some(Self { address, bits })
    }

    pub fn contains(&self, other: IpAddr) -> bool {
        // An IPv4 caller of an IPv6 socket has an IPv4 address written as IPv6.
        match (self.address, other.to_canonical()) {
            (IpAddr::V4(own), IpAddr::V4(other)) => {
                let differ = u32::from(own) ^ u32::from(other);
                differ.checked_shr(32 - self.bits).unwrap_or(0) == 0
            }
            (IpAddr::V6(own), IpAddr::V6(other)) => {
                let differ = u128::from(own) ^ u128::from(other);
                differ.checked_shr(128 - self.bits).unwrap_or(0) == 0
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    server: ServerFile,
    roundhouse: RoundhouseFile,
    pointsman: Option<PointsmanFile>,
    #[serde(default)]
    defaults: DefaultsFile,
    /// With it, each tenant has `<tenant>.<domain>` too.
    domain: Option<String>,
    #[serde(default)]
    hosts: BTreeMap<String, HostFile>,
    #[serde(default)]
    tenants: BTreeMap<String, TenantFile>,
    #[serde(default)]
    tracing: TracingFile,
    #[serde(default)]
    storage: StorageFile,
    stationmaster: Option<StationmasterFile>,
    signalbox: Option<SignalboxFile>,
    logbook: Option<LogbookFile>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageFile {
    path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFile {
    listen: Option<String>,
    manage: Option<String>,
    #[serde(default)]
    behind: Vec<String>,
    max_request_size: Option<String>,
    max_concurrency: Option<u32>,
    #[serde(default)]
    allow_internal: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoundhouseFile {
    url: String,
    token: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointsmanFile {
    url: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsFile {
    timeout: Option<String>,
    concurrency: Option<u32>,
    rate: Option<RateFile>,
}

#[derive(Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RateFile {
    per_client: Option<String>,
    all: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorsFile {
    origins: Vec<String>,
    #[serde(default)]
    headers: Vec<String>,
    #[serde(default)]
    credentials: bool,
    max_age: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostFile {
    tenant: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantFile {
    #[serde(default)]
    keys: BTreeMap<String, KeyFile>,
    #[serde(default)]
    routes: BTreeMap<String, RouteFile>,
    #[serde(default)]
    apis: BTreeMap<String, ApiFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    sha256: String,
    rate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiFile {
    host: String,
    /// In front of the document's paths.
    path: Option<String>,
    /// The file that holds the document.
    spec: String,
    /// Where below `path` the document is given to anyone who asks.
    publish: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteFile {
    host: String,
    path: String,
    methods: Option<Vec<String>>,
    to: Option<String>,
    /// In place of `to`: pointsman gets the request, and the client its answer at once.
    event: Option<EventFile>,
    /// In place of `to`: the client gets the events that are sent to this route.
    channel: Option<String>,
    /// Has to be written: a forgotten line must not make something public.
    access: Option<AccessFile>,
    timeout: Option<String>,
    concurrency: Option<u32>,
    allow_from: Option<Vec<String>>,
    rate: Option<RateFile>,
    cors: Option<CorsFile>,
    #[serde(default)]
    stream: bool,
    cache: Option<CacheFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheFile {
    max: String,
    #[serde(default)]
    vary: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventFile {
    #[serde(rename = "type")]
    kind: String,
    /// Each with the name of its attribute.
    #[serde(default)]
    keep_headers: BTreeMap<String, String>,
}

/// `access` is a word, or a map that says more.
enum AccessFile {
    Word(String),
    Map(AccessMap),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessMap {
    authorizer: Option<AuthorizerFile>,
    jwt: Option<JwtFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JwtFile {
    issuer: String,
    audience: String,
    scopes: Option<Vec<String>>,
    require: Option<BTreeMap<String, Vec<Value>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorizerFile {
    function: String,
    identity: Option<Vec<String>>,
    keep: Option<String>,
    timeout: Option<String>,
}

impl<'de> Deserialize<'de> for AccessFile {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        // By hand, so that a mistake in the map is named rather than "matches no variant".
        struct Either;
        impl<'de> Visitor<'de> for Either {
            type Value = AccessFile;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a word or a map for `access`")
            }

            fn visit_str<E>(self, word: &str) -> Result<AccessFile, E> {
                Ok(AccessFile::Word(word.into()))
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<AccessFile, M::Error> {
                AccessMap::deserialize(MapAccessDeserializer::new(map)).map(AccessFile::Map)
            }
        }
        from.deserialize_any(Either)
    }
}

/// Reads a config without any mistake. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    let loaded = load_over(text, env, None)?;
    match loaded.problems.is_empty() {
        true => Ok(loaded.config),
        false => Err(Errors(loaded.problems)),
    }
}

/// What can be served of a config.
#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    /// What is wrong in routes and APIs, each with its place.
    pub problems: Vec<String>,
}

/// Reads a config to serve it after `previous`. A mistake in a route or an API leaves that one as it
/// was, or unavailable if it was not there, and does not reach the others. Any other is an error.
pub fn load_over(
    text: &str,
    env: &dyn Fn(&str) -> Option<String>,
    previous: Option<&Config>,
) -> Result<Loaded, Errors> {
    let file: File = parse(text)?;
    let mut check = Check::new(env);

    let raw = file.server;
    let default = |port| SocketAddr::from(([0, 0, 0, 0], port));
    let behind = networks(&mut check, "server.behind", &raw.behind);
    let max_concurrency = raw.max_concurrency.unwrap_or(256);
    if !(2..=10_000).contains(&max_concurrency) {
        check.fail("server.max_concurrency", "must be from 2 to 10000");
    }
    let mut allow_internal = Vec::new();
    for origin in &raw.allow_internal {
        match origin.parse::<Origin>() {
            Ok(origin) => allow_internal.push(origin),
            Err(problem) => check.fail("server.allow_internal", &problem),
        }
    }
    let server = Server {
        listen: check.value("server.listen", raw.listen, default(8040), address),
        manage: check.value("server.manage", raw.manage, default(8041), address),
        behind,
        max_request_size: check.value(
            "server.max_request_size",
            raw.max_request_size,
            1 << 20,
            |text| size(text).map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX)),
        ),
        max_concurrency,
        allow_internal: allow_internal.into(),
    };

    let url = check.url("roundhouse.url", &file.roundhouse.url);
    if url
        .as_ref()
        .is_some_and(|url| url.scheme_str() != Some("http"))
    {
        check.fail("roundhouse.url", "must start with http:// for now");
    }
    let token = file.roundhouse.token;
    let token = token.and_then(|token| check.token("roundhouse.token", &token));
    if token
        .as_ref()
        .is_some_and(|token| http::HeaderValue::from_str(token).is_err())
    {
        check.fail("roundhouse.token", "cannot be sent in a header");
    }

    let pointsman = file.pointsman.and_then(|raw| {
        let url = check.url("pointsman.url", &raw.url)?;
        if url.scheme_str() != Some("http") {
            check.fail("pointsman.url", "must start with http:// for now");
        }
        Some(url)
    });

    let connected = file.stationmaster.is_some();
    let around = Around {
        stationmaster: connected,
        pointsman: pointsman.is_some(),
        internal: server.allow_internal.clone(),
    };
    let stationmaster = check.stationmaster(file.stationmaster);
    let told = file.signalbox.is_some();
    let signalbox = check.signalbox(file.signalbox, connected);
    if told && !(file.hosts.is_empty() && file.tenants.is_empty()) {
        let problem = "come from signalbox; remove `hosts` and `tenants` here";
        check.fail("signalbox", problem);
    }
    let logbook = file.logbook.and_then(|raw| check.logbook(raw));
    let default = PathBuf::from("/var/lib/gatehouse");
    let storage = check.value("storage.path", file.storage.path, default, |text| {
        Ok(PathBuf::from(text))
    });

    let raw = file.defaults;
    let built_in = Defaults::default();
    let defaults = Defaults {
        timeout: check.value("defaults.timeout", raw.timeout, built_in.timeout, duration),
        concurrency: raw.concurrency.unwrap_or(built_in.concurrency),
        rate: rate(&mut check, "defaults", raw.rate, built_in.rate),
    };

    let mut domain = file.domain;
    if let Some(name) = &mut domain {
        name.make_ascii_lowercase();
        if !is_host(name) {
            check.fail("domain", "is not a host name");
        }
    }
    let mut hosts = BTreeMap::new();
    for (host, HostFile { tenant }) in file.hosts {
        let at = format!("hosts.{host}");
        let host = host.to_ascii_lowercase();
        if !is_host(&host) {
            check.fail(&at, "is not a host name");
        }
        check.short_name(&at, &tenant);
        // The domain gives this name to a tenant already.
        let owner = domain.as_ref().and_then(|domain| {
            let label = host.strip_suffix(domain.as_str())?.strip_suffix('.')?;
            file.tenants.contains_key(label).then_some(label)
        });
        if owner.is_some_and(|owner| owner != tenant) {
            check.fail(&at, "belongs to another tenant by the `domain`");
        }
        if hosts.insert(host, tenant).is_some() {
            check.fail(&at, "is there twice");
        }
    }

    // The names that the domain gives, beside those that are written.
    let mut names = hosts.clone();
    if let Some(domain) = &domain {
        for tenant in file.tenants.keys() {
            names.insert(format!("{tenant}.{domain}"), tenant.clone());
        }
    }
    let mut routes: Vec<Route> = Vec::new();
    let mut notes = Vec::new();
    let mut problems = Vec::new();
    let mut keys = Keys::new();
    for (tenant, file) in file.tenants {
        check.short_name(&format!("tenants.{tenant}"), &tenant);
        let before = previous.and_then(|previous| previous.keys.get(&tenant));
        let own = keys_of(&tenant, file.keys, env, before, &mut problems);
        keys.insert(tenant.clone(), own);
        let shared = Shared {
            tenant: &tenant,
            hosts: &hosts,
            domain: domain.as_deref(),
            around: &around,
            defaults,
        };
        let mut items = Vec::new();
        for (name, raw) in file.routes {
            let mut check = Check::new(env);
            let at = format!("tenants.{tenant}.routes.{name}");
            check.short_name(&at, &name);
            let (route, place) = shared.written(&mut check, &at, &name, raw);
            items.push(Item::new(route.item.clone(), at, place, check, vec![route]));
        }
        for (name, api) in file.apis {
            let mut check = Check::new(env);
            let at = format!("tenants.{tenant}.apis.{name}");
            check.short_name(&at, &name);
            let item = format!("apis.{name}");
            let mut own = Vec::new();
            match std::fs::read_to_string(&api.spec) {
                Ok(text) => {
                    own = shared.api(&mut check, &at, &name, &api, &text, &mut notes);
                }
                Err(problem) => {
                    check.fail(&format!("{at}.spec"), &format!("{}: {problem}", api.spec));
                }
            }
            for route in &mut own {
                route.item.clone_from(&item);
            }
            // Without a path, an API has only what its document lists, which is not known.
            let prefix = api.path.as_deref().filter(|path| is_prefix(path));
            let prefix = prefix.filter(|path| !path.is_empty());
            let place = prefix.and_then(|path| shared.place(&item, &api.host, path, true));
            items.push(Item::new(item, at, place, check, own));
        }
        let before = previous.iter().flat_map(|previous| &previous.routes);
        let before = before.filter(|route| route.tenant == tenant);
        // The name may be another tenant's by now.
        let before = before.filter(|route| names.get(&route.host) == Some(&tenant));
        let before: Vec<Route> = before.cloned().collect();
        routes.extend(together(items, before, &mut problems));
    }
    let tracing = check.tracing(file.tracing);

    let config = url.map(|url| Config {
        server,
        roundhouse: Roundhouse { url, token },
        pointsman,
        routes,
        keys,
        notes,
        tracing,
        hosts: names,
        storage,
        stationmaster,
        signalbox,
        domain,
        defaults,
        logbook,
    });
    // One who repairs it wants to know of all.
    let wrong = |mut errors: Errors| {
        errors.0.append(&mut problems);
        errors
    };
    // A mistake in the URL is among those that were found.
    let config = check.finish(config).map_err(wrong)?;
    let config = config.ok_or_else(|| Errors(vec!["roundhouse.url: is missing".into()]))?;
    Ok(Loaded { config, problems })
}

/// The keys of a tenant. One with a mistake stays as it was `before`.
fn keys_of(
    tenant: &str,
    file: BTreeMap<String, KeyFile>,
    env: &dyn Fn(&str) -> Option<String>,
    before: Option<&BTreeMap<String, Key>>,
    problems: &mut Vec<String>,
) -> BTreeMap<String, Key> {
    let mut keys: BTreeMap<String, Key> = BTreeMap::new();
    let mut wrong = Vec::new();
    for (name, raw) in file {
        let mut check = Check::new(env);
        let at = format!("tenants.{tenant}.keys.{name}");
        let (hash, key) = key(&mut check, &at, &name, raw);
        if let Some(other) = keys.get(&hash) {
            check.fail(&at, &same_key(&other.name));
        }
        match check.finish(()) {
            Ok(()) => {
                keys.insert(hash, key);
            }
            Err(mut errors) => {
                problems.append(&mut errors.0);
                wrong.push(name);
            }
        }
    }
    for (hash, key) in before.into_iter().flatten() {
        if wrong.contains(&key.name) {
            keys.entry(hash.clone()).or_insert_with(|| key.clone());
        }
    }
    keys
}

pub(crate) fn same_key(other: &str) -> String {
    format!("is the same key as `{other}`")
}

/// The hash of a key, and what belongs to it.
fn key(check: &mut Check, at: &str, name: &str, raw: KeyFile) -> (String, Key) {
    check.short_name(at, name);
    if !secret::is_hash(&raw.sha256) {
        let problem = "must be the SHA-256 of a key, as 64 lowercase hexadecimal digits";
        check.fail(&format!("{at}.sha256"), problem);
    }
    let rate = raw.rate.and_then(|text| {
        let found = limit(&text);
        let found = found.map_err(|problem| check.fail(&format!("{at}.rate"), &problem));
        found.ok()
    });
    let name = name.to_string();
    (raw.sha256, Key { name, rate })
}

/// A key that signalbox sent.
pub fn read_key(name: &str, spec: &Value) -> Result<(String, Key), String> {
    let nothing = |_: &str| None;
    let mut check = Check::new(&nothing);
    let raw = KeyFile::deserialize(spec).map_err(|problem| problem.to_string())?;
    let key = key(&mut check, "key", name, raw);
    check.finish(key).map_err(|errors| errors.to_string())
}

/// The components that a route may need and whether they are there, and what the operator allows.
#[derive(Debug, Clone, PartialEq)]
pub struct Around {
    pub stationmaster: bool,
    pub pointsman: bool,
    /// As in `Server`.
    pub internal: Arc<[Origin]>,
}

impl Around {
    pub fn of(config: &Config) -> Self {
        Self {
            stationmaster: config.stationmaster.is_some(),
            pointsman: config.pointsman.is_some(),
            internal: config.server.allow_internal.clone(),
        }
    }
}

/// The kinds of items that a tenant has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Route,
    /// Its `spec` is the document itself.
    Api,
}

/// The routes of one item that signalbox sent, as if its tenant had the host. Whether it has is not
/// looked at here.
pub fn read_item(
    defaults: &Defaults,
    around: &Around,
    kind: Kind,
    (tenant, name): (&str, &str),
    spec: &Value,
) -> Result<Vec<Route>, String> {
    // Nothing of this process's environment may get into what a tenant wrote.
    let nothing = |_: &str| None;
    let mut check = Check::new(&nothing);
    let host = spec["host"].as_str().unwrap_or_default();
    let host = host.to_ascii_lowercase();
    let hosts = BTreeMap::from([(host, tenant.to_string())]);
    let shared = Shared {
        tenant,
        hosts: &hosts,
        domain: None,
        around,
        defaults: *defaults,
    };
    check.short_name("name", name);
    // Not written by the tenant: which version there is of each function.
    let mut spec = spec.clone();
    let versions = spec
        .as_object_mut()
        .and_then(|spec| spec.remove("versions"));
    let mut routes = Vec::new();
    match kind {
        Kind::Route => {
            let raw: RouteFile = serde_json::from_value(spec).map_err(|p| p.to_string())?;
            let (route, _) = shared.written(&mut check, "route", name, raw);
            routes.push(route);
        }
        Kind::Api => {
            let raw: ApiFile = serde_json::from_value(spec).map_err(|p| p.to_string())?;
            let text = raw.spec.clone();
            routes = shared.api(&mut check, "api", name, &raw, &text, &mut Vec::new());
            for route in &mut routes {
                route.item = format!("apis.{name}");
            }
        }
    }
    for route in &mut routes {
        if let (Some(cache), Some(versions)) = (&mut route.cache, &versions) {
            cache.version = versions[&route.to].as_u64();
        }
    }
    check.finish(routes).map_err(|errors| errors.to_string())
}

/// What a tenant wrote under one name: a route, or an API with all of its routes.
struct Item {
    /// As in `Route`.
    name: String,
    at: String,
    /// What is served in its place if it is wrong and was not there before.
    place: Option<Route>,
    routes: Vec<Route>,
    problems: Vec<String>,
}

impl Item {
    fn new(
        name: String,
        at: String,
        place: Option<Route>,
        check: Check,
        routes: Vec<Route>,
    ) -> Self {
        let problems = check.finish(()).err().map_or(Vec::new(), |errors| errors.0);
        Self {
            name,
            at,
            place,
            routes,
            problems,
        }
    }
}

/// All routes of a tenant. `before` is what was served for it until now.
fn together(items: Vec<Item>, before: Vec<Route>, problems: &mut Vec<String>) -> Vec<Route> {
    let mut routes: Vec<Route> = Vec::new();
    let mut wrong = Vec::new();
    let mut disagree = false;
    for mut item in items {
        if item.problems.is_empty() {
            // Otherwise the order in the file would decide, which nobody sees.
            let other = item
                .routes
                .iter()
                .find_map(|route| clashing(&routes, route));
            let Some(other) = other else {
                routes.append(&mut item.routes);
                continue;
            };
            let problem = format!("{}: fits the same requests as `{}`", item.at, other.name);
            item.problems.push(problem);
            disagree = true;
        }
        problems.append(&mut item.problems);
        wrong.push(item);
    }
    for item in wrong {
        let same = |route: &&Route| route.item == item.name;
        let old: Vec<Route> = before.iter().filter(same).cloned().collect();
        let old = match old.is_empty() {
            true => item.place.into_iter().collect(),
            false => {
                disagree |= old.iter().any(|route| clashing(&routes, route).is_some());
                old
            }
        };
        let fitting = old.into_iter();
        let fitting: Vec<Route> = fitting
            .filter(|route| clashing(&routes, route).is_none())
            .collect();
        routes.extend(fitting);
    }
    // Which of two is meant is not for gatehouse to say, so nothing of the tenant changes.
    match disagree && !before.is_empty() {
        true => before,
        false => routes,
    }
}

pub(crate) fn clashing<'a>(routes: &'a [Route], one: &Route) -> Option<&'a Route> {
    routes.iter().find(|other| route::clash(other, one))
}

/// Whether the paths of an API's document can come after it.
fn is_prefix(path: &str) -> bool {
    path.is_empty() || path.starts_with('/') && !path.ends_with('/') && route::is_plain(path)
}

fn access(check: &mut Check, at: &str, raw: Option<AccessFile>, around: &Around) -> Access {
    let field = format!("{at}.access");
    let problem = match raw {
        Some(AccessFile::Word(word)) => match word.as_str() {
            "public" => return Access::Public,
            "function" => return Access::Function,
            "key" => return Access::Key,
            "stationmaster" => {
                if !around.stationmaster {
                    check.fail(&field, "needs the `stationmaster` section");
                }
                return Access::Stationmaster;
            }
            _ => "is not one of these",
        },
        Some(AccessFile::Map(AccessMap {
            authorizer: Some(raw),
            jwt: None,
        })) => return Access::Authorizer(authorizer(check, &field, raw)),
        Some(AccessFile::Map(AccessMap {
            authorizer: None,
            jwt: Some(raw),
        })) => match jwt(check, &format!("{field}.jwt"), raw, &around.internal) {
            Some(jwt) => return Access::Jwt(jwt),
            // It was said why.
            None => return Access::Stationmaster,
        },
        Some(AccessFile::Map(_)) => "is not one of these",
        None => "is missing",
    };
    let choices =
        "`public`, `function`, `stationmaster`, `key`, `{ authorizer: … }` or `{ jwt: … }`";
    check.fail(&field, &format!("{problem}; write {choices}"));
    Access::Stationmaster
}

fn jwt(check: &mut Check, at: &str, raw: JwtFile, internal: &[Origin]) -> Option<Jwt> {
    let field = format!("{at}.issuer");
    let issuer = match raw.issuer.parse::<Issuer>() {
        Ok(issuer) => Some(issuer),
        Err(problem) => {
            check.fail(&field, &problem);
            None
        }
    };
    let origin = issuer.as_ref().and_then(Issuer::origin);
    if origin.is_some_and(|origin| !origin.is_https() && !internal.contains(&origin)) {
        check.fail(&field, "must start with https://");
    }
    if raw.audience.is_empty() {
        check.fail(&format!("{at}.audience"), "is empty");
    }
    // As in RFC 6749, which lets them be listed in one text.
    let is_scope = |scope: &String| {
        let plain = |b: u8| b.is_ascii_graphic() && !b"\"\\".contains(&b);
        !scope.is_empty() && scope.bytes().all(plain)
    };
    if let Some(scopes) = &raw.scopes {
        if scopes.is_empty() || !scopes.iter().all(is_scope) {
            let problem = "must name scopes such as orders.write, or be left out";
            check.fail(&format!("{at}.scopes"), problem);
        }
    }
    if let Some(require) = &raw.require {
        let at = format!("{at}.require");
        if require.is_empty() {
            check.fail(&at, "must name a claim, or be left out");
        }
        for (claim, values) in require {
            let simple =
                |value: &Value| value.is_string() || value.is_boolean() || value.is_number();
            if values.is_empty() || !values.iter().all(simple) {
                let problem = "must list the values that are right, such as [admins]";
                check.fail(&format!("{at}.{claim}"), problem);
            }
        }
    }
    Some(Jwt {
        issuer: issuer?,
        audience: raw.audience,
        scopes: raw.scopes.unwrap_or_default(),
        require: raw.require.unwrap_or_default(),
    })
}

fn authorizer(check: &mut Check, access: &str, raw: AuthorizerFile) -> Authorizer {
    let at = format!("{access}.authorizer");
    check.short_name(&format!("{at}.function"), &raw.function);
    let field = format!("{at}.identity");
    if raw.identity.as_ref().is_some_and(Vec::is_empty) {
        check.fail(&field, "must name a header, or be left out");
    }
    let identity: Vec<String> = raw
        .identity
        .unwrap_or_default()
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    for name in &identity {
        if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
            check.fail(&field, &format!("`{name}` is not the name of a header"));
        } else if !forward::passed_on(name) {
            let problem = format!("`{name}` is not passed on, so it cannot say who calls");
            check.fail(&field, &problem);
        }
    }
    let field = format!("{at}.keep");
    let keep = check.value(&field, raw.keep, Duration::ZERO, duration);
    if keep > Duration::from_secs(300) {
        check.fail(&field, "must be at most 5m");
    }
    if !keep.is_zero() && identity.is_empty() {
        check.fail(
            &field,
            "needs `identity`, which tells one caller from another",
        );
    }
    let field = format!("{at}.timeout");
    let timeout = check.value(&field, raw.timeout, Duration::from_secs(5), duration);
    if timeout.is_zero() {
        check.fail(&field, "must be longer than zero");
    }
    Authorizer {
        function: raw.function,
        identity,
        keep,
        timeout,
    }
}

/// What all routes of a tenant are made with.
struct Shared<'a> {
    tenant: &'a str,
    hosts: &'a BTreeMap<String, String>,
    domain: Option<&'a str>,
    around: &'a Around,
    defaults: Defaults,
}

impl Shared<'_> {
    fn owns(&self, host: &str) -> bool {
        self.hosts
            .get(host)
            .is_some_and(|owner| owner == self.tenant)
            || self
                .domain
                .is_some_and(|domain| host == format!("{}.{domain}", self.tenant))
    }

    /// What keeps the place of an item that cannot be served, so that its requests fall to no other.
    fn place(&self, item: &str, host: &str, path: &str, below: bool) -> Option<Route> {
        let host = host.to_ascii_lowercase();
        self.owns(&host).then(|| Route {
            tenant: self.tenant.to_string(),
            name: item.rsplit('.').next().unwrap_or_default().to_string(),
            item: item.to_string(),
            host,
            path: path.to_string(),
            below,
            methods: None,
            to: String::new(),
            event: None,
            access: Access::Public,
            allow_from: Vec::new(),
            rate: self.defaults.rate,
            cors: None,
            timeout: self.defaults.timeout,
            concurrency: self.defaults.concurrency,
            stream: false,
            cache: None,
            operation: None,
            own: Some(Own::Unavailable),
        })
    }

    /// A route as written, and what keeps its place if something is wrong with it.
    fn written(
        &self,
        check: &mut Check,
        at: &str,
        name: &str,
        raw: RouteFile,
    ) -> (Route, Option<Route>) {
        let (path, below) = match raw.path.strip_suffix("/*") {
            Some(path) => (path.to_string(), true),
            None => (raw.path.clone(), false),
        };
        let plain = raw.path.starts_with('/') && route::is_plain(&path);
        if !plain {
            let problem = "must be a path such as /orders, or end in /*";
            check.fail(&format!("{at}.path"), problem);
        }
        let item = format!("routes.{name}");
        let place = plain.then(|| self.place(&item, &raw.host, &path, below));
        let mut route = self.route(check, at, name.to_string(), raw);
        (route.path, route.below, route.item) = (path, below, item);
        (route, place.flatten())
    }

    /// A route as written, but for its path, which the caller sets.
    fn route(&self, check: &mut Check, at: &str, name: String, raw: RouteFile) -> Route {
        let tenant = self.tenant;
        let does = [raw.to.is_some(), raw.event.is_some(), raw.channel.is_some()];
        if does.iter().filter(|is_there| **is_there).count() != 1 {
            check.fail(at, "needs either `to`, `event` or `channel`");
        }
        if let Some(to) = &raw.to {
            check.short_name(&format!("{at}.to"), to);
        }
        let to = raw.to.unwrap_or_default();
        if raw.event.is_some() && !self.around.pointsman {
            check.fail(&format!("{at}.event"), "needs the `pointsman` section");
        }
        if raw.event.is_some() && raw.stream {
            let problem = "goes with `to`: an event has no answer to stream";
            check.fail(&format!("{at}.stream"), problem);
        }
        let event = raw.event.map(|raw| event(check, at, raw));
        let access = access(check, at, raw.access, self.around);
        let host = raw.host.to_ascii_lowercase();
        if !self.owns(&host) {
            check.fail(&format!("{at}.host"), "is not a host of this tenant");
        }
        let is_other = raw.stream || event.is_some() || raw.channel.is_some();
        let cache = raw.cache.map(|raw| {
            let open = matches!(access, Access::Public | Access::Function);
            if is_other || !open {
                let problem =
                    "is only for routes that anyone may call, without `stream`, `event` or `channel`";
                check.fail(&format!("{at}.cache"), problem);
            }
            cache(check, at, raw)
        });
        let own = raw.channel.as_ref().map(|word| {
            for (field, is_there) in [
                ("stream", raw.stream),
                ("methods", raw.methods.is_some()),
                ("timeout", raw.timeout.is_some()),
                ("concurrency", raw.concurrency.is_some()),
            ] {
                if is_there {
                    let problem = "does not go with `channel`, which calls no function";
                    check.fail(&format!("{at}.{field}"), problem);
                }
            }
            Own::Channel(channel(check, at, word, &access, self.around))
        });
        let methods = match own {
            Some(_) => Some(vec![Method::GET]),
            None => raw.methods.map(|methods| methods_of(check, at, methods)),
        };
        // Whoever only looks at an address makes no event.
        let methods = methods.or_else(|| event.is_some().then(|| vec![Method::POST]));
        let field = format!("{at}.timeout");
        let timeout = check.value(&field, raw.timeout, self.defaults.timeout, duration);
        if timeout.is_zero() {
            check.fail(&field, "must be longer than zero");
        }
        let concurrency = raw.concurrency.unwrap_or(self.defaults.concurrency);
        if concurrency == 0 {
            check.fail(&format!("{at}.concurrency"), "must be at least 1");
        }
        let allow_from = raw.allow_from.map(|raw| {
            let field = format!("{at}.allow_from");
            if raw.is_empty() {
                check.fail(&field, "must name an address, or be left out");
            }
            networks(check, &field, &raw)
        });
        let cors = raw.cors.map(|raw| cors(check, at, raw));
        let rate = rate(check, at, raw.rate, self.defaults.rate);
        Route {
            tenant: tenant.to_string(),
            name,
            item: String::new(),
            host,
            path: String::new(),
            below: false,
            methods,
            to,
            event,
            access,
            allow_from: allow_from.unwrap_or_default(),
            rate,
            cors,
            timeout,
            concurrency,
            stream: raw.stream,
            cache,
            operation: None,
            own,
        }
    }

    /// A route for each operation of the API's document.
    fn api(
        &self,
        check: &mut Check,
        at: &str,
        api: &str,
        raw: &ApiFile,
        text: &str,
        notes: &mut Vec<String>,
    ) -> Vec<Route> {
        let mut routes = Vec::new();
        let prefix = raw.path.as_deref().unwrap_or_default();
        if !is_prefix(prefix) {
            check.fail(&format!("{at}.path"), "must be a path such as /catalog");
        }
        let field = format!("{at}.spec");
        let document = Document::read(text, prefix);
        for problem in &document.problems {
            check.fail(&field, problem);
        }
        if !document.described.is_empty() {
            let all: Vec<&str> = document.described.iter().map(String::as_str).collect();
            let all = all.join(", ");
            notes.push(format!("{}/{api}: only describes: {all}", self.tenant));
        }
        for found in document.operations {
            let at = format!("{at}.{}", found.at);
            let mut fields = found.extension;
            let Some(function) = fields.remove("function") else {
                check.fail(&format!("{at}.x-marshalyard"), "needs `function`");
                continue;
            };
            fields.insert("to".into(), function);
            fields.insert("host".into(), raw.host.clone().into());
            fields.insert("path".into(), "/".into());
            fields.insert("methods".into(), vec![found.method.as_str()].into());
            let raw: RouteFile = match serde_json::from_value(fields.into()) {
                Ok(raw) => raw,
                Err(problem) => {
                    check.fail(&format!("{at}.x-marshalyard"), &problem.to_string());
                    continue;
                }
            };
            let name = format!("{api}.{}", found.id);
            let mut route = self.route(check, &format!("{at}.x-marshalyard"), name, raw);
            if found.secured && route.access == Access::Public {
                let problem = "`security` promises a login, and `access: public` asks for none";
                check.fail(&at, problem);
            }
            route.path = found.path;
            route.operation = Some(Arc::new(found.operation));
            add(check, &mut routes, &at, route);
        }
        let Some(path) = &raw.publish else {
            return routes;
        };
        let field = format!("{at}.publish");
        if !path.starts_with('/') || path.ends_with('/') || !route::is_plain(path) {
            check.fail(&field, "must be a path such as /openapi.json");
            return routes;
        }
        let fields = serde_json::json!({
            "host": raw.host, "to": "document", "access": "public",
            "path": "/", "methods": ["GET", "HEAD"],
        });
        let Ok(fields) = serde_json::from_value::<RouteFile>(fields) else {
            check.fail(&field, "cannot be served");
            return routes;
        };
        // No operation can have `~` in its name.
        let mut route = self.route(check, &field, format!("{api}~document"), fields);
        route.to.clear();
        route.path = format!("{prefix}{path}");
        route.own = Some(Own::Document(document.public.into()));
        add(check, &mut routes, &field, route);
        routes
    }
}

fn add(check: &mut Check, routes: &mut Vec<Route>, at: &str, route: Route) {
    // Otherwise the order in the file would decide, which nobody sees.
    if let Some(other) = clashing(routes, &route) {
        let problem = format!("fits the same requests as `{}`", other.name);
        check.fail(at, &problem);
    }
    routes.push(route);
}

fn networks(check: &mut Check, field: &str, texts: &[String]) -> Vec<Network> {
    let all = texts.iter().filter_map(|text| {
        let network = Network::parse(text);
        if network.is_none() {
            let problem = format!("`{text}` is not an address or a network such as 10.0.0.0/8");
            check.fail(field, &problem);
        }
        network
    });
    all.collect()
}

fn rate(check: &mut Check, at: &str, raw: Option<RateFile>, base: Rate) -> Rate {
    let raw = raw.unwrap_or_default();
    let field = format!("{at}.rate.per_client");
    let per_client = check.value(&field, raw.per_client, base.per_client, limit);
    let field = format!("{at}.rate.all");
    let all = check.value(&field, raw.all, base.all, limit);
    Rate { per_client, all }
}

fn cors(check: &mut Check, at: &str, raw: CorsFile) -> Cors {
    let origins: Vec<String> = raw
        .origins
        .iter()
        .map(|origin| origin.to_ascii_lowercase())
        .collect();
    let field = format!("{at}.cors.origins");
    if origins.is_empty() {
        check.fail(&field, "must name an origin, or `cors` be left out");
    }
    for origin in &origins {
        let address = ["https://", "http://"]
            .iter()
            .find_map(|scheme| origin.strip_prefix(scheme));
        let valid = |c: char| c.is_ascii_alphanumeric() || "-.:[]".contains(c);
        let good = address.is_some_and(|a| !a.is_empty() && a.chars().all(valid));
        if !good && origin != "*" {
            let problem = format!("`{origin}` is not an origin such as https://shop.example, or *");
            check.fail(&field, &problem);
        }
    }
    // Any page could then act as whoever is signed in.
    if raw.credentials && origins.iter().any(|origin| origin == "*") {
        check.fail(&field, "cannot be `*` together with `credentials`");
    }
    for header in &raw.headers {
        if http::HeaderName::from_bytes(header.as_bytes()).is_err() {
            let problem = format!("`{header}` is not the name of a header");
            check.fail(&format!("{at}.cors.headers"), &problem);
        }
    }
    let max_age = raw.max_age.map(|age| {
        let field = format!("{at}.cors.max_age");
        check.value(&field, Some(age), Duration::ZERO, duration)
    });
    Cors {
        origins,
        headers: raw.headers,
        credentials: raw.credentials,
        max_age,
    }
}

/// The longest that an answer may be kept.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn cache(check: &mut Check, at: &str, raw: CacheFile) -> Cache {
    let field = format!("{at}.cache.max");
    let max = check.value(&field, Some(raw.max), Duration::ZERO, duration);
    if max.is_zero() || max > DAY {
        check.fail(&field, "must be longer than zero, and at most a day");
    }
    let field = format!("{at}.cache.vary");
    if raw.vary.len() > 16 {
        check.fail(&field, "takes at most 16");
    }
    let vary = raw.vary.iter().filter_map(|name| {
        let found = name.parse::<HeaderName>().ok();
        let found = found.filter(|name| forward::passed_on(name.as_str()));
        if found.is_none() {
            check.fail(
                &field,
                &format!("`{name}` is not a header that a function gets"),
            );
        }
        // Each person would have an answer of their own here, and one mistake is enough to mix them.
        if found == Some(AUTHORIZATION) || found == Some(COOKIE) {
            let problem = format!("`{name}` is about a person, and their answers are not kept");
            check.fail(&field, &problem);
        }
        found
    });
    let vary = vary.collect();
    Cache {
        max,
        vary,
        version: None,
    }
}

/// What gatehouse, or the event's format, says already. The last are for what comes later.
const TAKEN: [&str; 16] = [
    "specversion",
    "id",
    "source",
    "type",
    "time",
    "subject",
    "datacontenttype",
    "dataschema",
    "data",
    "caller",
    "user",
    "userissuer",
    "context",
    "traceparent",
    "tracestate",
    "apikey",
];

fn channel(check: &mut Check, at: &str, word: &str, access: &Access, around: &Around) -> Channel {
    let field = format!("{at}.channel");
    if !around.stationmaster {
        // Without it nobody could say who sends the events.
        check.fail(&field, "needs the `stationmaster` section");
    }
    if *access == Access::Key {
        // A browser cannot send it there, and who listens would go on after the key is gone.
        check.fail(&field, "does not go with `access: key`");
    }
    match word {
        "all" => Channel::All,
        "own" => {
            if !matches!(access, Access::Authorizer(_) | Access::Jwt(_)) {
                let problem =
                    "`own` needs `access` with `jwt` or an `authorizer`, which say who listens";
                check.fail(&field, problem);
            }
            Channel::Own
        }
        _ => {
            let problem = "must be `all`, or `own` for the events whose subject is the user";
            check.fail(&field, problem);
            Channel::Own
        }
    }
}

fn event(check: &mut Check, at: &str, raw: EventFile) -> Event {
    let plain = |b: u8| b.is_ascii_graphic() && !b"\"%".contains(&b);
    if !(1..=255).contains(&raw.kind.len()) || !raw.kind.bytes().all(plain) {
        let problem = "must be 1 to 255 ASCII characters, without spaces, quotes and %";
        check.fail(&format!("{at}.event.type"), problem);
    }
    if raw.keep_headers.len() > 16 {
        check.fail(&format!("{at}.event.keep_headers"), "takes at most 16");
    }
    let mut keep_headers: Vec<(HeaderName, HeaderName)> = Vec::new();
    for (header, attribute) in raw.keep_headers {
        let at = format!("{at}.event.keep_headers.{header}");
        let name = HeaderName::from_bytes(header.as_bytes());
        let Ok(name) = name else {
            check.fail(&at, "is not a header");
            continue;
        };
        if !forward::passed_on(name.as_str()) {
            check.fail(&at, "is removed from every request");
        }
        // pointsman writes events to its disk, and sends them to all that subscribe.
        if ["authorization", "cookie"].contains(&name.as_str()) {
            check.fail(&at, "may not be stored; an authorizer can look at it");
        }
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !(1..=20).contains(&attribute.len()) || !attribute.bytes().all(plain) {
            let problem = "its attribute must be 1 to 20 lowercase letters and digits";
            check.fail(&at, problem);
            continue;
        }
        if TAKEN.contains(&attribute.as_str()) {
            check.fail(&at, &format!("`{attribute}` is set by gatehouse"));
        }
        let Ok(attribute) = HeaderName::try_from(format!("ce-{attribute}")) else {
            continue;
        };
        let same = |(one, other): &(HeaderName, HeaderName)| *one == name || *other == attribute;
        if keep_headers.iter().any(same) {
            check.fail(&at, "is there twice, or its attribute is");
        }
        keep_headers.push((name, attribute));
    }
    Event {
        kind: raw.kind,
        keep_headers,
    }
}

fn methods_of(check: &mut Check, at: &str, names: Vec<String>) -> Vec<Method> {
    let field = format!("{at}.methods");
    if names.is_empty() {
        check.fail(&field, "must name a method, or be left out");
    }
    let methods = names.iter().filter_map(|name| {
        let upper = !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase());
        let method = upper.then(|| Method::from_bytes(name.as_bytes()).ok());
        let method = method.flatten().filter(|method| *method != Method::CONNECT);
        if method.is_none() {
            check.fail(&field, &format!("`{name}` is not a method such as GET"));
        }
        method
    });
    methods.collect()
}

pub(crate) fn is_host(text: &str) -> bool {
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.';
    (1..=253).contains(&text.len())
        && text.chars().all(valid)
        && text.split('.').all(|label| !label.is_empty())
}
