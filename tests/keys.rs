//! Routes for programs of others, each with a key that a tenant gave it.

mod common;

use common::*;
use gatehouse::config::{self, load_over, Config};
use telegraph::secret::hash;

const ACME: &str = "yard_acme";
const ZOO: &str = "yard_zoo";
const OF_THE_BANK: &str = "yard_bank";

fn keys(acme: &str) -> String {
    format!(
        "
pointsman: {{ url: 'http://127.0.0.1:1' }}
hosts:
  shop.example: {{ tenant: shop }}
  bank.example: {{ tenant: bank }}
tenants:
  shop:
    keys:
      acme: {{ sha256: '{acme}', rate: 2/h }}
      zoo: {{ sha256: '{}', rate: 100/h }}
    routes:
      partner: {{ host: shop.example, path: /partner/*, to: web, access: key }}
      other: {{ host: shop.example, path: /other, to: web, access: key }}
      few: {{ host: shop.example, path: /few, to: web, access: key, rate: {{ per_client: 2/h }} }}
      later: {{ host: shop.example, path: /later, event: {{ type: order }}, access: key }}
      open: {{ host: shop.example, path: /open, to: web, access: public }}
  bank:
    keys:
      acme: {{ sha256: '{}', rate: 100/h }}
    routes:
      partner: {{ host: bank.example, path: /partner, to: web, access: key }}
",
        hash(ZOO),
        hash(OF_THE_BANK),
    )
}

async fn gate() -> Gate {
    start_with("", &keys(&hash(ACME))).await
}

fn with(key: &str) -> String {
    format!("X-Api-Key: {key}\r\n")
}

async fn ask(gate: &Gate, path: &str, headers: &str) -> Got {
    send(&gate.address, "GET", path, "shop.example", headers, "").await
}

#[tokio::test]
async fn a_key_lets_in_and_the_function_learns_only_its_name() {
    let gate = gate().await;
    let headers = format!("{}x_api_key: {ZOO}\r\nce-apikey: acme\r\n", with(ZOO));
    let got = ask(&gate, "/partner/1", &headers).await;
    assert_eq!((got.status, got.body.as_str()), (200, "from the function"));
    let seen = gate.calls.last();
    let names: Vec<_> = seen.headers.get_all("ce-apikey").iter().collect();
    assert_eq!(names, ["zoo"]);
    assert!(!format!("{:?}", seen.headers).contains(ZOO), "{seen:?}");
}

#[tokio::test]
async fn nobody_else_gets_in() {
    let gate = gate().await;
    for headers in [
        String::new(),
        with(""),
        with("yard_other"),
        with("zoo"),
        with(&hash(ZOO)),
        with(OF_THE_BANK),
        with(&format!("{ZOO}, {ZOO}")),
        format!("{}{}", with(ZOO), with(ZOO)),
        format!("{}{}", with("yard_other"), with(ZOO)),
        format!("x_api_key: {ZOO}\r\n"),
        format!("authorization: Bearer {ZOO}\r\n"),
        "ce-apikey: zoo\r\n".into(),
    ] {
        let got = ask(&gate, "/partner/1", &headers).await;
        assert_eq!(got.status, 401, "{headers}");
        assert_eq!(got.header("gatehouse-refused"), Some("not-allowed"));
        assert_eq!(got.body.trim(), "not allowed");
    }
    assert!(gate.calls.all().is_empty());
}

/// A function may have keys of its own, which are none of gatehouse's business.
#[tokio::test]
async fn elsewhere_the_header_is_the_functions() {
    let gate = gate().await;
    let headers = format!("{}ce-apikey: zoo\r\n", with("its-own"));
    assert_eq!(ask(&gate, "/open", &headers).await.status, 200);
    let seen = gate.calls.last();
    assert_eq!(seen.header("x-api-key"), Some("its-own"));
    assert_eq!(seen.header("ce-apikey"), None);
}

#[tokio::test]
async fn a_key_has_one_rate_for_all_routes() {
    let gate = gate().await;
    assert_eq!(ask(&gate, "/partner/1", &with(ACME)).await.status, 200);
    assert_eq!(ask(&gate, "/other", &with(ACME)).await.status, 200);
    let got = ask(&gate, "/partner/1", &with(ACME)).await;
    assert_eq!(got.status, 429);
    assert_eq!(got.header("gatehouse-refused"), Some("rate"));
    assert!(got.header("retry-after").is_some());
    // Neither another key nor that of another tenant with the same name.
    assert_eq!(ask(&gate, "/partner/1", &with(ZOO)).await.status, 200);
    let of_bank = with(OF_THE_BANK);
    let got = send(
        &gate.address,
        "GET",
        "/partner",
        "bank.example",
        &of_bank,
        "",
    )
    .await;
    assert_eq!(got.status, 200);
}

#[tokio::test]
async fn guesses_are_counted_too() {
    let gate = gate().await;
    for status in [401, 401, 429] {
        assert_eq!(ask(&gate, "/few", &with("guess")).await.status, status);
    }
    assert_eq!(ask(&gate, "/few", &with(ZOO)).await.status, 429);
}

#[tokio::test]
async fn an_event_says_whose_key_it_was() {
    let (url, calls) = start_roundhouse().await;
    let text = keys(&hash(ACME)).replace("http://127.0.0.1:1", &url);
    let gate = run(config(&url, "", &text), calls).await;
    let send = |headers: String| {
        let address = gate.address.clone();
        async move { send(&address, "POST", "/later", "shop.example", &headers, "x").await }
    };
    assert_eq!(send(with("yard_other")).await.status, 401);
    assert!(gate.calls.all().is_empty());
    send(with(ZOO)).await;
    let seen = gate.calls.last();
    assert_eq!(seen.target, "/tenants/shop/events");
    assert_eq!(seen.header("ce-apikey"), Some("zoo"));
    assert_eq!(seen.header("x-api-key"), None);
}

#[tokio::test]
async fn a_key_that_is_gone_or_new_counts_at_once() {
    let gate = gate().await;
    assert_eq!(ask(&gate, "/partner/1", &with(ACME)).await.status, 200);
    let changed = config("http://127.0.0.1:1", "", &keys(&hash("yard_new")));
    gate.state.reload(changed);
    assert_eq!(ask(&gate, "/partner/1", &with(ACME)).await.status, 401);
    // Let in, although there is no roundhouse any more.
    assert_eq!(
        ask(&gate, "/partner/1", &with("yard_new")).await.status,
        503
    );
}

fn load(text: &str, previous: Option<&Config>) -> (Config, Vec<String>) {
    let text = format!("roundhouse: {{ url: 'http://r:1' }}\n{text}");
    let loaded = load_over(&text, &|_| None, previous).unwrap();
    (loaded.config, loaded.problems)
}

fn names(config: &Config, tenant: &str) -> Vec<(String, String)> {
    let keys = config.keys.get(tenant).into_iter().flatten();
    let mut names: Vec<_> = keys.map(|(h, k)| (k.name.clone(), h.clone())).collect();
    names.sort();
    names
}

/// Otherwise a slip would lock a partner out, or another tenant's reload would fail.
#[test]
fn a_mistake_in_a_key_leaves_that_key_as_it_was() {
    let (before, problems) = load(&keys(&hash(ACME)), None);
    assert!(problems.is_empty(), "{problems:?}");
    let (after, problems) = load(&keys("wrong"), Some(&before));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("tenants.shop.keys.acme.sha256: "));
    assert_eq!(names(&after, "shop"), names(&before, "shop"));
    assert_eq!(names(&after, "bank"), names(&before, "bank"));
    let (fresh, _) = load(&keys("wrong"), None);
    assert_eq!(names(&fresh, "shop"), [("zoo".into(), hash(ZOO))]);
}

/// Or whoever has it could go on.
#[test]
fn a_key_that_is_not_written_any_more_is_gone() {
    let (before, _) = load(&keys(&hash(ACME)), None);
    let (after, problems) = load(&keys(&hash("yard_new")), Some(&before));
    assert!(problems.is_empty(), "{problems:?}");
    let left = [("acme".into(), hash("yard_new")), ("zoo".into(), hash(ZOO))];
    assert_eq!(names(&after, "shop"), left);
    // Also if something is wrong with another one.
    let without = keys("wrong").replace("zoo: {", "new: {");
    let (after, problems) = load(&without, Some(&before));
    assert_eq!(problems.len(), 1, "{problems:?}");
    let left = [("acme".into(), hash(ACME)), ("new".into(), hash(ZOO))];
    assert_eq!(names(&after, "shop"), left);
}

#[test]
fn keys_that_are_refused() {
    let read = |text: &str| {
        let text = format!("roundhouse: {{ url: 'http://r:1' }}\n{text}");
        config::load(&text, &|_| None).map_err(|problems| problems.to_string())
    };
    let good = keys(&hash(ACME));
    assert!(read(&good).is_ok());
    for (from, to, problem) in [
        // The secret itself has no place here.
        (
            hash(ACME),
            ACME.to_string(),
            "keys.acme.sha256: must be the SHA-256 of a key",
        ),
        (
            hash(ACME),
            hash(ACME).to_uppercase(),
            "keys.acme.sha256: must be",
        ),
        (hash(ACME), hash(ZOO), "is the same key as `acme`"),
        ("2/h".into(), "2".into(), "keys.acme.rate: must be such as"),
        ("2/h".into(), "0/h".into(), "keys.acme.rate: needs a number"),
        (
            "      acme: { sha256".into(),
            "      Ac me: { sha256".into(),
            "keys.Ac me",
        ),
        (
            "rate: 2/h".into(),
            "routes: [partner]".into(),
            "unknown field `routes`",
        ),
    ] {
        let text = good.replacen(&from, &to, 1);
        assert_ne!(text, good);
        let problems = read(&text).unwrap_err();
        assert!(problems.contains(problem), "{problems}");
    }
}

#[test]
fn what_does_not_go_with_a_key() {
    let good = keys(&hash(ACME));
    for (more, problem) in [
        (
            "to: web, cache: { max: 5m }",
            "cache: is only for routes that anyone may call",
        ),
        ("channel: all", "channel: does not go with `access: key`"),
        ("channel: own", "channel: does not go with `access: key`"),
    ] {
        let text = good.replacen("path: /other, to: web", &format!("path: /other, {more}"), 1);
        let (_, problems) = load(&text, None);
        assert!(
            problems.iter().any(|one| one.contains(problem)),
            "{problems:?}"
        );
    }
}
