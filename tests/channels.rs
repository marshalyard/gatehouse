//! Events that pointsman delivers, and that reach those who listen.

mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use telegraph::connection::Times;
use telegraph::guard::component;
use telegraph::identity::{Identity, Name, SHORT};
use telegraph::testing::{signs, Provider, Stationmaster};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const SOON: Duration = Duration::from_secs(5);
const TO_NEWS: &str = "/tenants/shop/channels/news";
const TO_MINE: &str = "/tenants/shop/channels/mine";

struct Yard {
    gate: Gate,
    stationmaster: Stationmaster,
    pointsman: Identity,
    provider: Provider,
    rest: String,
    _folders: [TempDir; 2],
}

fn routes(issuer: &str, access: &str) -> String {
    format!(
        "
hosts:
  shop.example: {{ tenant: shop }}
  bank.example: {{ tenant: bank }}
tenants:
  shop:
    routes:
      news: {{ host: shop.example, path: /news, channel: all, access: {access} }}
      mine:
        host: shop.example
        path: /mine
        channel: own
        access: {{ jwt: {{ issuer: '{issuer}', audience: shop-api }} }}
      guarded:
        host: shop.example
        path: /guarded
        channel: own
        access: {{ authorizer: {{ function: check-it, identity: [authorization] }} }}
      web: {{ host: shop.example, path: /web, to: web, access: public }}
  bank:
    routes:
      news: {{ host: bank.example, path: /news, channel: all, access: public }}
"
    )
}

impl Yard {
    async fn new() -> Self {
        Self::with("").await
    }

    async fn behind_a_proxy() -> Self {
        Self::with(", behind: ['127.0.0.0/8']").await
    }

    /// With this in `server`, too.
    async fn with(more: &str) -> Self {
        let folders = [TempDir::new().unwrap(), TempDir::new().unwrap()];
        let (storage, keys) = (folders[0].path(), folders[1].path());
        let mut stationmaster =
            Stationmaster::new("gatehouse", storage, keys, Times::default()).await;
        let pointsman = stationmaster.identity("stationmaster::component/pointsman");
        let speaks_for = [("pointsman", "destination")];
        stationmaster.set(pointsman.name.as_str(), &signs(&pointsman, &speaks_for));
        let provider = Provider::new(keys).await;
        let rest = format!(
            "storage: {{ path: '{}' }}\nstationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
            storage.display(),
            stationmaster.address,
            stationmaster.identity.key.public(),
        );
        let (url, calls) = start_roundhouse().await;
        let server = format!(", allow_internal: ['{}']{more}", provider.origin());
        let text = format!("{rest}{}", routes(&provider.issuer.to_string(), "public"));
        let gate = run(config(&url, &server, &text), calls).await;
        stationmaster.settled().await;
        Self {
            gate,
            stationmaster,
            pointsman,
            provider,
            rest,
            _folders: folders,
        }
    }

    /// Serves these routes from now on.
    fn reload(&self, routes: &str) {
        let server = format!(", allow_internal: ['{}']", self.provider.origin());
        let text = format!("{}{routes}", self.rest);
        self.gate
            .state
            .reload(config("http://127.0.0.1:1", &server, &text));
    }

    /// The header of a token for a destination of this tenant.
    fn token(&self, tenant: &str) -> String {
        let caller: Name = format!("pointsman:{tenant}:destination/d").parse().unwrap();
        let gatehouse = component("gatehouse").unwrap();
        let token = self.pointsman.token(&caller, &[&gatehouse], SHORT);
        format!("marshalyard-token: {token}\r\n")
    }

    async fn deliver(&self, path: &str, headers: &str, body: &str) -> Got {
        let tenant = path.split('/').nth(2).unwrap();
        let headers = format!("{}{headers}", self.token(tenant));
        send(&self.gate.manage, "POST", path, "gatehouse", &headers, body).await
    }

    fn user(&self, name: &str) -> String {
        let token = self
            .provider
            .token(json!({ "sub": name, "aud": "shop-api" }));
        format!("authorization: Bearer {token}\r\n")
    }
}

struct Listener(TcpStream);

impl Listener {
    async fn new(yard: &Yard, host: &str, path: &str, headers: &str) -> Self {
        let mut stream = TcpStream::connect(&yard.gate.address).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut listener = Self(stream);
        let head = listener.until("\r\n\r\n").await.to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(
            head.contains("content-type: text/event-stream\r\n"),
            "{head}"
        );
        assert!(head.contains("cache-control: no-store\r\n"), "{head}");
        listener.until("retry: 2000\n\n\r\n").await;
        listener
    }

    async fn until(&mut self, end: &str) -> String {
        let mut all = Vec::new();
        while !all.ends_with(end.as_bytes()) {
            let byte = timeout(SOON, self.0.read_u8()).await;
            let byte = byte.unwrap_or_else(|_| panic!("only {}", String::from_utf8_lossy(&all)));
            all.push(byte.unwrap());
        }
        String::from_utf8(all).unwrap()
    }

    async fn event(&mut self) -> String {
        let all = self.until("\n\n\r\n").await;
        all.split_once("\r\n").unwrap().1.trim_end().to_string()
    }

    /// Waits for the end, which has to be a good one.
    async fn ends(mut self) {
        assert!(self.until("0\r\n\r\n").await.ends_with("0\r\n\r\n"));
    }

    async fn is_open(&mut self) -> bool {
        timeout(Duration::from_millis(300), self.0.read_u8())
            .await
            .is_err()
    }
}

#[tokio::test]
async fn an_event_reaches_all_who_listen() {
    let yard = Yard::new().await;
    let mut one = Listener::new(&yard, "shop.example", "/news", "").await;
    let mut other = Listener::new(&yard, "shop.example", "/news", "").await;
    let mut bank = Listener::new(&yard, "bank.example", "/news", "").await;
    let headers = "ce-id: 7\r\nce-type: order.shipped\r\ncontent-type: application/json\r\n";
    let got = yard.deliver(TO_NEWS, headers, r#"{"n":1}"#).await;
    assert_eq!((got.status, got.body.as_str()), (200, "sent to 2"));
    let event = "id: 7\nevent: order.shipped\ndata: {\"n\":1}";
    assert_eq!(one.event().await, event);
    assert_eq!(other.event().await, event);
    // The tenant that has a channel of the same name does not notice.
    assert!(bank.is_open().await);
    let metrics = send(&yard.gate.manage, "GET", "/metrics", "x", "", "").await;
    let passed = "gatehouse_events_passed_total{route=\"shop/news\"} 2\n";
    assert!(metrics.body.contains(passed), "{}", metrics.body);
    assert!(yard.gate.calls.all().is_empty(), "a function was called");
}

#[tokio::test]
async fn a_user_gets_only_their_own() {
    let yard = Yard::new().await;
    let mut anna = Listener::new(&yard, "shop.example", "/mine", &yard.user("anna")).await;
    // What a client says itself about who it is counts for nothing.
    let claims = format!("{}ce-user: anna\r\nlast-event-id: 1\r\n", yard.user("bob"));
    let mut bob = Listener::new(&yard, "shop.example", "/mine?user=anna", &claims).await;
    let got = yard
        .deliver(TO_MINE, "ce-subject: anna\r\n", "for anna")
        .await;
    assert_eq!(got.body, "sent to 1");
    assert_eq!(anna.event().await, "data: for anna");
    assert!(bob.is_open().await);
    // Nobody can be meant.
    let got = yard.deliver(TO_MINE, "", "for nobody").await;
    assert_eq!(got.status, 422);
}

#[tokio::test]
async fn who_may_not_call_does_not_listen() {
    let yard = Yard::new().await;
    let listen = |path: &'static str, headers: &'static str| {
        let headers = format!("connection: close\r\n{headers}");
        let address = yard.gate.address.clone();
        async move {
            // Who is let in would listen for a long time.
            let asked = send(&address, "GET", path, "shop.example", &headers, "");
            timeout(SOON, asked).await.expect("it was let in")
        }
    };
    assert_eq!(listen("/mine", "").await.status, 401);
    assert_eq!(
        listen("/mine", "authorization: Bearer x\r\n").await.status,
        401
    );
    assert_eq!(
        listen("/guarded", "authorization: no\r\n").await.status,
        401
    );
    // The authorizer lets this one in, but does not say who it is.
    let nameless = listen("/guarded", "authorization: nameless\r\n").await;
    assert_eq!(nameless.status, 403);
    let mut ann = Listener::new(&yard, "shop.example", "/guarded", "authorization: yes\r\n").await;
    let to = "/tenants/shop/channels/guarded";
    assert_eq!(
        yard.deliver(to, "ce-subject: ann\r\n", "x").await.status,
        200
    );
    assert_eq!(ann.event().await, "data: x");
    let post = send(&yard.gate.address, "POST", "/news", "shop.example", "", "x").await;
    assert_eq!((post.status, post.header("allow")), (405, Some("GET")));
}

#[tokio::test]
async fn only_deliveries_of_the_same_tenant_are_taken() {
    let mut yard = Yard::new().await;
    let listener = Listener::new(&yard, "shop.example", "/news", "").await;
    let post = |headers: String, path: &'static str, method: &'static str| {
        let address = yard.gate.manage.clone();
        async move {
            send(&address, method, path, "gatehouse", &headers, "x")
                .await
                .status
        }
    };
    assert_eq!(post(String::new(), TO_NEWS, "POST").await, 401);
    assert_eq!(post(yard.token("bank"), TO_NEWS, "POST").await, 403);
    // One that is for another component.
    let caller: Name = "pointsman:shop:destination/d".parse().unwrap();
    let other = component("roundhouse").unwrap();
    let other = yard.pointsman.token(&caller, &[&other], SHORT);
    let other = format!("marshalyard-token: {other}\r\n");
    assert_eq!(post(other, TO_NEWS, "POST").await, 401);
    // As a bearer it could come from a browser.
    let bearer = yard
        .token("shop")
        .replace("marshalyard-token:", "authorization: Bearer");
    assert_eq!(post(bearer, TO_NEWS, "POST").await, 401);
    for path in [
        "/tenants/shop/channels/web",
        "/tenants/shop/channels/none",
        "/tenants/shop/channels/news/",
        "/tenants/shop/channels/",
    ] {
        assert_eq!(post(yard.token("shop"), path, "POST").await, 404, "{path}");
    }
    assert_eq!(post(yard.token("shop"), TO_NEWS, "GET").await, 405);
    // Not where clients come in.
    let headers = yard.token("shop");
    let outside = send(
        &yard.gate.address,
        "POST",
        TO_NEWS,
        "shop.example",
        &headers,
        "x",
    )
    .await;
    assert_eq!(outside.status, 404);
    // An account without a policy may not either.
    let account = yard.stationmaster.identity("stationmaster:shop:account/ci");
    yard.stationmaster
        .set(account.name.as_str(), &signs(&account, &[]));
    yard.stationmaster.settled().await;
    let token = account.token(&account.name, &[&component("gatehouse").unwrap()], SHORT);
    let account = format!("marshalyard-token: {token}\r\n");
    assert_eq!(post(account, TO_NEWS, "POST").await, 403);
    let mut listener = listener;
    assert!(listener.is_open().await, "something was sent");
}

#[tokio::test]
async fn what_is_too_large_or_no_text_is_refused() {
    let yard = Yard::new().await;
    let large = "x".repeat((64 << 10) + 1);
    assert_eq!(yard.deliver(TO_NEWS, "", &large).await.status, 413);
    let coded = "ce-type: a%0Adata: made up\r\n";
    assert_eq!(yard.deliver(TO_NEWS, coded, "x").await.status, 422);
}

/// Who listened could otherwise go on after the route has become one for others.
#[tokio::test]
async fn a_change_of_the_route_ends_it_and_one_of_another_does_not() {
    let yard = Yard::new().await;
    let issuer = yard.provider.issuer.to_string();
    let listener = Listener::new(&yard, "shop.example", "/news", "").await;
    let mut bank = Listener::new(&yard, "bank.example", "/news", "").await;
    let mut anna = Listener::new(&yard, "shop.example", "/mine", &yard.user("anna")).await;
    yard.reload(&routes(&issuer, "stationmaster"));
    listener.ends().await;
    assert!(bank.is_open().await && anna.is_open().await);
    let without = routes(&issuer, "public").replace("channel: own", "to: web");
    yard.reload(&without);
    anna.ends().await;
    assert!(bank.is_open().await);
}

#[tokio::test]
async fn a_deleted_tenant_has_no_channel() {
    let mut yard = Yard::new().await;
    let listener = Listener::new(&yard, "shop.example", "/news", "").await;
    let mut bank = Listener::new(&yard, "bank.example", "/news", "").await;
    yard.stationmaster.delete_tenant("shop");
    listener.ends().await;
    assert!(bank.is_open().await);
    let got = yard.deliver(TO_NEWS, "", "x").await;
    assert!((401..=404).contains(&got.status), "{got:?}");
}

#[tokio::test]
async fn one_client_has_only_so_many_places() {
    let yard = Yard::new().await;
    let mut all = Vec::new();
    for _ in 0..10 {
        all.push(Listener::new(&yard, "shop.example", "/news", "").await);
    }
    let more = || async {
        let close = "connection: close\r\n";
        send(&yard.gate.address, "GET", "/web", "shop.example", close, "").await;
        let mut stream = TcpStream::connect(&yard.gate.address).await.unwrap();
        let request = "GET /news HTTP/1.1\r\nhost: shop.example\r\n\r\n";
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut first = [0; 12];
        stream.read_exact(&mut first).await.unwrap();
        String::from_utf8(first.to_vec()).unwrap()
    };
    assert_eq!(more().await, "HTTP/1.1 503");
    all.pop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(more().await, "HTTP/1.1 200");
}

/// They are counted by client, so that one cannot take what others need.
#[tokio::test]
async fn the_places_of_one_client_are_not_those_of_another() {
    let yard = Yard::behind_a_proxy().await;
    let from = |address: &str| format!("x-forwarded-for: {address}\r\n");
    let mut all = Vec::new();
    for _ in 0..10 {
        all.push(Listener::new(&yard, "shop.example", "/news", &from("203.0.113.1")).await);
    }
    // It waits for the answer `200`.
    Listener::new(&yard, "shop.example", "/news", &from("203.0.113.2")).await;
}

#[tokio::test]
async fn it_ends_well_when_gatehouse_stops() {
    let yard = Yard::new().await;
    let listener = Listener::new(&yard, "shop.example", "/news", "").await;
    yard.gate.stop.send(()).unwrap();
    listener.ends().await;
}
