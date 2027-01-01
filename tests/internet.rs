//! What a gateway that strangers reach has to do: rates, addresses, browsers and certificates.

mod common;

use common::*;

fn route(more: &str) -> String {
    ROUTES.replace("access: public", &format!("access: public, {more}"))
}

async fn from(gate: &Gate, address: &str) -> Got {
    let header = format!("x-forwarded-for: {address}\r\n");
    send(&gate.address, "GET", "/orders", "shop.example", &header, "").await
}

const PROXY: &str = ", behind: ['127.0.0.0/8']";

#[tokio::test]
async fn one_client_cannot_ask_faster_than_its_rate() {
    let gate = start_with(PROXY, &route("rate: { per_client: 2/m }")).await;
    for _ in 0..2 {
        assert_eq!(from(&gate, "203.0.113.1").await.status, 200);
    }
    let got = from(&gate, "203.0.113.1").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (429, Some("rate"))
    );
    assert_eq!(got.header("retry-after"), Some("30"));
    // Another client has its own.
    assert_eq!(from(&gate, "203.0.113.2").await.status, 200);
    assert_eq!(gate.calls.all().len(), 3);
    let metrics = send(&gate.manage, "GET", "/metrics", "x", "", "")
        .await
        .body;
    let line = "gatehouse_limited_total{route=\"shop/all\"} 1";
    assert!(metrics.contains(line), "{metrics}");
}

#[tokio::test]
async fn one_customer_with_many_ipv6_addresses_is_one_client() {
    let gate = start_with(PROXY, &route("rate: { per_client: 1/m }")).await;
    assert_eq!(from(&gate, "2001:db8:1:2::1").await.status, 200);
    assert_eq!(from(&gate, "2001:db8:1:2:ffff::9").await.status, 429);
    assert_eq!(from(&gate, "2001:db8:1:3::1").await.status, 200);
}

#[tokio::test]
async fn a_route_has_a_rate_for_all_together_and_it_fills_again() {
    let gate = start_with(PROXY, &route("rate: { all: 2/s }")).await;
    assert_eq!(from(&gate, "203.0.113.1").await.status, 200);
    assert_eq!(from(&gate, "203.0.113.2").await.status, 200);
    assert_eq!(from(&gate, "203.0.113.3").await.status, 429);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(from(&gate, "203.0.113.3").await.status, 200);
}

#[tokio::test]
async fn a_route_can_be_for_some_addresses_only() {
    let gate = start_with(
        PROXY,
        &route("allow_from: ['203.0.113.0/24', '2001:db8::/32']"),
    )
    .await;
    assert_eq!(from(&gate, "203.0.113.9").await.status, 200);
    assert_eq!(from(&gate, "2001:db8::5").await.status, 200);
    let got = from(&gate, "198.51.100.1").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (403, Some("not-allowed"))
    );
    // What the client wrote itself, left of what the proxy saw, does not count.
    assert_eq!(from(&gate, "203.0.113.9, 198.51.100.1").await.status, 403);
    assert_eq!(gate.calls.all().len(), 2);
}

const CORS: &str =
    "cors: { origins: ['https://shop.example'], headers: [content-type, authorization], \
                    max_age: 1h }, methods: [GET, POST]";

async fn preflight(gate: &Gate, origin: &str, method: &str) -> Got {
    let headers = format!("origin: {origin}\r\naccess-control-request-method: {method}\r\n");
    send(
        &gate.address,
        "OPTIONS",
        "/orders",
        "shop.example",
        &headers,
        "",
    )
    .await
}

#[tokio::test]
async fn a_browser_is_answered_without_starting_the_function() {
    let gate = start_with("", &route(CORS)).await;
    let got = preflight(&gate, "https://shop.example", "POST").await;
    assert_eq!(got.status, 204);
    assert_eq!(
        got.header("access-control-allow-origin"),
        Some("https://shop.example")
    );
    assert_eq!(got.header("access-control-allow-methods"), Some("POST"));
    assert_eq!(
        got.header("access-control-allow-headers"),
        Some("content-type, authorization")
    );
    assert_eq!(got.header("access-control-max-age"), Some("3600"));
    assert_eq!(got.header("access-control-allow-credentials"), None);
    assert_eq!(got.header("vary"), Some("origin"));

    let other = preflight(&gate, "https://evil.example", "POST").await;
    assert_eq!(other.header("access-control-allow-origin"), None);
    // A method that the route does not take.
    assert_eq!(
        preflight(&gate, "https://shop.example", "DELETE")
            .await
            .status,
        405
    );
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn gatehouse_alone_says_which_pages_may_read_an_answer() {
    let gate = start_with("", &route(CORS)).await;
    let ask = |origin: &'static str, path: &'static str| {
        let address = gate.address.clone();
        async move {
            let header = format!("origin: {origin}\r\n");
            send(&address, "GET", path, "shop.example", &header, "").await
        }
    };
    let got = ask("https://shop.example", "/orders/cors").await;
    assert_eq!(
        got.header("access-control-allow-origin"),
        Some("https://shop.example")
    );
    let got = ask("https://evil.example", "/orders/cors").await;
    assert_eq!(got.header("access-control-allow-origin"), None);
    assert_eq!(got.header("access-control-allow-credentials"), None);
    // Its own refusals too, or a page could not tell what went wrong.
    let got = ask("https://shop.example", "/orders/refuse-500").await;
    assert_eq!(got.status, 502);
    assert_eq!(
        got.header("access-control-allow-origin"),
        Some("https://shop.example")
    );
}

#[tokio::test]
async fn without_cors_the_function_answers_the_browser() {
    let gate = start().await;
    assert_eq!(
        preflight(&gate, "https://shop.example", "POST")
            .await
            .status,
        200
    );
    assert_eq!(gate.calls.last().method, "OPTIONS");
    let got = send(&gate.address, "GET", "/orders/cors", "shop.example", "", "").await;
    assert_eq!(got.header("access-control-allow-origin"), Some("*"));
}

#[tokio::test]
async fn a_certificate_is_only_asked_for_names_that_are_served() {
    let rest = format!("domain: apps.example\n{ROUTES}");
    let gate = start_with("", &rest).await;
    let ask = |query: &'static str| {
        let manage = gate.manage.clone();
        async move {
            let path = format!("/hosts{query}");
            send(&manage, "GET", &path, "x", "", "").await.status
        }
    };
    assert_eq!(ask("?domain=shop.example").await, 200);
    assert_eq!(ask("?domain=Shop.Apps.Example").await, 200);
    for no in [
        "?domain=other.example",
        "?domain=blog.apps.example",
        "?domain=apps.example",
        "",
    ] {
        assert_eq!(ask(no).await, 404, "{no}");
    }
    // Not where clients are.
    assert_eq!(get(&gate, "/hosts?domain=shop.example").await.status, 404);
}
