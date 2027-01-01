//! Which route a request is for.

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

/// Whether both fit some request, and neither is closer.
pub fn clash(one: &Route, other: &Route) -> bool {
    let same = one.host == other.host && one.path == other.path && one.below == other.below;
    same && match (&one.methods, &other.methods) {
        (None, None) => true,
        (Some(one), Some(other)) => one.iter().any(|method| other.contains(method)),
        _ => false,
    }
}

#[derive(Debug)]
pub enum Missing {
    Route,
    /// The path has routes, and they allow only these.
    Method(Vec<Method>),
}

/// The route whose path is the longest that fits, and then one that names the method.
pub fn find<'a>(
    routes: &'a [Route],
    host: &str,
    path: &str,
    method: &Method,
) -> Result<&'a Route, Missing> {
    let fits = |route: &&Route| {
        let rest = match path.strip_prefix(route.path.as_str()) {
            Some(rest) => rest,
            None => return false,
        };
        route.host == host && (rest.is_empty() || route.below && rest.starts_with('/'))
    };
    let of_path = routes.iter().filter(fits);
    let best = of_path
        .clone()
        .filter(|route| route.methods.as_ref().is_none_or(|m| m.contains(method)))
        .max_by_key(|route| (route.path.len(), !route.below, route.methods.is_some()));
    best.ok_or_else(|| {
        let mut allowed: Vec<Method> = Vec::new();
        for method in of_path.filter_map(|route| route.methods.as_ref()).flatten() {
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
