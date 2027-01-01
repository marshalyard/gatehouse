//! The schema of a parameter: a value, or a list of values, from the text of a request.
//!
//! What is not known here is refused when the document is loaded, so that no rule is taken for one
//! that holds.

use serde_json::{Number, Value};

use crate::checker::{Checker, NOTES};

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

#[derive(Debug)]
pub struct Scalar {
    kind: Kind,
    checker: Checker,
}

/// Follows `$ref` to what `components.schemas` has, while it stands alone.
fn resolve<'a>(root: &'a Value, schema: &'a Value) -> Result<&'a Value, String> {
    let mut schema = schema;
    // A circle of references ends here too.
    for _ in 0..32 {
        let map = schema.as_object().ok_or("a schema must be a map")?;
        let Some(reference) = map.get("$ref") else {
            return Ok(schema);
        };
        let beside = |key: &str| key != "$ref" && !NOTES.contains(&key) && !key.starts_with("x-");
        if map.keys().any(|key| beside(key)) {
            return Ok(schema);
        }
        let name = reference.as_str().unwrap_or_default();
        let name = name
            .strip_prefix("#/components/schemas/")
            .ok_or("`$ref` must begin with #/components/schemas/")?;
        let found = root
            .get("components")
            .and_then(|all| all.get("schemas")?.get(name));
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
    /// `schema` is in the document `root`.
    pub fn read(root: &Value, schema: &Value) -> Result<Self, String> {
        let schema = resolve(root, schema)?;
        if schema.get("type").and_then(Value::as_str) != Some("array") {
            return Scalar::read(root, schema).map(Self::One);
        }
        let map = schema.as_object().ok_or("a schema must be a map")?;
        let (mut items, mut least, mut most, mut unique) = (Scalar::any(), 0, None, false);
        for (key, value) in map {
            match key.as_str() {
                "type" => {}
                "items" => items = Scalar::read(root, resolve(root, value)?)?,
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

    pub fn weight(&self) -> usize {
        match self {
            Self::One(one) => one.checker.weight(),
            Self::Many { items, .. } => items.checker.weight(),
        }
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
    /// A parameter that says nothing about its items.
    fn any() -> Self {
        let any = Value::Bool(true);
        Self {
            kind: Kind::Text,
            checker: Checker::new(&any, &any).expect("`true` is a schema"),
        }
    }

    /// `schema` is a map, in `root`.
    fn read(root: &Value, schema: &Value) -> Result<Self, String> {
        let map = schema.as_object().ok_or("a schema must be a map")?;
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
        let text = kind == Kind::Text;
        let numeric = matches!(kind, Kind::Integer | Kind::Number);
        let fits = |value: &Value| match kind {
            Kind::Text => value.is_string(),
            Kind::Integer | Kind::Number => value.is_number(),
            Kind::Boolean => value.is_boolean(),
        };
        for (key, value) in map {
            // A rule that can never apply to the type is a mistake of the author.
            let applies = match key.as_str() {
                "minLength" | "maxLength" | "pattern" => text,
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                    numeric
                }
                "enum" | "const" => {
                    let all = value.as_array().filter(|_| key == "enum");
                    let all = all.map_or(std::slice::from_ref(value), Vec::as_slice);
                    if !all.iter().all(fits) {
                        return Err(format!("`{key}` has a value that is not of the `type`"));
                    }
                    true
                }
                "type" | "allOf" | "anyOf" | "oneOf" | "not" | "$ref" => true,
                other => NOTES.contains(&other) || other.starts_with("x-"),
            };
            if !applies {
                return Err(format!("`{key}` is not checked for this type"));
            }
        }
        Ok(Self {
            kind,
            checker: Checker::new(root, schema)?,
        })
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
        let checked = self.checker.check(&value);
        checked.map_err(|wrong| wrong.line().trim_start_matches(": ").to_string())?;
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
