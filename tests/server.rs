//! gatehouse as a client and a function see it.

mod common;

use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn a_request_reaches_the_function_as_an_event() {
    let gate = start().await;
    let headers =
        "content-type: application/json\r\nauthorization: Bearer theirs\r\ncookie: a=1\r\n";
    let got = send(
        &gate.address,
        "POST",
        "/orders/42?notify=yes",
        "Shop.Example:443",
        headers,
        "{}",
    )
    .await;
    assert_eq!((got.status, got.body.as_str()), (200, "from the function"));
    assert_eq!(got.header("gatehouse-refused"), None);

    let seen = gate.calls.last();
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.target,
        "/tenants/shop/functions/orders-api/orders/42?notify=yes"
    );
    assert_eq!(seen.body, b"{}");
    assert_eq!(seen.header("host"), Some("Shop.Example:443"));
    assert_eq!(seen.header("content-type"), Some("application/json"));
    assert_eq!(seen.header("authorization"), Some("Bearer theirs"));
    assert_eq!(seen.header("cookie"), Some("a=1"));
    assert_eq!(seen.header("ce-specversion"), Some("1.0"));
    assert_eq!(seen.header("ce-source"), Some("/gatehouse/shop/all"));
    assert_eq!(seen.header("ce-type"), Some("http.request"));
    let time = seen.header("ce-time").unwrap();
    assert!(
        time.len() >= 20 && &time[10..11] == "T" && time.ends_with('Z'),
        "{time}"
    );
    assert!(!seen.header("ce-id").unwrap().is_empty());
    assert_eq!(seen.header("ce-caller"), None);
    assert_eq!(seen.header("x-forwarded-for"), Some("127.0.0.1"));
    assert_eq!(seen.header("x-forwarded-proto"), Some("http"));
    assert_eq!(seen.header("x-forwarded-host"), Some("shop.example"));

    // One trace for the answer and for what the function sees.
    let trace = got.header("gatehouse-trace").unwrap();
    assert_eq!(trace.len(), 32);
    assert!(seen.header("traceparent").unwrap().contains(trace));

    get(&gate, "/orders").await;
    assert_ne!(gate.calls.last().header("ce-id"), seen.header("ce-id"));
}

#[tokio::test]
async fn what_a_client_may_not_send_does_not_reach_the_function() {
    let gate = start().await;
    let forged = [
        "ce-caller",
        "CE-Caller",
        "ce_caller",
        "ce-type",
        "ce-anything",
        "marshalyard-token",
        "marshalyard_token",
        "roundhouse-token",
        "roundhouse-answer",
        "forwarded",
        "x-forwarded-for",
        "x_forwarded_for",
        "x-forwarded-port",
        "x-real-ip",
        "traceparent",
        "tracestate",
        "baggage",
        "keep-alive",
        "te",
        "upgrade",
        "proxy",
        "proxy-connection",
        "x-named",
        "x_named",
    ];
    let mut headers = String::from("connection: x-named, close\r\n");
    for name in forged {
        headers.push_str(&format!("{name}: forged\r\n{name}: forged\r\n"));
    }
    let request = format!("GET /orders HTTP/1.1\r\nhost: shop.example\r\n{headers}\r\n");
    assert_eq!(raw(&gate.address, &request).await.status, 200);

    let seen = gate.calls.last();
    for (name, value) in &seen.headers {
        assert!(!value.to_str().unwrap().contains("forged"), "{name}");
    }
    assert_eq!(seen.header("ce-type"), Some("http.request"));
    assert_eq!(seen.headers.get_all("x-forwarded-for").iter().count(), 1);
}

#[tokio::test]
async fn a_trusted_proxy_says_who_the_client_is() {
    let gate = start_with(", behind: ['127.0.0.0/8', '10.0.0.0/8']", ROUTES).await;
    // The client wrote the first one itself. The right-most that is no proxy of ours counts.
    let headers = "x-forwarded-for: 1.2.3.4, 203.0.113.9, 10.1.2.3\r\nx-forwarded-proto: https\r\n";
    send(&gate.address, "GET", "/orders", "shop.example", headers, "").await;
    let seen = gate.calls.last();
    assert_eq!(seen.header("x-forwarded-for"), Some("203.0.113.9"));
    assert_eq!(seen.header("x-forwarded-proto"), Some("https"));
}

#[tokio::test]
async fn routes_are_found_by_host_path_and_method() {
    let rest = "
hosts:
  shop.example: { tenant: shop }
  blog.example: { tenant: blog }
tenants:
  shop:
    routes:
      web: { host: shop.example, path: /*, to: web, access: public }
      orders: { host: shop.example, path: /orders/*, to: orders, access: public }
      new: { host: shop.example, path: /orders/new, methods: [POST], to: new, access: public }
      only-post: { host: shop.example, path: /hooks, methods: [POST], to: hooks, access: public }
  blog:
    routes:
      posts: { host: blog.example, path: /posts, to: posts, access: public }
";
    let gate = start_with("", rest).await;
    let cases = [
        ("shop.example", "GET", "/", "shop/functions/web/"),
        (
            "shop.example",
            "GET",
            "/ordersX",
            "shop/functions/web/ordersX",
        ),
        (
            "shop.example",
            "GET",
            "/orders",
            "shop/functions/orders/orders",
        ),
        (
            "shop.example",
            "GET",
            "/orders/",
            "shop/functions/orders/orders/",
        ),
        (
            "shop.example",
            "POST",
            "/orders/new",
            "shop/functions/new/orders/new",
        ),
        (
            "shop.example",
            "GET",
            "/orders/new",
            "shop/functions/orders/orders/new",
        ),
        ("shop.example.", "GET", "/", "shop/functions/web/"),
        (
            "blog.example",
            "GET",
            "/posts",
            "blog/functions/posts/posts",
        ),
    ];
    for (host, method, path, target) in cases {
        let got = send(&gate.address, method, path, host, "", "").await;
        assert_eq!(got.status, 200, "{method} {host}{path}");
        assert_eq!(
            gate.calls.last().target,
            format!("/tenants/{target}"),
            "{method} {host}{path}"
        );
    }
    // `/hooks` also fits `/*`, which takes what `only-post` does not.
    assert_eq!(
        send(&gate.address, "GET", "/hooks", "shop.example", "", "")
            .await
            .status,
        200
    );
    assert_eq!(
        gate.calls.last().target,
        "/tenants/shop/functions/web/hooks"
    );

    let before = gate.calls.all().len();
    let unknown_host = send(&gate.address, "GET", "/", "other.example", "", "").await;
    let unknown_path = send(&gate.address, "GET", "/nothing", "blog.example", "", "").await;
    assert_eq!((unknown_host.status, unknown_path.status), (404, 404));
    assert_eq!(unknown_host.body, unknown_path.body);
    assert_eq!(unknown_path.header("gatehouse-refused"), Some("no-route"));
    assert!(unknown_path.header("gatehouse-trace").is_some());
    assert_eq!(gate.calls.all().len(), before);
}

#[tokio::test]
async fn a_method_that_no_route_of_the_path_has_is_said_to_be_one() {
    let rest = "
hosts:
  shop.example: { tenant: shop }
tenants:
  shop:
    routes:
      hooks: { host: shop.example, path: /hooks, methods: [POST, PUT], to: hooks, access: public }
";
    let gate = start_with("", rest).await;
    let got = get(&gate, "/hooks").await;
    assert_eq!((got.status, got.header("allow")), (405, Some("POST, PUT")));
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn a_path_that_could_be_read_two_ways_is_refused() {
    let gate = start().await;
    for path in [
        "/orders/../admin",
        "/orders/./x",
        "/orders/..",
        "/orders/%2e%2e/admin",
        "/orders/%2E",
        "/orders/a%2Fb",
        "/orders/a%5cb",
        "/orders/a\\b",
        "/orders/a%00",
        "http://shop.example/orders",
    ] {
        let got = get(&gate, path).await;
        assert_eq!(got.status, 400, "{path}");
    }
    assert!(gate.calls.all().is_empty());
    assert_eq!(
        get(&gate, "/orders/a..b/.well-known?x=../..").await.status,
        200
    );
}

#[tokio::test]
async fn one_host_header_is_needed() {
    let gate = start().await;
    for headers in ["", "host: shop.example\r\nhost: shop.example\r\n"] {
        let request = format!("GET /orders HTTP/1.1\r\nconnection: close\r\n{headers}\r\n");
        assert_eq!(
            raw(&gate.address, &request).await.status,
            400,
            "{headers:?}"
        );
    }
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn what_a_function_answers_comes_back_without_what_is_ours() {
    let gate = start().await;
    for status in [200, 404, 429, 500] {
        let got = get(&gate, &format!("/orders/status-{status}")).await;
        assert_eq!(
            (got.status, got.body.as_str()),
            (status, "the function's words")
        );
        assert_eq!(got.header("x-own"), Some("kept"));
        for name in [
            "marshalyard-token",
            "gatehouse-refused",
            "ce-caller",
            "keep-alive",
        ] {
            assert_eq!(got.header(name), None, "{name}");
        }
    }
}

#[tokio::test]
async fn what_roundhouse_refuses_is_not_passed_off_as_the_functions() {
    let gate = start().await;
    let cases = [
        (401, 502),
        (403, 502),
        (404, 502),
        (400, 502),
        (429, 503),
        (500, 502),
        (502, 502),
        (504, 504),
        (413, 413),
    ];
    for (from, to) in cases {
        let got = get(&gate, &format!("/orders/refuse-{from}")).await;
        assert_eq!(got.status, to, "{from}");
        assert!(!got.body.contains("roundhouse"), "{}", got.body);
        assert!(got.header("gatehouse-refused").is_some());
        assert_eq!(got.header("roundhouse-refused"), None);
        assert_eq!(got.header("retry-after").is_some(), to == 503);
    }
}

#[tokio::test]
async fn a_body_that_is_too_large_is_refused() {
    let gate = start_with(", max_request_size: 10B", ROUTES).await;
    let got = send(
        &gate.address,
        "POST",
        "/orders",
        "shop.example",
        "",
        "12345678901",
    )
    .await;
    assert_eq!(got.status, 413);
    assert!(gate.calls.all().is_empty());
    // Without a length it shows only while it comes.
    let request = "POST /orders HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\n\
                   transfer-encoding: chunked\r\n\r\nb\r\n12345678901\r\n0\r\n\r\n";
    assert_eq!(raw(&gate.address, request).await.status, 413);
    let got = send(
        &gate.address,
        "POST",
        "/orders",
        "shop.example",
        "",
        "1234567890",
    )
    .await;
    assert_eq!(got.status, 200);
}

#[tokio::test]
async fn a_request_that_takes_too_long_is_given_up() {
    let rest = ROUTES.replace("access: public", "access: public, timeout: 200ms");
    let gate = start_with("", &rest).await;
    let got = get(&gate, "/orders/slow").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (504, Some("timeout"))
    );
}

#[tokio::test]
async fn an_answer_that_is_too_large_is_not_passed_on() {
    let gate = start().await;
    let got = get(&gate, "/orders/huge").await;
    assert_eq!(got.status, 502);
}

#[tokio::test]
async fn only_so_many_requests_of_a_route_run_at_once() {
    let rest = ROUTES.replace("access: public", "access: public, concurrency: 1");
    let gate = start_with("", &rest).await;
    let address = gate.address.clone();
    let first =
        tokio::spawn(
            async move { send(&address, "GET", "/orders/slow", "shop.example", "", "").await },
        );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = get(&gate, "/orders").await;
    assert_eq!(
        (second.status, second.header("retry-after")),
        (503, Some("1"))
    );
    assert_eq!(first.await.unwrap().status, 200);
    assert_eq!(get(&gate, "/orders").await.status, 200);
}

const PROXY: &str = ", behind: ['127.0.0.0/8']";

/// Begins an upload of `length` bytes as this client of a proxy, and sends only the first of them.
async fn slow_upload(gate: &Gate, client: &str, length: usize) -> TcpStream {
    let mut stream = TcpStream::connect(&gate.address).await.unwrap();
    let request = format!(
        "POST /orders HTTP/1.1\r\nhost: shop.example\r\nx-forwarded-for: {client}\r\n\
         content-length: {length}\r\n\r\nx"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

async fn upload(gate: &Gate, client: &str, body: &str) -> Got {
    let from = format!("x-forwarded-for: {client}\r\n");
    send(
        &gate.address,
        "POST",
        "/orders",
        "shop.example",
        &from,
        body,
    )
    .await
}

/// Any client may ask as often as it likes, so that only the other limits count.
async fn often() -> Gate {
    let rest = format!("defaults: {{ rate: {{ per_client: 1000/s, all: 1000/s }} }}{ROUTES}");
    start_with(PROXY, &rest).await
}

#[tokio::test]
async fn slow_uploads_keep_nobody_from_a_function() {
    let rest = ROUTES.replace("access: public", "access: public, concurrency: 1");
    let gate = start_with(PROXY, &rest).await;
    let mut slow = Vec::new();
    for _ in 0..5 {
        slow.push(slow_upload(&gate, "192.0.2.1", 2).await);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(get(&gate, "/orders").await.status, 200);
    assert_eq!(upload(&gate, "192.0.2.1", "{}").await.status, 200);
    assert_eq!(gate.calls.all().len(), 2);

    // Once the rest is there, it is passed on like any other.
    slow[0].write_all(b"y").await.unwrap();
    let mut answer = [0; 12];
    slow[0].read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 200");
    assert_eq!(gate.calls.last().body, b"xy");
}

#[tokio::test]
async fn one_client_cannot_have_all_uploads() {
    let gate = often().await;
    let mut slow = Vec::new();
    for _ in 0..40 {
        slow.push(slow_upload(&gate, "192.0.2.1", 2).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let got = upload(&gate, "192.0.2.1", "{}").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (503, Some("busy"))
    );
    assert_eq!(upload(&gate, "192.0.2.2", "{}").await.status, 200);
    // Without a body there is nothing to wait for.
    assert_eq!(get(&gate, "/orders").await.status, 200);
    // What it gives up is free again.
    drop(slow);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(upload(&gate, "192.0.2.1", "{}").await.status, 200);
}

#[tokio::test]
async fn one_client_cannot_have_all_the_room_for_bodies() {
    let gate = often().await;
    let whole = 1 << 20;
    let mut slow = Vec::new();
    for _ in 0..30 {
        slow.push(slow_upload(&gate, "192.0.2.1", whole).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let large = "x".repeat(whole);
    let other = upload(&gate, "192.0.2.2", &large);
    let other = tokio::time::timeout(Duration::from_secs(5), other).await;
    assert_eq!(other.expect("it waited for the other's").status, 200);
}

#[tokio::test]
async fn one_tenant_cannot_take_more_than_half() {
    let gate = start_with(", max_concurrency: 2", ROUTES).await;
    let address = gate.address.clone();
    let first =
        tokio::spawn(
            async move { send(&address, "GET", "/orders/slow", "shop.example", "", "").await },
        );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(get(&gate, "/orders").await.status, 503);
    assert_eq!(first.await.unwrap().status, 200);
}

#[tokio::test]
async fn without_roundhouse_the_client_is_told_to_try_later() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let gate = run(config(&url, "", ROUTES), Calls::default()).await;
    let got = send(&gate.address, "POST", "/orders", "shop.example", "", "{}").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (503, Some("unavailable"))
    );
}

#[tokio::test]
async fn the_old_token_of_roundhouse_goes_with_each_call() {
    let (url, calls) = start_roundhouse().await;
    let mut with_token = config(&url, "", ROUTES);
    with_token.roundhouse.token = Some("secret".into());
    let gate = run(with_token, calls).await;
    send(
        &gate.address,
        "GET",
        "/orders",
        "shop.example",
        "roundhouse-token: guess\r\n",
        "",
    )
    .await;
    let seen = gate.calls.last();
    assert_eq!(seen.headers.get_all("roundhouse-token").iter().count(), 1);
    assert_eq!(seen.header("roundhouse-token"), Some("secret"));
}

#[tokio::test]
async fn a_client_that_leaves_frees_its_place() {
    let rest = ROUTES.replace("access: public", "access: public, concurrency: 1");
    let gate = start_with("", &rest).await;
    let mut stream = TcpStream::connect(&gate.address).await.unwrap();
    let request = "GET /orders/slow HTTP/1.1\r\nhost: shop.example\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    stream.shutdown().await.unwrap();
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(get(&gate, "/orders").await.status, 200);
}

#[tokio::test]
async fn health_and_metrics_are_on_their_own_address() {
    let gate = start().await;
    get(&gate, "/orders").await;
    get(&gate, "/nothing").await;
    // The clients' address has none of them: a function may want those paths.
    assert_eq!(get(&gate, "/metrics").await.status, 404);

    for path in ["/healthz", "/readyz"] {
        let got = send(&gate.manage, "GET", path, "x", "", "").await;
        assert_eq!(got.status, 200, "{path}");
    }
    let metrics = send(&gate.manage, "GET", "/metrics", "x", "", "")
        .await
        .body;
    for line in [
        "gatehouse_requests_total{route=\"shop/all\",status=\"2xx\"} 1",
        "gatehouse_request_duration_seconds_count{route=\"shop/all\"} 1",
        "gatehouse_requests_running{route=\"shop/all\"} 0",
        "gatehouse_bytes_total{route=\"shop/all\",direction=\"out\"} 17",
        "gatehouse_unrouted_total{status=\"404\"} 2",
    ] {
        assert!(metrics.contains(line), "{line}\n{metrics}");
    }
    assert!(!metrics.contains("nothing"));
}
