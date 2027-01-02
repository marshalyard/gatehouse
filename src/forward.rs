//! What of a request reaches a function, and what of its answer reaches the client.

use std::net::IpAddr;

use http::header::CONNECTION;
use http::{HeaderMap, HeaderName};

use crate::config::Network;

/// About one connection, so they go no further.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-authenticate",
];

/// What a client may not send, besides `ce-*` and `x-forwarded-*`.
const NOT_FROM_CLIENTS: [&str; 16] = [
    "marshalyard-token",
    "roundhouse-token",
    "roundhouse-answer",
    "forwarded",
    "x-real-ip",
    "traceparent",
    "tracestate",
    "baggage",
    // Some programs take it for a setting: httpoxy.org.
    "proxy",
    // Each side of gatehouse sets its own.
    "content-length",
    "expect",
    // Some frameworks take the path or the method from these, past what the routes allowed.
    "x-original-url",
    "x-rewrite-url",
    "x-http-method",
    "x-http-method-override",
    "x-method-override",
];

/// Removes what is about the connection, and what it names.
fn remove_connection(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase().replace('_', "-"))
        .collect();
    remove(headers, |name| {
        HOP_BY_HOP.contains(&name) || named.iter().any(|named| named == name)
    });
}

/// `gone` gets each name with `-` in place of `_`, as many web frameworks cannot tell them apart.
pub fn remove(headers: &mut HeaderMap, gone: impl Fn(&str) -> bool) {
    let names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| gone(&name.as_str().replace('_', "-")))
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
}

/// Whether a client's header of this name, in lowercase, reaches a function.
pub fn passed_on(name: &str) -> bool {
    let name = name.replace('_', "-");
    !(name.starts_with("ce-")
        || name.starts_with("x-forwarded-")
        || NOT_FROM_CLIENTS.contains(&name.as_str())
        || HOP_BY_HOP.contains(&name.as_str()))
}

pub fn request(headers: &mut HeaderMap) {
    remove_connection(headers);
    remove(headers, |name| !passed_on(name));
}

pub fn answer(headers: &mut HeaderMap) {
    remove_connection(headers);
    remove(headers, |name| {
        ["marshalyard-", "gatehouse-", "roundhouse-", "ce-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    });
}

/// The address of the client, and whether the other end is a proxy whose word counts.
///
/// Each proxy adds the address that it saw at the end of `X-Forwarded-For`, so the right-most one that
/// is not a proxy of ours is the client. Anything left of it is what the client wrote.
pub fn client(peer: IpAddr, headers: &HeaderMap, behind: &[Network]) -> (IpAddr, bool) {
    let ours = |address: IpAddr| behind.iter().any(|network| network.contains(address));
    let mut client = peer.to_canonical();
    if !ours(client) {
        return (client, false);
    }
    let all: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|value| value.to_str().unwrap_or("?").split(','))
        .collect();
    for text in all.iter().rev() {
        let Ok(address) = text.trim().parse::<IpAddr>() else {
            break;
        };
        client = address.to_canonical();
        if !ours(client) {
            break;
        }
    }
    (client, true)
}
