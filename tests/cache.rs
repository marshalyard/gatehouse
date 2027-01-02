//! Answers that are given again without the function.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use http::{HeaderName, HeaderValue, Method, Request};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use telegraph::server::{answer, serve, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::sleep;

const SHOP: &str = "
hosts:
  shop.example: { tenant: shop }
  www.example: { tenant: shop }
  bank.example: { tenant: bank }
tenants:
  shop:
    routes:
      page:
        host: shop.example
        path: /page/*
        to: page
        access: public
        rate: { per_client: 1000/s, all: 1000/s }
        cache: { max: 5m, vary: [accept-language] }
      same: { host: www.example, path: /page/*, to: page, access: public, cache: { max: 5m } }
      one: { host: shop.example, path: /one/*, to: page, access: public, concurrency: 1, cache: { max: 5m } }
  bank:
    routes:
      page: { host: bank.example, path: /page/*, to: page, access: public, cache: { max: 5m } }
";

/// A function whose answer counts its calls and says all that it got. The path says more.
struct Page {
    gate: Gate,
    calls: Arc<AtomicU32>,
}

async fn page(request: Request<Incoming>, calls: Arc<AtomicU32>) -> Reply {
    let (head, body) = request.into_parts();
    let _ = body.collect().await;
    let number = calls.fetch_add(1, Ordering::SeqCst) + 1;
    let path = head.uri.path().to_string();
    if path.contains("slow") {
        sleep(Duration::from_millis(400)).await;
    }
    if head.method != Method::GET {
        let status = if path.contains("bad") { 400 } else { 200 };
        return answer(status.try_into().unwrap(), "changed");
    }
    let mut lines: Vec<String> = head
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
        .collect();
    lines.sort();
    let mut text = format!("call {number}\n{}", lines.join("\n"));
    if path.contains("large") {
        text = "x".repeat((1 << 20) + 1);
    }
    let mut reply = answer(http::StatusCode::OK, &text);
    let mut say = |name: &'static str, value: &'static str| {
        let name = HeaderName::from_static(name);
        reply
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    };
    say("etag", "\"v1\"");
    if path.contains("brief") {
        say("cache-control", "max-age=1");
    } else if !path.contains("silent") {
        say("cache-control", "max-age=60");
    }
    if path.contains("cookie") {
        say("set-cookie", "a=1");
    }
    reply
}

impl Page {
    async fn start() -> Self {
        Self::with(SHOP).await
    }

    async fn with(routes: &str) -> Self {
        Self::with_server("", routes).await
    }

    async fn with_server(more: &str, routes: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicU32::new(0));
        let counted = calls.clone();
        let never = std::future::pending();
        tokio::spawn(serve(listener, 256, never, move |request| {
            page(request, counted.clone())
        }));
        let server = format!(", behind: ['127.0.0.0/8']{more}");
        let gate = run(config(&url, &server, routes), Calls::default()).await;
        Self { gate, calls }
    }

    async fn ask(&self, method: &str, host: &str, path: &str, headers: &str) -> Got {
        send(&self.gate.address, method, path, host, headers, "").await
    }

    async fn get(&self, path: &str, headers: &str) -> Got {
        self.ask("GET", "shop.example", path, headers).await
    }

    fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn a_second_client_gets_the_same_without_a_call() {
    let page = Page::start().await;
    let first = page.get("/page/a", "").await;
    assert_eq!(first.status, 200);
    assert_eq!(
        first.header("cache-status"),
        Some("gatehouse; fwd=miss; stored")
    );
    sleep(Duration::from_millis(1100)).await;
    let second = page
        .get("/page/a", "x-forwarded-for: 198.51.100.7\r\n")
        .await;
    assert_eq!((second.status, &second.body), (200, &first.body));
    let status = second.header("cache-status").unwrap();
    assert!(status.starts_with("gatehouse; hit; ttl=5"), "{status}");
    assert_eq!(second.header("age"), Some("1"));
    assert_eq!(second.header("cache-control"), Some("max-age=60"));
    assert_ne!(
        second.header("gatehouse-trace"),
        first.header("gatehouse-trace")
    );
    assert_eq!(page.calls(), 1);

    // The body is left out, and nothing else.
    let head = page.ask("HEAD", "shop.example", "/page/a", "").await;
    assert_eq!((head.status, head.body.as_str()), (200, ""));
    assert_eq!(
        head.header("content-length"),
        second.header("content-length")
    );
    let had = page
        .get("/page/a", "if-none-match: \"v0\", \"v1\"\r\n")
        .await;
    assert_eq!((had.status, had.body.as_str()), (304, ""));
    assert_eq!(had.header("etag"), Some("\"v1\""));
    assert_eq!(page.calls(), 1);
    let metrics = send(&page.gate.manage, "GET", "/metrics", "x", "", "").await;
    let line = "gatehouse_cached_total{route=\"shop/page\"} 3";
    assert!(metrics.body.contains(line), "{}", metrics.body);
}

#[tokio::test]
async fn a_head_request_keeps_the_answer_for_others() {
    let page = Page::start().await;
    let head = page.ask("HEAD", "shop.example", "/page/a", "").await;
    assert_eq!((head.status, head.body.as_str()), (200, ""));
    let got = page.get("/page/a", "").await;
    assert!(got.body.starts_with("call 1\n"), "{}", got.body);
}

#[tokio::test]
async fn what_is_another_question_gets_another_answer() {
    let page = Page::start().await;
    let german = "accept-language: de\r\n";
    page.get("/page/a", "").await;
    for (host, path, headers) in [
        ("shop.example", "/page/b", ""),
        ("shop.example", "/page/a?", ""),
        ("shop.example", "/page/a?x=1", ""),
        ("shop.example", "/page/a?x=2", ""),
        ("shop.example", "/page/a", german),
        ("shop.example", "/page/a", "accept-language: en\r\n"),
        (
            "shop.example",
            "/page/a",
            "accept-language: de\r\naccept-language: en\r\n",
        ),
        ("shop.example", "/page/a", "x-forwarded-proto: https\r\n"),
        ("www.example", "/page/a", ""),
        ("bank.example", "/page/a", ""),
    ] {
        let before = page.calls();
        for _ in 0..2 {
            let got = page.ask("GET", host, path, headers).await;
            let call = format!("call {}\n", before + 1);
            assert!(
                got.body.starts_with(&call),
                "{host}{path} {headers}{}",
                got.body
            );
        }
    }
}

/// Whoever sends a header that the key does not have must not change what the others get: "cache
/// poisoning". And nobody's own headers may be in what others get.
#[tokio::test]
async fn no_header_outside_of_the_key_reaches_the_function() {
    let page = Page::start().await;
    let names = [
        "x-forwarded-host: evil.example",
        "x-forwarded-for: 198.51.100.7",
        "x-forwarded-scheme: nothttps",
        "x-original-url: /admin",
        "x-http-method-override: POST",
        "x-host: evil.example",
        "forwarded: host=evil.example",
        "user-agent: evil",
        "accept: evil/evil",
        "accept-encoding: evil",
        "origin: https://evil.example",
        "referer: https://evil.example",
        "range: bytes=0-1",
        "if-modified-since: Thu, 01 Jan 2026 00:00:00 GMT",
        "if-none-match: \"evil\"",
        "cache-control: no-cache",
        "pragma: no-cache",
        "accept_language: evil",
        "x-api-key: evil",
        "max-forwards: 0",
    ];
    for (number, line) in names.iter().enumerate() {
        let path = format!("/page/{number}");
        let evil = page.get(&path, &format!("{line}\r\n")).await;
        for bad in [
            "evil",
            "198.51",
            "x-forwarded-for",
            "range",
            "if-",
            "nothttps",
            "/admin",
            "pragma",
        ] {
            assert!(!evil.body.contains(bad), "{line}: {}", evil.body);
        }
        let plain = page.get(&path, "").await;
        assert_eq!(plain.body, evil.body, "{line}");
        assert_eq!(page.calls() as usize, number + 1, "{line}");
    }

    // The name of the host, as often as it is written differently.
    let odd = page.ask("GET", "Shop.Example:1337", "/page/host", "").await;
    assert!(odd.body.contains("\nhost: shop.example\n"), "{}", odd.body);
    assert!(!odd.body.contains("1337"), "{}", odd.body);
}

/// `Connection` has a header removed on the way. The function then does not see it, so it cannot be in
/// the key either.
#[tokio::test]
async fn a_header_that_is_removed_on_the_way_is_not_in_the_key() {
    let page = Page::start().await;
    let request =
        "GET /page/a HTTP/1.1\r\nhost: shop.example\r\nconnection: close, accept-language\r\n\
                   accept-language: de\r\n\r\n";
    let got = raw(&page.gate.address, request).await;
    assert!(!got.body.contains("accept-language"), "{}", got.body);
    let german = page.get("/page/a", "accept-language: de\r\n").await;
    assert!(
        german.body.contains("accept-language: de"),
        "{}",
        german.body
    );
}

#[tokio::test]
async fn what_is_about_a_person_is_passed_on_and_not_kept() {
    let page = Page::start().await;
    for (number, line) in ["authorization: Bearer ann", "cookie: session=ann"]
        .iter()
        .enumerate()
    {
        let path = format!("/page/{number}");
        let before = page.calls();
        let own = page.get(&path, &format!("{line}\r\nx-other: 1\r\n")).await;
        assert!(
            own.body.contains(line) && own.body.contains("x-other"),
            "{}",
            own.body
        );
        assert_eq!(own.header("cache-status"), Some("gatehouse; fwd=bypass"));
        let plain = page.get(&path, "").await;
        assert!(!plain.body.contains("ann"), "{}", plain.body);
        // Nor does that person get what others do.
        page.get(&path, &format!("{line}\r\n")).await;
        assert_eq!(page.calls(), before + 3);
    }
    // A body may say anything, and the key does not have it.
    let address = &page.gate.address;
    for _ in 0..2 {
        let got = send(address, "GET", "/page/body", "shop.example", "", "evil").await;
        assert_eq!(got.header("cache-status"), Some("gatehouse; fwd=bypass"));
    }
}

#[tokio::test]
async fn a_function_decides_what_is_kept() {
    let page = Page::start().await;
    for path in ["/page/silent", "/page/cookie", "/page/large"] {
        let before = page.calls();
        for _ in 0..2 {
            let got = page.get(path, "").await;
            assert_eq!(got.status, 200);
            assert_eq!(
                got.header("cache-status"),
                Some("gatehouse; fwd=miss"),
                "{path}"
            );
        }
        assert_eq!(page.calls(), before + 2, "{path}");
    }
    page.get("/page/brief", "").await;
    sleep(Duration::from_millis(1100)).await;
    let before = page.calls();
    page.get("/page/brief", "").await;
    assert_eq!(page.calls(), before + 1);
}

#[tokio::test]
async fn one_asks_for_all() {
    let page = Arc::new(Page::start().await);
    // Of a route that only one may be at. Those who wait are at none.
    let asked: Vec<_> = (0..20)
        .map(|_| {
            let page = page.clone();
            tokio::spawn(async move { page.get("/one/slow", "").await })
        })
        .collect();
    let mut collapsed = 0;
    for got in asked {
        let got = got.await.unwrap();
        assert_eq!(got.status, 200, "{}", got.head);
        assert!(got.body.starts_with("call 1\n"));
        let status = got.header("cache-status").unwrap();
        collapsed += u32::from(status == "gatehouse; fwd=miss; collapsed");
    }
    assert!(collapsed > 10, "{collapsed}");
    assert_eq!(page.calls(), 1);

    // If nothing may be kept, each asks for itself, and not one after the other.
    let began = std::time::Instant::now();
    let asked: Vec<_> = (0..10)
        .map(|_| {
            let page = page.clone();
            tokio::spawn(async move { page.get("/page/slow-silent", "").await.status })
        })
        .collect();
    for got in asked {
        assert_eq!(got.await.unwrap(), 200);
    }
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(page.calls(), 11);
}

/// Or those of one tenant could take all connections.
#[tokio::test]
async fn only_so_many_of_a_tenant_wait() {
    let page = Arc::new(Page::with_server(", max_concurrency: 4", SHOP).await);
    let asked: Vec<_> = (0..12)
        .map(|_| {
            let page = page.clone();
            tokio::spawn(async move { page.get("/one/slow", "").await.status })
        })
        .collect();
    sleep(Duration::from_millis(200)).await;
    let other = page.ask("GET", "bank.example", "/page/a", "").await;
    assert_eq!(other.status, 200);
    let mut busy = 0;
    for status in asked {
        let status = status.await.unwrap();
        assert!(status == 200 || status == 503, "{status}");
        busy += u32::from(status == 503);
    }
    // One asks and four wait.
    assert_eq!(busy, 7);
    assert_eq!(page.calls(), 2);
}

#[tokio::test]
async fn if_the_one_who_asks_leaves_another_does() {
    let page = Arc::new(Page::start().await);
    let mut first = TcpStream::connect(&page.gate.address).await.unwrap();
    let request = b"GET /page/slow HTTP/1.1\r\nhost: shop.example\r\n\r\n";
    first.write_all(request).await.unwrap();
    sleep(Duration::from_millis(150)).await;
    let others: Vec<_> = (0..5)
        .map(|_| {
            let page = page.clone();
            tokio::spawn(async move { page.get("/page/slow", "").await })
        })
        .collect();
    sleep(Duration::from_millis(100)).await;
    drop(first);
    for got in others {
        assert_eq!(got.await.unwrap().status, 200);
    }
    assert_eq!(page.calls(), 2);
}

#[tokio::test]
async fn a_change_at_an_address_forgets_its_answers() {
    let page = Page::start().await;
    for (method, path, is_forgotten) in [
        ("POST", "/page/a", true),
        ("DELETE", "/page/a", true),
        ("OPTIONS", "/page/a", false),
        ("POST", "/page/b", false),
        ("POST at www.example", "/page/a", false),
        ("POST", "/page/bad", false),
    ] {
        let asked = if path == "/page/bad" { path } else { "/page/a" };
        page.get(asked, "").await;
        let (method, host) = method
            .split_once(" at ")
            .unwrap_or((method, "shop.example"));
        let changed = page.ask(method, host, path, "").await;
        assert_eq!(
            changed.header("cache-status"),
            Some("gatehouse; fwd=method")
        );
        let before = page.calls();
        page.get(asked, "").await;
        assert_eq!(
            page.calls() - before,
            u32::from(is_forgotten),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn a_page_of_another_address_gets_its_own_permission() {
    let routes = SHOP.replace(
        "cache: { max: 5m, vary: [accept-language] }",
        "cache: { max: 5m }\n        cors: { origins: ['https://a.example', 'https://b.example'] }",
    );
    let page = Page::with(&routes).await;
    for origin in ["https://a.example", "https://b.example"] {
        let got = page.get("/page/a", &format!("origin: {origin}\r\n")).await;
        assert_eq!(got.header("access-control-allow-origin"), Some(origin));
    }
    let got = page.get("/page/a", "").await;
    assert_eq!(got.header("access-control-allow-origin"), None);
    assert_eq!(page.calls(), 1);
}

#[tokio::test]
async fn a_new_config_begins_anew() {
    let page = Page::start().await;
    page.get("/page/a", "").await;
    page.gate.state.forget();
    page.get("/page/a", "").await;
    assert_eq!(page.calls(), 2);
}
