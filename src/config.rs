//! gatehouse's config file.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use http::{Method, Uri};
use serde::Deserialize;
pub use telegraph::config::Errors;
use telegraph::config::{
    address, duration, parse, size, Check, Logbook, LogbookFile, StationmasterFile, Tracing,
    TracingFile,
};
use telegraph::guard::Settings;

use crate::route;

#[derive(Debug, Clone)]
pub struct Config {
    pub server: Server,
    pub roundhouse: Roundhouse,
    pub routes: Vec<Route>,
    /// Where its key is kept, and the copy of the policies.
    pub storage: PathBuf,
    /// Who says who may call. Without it, only open routes are possible.
    pub stationmaster: Option<Settings>,
    /// Where its lines go, besides standard error.
    pub logbook: Option<Logbook>,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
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
    pub access: Access,
    pub timeout: Duration,
    pub concurrency: u32,
}

/// Who may call a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Anyone.
    Public,
    /// Anyone, as far as gatehouse is concerned: the function checks.
    Function,
    /// Whom stationmaster's policies let.
    Stationmaster,
}

impl Access {
    pub fn name(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Function => "function",
            Self::Stationmaster => "stationmaster",
        }
    }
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoundhouseFile {
    url: String,
    token: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsFile {
    timeout: Option<String>,
    concurrency: Option<u32>,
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
    routes: BTreeMap<String, RouteFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteFile {
    host: String,
    path: String,
    methods: Option<Vec<String>>,
    to: String,
    /// Has to be written: a forgotten line must not make something public.
    access: Option<String>,
    timeout: Option<String>,
    concurrency: Option<u32>,
}

/// Reads a config. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    let file: File = parse(text)?;
    let mut check = Check::new(env);

    let raw = file.server;
    let default = |port| SocketAddr::from(([0, 0, 0, 0], port));
    let behind = raw.behind.iter().filter_map(|text| {
        let network = Network::parse(text);
        if network.is_none() {
            let problem = format!("`{text}` is not an address or a network such as 10.0.0.0/8");
            check.fail("server.behind", &problem);
        }
        network
    });
    let behind = behind.collect();
    let max_concurrency = raw.max_concurrency.unwrap_or(256);
    if !(2..=10_000).contains(&max_concurrency) {
        check.fail("server.max_concurrency", "must be from 2 to 10000");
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

    let connected = file.stationmaster.is_some();
    let stationmaster = check.stationmaster(file.stationmaster);
    let logbook = file.logbook.and_then(|raw| check.logbook(raw));
    let default = PathBuf::from("/var/lib/gatehouse");
    let storage = check.value("storage.path", file.storage.path, default, |text| {
        Ok(PathBuf::from(text))
    });

    let timeout = check.value(
        "defaults.timeout",
        file.defaults.timeout,
        Duration::from_secs(30),
        duration,
    );
    let concurrency = file.defaults.concurrency.unwrap_or(32);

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

    let mut routes: Vec<Route> = Vec::new();
    for (tenant, file) in file.tenants {
        check.short_name(&format!("tenants.{tenant}"), &tenant);
        for (name, raw) in file.routes {
            let at = format!("tenants.{tenant}.routes.{name}");
            check.short_name(&at, &name);
            check.short_name(&format!("{at}.to"), &raw.to);
            let field = format!("{at}.access");
            let access = match raw.access.as_deref() {
                Some("function") => Access::Function,
                Some("stationmaster") => {
                    if !connected {
                        check.fail(&field, "needs the `stationmaster` section");
                    }
                    Access::Stationmaster
                }
                Some("public") => Access::Public,
                other => {
                    let problem = match other {
                        None => "is missing",
                        Some(_) => "is not one of these",
                    };
                    let choices = "`public`, `function` or `stationmaster`";
                    check.fail(&field, &format!("{problem}; write {choices}"));
                    Access::Stationmaster
                }
            };
            let host = raw.host.to_ascii_lowercase();
            let own = hosts.get(&host) == Some(&tenant)
                || domain
                    .as_ref()
                    .is_some_and(|domain| host == format!("{tenant}.{domain}"));
            if !own {
                check.fail(&format!("{at}.host"), "is not a host of this tenant");
            }
            let (path, below) = match raw.path.strip_suffix("/*") {
                Some(path) => (path.to_string(), true),
                None => (raw.path.clone(), false),
            };
            if !raw.path.starts_with('/') || !route::is_plain(&path) {
                let problem = "must be a path such as /orders, or end in /*";
                check.fail(&format!("{at}.path"), problem);
            }
            let methods = raw
                .methods
                .map(|methods| methods_of(&mut check, &at, methods));
            let field = format!("{at}.timeout");
            let timeout = check.value(&field, raw.timeout, timeout, duration);
            if timeout.is_zero() {
                check.fail(&field, "must be longer than zero");
            }
            let concurrency = raw.concurrency.unwrap_or(concurrency);
            if concurrency == 0 {
                check.fail(&format!("{at}.concurrency"), "must be at least 1");
            }
            let route = Route {
                tenant: tenant.clone(),
                name,
                host,
                path,
                below,
                methods,
                to: raw.to,
                access,
                timeout,
                concurrency,
            };
            // Otherwise the order in the file would decide, which nobody sees.
            if let Some(other) = routes.iter().find(|other| route::clash(other, &route)) {
                let problem = format!("fits the same requests as `{}`", other.name);
                check.fail(&at, &problem);
            }
            routes.push(route);
        }
    }
    let tracing = check.tracing(file.tracing);

    let config = url.map(|url| Config {
        server,
        roundhouse: Roundhouse { url, token },
        routes,
        tracing,
        storage,
        stationmaster,
        logbook,
    });
    match config {
        Some(config) => check.finish(config),
        // The mistake in the URL is among them.
        None => Err(check.finish(()).err().unwrap_or(Errors(Vec::new()))),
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

fn is_host(text: &str) -> bool {
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.';
    (1..=253).contains(&text.len())
        && text.chars().all(valid)
        && text.split('.').all(|label| !label.is_empty())
}
