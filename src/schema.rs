//! The schema of a parameter: a value, or a list of values, from the text of a request.
//!
//! What is not known here is refused when the document is loaded, so that no rule is taken for one
//! that holds.

use std::cmp::Ordering;

use regex::Regex;
use serde_json::{Map, Number, Value};

use crate::pattern;

/// Keywords that only describe. `format` is one: it checks nothing.
const NOTES: [&str; 9] = [
    "title",
    "description",
    "default",
    "example",
    "examples",
    "format",
    "deprecated",
    "readOnly",
    "writeOnly",
];

#[derive(Debug)]
pub enum Schema {
    One(Scalar),
    Many {
        items: Scalar,
        least: u64,
        most: Option<u64>,
        unique: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Text,
    Integer,
    Number,
    Boolean,
}

#[derive(Debug, Default)]
pub struct Scalar {
    kind: Kind,
    one_of: Option<Vec<Value>>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    pattern: Option<Regex>,
    minimum: Option<Number>,
    above: Option<Number>,
    maximum: Option<Number>,
    below: Option<Number>,
    multiple_of: Option<f64>,
}

/// Follows `$ref` to what `components.schemas` has.
fn resolve<'a>(
    schema: &'a Value,
    components: Option<&'a Value>,
) -> Result<&'a Map<String, Value>, String> {
    let mut schema = schema;
    // A circle of references ends here too.
    for _ in 0..32 {
        let map = schema.as_object().ok_or("a schema must be a map")?;
        let Some(reference) = map.get("$ref") else {
            return Ok(map);
        };
        let beside = |key: &str| key != "$ref" && !NOTES.contains(&key) && !key.starts_with("x-");
        if map.keys().any(|key| beside(key)) {
            return Err("`$ref` cannot have other rules beside it".into());
        }
        let name = reference.as_str().unwrap_or_default();
        let name = name
            .strip_prefix("#/components/schemas/")
            .ok_or("`$ref` must begin with #/components/schemas/")?;
        let found = components.and_then(|all| all.get("schemas")?.get(name));
        schema = found.ok_or_else(|| format!("there is no schema `{name}`"))?;
    }
    Err("`$ref` leads in a circle".into())
}

fn whole(value: &Value, key: &str) -> Result<u64, String> {
    value
        .as_u64()
        .ok_or_else(|| format!("`{key}` must be a whole number"))
}

impl Schema {
    pub fn read(schema: &Value, components: Option<&Value>) -> Result<Self, String> {
        let map = resolve(schema, components)?;
        if map.get("type").and_then(Value::as_str) != Some("array") {
            return Scalar::read(map).map(Self::One);
        }
        let (mut items, mut least, mut most, mut unique) = (Scalar::default(), 0, None, false);
        for (key, value) in map {
            match key.as_str() {
                "type" => {}
                "items" => items = Scalar::read(resolve(value, components)?)?,
                "minItems" => least = whole(value, key)?,
                "maxItems" => most = Some(whole(value, key)?),
                "uniqueItems" => {
                    unique = value.as_bool().ok_or("`uniqueItems` must be a boolean")?
                }
                other if NOTES.contains(&other) || other.starts_with("x-") => {}
                other => return Err(format!("`{other}` is not checked for a list")),
            }
        }
        Ok(Self::Many {
            items,
            least,
            most,
            unique,
        })
    }

    /// Whether these texts are a value that fits. The reason never repeats them.
    pub fn check(&self, texts: &[String]) -> Result<(), String> {
        match self {
            Self::One(scalar) => match texts {
                [text] => scalar.check(text).map(drop),
                _ => Err("is there more than once".into()),
            },
            Self::Many {
                items,
                least,
                most,
                unique,
            } => {
                let count = texts.len() as u64;
                if count < *least {
                    return Err(format!("needs at least {least} values"));
                }
                if most.is_some_and(|most| count > most) {
                    return Err("has too many values".into());
                }
                let mut seen = std::collections::HashSet::new();
                for text in texts {
                    let value = items.check(text)?;
                    // As values, so that 1 and 1.0 are the same.
                    let value = match value.as_f64() {
                        Some(number) => number.to_string(),
                        None => value.to_string(),
                    };
                    if !seen.insert(value) && *unique {
                        return Err("has a value twice".into());
                    }
                }
                Ok(())
            }
        }
    }
}

impl Scalar {
    fn read(map: &Map<String, Value>) -> Result<Self, String> {
        let kind = match map.get("type") {
            None => Kind::Text,
            Some(value) => match value.as_str() {
                Some("string") => Kind::Text,
                Some("integer") => Kind::Integer,
                Some("number") => Kind::Number,
                Some("boolean") => Kind::Boolean,
                _ => return Err(format!("the type {value} is not checked in a parameter")),
            },
        };
        let mut scalar = Self {
            kind,
            ..Self::default()
        };
        let text = kind == Kind::Text;
        let numeric = matches!(kind, Kind::Integer | Kind::Number);
        let fits = |value: &Value| match kind {
            Kind::Text => value.is_string(),
            Kind::Integer | Kind::Number => value.is_number(),
            Kind::Boolean => value.is_boolean(),
        };
        let number = |value: &Value, key: &str| match value {
            Value::Number(number) => Ok(Some(number.clone())),
            _ => Err(format!("`{key}` must be a number")),
        };
        for (key, value) in map {
            match key.as_str() {
                "type" => {}
                "enum" | "const" => {
                    let all = match value {
                        Value::Array(all) if key == "enum" => all.clone(),
                        _ if key == "const" => vec![value.clone()],
                        _ => return Err("`enum` must be a list".into()),
                    };
                    if !all.iter().all(fits) {
                        return Err(format!("`{key}` has a value that is not of the `type`"));
                    }
                    // With both, a value has to be in both.
                    match &mut scalar.one_of {
                        Some(before) => before.retain(|one| all.contains(one)),
                        None => scalar.one_of = Some(all),
                    }
                }
                "minLength" if text => scalar.min_length = Some(whole(value, key)?),
                "maxLength" if text => scalar.max_length = Some(whole(value, key)?),
                "pattern" if text => {
                    let pattern = value.as_str().ok_or("`pattern` must be a text")?;
                    scalar.pattern = Some(pattern::compile(pattern)?);
                }
                "minimum" if numeric => scalar.minimum = number(value, key)?,
                "maximum" if numeric => scalar.maximum = number(value, key)?,
                "exclusiveMinimum" if numeric => scalar.above = number(value, key)?,
                "exclusiveMaximum" if numeric => scalar.below = number(value, key)?,
                "multipleOf" if numeric => {
                    let of = value.as_f64().filter(|of| *of > 0.0);
                    scalar.multiple_of = Some(of.ok_or("`multipleOf` must be above zero")?);
                }
                other if NOTES.contains(&other) || other.starts_with("x-") => {}
                other => return Err(format!("`{other}` is not checked for this type")),
            }
        }
        Ok(scalar)
    }

    fn check(&self, text: &str) -> Result<Value, String> {
        let value = match self.kind {
            Kind::Text => Value::String(text.into()),
            Kind::Boolean => match text {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err("must be true or false".into()),
            },
            Kind::Integer | Kind::Number => Value::Number(self.number(text)?),
        };
        let listed = |all: &Vec<Value>| {
            all.iter().any(|one| match (one, &value) {
                (Value::Number(one), Value::Number(value)) => compare(value, one).is_eq(),
                _ => *one == value,
            })
        };
        if self.one_of.as_ref().is_some_and(|all| !listed(all)) {
            return Err("must be one of the listed values".into());
        }
        let length = text.chars().count() as u64;
        if self.min_length.is_some_and(|least| length < least) {
            return Err("is too short".into());
        }
        if self.max_length.is_some_and(|most| length > most) {
            return Err("is too long".into());
        }
        if self.pattern.as_ref().is_some_and(|p| !p.is_match(text)) {
            return Err("does not fit the pattern".into());
        }
        if let Value::Number(number) = &value {
            let is = |bound: &Option<Number>, wrong: fn(Ordering) -> bool| {
                bound
                    .as_ref()
                    .is_some_and(|bound| wrong(compare(number, bound)))
            };
            if is(&self.minimum, Ordering::is_lt) || is(&self.above, Ordering::is_le) {
                return Err("is too small".into());
            }
            if is(&self.maximum, Ordering::is_gt) || is(&self.below, Ordering::is_ge) {
                return Err("is too large".into());
            }
            if let Some(of) = self.multiple_of {
                let times = number.as_f64().unwrap_or(f64::NAN) / of;
                // 12.34 / 0.01 is not quite 1234.
                if (times - times.round()).abs() > 1e-9 * times.abs().max(1.0) {
                    return Err("is not a multiple of `multipleOf`".into());
                }
            }
        }
        Ok(value)
    }

    /// A number as JSON writes it: no `+`, no leading zero, no `inf`.
    fn number(&self, text: &str) -> Result<Number, String> {
        let integer = self.kind == Kind::Integer;
        let wrong = || match integer {
            true => "must be a whole number".to_string(),
            false => "must be a number".to_string(),
        };
        let digits = |b: u8| b.is_ascii_digit() || (!integer && b"+.eE".contains(&b)) || b == b'-';
        if !text.bytes().all(digits) {
            return Err(wrong());
        }
        let number: Number = serde_json::from_str(text).map_err(|_| wrong())?;
        if integer && number.is_f64() {
            return Err(wrong());
        }
        Ok(number)
    }
}

/// Whole numbers exactly, others as floating point.
fn compare(one: &Number, other: &Number) -> Ordering {
    let whole = |n: &Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (whole(one), whole(other)) {
        (Some(one), Some(other)) => one.cmp(&other),
        _ => {
            let float = |n: &Number| n.as_f64().unwrap_or(f64::NAN);
            float(one)
                .partial_cmp(&float(other))
                .unwrap_or(Ordering::Less)
        }
    }
}
