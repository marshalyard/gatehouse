//! Takes requests from clients, and calls roundhouse for them.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context as Task, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{ALLOW, CONNECTION, CONTENT_LENGTH, HOST, RETRY_AFTER};
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::Full;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use telegraph::live::Live;
use telegraph::server::{answer, operate, serve, Peer};
use telegraph::tenant::DEFAULT;
use telegraph::trace::{Active, Kind, Tracer};
use telegraph::{log, warn};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, Instant, Sleep};

use crate::config::{Config, Route};
use crate::metrics::Metrics;
use crate::{forward, route};

const CONNECTIONS: usize = 1024;
const MANAGE_CONNECTIONS: usize = 16;
/// For the whole body of a request, and between two parts of it.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_PAUSE: Duration = Duration::from_secs(10);
const MAX_ANSWER: u64 = 10 << 20;
/// How long roundhouse is tried again, as when it restarts.
const REACH: Duration = Duration::from_secs(3);

const TRACE: HeaderName = HeaderName::from_static("gatehouse-trace");
const REFUSED: HeaderName = HeaderName::from_static("gatehouse-refused");
const ROUNDHOUSE_REFUSED: HeaderName = HeaderName::from_static("roundhouse-refused");
const ROUNDHOUSE_TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");

type Problem = Box<dyn std::error::Error + Send + Sync>;

/// What is served, and what is counted about it.
pub struct State {
    config: Live<Config>,
    metrics: Metrics,
    running: Arc<Running>,
    client: Client<HttpConnector, Upload>,
    tracer: Tracer,
}

impl State {
    /// Serves `config` from now on. A change of an address or of tracing needs a restart.
    pub fn reload(&self, config: Config) {
        self.config.replace(config);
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
        Ok(Self {
            listener: TcpListener::bind(config.server.listen).await?,
            manage: TcpListener::bind(config.server.manage).await?,
            state: Arc::new(State {
                config: Live::new(config.clone()),
                metrics: Metrics::default(),
                running: Arc::default(),
                client,
                tracer,
            }),
        })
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
    /// progress have been answered. Health and metrics are answered until then too.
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
                async move { operated(&state, &request) }
            },
        ));
        let state = self.state.clone();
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

fn operated(state: &State, request: &Request<Incoming>) -> Response<Full<Bytes>> {
    // It is ready as soon as it listens: its routes are read before that.
    let metrics = || state.metrics.render();
    operate(request, || Ok(()), metrics)
        .unwrap_or_else(|| answer(StatusCode::NOT_FOUND, "not found"))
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
    // Held until the end, so that a reload changes nothing half way.
    let config = state.config.get();
    let (mut head, body) = request.into_parts();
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
    let route = match route::find(&config.routes, &host, path, &head.method) {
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

    state.metrics.started(&label);
    let received = Arc::new(Mutex::new(Received::default()));
    let mut record = Record {
        state: state.clone(),
        label: label.clone(),
        status: None,
        started: Instant::now(),
        received: received.clone(),
        sent: 0,
        _places: Vec::new(),
    };
    let Some(places) = state.running.enter(route, config.server.max_concurrency) else {
        state.metrics.busy(&label);
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let mut response = refuse(status, "busy", "too many requests are running");
        let headers = response.headers_mut();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
        response.body_mut().record = Some(record);
        return response;
    };
    record._places = places;

    let most = config.server.max_request_size as u64;
    let mut response = if body.size_hint().lower() > most {
        closing(refuse(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "the body is too large",
        ))
    } else {
        let (client, trusted) = match head.extensions.get::<Peer>() {
            Some(peer) => forward::client(peer.0.ip(), &head.headers, &config.server.behind),
            None => return invalid("the caller has no address"),
        };
        let proto = head.headers.get("x-forwarded-proto");
        let proto = match proto.filter(|value| trusted && value.as_bytes() == b"https") {
            Some(_) => "https",
            None => "http",
        };
        forward::request(&mut head.headers);
        let time = log::Line::about("").format(SystemTime::now(), "");
        let time = time.split(' ').next().unwrap_or_default();
        let source = format!("/gatehouse/{}/{}", route.tenant, route.name);
        let client = client.to_string();
        let added = [
            ("ce-specversion", "1.0"),
            ("ce-id", &log::call_id()),
            ("ce-source", &source),
            ("ce-type", "http.request"),
            ("ce-time", time),
            ("x-forwarded-for", &client),
            ("x-forwarded-proto", proto),
            ("x-forwarded-host", &host),
        ];
        for (name, value) in added {
            if let Ok(value) = HeaderValue::from_str(value) {
                head.headers.insert(HeaderName::from_static(name), value);
            }
        }
        if let Ok(value) = HeaderValue::from_str(traceparent) {
            head.headers.insert(TRACEPARENT, value);
        }
        let token = config.roundhouse.token.as_ref();
        if let Some(value) = token.and_then(|token| HeaderValue::from_str(token).ok()) {
            head.headers.insert(ROUNDHOUSE_TOKEN, value);
        }
        call(state, &config, route, head, body, received).await
    };
    if response.status().is_server_error() && response.headers().contains_key(REFUSED) {
        warn!(
            "gatehouse:{}:route/{} answered {} (trace {})",
            route.tenant,
            route.name,
            response.status().as_u16(),
            traceparent.split('-').nth(1).unwrap_or_default()
        );
    }
    response.body_mut().record = Some(record);
    response
}

fn closing(mut response: Response<Reply>) -> Response<Reply> {
    let headers = response.headers_mut();
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Where roundhouse takes the request of a route.
fn target(url: &Uri, route: &Route, uri: &Uri) -> Option<Uri> {
    let base = url.path().trim_end_matches('/');
    let tenant = match route.tenant.as_str() {
        DEFAULT => String::new(),
        tenant => format!("/tenants/{tenant}"),
    };
    let rest = uri.path_and_query().map_or("/", PathAndQuery::as_str);
    let target = format!("{base}{tenant}/functions/{}{rest}", route.to);
    let mut parts = url.clone().into_parts();
    parts.path_and_query = Some(target.parse().ok()?);
    Uri::from_parts(parts).ok()
}

async fn call(
    state: &State,
    config: &Config,
    route: &Route,
    head: http::request::Parts,
    body: Incoming,
    received: Arc<Mutex<Received>>,
) -> Response<Reply> {
    let failed = || refuse(StatusCode::BAD_GATEWAY, "failed", "the request failed");
    let Some(uri) = target(&config.roundhouse.url, route, &head.uri) else {
        return failed();
    };
    let deadline = Instant::now() + route.timeout;
    let length = body.size_hint();
    let shared = Arc::new(Mutex::new(body));
    let upload = || Upload {
        body: shared.clone(),
        length,
        left: config.server.max_request_size as u64,
        received: received.clone(),
        pause: Box::pin(sleep(BODY_PAUSE)),
        whole: Box::pin(sleep(BODY_TIMEOUT)),
    };
    let reach = Instant::now() + REACH;
    let send = async {
        loop {
            let mut request = Request::new(upload());
            *request.method_mut() = head.method.clone();
            *request.uri_mut() = uri.clone();
            *request.headers_mut() = head.headers.clone();
            match state.client.request(request).await {
                // Nothing was sent, so it is safe to try again.
                Err(problem) if problem.is_connect() && Instant::now() < reach => {
                    sleep(Duration::from_millis(100)).await;
                }
                other => break other,
            }
        }
    };
    let result = tokio::time::timeout_at(deadline, send).await;
    let problem = lock(&received).problem;
    if let Some(problem) = problem {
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
            BodyProblem::Broken => (
                StatusCode::BAD_REQUEST,
                "invalid",
                "the body could not be read",
            ),
        };
        return closing(refuse(status, word, text));
    }
    let response = match result {
        Err(_) => {
            return refuse(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "the request took too long",
            );
        }
        Ok(Err(problem)) if problem.is_connect() => {
            warn!(
                "cannot reach roundhouse: {}",
                telegraph::client::describe(&problem)
            );
            let status = StatusCode::SERVICE_UNAVAILABLE;
            return refuse(status, "unavailable", "try again later");
        }
        Ok(Err(problem)) => {
            warn!("roundhouse: {}", telegraph::client::describe(&problem));
            return failed();
        }
        Ok(Ok(response)) => response,
    };
    if let Some(reason) = response.headers().get(ROUNDHOUSE_REFUSED) {
        return refused_by_roundhouse(route, response.status(), reason);
    }
    let (mut parts, body) = response.into_parts();
    forward::answer(&mut parts.headers);
    let length = parts.headers.get(CONTENT_LENGTH);
    let length = length.and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length > MAX_ANSWER) {
        state
            .metrics
            .cut_off(&format!("{}/{}", route.tenant, route.name));
        return failed();
    }
    let reply = Reply {
        from: From::Function {
            body,
            left: MAX_ANSWER,
            deadline: Box::pin(sleep_until(deadline)),
        },
        record: None,
    };
    Response::from_parts(parts, reply)
}

/// roundhouse's own answers are about what is between it and us, so the client gets ours.
fn refused_by_roundhouse(
    route: &Route,
    status: StatusCode,
    reason: &HeaderValue,
) -> Response<Reply> {
    match status {
        StatusCode::TOO_MANY_REQUESTS => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let mut response = refuse(status, "busy", "try again later");
            let headers = response.headers_mut();
            headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        StatusCode::PAYLOAD_TOO_LARGE => refuse(status, "too-large", "the body is too large"),
        StatusCode::GATEWAY_TIMEOUT => refuse(status, "timeout", "the request took too long"),
        _ => {
            warn!(
                "roundhouse refused gatehouse:{}:route/{} with {} ({})",
                route.tenant,
                route.name,
                status.as_u16(),
                reason.to_str().unwrap_or_default()
            );
            refuse(StatusCode::BAD_GATEWAY, "failed", "the request failed")
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing can panic while it is held.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Received {
    bytes: u64,
    problem: Option<BodyProblem>,
}

#[derive(Debug, Clone, Copy)]
enum BodyProblem {
    TooLarge,
    TooSlow,
    Broken,
}

/// The client's body on its way to roundhouse, which is passed on and not collected. Shared, so that
/// it is still there when roundhouse could not be reached and is tried again.
struct Upload {
    body: Arc<Mutex<Incoming>>,
    length: SizeHint,
    left: u64,
    received: Arc<Mutex<Received>>,
    pause: Pin<Box<Sleep>>,
    whole: Pin<Box<Sleep>>,
}

impl Upload {
    fn give_up(&self, problem: BodyProblem) -> Poll<Option<Result<Frame<Bytes>, Problem>>> {
        lock(&self.received).problem = Some(problem);
        Poll::Ready(Some(Err("the body of the request failed".into())))
    }
}

impl Body for Upload {
    type Data = Bytes;
    type Error = Problem;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        task: &mut Task<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Problem>>> {
        let polled = Pin::new(&mut *lock(&self.body)).poll_frame(task);
        match polled {
            Poll::Ready(Some(Ok(frame))) => {
                let length = frame.data_ref().map_or(0, |data| data.len() as u64);
                if length > self.left {
                    return self.give_up(BodyProblem::TooLarge);
                }
                self.left -= length;
                lock(&self.received).bytes += length;
                self.pause.as_mut().reset(Instant::now() + BODY_PAUSE);
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(_))) => self.give_up(BodyProblem::Broken),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                let paused = self.pause.as_mut().poll(task).is_ready();
                if paused || self.whole.as_mut().poll(task).is_ready() {
                    return self.give_up(BodyProblem::TooSlow);
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        lock(&self.body).is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.length
    }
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
    /// A place for the route, one for its tenant and one among all, or none.
    fn enter(self: &Arc<Self>, route: &Route, most: u32) -> Option<Vec<Place>> {
        let wanted = [
            (
                format!("{}/{}", route.tenant, route.name),
                route.concurrency,
            ),
            // One tenant's traffic does not stop another's.
            (route.tenant.clone() + "/", (most / 2).max(1)),
            (String::new(), most),
        ];
        let mut all = lock(&self.0);
        if wanted
            .iter()
            .any(|(of, most)| all.get(of).is_some_and(|count| count >= most))
        {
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
}

/// What is counted once a request has ended, and the places that it holds until then.
struct Record {
    state: Arc<State>,
    label: String,
    status: Option<u16>,
    started: Instant,
    received: Arc<Mutex<Received>>,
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
    Function {
        body: Incoming,
        left: u64,
        deadline: Pin<Box<Sleep>>,
    },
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
        let received = lock(&self.received).bytes;
        let took = self.started.elapsed();
        self.state
            .metrics
            .ended(&self.label, self.status, took, received, self.sent);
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
            From::Function {
                body,
                left,
                deadline,
            } => {
                let polled = match Pin::new(body).poll_frame(task) {
                    Poll::Ready(Some(Ok(frame))) => {
                        let length = frame.data_ref().map_or(0, |data| data.len() as u64);
                        match left.checked_sub(length) {
                            Some(rest) => {
                                *left = rest;
                                Poll::Ready(Some(Ok(frame)))
                            }
                            None => Poll::Ready(Some(Err("the answer is too large".into()))),
                        }
                    }
                    Poll::Pending if deadline.as_mut().poll(task).is_ready() => {
                        Poll::Ready(Some(Err("the answer took too long".into())))
                    }
                    other => other.map_err(Problem::from),
                };
                // The connection breaks off, so that the client does not take a part for all.
                if let (Poll::Ready(Some(Err(_))), Some(record)) = (&polled, &this.record) {
                    record.state.metrics.cut_off(&record.label);
                }
                polled
            }
        };
        if let (Poll::Ready(Some(Ok(frame))), Some(record)) = (&polled, &mut this.record) {
            record.sent += frame.data_ref().map_or(0, |data| data.len() as u64);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        match &self.from {
            From::Own(body) => body.is_end_stream(),
            From::Function { body, .. } => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.from {
            From::Own(body) => body.size_hint(),
            From::Function { body, .. } => body.size_hint(),
        }
    }
}
