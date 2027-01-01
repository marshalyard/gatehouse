//! Whether a JSON value is what a schema says: the part of JSON Schema 2020-12 that gatehouse knows.
//!
//! A keyword that is not known is refused when the schema is loaded, so that no rule is taken for one
//! that holds. What a request costs has a limit.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

use regex::Regex;
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::pattern;

/// The most that is done to check one value, as `anyOf` inside `anyOf` can multiply.
const STEPS: u32 = 1_000_000;
/// Of schemas inside one another, so that no stack runs out.
const DEEP: u32 = 256;

/// Keywords that only describe, or hold what `$ref` points at. `format` checks nothing.
pub const NOTES: [&str; 17] = [
    "title",
    "description",
    "default",
    "example",
    "examples",
    "format",
    "deprecated",
    "readOnly",
    "writeOnly",
    "contentEncoding",
    "contentMediaType",
    "contentSchema",
    "discriminator",
    "xml",
    "externalDocs",
    "$comment",
    "$defs",
];
const DIALECTS: [&str; 2] = [
    "https://json-schema.org/draft/2020-12/schema",
    "https://spec.openapis.org/oas/3.1/dialect/base",
];
const TYPES: [&str; 7] = [
    "null", "boolean", "integer", "number", "string", "array", "object",
];

#[derive(Debug, Default)]
struct Node {
    /// The schema `false`, which nothing fits.
    never: bool,
    types: Vec<&'static str>,
    /// What `enum` and `const` allow.
    listed: Option<Vec<Value>>,
    /// How much `listed` is.
    listed_size: usize,
    minimum: Option<Number>,
    above: Option<Number>,
    maximum: Option<Number>,
    below: Option<Number>,
    multiple_of: Option<Number>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    pattern: Option<Regex>,
    prefix_items: Vec<usize>,
    items: Option<usize>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    unique: bool,
    properties: BTreeMap<String, usize>,
    required: Vec<String>,
    additional: Option<usize>,
    min_properties: Option<u64>,
    max_properties: Option<u64>,
    all_of: Vec<usize>,
    any_of: Vec<usize>,
    one_of: Vec<usize>,
    not: Option<usize>,
    reference: Option<usize>,
}

impl Node {
    /// The schemas that the same value has to be checked against.
    fn beside(&self) -> impl Iterator<Item = usize> + '_ {
        let lists = self.all_of.iter().chain(&self.any_of).chain(&self.one_of);
        lists.copied().chain(self.not).chain(self.reference)
    }
}

#[derive(Debug)]
pub struct Checker {
    nodes: Vec<Node>,
}

/// Why a value does not fit.
#[derive(Debug)]
pub enum Wrong {
    /// Where in it, from the inside out, and what. Never the value itself, and no name that the sender
    /// made up.
    No { at: Vec<String>, what: String },
    /// It was not found out within the limit.
    TooMuch,
}

impl Wrong {
    fn no(what: impl Into<String>) -> Self {
        Self::No {
            at: Vec::new(),
            what: what.into(),
        }
    }

    fn within(mut self, part: impl Into<String>) -> Self {
        if let Self::No { at, .. } = &mut self {
            at.push(part.into());
        }
        self
    }

    /// Such as ` /price: must be at least 0`, to put after what it is about.
    pub fn line(&self) -> String {
        match self {
            Self::TooMuch => ": takes too long to check".into(),
            Self::No { at, what } => {
                let path: String = at.iter().rev().map(|part| format!("/{part}")).collect();
                let space = if path.is_empty() { "" } else { " " };
                format!("{space}{path}: {what}")
            }
        }
    }
}

struct Loader<'a> {
    /// What `$ref` points into.
    root: &'a Value,
    nodes: Vec<Node>,
    /// The schemas that are read, by where they are, so that one that refers to itself ends.
    read: HashMap<*const Value, usize>,
}

impl Checker {
    /// `schema` may refer to what is in `root`.
    pub fn new(root: &Value, schema: &Value) -> Result<Self, String> {
        let mut loader = Loader {
            root,
            nodes: Vec::new(),
            read: HashMap::new(),
        };
        loader.node(schema, 0)?;
        let checker = Self {
            nodes: loader.nodes,
        };
        checker.no_circle()?;
        Ok(checker)
    }

    /// A schema that refers to itself for the same value would never end.
    fn no_circle(&self) -> Result<(), String> {
        // 0: not seen, 1: on the way here, 2: done.
        let mut state = vec![0u8; self.nodes.len()];
        for start in 0..self.nodes.len() {
            let mut stack = vec![(start, false)];
            while let Some((node, done)) = stack.pop() {
                if done {
                    state[node] = 2;
                    continue;
                }
                match state[node] {
                    1 => return Err("`$ref` leads in a circle".into()),
                    2 => continue,
                    _ => state[node] = 1,
                }
                stack.push((node, true));
                stack.extend(self.nodes[node].beside().map(|next| (next, false)));
            }
        }
        Ok(())
    }

    /// About how much memory it holds, in schemas and listed values.
    pub fn weight(&self) -> usize {
        let of = |node: &Node| {
            let listed = node.listed_size;
            let names = node.properties.len() + node.required.len();
            // A compiled pattern is far larger than a schema.
            1 + listed + names + 100 * usize::from(node.pattern.is_some())
        };
        self.nodes.iter().map(of).sum()
    }

    pub fn check(&self, value: &Value) -> Result<(), Wrong> {
        let mut steps = STEPS;
        self.apply(0, value, &mut steps, 0)
    }

    fn apply(&self, node: usize, value: &Value, steps: &mut u32, deep: u32) -> Result<(), Wrong> {
        spend(steps, 1)?;
        if deep > DEEP {
            return Err(Wrong::TooMuch);
        }
        let node = &self.nodes[node];
        if node.never {
            return Err(Wrong::no("is not allowed"));
        }
        if !node.types.is_empty() && !node.types.iter().any(|kind| is(value, kind)) {
            let all = node.types.join(" or ");
            return Err(Wrong::no(format!("must be of the type {all}")));
        }
        if let Some(listed) = &node.listed {
            spend(steps, node.listed_size)?;
            if !listed.iter().any(|one| equal(one, value)) {
                return Err(Wrong::no("must be one of the listed values"));
            }
        }
        match value {
            Value::Number(number) => node.number(number)?,
            Value::String(text) => node.string(text, steps)?,
            Value::Array(items) => self.array(node, items, steps, deep)?,
            Value::Object(map) => self.object(node, map, steps, deep)?,
            Value::Null | Value::Bool(_) => {}
        }
        let mut try_one = |one: usize| match self.apply(one, value, steps, deep + 1) {
            Ok(()) => Ok(true),
            Err(Wrong::No { .. }) => Ok(false),
            Err(too_much) => Err(too_much),
        };
        if !node.any_of.is_empty() {
            let mut fits = false;
            for one in &node.any_of {
                if try_one(*one)? {
                    fits = true;
                    break;
                }
            }
            if !fits {
                return Err(Wrong::no("fits none of `anyOf`"));
            }
        }
        if !node.one_of.is_empty() {
            let mut fits = 0;
            for one in &node.one_of {
                fits += u32::from(try_one(*one)?);
            }
            if fits != 1 {
                return Err(Wrong::no("has to fit exactly one of `oneOf`"));
            }
        }
        if let Some(not) = node.not {
            if try_one(not)? {
                return Err(Wrong::no("fits what `not` forbids"));
            }
        }
        for one in node.all_of.iter().copied().chain(node.reference) {
            self.apply(one, value, steps, deep + 1)?;
        }
        Ok(())
    }

    fn array(&self, node: &Node, items: &[Value], steps: &mut u32, deep: u32) -> Result<(), Wrong> {
        let count = items.len() as u64;
        if node.min_items.is_some_and(|least| count < least) {
            return Err(Wrong::no("has too few items"));
        }
        if node.max_items.is_some_and(|most| count > most) {
            return Err(Wrong::no("has too many items"));
        }
        // Only the items that a schema is for, as each is a step.
        let checked = match node.items {
            Some(_) => items.len(),
            None => node.prefix_items.len(),
        };
        for (index, item) in items.iter().enumerate().take(checked) {
            let schema = node.prefix_items.get(index).copied().or(node.items);
            if let Some(schema) = schema {
                let checked = self.apply(schema, item, steps, deep + 1);
                checked.map_err(|wrong| wrong.within(index.to_string()))?;
            }
        }
        if node.unique {
            let mut seen = HashSet::new();
            for item in items {
                let mut text = String::new();
                canonical(item, &mut text);
                spend(steps, 1 + text.len() / 64)?;
                if !seen.insert(text) {
                    return Err(Wrong::no("has an item twice"));
                }
            }
        }
        Ok(())
    }

    fn object(
        &self,
        node: &Node,
        map: &Map<String, Value>,
        steps: &mut u32,
        deep: u32,
    ) -> Result<(), Wrong> {
        let count = map.len() as u64;
        if node.min_properties.is_some_and(|least| count < least) {
            return Err(Wrong::no("has too few properties"));
        }
        if node.max_properties.is_some_and(|most| count > most) {
            return Err(Wrong::no("has too many properties"));
        }
        spend(steps, node.required.len())?;
        if let Some(name) = node.required.iter().find(|name| !map.contains_key(*name)) {
            return Err(Wrong::no(format!("needs `{name}`")));
        }
        for (name, value) in map {
            spend(steps, 1)?;
            if let Some(schema) = node.properties.get(name) {
                let checked = self.apply(*schema, value, steps, deep + 1);
                checked
                    .map_err(|wrong| wrong.within(name.replace('~', "~0").replace('/', "~1")))?;
            } else if let Some(schema) = node.additional {
                if self.nodes[schema].never {
                    return Err(Wrong::no("has a property that is not allowed"));
                }
                let checked = self.apply(schema, value, steps, deep + 1);
                // The name is the sender's.
                checked.map_err(|wrong| wrong.within("*"))?;
            }
        }
        Ok(())
    }
}

impl Node {
    fn number(&self, number: &Number) -> Result<(), Wrong> {
        type Bound<'a> = (&'a Option<Number>, fn(Ordering) -> bool, &'a str);
        let bounds: [Bound; 4] = [
            (&self.minimum, Ordering::is_lt, "at least"),
            (&self.above, Ordering::is_le, "above"),
            (&self.maximum, Ordering::is_gt, "at most"),
            (&self.below, Ordering::is_ge, "below"),
        ];
        for (bound, wrong, words) in bounds {
            if let Some(bound) = bound.as_ref().filter(|b| wrong(compare(number, b))) {
                return Err(Wrong::no(format!("must be {words} {bound}")));
            }
        }
        if let Some(of) = &self.multiple_of {
            if !is_multiple(number, of) {
                return Err(Wrong::no(format!("must be a multiple of {of}")));
            }
        }
        Ok(())
    }

    fn string(&self, text: &str, steps: &mut u32) -> Result<(), Wrong> {
        if self.min_length.is_some() || self.max_length.is_some() || self.pattern.is_some() {
            spend(steps, text.len() / 64)?;
        }
        if self.min_length.is_some() || self.max_length.is_some() {
            let length = text.chars().count() as u64;
            if self.min_length.is_some_and(|least| length < least) {
                return Err(Wrong::no("is too short"));
            }
            if self.max_length.is_some_and(|most| length > most) {
                return Err(Wrong::no("is too long"));
            }
        }
        if self.pattern.as_ref().is_some_and(|p| !p.is_match(text)) {
            return Err(Wrong::no("does not fit the pattern"));
        }
        Ok(())
    }
}

/// The deepest that a body is read.
const NESTED: u32 = 64;
const TWICE: &str = "has a name twice in an object";
const TOO_DEEP: &str = "is nested more than 64 deep";

/// JSON that every program reads the same way. The reason never repeats any of it.
pub fn parse(text: &[u8]) -> Result<Value, &'static str> {
    let mut input = serde_json::Deserializer::from_slice(text);
    let value = Strict(0).deserialize(&mut input);
    let value = value.and_then(|value| input.end().map(|()| value));
    value.map_err(|problem| {
        let problem = problem.to_string();
        let own = [TWICE, TOO_DEEP].into_iter();
        let own = own.into_iter().find(|own| problem.starts_with(own));
        own.unwrap_or("is not JSON")
    })
}

/// A value at this depth.
#[derive(Clone, Copy)]
struct Strict(u32);

impl<'de> DeserializeSeed<'de> for Strict {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Value, D::Error> {
        input.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Strict {
    type Value = Value;

    fn expecting(&self, into: &mut std::fmt::Formatter) -> std::fmt::Result {
        into.write_str("JSON")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Value, A::Error> {
        if self.0 >= NESTED {
            return Err(Error::custom(TOO_DEEP));
        }
        let mut all = Vec::new();
        while let Some(one) = list.next_element_seed(Strict(self.0 + 1))? {
            all.push(one);
        }
        Ok(all.into())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        if self.0 >= NESTED {
            return Err(Error::custom(TOO_DEEP));
        }
        let mut all = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            let value = map.next_value_seed(Strict(self.0 + 1))?;
            if all.insert(name, value).is_some() {
                return Err(Error::custom(TWICE));
            }
        }
        Ok(all.into())
    }
}

fn spend(steps: &mut u32, cost: usize) -> Result<(), Wrong> {
    let cost = u32::try_from(cost).unwrap_or(u32::MAX);
    *steps = steps.checked_sub(cost).ok_or(Wrong::TooMuch)?;
    Ok(())
}

/// In values, and in 64 bytes of text.
fn size(value: &Value) -> usize {
    1 + match value {
        Value::String(text) => text.len() / 64,
        Value::Array(items) => items.iter().map(size).sum(),
        Value::Object(map) => map.iter().map(|(name, v)| name.len() / 64 + size(v)).sum(),
        _ => 0,
    }
}

fn is(value: &Value, kind: &str) -> bool {
    match value {
        Value::Null => kind == "null",
        Value::Bool(_) => kind == "boolean",
        Value::String(_) => kind == "string",
        Value::Array(_) => kind == "array",
        Value::Object(_) => kind == "object",
        // 1.0 is an integer too.
        Value::Number(number) => {
            let whole = || !number.is_f64() || number.as_f64().is_some_and(|n| n.fract() == 0.0);
            kind == "number" || kind == "integer" && whole()
        }
    }
}

fn integer(number: &Number) -> Option<i128> {
    let signed = number.as_i64().map(i128::from);
    signed.or_else(|| number.as_u64().map(i128::from))
}

/// Whole numbers exactly, others as floating point.
pub fn compare(one: &Number, other: &Number) -> Ordering {
    match (integer(one), integer(other)) {
        (Some(one), Some(other)) => one.cmp(&other),
        _ => {
            let float = |n: &Number| n.as_f64().unwrap_or(f64::NAN);
            let order = float(one).partial_cmp(&float(other));
            order.unwrap_or(Ordering::Less)
        }
    }
}

fn is_multiple(number: &Number, of: &Number) -> bool {
    if let (Some(number), Some(of)) = (integer(number), integer(of)) {
        return number % of == 0;
    }
    let float = |n: &Number| n.as_f64().unwrap_or(f64::NAN);
    let times = float(number) / float(of);
    // 12.34 / 0.01 is not quite 1234. Beyond the largest number, nothing can be told.
    times.is_finite() && (times - times.round()).abs() <= 4.0 * f64::EPSILON * times.abs()
}

/// As JSON Schema compares: 1 and 1.0 are the same.
fn equal(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(one), Value::Number(other)) => compare(one, other).is_eq(),
        (Value::Array(one), Value::Array(other)) => {
            one.len() == other.len() && one.iter().zip(other).all(|(a, b)| equal(a, b))
        }
        (Value::Object(one), Value::Object(other)) => {
            let same = |(key, value): (&String, &Value)| {
                other.get(key).is_some_and(|other| equal(value, other))
            };
            one.len() == other.len() && one.iter().all(same)
        }
        _ => one == other,
    }
}

/// A text that two values share only if they are equal.
fn canonical(value: &Value, into: &mut String) {
    match value {
        Value::Number(number) => {
            let float = number.as_f64().unwrap_or(f64::NAN);
            let exact = integer(number)
                .or_else(|| (float.fract() == 0.0 && float.abs() < 1e36).then_some(float as i128));
            let _ = match exact {
                Some(whole) => write!(into, "{whole}"),
                None => write!(into, "{float}"),
            };
        }
        Value::Array(items) => {
            into.push('[');
            for item in items {
                canonical(item, into);
                into.push(',');
            }
            into.push(']');
        }
        Value::Object(map) => {
            let mut names: Vec<&String> = map.keys().collect();
            names.sort_unstable();
            into.push('{');
            for name in names {
                let _ = write!(into, "{}:", Value::from(name.as_str()));
                canonical(&map[name], into);
                into.push(',');
            }
            into.push('}');
        }
        other => {
            let _ = write!(into, "{other}");
        }
    }
}

/// `#`, `#/a/b` into `root`.
fn point<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return None;
    }
    // It is part of an address, so it may be written with `%`.
    let mut bytes = Vec::new();
    let mut parts = pointer.split('%');
    bytes.extend_from_slice(parts.next()?.as_bytes());
    for part in parts {
        bytes.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        bytes.extend_from_slice(&part.as_bytes()[2..]);
    }
    root.pointer(&String::from_utf8(bytes).ok()?)
}

fn count(value: &Value, key: &str) -> Result<u64, String> {
    let whole = value.as_u64().or_else(|| {
        let float = value.as_f64().filter(|n| *n >= 0.0 && n.fract() == 0.0);
        float.map(|n| n as u64)
    });
    whole.ok_or_else(|| format!("`{key}` must be a whole number"))
}

fn number(value: &Value, key: &str) -> Result<Number, String> {
    match value {
        Value::Number(number) => Ok(number.clone()),
        _ => Err(format!("`{key}` must be a number")),
    }
}

impl Loader<'_> {
    fn node(&mut self, schema: &Value, deep: u32) -> Result<usize, String> {
        if deep > 64 {
            return Err("schemas are nested more than 64 deep".into());
        }
        let place: *const Value = schema;
        if let Some(id) = self.read.get(&place) {
            return Ok(*id);
        }
        let id = self.nodes.len();
        self.nodes.push(Node::default());
        self.read.insert(place, id);
        self.nodes[id] = match schema {
            Value::Bool(any) => Node {
                never: !any,
                ..Node::default()
            },
            Value::Object(map) => self.map(map, deep)?,
            _ => return Err("a schema must be a map, `true` or `false`".into()),
        };
        Ok(id)
    }

    fn list(&mut self, value: &Value, key: &str, deep: u32) -> Result<Vec<usize>, String> {
        let list = value.as_array().filter(|list| !list.is_empty());
        let list = list.ok_or_else(|| format!("`{key}` must be a list of schemas"))?;
        list.iter().map(|one| self.node(one, deep + 1)).collect()
    }

    fn map(&mut self, map: &Map<String, Value>, deep: u32) -> Result<Node, String> {
        let mut node = Node::default();
        for (key, value) in map {
            let key = key.as_str();
            match key {
                "type" => {
                    let all = match value {
                        Value::Array(all) => all.iter().collect(),
                        one => vec![one],
                    };
                    for one in all {
                        let known = TYPES.into_iter().find(|t| one.as_str() == Some(t));
                        let known = known.ok_or_else(|| format!("there is no type {one}"))?;
                        node.types.push(known);
                    }
                }
                "enum" | "const" => {
                    let all = match value {
                        Value::Array(all) if key == "enum" => all.clone(),
                        _ if key == "const" => vec![value.clone()],
                        _ => return Err("`enum` must be a list".into()),
                    };
                    // With both, a value has to be in both.
                    match &mut node.listed {
                        Some(before) => {
                            before.retain(|one| all.iter().any(|other| equal(one, other)))
                        }
                        None => node.listed = Some(all),
                    }
                }
                "minimum" => node.minimum = Some(number(value, key)?),
                "maximum" => node.maximum = Some(number(value, key)?),
                "exclusiveMinimum" => node.above = Some(number(value, key)?),
                "exclusiveMaximum" => node.below = Some(number(value, key)?),
                "multipleOf" => {
                    let of = number(value, key)?;
                    if of.as_f64().is_none_or(|of| of <= 0.0) {
                        return Err("`multipleOf` must be above zero".into());
                    }
                    node.multiple_of = Some(of);
                }
                "minLength" => node.min_length = Some(count(value, key)?),
                "maxLength" => node.max_length = Some(count(value, key)?),
                "pattern" => {
                    let text = value.as_str().ok_or("`pattern` must be a text")?;
                    node.pattern = Some(pattern::compile(text)?);
                }
                "prefixItems" => node.prefix_items = self.list(value, key, deep)?,
                "items" => node.items = Some(self.node(value, deep + 1)?),
                "minItems" => node.min_items = Some(count(value, key)?),
                "maxItems" => node.max_items = Some(count(value, key)?),
                "uniqueItems" => {
                    node.unique = value.as_bool().ok_or("`uniqueItems` must be a boolean")?;
                }
                "properties" => {
                    let all = value.as_object().ok_or("`properties` must be a map")?;
                    for (name, schema) in all {
                        let schema = self.node(schema, deep + 1)?;
                        node.properties.insert(name.clone(), schema);
                    }
                }
                "required" => {
                    let wrong = "`required` must be a list of names";
                    for name in value.as_array().ok_or(wrong)? {
                        node.required.push(name.as_str().ok_or(wrong)?.into());
                    }
                }
                "additionalProperties" => node.additional = Some(self.node(value, deep + 1)?),
                "minProperties" => node.min_properties = Some(count(value, key)?),
                "maxProperties" => node.max_properties = Some(count(value, key)?),
                "allOf" => node.all_of = self.list(value, key, deep)?,
                "anyOf" => node.any_of = self.list(value, key, deep)?,
                "oneOf" => node.one_of = self.list(value, key, deep)?,
                "not" => node.not = Some(self.node(value, deep + 1)?),
                "$ref" => {
                    let reference = value.as_str().unwrap_or_default();
                    let root = self.root;
                    let found = point(root, reference).ok_or_else(|| {
                        format!("`$ref`: there is nothing at `{reference}` of this document")
                    })?;
                    // Where it is found says nothing about how deep the value is.
                    node.reference = Some(self.node(found, deep + 1)?);
                }
                "$schema" if value.as_str().is_some_and(|v| DIALECTS.contains(&v)) => {}
                other if NOTES.contains(&other) || other.starts_with("x-") => {}
                other => return Err(format!("`{other}` is not supported")),
            }
        }
        node.listed_size = node.listed.iter().flatten().map(size).sum();
        Ok(node)
    }
}

#[cfg(test)]
mod tests;
