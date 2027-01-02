//! What of a request goes to pointsman, for a route that answers at once and delivers later.
//!
//! pointsman stores it, and what subscribes gets it. Nothing of the client's is copied as it is: the
//! headers are built anew from what the route names.

use std::fmt::Write;

use http::header::CONTENT_TYPE;
use http::request::Parts;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use crate::config::{Event, Route};
use crate::openapi::Misfit;

const KEY: HeaderName = HeaderName::from_static("idempotency-key");
/// The longest that a client may choose as the ID of its event.
const LONGEST_ID: usize = 255;

/// What the client says about its event.
#[derive(Debug)]
pub struct Said {
    /// The ID that it chose, so that a function can notice a repeated request.
    pub id: Option<String>,
    pub headers: HeaderMap,
}

/// Reads it, or says why the request cannot become an event.
pub fn read(event: &Event, route: &Route, head: &Parts) -> Result<Said, Misfit> {
    let mut headers = HeaderMap::new();
    if let Some(kind) = one(&head.headers, &CONTENT_TYPE)? {
        let text = kind.to_str().map_err(|_| unreadable(&CONTENT_TYPE))?;
        // pointsman reads type, source and all else from such a body, so a stranger could write them.
        let text = text.trim().to_ascii_lowercase();
        if text.starts_with("application/cloudevents") {
            let text = "send the data alone, not as a CloudEvent";
            let status = StatusCode::UNSUPPORTED_MEDIA_TYPE;
            return Err((status, "media-type", text.into()));
        }
        headers.insert(CONTENT_TYPE, kind.clone());
    }
    for (name, attribute) in &event.keep_headers {
        if let Some(value) = one(&head.headers, name)? {
            let value = encoded(value.as_bytes()).ok_or_else(|| unreadable(name))?;
            headers.insert(attribute.clone(), value);
        }
    }
    // By its parts, as the client may have written the route's own in another way, such as `%40` for `@`.
    let parts = head.uri.path().split('/');
    let below: Vec<&str> = parts.skip(route.path.split('/').count()).collect();
    let below = below.join("/");
    if let Some(subject) = encoded(below.as_bytes()).filter(|_| !below.is_empty()) {
        headers.insert("ce-subject", subject);
    }
    let id = match one(&head.headers, &KEY)? {
        Some(key) if key.len() > LONGEST_ID => {
            return Err(bad(format!("`{KEY}` is longer than {LONGEST_ID} bytes")));
        }
        Some(key) => {
            let id = std::str::from_utf8(key.as_bytes()).map_err(|_| unreadable(&KEY))?;
            Some(id.to_string())
        }
        None => None,
    };
    Ok(Said { id, headers })
}

/// Encodes what is the client's or a function's, as pointsman decodes each attribute.
pub fn encode(headers: &mut HeaderMap, names: &[&'static str]) {
    for name in names {
        let Some(value) = headers.remove(*name) else {
            continue;
        };
        if let Some(value) = encoded(value.as_bytes()) {
            headers.insert(*name, value);
        }
    }
}

/// As CloudEvents writes an attribute into a header: what is not printable ASCII, and space, `"` and `%`,
/// as `%` and two digits.
pub fn encoded(value: &[u8]) -> Option<HeaderValue> {
    std::str::from_utf8(value).ok()?;
    let mut text = String::with_capacity(value.len());
    for byte in value {
        match byte {
            b'"' | b'%' => write!(text, "%{byte:02X}").ok()?,
            0x21..=0x7e => text.push(char::from(*byte)),
            _ => write!(text, "%{byte:02X}").ok()?,
        }
    }
    HeaderValue::from_str(&text).ok()
}

/// The value of a header that may be there once. An empty one is none.
fn one<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a HeaderValue>, Misfit> {
    let mut all = headers.get_all(name).iter();
    let first = all.next();
    match all.next() {
        Some(_) => Err(bad(format!("`{name}` is there twice"))),
        None => Ok(first.filter(|value| !value.is_empty())),
    }
}

fn bad(text: String) -> Misfit {
    (StatusCode::BAD_REQUEST, "invalid", text)
}

fn unreadable(name: &HeaderName) -> Misfit {
    bad(format!("`{name}` is not UTF-8 text"))
}
