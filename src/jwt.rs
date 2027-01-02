//! Users of an application, whose tokens come from a provider that a tenant named.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue};
use serde_json::Value;
use telegraph::issuer::{Claims, Issuer, Known, Times};
use telegraph::outside::{Fetcher, Origin};

use crate::config::{Access, Config};

/// Whom a route lets in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jwt {
    pub issuer: Issuer,
    pub audience: String,
    /// The token needs all of them.
    pub scopes: Vec<String>,
    /// Claims that the token needs, each with one of these values.
    pub require: BTreeMap<String, Vec<Value>>,
}

impl Jwt {
    /// What is missing in a token that is valid, if anything is.
    pub fn misses(&self, claims: &Claims) -> Option<String> {
        let has = |scope: &String| {
            // The second is how some providers write it.
            ["scope", "scp"].iter().any(|name| match claims.get(*name) {
                Some(Value::String(all)) => all.split(' ').any(|one| one == scope),
                Some(Value::Array(all)) => all.iter().any(|one| one == scope),
                _ => false,
            })
        };
        if let Some(scope) = self.scopes.iter().find(|scope| !has(scope)) {
            return Some(format!("without the scope `{scope}`"));
        }
        let holds = |(name, values): &(&String, &Vec<Value>)| match claims.get(*name) {
            Some(Value::Array(all)) => all.iter().any(|one| values.contains(one)),
            Some(one) => values.contains(one),
            None => false,
        };
        let missing = self.require.iter().find(|claim| !holds(claim));
        missing.map(|(name, _)| format!("without what the route requires in `{name}`"))
    }
}

/// The only token that is looked at.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut all = headers.get_all(AUTHORIZATION).iter();
    let (Some(one), None) = (all.next(), all.next()) else {
        return None;
    };
    let (scheme, token) = one.to_str().ok()?.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Whom the function is told that it is called by. `None` if it would read another name than the one in
/// the token.
pub fn user(claims: &Claims) -> Option<HeaderValue> {
    let user = claims.get("sub")?.as_str()?;
    // Spaces at the ends of a header get lost.
    let same = !user.is_empty() && user.trim() == user;
    same.then(|| HeaderValue::from_str(user).ok())?
}

/// The providers that routes name, each with its keys. Each tenant has its own, so that what one does
/// never makes another wait.
pub struct Issuers {
    fetcher: Arc<Fetcher>,
    all: Mutex<HashMap<(String, Issuer), Arc<Known>>>,
}

impl Issuers {
    /// What is in `internal` may be anywhere.
    pub fn new(internal: &[Origin]) -> io::Result<Self> {
        Ok(Self {
            fetcher: Arc::new(Fetcher::new(internal)?),
            all: Mutex::default(),
        })
    }

    /// Its keys are fetched once a token has to be checked.
    pub fn of(&self, tenant: &str, issuer: &Issuer) -> Arc<Known> {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        let new = || Known::new(issuer.clone(), self.fetcher.clone(), Times::default());
        all.entry((tenant.into(), issuer.clone()))
            .or_insert_with(new)
            .clone()
    }

    /// Forgets those that no route names.
    pub fn keep(&self, config: &Config) {
        let named = config
            .routes
            .iter()
            .filter_map(|route| match &route.access {
                Access::Jwt(jwt) => Some((&route.tenant, &jwt.issuer)),
                _ => None,
            });
        let named: HashSet<_> = named.collect();
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|(tenant, issuer), _| named.contains(&(tenant, issuer)));
    }
}
