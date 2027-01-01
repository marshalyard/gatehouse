//! A mistake in one API or route leaves the others, and those of other tenants, as they should be.

mod common;

use std::path::Path;

use common::*;
use gatehouse::config::{self, Config, Loaded};
use tempfile::TempDir;

const API: &str = r#"
openapi: 3.1.0
info: { title: Items, version: "1" }
paths:
  /items:
    get:
      operationId: list
      x-marshalyard: { function: items, access: public }
"#;

/// Two tenants: `shop` with an API and a route, and `bank` with a route.
fn text(url: &str, folder: &Path, shop: &str, bank: &str) -> String {
    format!(
        "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0' }}\n\
         roundhouse: {{ url: '{url}' }}\n\
         hosts: {{ shop.example: {{ tenant: shop }}, bank.example: {{ tenant: bank }} }}\n\
         tenants:\n  shop:\n    apis:\n      items: {{ host: shop.example, path: /api, spec: '{}' }}\n    \
         routes:\n      all: {{ host: shop.example, path: {shop}, to: web, access: public }}\n  \
         bank:\n    routes:\n      all: {{ host: bank.example, path: {bank}, to: web, access: public }}\n",
        folder.join("items.yaml").display()
    )
}

fn load(text: &str, previous: Option<&Config>) -> Loaded {
    config::load_over(text, &|_| None, previous).unwrap()
}

async fn status(gate: &Gate, host: &str, path: &str) -> u16 {
    send(&gate.address, "GET", path, host, "", "").await.status
}

#[tokio::test]
async fn a_bad_document_keeps_its_api_as_it_was_and_the_rest_changes() {
    let (url, calls) = start_roundhouse().await;
    let folder = TempDir::new().unwrap();
    let spec = folder.path().join("items.yaml");
    std::fs::write(&spec, API).unwrap();
    let first = load(&text(&url, folder.path(), "/a/*", "/a/*"), None);
    assert!(first.problems.is_empty(), "{:?}", first.problems);
    let gate = run(first.config.clone(), calls).await;

    std::fs::write(&spec, API.replace("operationId: list", "callbacks: {}")).unwrap();
    let second = load(
        &text(&url, folder.path(), "/b/*", "/b/*"),
        Some(&first.config),
    );
    let problems = second.problems.join("\n");
    assert!(problems.contains("tenants.shop.apis.items"), "{problems}");
    assert!(problems.contains("callbacks"), "{problems}");
    gate.state.reload(second.config.clone());
    assert_eq!(status(&gate, "shop.example", "/api/items").await, 200);
    for host in ["shop.example", "bank.example"] {
        assert_eq!(status(&gate, host, "/b").await, 200, "{host}");
        assert_eq!(status(&gate, host, "/a").await, 404, "{host}");
    }

    // Also over and over, and until it is right.
    let third = load(
        &text(&url, folder.path(), "/b/*", "/b/*"),
        Some(&second.config),
    );
    gate.state.reload(third.config.clone());
    assert_eq!(status(&gate, "shop.example", "/api/items").await, 200);
    std::fs::write(&spec, API.replace("/items:", "/things:")).unwrap();
    let fourth = load(
        &text(&url, folder.path(), "/b/*", "/b/*"),
        Some(&third.config),
    );
    assert!(fourth.problems.is_empty());
    gate.state.reload(fourth.config);
    assert_eq!(status(&gate, "shop.example", "/api/items").await, 404);
    assert_eq!(status(&gate, "shop.example", "/api/things").await, 200);
}

/// As after a restart, when nothing is known of how it was.
#[tokio::test]
async fn what_was_never_right_is_unavailable_and_falls_to_no_other_route() {
    let (url, calls) = start_roundhouse().await;
    let folder = TempDir::new().unwrap();
    let first = load(&text(&url, folder.path(), "/*", "/*"), None);
    assert_eq!(first.problems.len(), 1, "{:?}", first.problems);
    let gate = run(first.config.clone(), calls).await;
    assert_eq!(status(&gate, "bank.example", "/").await, 200);
    assert_eq!(status(&gate, "shop.example", "/").await, 200);
    // `/*` of the same tenant must not get what was meant for the API.
    assert_eq!(status(&gate, "shop.example", "/api/items").await, 503);

    std::fs::write(folder.path().join("items.yaml"), API).unwrap();
    let second = load(&text(&url, folder.path(), "/*", "/*"), Some(&first.config));
    gate.state.reload(second.config);
    assert_eq!(status(&gate, "shop.example", "/api/items").await, 200);
}

#[tokio::test]
async fn a_bad_route_keeps_its_rules() {
    let (url, calls) = start_roundhouse().await;
    let folder = TempDir::new().unwrap();
    std::fs::write(folder.path().join("items.yaml"), API).unwrap();
    let good = text(&url, folder.path(), "/a/*", "/a/*");
    let first = load(&good, None);
    let gate = run(first.config.clone(), calls).await;
    let bad = good.replace(
        "path: /a/*, to: web, access: public }\n  bank",
        "path: /b/*, to: web }\n  bank",
    );
    assert_ne!(good, bad);
    let second = load(&bad, Some(&first.config));
    assert!(second.problems[0].contains("tenants.shop.routes.all"));
    gate.state.reload(second.config);
    assert_eq!(status(&gate, "shop.example", "/a").await, 200);
    assert_eq!(status(&gate, "shop.example", "/b").await, 404);

    // Without one from before, its path is shut, and not open to all.
    let third = load(&bad, None);
    gate.state.reload(third.config);
    assert_eq!(status(&gate, "shop.example", "/b").await, 503);
}

#[tokio::test]
async fn two_that_fit_the_same_requests_leave_their_tenant_as_it_was() {
    let (url, calls) = start_roundhouse().await;
    let folder = TempDir::new().unwrap();
    std::fs::write(folder.path().join("items.yaml"), API).unwrap();
    let first = load(&text(&url, folder.path(), "/a/*", "/a/*"), None);
    let gate = run(first.config.clone(), calls).await;
    let twice = text(&url, folder.path(), "/b/*", "/b/*").replace(
        "    routes:\n      all: { host: shop",
        "    routes:\n      also: { host: shop.example, path: /b/*, to: web, access: public }\n      all: { host: shop",
    );
    let second = load(&twice, Some(&first.config));
    assert!(second
        .problems
        .join("\n")
        .contains("fits the same requests"));
    gate.state.reload(second.config);
    assert_eq!(status(&gate, "shop.example", "/a").await, 200);
    assert_eq!(status(&gate, "shop.example", "/b").await, 404);
    assert_eq!(status(&gate, "bank.example", "/b").await, 200);
}

/// What is kept must not outlive the right to the name.
#[test]
fn what_is_kept_loses_a_host_that_another_tenant_has_now() {
    let folder = TempDir::new().unwrap();
    std::fs::write(folder.path().join("items.yaml"), API).unwrap();
    let good = text("http://r", folder.path(), "/a/*", "/a/*");
    let first = load(&good, None);
    let moved = good
        .replace(
            "shop.example: { tenant: shop }",
            "shop.example: { tenant: bank }",
        )
        .replace("host: bank.example, path", "host: shop.example, path");
    let second = load(&moved, Some(&first.config));
    assert!(!second.problems.is_empty());
    let tenants: Vec<&str> = second
        .config
        .routes
        .iter()
        .map(|r| r.tenant.as_str())
        .collect();
    assert_eq!(tenants, ["bank"]);
}

#[test]
fn a_mistake_outside_of_the_tenants_changes_nothing() {
    let folder = TempDir::new().unwrap();
    std::fs::write(folder.path().join("items.yaml"), API).unwrap();
    let good = text("http://r", folder.path(), "/a/*", "/a/*");
    let first = load(&good, None);
    let bad = good.replace("http://r", "nowhere");
    assert!(config::load_over(&bad, &|_| None, Some(&first.config)).is_err());
    // `check` takes none of it, so that whoever changes the file learns of it.
    std::fs::write(folder.path().join("items.yaml"), "openapi: 3.0.0").unwrap();
    assert!(config::load(&good, &|_| None).is_err());
}
