//! Takes requests from clients, and calls roundhouse for them.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context as Task, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{
    ACCESS_CONTROL_REQUEST_METHOD, AGE, ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH,
    CONTENT_TYPE, HOST, ORIGIN, RETRY_AFTER, WWW_AUTHENTICATE,
};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use telegraph::access::Ask;
use telegraph::connection::Times;
use telegraph::deletion::Deletions;
use telegraph::guard::{component, Guard};
use telegraph::identity::{self, Identity, Name, SHORT};
use telegraph::issuer::Refused;
use telegraph::live::Live;
use telegraph::log;
use telegraph::secret;
use telegraph::server::{answer, operate, serve, Peer};
use telegraph::tenant::DEFAULT;
use telegraph::trace::{Active, Kind, Tracer};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{sleep, timeout, timeout_at, Instant};

use crate::authorizer::{self, Verdict};
use crate::cache::{self, Answer, Asking, Cache, Found, Key};
use crate::channel::{self, Channels, Event, Listening};
use crate::checker::{self, Checker};
use crate::config::{self, Access, Authorizer, Channel, Config, Network, Own, Route};
use crate::held::{Held, Room};
use crate::jwt::{self, Issuers, Jwt};
use crate::kept::Kept;
use crate::metrics::Metrics;
pub use crate::metrics::Reload;
use crate::openapi::{Misfit, Operation};
use crate::passing::{self, Passing};
use crate::rate::{self, Rates};
use crate::{browser, forward, later, route};

const CONNECTIONS: usize = 1024;
/// Each of pointsman's deliveries to a channel is a short one of its own, so that none waits for those.
const MANAGE_CONNECTIONS: usize = 128;
/// For the whole body of a request, and between two parts of it.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_PAUSE: Duration = Duration::from_secs(10);
/// How many bodies one client may be sending to one tenant.
const UPLOADS: u32 = 32;
/// How many requests of one tenant may be at routes that stream.
const STREAMS: u32 = 32;
/// How many may listen to channels: one client, those of one tenant, and all.
const LISTENERS: [u32; 3] = [10, 250, 500];
/// How long roundhouse is tried again, as when it restarts.
const REACH: Duration = Duration::from_secs(3);

const TRACE: HeaderName = HeaderName::from_static("gatehouse-trace");
const REFUSED: HeaderName = HeaderName::from_static("gatehouse-refused");
const ROUNDHOUSE_REFUSED: HeaderName = HeaderName::from_static("roundhouse-refused");
const ROUNDHOUSE_TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
/// How the answer of a function is wanted: as it is written, or else once it has ended well.
const ROUNDHOUSE_ANSWER: HeaderName = HeaderName::from_static("roundhouse-answer");
const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
/// What the cache did: RFC 9211.
const CACHE_STATUS: HeaderName = HeaderName::from_static("cache-status");
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");

type Problem = Box<dyn std::error::Error + Send + Sync>;
/// A body on its way to roundhouse: the client's, or none.
type Sent = Box<dyn Body<Data = Bytes, Error = Problem> + Send + Unpin>;

/// Where a program sends its key.
const API_KEY: &str = "x-api-key";
/// The most lines about one route in a minute, so that strangers cannot fill its tenant's log.
const LINES: u32 = 60;

/// What is served, and what is counted about it.
pub struct State {
    config: Live<Config>,
    /// Whether that is all. What signalbox says comes after the start.
    known: AtomicBool,
    metrics: Metrics,
    running: Arc<Running>,
    client: Client<HttpConnector, Sent>,
    tracer: Tracer,
    /// Who may call, and who gatehouse is. Only with stationmaster.
    guard: Option<Arc<Guard>>,
    deletions: Deletions,
    lines: Lines,
    rates: Rates,
    /// Authorizers that are being asked, counted apart from the requests that they let in.
    asking: Arc<Running>,
    kept: Kept,
    issuers: Issuers,
    /// Requests whose body is not there yet. They have no place among those that run.
    arriving: Arc<Running>,
    held: Held,
    cache: Cache,
    /// Requests that wait for another one's answer. They have no place among those that run.
    waiting: Arc<Running>,
    channels: Channels,
    /// Those who listen to them. They have no place among the requests that run.
    listening: Arc<Running>,
    /// Becomes true when gatehouse stops. Streams would keep it waiting.
    stopping: watch::Sender<bool>,
}

impl State {
    /// Serves `config` from now on. A change of an address or of tracing needs a restart.
    pub fn reload(&self, config: Config) {
        self.issuers.keep(&config);
        self.config.replace(config);
        self.known.store(true, Ordering::Release);
        self.channels.keep(&self.config.get());
    }

    /// For a config from a file: nobody says which functions have changed with it.
    pub fn forget(&self) {
        self.cache.forget_all();
    }

    /// Whether it knows what is served, or why not.
    pub fn readiness(&self) -> Result<(), String> {
        match self.known.load(Ordering::Acquire) {
            true => Ok(()),
            false => Err("signalbox has not said yet what is served".into()),
        }
    }

    /// Counts a reload once it is over, which is how one who asked for it sees that.
    pub fn reloaded(&self, how: Reload) {
        self.metrics.reloaded(how);
    }
}

pub struct Server {
    listener: TcpListener,
    manage: TcpListener,
    state: Arc<State>,
}

impl Server {
    pub async fn start(config: &Config) -> io::Result<Self> {
        let tracer = match &config.tracing {
            Some(tracing) => Tracer::start("gatehouse", env!("CARGO_PKG_VERSION"), tracing)?,
            None => Tracer::off(),
        };
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .build(connector);
        let issuers = Issuers::new(&config.server.allow_internal)?;
        let deletions = Deletions::default();
        let cache = Cache::default();
        let channels = Channels::default();
        let guard = match &config.stationmaster {
            Some(settings) => {
                std::fs::create_dir_all(&config.storage)?;
                let (storage, times) = (&config.storage, Times::default());
                let opened =
                    Guard::open_removing("gatehouse", settings, storage, times, &deletions).await;
                let (guard, follow) = opened?;
                tokio::spawn(follow);
                let removed = remove(deletions.clone(), cache.clone(), channels.clone());
                tokio::spawn(removed);
                Some(Arc::new(guard))
            }
            None => None,
        };
        Ok(Self {
            listener: TcpListener::bind(config.server.listen).await?,
            manage: TcpListener::bind(config.server.manage).await?,
            state: Arc::new(State {
                known: AtomicBool::new(config.signalbox.is_none()),
                config: Live::new(config.clone()),
                metrics: Metrics::default(),
                running: Arc::default(),
                client,
                tracer,
                guard,
                deletions,
                lines: Lines::default(),
                rates: Rates::default(),
                asking: Arc::default(),
                kept: Kept::default(),
                issuers,
                arriving: Arc::default(),
                held: Held::default(),
                cache,
                waiting: Arc::default(),
                channels,
                listening: Arc::default(),
                stopping: watch::Sender::new(false),
            }),
        })
    }

    /// Who gatehouse is to the other components. An operator tells stationmaster its public key.
    pub fn identity(&self) -> Option<Identity> {
        let guard = self.state.guard.as_ref()?;
        Some(guard.identity().clone())
    }

    /// For changing what is served while it runs.
    pub fn state(&self) -> Arc<State> {
        self.state.clone()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn manage_addr(&self) -> io::Result<SocketAddr> {
        self.manage.local_addr()
    }

    /// Accepts connections until `stop` completes, then returns once the requests already in
    /// progress have been answered. Streams are ended. Health and metrics are answered until then too.
    pub async fn run_until(self, stop: impl Future<Output = ()>) {
        let (done, is_done) = watch::channel(false);
        let state = self.state.clone();
        let manage = tokio::spawn(serve(
            self.manage,
            MANAGE_CONNECTIONS,
            async move {
                let mut is_done = is_done;
                let _ = is_done.wait_for(|done| *done).await;
            },
            move |request| {
                let state = state.clone();
                async move { operated(&state, request).await }
            },
        ));
        let state = self.state.clone();
        let stopping = self.state.clone();
        let stop = async move {
            stop.await;
            stopping.stopping.send_replace(true);
        };
        serve(self.listener, CONNECTIONS, stop, move |request| {
            let state = state.clone();
            async move { respond(state, request).await }
        })
        .await;
        self.state.tracer.flush().await;
        let _ = done.send(true);
        let _ = manage.await;
    }
}

/// Only answers of a tenant are kept here, and its routes in the file are not served once it is deleted.
async fn remove(deletions: Deletions, cache: Cache, channels: Channels) {
    loop {
        deletions.asked().await;
        for tenant in deletions.wanted() {
            cache.forget_tenant(&tenant);
            channels.forget_tenant(&tenant);
            deletions.done(&tenant);
        }
    }
}

/// How many lines were written about each route since when, and how many were left out.
#[derive(Default)]
struct Lines(Mutex<HashMap<String, (Instant, u32, u64)>>);

impl Lines {
    /// Whether one more may be written, and how many like it were not.
    fn another(&self, route: &str) -> Option<u64> {
        let mut all = lock(&self.0);
        let now = Instant::now();
        let new = || (now, 0, 0);
        let (since, written, left_out) = all.entry(route.to_string()).or_insert_with(new);
        if now.duration_since(*since) >= Duration::from_secs(60) {
            (*since, *written) = (now, 0);
        }
        if *written >= LINES {
            *left_out += 1;
            return None;
        }
        *written += 1;
        Some(std::mem::take(left_out))
    }
}

/// Why an answer of gatehouse's own was given, for the route's line and not for the client.
#[derive(Clone)]
struct Reason(String);

async fn operated(state: &State, request: Request<Incoming>) -> Response<Full<Bytes>> {
    if let Some((tenant, name)) = channel_at(request.uri().path()) {
        let (tenant, name) = (tenant.to_string(), name.to_string());
        let mut response = pass_on(state, &tenant, &name, request).await;
        let headers = response.headers_mut();
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
        return response;
    }
    // What a proxy asks before it gets a certificate for a name.
    if request.uri().path() == "/hosts" {
        let config = state.config.get();
        let query = request.uri().query().unwrap_or_default();
        let name = query
            .split('&')
            .find_map(|part| part.strip_prefix("domain="));
        let name = name.unwrap_or_default().to_ascii_lowercase();
        let served = config.hosts.get(&name);
        return match served.is_some_and(|tenant| !state.deletions.is_deleted(tenant)) {
            true => answer(StatusCode::OK, "ok"),
            false => answer(StatusCode::NOT_FOUND, "not served"),
        };
    }
    let metrics = || {
        state
            .metrics
            .render(state.guard.as_deref(), state.cache.size())
    };
    operate(&request, || state.readiness(), metrics)
        .unwrap_or_else(|| answer(StatusCode::NOT_FOUND, "not found"))
}

/// The tenant and the route of `/tenants/shop/channels/orders`, or of `/channels/orders` for the default one.
fn channel_at(path: &str) -> Option<(&str, &str)> {
    let (tenant, rest) = match path.strip_prefix("/tenants/") {
        Some(rest) => rest.split_once('/')?,
        None => (DEFAULT, path.strip_prefix('/')?),
    };
    let name = rest.strip_prefix("channels/")?;
    (!name.contains('/')).then_some((tenant, name))
}

/// Takes an event from pointsman for those who listen at a route.
async fn pass_on(
    state: &State,
    tenant: &str,
    name: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    if request.method() != Method::POST {
        return answer(StatusCode::METHOD_NOT_ALLOWED, "only POST is served");
    }
    let later = |text| answer(StatusCode::SERVICE_UNAVAILABLE, text);
    let Some(guard) = &state.guard else {
        return later("there is no stationmaster");
    };
    if let Err(problem) = state.readiness() {
        return later(&problem);
    }
    let (mut head, body) = request.into_parts();
    let trace = head.headers.get(TRACEPARENT);
    let trace = trace.and_then(|value| value.to_str().ok()?.split('-').nth(1));
    let trace = trace.map_or_else(log::trace_id, String::from);
    let caller = match guard.caller(&mut head.headers, false) {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let about = format!("gatehouse:{tenant}:route/{name}");
    let Ok(resource) = about.parse::<Name>() else {
        return answer(StatusCode::NOT_FOUND, "not found");
    };
    let ask = Ask {
        caller: &caller,
        action: "gatehouse:SendToChannel",
        resource: &resource,
        facts: &[],
    };
    if let Err(refusal) = guard.allow(&ask, Some(&trace)) {
        return refusal;
    }
    let config = state.config.get();
    let mut routes = config.routes.iter();
    let route = routes
        .find(|one| one.channel().is_some() && one.tenant == tenant && one.name == name)
        .filter(|_| !state.deletions.is_deleted(tenant));
    let Some(route) = route else {
        return answer(StatusCode::NOT_FOUND, "there is no such channel");
    };
    let body = match telegraph::server::read(body, channel::LARGEST, BODY_TIMEOUT).await {
        Ok(body) => body,
        Err(refusal) => return refusal,
    };
    let refused = |reason: &str| {
        // pointsman only says which status it got.
        let text = format!("an event could not be sent to those who listen: {reason}");
        warn(state, &about, &trace, &log::call_id(), text);
        answer(StatusCode::UNPROCESSABLE_ENTITY, reason)
    };
    let event = match Event::read(&head.headers, &body) {
        Ok(event) => event,
        Err(reason) => return refused(&reason),
    };
    if route.channel() == Some(Channel::Own) && !event.has_subject() {
        return refused("it has no subject, which says whose it is");
    }
    let passed = state.channels.send(route, &event);
    state.metrics.passed(&route.label(), passed.listeners);
    for _ in 0..passed.dropped {
        state.metrics.cut_off(&route.label());
    }
    answer(StatusCode::OK, &format!("sent to {}", passed.listeners))
}

/// The events of a route for one who listens, or why there are none.
fn listen(
    state: &State,
    route: &Route,
    channel: Channel,
    client: IpAddr,
    said: Option<Verdict>,
    record: &mut Record,
) -> Result<Response<Reply>, Box<Response<Reply>>> {
    let user = match said {
        Some(Verdict::Allowed { user, .. }) => user,
        _ => None,
    };
    if channel == Channel::Own && user.is_none() {
        return Err(no(403, "nobody said who the user is"));
    }
    let [one, tenant, all] = LISTENERS;
    let places = vec![
        (format!("client {}", rate::client(client)), one),
        (format!("{}/", route.tenant), tenant),
        (String::new(), all),
    ];
    let label = route.label();
    let Some(places) = state.listening.enter(places) else {
        return Err(Box::new(too_many(state, &label)));
    };
    let mut stopping = state.stopping.subscribe();
    let stop = async move {
        let _ = stopping.wait_for(|stopping| *stopping).await;
    };
    let user = user.as_ref().map(HeaderValue::as_bytes);
    let listening = state.channels.listen(route, user, stop);
    // What ends those who listen may have come since the request did, and did not see this one.
    let config = state.config.get();
    let mut routes = config.routes.iter();
    let is_there = routes.any(|now| now.label() == label && now.lets_in_as(route));
    if !is_there || state.deletions.is_deleted(&route.tenant) {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        return Err(Box::new(refuse(status, "unavailable", "try again")));
    }
    let mut response = Response::new(Reply {
        from: From::Channel(listening),
        record: None,
    });
    let headers = response.headers_mut();
    for (name, value) in [
        (CONTENT_TYPE, "text/event-stream"),
        (CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    record._places = places;
    Ok(response)
}

/// An answer of gatehouse's own: its status, and the fixed word that says why.
fn refuse(status: StatusCode, word: &'static str, text: &str) -> Response<Reply> {
    let mut response = answer(status, text).map(Reply::own);
    let headers = response.headers_mut();
    headers.insert(REFUSED, HeaderValue::from_static(word));
    response
}

async fn respond(state: Arc<State>, request: Request<Incoming>) -> Response<Reply> {
    let mut span = state.tracer.start_span("request", Kind::Server, None);
    let (trace, traceparent) = match &span {
        Some(span) => {
            let header = span.context().header();
            let trace = header.split('-').nth(1).unwrap_or_default().to_string();
            (trace, header)
        }
        // There is an ID without a collector too, which finds the lines in logbook.
        None => {
            let trace = log::trace_id();
            let header = format!("00-{trace}-{}-00", log::call_id());
            (trace, header)
        }
    };
    let mut response = handle(&state, request, &traceparent, &mut span).await;
    let status = response.status();
    if let Some(record) = &mut response.body_mut().record {
        record.status = Some(status.as_u16());
    } else {
        state.metrics.unrouted(status.as_u16());
    }
    if let Some(mut span) = span {
        span.number("http.response.status_code", status.as_u16().into());
        let failed = status.is_server_error();
        span.end(failed.then(|| format!("answered {}", status.as_u16())));
    }
    if let Ok(value) = HeaderValue::from_str(&trace) {
        response.headers_mut().insert(TRACE, value);
    }
    response
}

/// The name in `Host`, without its port.
fn host_of(headers: &HeaderMap) -> Option<String> {
    let mut all = headers.get_all(HOST).iter();
    let (Some(value), None) = (all.next(), all.next()) else {
        return None;
    };
    let value = value.to_str().ok()?;
    let name = match value.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => value,
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

async fn handle(
    state: &Arc<State>,
    request: Request<Incoming>,
    traceparent: &str,
    span: &mut Option<Active>,
) -> Response<Reply> {
    if state.readiness().is_err() {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        return refuse(status, "unavailable", "not ready yet");
    }
    // Held until the end, so that a reload changes nothing half way.
    let config = state.config.get();
    let (head, body) = request.into_parts();
    let invalid = |text| refuse(StatusCode::BAD_REQUEST, "invalid", text);
    if head.uri.scheme().is_some() || head.uri.authority().is_some() {
        return invalid("the request line takes a path");
    }
    let Some(host) = host_of(&head.headers) else {
        return invalid("one Host header is needed");
    };
    let path = head.uri.path();
    if !path.starts_with('/') || route::is_ambiguous(path) {
        return invalid("the path can be read in two ways");
    }
    // A browser asks before it sends some requests, about the method that it means to use.
    let asked = (head.method == Method::OPTIONS && head.headers.contains_key(ORIGIN))
        .then(|| head.headers.get(ACCESS_CONTROL_REQUEST_METHOD))
        .flatten()
        .and_then(|method| Method::from_bytes(method.as_bytes()).ok());
    let preflight = asked.filter(|method| {
        let found = route::find(&config.routes, &host, path, method);
        found.is_ok_and(|route| route.cors.is_some())
    });
    let method = preflight.as_ref().unwrap_or(&head.method);
    let route = match route::find(&config.routes, &host, path, method) {
        Ok(route) if state.deletions.is_deleted(&route.tenant) => {
            return refuse(StatusCode::NOT_FOUND, "no-route", "not found");
        }
        Ok(route) => route,
        Err(route::Missing::Route) => {
            return refuse(StatusCode::NOT_FOUND, "no-route", "not found");
        }
        Err(route::Missing::Method(allowed)) => {
            let status = StatusCode::METHOD_NOT_ALLOWED;
            let mut response = refuse(status, "method", "method not allowed");
            let allowed: Vec<&str> = allowed.iter().map(Method::as_str).collect();
            if let Ok(value) = HeaderValue::from_str(&allowed.join(", ")) {
                response.headers_mut().insert(ALLOW, value);
            }
            return response;
        }
    };
    let label = format!("{}/{}", route.tenant, route.name);
    if let Some(span) = span {
        span.rename(format!("request {label}"));
        span.text("gatehouse.route", label.as_str());
    }
    let origin = head.headers.get(ORIGIN).cloned();
    let is_preflight = preflight.is_some();
    let asked = Asked {
        host,
        label,
        traceparent,
        preflight,
    };
    let mut response = on_route(state, &config, route, asked, head, body).await;
    // The answer to a preflight says it all already.
    let answered = is_preflight && response.status() == StatusCode::NO_CONTENT;
    if let Some(cors) = route.cors.as_ref().filter(|_| !answered) {
        browser::mark(cors, origin.as_ref(), response.headers_mut());
    }
    response
}

/// What is known of a request once its route is found.
struct Asked<'a> {
    host: String,
    label: String,
    traceparent: &'a str,
    /// The method that a browser asks about, if that is all it does.
    preflight: Option<Method>,
}

async fn on_route(
    state: &Arc<State>,
    config: &Config,
    route: &Route,
    asked: Asked<'_>,
    mut head: http::request::Parts,
    body: Incoming,
) -> Response<Reply> {
    let Asked {
        host,
        label,
        traceparent,
        preflight,
    } = asked;
    state.metrics.started(&label);
    let event = log::call_id();
    let trace = traceparent.split('-').nth(1).unwrap_or_default();
    let about = format!("gatehouse:{}:route/{}", route.tenant, route.name);
    let mut record = Record {
        state: state.clone(),
        label: label.clone(),
        about: about.clone(),
        trace: trace.to_string(),
        event: event.clone(),
        status: None,
        started: Instant::now(),
        received: 0,
        sent: 0,
        _places: Vec::new(),
    };
    let Some(peer) = head.extensions.get::<Peer>() else {
        let text = "the caller has no address";
        let mut response = refuse(StatusCode::BAD_REQUEST, "invalid", text);
        response.body_mut().record = Some(record);
        return response;
    };
    let (client, trusted) = forward::client(peer.0.ip(), &head.headers, &config.server.behind);
    // Before anyone is asked who they are, so that guesses at a token are counted too.
    if let Some(mut response) = turned_down(state, route, &label, client) {
        say(state, &about, trace, &event, &response);
        response.body_mut().record = Some(record);
        return response;
    }
    if let (Some(method), Some(cors)) = (&preflight, &route.cors) {
        let mut response = Response::new(Reply::own(Full::default()));
        *response.status_mut() = StatusCode::NO_CONTENT;
        if let Some(origin) = head.headers.get(ORIGIN) {
            browser::mark(cors, Some(origin), response.headers_mut());
            browser::preflight(cors, origin, method, response.headers_mut());
        }
        response.body_mut().record = Some(record);
        return response;
    }
    let caller = match permitted(state, route, &mut head, &about, trace) {
        Ok(caller) => caller,
        Err(response) => {
            let mut response = *response;
            say(state, &about, trace, &event, &response);
            response.body_mut().record = Some(record);
            return response;
        }
    };
    let key = match &route.access {
        Access::Key => match key_of(state, config, route, &label, &head.headers) {
            Ok(key) => Some(key),
            Err(response) => {
                let mut response = *response;
                say(state, &about, trace, &event, &response);
                response.body_mut().record = Some(record);
                return response;
            }
        },
        _ => None,
    };
    if key.is_some() {
        forward::remove(&mut head.headers, |name| name == API_KEY);
    }
    let event_of = EventOf {
        route,
        host: &host,
        proto: proto_of(&head.headers, trusted),
        client: client.to_string(),
        traceparent,
    };
    let said = match &route.access {
        Access::Authorizer(authorizer) => {
            // Before it sees the request: nobody's token of ours may reach a function.
            identity::take(&mut head.headers, false);
            let asked = decide(state, config, authorizer, &event_of, &label, &head);
            let function = &authorizer.function;
            let by = format!("gatehouse:{}:authorizer/{function}", route.tenant);
            asked.await.map(|said| Some((by, said)))
        }
        Access::Jwt(jwt) => {
            let most = config.server.max_concurrency;
            let user = user_of(state, route, most, jwt, &label, &head.headers);
            let by = jwt.issuer.to_string();
            user.await.map(|said| Some((by, said)))
        }
        _ => Ok(None),
    };
    let said = match said {
        Ok(said) => said,
        Err(response) => {
            let mut response = *response;
            say(state, &about, trace, &event, &response);
            response.body_mut().record = Some(record);
            return response;
        }
    };
    // After that, so that strangers cannot use up what a route has for those who may call.
    if let Err(wait) = state.rates.take(&label, None, route.rate.all) {
        let mut response = too_fast(state, &label, wait);
        say(state, &about, trace, &event, &response);
        response.body_mut().record = Some(record);
        return response;
    }
    // Also where none is asked for: nobody's token of ours may reach the function.
    identity::take(&mut head.headers, false);
    if let Some(own) = &route.own {
        let mut response = match own {
            Own::Channel(channel) => {
                let said = said.map(|(_, said)| said);
                let listening = listen(state, route, *channel, client, said, &mut record);
                listening.unwrap_or_else(|response| {
                    say(state, &about, trace, &event, &response);
                    *response
                })
            }
            Own::Document(document) => {
                let mut response = Response::new(Reply::own(Full::new(document.clone())));
                let json = HeaderValue::from_static("application/json");
                response.headers_mut().insert(CONTENT_TYPE, json);
                response
            }
            Own::Unavailable => {
                let status = StatusCode::SERVICE_UNAVAILABLE;
                let mut response = refuse(status, "unavailable", "try again later");
                let reason = Reason("what is written for this path is wrong".into());
                response.extensions_mut().insert(reason);
                say(state, &about, trace, &event, &response);
                response
            }
        };
        response.body_mut().record = Some(record);
        return response;
    }
    let most = config.server.max_request_size;
    let too_large = || {
        let status = StatusCode::PAYLOAD_TOO_LARGE;
        closing(refuse(status, "too-large", "the body is too large"))
    };
    // Only who may call learns what the document asks for.
    let mut checker = None;
    if let Some(operation) = &route.operation {
        let has_body = !body.is_end_stream();
        match operation.check(&route.path, &head, has_body) {
            Ok(found) => checker = found.filter(|_| has_body),
            Err(misfit) => {
                let mut response = misfitting(misfit);
                say(state, &about, trace, &event, &response);
                response.body_mut().record = Some(record);
                return response;
            }
        }
    }
    let mut again = None;
    if let Some(rule) = &route.cache {
        let (key, asks) = match again_or_ask(state, route, rule, &event_of, &mut head, &body).await
        {
            Ok(asks) => asks,
            Err(response) => {
                let mut response = *response;
                if response.headers().contains_key(REFUSED) {
                    say(state, &about, trace, &event, &response);
                }
                response.body_mut().record = Some(record);
                return response;
            }
        };
        again = Some((rule, key, asks));
    }
    let mut event_id = event.clone();
    let mut handed = None;
    if let Some(to) = &route.event {
        match later::read(to, route, &head) {
            Ok(said) => {
                event_id = said.id.unwrap_or(event_id);
                handed = Some(said.headers);
            }
            Err(misfit) => {
                let mut response = misfitting(misfit);
                say(state, &about, trace, &event, &response);
                response.body_mut().record = Some(record);
                return response;
            }
        }
    }
    // A body is read before the request takes a place at the function. So whoever sends one slowly, or never
    // the end of it, keeps nobody else from the function.
    let max = config.server.max_concurrency;
    let has_body = !body.is_end_stream();
    let mut _room = None;
    let content = if body.size_hint().lower() > most as u64 {
        Err(Box::new(too_large()))
    } else if !has_body {
        Ok(Bytes::new())
    } else if state.running.is_full(&places_of(route, max)) {
        // It would be refused afterwards.
        Err(Box::new(too_many(state, &label)))
    } else {
        let upload = Upload {
            tenant: &route.tenant,
            client: rate::client(client),
            most,
            max,
        };
        match upload.read(state, body, &mut record.received).await {
            Ok((bytes, room)) => {
                _room = Some(room);
                Ok(bytes)
            }
            Err(None) => Err(Box::new(too_many(state, &label))),
            Err(Some(problem)) => Err(Box::new(body_refused(problem))),
        }
    };
    let content = content.and_then(|bytes| {
        if let Some(checker) = &checker {
            fits(route.operation.as_ref(), checker, &bytes)
                .map_err(|misfit| Box::new(misfitting(misfit)))?;
        }
        let places = state.running.enter(places_of(route, max));
        record._places = places.ok_or_else(|| Box::new(too_many(state, &label)))?;
        Ok(bytes)
    });
    let content = match content {
        Ok(content) => content,
        Err(response) => {
            let mut response = *response;
            say(state, &about, trace, &event, &response);
            response.body_mut().record = Some(record);
            return response;
        }
    };
    if let (Some(to), Some(said)) = (&route.event, handed) {
        // Only what is made here goes on, and what the route keeps.
        head.headers = HeaderMap::new();
        event_of.add(&mut head.headers, &event, &to.kind);
        if let Some(id) = later::encoded(event_id.as_bytes()) {
            head.headers.insert("ce-id", id);
        }
        head.headers.extend(said);
    } else {
        event_of.add(&mut head.headers, &event, "http.request");
    }
    if let Some((_, _, Asks::For(..))) = &again {
        // The answer is for others, too.
        head.headers.remove(FORWARDED_FOR);
    }
    if let Some(caller) = &caller {
        if let Ok(value) = HeaderValue::from_str(caller.as_str()) {
            head.headers.insert("ce-caller", value);
        }
    }
    if let Some(key) = key {
        if let Ok(value) = HeaderValue::from_str(&key.name) {
            head.headers.insert("ce-apikey", value);
        }
    }
    if let Some((by, said)) = said {
        tell(&mut head.headers, &by, said);
    }
    let sending = Sending {
        state,
        config,
        content,
        deadline: Instant::now() + route.timeout,
    };
    let mut response = if route.event.is_some() {
        later::encode(&mut head.headers, &["ce-user", "ce-context"]);
        if let Some((name, value)) = signed(state, &about, "pointsman") {
            head.headers.insert(name, value);
        }
        hand_over(sending, route, &head.headers, &event_id).await
    } else {
        sign(state, config, &about, &mut head.headers);
        if route.stream {
            let stream = HeaderValue::from_static("stream");
            head.headers.insert(ROUNDHOUSE_ANSWER, stream);
        }
        let method = head.method.clone();
        let response = call(sending, route, head).await;
        match again {
            Some((rule, key, asks)) => keep(state, route, rule, key, asks, &method, response).await,
            None => response,
        }
    };
    if response.headers().contains_key(REFUSED) {
        say(state, &about, trace, &event, &response);
    }
    response.body_mut().record = Some(record);
    response
}

/// Why the function is asked although its route has a cache.
enum Asks {
    /// Its answer is nobody's in particular. If there is one, others wait for it.
    For(Option<Asking>, HeaderMap),
    /// The request is no such one.
    Else(&'static str),
}

/// An answer that was kept, or else what to do with that of the function.
async fn again_or_ask(
    state: &State,
    route: &Route,
    rule: &config::Cache,
    event_of: &EventOf<'_>,
    head: &mut http::request::Parts,
    body: &Incoming,
) -> Result<(Key, Asks), Box<Response<Reply>>> {
    // First, as a client can have its own headers removed, and the key is of what the function gets.
    forward::request(&mut head.headers);
    let path = head.uri.path_and_query().map(PathAndQuery::as_str);
    let values = |name: &HeaderName| -> Vec<Vec<u8>> {
        let values = head.headers.get_all(name).iter();
        values.map(|value| value.as_bytes().to_vec()).collect()
    };
    let vary: Vec<_> = rule.vary.iter().map(values).collect();
    let of = (&route.name, &route.to, rule.version, event_of.proto, &vary);
    let place = (&route.tenant, event_of.host, path);
    let key = state.cache.key(&place, &(of, &rule.vary));
    let has_body = !body.is_end_stream();
    if let Err(why) = cache::may_answer(&head.method, &head.headers, has_body) {
        return Ok((key, Asks::Else(why)));
    }
    let label = format!("{}/{}", route.tenant, route.name);
    let until = Instant::now() + route.timeout;
    let (mut has_waited, mut is_over) = (false, false);
    let asking = loop {
        let mut over = match state.cache.find(key) {
            Found::Kept(kept) => {
                state.metrics.cached(&label);
                let how = match has_waited {
                    true => "fwd=miss; collapsed".to_string(),
                    false => format!("hit; ttl={}", kept.left().as_secs()),
                };
                return Err(Box::new(given(&kept, &head.headers, &how)));
            }
            Found::Missing(asking) => break Some(asking),
            // Its answer was not one to keep, so each asks for itself.
            Found::Asked(_) if is_over => break None,
            Found::Asked(over) => over,
        };
        let most = state.config.get().server.max_concurrency;
        let wanted = vec![
            (format!("{}/", route.tenant), most),
            (String::new(), most.saturating_mul(2)),
        ];
        let Some(_place) = state.waiting.enter(wanted) else {
            return Err(Box::new(too_many(state, &label)));
        };
        has_waited = true;
        let waited = timeout_at(until, over.wait_for(|over| *over)).await;
        // If not, whoever asked has left.
        is_over = match waited {
            Err(_) => return Err(Box::new(took_too_long())),
            Ok(said) => said.is_ok(),
        };
    };
    let client = std::mem::take(&mut head.headers);
    for name in &rule.vary {
        for value in client.get_all(name) {
            head.headers.append(name, value.clone());
        }
    }
    // As it is in the key, and not as the client wrote it.
    if let Ok(host) = HeaderValue::from_str(event_of.host) {
        head.headers.insert(HOST, host);
    }
    // What is kept is for both, and only the body is left out for `HEAD`.
    head.method = Method::GET;
    Ok((key, Asks::For(asking, client)))
}

/// An answer that was kept, for this client.
fn given(kept: &Answer, client: &HeaderMap, how: &str) -> Response<Reply> {
    let mut response = Response::new(Reply::own(Full::new(kept.body.clone())));
    *response.status_mut() = kept.status;
    *response.headers_mut() = kept.headers.clone();
    if kept.is_had(client) {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.body_mut() = Reply::own(Full::default());
        response.headers_mut().remove(CONTENT_LENGTH);
        response.headers_mut().remove(CONTENT_TYPE);
    }
    let age = HeaderValue::from(kept.age().as_secs());
    response.headers_mut().insert(AGE, age);
    tell_cache(&mut response, how);
    response
}

fn tell_cache(response: &mut Response<Reply>, how: &str) {
    if let Ok(value) = HeaderValue::from_str(&format!("gatehouse; {how}")) {
        response.headers_mut().append(CACHE_STATUS, value);
    }
}

/// Keeps what a function answered, if it says that this may be done.
async fn keep(
    state: &State,
    route: &Route,
    rule: &config::Cache,
    key: Key,
    asks: Asks,
    method: &Method,
    mut response: Response<Reply>,
) -> Response<Reply> {
    let (asking, client) = match asks {
        Asks::For(asking, client) => (asking, client),
        Asks::Else(why) => {
            let status = response.status();
            let is_done = status.is_success() || status.is_redirection();
            if !method.is_safe() && is_done {
                state.cache.forget(key);
            }
            tell_cache(&mut response, &format!("fwd={why}"));
            return response;
        }
    };
    let size = response.body().size_hint().exact();
    let is_small = size.is_some_and(|size| size <= cache::LARGEST);
    let make = Answer::from(response.status(), response.headers(), rule.max);
    let make = make.filter(|_| is_small);
    let (asking, make) = match (asking, make) {
        (Some(asking), Some(make)) => (asking, make),
        (asking, _) => {
            if let Some(asking) = asking {
                asking.done();
            }
            tell_cache(&mut response, "fwd=miss");
            return response;
        }
    };
    let body = match response.into_body().collect().await {
        Ok(body) => body.to_bytes(),
        Err(problem) => {
            let label = format!("{}/{}", route.tenant, route.name);
            state.metrics.cut_off(&label);
            let mut response = failed();
            let reason = Reason(format!("the answer broke off: {problem}"));
            response.extensions_mut().insert(reason);
            return response;
        }
    };
    let kept = Arc::new(make(body));
    asking.keep(&route.tenant, kept.clone());
    given(&kept, &client, "fwd=miss; stored")
}

fn misfitting((status, word, text): Misfit) -> Response<Reply> {
    let mut response = refuse(status, word, &text);
    response.extensions_mut().insert(Reason(text));
    response
}

/// The body of a request, before it is there.
struct Upload<'a> {
    tenant: &'a str,
    client: IpAddr,
    /// Its largest size.
    most: usize,
    /// `server.max_concurrency`.
    max: u32,
}

impl Upload<'_> {
    /// The whole body, and the room that it has until the request is done. It fails with no problem of its own
    /// if too many are under way.
    async fn read(
        self,
        state: &State,
        mut body: Incoming,
        received: &mut u64,
    ) -> Result<(Bytes, Room), Option<BodyProblem>> {
        let wanted = vec![
            (format!("{}/{}", self.tenant, self.client), UPLOADS),
            (format!("{}/", self.tenant), self.max),
            (String::new(), self.max.saturating_mul(2)),
        ];
        let _places = state.arriving.enter(wanted).ok_or(None)?;
        // All of it at once. Would each take a little and wait for more, they could wait for each other.
        let length = body.size_hint().upper();
        let length = length.and_then(|length| usize::try_from(length).ok());
        let length = length.unwrap_or(self.most).min(self.most);
        let room = state.held.room(self.tenant, self.client, length);
        let room = timeout(BODY_TIMEOUT, room).await;
        let room = room.map_err(|_| BodyProblem::NoRoom)?;
        let until = Instant::now() + BODY_TIMEOUT;
        let mut all = Vec::new();
        loop {
            let pause = (Instant::now() + BODY_PAUSE).min(until);
            let frame = timeout_at(pause, body.frame()).await;
            let Some(frame) = frame.map_err(|_| BodyProblem::TooSlow)? else {
                return Ok((all.into(), room));
            };
            let Ok(data) = frame.map_err(|_| BodyProblem::Broken)?.into_data() else {
                continue;
            };
            if data.len() > self.most - all.len() {
                return Err(Some(BodyProblem::TooLarge));
            }
            *received += data.len() as u64;
            all.extend_from_slice(&data);
        }
    }
}

fn fits(operation: Option<&Arc<Operation>>, checker: &Checker, body: &[u8]) -> Result<(), Misfit> {
    let bad = |text: String| (StatusCode::BAD_REQUEST, "invalid", text);
    // A body in parts may turn out to have none.
    if body.is_empty() {
        let missing = operation.and_then(|operation| operation.missing());
        return missing.map_or(Ok(()), Err);
    }
    let value = checker::parse(body).map_err(|what| bad(format!("body: {what}")))?;
    let checked = checker.check(&value);
    checked.map_err(|wrong| bad(format!("body{}", wrong.line())))
}

fn body_refused(problem: BodyProblem) -> Response<Reply> {
    let (status, word, text) = match problem {
        BodyProblem::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "the body is too large",
        ),
        BodyProblem::TooSlow => (
            StatusCode::REQUEST_TIMEOUT,
            "slow",
            "the body took too long",
        ),
        BodyProblem::NoRoom => (
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "too many bodies are held",
        ),
        BodyProblem::Broken => (
            StatusCode::BAD_REQUEST,
            "invalid",
            "the body could not be read",
        ),
    };
    closing(refuse(status, word, text))
}

/// The answer to a client that may not call this route now, or not at all.
fn turned_down(
    state: &State,
    route: &Route,
    label: &str,
    client: IpAddr,
) -> Option<Response<Reply>> {
    let listed = |network: &Network| network.contains(client);
    if !route.allow_from.is_empty() && !route.allow_from.iter().any(listed) {
        let status = StatusCode::FORBIDDEN;
        let mut response = refuse(status, "not-allowed", "not from this address");
        let reason = Reason(format!("{client} is not in `allow_from`"));
        response.extensions_mut().insert(reason);
        return Some(response);
    }
    let of = Some(rate::client(client));
    let wait = state.rates.take(label, of, route.rate.per_client).err()?;
    Some(too_fast(state, label, wait))
}

fn too_fast(state: &State, label: &str, wait: u64) -> Response<Reply> {
    state.metrics.limited(label);
    let status = StatusCode::TOO_MANY_REQUESTS;
    let mut response = refuse(status, "rate", "too many requests");
    let headers = response.headers_mut();
    headers.insert(RETRY_AFTER, HeaderValue::from(wait));
    response
}

/// Who calls, if the route asks, or the answer that refuses them.
fn permitted(
    state: &State,
    route: &Route,
    head: &mut http::request::Parts,
    about: &str,
    trace: &str,
) -> Result<Option<Name>, Box<Response<Reply>>> {
    if route.access != Access::Stationmaster {
        return Ok(None);
    }
    let unavailable = || {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        Box::new(refuse(status, "unavailable", "try again later"))
    };
    // A reload may bring such a route to a gatehouse that was started without stationmaster.
    let (Some(guard), Ok(resource)) = (&state.guard, about.parse::<Name>()) else {
        return Err(unavailable());
    };
    let caller = guard
        .caller(&mut head.headers, false)
        .map_err(turned_away)?;
    let source = format!("/gatehouse/{}/{}", route.tenant, route.name);
    let ask = Ask {
        caller: &caller,
        action: "gatehouse:CallRoute",
        resource: &resource,
        facts: &[
            ("http.method", head.method.as_str()),
            ("event.type", "http.request"),
            ("event.source", &source),
        ],
    };
    guard.allow(&ask, Some(trace)).map_err(|refusal| {
        let mut response = turned_away(refusal);
        let reason = format!(
            "{caller} may not gatehouse:CallRoute on {resource}; stationmaster's `explain` says why"
        );
        response.extensions_mut().insert(Reason(reason));
        response
    })?;
    Ok(Some(caller))
}

/// Whose key a request has, or the answer that refuses it.
fn key_of<'a>(
    state: &State,
    config: &'a Config,
    route: &Route,
    label: &str,
    headers: &HeaderMap,
) -> Result<&'a config::Key, Box<Response<Reply>>> {
    let mut all = headers.get_all(API_KEY).iter();
    let secret = match (all.next(), all.next()) {
        (Some(one), None) => one.to_str().unwrap_or_default(),
        (None, _) => return Err(no(401, "no key")),
        _ => return Err(no(401, "more than one key")),
    };
    let own = config.keys.get(&route.tenant);
    let key = own.and_then(|own| own.get(&secret::hash(secret)));
    let key = key.ok_or_else(|| no(401, "no such key"))?;
    if let Some(limit) = key.rate {
        // No route's label has a space.
        let of = format!("{} key {}", route.tenant, key.name);
        if let Err(wait) = state.rates.take(&of, None, limit) {
            let mut response = too_fast(state, label, wait);
            let reason = Reason(format!("the rate of the key `{}`", key.name));
            response.extensions_mut().insert(reason);
            return Err(Box::new(response));
        }
    }
    Ok(key)
}

/// telegraph's refusal, marked as ours.
fn turned_away(refusal: telegraph::server::Reply) -> Box<Response<Reply>> {
    let word = match refusal.status() {
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "not-allowed",
    };
    let mut response = refusal.map(Reply::own);
    let headers = response.headers_mut();
    headers.insert(REFUSED, HeaderValue::from_static(word));
    Box::new(response)
}

/// The token with which another component is called in the name of the route.
fn signed(state: &State, about: &str, to: &str) -> Option<(HeaderName, HeaderValue)> {
    let identity = state.guard.as_ref()?.identity();
    let route = about.parse::<Name>().ok()?;
    let token = identity.token(&route, &[&component(to).ok()?], SHORT);
    let value = HeaderValue::from_str(&token).ok()?;
    Some((identity::HEADER, value))
}

/// A line about the route, with the trace that its answer names.
fn say(state: &State, about: &str, trace: &str, event: &str, response: &Response<Reply>) {
    let word = response.headers().get(REFUSED);
    let word = word.and_then(|word| word.to_str().ok()).unwrap_or_default();
    let mut text = format!("answered {} ({word})", response.status().as_u16());
    if let Some(Reason(reason)) = response.extensions().get::<Reason>() {
        text = format!("{text}: {reason}");
    }
    warn(state, about, trace, event, text);
}

/// Unless there were many about this route lately.
fn warn(state: &State, about: &str, trace: &str, event: &str, mut text: String) {
    let Some(left_out) = state.lines.another(about) else {
        return;
    };
    if left_out > 0 {
        text = format!("{text}; {left_out} more like this were not written");
    }
    let line = log::Line {
        about,
        level: Some(log::Level::Warn),
        call: None,
        trace: Some(trace),
        event: Some(event),
        instance: None,
    };
    line.write(&text);
}

fn closing(mut response: Response<Reply>) -> Response<Reply> {
    let headers = response.headers_mut();
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Where roundhouse takes the request of a route.
fn target(url: &Uri, route: &Route, function: &str, uri: &Uri) -> Option<Uri> {
    let base = url.path().trim_end_matches('/');
    let tenant = match route.tenant.as_str() {
        DEFAULT => String::new(),
        tenant => format!("/tenants/{tenant}"),
    };
    let rest = uri.path_and_query().map_or("/", PathAndQuery::as_str);
    let target = format!("{base}{tenant}/functions/{function}{rest}");
    let mut parts = url.clone().into_parts();
    parts.path_and_query = Some(target.parse().ok()?);
    Uri::from_parts(parts).ok()
}

/// A request that is ready to go on.
struct Sending<'a> {
    state: &'a State,
    config: &'a Config,
    content: Bytes,
    deadline: Instant,
}

impl Sending<'_> {
    /// What `to`, a component, answers, or what the client gets in place of that.
    async fn send(
        self,
        to: &str,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
    ) -> Result<Response<Incoming>, Box<Response<Reply>>> {
        let again = || Full::new(self.content.clone()).map_err(|never| match never {});
        let send = send(self.state, method, uri, headers, again);
        let result = timeout_at(self.deadline, send).await;
        match result {
            Err(_) => Err(Box::new(took_too_long())),
            Ok(Err(problem)) => {
                let text = telegraph::client::describe(&problem);
                let (mut response, reason) = if problem.is_connect() {
                    let status = StatusCode::SERVICE_UNAVAILABLE;
                    let response = refuse(status, "unavailable", "try again later");
                    (response, format!("cannot reach {to}: {text}"))
                } else {
                    (failed(), format!("{to}: {text}"))
                };
                response.extensions_mut().insert(Reason(reason));
                Err(Box::new(response))
            }
            Ok(Ok(response)) => Ok(response),
        }
    }
}

fn failed() -> Response<Reply> {
    refuse(StatusCode::BAD_GATEWAY, "failed", "the request failed")
}

fn took_too_long() -> Response<Reply> {
    let status = StatusCode::GATEWAY_TIMEOUT;
    refuse(status, "timeout", "the request took too long")
}

/// Where pointsman takes the events of a tenant.
fn events_of(url: &Uri, tenant: &str) -> Option<Uri> {
    let base = url.path().trim_end_matches('/');
    let path = match tenant {
        DEFAULT => format!("{base}/events"),
        tenant => format!("{base}/tenants/{tenant}/events"),
    };
    let mut parts = url.clone().into_parts();
    parts.path_and_query = Some(path.parse().ok()?);
    Uri::from_parts(parts).ok()
}

/// Gives the request to pointsman, and answers once it is stored there.
async fn hand_over(
    sending: Sending<'_>,
    route: &Route,
    headers: &HeaderMap,
    id: &str,
) -> Response<Reply> {
    let deadline = sending.deadline;
    let url = sending.config.pointsman.as_ref();
    let Some(uri) = url.and_then(|url| events_of(url, &route.tenant)) else {
        return failed();
    };
    let sent = sending.send("pointsman", &Method::POST, &uri, headers);
    let response = match sent.await {
        Ok(response) => response,
        Err(response) => return *response,
    };
    let (parts, body) = response.into_parts();
    // Read to the end, so that the connection can be used again.
    let said = Limited::new(body, 4 << 10).collect();
    let said = timeout_at(deadline, said).await;
    if parts.status == StatusCode::ACCEPTED {
        let body = serde_json::json!({ "id": id }).to_string();
        let mut response = Response::new(Reply::own(Full::new(body.into())));
        *response.status_mut() = StatusCode::ACCEPTED;
        let json = HeaderValue::from_static("application/json");
        response.headers_mut().insert(CONTENT_TYPE, json);
        return response;
    }
    let said = said.ok().and_then(Result::ok);
    let said = said.map(|said| said.to_bytes()).unwrap_or_default();
    let said: String = String::from_utf8_lossy(&said).chars().take(200).collect();
    let status = parts.status.as_u16();
    let mut refusal = match parts.status {
        StatusCode::SERVICE_UNAVAILABLE => refuse(parts.status, "unavailable", "try again later"),
        status => refused_elsewhere(status),
    };
    let reason = format!("pointsman refused with {status}: {}", said.trim());
    refusal.extensions_mut().insert(Reason(reason));
    refusal
}

async fn call(sending: Sending<'_>, route: &Route, head: http::request::Parts) -> Response<Reply> {
    let (state, deadline) = (sending.state, sending.deadline);
    let url = &sending.config.roundhouse.url;
    let Some(uri) = target(url, route, &route.to, &head.uri) else {
        return failed();
    };
    let sent = sending.send("roundhouse", &head.method, &uri, &head.headers);
    let response = match sent.await {
        Ok(response) => response,
        Err(response) => return *response,
    };
    if let Some(word) = response.headers().get(ROUNDHOUSE_REFUSED) {
        let (status, word) = (response.status(), word.to_str().unwrap_or_default());
        let mut refusal = refused_elsewhere(status);
        let reason = format!("roundhouse refused with {}: {word}", status.as_u16());
        refusal.extensions_mut().insert(Reason(reason));
        return refusal;
    }
    let (mut parts, body) = response.into_parts();
    forward::answer(&mut parts.headers);
    let length = parts.headers.get(CONTENT_LENGTH);
    let length = length.and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length > passing::most(route.stream)) {
        state
            .metrics
            .cut_off(&format!("{}/{}", route.tenant, route.name));
        return failed();
    }
    let passing = if route.stream {
        let mut stopping = state.stopping.subscribe();
        Passing::stream(body, async move {
            let _ = stopping.wait_for(|stopping| *stopping).await;
        })
    } else {
        Passing::held(body, deadline)
    };
    let reply = Reply {
        from: From::Function(passing),
        record: None,
    };
    Response::from_parts(parts, reply)
}

/// Sends a request to a component, and again while it cannot be reached.
async fn send<B>(
    state: &State,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: impl Fn() -> B,
) -> Result<Response<Incoming>, hyper_util::client::legacy::Error>
where
    B: Body<Data = Bytes, Error = Problem> + Send + Unpin + 'static,
{
    let reach = Instant::now() + REACH;
    loop {
        let mut request = Request::new(Box::new(body()) as Sent);
        *request.method_mut() = method.clone();
        *request.uri_mut() = uri.clone();
        *request.headers_mut() = headers.clone();
        match state.client.request(request).await {
            // Nothing was sent, so it is safe to try again.
            Err(problem) if problem.is_connect() && Instant::now() < reach => {
                sleep(Duration::from_millis(100)).await;
            }
            other => break other,
        }
    }
}

/// What the route's authorizer says of a request, or the answer that refuses it.
async fn decide(
    state: &State,
    config: &Config,
    authorizer: &Authorizer,
    event_of: &EventOf<'_>,
    label: &str,
    head: &http::request::Parts,
) -> Result<Verdict, Box<Response<Reply>>> {
    let route = event_of.route;
    let about = format!("gatehouse:{}:route/{}", route.tenant, route.name);
    let mut headers = head.headers.clone();
    forward::request(&mut headers);
    let named = |name: &String| {
        let values = headers.get_all(name.as_str()).iter();
        values.map(HeaderValue::as_bytes).collect::<Vec<_>>()
    };
    let identity: Vec<Vec<&[u8]>> = authorizer.identity.iter().map(named).collect();
    let missing = |values: &Vec<&[u8]>| values.iter().all(|value| value.is_empty());
    if identity.iter().any(missing) {
        return Err(no(401, "a header of `identity` is missing"));
    }
    let key = (!authorizer.keep.is_zero()).then(|| {
        let path = head.uri.path_and_query().map(PathAndQuery::as_str);
        // With all that the authorizer is asked by, so that a change of it asks again.
        let of = (label, &route.host, authorizer, head.method.as_str(), path);
        state.kept.key(&(of, &identity))
    });
    if let Some(verdict) = key.and_then(|key| state.kept.get(key)) {
        return allowed(verdict);
    }

    // A budget of its own: strangers cannot start it without end, or use up that of the route.
    let budget = format!("{label} authorizer");
    if let Err(wait) = state.rates.take(&budget, None, route.rate.all) {
        return Err(Box::new(too_fast(state, label, wait)));
    }
    let Some(_places) = state
        .asking
        .enter(places_of(route, config.server.max_concurrency))
    else {
        state.metrics.busy(label);
        return Err(Box::new(busy("too many requests are being checked")));
    };
    state.metrics.asked(label);

    let failed = |reason: String| {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let mut response = refuse(status, "unavailable", "try again later");
        let reason = format!("authorizer `{}`: {reason}", authorizer.function);
        response.extensions_mut().insert(Reason(reason));
        Box::new(response)
    };
    let url = &config.roundhouse.url;
    let Some(uri) = target(url, route, &authorizer.function, &head.uri) else {
        return Err(failed("its address cannot be made".into()));
    };
    event_of.add(&mut headers, &log::call_id(), "http.authorize");
    sign(state, config, &about, &mut headers);
    let answered = async {
        let empty = || Full::<Bytes>::default().map_err(|never| match never {});
        let response = send(state, &head.method, &uri, &headers, empty).await;
        let response = response.map_err(|problem| telegraph::client::describe(&problem))?;
        let (parts, body) = response.into_parts();
        // Read to the end, so that the connection can be used again.
        let _ = Limited::new(body, 64 << 10).collect().await;
        if let Some(word) = parts.headers.get(ROUNDHOUSE_REFUSED) {
            let word = word.to_str().unwrap_or_default();
            return Err(format!("roundhouse refused: {word}"));
        }
        authorizer::verdict(parts.status, &parts.headers)
    };
    let until = Instant::now() + authorizer.timeout.min(route.timeout);
    let answered = timeout_at(until, answered).await;
    let verdict = answered
        .map_err(|_| failed("it took too long".into()))?
        .map_err(failed)?;
    if let Some(key) = key {
        state.kept.put(key, verdict.clone(), authorizer.keep);
    }
    allowed(verdict)
}

/// Which user of an application a request is from, or the answer that refuses it.
async fn user_of(
    state: &State,
    route: &Route,
    most: u32,
    jwt: &Jwt,
    label: &str,
    headers: &HeaderMap,
) -> Result<Verdict, Box<Response<Reply>>> {
    // What a client asks for with `Connection` goes no further, and the function would not see it.
    let mut passed_on = headers.clone();
    forward::request(&mut passed_on);
    let Some(token) = jwt::bearer(&passed_on) else {
        return Err(unproven(401, "no token", "Bearer"));
    };
    let issuer = state.issuers.of(&route.tenant, &jwt.issuer);
    let mut checked = issuer.check_known(token, &jwt.audience);
    if matches!(checked, Err(Refused::UnknownKey | Refused::Unavailable(_))) {
        // Only who has to wait for the issuer takes a place, and never one that a known key needs.
        let Some(_places) = state.asking.enter(places_of(route, most)) else {
            state.metrics.busy(label);
            return Err(Box::new(busy("too many requests are being checked")));
        };
        checked = issuer.check(token, &jwt.audience).await;
    }
    let invalid = |reason: &str| unproven(401, reason, "Bearer error=\"invalid_token\"");
    let claims = match checked {
        Ok(claims) => claims,
        Err(problem @ Refused::Unavailable(_)) => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let mut response = refuse(status, "unavailable", "try again later");
            response
                .extensions_mut()
                .insert(Reason(format!("the token cannot be checked: {problem}")));
            return Err(Box::new(response));
        }
        Err(problem) => return Err(invalid(&format!("the token was refused: {problem}"))),
    };
    let Some(user) = jwt::user(&claims) else {
        return Err(invalid(
            "the name of the token's user does not fit into a header",
        ));
    };
    if let Some(missing) = jwt.misses(&claims) {
        let mut asks = "Bearer error=\"insufficient_scope\"".to_string();
        if !jwt.scopes.is_empty() {
            asks = format!("{asks}, scope=\"{}\"", jwt.scopes.join(" "));
        }
        return Err(unproven(403, &format!("the token is {missing}"), &asks));
    }
    Ok(Verdict::Allowed {
        user: Some(user),
        context: None,
    })
}

/// A refusal that says what kind of token is asked for.
fn unproven(status: u16, reason: &str, asks: &str) -> Box<Response<Reply>> {
    let mut response = no(status, reason);
    if let Ok(asks) = HeaderValue::from_str(asks) {
        response.headers_mut().insert(WWW_AUTHENTICATE, asks);
    }
    response
}

fn allowed(verdict: Verdict) -> Result<Verdict, Box<Response<Reply>>> {
    match verdict {
        Verdict::Refused(status) => Err(no(status, "the authorizer said no")),
        allowed => Ok(allowed),
    }
}

/// A refusal with 401 or 403, in gatehouse's own words.
fn no(status: u16, reason: &str) -> Box<Response<Reply>> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    let mut response = refuse(status, "not-allowed", "not allowed");
    response.extensions_mut().insert(Reason(reason.into()));
    Box::new(response)
}

fn too_many(state: &State, label: &str) -> Response<Reply> {
    state.metrics.busy(label);
    busy("too many requests are running")
}

fn busy(text: &str) -> Response<Reply> {
    let mut response = refuse(StatusCode::SERVICE_UNAVAILABLE, "busy", text);
    let headers = response.headers_mut();
    headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Tells a function who calls it, and who says so.
fn tell(headers: &mut HeaderMap, by: &str, said: Verdict) {
    let Verdict::Allowed { user, context } = said else {
        return;
    };
    if let Some(user) = user {
        if let Ok(issuer) = HeaderValue::from_str(by) {
            headers.insert("ce-userissuer", issuer);
            headers.insert("ce-user", user);
        }
    }
    if let Some(context) = context {
        headers.insert("ce-context", context);
    }
}

/// What a request says about itself once it is an event.
struct EventOf<'a> {
    route: &'a Route,
    host: &'a str,
    proto: &'static str,
    client: String,
    traceparent: &'a str,
}

impl EventOf<'_> {
    fn add(&self, headers: &mut HeaderMap, id: &str, kind: &str) {
        // What the client wrote of these goes first.
        forward::request(headers);
        let time = log::Line::about("").format(SystemTime::now(), "");
        let time = time.split(' ').next().unwrap_or_default();
        let source = format!("/gatehouse/{}/{}", self.route.tenant, self.route.name);
        let added = [
            ("ce-specversion", "1.0"),
            ("ce-id", id),
            ("ce-source", &source),
            ("ce-type", kind),
            ("ce-time", time),
            ("x-forwarded-for", &self.client),
            ("x-forwarded-proto", self.proto),
            ("x-forwarded-host", self.host),
        ];
        for (name, value) in added {
            if let Ok(value) = HeaderValue::from_str(value) {
                headers.insert(HeaderName::from_static(name), value);
            }
        }
        if let Ok(value) = HeaderValue::from_str(self.traceparent) {
            headers.insert(TRACEPARENT, value);
        }
    }
}

/// How the client reached the proxy in front, if there is one whose word counts.
fn proto_of(headers: &HeaderMap, trusted: bool) -> &'static str {
    let proto = headers.get("x-forwarded-proto");
    match proto.filter(|value| trusted && value.as_bytes() == b"https") {
        Some(_) => "https",
        None => "http",
    }
}

/// What lets roundhouse take the call.
fn sign(state: &State, config: &Config, about: &str, headers: &mut HeaderMap) {
    if let Some((name, value)) = signed(state, about, "roundhouse") {
        headers.insert(name, value);
    }
    let token = config.roundhouse.token.as_ref();
    if let Some(value) = token.and_then(|token| HeaderValue::from_str(token).ok()) {
        headers.insert(ROUNDHOUSE_TOKEN, value);
    }
}

/// A component's own answers are about what is between it and us, so the client gets ours.
fn refused_elsewhere(status: StatusCode) -> Response<Reply> {
    match status {
        StatusCode::TOO_MANY_REQUESTS => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let mut response = refuse(status, "busy", "try again later");
            let headers = response.headers_mut();
            headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        StatusCode::PAYLOAD_TOO_LARGE => refuse(status, "too-large", "the body is too large"),
        StatusCode::GATEWAY_TIMEOUT => took_too_long(),
        _ => failed(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing can panic while it is held.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy)]
enum BodyProblem {
    TooLarge,
    TooSlow,
    NoRoom,
    Broken,
}

/// How many requests run: of a route, of a tenant, and of all. Kept over reloads.
#[derive(Default)]
struct Running(Mutex<HashMap<String, u32>>);

/// A place among those, given back when dropped.
struct Place {
    running: Arc<Running>,
    of: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut all = lock(&self.running.0);
        if let Some(count) = all.get_mut(&self.of) {
            *count -= 1;
            if *count == 0 {
                all.remove(&self.of);
            }
        }
    }
}

impl Running {
    /// A place in each of these, which have room for so many, or none.
    fn enter(self: &Arc<Self>, wanted: Vec<(String, u32)>) -> Option<Vec<Place>> {
        let mut all = lock(&self.0);
        if is_full(&all, &wanted) {
            return None;
        }
        let places = wanted.into_iter().map(|(of, _)| {
            *all.entry(of.clone()).or_default() += 1;
            Place {
                running: self.clone(),
                of,
            }
        });
        Some(places.collect())
    }

    fn is_full(&self, wanted: &[(String, u32)]) -> bool {
        is_full(&lock(&self.0), wanted)
    }
}

fn is_full(all: &HashMap<String, u32>, wanted: &[(String, u32)]) -> bool {
    let mut wanted = wanted.iter();
    wanted.any(|(of, most)| all.get(of).is_some_and(|count| count >= most))
}

/// What a request takes a place in: its route, its tenant and all, and its tenant's streams.
fn places_of(route: &Route, most: u32) -> Vec<(String, u32)> {
    let mut places = vec![
        (
            format!("{}/{}", route.tenant, route.name),
            route.concurrency,
        ),
        // One tenant's traffic does not stop another's.
        (format!("{}/", route.tenant), (most / 2).max(1)),
        (String::new(), most),
    ];
    if route.stream {
        places.push((format!("{}//streams", route.tenant), STREAMS));
    }
    places
}

/// What is counted once a request has ended, and the places that it holds until then.
struct Record {
    state: Arc<State>,
    label: String,
    /// For a line about it, if its answer breaks off.
    about: String,
    trace: String,
    event: String,
    status: Option<u16>,
    started: Instant,
    received: u64,
    sent: u64,
    _places: Vec<Place>,
}

/// The body of an answer.
pub struct Reply {
    from: From,
    record: Option<Record>,
}

enum From {
    Own(Full<Bytes>),
    Function(Passing<Incoming>),
    Channel(Listening),
}

impl Reply {
    fn own(body: Full<Bytes>) -> Self {
        Self {
            from: From::Own(body),
            record: None,
        }
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        let took = self.started.elapsed();
        self.state
            .metrics
            .ended(&self.label, self.status, took, self.received, self.sent);
    }
}

impl Body for Reply {
    type Data = Bytes;
    type Error = Problem;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        task: &mut Task<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Problem>>> {
        let this = &mut *self;
        let polled = match &mut this.from {
            From::Own(body) => Pin::new(body)
                .poll_frame(task)
                .map_err(|never| match never {}),
            From::Function(body) => Pin::new(body).poll_frame(task),
            From::Channel(events) => events.next(task).map(|frame| frame.map(Ok)),
        };
        if let (Poll::Ready(Some(Err(problem))), Some(record)) = (&polled, &this.record) {
            record.state.metrics.cut_off(&record.label);
            let (about, trace, event) = (&record.about, &record.trace, &record.event);
            let text = format!("the answer broke off: {problem}");
            warn(&record.state, about, trace, event, text);
        }
        if let (Poll::Ready(Some(Ok(frame))), Some(record)) = (&polled, &mut this.record) {
            record.sent += frame.data_ref().map_or(0, |data| data.len() as u64);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        match &self.from {
            From::Own(body) => body.is_end_stream(),
            From::Function(body) => body.is_end_stream(),
            From::Channel(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.from {
            From::Own(body) => body.size_hint(),
            From::Function(body) => body.size_hint(),
            From::Channel(_) => SizeHint::default(),
        }
    }
}
