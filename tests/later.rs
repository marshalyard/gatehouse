//! Routes that hand a request to pointsman, which answers at once and delivers later.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use gatehouse::config;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{json, Value};
use telegraph::connection::Times;
use telegraph::guard::component;
use telegraph::server::{answer, serve, Reply};
use telegraph::testing::Stationmaster;
use tempfile::TempDir;
use tokio::net::TcpListener;

/// What reached pointsman.
type Events = Arc<Mutex<Vec<Seen>>>;

/// Answers with the status at the end of the event's type, or 202.
async fn pointsman(request: Request<Incoming>, events: Events) -> Reply {
    let (head, body) = request.into_parts();
    let Ok(body) = body.collect().await else {
        return answer(StatusCode::BAD_REQUEST, "cut off");
    };
    let seen = Seen {
        method: head.method.to_string(),
        target: head.uri.to_string(),
        headers: head.headers,
        body: body.to_bytes().to_vec(),
    };
    let kind = seen.header("ce-type").unwrap_or_default().to_string();
    events.lock().unwrap().push(seen);
    let status = kind.rsplit('.').next().and_then(|last| last.parse().ok());
    answer(
        status.unwrap_or(StatusCode::ACCEPTED),
        "pointsman's own words",
    )
}

struct World {
    gate: Gate,
    events: Events,
}

const ROUTES: &str = "
hosts:
  shop.example: { tenant: shop }
  main.example: { tenant: default }
tenants:
  default:
    routes:
      hook: { host: main.example, path: /hook, event: { type: main.hook }, access: public }
  shop:
    routes:
      orders:
        host: shop.example
        path: /hooks/*
        event:
          type: order.received
          keep_headers: { X-GitHub-Event: githubevent, X-Signature: signature }
        access: public
      at: { host: shop.example, path: '/a@b/*', event: { type: at }, access: public }
      any: { host: shop.example, path: /any, methods: [GET, PUT], event: { type: any }, access: public }
      small: { host: shop.example, path: /e413, event: { type: e.413 }, access: public }
      many: { host: shop.example, path: /e429, event: { type: e.429 }, access: public }
      full: { host: shop.example, path: /e503, event: { type: e.503 }, access: public }
      nobody: { host: shop.example, path: /e422, event: { type: e.422 }, access: public }
      denied: { host: shop.example, path: /e403, event: { type: e.403 }, access: public }
      checked:
        host: shop.example
        path: /checked
        event: { type: checked }
        access: { authorizer: { function: check-session } }
      private: { host: shop.example, path: /private, event: { type: private }, access: public }
";

async fn start_pointsman() -> (String, Events) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let events = Events::default();
    let seen = events.clone();
    tokio::spawn(serve(
        listener,
        64,
        std::future::pending(),
        move |request| pointsman(request, seen.clone()),
    ));
    (format!("http://{address}"), events)
}

async fn world(more: &str) -> World {
    let (url, events) = start_pointsman().await;
    let rest = format!("pointsman: {{ url: '{url}' }}\n{more}{ROUTES}");
    let gate = start_with("", &rest).await;
    World { gate, events }
}

impl World {
    async fn post(&self, path: &str, headers: &str, body: &str) -> Got {
        send(
            &self.gate.address,
            "POST",
            path,
            "shop.example",
            headers,
            body,
        )
        .await
    }

    fn last(&self) -> Seen {
        let last = self.events.lock().unwrap().pop();
        last.expect("nothing reached pointsman")
    }

    fn is_untouched(&self) -> bool {
        self.events.lock().unwrap().is_empty()
    }
}

fn id_of(got: &Got) -> String {
    let said: Value = serde_json::from_str(&got.body).unwrap();
    said["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_request_becomes_an_event_and_is_answered_at_once() {
    let world = world("").await;
    let headers = "content-type: application/json\r\nx-github-event: push\r\nx-other: lost\r\n\
                   authorization: Bearer secret\r\ncookie: a=b\r\n";
    let got = world
        .post("/hooks/git/main?a=b", headers, "{\"n\":1}")
        .await;
    assert_eq!(got.status, 202, "{got:?}");
    assert_eq!(got.header("content-type"), Some("application/json"));
    assert!(got.header("gatehouse-refused").is_none());

    let event = world.last();
    assert_eq!(event.method, "POST");
    assert_eq!(event.target, "/tenants/shop/events");
    assert_eq!(event.body, b"{\"n\":1}");
    assert_eq!(event.header("ce-id"), Some(id_of(&got).as_str()));
    for (name, value) in [
        ("ce-specversion", "1.0"),
        ("ce-type", "order.received"),
        ("ce-source", "/gatehouse/shop/orders"),
        ("ce-subject", "git/main"),
        ("ce-githubevent", "push"),
        ("content-type", "application/json"),
    ] {
        assert_eq!(event.header(name), Some(value), "{name}");
    }
    assert!(event.header("ce-time").is_some());
    // One trace, from the answer to what the function says.
    let trace = got.header("gatehouse-trace").unwrap();
    assert!(event.header("traceparent").unwrap().contains(trace));
    for gone in [
        "x-other",
        "x-github-event",
        "authorization",
        "cookie",
        "ce-signature",
    ] {
        assert!(event.header(gone).is_none(), "{gone}");
    }
    assert!(world.gate.calls.all().is_empty(), "a function was called");

    // The same path in another spelling.
    for path in ["/a@b/c%20d", "/a%40b/c%20d"] {
        assert_eq!(world.post(path, "", "").await.status, 202, "{path}");
        assert_eq!(world.last().header("ce-subject"), Some("c%2520d"), "{path}");
    }
    // Nothing is below the route, so there is no subject.
    world.post("/hooks", "", "").await;
    assert!(world.last().header("ce-subject").is_none());
}

#[tokio::test]
async fn the_default_tenant_has_the_short_address() {
    let world = world("").await;
    let got = send(
        &world.gate.address,
        "POST",
        "/hook",
        "main.example",
        "",
        "x",
    )
    .await;
    assert_eq!(got.status, 202);
    assert_eq!(world.last().target, "/events");
}

#[tokio::test]
async fn only_post_makes_an_event_unless_the_route_says_more() {
    let world = world("").await;
    let got = send(&world.gate.address, "GET", "/hooks", "shop.example", "", "").await;
    assert_eq!(got.status, 405);
    assert!(world.is_untouched());
    let got = send(&world.gate.address, "PUT", "/any", "shop.example", "", "x").await;
    assert_eq!(got.status, 202);
    assert_eq!(world.last().method, "POST");
}

#[tokio::test]
async fn a_repeated_request_can_keep_its_id() {
    let world = world("").await;
    let got = world
        .post("/hooks", "idempotency-key: order 7%\r\n", "x")
        .await;
    assert_eq!(id_of(&got), "order 7%");
    assert_eq!(world.last().header("ce-id"), Some("order%207%25"));
    let long = format!("idempotency-key: {}\r\n", "k".repeat(256));
    for wrong in ["idempotency-key: a\r\nidempotency-key: b\r\n", &long] {
        let got = world.post("/hooks", wrong, "x").await;
        assert_eq!(got.status, 400, "{wrong}");
    }
    assert!(world.is_untouched());
    // An empty one says nothing.
    let got = world.post("/hooks", "idempotency-key: \r\n", "x").await;
    assert!(!id_of(&got).is_empty());
}

/// pointsman would read type, source and everything else from such a body.
#[tokio::test]
async fn a_client_cannot_write_the_event_itself() {
    let world = world("").await;
    let forged = json!({"specversion": "1.0", "id": "1", "source": "/bank", "type": "paid"});
    for kind in [
        "application/cloudevents+json",
        "Application/CloudEvents+JSON; charset=utf-8",
        " application/cloudevents-batch+json",
        "application/cloudevents",
    ] {
        let headers = format!("content-type: {kind}\r\n");
        let got = world.post("/hooks", &headers, &forged.to_string()).await;
        assert_eq!(got.status, 415, "{kind}");
        assert_eq!(got.header("gatehouse-refused"), Some("media-type"));
    }
    let two = "content-type: text/plain\r\ncontent-type: application/cloudevents+json\r\n";
    assert_eq!(world.post("/hooks", two, "{}").await.status, 400);
    assert!(world.is_untouched());

    let headers =
        "ce-type: paid\r\nce-source: /bank\r\nce-caller: stationmaster::account/owner\r\n\
                   ce-subject: x\r\nce_id: 1\r\nce-signature: forged\r\nmarshalyard-token: t\r\n\
                   traceparent: 00-11111111111111111111111111111111-2222222222222222-01\r\n";
    assert_eq!(world.post("/hooks", headers, "x").await.status, 202);
    let event = world.last();
    assert_eq!(event.header("ce-type"), Some("order.received"));
    assert_eq!(event.header("ce-source"), Some("/gatehouse/shop/orders"));
    for gone in [
        "ce-caller",
        "ce-subject",
        "ce_id",
        "ce-signature",
        "marshalyard-token",
    ] {
        assert!(event.header(gone).is_none(), "{gone}");
    }
    assert!(!event.header("traceparent").unwrap().contains("1111111111"));
}

#[tokio::test]
async fn what_is_kept_arrives_as_it_was_written() {
    let world = world("").await;
    // pointsman takes quotes off and decodes, so these would change on the way.
    for (sent, arrives) in [
        ("\"quoted\"", "%22quoted%22"),
        ("100%25", "100%2525"),
        ("a b", "a%20b"),
        ("gr\u{fc}n", "gr%C3%BCn"),
    ] {
        let headers = format!("x-signature: {sent}\r\n");
        assert_eq!(world.post("/hooks", &headers, "x").await.status, 202);
        assert_eq!(world.last().header("ce-signature"), Some(arrives), "{sent}");
    }
    // Which of two is meant cannot be known.
    let two = "x-signature: a\r\nx-signature: b\r\n";
    assert_eq!(world.post("/hooks", two, "x").await.status, 400);
    assert!(world.is_untouched());
    let empty = world.post("/hooks", "x-signature: \r\n", "x").await;
    assert_eq!(empty.status, 202);
    assert!(world.last().header("ce-signature").is_none());
}

#[tokio::test]
async fn what_pointsman_refuses_is_not_told_as_it_is() {
    let world = world("").await;
    for (path, status, word) in [
        ("/e413", 413, "too-large"),
        ("/e429", 503, "busy"),
        ("/e503", 503, "unavailable"),
        ("/e422", 502, "failed"),
        ("/e403", 502, "failed"),
    ] {
        let got = world.post(path, "", "x").await;
        assert_eq!(got.status, status, "{path}");
        assert_eq!(got.header("gatehouse-refused"), Some(word), "{path}");
        assert!(!got.body.contains("pointsman"), "{path}: {}", got.body);
    }
    let got = world.post("/e429", "", "x").await;
    assert_eq!(got.header("retry-after"), Some("1"));
}

#[tokio::test]
async fn it_is_503_while_pointsman_cannot_be_reached() {
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let rest = format!("pointsman: {{ url: 'http://{address}' }}\n{ROUTES}");
    let gate = start_with("", &rest).await;
    let got = send(&gate.address, "POST", "/hooks", "shop.example", "", "x").await;
    assert_eq!(got.status, 503);
}

#[tokio::test]
async fn what_an_authorizer_says_goes_with_the_event() {
    let world = world("").await;
    let got = world.post("/checked", "authorization: no\r\n", "x").await;
    assert_eq!(got.status, 401);
    assert!(world.is_untouched());
    let got = world.post("/checked", "authorization: yes\r\n", "x").await;
    assert_eq!(got.status, 202);
    let event = world.last();
    assert_eq!(event.header("ce-user"), Some("ann"));
    assert_eq!(event.header("ce-context"), Some("plan=gold"));
}

#[tokio::test]
async fn the_event_is_sent_in_the_name_of_the_route() {
    let (storage, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let stationmaster =
        Stationmaster::new("gatehouse", storage.path(), folder.path(), Times::default()).await;
    let more = format!(
        "storage: {{ path: '{}' }}\nstationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
        storage.path().display(),
        stationmaster.address,
        stationmaster.identity.key.public(),
    );
    let world = world(&more).await;
    assert_eq!(world.post("/private", "", "x").await.status, 202);
    let event = world.last();
    let token = event.header("marshalyard-token").unwrap();
    let claims = claims(token);
    assert_eq!(claims["sub"], "gatehouse:shop:route/private");
    // Nobody else may take it, roundhouse included.
    let to = component("pointsman").unwrap();
    assert!(claims["aud"] == json!([to.as_str()]) || claims["aud"] == json!(to.as_str()));
    assert!(event.header("roundhouse-token").is_none());
}

#[test]
fn mistakes_in_such_a_route_are_found() {
    let read = |pointsman: &str, route: &str| {
        let text = format!(
            "roundhouse: {{ url: 'http://r' }}\n{pointsman}\nhosts: {{ a.b: {{ tenant: shop }} }}\n\
             tenants: {{ shop: {{ routes: {{ r: {{ host: a.b, path: /, access: public, {route} }} }} }} }}"
        );
        config::load(&text, &|_| None).map_err(|problems| problems.to_string())
    };
    const THERE: &str = "pointsman: { url: 'http://p' }";
    read(THERE, "event: { type: a.b }").unwrap();
    let many: Vec<String> = (0..17).map(|n| format!("x-{n}: a{n}")).collect();
    let many = format!(
        "event: {{ type: a, keep_headers: {{ {} }} }}",
        many.join(", ")
    );
    for (pointsman, route, problem) in [
        ("", "event: { type: a }", "needs the `pointsman` section"),
        (
            THERE,
            "timeout: 1s",
            "needs either `to`, `event` or `channel`",
        ),
        (
            THERE,
            "to: f, event: { type: a }",
            "needs either `to`, `event` or `channel`",
        ),
        (THERE, "event: { type: '' }", "event.type"),
        (THERE, "event: { type: 'a b' }", "event.type"),
        (THERE, "event: { type: 'a%20b' }", "event.type"),
        (THERE, "event: { type: a, source: x }", "unknown field"),
        (
            THERE,
            "event: { type: a, keep_headers: { 'x y': a } }",
            "is not a header",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { x-a: Type } }",
            "lowercase letters and digits",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { x-a: type } }",
            "is set by gatehouse",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { x-a: caller } }",
            "is set by gatehouse",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { x-a: data } }",
            "is set by gatehouse",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { x-a: a, x-b: a } }",
            "is there twice",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { authorization: a } }",
            "may not be stored",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { Cookie: a } }",
            "may not be stored",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { ce-id: a } }",
            "is removed",
        ),
        (
            THERE,
            "event: { type: a, keep_headers: { X-Forwarded-For: a } }",
            "is removed",
        ),
        (THERE, &many, "at most 16"),
        (
            "pointsman: { url: 'https://p' }",
            "event: { type: a }",
            "pointsman.url",
        ),
    ] {
        let found = read(pointsman, route).unwrap_err();
        assert!(found.contains(problem), "{route}: {found}");
    }
}

/// What a token says, without looking at its signature.
fn claims(token: &str) -> Value {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let (mut bits, mut count, mut bytes) = (0u32, 0, Vec::new());
    for letter in token.split('.').nth(1).unwrap().bytes() {
        let value = ALPHABET.iter().position(|known| *known == letter).unwrap();
        bits = bits << 6 | value as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    serde_json::from_slice(&bytes).unwrap()
}
