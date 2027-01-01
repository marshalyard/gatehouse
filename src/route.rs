//! Which route a request is for.

use std::borrow::Cow;

use http::Method;

use crate::config::Route;

/// Whether someone else could take the path for another one than the routes are matched against. The function
/// gets the path as it is, and what stands between could undo a route's rules.
pub fn is_ambiguous(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    // An encoded slash, backslash or zero.
    let encoded = ["%2f", "%5c", "%00"];
    path.contains('\\')
        // Many frameworks take two slashes for one.
        || path.contains("//")
        || encoded.iter().any(|code| lower.contains(code))
        || lower.split('%').skip(1).any(encodes_what_needs_none)
        || path.split('/').any(|part| part == "." || part == "..")
}

/// A letter, a digit or one of `-._~` means the same encoded as not (RFC 3986), and is decoded by many. `%` is
/// not one of them, so what is encoded twice stays what it is.
fn encodes_what_needs_none(after_percent: &str) -> bool {
    let code = after_percent.get(..2);
    let code = code.and_then(|code| u8::from_str_radix(code, 16).ok());
    code.is_some_and(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
}

/// Whether a route may be written with this path.
pub fn is_plain(path: &str) -> bool {
    path.chars()
        .all(|c| c.is_ascii_graphic() && !"*?#{}".contains(c))
        && !is_ambiguous(path)
}

fn is_parameter(part: &str) -> bool {
    part.starts_with('{')
}

/// How close a route's path is. Compared part by part from the left, a fixed part is closer than a
/// parameter of an API, and that is closer than `/*`.
fn rank(route: &Route) -> Vec<u8> {
    let parts = route.path.split('/').skip(1);
    let parts = parts.map(|part| if is_parameter(part) { 2 } else { 3 });
    parts.chain([u8::from(!route.below)]).collect()
}

/// Whether both fit some request, and neither is closer.
pub fn clash(one: &Route, other: &Route) -> bool {
    let shape = |route: &Route| {
        let parts = route.path.split('/');
        let parts = parts.map(|part| if is_parameter(part) { "{}" } else { part });
        parts.collect::<Vec<_>>().join("/")
    };
    if one.host != other.host || shape(one) != shape(other) || one.below != other.below {
        return false;
    }
    // A route without methods gives way to one that names them, but not beside an operation.
    let of_api = one.operation.is_some() || other.operation.is_some();
    match (&one.methods, &other.methods) {
        (None, None) => true,
        (Some(one), Some(other)) => one.iter().any(|method| other.contains(method)),
        _ => of_api,
    }
}

#[derive(Debug)]
pub enum Missing {
    Route,
    /// The path has routes, and they allow only these.
    Method(Vec<Method>),
}

/// Whether `path` is `prefix` or below it.
fn is_within(path: &str, prefix: &str) -> bool {
    let rest = path.strip_prefix(prefix);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn fits(route: &Route, path: &str) -> bool {
    if route.operation.is_none() {
        let rest = path.strip_prefix(route.path.as_str());
        return rest.is_some_and(|rest| rest.is_empty() || route.below && rest.starts_with('/'));
    }
    let (mut own, mut asked) = (route.path.split('/'), path.split('/'));
    loop {
        match (own.next(), asked.next()) {
            (None, None) => return true,
            (Some(own), Some(asked)) if is_parameter(own) && !asked.is_empty() => {}
            (Some(own), Some(asked)) if own == asked && !is_parameter(own) => {}
            _ => return false,
        }
    }
}

/// The path as a function may well read it: with `%40` as `@` and the like. Routes are matched against this, or an
/// encoded character would slip past the route that is written for it. Letters and digits cannot be encoded here, as
/// such a path is refused before.
fn as_read(path: &str) -> Cow<'_, str> {
    if !path.contains('%') {
        return path.into();
    }
    let mut parts = path.split('%');
    let mut read = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let code = part.get(..2);
        let byte = code.and_then(|code| u8::from_str_radix(code, 16).ok());
        // Only what a route can be written with.
        let plain = byte.filter(|b| b.is_ascii_graphic() && !br"/\?#%{}*".contains(b));
        match plain {
            Some(byte) => {
                read.push(char::from(byte));
                read.push_str(&part[2..]);
            }
            None => {
                read.push('%');
                read.push_str(part);
            }
        }
    }
    read.into()
}

/// The closest route that fits, and then one that names the method.
pub fn find<'a>(
    routes: &'a [Route],
    host: &str,
    path: &str,
    method: &Method,
) -> Result<&'a Route, Missing> {
    let path = &*as_read(path);
    let on_host = || routes.iter().filter(|route| route.host == host);
    let mut of_path: Vec<&Route> = on_host().filter(|route| fits(route, path)).collect();
    if !of_path.iter().any(|route| route.operation.is_some()) {
        // What is below the path of an API is the API's: a route from above does not reach into it.
        let owned = on_host()
            .filter_map(|route| route.operation.as_ref())
            .map(|operation| operation.prefix.as_str())
            .filter(|prefix| !prefix.is_empty() && is_within(path, prefix))
            .map(str::len)
            .max();
        if let Some(length) = owned {
            of_path.retain(|route| route.path.len() >= length);
        }
    }
    // What the document says for a path is all that there is for it.
    let closest = of_path.iter().copied().max_by_key(|route| rank(route));
    if let Some(closest) = closest.filter(|route| route.operation.is_some()) {
        let closest = rank(closest);
        of_path.retain(|route| rank(route) == closest);
    }
    let best = of_path
        .iter()
        .copied()
        .filter(|route| route.methods.as_ref().is_none_or(|m| m.contains(method)))
        .max_by_key(|route| (rank(route), route.methods.is_some()));
    best.ok_or_else(|| {
        let mut allowed: Vec<Method> = Vec::new();
        for method in of_path
            .iter()
            .filter_map(|route| route.methods.as_ref())
            .flatten()
        {
            if !allowed.contains(method) {
                allowed.push(method.clone());
            }
        }
        if allowed.is_empty() {
            Missing::Route
        } else {
            Missing::Method(allowed)
        }
    })
}
