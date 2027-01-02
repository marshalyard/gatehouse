//! Hosts, routes and APIs that signalbox says there are, with a signalbox and a stationmaster that do
//! what the test says.

mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::*;
use gatehouse::config::{self, Config};
use gatehouse::server::Server;
use gatehouse::signalbox::{follow, Checking, Served};
use serde_json::{json, Value};
use telegraph::connection::Times;
use telegraph::testing::{Followed, Provider, Stationmaster};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PROGRAM: &str = env!("CARGO_BIN_EXE_gatehouse");

struct Yard {
    signalbox: Followed,
    stationmaster: Stationmaster,
    folder: TempDir,
    checking: Checking,
    /// Lines of the config besides those that are needed.
    rest: String,
    /// The same of `server`.
    server: String,
    running: Option<(Gate, Served, JoinHandle<()>)>,
}

impl Yard {
    async fn stopped() -> Self {
        let folder = TempDir::new().unwrap();
        let (storage, keys) = (folder.path().join("data"), folder.path());
        let times = Times::default();
        let stationmaster = Stationmaster::new("gatehouse", &storage, keys, times).await;
        let signalbox = Followed::new("signalbox", "gatehouse", &storage, keys, times).await;
        Self {
            signalbox,
            stationmaster,
            folder,
            checking: Checking {
                program: PROGRAM.into(),
                time: Duration::from_secs(20),
            },
            rest: String::new(),
            server: String::new(),
            running: None,
        }
    }

    async fn new() -> Self {
        let mut yard = Self::stopped().await;
        yard.start().await;
        yard.signalbox.settled().await;
        yard
    }

    fn config(&self, url: &str) -> Config {
        let env = |name: &str| Some(format!("secret of {name}"));
        config::load(&self.text(url), &env).unwrap()
    }

    fn text(&self, url: &str) -> String {
        format!(
            "server: {{ listen: '127.0.0.1:0', manage: '127.0.0.1:0'{} }}\n\
             roundhouse: {{ url: '{url}' }}\n\
             storage: {{ path: '{}' }}\n\
             stationmaster: {{ url: 'http://{}', public_key: '{}' }}\n\
             signalbox: {{ url: 'http://{}', public_key: '{}' }}\n{}",
            self.server,
            self.folder.path().join("data").display(),
            self.stationmaster.address,
            self.stationmaster.identity.key.public(),
            self.signalbox.address,
            self.signalbox.identity.key.public(),
            self.rest,
        )
    }

    async fn start(&mut self) {
        let (url, calls) = start_roundhouse().await;
        let config = self.config(&url);
        let server = Server::start(&config).await.unwrap();
        let address = server.local_addr().unwrap().to_string();
        let manage = server.manage_addr().unwrap().to_string();
        let (state, own) = (server.state(), server.identity().unwrap());
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let following = follow(&config, state.clone(), own, self.checking.clone());
        let (served, following) = following.await.unwrap();
        let following = tokio::spawn(following);
        let gate = Gate {
            address,
            manage,
            calls,
            state,
            stop,
        };
        self.running = Some((gate, served, following));
    }

    fn stop(&mut self) {
        if let Some((_, _, following)) = self.running.take() {
            following.abort();
        }
    }

    fn gate(&self) -> &Gate {
        &self.running.as_ref().unwrap().0
    }

    async fn set(&mut self, kind: &str, name: &str, spec: Value) {
        self.signalbox.set(kind, name, spec);
        self.signalbox.settled().await;
    }

    async fn host(&mut self, host: &str, tenant: &str) {
        let name = format!("gatehouse::host/{host}");
        self.set("host", &name, json!({ "tenant": tenant })).await;
    }

    async fn route(&mut self, tenant: &str, name: &str, spec: Value) {
        let name = format!("gatehouse:{tenant}:route/{name}");
        self.set("route", &name, spec).await;
    }

    async fn api(&mut self, tenant: &str, name: &str, spec: Value) {
        let name = format!("gatehouse:{tenant}:api/{name}");
        self.set("api", &name, spec).await;
    }

    async fn remove(&mut self, kind: &str, name: &str) {
        self.signalbox.remove(kind, name);
        self.signalbox.settled().await;
    }

    fn refused(&self) -> String {
        let refused = self.signalbox.feed.seen().refused;
        let lines = refused
            .iter()
            .map(|one| format!("{}: {}", one.id.name, one.reason));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// Waits until nothing is worked on, and gives what is refused.
    async fn done(&self) -> String {
        let feed = &self.signalbox.feed;
        until("the work ends", || feed.seen().working.is_empty()).await;
        self.refused()
    }

    async fn status(&self, host: &str, path: &str) -> u16 {
        let address = &self.gate().address;
        send(address, "GET", path, host, "", "").await.status
    }

    /// Waits for this answer, as what was worked on is served a moment later.
    async fn becomes(&self, host: &str, path: &str, status: u16) {
        let start = Instant::now();
        loop {
            let now = self.status(host, path).await;
            if now == status {
                return;
            }
            let late = start.elapsed() > Duration::from_secs(30);
            assert!(!late, "{host}{path}: {now} {}", self.refused());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A program in place of the one that checks documents.
    fn script(&self, lines: &str) -> PathBuf {
        let path = self.folder.path().join("script");
        std::fs::write(&path, format!("#!/bin/sh\n{lines}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

async fn until(what: &str, is_so: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(30), "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn open(host: &str, path: &str) -> Value {
    json!({ "host": host, "path": path, "to": "web", "access": "public" })
}

/// An API with one operation at this path.
fn api(host: &str, path: &str) -> Value {
    let document = json!({
        "openapi": "3.1.0",
        "info": { "title": "Items", "version": "1" },
        "paths": { path: { "get": {
            "operationId": "list",
            "x-marshalyard": { "function": "items", "access": "public" },
        } } },
    });
    json!({ "host": host, "path": "/api", "spec": document.to_string() })
}

#[tokio::test]
async fn hosts_routes_and_apis_come_and_go_while_it_runs() {
    let mut yard = Yard::new().await;
    assert_eq!(yard.status("shop.example", "/").await, 404);
    yard.host("shop.example", "shop").await;
    yard.route("shop", "all", open("Shop.example", "/orders/*"))
        .await;
    yard.api("shop", "items", api("shop.example", "/items"))
        .await;
    assert_eq!(yard.done().await, "");
    yard.becomes("shop.example", "/api/items", 200).await;
    assert_eq!(
        yard.gate().calls.last().target,
        "/tenants/shop/functions/items/api/items"
    );
    assert_eq!(yard.status("shop.example", "/orders/1").await, 200);

    yard.api("shop", "items", api("shop.example", "/things"))
        .await;
    yard.becomes("shop.example", "/api/things", 200).await;
    assert_eq!(yard.status("shop.example", "/api/items").await, 404);

    yard.remove("route", "gatehouse:shop:route/all").await;
    yard.remove("api", "gatehouse:shop:api/items").await;
    assert_eq!(yard.status("shop.example", "/orders/1").await, 404);
    assert_eq!(yard.status("shop.example", "/api/things").await, 404);
}

#[tokio::test]
async fn a_route_that_is_answered_later_needs_pointsman() {
    let spec = json!({ "host": "shop.example", "path": "/hook", "access": "public",
                       "event": { "type": "order.received" } });
    let mut world = Yard::new().await;
    world.host("shop.example", "shop").await;
    world.route("shop", "hook", spec.clone()).await;
    assert!(world.done().await.contains("needs the `pointsman` section"));
    world.becomes("shop.example", "/hook", 404).await;

    let mut world = Yard::stopped().await;
    world.rest = "pointsman: { url: 'http://127.0.0.1:9' }".into();
    world.start().await;
    world.host("shop.example", "shop").await;
    world.route("shop", "hook", spec).await;
    // It is there, and takes only POST.
    world.becomes("shop.example", "/hook", 405).await;
}

#[tokio::test]
async fn users_of_an_application() {
    let mut yard = Yard::stopped().await;
    let provider = Provider::new(yard.folder.path()).await;
    yard.server = format!(", allow_internal: ['{}']", provider.origin());
    yard.start().await;
    yard.host("shop.example", "shop").await;
    let access = |issuer: &str| json!({ "jwt": { "issuer": issuer, "audience": "shop" } });
    let inside = access(provider.issuer.as_str());
    let mut route = open("shop.example", "/orders");
    route["access"] = inside.clone();
    yard.route("shop", "orders", route.clone()).await;
    // Another process reads its document, and has to know what is allowed too.
    let mut items = api("shop.example", "/items");
    let document = items["spec"].as_str().unwrap();
    items["spec"] = document.replace("\"public\"", &inside.to_string()).into();
    yard.api("shop", "items", items).await;
    assert_eq!(yard.done().await, "");
    yard.becomes("shop.example", "/api/items", 401).await;
    yard.becomes("shop.example", "/orders", 401).await;
    let token = provider.token(json!({ "sub": "anna", "aud": "shop" }));
    let token = format!("authorization: Bearer {token}\r\n");
    let address = &yard.gate().address;
    for path in ["/orders", "/api/items"] {
        let got = send(address, "GET", path, "shop.example", &token, "").await;
        assert_eq!(got.status, 200, "{path}");
        assert_eq!(yard.gate().calls.last().header("ce-user"), Some("anna"));
    }

    // Anything else has to have TLS.
    route["access"] = access("http://10.0.0.1");
    yard.route("shop", "orders", route).await;
    let refused = yard.done().await;
    assert!(refused.contains("must start with https://"), "{refused}");
}

#[tokio::test]
async fn what_is_wrong_is_refused_and_what_was_there_goes_on() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    yard.route("shop", "all", open("shop.example", "/orders"))
        .await;
    yard.api("shop", "items", api("shop.example", "/items"))
        .await;
    yard.becomes("shop.example", "/api/items", 200).await;

    let mut wrong = api("shop.example", "/items");
    wrong["spec"] = "openapi: 2.0".into();
    yard.api("shop", "items", wrong).await;
    let mut unsaid = open("shop.example", "/orders");
    unsaid["access"].take();
    yard.route("shop", "all", unsaid).await;
    let refused = yard.done().await;
    assert!(refused.contains("gatehouse:shop:api/items: "), "{refused}");
    assert!(refused.contains("gatehouse:shop:route/all: "), "{refused}");
    for path in ["/orders", "/api/items"] {
        assert_eq!(yard.status("shop.example", path).await, 200, "{path}");
    }
    // Also after a start, when only the copy is known.
    yard.stop();
    yard.start().await;
    for path in ["/orders", "/api/items"] {
        yard.becomes("shop.example", path, 200).await;
    }
}

#[tokio::test]
async fn a_tenant_gets_nothing_on_the_host_of_another() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    yard.route("shop", "all", open("shop.example", "/orders"))
        .await;
    yard.route("thief", "all", open("shop.example", "/*")).await;
    yard.route("thief", "case", open("SHOP.example", "/case"))
        .await;
    yard.api("thief", "items", api("shop.example", "/items"))
        .await;
    let refused = yard.done().await;
    assert_eq!(
        refused.matches("is not a host of this tenant").count(),
        3,
        "{refused}"
    );
    for path in ["/", "/case", "/api/items"] {
        assert_eq!(yard.status("shop.example", path).await, 404, "{path}");
    }
    // Nor when the host moves: then all of its old tenant's is gone.
    yard.host("shop.example", "thief").await;
    yard.becomes("shop.example", "/other", 200).await;
    yard.becomes("shop.example", "/orders", 200).await;
    let target = yard.gate().calls.last().target;
    assert!(target.starts_with("/tenants/thief/"), "{target}");
}

#[tokio::test]
async fn names_that_hide_another_tenant_or_kind_are_refused() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    let spec = open("shop.example", "/a");
    yard.set("route", "gatehouse:shop:api/all", spec.clone())
        .await;
    yard.set("route", "gatehouse:shop:route/a/b", spec.clone())
        .await;
    yard.set("route", "pointsman:shop:route/all", spec.clone())
        .await;
    yard.set(
        "host",
        "gatehouse:shop:host/b.example",
        json!({ "tenant": "shop" }),
    )
    .await;
    yard.set("secret", "gatehouse:shop:secret/x", spec).await;
    assert_eq!(yard.done().await.lines().count(), 5, "{}", yard.refused());
    assert_eq!(yard.status("shop.example", "/a").await, 404);
}

/// A name below the domain is its tenant's, whoever asks for it first.
#[tokio::test]
async fn a_name_below_the_domain_goes_to_its_own_tenant_only() {
    let mut yard = Yard::stopped().await;
    yard.rest = "domain: yard.example\n".into();
    yard.start().await;
    yard.route("shop", "all", open("shop.yard.example", "/*"))
        .await;
    yard.becomes("shop.yard.example", "/", 200).await;
    yard.host("bank.yard.example", "shop").await;
    yard.route("shop", "bank", open("bank.yard.example", "/*"))
        .await;
    let refused = yard.done().await;
    assert_eq!(refused.lines().count(), 2, "{refused}");
    assert_eq!(yard.status("bank.yard.example", "/").await, 404);
    // What a proxy asks before it gets a certificate.
    let manage = yard.gate().manage.clone();
    let asks = |name: &'static str| {
        let manage = manage.clone();
        let path = format!("/hosts?domain={name}");
        async move { send(&manage, "GET", &path, "manage", "", "").await.status }
    };
    assert_eq!(asks("shop.yard.example").await, 200);
    assert_eq!(asks("bank.yard.example").await, 404);
}

#[tokio::test]
async fn what_waits_for_something_else_is_served_once_it_is_there() {
    let mut yard = Yard::new().await;
    yard.route("shop", "all", open("shop.example", "/orders"))
        .await;
    assert!(yard.done().await.contains("is not a host of this tenant"));
    yard.host("shop.example", "shop").await;
    yard.becomes("shop.example", "/orders", 200).await;
    // A route under another name: the new one comes before the old one goes.
    yard.route("shop", "new", open("shop.example", "/orders"))
        .await;
    assert!(yard
        .done()
        .await
        .contains("fits the same requests as `all`"));
    yard.remove("route", "gatehouse:shop:route/all").await;
    until("it is taken", || yard.refused().is_empty()).await;
    assert_eq!(yard.status("shop.example", "/orders").await, 200);
}

/// A route that is not known yet could fall to a wider one, or look as if it were gone.
#[tokio::test]
async fn nothing_is_said_to_be_missing_before_all_is_known() {
    let mut yard = Yard::stopped().await;
    let right = yard.signalbox.address.clone();
    yard.signalbox.address = "127.0.0.1:1".into();
    yard.start().await;
    assert_eq!(yard.status("shop.example", "/").await, 503);
    let manage = yard.gate().manage.clone();
    let ready = || async { send(&manage, "GET", "/readyz", "m", "", "").await };
    let before = ready().await;
    assert_eq!(before.status, 503);
    assert!(before.body.contains("signalbox"), "{}", before.body);
    yard.stop();

    yard.signalbox.address = right;
    yard.start().await;
    yard.host("shop.example", "shop").await;
    yard.route("shop", "all", open("shop.example", "/orders"))
        .await;
    yard.becomes("shop.example", "/orders", 200).await;
    yard.stop();
    // With the copy it needs no signalbox.
    yard.signalbox.address = "127.0.0.1:1".into();
    yard.start().await;
    yard.becomes("shop.example", "/orders", 200).await;
}

#[tokio::test]
async fn a_document_that_hangs_or_crashes_the_check_holds_up_nobody_else() {
    for lines in ["sleep 600", "kill -SEGV $$", "echo nonsense", "exit 1"] {
        let mut yard = Yard::stopped().await;
        yard.checking.program = yard.script(lines);
        yard.checking.time = Duration::from_secs(2);
        yard.start().await;
        yard.signalbox.settled().await;
        yard.host("shop.example", "shop").await;
        yard.host("bank.example", "bank").await;
        for name in ["one", "two", "three"] {
            yard.api("shop", name, api("shop.example", &format!("/{name}")))
                .await;
        }
        let before = Instant::now();
        yard.route("bank", "all", open("bank.example", "/*")).await;
        yard.becomes("bank.example", "/", 200).await;
        assert!(before.elapsed() < Duration::from_secs(1), "{lines}");
        let refused = yard.done().await;
        assert_eq!(
            refused.matches("could not be checked").count(),
            3,
            "{refused}"
        );
        assert_eq!(yard.status("shop.example", "/api/one").await, 404);
        yard.stop();
    }
}

/// What runs the check is no way to the secrets of gatehouse.
#[tokio::test]
async fn nothing_of_gatehouses_environment_gets_into_an_item() {
    let mut yard = Yard::stopped().await;
    yard.checking.program = yard.script(&format!(
        "env > '{}'\nexec '{PROGRAM}' \"$@\"",
        yard.folder.path().join("env").display()
    ));
    yard.start().await;
    yard.signalbox.settled().await;
    yard.host("shop.example", "shop").await;
    yard.route(
        "shop",
        "all",
        json!({
            "host": "shop.example", "path": "/a", "to": "web", "access": "public",
            "allow_from": ["${HOME}"],
        }),
    )
    .await;
    yard.api("shop", "items", api("shop.example", "/items"))
        .await;
    yard.becomes("shop.example", "/api/items", 200).await;
    let refused = yard.done().await;
    assert!(
        refused.contains("${HOME}") && !refused.contains("secret of"),
        "{refused}"
    );
    let env = std::fs::read_to_string(yard.folder.path().join("env")).unwrap();
    assert!(!env.contains("HOME=") && !env.contains("CARGO"), "{env}");
}

/// Reasons go to signalbox in one report, which one tenant must not fill.
#[tokio::test]
async fn a_reason_is_short_however_much_is_wrong() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    let mut wrong = open("shop.example", "/a");
    wrong["allow_from"] = vec!["é".repeat(100); 500].into();
    yard.route("shop", "all", wrong).await;
    let refused = yard.done().await;
    assert!((1..3000).contains(&refused.len()), "{}", refused.len());
}

#[tokio::test]
async fn the_file_still_says_what_routes_leave_out() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    yard.route("shop", "all", open("shop.example", "/*")).await;
    yard.api("shop", "items", api("shop.example", "/items"))
        .await;
    // The other route answers for it until it is there.
    assert_eq!(yard.done().await, "");
    yard.rest = "defaults: { rate: { per_client: 1/h } }\n".into();
    let (_, served, _) = yard.running.as_ref().unwrap();
    served.rebase(yard.config("http://127.0.0.1:1"));
    for path in ["/", "/api/items"] {
        // roundhouse is another one now too.
        assert_eq!(yard.status("shop.example", path).await, 503, "{path}");
        assert_eq!(yard.status("shop.example", path).await, 429, "{path}");
    }
}

/// The check of a document takes a while, in which the file can change.
#[tokio::test]
async fn a_document_that_was_checked_over_a_reload_gets_the_new_defaults() {
    let mut yard = Yard::stopped().await;
    yard.start().await;
    yard.host("shop.example", "shop").await;
    yard.stop();
    let began = yard.folder.path().join("began");
    yard.checking.program = yard.script(&format!(
        ": > '{}'\n/bin/sleep 1\nexec '{PROGRAM}' check-api",
        began.display()
    ));
    yard.start().await;
    yard.signalbox.settled().await;
    yard.signalbox.set(
        "api",
        "gatehouse:shop:api/items",
        api("shop.example", "/items"),
    );
    until("the check begins", || began.exists()).await;
    yard.rest = "defaults: { rate: { per_client: 1/h } }\n".into();
    let (_, served, _) = yard.running.as_ref().unwrap();
    served.rebase(yard.config("http://127.0.0.1:1"));
    yard.becomes("shop.example", "/api/items", 503).await;
    assert_eq!(yard.status("shop.example", "/api/items").await, 429);
}

#[test]
fn the_file_says_nothing_of_tenants_beside_signalbox() {
    let key = telegraph::identity::Key::open(&TempDir::new().unwrap().path().join("k")).unwrap();
    let text = format!(
        "roundhouse: {{ url: 'http://r:1' }}\n\
         stationmaster: {{ url: 'http://s:1', public_key: '{0}' }}\n\
         signalbox: {{ url: 'http://s:2', public_key: '{0}' }}\n",
        key.public()
    );
    assert!(config::load(&text, &|_| None).is_ok());
    let both = config::load(&format!("{text}{ROUTES}"), &|_| None);
    assert!(both.unwrap_err().to_string().contains("signalbox: "));
}

/// The program itself: with a copy, a broken document, and a new config while it runs.
#[tokio::test]
async fn the_program_follows_signalbox() {
    let mut yard = Yard::stopped().await;
    let (url, _calls) = start_roundhouse().await;
    let file = yard.folder.path().join("config.yaml");
    std::fs::write(&file, yard.text(&url)).unwrap();
    let start = || {
        let mut child = std::process::Command::new(PROGRAM);
        let child = child.arg("run").arg(&file).stderr(Stdio::piped());
        let mut child = child.spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let line = lines.find_map(|line| {
            let line = line.unwrap();
            Some(line.strip_prefix("listening on ")?.to_string())
        });
        std::thread::spawn(move || lines.for_each(drop));
        let address = line.unwrap().split(';').next().unwrap().to_string();
        (Running(child), address)
    };
    let (program, address) = start();
    yard.host("shop.example", "shop").await;
    yard.api("shop", "items", api("shop.example", "/items"))
        .await;
    assert_eq!(yard.done().await, "");
    let mut wrong = api("shop.example", "/items");
    wrong["spec"] = "{".into();
    yard.api("shop", "items", wrong).await;
    assert!(yard.done().await.contains("api.spec"), "{}", yard.refused());
    let status = |address: String| async move {
        let got = send(&address, "GET", "/api/items", "shop.example", "", "").await;
        got.status
    };
    assert_eq!(status(address.clone()).await, 200);

    // It goes on with what signalbox said when its own file changes.
    let limited = format!(
        "{}defaults: {{ rate: {{ per_client: 1/h }} }}\n",
        yard.text(&url)
    );
    std::fs::write(&file, limited).unwrap();
    let pid = program.0.id().to_string();
    let hang_up = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .status();
    assert!(hang_up.unwrap().success());
    let begun = Instant::now();
    while status(address.clone()).await != 429 {
        assert!(begun.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // And after a start without signalbox.
    drop(program);
    std::fs::write(
        &file,
        yard.text(&url)
            .replace(&yard.signalbox.address, "127.0.0.1:1"),
    )
    .unwrap();
    let (_program, address) = start();
    let begun = Instant::now();
    while status(address.clone()).await != 200 {
        assert!(begun.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// More memory than a document needs is refused to what reads it, and so to its tenant.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_check_has_little_memory_and_enough_for_a_large_document() {
    use std::io::Write;
    let mut child = std::process::Command::new(PROGRAM)
        .arg("check-api")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let limits = format!("/proc/{}/limits", child.id());
    until("it has a limit", || {
        let limits = std::fs::read_to_string(&limits).unwrap();
        let line = limits
            .lines()
            .find(|line| line.starts_with("Max address space"));
        line.unwrap().contains(&(256 << 20).to_string())
    })
    .await;
    let operation = |i: usize| {
        let property =
            json!({ "type": "string", "pattern": "^[a-z]{1,20}$", "description": "x".repeat(700) });
        let item = json!({ "get": {
            "operationId": format!("o{i}"),
            "x-marshalyard": { "function": "items", "access": "public" },
            "parameters": [{ "name": "q", "in": "query", "schema": property }],
        } });
        (format!("/p{i}"), item)
    };
    let paths: serde_json::Map<_, _> = (0..500).map(operation).collect();
    let document = json!({ "openapi": "3.1.0", "info": {}, "paths": paths }).to_string();
    assert!(
        (400 << 10..512 << 10).contains(&document.len()),
        "{}",
        document.len()
    );
    let spec = json!({ "host": "shop.example", "path": "/api", "spec": document });
    let asked =
        json!({ "connected": true, "internal": [], "tenant": "shop", "name": "a", "spec": spec });
    let mut input = child.stdin.take().unwrap();
    input.write_all(asked.to_string().as_bytes()).unwrap();
    drop(input);
    let answer = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&answer.stdout).trim(),
        r#"{"problem":null}"#
    );
}

/// What is kept is from the code of then. It must not outlive that, and a change of one tenant must not
/// empty what another has.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_version_of_a_function_begins_anew() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    yard.host("bank.example", "bank").await;
    let route = |host: &str, version: u64| {
        json!({ "host": host, "path": "/*", "to": "page", "access": "public",
                "cache": { "max": "1h" }, "versions": { "page": version } })
    };
    yard.route("shop", "all", route("shop.example", 1)).await;
    yard.route("bank", "all", route("bank.example", 1)).await;
    let document = json!({
        "openapi": "3.1.0", "info": { "title": "a", "version": "1" },
        "paths": { "/kept": { "get": { "operationId": "kept", "x-marshalyard":
            { "function": "page", "access": "public", "cache": { "max": "1h" } } } } },
    })
    .to_string();
    let api = |version: u64| json!({ "host": "api.example", "spec": document, "versions": { "page": version } });
    yard.host("api.example", "shop").await;
    yard.api("shop", "all", api(1)).await;
    assert_eq!(yard.done().await, "");
    yard.becomes("api.example", "/kept", 200).await;

    // How often the function is asked if each is called twice.
    let calls = async |yard: &Yard| {
        let mut all = Vec::new();
        for host in ["shop.example", "bank.example", "api.example"] {
            let before = yard.gate().calls.all().len();
            for _ in 0..2 {
                assert_eq!(yard.status(host, "/kept").await, 200);
            }
            all.push(yard.gate().calls.all().len() - before);
        }
        all
    };
    assert_eq!(calls(&yard).await, [1, 1, 0]);
    yard.route("shop", "all", route("shop.example", 2)).await;
    assert_eq!(calls(&yard).await, [1, 0, 0]);
    yard.api("shop", "all", api(2)).await;
    assert_eq!(yard.done().await, "");
    let start = Instant::now();
    while calls(&yard).await != [0, 0, 1] {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the API has its old answers"
        );
    }

    // Nothing of a deleted tenant is kept.
    let bytes = async |yard: &Yard| {
        let got = send(&yard.gate().manage, "GET", "/metrics", "x", "", "").await;
        let mut lines = got.body.lines();
        let line = lines.find_map(|line| line.strip_prefix("gatehouse_cache_bytes "));
        line.unwrap().parse::<u64>().unwrap()
    };
    let before = bytes(&yard).await;
    yard.stationmaster.delete_tenant("shop");
    yard.stationmaster.settled().await;
    let start = Instant::now();
    while bytes(&yard).await * 3 > before {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it is still kept"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(bytes(&yard).await > 0);
}

/// What another tenant declares, or what is wrong in it, ends nobody's listening.
#[tokio::test]
async fn who_listens_goes_on_until_the_route_itself_changes() {
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    yard.host("bank.example", "bank").await;
    let news = |path: &str| json!({ "host": "shop.example", "path": path, "channel": "all", "access": "public" });
    yard.route("shop", "news", news("/news")).await;
    yard.becomes("shop.example", "/nothing", 404).await;
    let mut listener = TcpStream::connect(&yard.gate().address).await.unwrap();
    let request = "GET /news HTTP/1.1\r\nhost: shop.example\r\n\r\n";
    listener.write_all(request.as_bytes()).await.unwrap();
    let mut got = vec![0; 1024];
    while !String::from_utf8_lossy(&got).contains("retry: ") {
        assert!(listener.read(&mut got).await.unwrap() > 0);
    }
    yard.route("bank", "web", open("bank.example", "/web"))
        .await;
    yard.becomes("bank.example", "/web", 200).await;
    yard.route(
        "bank",
        "web",
        json!({ "host": "bank.example", "channel": "x" }),
    )
    .await;
    yard.route("shop", "web", open("shop.example", "/web"))
        .await;
    yard.becomes("shop.example", "/web", 200).await;
    let wait = Duration::from_millis(300);
    let more = tokio::time::timeout(wait, listener.read(&mut got)).await;
    assert!(more.is_err(), "it ended, or something was sent");
    yard.route("shop", "news", news("/other")).await;
    let end = tokio::time::timeout(Duration::from_secs(5), listener.read(&mut got)).await;
    let length = end.expect("it goes on").unwrap();
    assert_eq!(&got[..length], b"0\r\n\r\n");
}

#[tokio::test]
async fn keys_come_and_go_while_it_runs() {
    use telegraph::secret::hash;
    let mut yard = Yard::new().await;
    yard.host("shop.example", "shop").await;
    let route = json!({ "host": "shop.example", "path": "/p", "to": "web", "access": "key" });
    yard.route("shop", "partner", route).await;
    async fn status(yard: &Yard, key: &str) -> u16 {
        let headers = format!("x-api-key: {key}\r\n");
        let address = &yard.gate().address;
        let got = send(address, "GET", "/p", "shop.example", &headers, "").await;
        got.status
    }
    assert_eq!(status(&yard, "one").await, 401);
    let spec = json!({ "sha256": hash("one"), "rate": "100/s" });
    yard.set("key", "gatehouse:shop:key/acme", spec.clone())
        .await;
    assert_eq!(yard.refused(), "");
    assert_eq!(status(&yard, "one").await, 200);
    let seen = yard.gate().calls.last();
    assert_eq!(seen.header("ce-apikey"), Some("acme"));

    // Who it is would otherwise be a matter of chance.
    yard.set("key", "gatehouse:shop:key/zoo", spec.clone())
        .await;
    assert!(yard.refused().contains("is the same key as `acme`"));
    // Another tenant may have it, which does not reach this one.
    yard.set("key", "gatehouse:bank:key/b", spec.clone()).await;
    assert!(!yard.refused().contains("bank"), "{}", yard.refused());

    // What is wrong changes nothing.
    yard.set("key", "gatehouse:shop:key/acme", json!({ "sha256": "one" }))
        .await;
    assert!(yard.refused().contains("must be the SHA-256"));
    assert_eq!(status(&yard, "one").await, 200);

    yard.remove("key", "gatehouse:shop:key/zoo").await;
    yard.remove("key", "gatehouse:shop:key/acme").await;
    assert_eq!(status(&yard, "one").await, 401);

    // One that was kept out gets its turn once the other is gone.
    yard.set("key", "gatehouse:shop:key/a", spec.clone()).await;
    yard.set("key", "gatehouse:shop:key/b", spec).await;
    assert!(yard.refused().contains("is the same key as `a`"));
    yard.remove("key", "gatehouse:shop:key/a").await;
    until("the other is taken", || yard.refused().is_empty()).await;
    assert_eq!(status(&yard, "one").await, 200);
    assert_eq!(yard.gate().calls.last().header("ce-apikey"), Some("b"));
}
