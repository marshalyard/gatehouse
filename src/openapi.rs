//! An OpenAPI 3.1 document: its operations, and what is checked of a request for one.
//!
//! Everything in a document is used, only describes, or is refused when it is loaded. Nothing is
//! skipped in silence, as whoever writes a rule believes that it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use http::header::CONTENT_TYPE;
use http::request::Parts;
use http::{HeaderMap, HeaderName, Method, StatusCode};
use serde_json::{Map, Value};

use crate::schema::Schema;
use crate::{forward, route};

/// The largest document.
const LARGEST: usize = 512 << 10;
const MOST_OPERATIONS: usize = 500;

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
/// What `x-marshalyard` may say about operations.
const EXTENSION: [&str; 6] = [
    "function",
    "access",
    "timeout",
    "rate",
    "concurrency",
    "cors",
];

/// What is checked of a request for one operation.
#[derive(Debug)]
pub struct Operation {
    /// In front of the document's paths. The API owns all that is below it.
    pub prefix: String,
    parameters: Vec<Arc<Parameter>>,
    body: Option<RequestBody>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Path,
    Query,
    Header,
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Query => "query",
            Self::Header => "header",
        }
    }
}

#[derive(Debug)]
struct Parameter {
    name: String,
    place: Place,
    required: bool,
    /// Whether a list in the query is the name again and again, and not commas.
    explode: bool,
    schema: Option<Schema>,
}

#[derive(Debug)]
struct RequestBody {
    required: bool,
    /// In lowercase, such as `application/json` or `image/*`.
    types: Vec<String>,
}

/// An operation as the document has it, from which a route is made.
pub struct Found {
    /// Where it is in the document, for what is wrong with it.
    pub at: String,
    /// With the prefix in front.
    pub path: String,
    pub method: Method,
    pub id: String,
    /// `x-marshalyard` of the document and of the operation, together.
    pub extension: Map<String, Value>,
    /// Whether `security` promises a login.
    pub secured: bool,
    pub operation: Operation,
}

#[derive(Default)]
pub struct Document {
    pub operations: Vec<Found>,
    /// What is accepted and only describes.
    pub described: BTreeSet<String>,
    /// What is wrong, each with its place.
    pub problems: Vec<String>,
}

impl Document {
    pub fn read(text: &str, prefix: &str) -> Self {
        let mut all = Self::default();
        if text.len() > LARGEST {
            all.problems.push("is larger than 512 KiB".into());
            return all;
        }
        // OpenAPI means YAML 1.2: `n`, `no` and `on` are texts. Snippets would quote the file.
        let options = serde_saphyr::options! { with_snippet: false, strict_booleans: true };
        match serde_saphyr::from_str_with_options::<Value>(text, options) {
            Ok(document) => all.document(&document, prefix),
            Err(problem) => all.problems.push(problem.to_string()),
        }
        all
    }

    fn problem(&mut self, at: &str, what: impl std::fmt::Display) {
        self.problems.push(format!("{at}: {what}"));
    }

    /// The map at `at`, of whose keys `used` are read and `notes` only describe. Others are refused.
    fn map<'a>(
        &mut self,
        at: &str,
        value: &'a Value,
        used: &[&str],
        notes: &[&str],
    ) -> Option<&'a Map<String, Value>> {
        let Some(map) = value.as_object() else {
            self.problem(at, "must be a map");
            return None;
        };
        for key in map.keys() {
            let other = key.starts_with("x-") && key != "x-marshalyard";
            if notes.contains(&key.as_str()) || other {
                self.described.insert(key.clone());
            } else if !used.contains(&key.as_str()) {
                self.problem(at, format!("`{key}` is not supported"));
            }
        }
        Some(map)
    }

    fn document(&mut self, document: &Value, prefix: &str) {
        let version = document.get("openapi").and_then(Value::as_str);
        if !version.is_some_and(|version| version.starts_with("3.1.")) {
            let what = "must be 3.1.x; other versions, and `swagger` documents, are not read";
            self.problem("openapi", what);
            return;
        }
        let used = [
            "openapi",
            "paths",
            "components",
            "security",
            "x-marshalyard",
        ];
        let notes = ["info", "tags", "servers", "externalDocs"];
        let Some(root) = self.map("document", document, &used, &notes) else {
            return;
        };
        let components = root.get("components");
        if let Some(components) = components {
            let used = ["schemas", "parameters", "requestBodies", "securitySchemes"];
            let notes = ["responses", "headers", "examples", "links"];
            self.map("components", components, &used, &notes);
        }
        let shared = root.get("x-marshalyard");
        let shared = shared.and_then(|value| self.extension("x-marshalyard", value));
        let shared = shared.unwrap_or_default();
        if shared.contains_key("access") {
            let what = "is written for each operation, not for all";
            self.problem("x-marshalyard.access", what);
        }
        let Some(paths) = root.get("paths").and_then(Value::as_object) else {
            self.problem("paths", "is missing, or not a map");
            return;
        };
        let secured = root.get("security");
        let mut ids = BTreeSet::new();
        for (path, item) in paths {
            if path.starts_with("x-") {
                self.described.insert(path.clone());
                continue;
            }
            let at = format!("paths.{path}");
            let names = self.template(&at, path);
            let notes = ["summary", "description", "servers"];
            let mut used = METHODS.to_vec();
            used.push("parameters");
            let Some(item) = self.map(&at, item, &used, &notes) else {
                continue;
            };
            let common = self.parameters(&at, item.get("parameters"), components);
            let common: Vec<Arc<Parameter>> = common.into_iter().map(Arc::new).collect();
            for method in METHODS {
                let Some(operation) = item.get(method) else {
                    continue;
                };
                let at = format!("{at}.{method}");
                let used = [
                    "operationId",
                    "parameters",
                    "requestBody",
                    "security",
                    "x-marshalyard",
                ];
                let notes = [
                    "tags",
                    "summary",
                    "description",
                    "externalDocs",
                    "responses",
                    "deprecated",
                    "servers",
                ];
                let Some(operation) = self.map(&at, operation, &used, &notes) else {
                    continue;
                };
                let id = operation.get("operationId").and_then(Value::as_str);
                let id = id.unwrap_or_default().to_string();
                let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
                if id.is_empty() || !id.bytes().all(valid) {
                    let what = "is needed, of letters, digits, `-`, `_` and `.`";
                    self.problem(&format!("{at}.operationId"), what);
                } else if !ids.insert(id.clone()) {
                    self.problem(&format!("{at}.operationId"), "is used twice");
                }
                let mut extension = shared.clone();
                let own = operation.get("x-marshalyard");
                let at_own = format!("{at}.x-marshalyard");
                let own = own.and_then(|value| self.extension(&at_own, value));
                extension.extend(own.unwrap_or_default());

                // Its own parameters take the place of the path's.
                let mut parameters = BTreeMap::new();
                let own = self.parameters(&at, operation.get("parameters"), components);
                for parameter in own {
                    parameters.insert(
                        (parameter.place, parameter.name.clone()),
                        Arc::new(parameter),
                    );
                }
                for parameter in &common {
                    let key = (parameter.place, parameter.name.clone());
                    parameters.entry(key).or_insert_with(|| parameter.clone());
                }
                let parameters: Vec<Arc<Parameter>> = parameters.into_values().collect();
                let in_path = |p: &&Arc<Parameter>| p.place == Place::Path;
                for name in &names {
                    if !parameters.iter().filter(in_path).any(|p| p.name == *name) {
                        self.problem(&at, format!("the parameter `{name}` is not described"));
                    }
                }
                for parameter in parameters.iter().filter(in_path) {
                    if !names.contains(&parameter.name) {
                        let name = &parameter.name;
                        self.problem(&at, format!("the path has no `{{{name}}}`"));
                    }
                }
                let body = operation.get("requestBody");
                let body = body.and_then(|body| self.body(&at, body, components));
                let security = operation.get("security").or(secured);
                let secured = security.and_then(Value::as_array).is_some_and(|all| {
                    let open = |one: &Value| one.as_object().is_some_and(Map::is_empty);
                    !all.is_empty() && !all.iter().any(open)
                });
                let full = match (prefix, path.as_str()) {
                    ("", path) => path.to_string(),
                    (prefix, "/") => prefix.to_string(),
                    (prefix, path) => format!("{prefix}{path}"),
                };
                self.operations.push(Found {
                    at,
                    path: full,
                    method: method.to_ascii_uppercase().parse().unwrap_or(Method::TRACE),
                    id,
                    extension,
                    secured,
                    operation: Operation {
                        prefix: prefix.to_string(),
                        parameters,
                        body,
                    },
                });
                if self.operations.len() > MOST_OPERATIONS {
                    self.problem("paths", "has more than 500 operations");
                    return;
                }
            }
        }
    }

    fn extension(&mut self, at: &str, value: &Value) -> Option<Map<String, Value>> {
        let Some(map) = value.as_object() else {
            self.problem(at, "must be a map");
            return None;
        };
        for key in map.keys() {
            if !EXTENSION.contains(&key.as_str()) {
                self.problem(at, format!("`{key}` is not supported"));
            }
        }
        let mut map = map.clone();
        map.retain(|key, _| EXTENSION.contains(&key.as_str()));
        Some(map)
    }

    /// The names of the parameters of a path.
    fn template(&mut self, at: &str, path: &str) -> Vec<String> {
        let mut names = Vec::new();
        if !path.starts_with('/') {
            self.problem(at, "must start with /");
            return names;
        }
        for part in path.split('/').skip(1) {
            let name = part.strip_prefix('{').and_then(|p| p.strip_suffix('}'));
            match name {
                Some(name) if !name.is_empty() && !name.contains(['{', '}']) => {
                    names.push(name.to_string());
                }
                _ if part.contains(['{', '}']) => {
                    self.problem(at, "a parameter has to be a whole part, as in /items/{id}");
                }
                _ => {}
            }
        }
        let parts: Vec<&str> = path.split('/').skip(1).collect();
        let empty_inside = parts.iter().rev().skip(1).any(|part| part.is_empty());
        let odd = |part: &&str| !part.starts_with('{') && !route::is_plain(&format!("/{part}"));
        if empty_inside || parts.iter().any(odd) {
            self.problem(at, "is not a path that a request can have");
        }
        let mut seen = BTreeSet::new();
        if !names.iter().all(|name| seen.insert(name)) {
            self.problem(at, "names a parameter twice");
        }
        names
    }

    /// Follows a `$ref` to `components.<kind>`, if there is one.
    fn referred<'a>(
        &mut self,
        at: &str,
        value: &'a Value,
        kind: &str,
        components: Option<&'a Value>,
    ) -> Option<&'a Value> {
        let Some(reference) = value.get("$ref") else {
            return Some(value);
        };
        let prefix = format!("#/components/{kind}/");
        let name = reference.as_str().and_then(|r| r.strip_prefix(&prefix));
        let Some(name) = name else {
            self.problem(at, format!("`$ref` must begin with {prefix}"));
            return None;
        };
        let found = components.and_then(|all| all.get(kind)?.get(name));
        if found.is_none_or(|found| found.get("$ref").is_some()) {
            self.problem(
                at,
                format!("`$ref`: there is no `{name}` that is written out"),
            );
            return None;
        }
        found
    }

    fn parameters(
        &mut self,
        at: &str,
        value: Option<&Value>,
        components: Option<&Value>,
    ) -> Vec<Parameter> {
        let mut all = Vec::new();
        let Some(value) = value else {
            return all;
        };
        let Some(list) = value.as_array() else {
            self.problem(&format!("{at}.parameters"), "must be a list");
            return all;
        };
        for (index, value) in list.iter().enumerate() {
            let at = format!("{at}.parameters[{index}]");
            if let Some(parameter) = self.parameter(&at, value, components) {
                all.push(parameter);
            }
        }
        all
    }

    fn parameter(
        &mut self,
        at: &str,
        value: &Value,
        components: Option<&Value>,
    ) -> Option<Parameter> {
        let value = self.referred(at, value, "parameters", components)?;
        let used = ["name", "in", "required", "schema", "style", "explode"];
        let notes = ["description", "deprecated", "example", "examples"];
        let map = self.map(at, value, &used, &notes)?;
        let text = |key: &str| map.get(key).and_then(Value::as_str);
        let (Some(name), Some(place)) = (text("name"), text("in")) else {
            self.problem(at, "needs `name` and `in`");
            return None;
        };
        let (place, style) = match place {
            "path" => (Place::Path, "simple"),
            "query" => (Place::Query, "form"),
            "header" => (Place::Header, "simple"),
            other => {
                self.problem(at, format!("a parameter in `{other}` is not supported"));
                return None;
            }
        };
        if let Some(other) = map.get("style").filter(|s| s.as_str() != Some(style)) {
            self.problem(at, format!("the style {other} is not supported"));
        }
        let mut name = name.to_string();
        if place == Place::Header {
            name.make_ascii_lowercase();
            // The standard says to ignore these.
            if ["accept", "content-type", "authorization"].contains(&name.as_str()) {
                self.described.insert(format!("header {name}"));
                return None;
            }
            if HeaderName::from_bytes(name.as_bytes()).is_err() {
                self.problem(at, format!("`{name}` is not the name of a header"));
            } else if !forward::passed_on(&name) {
                self.problem(at, format!("`{name}` is not passed on to a function"));
            }
        }
        let flag = |key: &str| map.get(key).and_then(Value::as_bool);
        let required = flag("required").unwrap_or(false);
        if place == Place::Path && !required {
            self.problem(at, "a parameter in the path has to be `required: true`");
        }
        let schema = map.get("schema").and_then(|schema| {
            let read = Schema::read(schema, components);
            read.map_err(|problem| self.problem(&format!("{at}.schema"), problem))
                .ok()
        });
        Some(Parameter {
            name,
            place,
            required,
            explode: flag("explode").unwrap_or(place == Place::Query),
            schema,
        })
    }

    fn body(&mut self, at: &str, value: &Value, components: Option<&Value>) -> Option<RequestBody> {
        let at = format!("{at}.requestBody");
        let value = self.referred(&at, value, "requestBodies", components)?;
        let map = self.map(&at, value, &["content", "required"], &["description"])?;
        let Some(content) = map.get("content").and_then(Value::as_object) else {
            self.problem(&at, "needs `content`");
            return None;
        };
        let mut types = Vec::new();
        for (kind, media) in content {
            let at = format!("{at}.content.{kind}");
            if media.get("schema").is_some() {
                self.problem(&at, "a body with a `schema` cannot be checked yet");
            }
            self.map(&at, media, &["schema"], &["example", "examples"]);
            types.push(kind.to_ascii_lowercase());
        }
        let required = map.get("required").and_then(Value::as_bool);
        Some(RequestBody {
            required: required.unwrap_or(false),
            types,
        })
    }
}

/// Why a request does not fit: the status, the word for `Gatehouse-Refused`, and one line of text,
/// which never repeats a value.
pub type Misfit = (StatusCode, &'static str, String);

/// `%41` as `A`, once. `None` if it is not that, or not UTF-8.
fn decode(text: &str, plus_is_space: bool) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let digit = |b: u8| char::from(b).to_digit(16);
                let high = digit(bytes.next()?)?;
                let low = digit(bytes.next()?)?;
                out.push(u8::try_from(high * 16 + low).ok()?);
            }
            b'+' if plus_is_space => out.push(b' '),
            other => out.push(other),
        }
    }
    String::from_utf8(out).ok()
}

impl Operation {
    /// Whether the request is what the document says. `template` is the path of its route.
    pub fn check(&self, template: &str, head: &Parts, has_body: bool) -> Result<(), Misfit> {
        let bad = |text: String| (StatusCode::BAD_REQUEST, "invalid", text);
        // As the function will get them.
        let mut headers = head.headers.clone();
        forward::request(&mut headers);
        let query = head.uri.query().unwrap_or_default();
        let pairs = query.split('&').filter(|pair| !pair.is_empty());
        let pairs: Option<Vec<(String, &str)>> = pairs
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                Some((decode(name, true)?, value))
            })
            .collect();
        let pairs = pairs.ok_or_else(|| bad("query: a name cannot be read".into()))?;

        for parameter in &self.parameters {
            let of = format!("{} {}", parameter.place.name(), parameter.name);
            let wrong = |what: &str| bad(format!("{of}: {what}"));
            let texts = match parameter.place {
                Place::Path => path_value(parameter, template, head.uri.path()),
                Place::Query => query_values(parameter, &pairs),
                Place::Header => header_values(parameter, &headers),
            };
            let texts = texts.ok_or_else(|| wrong("cannot be read"))?;
            if texts.is_empty() {
                match parameter.required {
                    true => return Err(wrong("is missing")),
                    false => continue,
                }
            }
            if let Some(schema) = &parameter.schema {
                schema.check(&texts).map_err(|what| wrong(&what))?;
            }
        }
        self.check_body(&headers, has_body)
    }

    fn check_body(&self, headers: &HeaderMap, has_body: bool) -> Result<(), Misfit> {
        let Some(body) = &self.body else {
            return Ok(());
        };
        if !has_body {
            return match body.required {
                true => Err((
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    "body: is missing".into(),
                )),
                false => Ok(()),
            };
        }
        let mut all = headers.get_all(CONTENT_TYPE).iter();
        let one = match (all.next(), all.next()) {
            (Some(one), None) => one.to_str().ok(),
            _ => None,
        };
        let kind = one.and_then(|text| text.split(';').next());
        let kind = kind.unwrap_or_default().trim().to_ascii_lowercase();
        let main = kind.split_once('/').map(|(main, _)| format!("{main}/*"));
        let listed = |one: &String| {
            *one == kind || Some(one) == main.as_ref() || (one == "*/*" && main.is_some())
        };
        if main.is_some() && body.types.iter().any(listed) {
            return Ok(());
        }
        let status = StatusCode::UNSUPPORTED_MEDIA_TYPE;
        let text = "body: this type is not taken".into();
        Err((status, "media-type", text))
    }
}

/// A list without `explode` is separated by commas, which are split before it is decoded.
fn split(text: &str, parameter: &Parameter, plus_is_space: bool) -> Option<Vec<String>> {
    let many = matches!(parameter.schema, Some(Schema::Many { .. }));
    match many {
        true => text
            .split(',')
            .map(|part| decode(part, plus_is_space))
            .collect(),
        false => decode(text, plus_is_space).map(|one| vec![one]),
    }
}

fn path_value(parameter: &Parameter, template: &str, path: &str) -> Option<Vec<String>> {
    let name = format!("{{{}}}", parameter.name);
    let mut parts = template.split('/').zip(path.split('/'));
    match parts.find(|(part, _)| *part == name) {
        Some((_, value)) => split(value, parameter, false),
        None => Some(Vec::new()),
    }
}

fn query_values(parameter: &Parameter, pairs: &[(String, &str)]) -> Option<Vec<String>> {
    let named: Vec<&str> = pairs
        .iter()
        .filter(|(name, _)| *name == parameter.name)
        .map(|(_, value)| *value)
        .collect();
    let many = matches!(parameter.schema, Some(Schema::Many { .. }));
    match named[..] {
        [one] if many && !parameter.explode => split(one, parameter, true),
        // Programs disagree on which one counts. Too many, as the schema will say.
        _ if many && !parameter.explode && named.len() > 1 => None,
        _ => named.iter().map(|value| decode(value, true)).collect(),
    }
}

/// Many web frameworks cannot tell `x_version` from `x-version`, so both count.
fn header_values(parameter: &Parameter, headers: &HeaderMap) -> Option<Vec<String>> {
    let name = parameter.name.replace('_', "-");
    let mut all = Vec::new();
    let same = headers
        .iter()
        .filter(|(header, _)| header.as_str().replace('_', "-") == name);
    for (_, value) in same {
        let text = value.to_str().ok()?;
        match parameter.schema {
            Some(Schema::Many { .. }) => {
                all.extend(text.split(',').map(|part| part.trim().to_string()));
            }
            _ => all.push(text.to_string()),
        }
    }
    Some(all)
}
