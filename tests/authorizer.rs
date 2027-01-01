//! A function that decides who may call a route.

mod common;

use std::time::Duration;

use common::*;

/// Routes of `shop`, each guarded by the function `check-session`.
fn routes(authorizer: &str, rest: &str) -> String {
    format!(
        "
hosts:
  shop.example: {{ tenant: shop }}
tenants:
  shop:
    routes:
      orders:
        host: shop.example
        path: /orders/*
        to: orders-api
        access: {{ authorizer: {{ function: check-session{authorizer} }} }}
{rest}"
    )
}

async fn gate(authorizer: &str, rest: &str) -> Gate {
    start_with("", &routes(authorizer, rest)).await
}

const KEPT: &str = ", identity: [authorization], keep: 1m";

async fn call(gate: &Gate, method: &str, path: &str, headers: &str) -> Got {
    send(&gate.address, method, path, "shop.example", headers, "").await
}

async fn with(gate: &Gate, token: &str) -> Got {
    let headers = format!("authorization: {token}\r\n");
    call(gate, "GET", "/orders/1", &headers).await
}

/// How often the authorizer and the target function were called.
fn asked(gate: &Gate) -> (usize, usize) {
    let all = gate.calls.all();
    let of = |name: &str| all.iter().filter(|seen| seen.target.contains(name)).count();
    (of("/check-session/"), of("/orders-api/"))
}

#[tokio::test]
async fn a_request_that_the_authorizer_lets_in_reaches_the_function_with_what_it_said() {
    let gate = gate("", "").await;
    let headers = "authorization: yes\r\nce-user: root\r\nce-context: forged\r\n\
                   ce-userissuer: forged\r\ngatehouse-user: root\r\nx-own: kept\r\n";
    let got = send(
        &gate.address,
        "POST",
        "/orders/1?full=1",
        "shop.example",
        headers,
        "the body",
    )
    .await;
    assert_eq!((got.status, got.body.as_str()), (200, "from the function"));

    let all = gate.calls.all();
    assert_eq!(all.len(), 2);
    let (check, call) = (&all[0], &all[1]);
    assert_eq!(
        check.target,
        "/tenants/shop/functions/check-session/orders/1?full=1"
    );
    assert_eq!(check.method, "POST");
    assert_eq!(check.header("ce-type"), Some("http.authorize"));
    assert_eq!(check.header("ce-source"), Some("/gatehouse/shop/orders"));
    assert_eq!(check.header("authorization"), Some("yes"));
    assert_eq!(check.header("x-own"), Some("kept"));
    assert_eq!(check.header("ce-user"), None);
    assert!(check.body.is_empty());

    assert_eq!(call.header("ce-type"), Some("http.request"));
    assert_eq!(call.header("ce-user"), Some("ann"));
    assert_eq!(
        call.header("ce-userissuer"),
        Some("gatehouse:shop:authorizer/check-session")
    );
    assert_eq!(call.header("ce-context"), Some("plan=gold"));
    assert_eq!(call.body, b"the body");
    assert_ne!(check.header("ce-id"), call.header("ce-id"));
}

#[tokio::test]
async fn one_that_names_nobody_leaves_the_client_without_a_name() {
    let gate = gate("", "").await;
    let got = call(
        &gate,
        "GET",
        "/orders/1",
        "authorization: nameless\r\nce-user: root\r\n",
    )
    .await;
    assert_eq!(got.status, 200);
    let seen = gate.calls.last();
    assert_eq!(seen.header("ce-user"), None);
    assert_eq!(seen.header("ce-userissuer"), None);
}

#[tokio::test]
async fn the_authorizer_says_no() {
    let gate = gate("", "").await;
    for (token, status) in [("no", 401), ("not-you", 403)] {
        let got = with(&gate, token).await;
        assert_eq!(got.status, status, "{token}");
        assert_eq!(got.header("gatehouse-refused"), Some("not-allowed"));
        assert!(!got.body.contains("words"), "{}", got.body);
    }
    assert_eq!(asked(&gate), (2, 0));
}

#[tokio::test]
async fn nobody_is_let_in_because_the_check_failed() {
    let gate = gate(", timeout: 200ms", "").await;
    for token in ["broken", "moved", "gone", "slow", "much", "two"] {
        let got = with(&gate, token).await;
        assert_eq!(got.status, 503, "{token}");
        assert_eq!(got.header("gatehouse-refused"), Some("unavailable"));
    }
    assert_eq!(asked(&gate).1, 0);
}

#[tokio::test]
async fn without_a_header_of_identity_nothing_is_asked() {
    let gate = gate(", identity: [authorization, x-key]", "").await;
    for headers in [
        "",
        "authorization: yes\r\n",
        "authorization: yes\r\nx-key:\r\n",
        // Named by `Connection`, it goes no further than gatehouse.
        "authorization: yes\r\nx-key: 1\r\nconnection: x-key\r\n",
    ] {
        let got = call(&gate, "GET", "/orders/1", headers).await;
        assert_eq!(got.status, 401, "{headers}");
    }
    assert_eq!(asked(&gate), (0, 0));
}

#[tokio::test]
async fn an_answer_is_asked_for_every_time_unless_kept() {
    let gate = gate("", "").await;
    with(&gate, "yes").await;
    with(&gate, "yes").await;
    assert_eq!(asked(&gate), (2, 2));
}

#[tokio::test]
async fn a_kept_answer_is_for_the_same_request_alone() {
    let gate = gate(KEPT, "").await;
    for _ in 0..2 {
        assert_eq!(with(&gate, "yes").await.status, 200);
    }
    assert_eq!(asked(&gate), (1, 2));
    assert_eq!(gate.calls.last().header("ce-user"), Some("ann"));
    assert_eq!(gate.calls.last().header("ce-context"), Some("plan=gold"));

    let token = "authorization: yes\r\n";
    let others = [
        ("GET", "/orders/1", "authorization: other\r\n"),
        (
            "GET",
            "/orders/1",
            "authorization: yes\r\nauthorization: other\r\n",
        ),
        ("DELETE", "/orders/1", token),
        ("GET", "/orders/2", token),
        ("GET", "/orders/1?all=1", token),
    ];
    for (count, (method, path, headers)) in others.into_iter().enumerate() {
        assert_eq!(call(&gate, method, path, headers).await.status, 200);
        assert_eq!(asked(&gate).0, count + 2, "{method} {path} {headers}");
    }
}

#[tokio::test]
async fn a_no_is_kept_too_and_a_failure_is_not() {
    let gate = gate(KEPT, "").await;
    for _ in 0..2 {
        assert_eq!(with(&gate, "no").await.status, 401);
        assert_eq!(with(&gate, "not-you").await.status, 403);
    }
    assert_eq!(asked(&gate).0, 2);
    for _ in 0..2 {
        assert_eq!(with(&gate, "broken").await.status, 503);
    }
    assert_eq!(asked(&gate).0, 4);
}

#[tokio::test]
async fn a_kept_answer_ends_with_its_time_or_a_change_of_its_authorizer() {
    let (url, calls) = start_roundhouse().await;
    let short = routes(", identity: [authorization], keep: 1s", "");
    let gate = run(config(&url, "", &short), calls).await;
    with(&gate, "yes").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    with(&gate, "yes").await;
    assert_eq!(asked(&gate).0, 2);

    gate.state.reload(config(&url, "", &routes(KEPT, "")));
    with(&gate, "yes").await;
    with(&gate, "yes").await;
    assert_eq!(asked(&gate).0, 3);
    // A reload is often for another tenant.
    gate.state.reload(config(&url, "", &routes(KEPT, "")));
    with(&gate, "yes").await;
    assert_eq!(asked(&gate).0, 3);
}

#[tokio::test]
async fn strangers_use_up_the_budget_of_asking_and_not_that_of_the_route() {
    let gate = gate(KEPT, "        rate: { all: 3/h }\n").await;
    assert_eq!(with(&gate, "yes").await.status, 200);
    for token in ["no", "not-you"] {
        assert_ne!(with(&gate, token).await.status, 200);
    }
    let got = with(&gate, "another").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (429, Some("rate"))
    );
    assert_eq!(asked(&gate).0, 3);
    // Who is known by now is not in their way.
    assert_eq!(with(&gate, "yes").await.status, 200);
}

#[tokio::test]
async fn no_more_are_asked_at_once_than_the_route_may_run() {
    let gate = gate("", "        concurrency: 1\n").await;
    let (one, two) = tokio::join!(with(&gate, "slow"), with(&gate, "slow"));
    let mut both = [one.status, two.status];
    both.sort_unstable();
    assert_eq!(both, [200, 503]);
    assert_eq!(asked(&gate).0, 1);
}

#[tokio::test]
async fn what_comes_before_the_authorizer() {
    let rest = "        cors: { origins: ['https://shop.example'] }\n        \
                allow_from: [127.0.0.1]\n";
    let gate = gate(KEPT, rest).await;
    let headers = "origin: https://shop.example\r\naccess-control-request-method: GET\r\n";
    let got = call(&gate, "OPTIONS", "/orders/1", headers).await;
    assert_eq!(got.status, 204);
    assert_eq!(asked(&gate), (0, 0));

    let got = with(&gate, "yes").await;
    assert_eq!(got.status, 200);
}

#[tokio::test]
async fn each_asking_is_counted() {
    let gate = gate(KEPT, "").await;
    with(&gate, "yes").await;
    with(&gate, "yes").await;
    let got = send(&gate.manage, "GET", "/metrics", "x", "", "").await;
    let line = "gatehouse_authorizer_calls_total{route=\"shop/orders\"} 1";
    assert!(got.body.contains(line), "{}", got.body);
}
