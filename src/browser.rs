//! What a browser is told about pages of other addresses (CORS).

use http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, VARY,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method};

use crate::config::Cors;

/// Whether pages of `origin` may read answers, and what to call them in the answer.
fn allowed(cors: &Cors, origin: &HeaderValue) -> Option<HeaderValue> {
    if cors.origins.iter().any(|one| one == "*") {
        return Some(HeaderValue::from_static("*"));
    }
    let text = origin.to_str().ok()?.to_ascii_lowercase();
    cors.origins.contains(&text).then(|| origin.clone())
}

/// Says about an answer of the route what gatehouse alone decides, so that there is one answer.
pub fn mark(cors: &Cors, origin: Option<&HeaderValue>, headers: &mut HeaderMap) {
    let said: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("access-control-"))
        .cloned()
        .collect();
    for name in said {
        headers.remove(name);
    }
    // A cache must not give one page's answer to another.
    headers.append(VARY, HeaderValue::from_static("origin"));
    let Some(origin) = origin.and_then(|origin| allowed(cors, origin)) else {
        return;
    };
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    if cors.credentials {
        let yes = HeaderValue::from_static("true");
        headers.insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, yes);
    }
}

/// The rest of the answer to a browser that asks before it sends `method`.
pub fn preflight(cors: &Cors, origin: &HeaderValue, method: &Method, headers: &mut HeaderMap) {
    if allowed(cors, origin).is_none() {
        return;
    }
    let mut add = |name, text: &str| {
        if let Ok(value) = HeaderValue::from_str(text) {
            headers.insert(name, value);
        }
    };
    add(ACCESS_CONTROL_ALLOW_METHODS, method.as_str());
    if !cors.headers.is_empty() {
        add(ACCESS_CONTROL_ALLOW_HEADERS, &cors.headers.join(", "));
    }
    if let Some(age) = cors.max_age {
        add(ACCESS_CONTROL_MAX_AGE, &age.as_secs().to_string());
    }
}
