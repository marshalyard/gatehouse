//! What a config may say, and above all what it may not.

use gatehouse::config::{self, Channel, Config};

fn load(text: &str) -> Result<Config, String> {
    config::load(text, &|_| None).map_err(|problems| problems.to_string())
}

fn with_route(route: &str) -> Result<Config, String> {
    load(&format!(
        "roundhouse: {{ url: 'http://roundhouse:8090' }}\n\
         hosts: {{ shop.example: {{ tenant: shop }}, blog.example: {{ tenant: blog }} }}\n\
         tenants: {{ shop: {{ routes: {{ a: {{ {route} }} }} }} }}\n"
    ))
}

const GOOD: &str = "host: shop.example, path: /a, to: f, access: public";

#[test]
fn a_plain_config_is_read() {
    let config = with_route(GOOD).unwrap();
    assert_eq!(config.server.listen.port(), 8040);
    assert_eq!(config.server.manage.port(), 8041);
    assert_eq!(config.server.max_request_size, 1 << 20);
    assert_eq!(config.server.max_concurrency, 256);
}

#[test]
fn nothing_is_public_by_accident() {
    let problems = with_route("host: shop.example, path: /a, to: f").unwrap_err();
    assert!(problems.contains("access"), "{problems}");
    for access in ["open", "Public", "''"] {
        let route = format!("host: shop.example, path: /a, to: f, access: {access}");
        assert!(with_route(&route).is_err(), "{access}");
    }
}

#[test]
fn a_tenant_uses_only_its_own_hosts() {
    for host in ["blog.example", "other.example"] {
        let problems = with_route(&GOOD.replace("shop.example", host)).unwrap_err();
        assert!(problems.contains("host"), "{problems}");
    }
    let domain = "domain: apps.example\nroundhouse: { url: 'http://r:1' }\n\
        tenants: { shop: { routes: { a: { host: shop.apps.example, path: /a, to: f, access: public } } } }\n";
    load(domain).unwrap();
    assert!(load(&domain.replace("host: shop.", "host: blog.")).is_err());
    // Nor can the operator give away the name that a tenant has by the domain.
    let taken = format!("{domain}hosts: {{ shop.apps.example: {{ tenant: blog }} }}\n");
    assert!(load(&taken).is_err());
}

#[test]
fn paths_and_names_that_mean_nothing_clear_are_refused() {
    for path in [
        "a", "/a*", "/a/*/b", "/{id}", "/a/../b", "/a?x", "/a/%2f", "",
    ] {
        let route = format!("host: shop.example, path: '{path}', to: f, access: public");
        assert!(with_route(&route).is_err(), "{path}");
    }
    for bad in ["to: '../x'", "to: 'A'", "to: ''"] {
        assert!(with_route(&GOOD.replace("to: f", bad)).is_err(), "{bad}");
    }
    assert!(with_route(&format!("{GOOD}, methods: []")).is_err());
    assert!(with_route(&format!("{GOOD}, methods: [get]")).is_err());
    assert!(with_route(&format!("{GOOD}, timeout: 0s")).is_err());
    assert!(with_route(&format!("{GOOD}, concurrency: 0")).is_err());
    assert!(with_route(&format!("{GOOD}, unknown: 1")).is_err());
}

#[test]
fn two_routes_for_the_same_requests_are_refused() {
    let two = |one: &str, other: &str| {
        load(&format!(
            "roundhouse: {{ url: 'http://r:1' }}\nhosts: {{ shop.example: {{ tenant: shop }} }}\n\
             tenants: {{ shop: {{ routes: {{\n\
             a: {{ host: shop.example, to: f, access: public, {one} }},\n\
             b: {{ host: shop.example, to: g, access: public, {other} }} }} }} }}\n"
        ))
    };
    assert!(two("path: /a", "path: /a").is_err());
    assert!(two("path: '/a/*'", "path: '/a/*'").is_err());
    assert!(two("path: /a, methods: [GET, PUT]", "path: /a, methods: [PUT]").is_err());
    assert!(two("path: /a", "path: '/a/*'").is_ok());
    assert!(two("path: /a", "path: /a, methods: [PUT]").is_ok());
    assert!(two("path: /a, methods: [GET]", "path: /a, methods: [PUT]").is_ok());
}

#[test]
fn a_proxy_is_named_by_its_network() {
    let with = |behind: &str| {
        load(&format!(
            "server: {{ behind: [{behind}] }}\nroundhouse: {{ url: 'http://r:1' }}\n"
        ))
    };
    assert!(with("'10.0.0.0/8', '192.0.2.1', 'fd00::/8'").is_ok());
    for bad in ["'10.0.0.0/33'", "'proxy'", "'10.0.0.0/x'"] {
        assert!(with(bad).is_err(), "{bad}");
    }
}

#[test]
fn roundhouse_is_reached_without_tls() {
    // For now: it is on the platform's own network.
    assert!(load("roundhouse: { url: 'https://r:1' }\n").is_err());
}

#[test]
fn the_example_config_is_right() {
    let config = load(include_str!("../gatehouse.example.yaml")).unwrap();
    assert_eq!(config.routes.len(), 1);
}

#[test]
fn a_route_for_accounts_needs_stationmaster() {
    let route = "host: shop.example, path: /a, to: f, access: stationmaster";
    let problems = with_route(route).unwrap_err();
    assert!(problems.contains("stationmaster"), "{problems}");
    assert!(with_route(&route.replace("access: stationmaster", "access: function")).is_ok());
}

#[test]
fn limits_and_browsers_are_written_clearly_or_not_at_all() {
    for good in [
        "rate: { per_client: 5/s, all: 100/m }",
        "allow_from: ['10.0.0.0/8']",
        "cors: { origins: ['*'] }",
        "cors: { origins: ['http://localhost:3000'], credentials: true }",
    ] {
        with_route(&format!("{GOOD}, {good}")).unwrap();
    }
    for bad in [
        "rate: { per_client: 0/s }",
        "rate: { per_client: 5 }",
        "rate: { per_client: 5/d }",
        "rate: { each: 5/s }",
        "allow_from: []",
        "allow_from: ['anyone']",
        "cors: { origins: [] }",
        "cors: { origins: ['shop.example'] }",
        "cors: { origins: ['https://shop.example/'] }",
        "cors: { origins: ['null'] }",
        // Any page could then act as whoever is signed in.
        "cors: { origins: ['*'], credentials: true }",
        "cors: { origins: ['*'], headers: ['a b'] }",
    ] {
        assert!(with_route(&format!("{GOOD}, {bad}")).is_err(), "{bad}");
    }
}

fn authorized(access: &str) -> Result<config::Config, config::Errors> {
    let text = format!(
        "roundhouse: {{ url: 'http://r' }}\nhosts: {{ a.example: {{ tenant: shop }} }}\n\
         tenants: {{ shop: {{ routes: {{ all: {{ host: a.example, path: /, to: web, \
         access: {access} }} }} }} }}\n"
    );
    config::load(&text, &|_| None)
}

#[test]
fn an_authorizer() {
    let full =
        "{ authorizer: { function: check, identity: [Authorization], keep: 5m, timeout: 2s } }";
    let config = authorized(full).unwrap();
    let config::Access::Authorizer(authorizer) = &config.routes[0].access else {
        panic!("{:?}", config.routes[0].access);
    };
    assert_eq!(authorizer.function, "check");
    assert_eq!(authorizer.identity, ["authorization"]);
    assert_eq!(authorizer.keep.as_secs(), 300);
    assert_eq!(authorizer.timeout.as_secs(), 2);

    let config = authorized("{ authorizer: { function: check } }").unwrap();
    let config::Access::Authorizer(authorizer) = &config.routes[0].access else {
        panic!("{:?}", config.routes[0].access);
    };
    assert_eq!(authorizer.keep.as_secs(), 0);
    assert_eq!(authorizer.timeout.as_secs(), 5);
}

#[test]
fn authorizers_that_are_refused() {
    let cases = [
        (
            "{ authorizer: { function: No/Such } }",
            "authorizer.function",
        ),
        (
            "{ authorizer: { function: check, keep: 1s } }",
            "needs `identity`",
        ),
        (
            "{ authorizer: { function: check, identity: [authorization], keep: 6m } }",
            "at most 5m",
        ),
        (
            "{ authorizer: { function: check, timeout: 0s } }",
            "longer than zero",
        ),
        (
            "{ authorizer: { function: check, identity: [] } }",
            "identity",
        ),
        (
            "{ authorizer: { function: check, identity: ['a b'] } }",
            "not the name of a header",
        ),
        // The authorizer never gets these, so they cannot say who calls it.
        (
            "{ authorizer: { function: check, identity: [ce-user] } }",
            "not passed on",
        ),
        (
            "{ authorizer: { function: check, identity: [marshalyard_token] } }",
            "not passed on",
        ),
        (
            "{ authorizer: { function: check, identity: [x-forwarded-for] } }",
            "not passed on",
        ),
        ("{ authorizer: { function: check, kept: 1s } }", "kept"),
        ("{ authorizer: { } }", "function"),
        ("{ other: 1 }", "other"),
        ("{ }", "access"),
        ("authorizer", "is not one of these"),
    ];
    for (access, expected) in cases {
        let problems = match authorized(access) {
            Ok(_) => panic!("{access} was taken"),
            Err(problems) => problems.to_string(),
        };
        assert!(problems.contains(expected), "{access}: {problems}");
    }
}

const JWT: &str = "issuer: 'https://login.example', audience: shop-api";

#[test]
fn tokens_of_users() {
    let text = format!(
        "{{ jwt: {{ {JWT}, scopes: [orders.write], require: {{ groups: [admins], level: [2, true] }} }} }}"
    );
    let config = authorized(&text).unwrap();
    let config::Access::Jwt(jwt) = &config.routes[0].access else {
        panic!("{:?}", config.routes[0].access)
    };
    assert_eq!(jwt.issuer.as_str(), "https://login.example");
    assert_eq!(
        (jwt.audience.as_str(), &jwt.scopes[..]),
        ("shop-api", &["orders.write".to_string()][..])
    );
    assert_eq!(jwt.require["groups"], ["admins"]);
    assert_eq!(config.routes[0].access.name(), "jwt https://login.example");
}

#[test]
fn rules_for_tokens_that_are_refused() {
    for (wrong, names) in [
        ("audience: shop-api".to_string(), "issuer"),
        ("issuer: 'https://login.example'".into(), "audience"),
        ("issuer: login.example, audience: a".into(), "jwt.issuer"),
        // Whoever is in between could give other keys.
        (
            "issuer: 'http://login.example', audience: a".into(),
            "https",
        ),
        (
            "issuer: 'https://login.example', audience: ''".into(),
            "jwt.audience",
        ),
        (format!("{JWT}, scopes: []"), "jwt.scopes"),
        (format!("{JWT}, scopes: ['a b']"), "jwt.scopes"),
        (format!("{JWT}, scopes: ['a\"']"), "jwt.scopes"),
        (format!("{JWT}, require: {{}}"), "jwt.require"),
        (
            format!("{JWT}, require: {{ groups: [] }}"),
            "jwt.require.groups",
        ),
        (
            format!("{JWT}, require: {{ groups: [[a]] }}"),
            "jwt.require.groups",
        ),
        (
            format!("{JWT}, require: {{ groups: [null] }}"),
            "jwt.require.groups",
        ),
        (format!("{JWT}, scope: [a]"), "scope"),
    ] {
        let problem = authorized(&format!("{{ jwt: {{ {wrong} }} }}")).unwrap_err();
        let problem = problem.to_string();
        assert!(problem.contains(names), "{wrong}: {problem}");
    }
    let both = format!("{{ jwt: {{ {JWT} }}, authorizer: {{ function: check }} }}");
    let problem = authorized(&both).unwrap_err().to_string();
    assert!(problem.contains("one of these"), "{problem}");
}

#[test]
fn a_route_may_stream_its_answers() {
    assert!(!with_route(GOOD).unwrap().routes[0].stream);
    let config = with_route(&format!("{GOOD}, stream: true")).unwrap();
    assert!(config.routes[0].stream);
}

#[test]
fn an_event_has_no_answer_to_stream() {
    let event = "host: shop.example, path: /a, event: { type: a.b }, access: public, stream: true";
    let problems = with_route(event).unwrap_err();
    assert!(problems.contains("a.stream: "), "{problems}");
}

#[test]
fn a_route_may_be_a_channel() {
    let station = format!(
        "stationmaster: {{ url: 'http://s:1', public_key: '{}' }}\n",
        "ab".repeat(32)
    );
    let with = |rest: &str| {
        load(&format!(
            "{station}roundhouse: {{ url: 'http://r:1' }}\nhosts: {{ shop.example: {{ tenant: shop }} }}\n\
             tenants: {{ shop: {{ routes: {{ a: {{ host: shop.example, path: /a, {rest} }} }} }} }}\n"
        ))
    };
    let users = "access: { jwt: { issuer: 'https://login.example', audience: a } }";
    let open = with("channel: all, access: public").unwrap();
    assert_eq!(open.routes[0].channel(), Some(Channel::All));
    assert_eq!(open.routes[0].methods, Some(vec![http::Method::GET]));
    let own = with(&format!(
        "channel: own, {users}, cors: {{ origins: ['*'] }}"
    ))
    .unwrap();
    assert_eq!(own.routes[0].channel(), Some(Channel::Own));
    for (bad, place) in [
        // Nobody could be meant.
        ("channel: own, access: public", "a.channel: "),
        ("channel: own, access: function", "a.channel: "),
        ("channel: own, access: stationmaster", "a.channel: "),
        ("channel: some, access: public", "a.channel: "),
        ("channel: all, to: f, access: public", "a: needs either"),
        (
            "channel: all, event: { type: t }, access: public",
            "a: needs either",
        ),
        ("channel: all, access: public, stream: true", "a.stream: "),
        ("channel: all, access: public, timeout: 5s", "a.timeout: "),
        (
            "channel: all, access: public, concurrency: 5",
            "a.concurrency: ",
        ),
        (
            "channel: all, access: public, methods: [POST]",
            "a.methods: ",
        ),
        (
            "channel: all, access: public, cache: { max: 5m }",
            "a.cache: ",
        ),
        ("channel: all", "a.access: "),
    ] {
        let problem = with(bad).unwrap_err();
        assert!(problem.contains(place), "{bad}: {problem}");
    }
    // Nobody could say who sends the events.
    let alone = with_route("host: shop.example, path: /a, channel: all, access: public");
    let problem = alone.unwrap_err();
    assert!(
        problem.contains("a.channel: needs the `stationmaster`"),
        "{problem}"
    );
}

#[test]
fn a_route_may_have_a_cache() {
    let config = with_route(&format!(
        "{GOOD}, cache: {{ max: 5m, vary: [Accept-Language] }}"
    ));
    let cache = config.unwrap().routes[0].cache.clone().unwrap();
    assert_eq!(cache.max.as_secs(), 300);
    assert_eq!(cache.vary, ["accept-language"]);
    for (route, said) in [
        (format!("{GOOD}, cache: {{}}"), "max"),
        (format!("{GOOD}, cache: {{ max: 0s }}"), "a.cache.max: "),
        (format!("{GOOD}, cache: {{ max: 25h }}"), "a.cache.max: "),
        (
            format!("{GOOD}, cache: {{ max: 5m, vary: [Cookie] }}"),
            "a person",
        ),
        (
            format!("{GOOD}, cache: {{ max: 5m, vary: [authorization] }}"),
            "a person",
        ),
        (
            format!("{GOOD}, cache: {{ max: 5m, vary: [x-forwarded-host] }}"),
            "not a header",
        ),
        (
            format!("{GOOD}, cache: {{ max: 5m, vary: [connection] }}"),
            "not a header",
        ),
        (
            format!("{GOOD}, cache: {{ max: 5m, vary: ['a b'] }}"),
            "not a header",
        ),
        (
            format!("{GOOD}, cache: {{ max: 5m }}, stream: true"),
            "a.cache: ",
        ),
        (format!("{GOOD}, versions: {{ f: 1 }}"), "versions"),
        (
            "host: shop.example, path: /a, to: f, cache: { max: 5m }, \
             access: { authorizer: { function: g, identity: [x-key] } }"
                .into(),
            "a.cache: ",
        ),
    ] {
        let problems = with_route(&route).unwrap_err();
        assert!(problems.contains(said), "{route}: {problems}");
    }
}
