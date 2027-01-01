//! Who may call a route, and in whose name the function is called.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use serde_json::json;
use telegraph::connection::Times;
use telegraph::guard::{component, Entry};
use telegraph::identity::{Identity, PublicKey, Signer, Signers, SHORT};
use telegraph::testing::{signs, Stationmaster};
use tempfile::TempDir;

const ROUTES: &str = "
hosts:
  shop.example: { tenant: shop }
tenants:
  shop:
    routes:
      orders: { host: shop.example, path: /orders/*, to: orders-api, access: stationmaster }
      open: { host: shop.example, path: /open, to: web, access: public }
      own: { host: shop.example, path: /own, to: web, access: function }
";

struct World {
    stationmaster: Stationmaster,
    gate: Gate,
    storage: TempDir,
    _folder: TempDir,
}

async fn world() -> World {
    let (storage, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let stationmaster =
        Stationmaster::new("gatehouse", storage.path(), folder.path(), Times::default()).await;
    let gate = gate(&stationmaster, storage.path()).await;
    World {
        stationmaster,
        gate,
        storage,
        _folder: folder,
    }
}

async fn gate(stationmaster: &Stationmaster, storage: &Path) -> Gate {
    let rest = format!(
        "storage: {{ path: '{}' }}\n\
         stationmaster: {{ url: 'http://{}', public_key: '{}' }}\n{ROUTES}",
        storage.display(),
        stationmaster.address,
        stationmaster.identity.key.public(),
    );
    start_with("", &rest).await
}

impl World {
    /// An account of `tenant`, and the header that it calls with.
    fn account(&mut self, tenant: &str, name: &str) -> (Identity, String) {
        let account = format!("stationmaster:{tenant}:account/{name}");
        let who = self.stationmaster.identity(&account);
        self.stationmaster.set(&account, &signs(&who, &[]));
        let header = header(&who, "gatehouse");
        (who, header)
    }

    /// An account of the shop that a policy lets do this, or forbids it.
    fn with_policy(&mut self, name: &str, effect: &str) -> String {
        let policy = json!({"policy": {"applies_to": "holders", "statements": [
            {"effect": effect, "actions": ["gatehouse:CallRoute"],
             "resources": ["gatehouse:shop:route/orders"]}]}});
        let policy: Entry = serde_json::from_value(policy).unwrap();
        let policy_name = format!("stationmaster:shop:policy/{name}");
        self.stationmaster.set(&policy_name, &policy);
        let account = format!("stationmaster:shop:account/{name}");
        let who = self.stationmaster.identity(&account);
        let mut entry = signs(&who, &[]);
        entry.holds = vec![policy_name.parse().unwrap()];
        self.stationmaster.set(&account, &entry);
        header(&who, "gatehouse")
    }

    async fn call(&self, path: &str, headers: &str) -> Got {
        self.stationmaster.settled().await;
        send(&self.gate.address, "GET", path, "shop.example", headers, "").await
    }

    /// The key that gatehouse made, as an operator would tell stationmaster.
    fn gatehouse(&self) -> PublicKey {
        let key = self.storage.path().join("identity.key");
        telegraph::identity::Key::open(&key)
            .unwrap()
            .public()
            .clone()
    }
}

fn header(who: &Identity, to: &str) -> String {
    let token = who.token(&who.name, &[&component(to).unwrap()], SHORT);
    format!("marshalyard-token: {token}\r\n")
}

#[tokio::test]
async fn an_account_with_the_policy_may_call() {
    let mut world = world().await;
    let ci = world.with_policy("ci", "allow");
    let got = world.call("/orders/1", &ci).await;
    assert_eq!((got.status, got.body.as_str()), (200, "from the function"));

    let seen = world.gate.calls.last();
    assert_eq!(
        seen.header("ce-caller"),
        Some("stationmaster:shop:account/ci")
    );
    // The function is called in the name of the route, not with the caller's token.
    let token = seen.header("marshalyard-token").unwrap();
    assert!(!ci.contains(token));
    let signers = Signers::new([Signer {
        name: component("gatehouse").unwrap(),
        key: world.gatehouse(),
        speaks_for: vec![("gatehouse".into(), "route".into())],
        longest: SHORT,
    }]);
    let caller = signers
        .check(token, &component("roundhouse").unwrap())
        .unwrap();
    assert_eq!(caller.name.as_str(), "gatehouse:shop:route/orders");
}

#[tokio::test]
async fn nobody_else_may() {
    let mut world = world().await;
    let (_, without_policy) = world.account("shop", "new");
    let (_, other_tenant) = world.account("blog", "ci");
    let (unknown, _) = world.account("shop", "gone");
    world
        .stationmaster
        .remove("stationmaster:shop:account/gone");
    let (who, _) = world.account("shop", "elsewhere");
    let cases = [
        (String::new(), 401),
        ("marshalyard-token: nonsense\r\n".to_string(), 401),
        (header(&unknown, "gatehouse"), 401),
        // A token for another component, which that one could have passed on.
        (header(&who, "pointsman"), 401),
        (without_policy, 403),
        (other_tenant, 403),
        (world.with_policy("denied", "deny"), 403),
    ];
    for (headers, status) in cases {
        let got = world.call("/orders/1", &headers).await;
        assert_eq!(got.status, status, "{headers}");
        assert_eq!(
            got.header("gatehouse-refused"),
            Some("not-allowed"),
            "{headers}"
        );
    }
    assert!(world.gate.calls.all().is_empty());
}

#[tokio::test]
async fn a_caller_cannot_name_themselves_and_no_token_of_ours_reaches_a_function() {
    let mut world = world().await;
    let (who, _) = world.account("shop", "ci");
    let token = who.token(&who.name, &[&component("gatehouse").unwrap()], SHORT);
    for path in ["/open", "/own"] {
        let headers = format!(
            "ce-caller: stationmaster:shop:account/root\r\nmarshalyard-token: {token}\r\n\
             authorization: Bearer {token}\r\nauthorization: Bearer app-own\r\n"
        );
        assert_eq!(world.call(path, &headers).await.status, 200);
        let seen = world.gate.calls.last();
        assert_eq!(seen.header("ce-caller"), None);
        assert_eq!(seen.headers.get_all("authorization").iter().count(), 1);
        assert_eq!(seen.header("authorization"), Some("Bearer app-own"));
        assert_ne!(seen.header("marshalyard-token"), Some(token.as_str()));
    }
}

#[tokio::test]
async fn until_permissions_arrive_only_open_routes_work() {
    let (storage, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let stationmaster =
        Stationmaster::new("gatehouse", storage.path(), folder.path(), Times::default()).await;
    let key = stationmaster.identity.key.public().to_string();
    let rest = format!(
        "storage: {{ path: '{}' }}\n\
         stationmaster: {{ url: 'http://127.0.0.1:1', public_key: '{key}' }}\n{ROUTES}",
        storage.path().display()
    );
    let gate = start_with("", &rest).await;
    let got = send(&gate.address, "GET", "/orders", "shop.example", "", "").await;
    assert_eq!(
        (got.status, got.header("gatehouse-refused")),
        (503, Some("unavailable"))
    );
    assert_eq!(
        send(&gate.address, "GET", "/open", "shop.example", "", "")
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn the_routes_of_a_deleted_tenant_are_gone() {
    let mut world = world().await;
    assert_eq!(world.call("/open", "").await.status, 200);
    world.stationmaster.delete_tenant("shop");
    world.stationmaster.settled().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(world.call("/open", "").await.status, 404);
}

#[tokio::test]
async fn metrics_say_how_access_was_decided() {
    let mut world = world().await;
    let ci = world.with_policy("ci", "allow");
    world.call("/orders", &ci).await;
    world.call("/orders", "").await;
    let metrics = send(&world.gate.manage, "GET", "/metrics", "x", "", "")
        .await
        .body;
    for line in [
        "gatehouse_access_checks_total{result=\"allowed\"} 1",
        "gatehouse_access_checks_total{result=\"unknown\"} 1",
        "gatehouse_stationmaster_connected 1",
    ] {
        assert!(metrics.contains(line), "{line}\n{metrics}");
    }
}
