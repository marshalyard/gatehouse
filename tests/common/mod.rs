//! A stand-in for roundhouse, a running gatehouse, and a client that writes requests byte by byte.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gatehouse::config::{self, Config};
use gatehouse::server::{Server, State};
use http::{HeaderMap, HeaderValue, Request, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use telegraph::server::{answer, serve, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// What reached roundhouse.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().unwrap())
    }
}

#[derive(Clone, Default)]
pub struct Calls(Arc<Mutex<Vec<Seen>>>);

impl Calls {
    pub fn all(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }

    pub fn last(&self) -> Seen {
        self.all().pop().expect("nothing reached roundhouse")
    }
}

/// Answers by what the end of the path says.
async fn roundhouse(request: Request<Incoming>, calls: Calls) -> Reply {
    let (head, body) = request.into_parts();
    let Ok(body) = body.collect().await else {
        return answer(StatusCode::BAD_REQUEST, "cut off");
    };
    let path = head.uri.path().to_string();
    calls.0.lock().unwrap().push(Seen {
        method: head.method.to_string(),
        target: head.uri.to_string(),
        headers: head.headers,
        body: body.to_bytes().to_vec(),
    });
    let last = path.rsplit('/').next().unwrap();
    if path.starts_with("/tenants/shop/functions/check-") {
        return authorizer(calls).await;
    }
    if let Some(status) = last.strip_prefix("refuse-") {
        let mut reply = answer(status.parse().unwrap(), "roundhouse's own words");
        let reason = HeaderValue::from_static("reason");
        reply.headers_mut().insert("roundhouse-refused", reason);
        return reply;
    }
    if let Some(status) = last.strip_prefix("status-") {
        let mut reply = answer(status.parse().unwrap(), "the function's words");
        let headers = reply.headers_mut();
        for name in [
            "marshalyard-token",
            "gatehouse-refused",
            "ce-caller",
            "keep-alive",
        ] {
            headers.insert(name, HeaderValue::from_static("forged"));
        }
        headers.insert("x-own", HeaderValue::from_static("kept"));
        return reply;
    }
    if last == "slow" {
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    if last == "cors" {
        let mut reply = answer(StatusCode::OK, "from the function");
        let any = HeaderValue::from_static("*");
        reply
            .headers_mut()
            .insert("access-control-allow-origin", any);
        let yes = HeaderValue::from_static("true");
        reply
            .headers_mut()
            .insert("access-control-allow-credentials", yes);
        return reply;
    }
    if last == "kept" {
        let mut reply = answer(StatusCode::OK, "from the function");
        let hour = HeaderValue::from_static("max-age=3600");
        reply.headers_mut().insert("cache-control", hour);
        return reply;
    }
    if last == "huge" {
        return answer(StatusCode::OK, &"x".repeat(11 << 20));
    }
    answer(StatusCode::OK, "from the function")
}

/// An authorizer, which answers by what `Authorization` says.
async fn authorizer(calls: Calls) -> Reply {
    let seen = calls.last();
    let said = seen.header("authorization").unwrap_or_default();
    let (status, headers): (u16, &[(&str, &str)]) = match said {
        "no" => (401, &[]),
        "not-you" => (403, &[]),
        "broken" => (500, &[]),
        "moved" => (302, &[]),
        // roundhouse's own, as when there is no such function.
        "gone" => (403, &[("roundhouse-refused", "no-function")]),
        "slow" => {
            tokio::time::sleep(Duration::from_millis(600)).await;
            (200, &[])
        }
        "nameless" => (200, &[]),
        "two" => (200, &[("gatehouse-user", "ann"), ("gatehouse-user", "bob")]),
        _ => (
            200,
            &[
                ("gatehouse-user", "ann"),
                ("gatehouse-context", "plan=gold"),
            ],
        ),
    };
    let mut reply = answer(
        StatusCode::from_u16(status).unwrap(),
        "the authorizer's words",
    );
    for (name, value) in headers {
        let name = http::HeaderName::from_static(name);
        let value = HeaderValue::from_static(value);
        reply.headers_mut().append(name, value);
    }
    if said == "much" {
        let value = HeaderValue::from_str(&"x".repeat(5000)).unwrap();
        reply.headers_mut().insert("gatehouse-context", value);
    }
    reply
}

pub async fn start_roundhouse() -> (String, Calls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Calls::default();
    let seen = calls.clone();
    tokio::spawn(serve(
        listener,
        64,
        std::future::pending(),
        move |request| roundhouse(request, seen.clone()),
    ));
    (format!("http://{address}"), calls)
}

/// Routes of the tenant `shop` for `shop.example`, as most tests need them.
pub const ROUTES: &str = "
hosts:
  shop.example: { tenant: shop }
tenants:
  shop:
    routes:
      all: { host: shop.example, path: /orders/*, to: orders-api, access: public }
";

pub fn config(roundhouse: &str, server: &str, rest: &str) -> Config {
    let text = format!(
        "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0'{server} }}\n\
         roundhouse: {{ url: '{roundhouse}' }}\n{rest}"
    );
    config::load(&text, &|_| None).unwrap_or_else(|problems| panic!("{problems}\n{text}"))
}

pub struct Gate {
    pub address: String,
    pub manage: String,
    pub calls: Calls,
    pub state: Arc<State>,
    pub stop: oneshot::Sender<()>,
}

pub async fn start_with(server: &str, rest: &str) -> Gate {
    let (url, calls) = start_roundhouse().await;
    run(config(&url, server, rest), calls).await
}

pub async fn start() -> Gate {
    start_with("", ROUTES).await
}

pub async fn run(config: Config, calls: Calls) -> Gate {
    let server = Server::start(&config).await.unwrap();
    let address = server.local_addr().unwrap().to_string();
    let manage = server.manage_addr().unwrap().to_string();
    let (stop, stopped) = oneshot::channel();
    let state = server.state();
    tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    Gate {
        address,
        manage,
        calls,
        state,
        stop,
    }
}

/// An answer, with the names of its headers in lowercase.
#[derive(Debug)]
pub struct Got {
    pub status: u16,
    pub head: String,
    pub body: String,
}

impl Got {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut lines = self.head.lines().skip(1);
        lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }
}

/// Sends exactly these bytes and reads until the connection ends.
pub async fn raw(address: &str, request: &str) -> Got {
    let mut stream = TcpStream::connect(address).await.unwrap();
    // The server may answer and close before all of it is written.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut all = Vec::new();
    let _ = stream.read_to_end(&mut all).await;
    let text = String::from_utf8_lossy(&all).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let head: Vec<String> = head
        .lines()
        .map(|line| match line.split_once(':') {
            Some((name, value)) => format!("{}:{value}", name.to_ascii_lowercase()),
            None => line.to_string(),
        })
        .collect();
    Got {
        status,
        head: head.join("\n"),
        body: body.to_string(),
    }
}

pub async fn send(
    address: &str,
    method: &str,
    path: &str,
    host: &str,
    headers: &str,
    body: &str,
) -> Got {
    let length = match body {
        "" => String::new(),
        _ => format!("content-length: {}\r\n", body.len()),
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n{length}{headers}\r\n{body}"
    );
    raw(address, &request).await
}

pub async fn get(gate: &Gate, path: &str) -> Got {
    send(&gate.address, "GET", path, "shop.example", "", "").await
}
