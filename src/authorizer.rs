//! What a function that decides who may call has answered.

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

const USER: HeaderName = HeaderName::from_static("gatehouse-user");
const CONTEXT: HeaderName = HeaderName::from_static("gatehouse-context");

/// The most that an authorizer may pass on.
const MOST: usize = 4096;

#[derive(Debug, Clone)]
pub enum Verdict {
    /// The request goes on, with what the function is told about its caller.
    Allowed {
        user: Option<HeaderValue>,
        context: Option<HeaderValue>,
    },
    /// With 401 or 403.
    Refused(u16),
}

/// Reads an answer. Whatever is not a clear yes or no says why it is neither.
pub fn verdict(status: StatusCode, headers: &HeaderMap) -> Result<Verdict, String> {
    match status.as_u16() {
        200..=299 => {}
        401 | 403 => return Ok(Verdict::Refused(status.as_u16())),
        other => return Err(format!("it answered {other}")),
    }
    let one = |name: HeaderName| {
        let mut all = headers.get_all(&name).iter();
        let first = all.next().cloned();
        match all.next() {
            None => Ok(first),
            Some(_) => Err(format!("it answered with two of `{name}`")),
        }
    };
    let (user, context) = (one(USER)?, one(CONTEXT)?);
    let length = |value: &Option<HeaderValue>| value.as_ref().map_or(0, HeaderValue::len);
    if length(&user) + length(&context) > MOST {
        return Err("it passed on more than 4 KiB".into());
    }
    Ok(Verdict::Allowed { user, context })
}
