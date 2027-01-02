//! An API from an OpenAPI document.

mod common;

use common::*;
use gatehouse::config::{self, Config};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const CATALOG: &str = r##"
openapi: 3.1.0
info: { title: Catalog, version: "1" }
x-marshalyard: { function: catalog }
paths:
  /items:
    get:
      operationId: listItems
      x-marshalyard: { access: public }
      parameters:
        - { name: limit, in: query, schema: { type: integer, minimum: 1, maximum: 100 } }
        - { name: tag, in: query, schema: { type: array, items: { type: string, pattern: "^[a-z]+$" }, maxItems: 2 } }
        - { name: ids, in: query, explode: false, schema: { type: array, items: { type: integer } } }
        - { name: all, in: query, schema: { type: boolean } }
        - { name: price, in: query, schema: { type: number, exclusiveMinimum: 0, multipleOf: 0.01 } }
        - { name: q, in: query, schema: { minLength: 2, maxLength: 4 } }
        - { name: X-Version, in: header, required: true, schema: { enum: ["1", "2"] } }
        - { name: Authorization, in: header, required: true }
      responses: { 200: { description: some } }
    post:
      operationId: addItem
      x-marshalyard: { access: public, function: catalog-write }
      requestBody:
        required: true
        content: { application/json: {}, "image/*": {} }
  /items/new:
    get:
      operationId: newItem
      x-marshalyard: { access: public }
  /items/{id}:
    parameters:
      - { $ref: "#/components/parameters/Id" }
    get:
      operationId: getItem
      x-marshalyard: { access: public }
components:
  parameters:
    Id: { name: id, in: path, required: true, schema: { $ref: "#/components/schemas/Id" } }
  schemas:
    Id: { type: string, pattern: "^\\d{4}$" }
"##;

/// A config with one API of `shop`, and the folder that holds its document.
fn write(document: &str, api: &str, routes: &str) -> (TempDir, String) {
    let folder = TempDir::new().unwrap();
    let spec = folder.path().join("catalog.yaml");
    std::fs::write(&spec, document).unwrap();
    let rest = format!(
        "defaults: {{ rate: {{ per_client: 1000/s, all: 1000/s }} }}\n\
         hosts:\n  shop.example: {{ tenant: shop }}\ntenants:\n  shop:\n    routes:\n{routes}\n    \
         apis:\n      catalog: {{ host: shop.example, spec: '{}'{api} }}\n",
        spec.display()
    );
    (folder, rest)
}

const NONE: &str = "      {}";

async fn gate_with(api: &str, routes: &str) -> Gate {
    let (_folder, rest) = write(CATALOG, api, routes);
    start_with("", &rest).await
}

async fn gate() -> Gate {
    gate_with(", path: /catalog", NONE).await
}

async fn ask(gate: &Gate, method: &str, path: &str, headers: &str, body: &str) -> Got {
    send(&gate.address, method, path, "shop.example", headers, body).await
}

const V: &str = "x-version: 1\r\n";

async fn list(gate: &Gate, query: &str) -> Got {
    ask(gate, "GET", &format!("/catalog/items{query}"), V, "").await
}

fn load(document: &str, api: &str, routes: &str) -> Result<Config, String> {
    let (_folder, rest) = write(document, api, routes);
    let text = format!("roundhouse: {{ url: 'http://r' }}\n{rest}");
    config::load(&text, &|_| None).map_err(|problems| problems.to_string())
}

#[tokio::test]
async fn each_operation_is_a_route_to_its_function() {
    let gate = gate().await;
    for (method, path, headers, function) in [
        ("GET", "/catalog/items", V, "catalog"),
        ("GET", "/catalog/items/new", "", "catalog"),
        ("GET", "/catalog/items/1234", "", "catalog"),
        (
            "POST",
            "/catalog/items",
            "content-type: application/json\r\n",
            "catalog-write",
        ),
    ] {
        let body = if method == "POST" { "{}" } else { "" };
        let got = ask(&gate, method, path, headers, body).await;
        assert_eq!(got.status, 200, "{method} {path}");
        let seen = gate.calls.last();
        let target = format!("/tenants/shop/functions/{function}{path}");
        assert_eq!(seen.target, target);
    }
    assert_eq!(
        gate.calls.last().header("ce-source"),
        Some("/gatehouse/shop/catalog.addItem")
    );
}

#[tokio::test]
async fn what_the_document_does_not_have_reaches_no_function() {
    let routes = "      web: { host: shop.example, path: /*, to: web, access: public }";
    let gate = gate_with(", path: /catalog", routes).await;
    for (method, path, status) in [
        ("GET", "/catalog", 404),
        ("GET", "/catalog/other", 404),
        ("GET", "/catalog/items/", 404),
        ("GET", "/catalog/items/1234/more", 404),
        ("DELETE", "/catalog/items", 405),
        ("DELETE", "/catalog/items/1234", 405),
        // A fixed part wins over a parameter, also for another method.
        ("POST", "/catalog/items/new", 405),
    ] {
        let got = ask(&gate, method, path, "", "").await;
        assert_eq!(got.status, status, "{method} {path}");
    }
    assert!(gate.calls.all().is_empty());
    let got = ask(&gate, "GET", "/catalogue", "", "").await;
    assert_eq!(got.status, 200);
    assert!(gate.calls.last().target.contains("/functions/web/"));
}

#[tokio::test]
async fn parameters_that_fit_are_passed_on_as_they_came() {
    let gate = gate().await;
    for query in [
        "?limit=100",
        "?tag=a&tag=b",
        "?tag=a",
        "?ids=1,2,3",
        "?all=false",
        "?price=12.34",
        "?q=ab%C3%A4",
        "?q=a+b",
        "?unknown=%3Cx%3E&unknown=2",
        "?l%69mit=5",
    ] {
        let got = list(&gate, query).await;
        assert_eq!(got.status, 200, "{query}: {}", got.body);
        let target = gate.calls.last().target;
        assert!(target.ends_with(query), "{target}");
    }
}

#[tokio::test]
async fn parameters_that_do_not_fit_are_refused_without_repeating_them() {
    let gate = gate().await;
    for (query, says) in [
        ("?limit=0", "query limit"),
        ("?limit=101", "query limit"),
        ("?limit=1.5", "query limit"),
        ("?limit=%2B5", "query limit"),
        ("?limit=05", "query limit"),
        ("?limit=", "query limit"),
        ("?limit=1&limit=2", "query limit"),
        ("?limit=1&l%69mit=999", "query limit"),
        ("?tag=a&tag=B4D", "query tag"),
        ("?tag=a&tag=b&tag=c", "query tag"),
        ("?tag=a,b", "query tag"),
        ("?ids=1,x", "query ids"),
        ("?ids=1&ids=2", "query ids"),
        ("?all=yes", "query all"),
        ("?price=0", "query price"),
        ("?price=0.001", "query price"),
        ("?price=inf", "query price"),
        ("?q=a", "query q"),
        ("?q=abcde", "query q"),
        ("?q=%ff%ff", "query q"),
        ("?q=%zz", "query"),
    ] {
        let got = list(&gate, query).await;
        assert_eq!(got.status, 400, "{query}");
        assert_eq!(got.header("gatehouse-refused"), Some("invalid"));
        assert!(got.body.starts_with(says), "{query}: {}", got.body);
        assert!(
            !got.body.contains("B4D") && !got.body.contains("abcde"),
            "{}",
            got.body
        );
    }
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn headers_and_parts_of_the_path_are_checked() {
    let gate = gate().await;
    for headers in [
        "",
        "x-version: 3\r\n",
        "x-version: 1\r\nx-version: 2\r\n",
        // Named by `Connection`, the function would not get it.
        "x-version: 1\r\nconnection: x-version\r\n",
    ] {
        let got = ask(&gate, "GET", "/catalog/items", headers, "").await;
        assert_eq!(got.status, 400, "{headers}");
        assert!(got.body.starts_with("header x-version"), "{}", got.body);
    }
    for path in [
        "/catalog/items/12345",
        "/catalog/items/abcd",
        "/catalog/items/%D9%A1234",
    ] {
        let got = ask(&gate, "GET", path, "", "").await;
        assert_eq!(got.status, 400, "{path}");
        assert!(got.body.starts_with("path id"), "{}", got.body);
    }
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn the_type_of_a_body() {
    let gate = gate().await;
    for (headers, body, status) in [
        (
            "content-type: application/json; charset=utf-8\r\n",
            "{}",
            200,
        ),
        ("content-type: IMAGE/png\r\n", "x", 200),
        ("content-type: text/plain\r\n", "x", 415),
        ("", "x", 415),
        (
            "content-type: application/json\r\ncontent-type: text/plain\r\n",
            "x",
            415,
        ),
        ("content-type: application/json\r\n", "", 400),
    ] {
        let got = ask(&gate, "POST", "/catalog/items", headers, body).await;
        assert_eq!(got.status, status, "{headers}{body}");
    }
    assert_eq!(gate.calls.all().len(), 2);
}

#[tokio::test]
async fn only_who_may_call_learns_what_is_wrong() {
    let document = CATALOG.replace(
        "operationId: listItems\n      x-marshalyard: { access: public }",
        "operationId: listItems\n      x-marshalyard: { access: { authorizer: { function: check-session } } }",
    );
    let (_folder, rest) = write(&document, "", NONE);
    let gate = start_with("", &rest).await;
    let got = ask(&gate, "GET", "/items?limit=0", "authorization: no\r\n", "").await;
    assert_eq!(got.status, 401);
    let got = ask(&gate, "GET", "/items?limit=0", "authorization: yes\r\n", "").await;
    assert_eq!(got.status, 400);
}

#[test]
fn check_knows_the_operations_and_what_is_only_described() {
    let config = load(CATALOG, ", path: /catalog", NONE).unwrap();
    let names: Vec<&str> = config
        .routes
        .iter()
        .map(|route| route.name.as_str())
        .collect();
    assert_eq!(names.len(), 4);
    assert!(names.contains(&"catalog.getItem"), "{names:?}");
    let notes = config.notes.join("\n");
    assert!(
        notes.contains("info") && notes.contains("responses"),
        "{notes}"
    );
}

#[test]
fn an_operation_may_stream_its_answers() {
    let public = "operationId: listItems\n      x-marshalyard: { access: public";
    let document = CATALOG.replace(public, &format!("{public}, stream: true"));
    let config = load(&document, "", NONE).unwrap();
    let streams = config.routes.iter().filter(|route| route.stream);
    let names: Vec<&str> = streams.map(|route| route.name.as_str()).collect();
    assert_eq!(names, ["catalog.listItems"]);
}

#[test]
fn documents_that_are_refused() {
    // Each is the catalog with one thing changed.
    let cases: &[(&str, &str, &str)] = &[
        ("openapi: 3.1.0", "openapi: 3.0.3", "3.1"),
        ("openapi: 3.1.0", "openapi: 3.2.0", "3.1"),
        ("openapi: 3.1.0", "swagger: \"2.0\"", "swagger"),
        ("info:", "webhooks: {}\ninfo:", "webhooks"),
        ("info:", "surprise: 1\ninfo:", "surprise"),
        ("operationId: newItem", "operationId: getItem", "used twice"),
        (
            "operationId: newItem",
            "operationId: 'new item'",
            "operationId",
        ),
        ("      operationId: newItem\n", "", "operationId"),
        (
            "      operationId: newItem\n      x-marshalyard: { access: public }",
            "      operationId: newItem",
            "access",
        ),
        (
            "x-marshalyard: { function: catalog }",
            "x-marshalyard: { function: catalog, access: public }",
            "access",
        ),
        (
            "x-marshalyard: { function: catalog }",
            "x-marshalyard: {}",
            "function",
        ),
        (
            "x-marshalyard: { function: catalog }",
            "x-marshalyard: { function: catalog, cache: 1m }",
            "cache",
        ),
        (
            "operationId: newItem",
            "operationId: newItem\n      callbacks: {}",
            "callbacks",
        ),
        ("/items/new:", "/items/x-{id}:", "whole part"),
        ("/items/new:", "/items/{other}:", "fits the same requests"),
        ("/items/new:", "items/new:", "must start with /"),
        (
            "in: query, schema: { type: boolean }",
            "in: cookie, schema: { type: boolean }",
            "cookie",
        ),
        (
            "in: query, schema: { type: boolean }",
            "in: query, style: deepObject, schema: { type: boolean }",
            "deepObject",
        ),
        (
            "in: query, schema: { type: boolean }",
            "in: query, content: {}",
            "content",
        ),
        ("type: boolean", "type: object", "object"),
        ("type: boolean", "type: boolean, if: {}", "`if`"),
        ("type: boolean", "type: boolean, minimum: 1", "minimum"),
        ("minLength: 2", "minimum: 2", "minimum"),
        ("pattern: \"^[a-z]+$\"", "pattern: \"(?=a)\"", "pattern"),
        ("pattern: \"^[a-z]+$\"", "pattern: \"\\\\1\"", "pattern"),
        ("pattern: \"^[a-z]+$\"", "pattern: \"(?i)a\"", "pattern"),
        ("#/components/schemas/Id", "other.yaml#/Id", "$ref"),
        (
            "#/components/schemas/Id",
            "#/components/schemas/Gone",
            "Gone",
        ),
        (
            "Id: { type: string",
            "Id: { $ref: \"#/components/schemas/Id\", type: string",
            "$ref",
        ),
        (
            "name: id, in: path, required: true",
            "name: id, in: path",
            "required",
        ),
        ("name: id, in: path", "name: other, in: path", "id"),
        ("name: X-Version", "name: X-Forwarded-For", "not passed on"),
        (
            "content: { application/json: {}, \"image/*\": {} }",
            "content: { \"image/*\": { schema: { type: object } } }",
            "only JSON",
        ),
        (
            "content: { application/json: {}, \"image/*\": {} }",
            "content: { application/json: { schema: { type: object, patternProperties: {} } } }",
            "patternProperties",
        ),
        (
            "content: { application/json: {}, \"image/*\": {} }",
            "content: { application/json: { schema: { $ref: \"#/components/schemas/Gone\" } } }",
            "Gone",
        ),
        (
            "operationId: newItem",
            "operationId: newItem\n      security: [{ key: [] }]",
            "security",
        ),
    ];
    for (from, to, expected) in cases {
        assert!(CATALOG.contains(from), "{from}");
        let document = CATALOG.replacen(from, to, 1);
        let problems = match load(&document, "", NONE) {
            Ok(_) => panic!("{to} was taken"),
            Err(problems) => problems,
        };
        assert!(problems.contains(expected), "{to}: {problems}");
    }
}

#[test]
fn apis_and_routes_that_do_not_go_together() {
    let same = "      one: { host: shop.example, path: /items, to: web, access: public }";
    let problems = load(CATALOG, "", same).unwrap_err();
    assert!(problems.contains("fits the same requests"), "{problems}");
    let problems = load(CATALOG, ", path: /catalog/*", NONE).unwrap_err();
    assert!(problems.contains("apis.catalog.path"), "{problems}");
    let problems = load(&"#".repeat(600 << 10), "", NONE).unwrap_err();
    assert!(problems.contains("512 KiB"), "{problems}");
    let problems = config::load(
        "roundhouse: { url: 'http://r' }\nhosts: { a.example: { tenant: shop } }\n\
         tenants: { shop: { apis: { x: { host: a.example, spec: /no/such/file } } } }\n",
        &|_| None,
    );
    assert!(problems.unwrap_err().to_string().contains("apis.x.spec"));
}

#[test]
fn a_document_that_unfolds_without_end_is_refused() {
    let mut document = String::from("openapi: 3.1.0\ninfo:\n  a0: &a0 [x,x,x,x,x,x,x,x,x]\n");
    for n in 1..12 {
        let previous = n - 1;
        let many = vec![format!("*a{previous}"); 9].join(",");
        document.push_str(&format!("  a{n}: &a{n} [{many}]\n"));
    }
    document.push_str("paths: {}\n");
    let problems = load(&document, "", NONE).unwrap_err().to_string();
    assert!(problems.contains("use `$ref`"), "{problems}");
}

#[tokio::test]
async fn an_encoded_character_does_not_get_past_the_rules_of_a_route() {
    let document = r#"
openapi: 3.1.0
info: { title: Users, version: "1" }
x-marshalyard: { function: users }
paths:
  /users/@me:
    get: { operationId: me, x-marshalyard: { access: { authorizer: { function: check-session } } } }
  /users/{id}:
    get:
      operationId: user
      x-marshalyard: { access: public }
      parameters: [{ name: id, in: path, required: true }]
"#;
    let routes = "      open: { host: shop.example, path: /files/*, to: web, access: public }\n      \
                  own: { host: shop.example, path: '/files/a:b', to: web, access: { authorizer: { function: check-session } } }";
    let (_folder, rest) = write(document, "", routes);
    let gate = start_with("", &rest).await;
    for path in [
        "/users/@me",
        "/users/%40me",
        "/files/a:b",
        "/files/a%3Ab",
        "/files/a%3ab",
    ] {
        let got = ask(&gate, "GET", path, "authorization: no\r\n", "").await;
        assert_eq!(got.status, 401, "{path}");
    }
    // The function gets the path as it came.
    let got = ask(&gate, "GET", "/users/%40me", "authorization: yes\r\n", "").await;
    assert_eq!(got.status, 200);
    assert!(gate.calls.last().target.ends_with("/users/%40me"));
}

#[tokio::test]
async fn a_header_is_the_same_with_an_underscore() {
    let gate = gate().await;
    for headers in ["x_version: 3\r\n", "x-version: 1\r\nx_version: 3\r\n"] {
        let got = ask(&gate, "GET", "/catalog/items", headers, "").await;
        assert_eq!(got.status, 400, "{headers}");
    }
}

#[test]
fn paths_that_are_refused() {
    for (to, expected) in [
        ("/items/{id}/{id}:", "twice"),
        ("/items//new:", "not a path"),
        ("/items/../new:", "not a path"),
    ] {
        let document = CATALOG.replacen("/items/new:", to, 1);
        let problems = load(&document, "", NONE).err().unwrap_or_default();
        assert!(problems.contains(expected), "{to}: {problems}");
    }
}

/// YAML 1.2, which OpenAPI means, has no other words for true and false than these two.
#[tokio::test]
async fn words_such_as_n_and_yes_are_texts() {
    let document = r#"
openapi: 3.1.0
info: { title: Words, version: "1" }
paths:
  /a:
    get:
      operationId: a
      x-marshalyard: { function: web, access: public }
      parameters:
        - { name: n, in: query, required: true, schema: { enum: [yes, no, on, off, y] } }
        - { name: on, in: query, schema: { type: boolean, const: true } }
"#;
    let (_folder, rest) = write(document, "", NONE);
    let gate = start_with("", &rest).await;
    for (query, status) in [("n=yes", 200), ("n=off&on=true", 200), ("n=true", 400)] {
        let got = ask(&gate, "GET", &format!("/a?{query}"), "", "").await;
        assert_eq!(got.status, status, "{query}: {}", got.body);
    }
}

const ITEMS: &str = r##"
openapi: 3.1.0
info: { title: Items, version: "1" }
x-marshalyard: { function: items }
paths:
  /items:
    post:
      operationId: add
      x-marshalyard: { access: public }
      requestBody:
        required: true
        content:
          application/json: { schema: { $ref: "#/components/schemas/Item" } }
          application/merge-patch+json: { schema: { type: object } }
          text/plain: {}
components:
  schemas:
    Item:
      type: object
      required: [name, price]
      additionalProperties: false
      properties:
        name: { type: string, minLength: 1, maxLength: 20 }
        price: { type: integer, minimum: 0 }
        parts: { type: array, items: { $ref: "#/components/schemas/Item" } }
        labels: { type: object, additionalProperties: { type: string } }
"##;

async fn items(server: &str) -> Gate {
    let (_folder, rest) = write(ITEMS, "", NONE);
    start_with(server, &rest).await
}

async fn post(gate: &Gate, headers: &str, body: &str) -> Got {
    ask(gate, "POST", "/items", headers, body).await
}

const JSON: &str = "content-type: application/json\r\n";

#[tokio::test]
async fn a_body_that_fits_reaches_the_function_as_it_was_sent() {
    let gate = items("").await;
    let body = "{ \"price\": 1.0,\n  \"name\": \"b\\u00e4r\", \"parts\": [{\"name\": \"a\", \"price\": 0}] }";
    let got = post(&gate, JSON, body).await;
    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(gate.calls.last().body, body.as_bytes());

    // In parts, as a client may send it.
    let head = "POST /items HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\n";
    let request = format!(
        "{head}{JSON}transfer-encoding: chunked\r\n\r\n8\r\n{{\"name\":\r\ne\r\n\"a\",\"price\":2}}\r\n0\r\n\r\n"
    );
    assert_eq!(raw(&gate.address, &request).await.status, 200);
    assert_eq!(gate.calls.last().body, br#"{"name":"a","price":2}"#);
}

#[tokio::test]
async fn a_body_that_does_not_fit_is_refused_and_not_repeated() {
    let gate = items("").await;
    let deep = format!("{}{}", "[".repeat(80), "]".repeat(80));
    let cases = [
        (r#"{"name":"a","price":-1}"#, "body /price: "),
        (r#"{"name":"a","price":"S3CRET"}"#, "body /price: "),
        (r#"{"name":"a"}"#, "body: needs `price`"),
        (r#"{"name":"a","price":1,"S3CRET":1}"#, "body: "),
        (
            r#"{"name":"a","price":1,"labels":{"S3CRET":5}}"#,
            "body /labels/*: ",
        ),
        (
            r#"{"name":"a","price":1,"parts":[{"name":"a","price":1},{"name":""}]}"#,
            "body /parts/1",
        ),
        // Programs disagree on which of the two counts.
        (r#"{"name":"a","price":1,"price":-1}"#, "body: "),
        (r#"{"name":"a","price":1} {}"#, "body: "),
        ("{\"name\":", "body: "),
        ("S3CRET", "body: "),
        (deep.as_str(), "body: "),
    ];
    for (body, says) in cases {
        let got = post(&gate, JSON, body).await;
        assert_eq!(got.status, 400, "{body}");
        assert_eq!(got.header("gatehouse-refused"), Some("invalid"));
        assert!(got.body.starts_with(says), "{body}: {}", got.body);
        assert!(!got.body.contains("S3CRET"), "{}", got.body);
    }
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn which_schema_counts_goes_by_the_type() {
    let gate = items("").await;
    for (headers, body, status) in [
        ("content-type: application/merge-patch+json\r\n", "{}", 200),
        (
            "content-type: APPLICATION/JSON; charset=utf-8\r\n",
            "{}",
            400,
        ),
        ("content-type: text/plain\r\n", "not json", 200),
        (
            "content-type: application/json\r\ncontent-encoding: gzip\r\n",
            "x",
            415,
        ),
        (
            "content-type: application/json\r\ncontent-encoding: identity\r\n",
            "{\"name\":\"a\",\"price\":1}",
            200,
        ),
        ("", "{}", 415),
    ] {
        let got = post(&gate, headers, body).await;
        assert_eq!(got.status, status, "{headers}{body}: {}", got.body);
    }
    // A body in parts that has none is no body.
    let head = "POST /items HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\n";
    let request = format!("{head}{JSON}transfer-encoding: chunked\r\n\r\n0\r\n\r\n");
    let got = raw(&gate.address, &request).await;
    assert_eq!((got.status, got.body.as_str()), (400, "body: is missing"));
}

#[tokio::test]
async fn a_body_that_is_checked_has_a_largest_size() {
    let gate = items(", max_request_size: 1KiB").await;
    let long = format!(r#"{{"name":"{}","price":1}}"#, "a".repeat(2000));
    let got = post(&gate, JSON, &long).await;
    assert_eq!(got.status, 413);
    let head = "POST /items HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\n";
    let request = format!(
        "{head}{JSON}transfer-encoding: chunked\r\n\r\n7d0\r\n{}\r\n0\r\n\r\n",
        "a".repeat(2000)
    );
    assert_eq!(raw(&gate.address, &request).await.status, 413);
    assert!(gate.calls.all().is_empty());
}

#[tokio::test]
async fn an_api_may_publish_its_document() {
    let document = ITEMS.replace(
        "x-marshalyard: { function: items }",
        "x-marshalyard: { function: items, timeout: 9s }",
    );
    let (_folder, rest) = write(&document, ", path: /shop, publish: /openapi.json", NONE);
    let gate = start_with("", &rest).await;
    let got = ask(&gate, "GET", "/shop/openapi.json", "", "").await;
    assert_eq!(got.status, 200);
    assert!(
        got.head.contains("content-type: application/json"),
        "{}",
        got.head
    );
    let published: serde_json::Value = serde_json::from_str(&got.body).unwrap();
    assert_eq!(published["openapi"], "3.1.0");
    assert_eq!(
        published["components"]["schemas"]["Item"]["required"][0],
        "name"
    );
    // The names of functions are the tenant's own business.
    assert!(!got.body.contains("x-marshalyard"), "{}", got.body);
    assert_eq!(
        ask(&gate, "HEAD", "/shop/openapi.json", "", "")
            .await
            .status,
        200
    );
    assert_eq!(
        ask(&gate, "POST", "/shop/openapi.json", "", "")
            .await
            .status,
        405
    );
    assert_eq!(ask(&gate, "GET", "/openapi.json", "", "").await.status, 404);
    assert!(gate.calls.all().is_empty());
}

#[test]
fn where_a_document_is_published() {
    for (api, says) in [
        (", publish: openapi.json", "publish"),
        (", publish: '/a/*'", "publish"),
        (", publish: /items", "fits the same requests"),
    ] {
        let document = ITEMS.replace(
            "    post:",
            "    get: { operationId: list, x-marshalyard: { access: public } }\n    post:",
        );
        let problems = load(&document, api, NONE).err().unwrap_or_default();
        assert!(problems.contains(says), "{api}: {problems}");
    }
}

#[tokio::test]
async fn a_parameter_may_combine_schemas() {
    let document = ITEMS.replace(
        "      operationId: add\n",
        "      operationId: add\n      parameters: [{ name: limit, in: query, schema: { type: integer, allOf: [{ minimum: 1 }], not: { const: 7 } } }]\n",
    );
    let (_folder, rest) = write(&document, "", NONE);
    let gate = start_with("", &rest).await;
    for (limit, status) in [("3", 200), ("0", 400), ("7", 400)] {
        let path = format!("/items?limit={limit}");
        let got = ask(&gate, "POST", &path, JSON, r#"{"name":"a","price":1}"#).await;
        assert_eq!(got.status, status, "{limit}: {}", got.body);
    }
}

#[test]
fn the_schemas_of_a_document_have_a_largest_size() {
    // Small to write, and large to hold: each operation has its own copy.
    let values: Vec<String> = (0..2000).map(|n| n.to_string()).collect();
    let document = String::from("openapi: 3.1.0\ninfo: { title: Big, version: \"1\" }\nx-marshalyard: { function: big }\ncomponents:\n  schemas:\n");
    let mut paths = String::from("paths:\n");
    for n in 0..60 {
        paths += &format!("  /p{n}:\n    post:\n      operationId: o{n}\n      x-marshalyard: {{ access: public }}\n      requestBody: {{ content: {{ application/json: {{ schema: {{ $ref: \"#/components/schemas/Big\" }} }} }} }}\n");
    }
    let values = values.join(",");
    for big in [format!("enum: [{values}]"), format!("const: [{values}]")] {
        let document = format!("{document}    Big: {{ {big} }}\n{paths}");
        let problems = load(&document, "", NONE).err().unwrap_or_default();
        assert!(problems.contains("too large"), "{problems}");
    }
}

#[tokio::test]
async fn a_slow_upload_that_is_checked_keeps_nobody_away() {
    let gate = items(", max_concurrency: 2").await;
    // One is all that a tenant may have running.
    let mut slow = TcpStream::connect(&gate.address).await.unwrap();
    let head =
        format!("POST /items HTTP/1.1\r\nhost: shop.example\r\n{JSON}content-length: 20\r\n\r\n{{");
    slow.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let got = post(&gate, JSON, r#"{"name":"a","price":1}"#).await;
    assert_eq!(got.status, 200, "{}", got.body);
}
