//! Users of an application, whose tokens come from a provider.

mod common;

use common::*;
use serde_json::{json, Value};
use telegraph::testing::Provider;
use tempfile::TempDir;

struct Setup {
    gate: Gate,
    provider: Provider,
    url: String,
    _dir: TempDir,
}

/// Two tenants who trust the same provider, each for its own application.
fn routes(provider: &Provider, more: &str, rest: &str) -> String {
    let issuer = &provider.issuer;
    format!(
        "
hosts:
  shop.example: {{ tenant: shop }}
  blog.example: {{ tenant: blog }}
tenants:
  shop:
    routes:
      orders:
        host: shop.example
        path: /orders/*
        to: orders-api
        access: {{ jwt: {{ issuer: '{issuer}', audience: shop-api{more} }} }}
{rest}
  blog:
    routes:
      posts:
        host: blog.example
        path: /*
        to: posts
        access: {{ jwt: {{ issuer: '{issuer}', audience: blog-api }} }}
"
    )
}

async fn setup(more: &str, rest: &str) -> Setup {
    let dir = TempDir::new().unwrap();
    let provider = Provider::new(dir.path()).await;
    let (url, calls) = start_roundhouse().await;
    let config = config(&url, &allowing(&provider), &routes(&provider, more, rest));
    Setup {
        gate: run(config, calls).await,
        provider,
        url,
        _dir: dir,
    }
}

fn allowing(provider: &Provider) -> String {
    format!(", allow_internal: ['{}']", provider.origin())
}

fn anna() -> Value {
    json!({ "sub": "anna", "aud": "shop-api" })
}

fn with(name: &str, value: Value) -> Value {
    let mut claims = anna();
    claims[name] = value;
    claims
}

impl Setup {
    async fn call(&self, headers: &str) -> Got {
        send(
            &self.gate.address,
            "GET",
            "/orders/1",
            "shop.example",
            headers,
            "",
        )
        .await
    }

    async fn show(&self, token: &str) -> Got {
        self.call(&format!("authorization: Bearer {token}\r\n"))
            .await
    }

    async fn claiming(&self, claims: Value) -> Got {
        self.show(&self.provider.token(claims)).await
    }
}

#[tokio::test]
async fn the_function_learns_who_calls_it() {
    let setup = setup("", "").await;
    let token = setup.provider.token(anna());
    let headers = format!(
        "authorization: bearer {token}\r\nce-user: root\r\nce-userissuer: forged\r\nce-context: forged\r\n"
    );
    let got = setup.call(&headers).await;
    assert_eq!((got.status, got.body.as_str()), (200, "from the function"));
    let seen = setup.gate.calls.last();
    assert_eq!(seen.header("ce-user"), Some("anna"));
    assert_eq!(
        seen.header("ce-userissuer"),
        Some(setup.provider.issuer.as_str())
    );
    assert_eq!(seen.header("ce-context"), None);
    // It belongs to the application, which may want to know more.
    assert_eq!(
        seen.header("authorization"),
        Some(&*format!("bearer {token}"))
    );
    assert_eq!(seen.headers.get_all("ce-user").iter().count(), 1);
}

#[tokio::test]
async fn without_a_right_token_nothing_reaches_the_function() {
    let setup = setup("", "").await;
    let token = setup.provider.token(anna());
    for headers in [
        String::new(),
        "authorization: Bearer\r\n".into(),
        "authorization: Bearer \r\n".into(),
        format!("authorization: {token}\r\n"),
        format!("authorization: Basic {token}\r\n"),
        // Whoever looks at the other one would see someone else.
        format!("authorization: Bearer {token}\r\nauthorization: Bearer {token}\r\n"),
        format!("x-token: {token}\r\ncookie: token={token}\r\n"),
        // Named by `Connection`, it goes no further than gatehouse.
        format!("authorization: Bearer {token}\r\nconnection: authorization\r\n"),
    ] {
        let got = setup.call(&headers).await;
        assert_eq!(got.status, 401, "{headers}");
        assert_eq!(got.header("gatehouse-refused"), Some("not-allowed"));
        let asks = got.header("www-authenticate").unwrap();
        assert!(asks.starts_with("Bearer"), "{asks}");
    }
    let target = format!("/orders/1?access_token={token}");
    let got = send(&setup.gate.address, "GET", &target, "shop.example", "", "").await;
    assert_eq!(got.status, 401);
    assert!(setup.gate.calls.all().is_empty());
}

#[tokio::test]
async fn a_token_for_another_or_of_another_time_is_refused() {
    let setup = setup("", "").await;
    for claims in [
        with("aud", json!("blog-api")),
        with("iss", json!("https://login.example")),
        with("exp", json!(1_000_000)),
        with("sub", Value::Null),
        // The function would read another name than the one that was signed, or none.
        with("sub", json!(" anna")),
        with("sub", json!("anna\r\nce-context: admin")),
        with("sub", json!("änna")),
    ] {
        let got = setup.claiming(claims.clone()).await;
        assert_eq!(got.status, 401, "{claims}");
        // Why is for the tenant's log.
        assert_eq!(got.body, "not allowed");
        assert_eq!(
            got.header("www-authenticate"),
            Some("Bearer error=\"invalid_token\"")
        );
    }
    assert!(setup.gate.calls.all().is_empty());
    let token = setup.provider.token(with("aud", json!("blog-api")));
    let headers = format!("authorization: Bearer {token}\r\n");
    let got = send(
        &setup.gate.address,
        "GET",
        "/",
        "blog.example",
        &headers,
        "",
    )
    .await;
    assert_eq!(got.status, 200);
}

#[tokio::test]
async fn all_scopes_have_to_be_there() {
    let setup = setup(", scopes: [orders.read, orders.write]", "").await;
    for claims in [
        with("scope", json!("openid orders.write orders.read")),
        with("scp", json!(["orders.read", "orders.write"])),
        with("scp", json!("orders.read orders.write")),
    ] {
        assert_eq!(setup.claiming(claims.clone()).await.status, 200, "{claims}");
    }
    for claims in [
        anna(),
        with("scope", json!("orders.read")),
        with("scope", json!("orders.read orders.writer")),
        with("scope", json!("orders.read,orders.write")),
        with(
            "scope",
            json!({ "orders.read": true, "orders.write": true }),
        ),
    ] {
        let got = setup.claiming(claims.clone()).await;
        assert_eq!(got.status, 403, "{claims}");
        assert_eq!(
            got.header("www-authenticate"),
            Some("Bearer error=\"insufficient_scope\", scope=\"orders.read orders.write\"")
        );
    }
}

#[tokio::test]
async fn a_route_can_ask_for_claims() {
    let more = ", require: { groups: [admins, staff], email_verified: [true] }";
    let setup = setup(more, "").await;
    let claiming = async |groups: Value, verified: Value| {
        let mut claims = with("groups", groups);
        claims["email_verified"] = verified;
        setup.claiming(claims).await.status
    };
    assert_eq!(claiming(json!(["users", "staff"]), json!(true)).await, 200);
    assert_eq!(claiming(json!("admins"), json!(true)).await, 200);
    for (groups, verified) in [
        (json!(["users"]), json!(true)),
        (json!([]), json!(true)),
        (json!("admins staff"), json!(true)),
        (json!("administrators"), json!(true)),
        (json!({ "admins": true }), json!(true)),
        (json!([["admins"]]), json!(true)),
        (Value::Null, json!(true)),
        (json!("admins"), json!(false)),
        (json!("admins"), json!("true")),
        (json!("admins"), Value::Null),
    ] {
        let case = format!("{groups} {verified}");
        assert_eq!(claiming(groups, verified).await, 403, "{case}");
    }
}

#[tokio::test]
async fn nobody_is_let_in_while_the_keys_are_not_known() {
    let setup = setup("", "").await;
    setup.provider.set_down(true);
    let got = setup.claiming(anna()).await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (503, Some("unavailable"))
    );
    assert!(!got.body.contains("127.0.0.1"), "{}", got.body);
    assert!(setup.gate.calls.all().is_empty());
}

#[tokio::test]
async fn keys_are_kept_over_reloads_and_known_ones_work_without_the_provider() {
    let setup = setup("", "").await;
    assert_eq!(setup.claiming(anna()).await.status, 200);
    let same = config(
        &setup.url,
        &allowing(&setup.provider),
        &routes(&setup.provider, "", ""),
    );
    setup.gate.state.reload(same);
    setup.provider.set_down(true);
    assert_eq!(setup.claiming(anna()).await.status, 200);
    assert_eq!(setup.provider.asked(), 1);
}

#[tokio::test]
async fn what_strangers_make_up_for_one_tenant_does_not_reach_another() {
    let setup = setup("", "").await;
    assert_eq!(setup.claiming(anna()).await.status, 200);
    let token = setup.provider.token(with("aud", json!("blog-api")));
    let headers = format!("authorization: Bearer {token}\r\n");
    let blog = async |headers: &str| {
        send(&setup.gate.address, "GET", "/", "blog.example", headers, "").await
    };
    assert_eq!(blog(&headers).await.status, 200);
    // Each has asked for the keys itself.
    assert_eq!(setup.provider.asked(), 2);
    let header = json!({ "alg": "EdDSA", "kid": "made up" });
    for _ in 0..5 {
        let made_up = setup.provider.sign(&header, anna());
        assert_eq!(setup.show(&made_up).await.status, 401);
    }
    assert_eq!(blog(&headers).await.status, 200);
    assert_eq!(setup.claiming(anna()).await.status, 200);
}

#[tokio::test]
async fn who_waits_for_a_slow_provider_is_not_in_the_way_of_known_keys() {
    // It takes connections, and never says anything.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = silent.local_addr().unwrap();
    let rest = format!(
        "        concurrency: 1
      slow:
        host: shop.example
        path: /slow
        to: orders-api
        concurrency: 1
        access: {{ jwt: {{ issuer: 'http://{address}', audience: shop-api }} }}
"
    );
    let dir = TempDir::new().unwrap();
    let provider = Provider::new(dir.path()).await;
    let (url, calls) = start_roundhouse().await;
    let allow = format!(
        ", max_concurrency: 2, allow_internal: ['{}', 'http://{address}']",
        provider.origin()
    );
    let gate = run(config(&url, &allow, &routes(&provider, "", &rest)), calls).await;
    let headers = format!("authorization: Bearer {}\r\n", provider.token(anna()));
    let ask =
        async |path: &str| send(&gate.address, "GET", path, "shop.example", &headers, "").await;
    assert_eq!(ask("/orders/1").await.status, 200);
    let waiting = async {
        // The first waits, and its tenant has no place for a second.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let got = ask("/slow").await;
        assert_eq!(
            (got.status, got.header("gatehouse-refused")),
            (503, Some("busy"))
        );
        assert_eq!(ask("/orders/1").await.status, 200);
    };
    tokio::select! {
        got = ask("/slow") => panic!("{got:?}"),
        () = waiting => {}
    }
}

#[tokio::test]
async fn a_preflight_needs_no_token_and_the_rate_counts_guesses() {
    let rest =
        "        cors: { origins: ['https://shop.example'] }\n        rate: { per_client: 3/h }\n";
    let setup = setup("", rest).await;
    let headers = "origin: https://shop.example\r\naccess-control-request-method: GET\r\n";
    let got = send(
        &setup.gate.address,
        "OPTIONS",
        "/orders/1",
        "shop.example",
        headers,
        "",
    )
    .await;
    assert_eq!(got.status, 204);
    assert_eq!(setup.show("a.b.c").await.status, 401);
    assert_eq!(setup.show("a.b.c").await.status, 401);
    assert_eq!(setup.claiming(anna()).await.status, 429);
}
