use serde_json::{json, Value};

use super::*;

/// Whether a case of the suite means 2020-12: `"<=2019"`, `"=3,7"` and the like say which drafts.
fn applies(case: &Value) -> bool {
    let Some(text) = case["compatibility"].as_str() else {
        return true;
    };
    text.split(',').all(|part| {
        let draft = |text: &str| text.parse::<u32>().unwrap();
        match (part.strip_prefix("<="), part.strip_prefix('=')) {
            (Some(most), _) => 2020 <= draft(most),
            (_, Some(only)) => 2020 == draft(only),
            _ => 2020 >= draft(part),
        }
    })
}

/// Each group of the official tests is either answered right, or refused when loaded. A wrong answer
/// is never allowed.
#[test]
fn the_official_tests() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/json-schema");
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    let (mut refused, mut wrong, mut right) = (String::new(), Vec::new(), 0);
    for path in files {
        let name = path.file_name().unwrap().to_str().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let file: Value = serde_json::from_str(&text).unwrap();
        for case in file["tests"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| applies(c))
        {
            let about = format!("{name}: {}", case["description"].as_str().unwrap());
            let schema = &case["schema"];
            let Ok(checker) = Checker::new(schema, schema) else {
                refused.push_str(&about);
                refused.push('\n');
                continue;
            };
            for one in case["tests"].as_array().unwrap() {
                let valid = one["valid"].as_bool().unwrap();
                match checker.check(&one["data"]) {
                    Ok(()) if valid => right += 1,
                    Err(Wrong::No { .. }) if !valid => right += 1,
                    // Not finding out is a no, which is safe, but is not to happen here.
                    got => wrong.push(format!("{about}: {}: {got:?}", one["description"])),
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(right > 500, "only {right} were run");
    let listed = std::fs::read_to_string(format!("{folder}/refused.txt")).unwrap_or_default();
    assert_eq!(
        refused, listed,
        "the refused groups are not as listed:\n{refused}"
    );
}

/// A small generator of numbers that are the same each time.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<'a, T>(&mut self, of: &'a [T]) -> &'a T {
        &of[self.below(of.len() as u64) as usize]
    }

    fn value(&mut self, deep: u32) -> Value {
        match self.below(if deep < 3 { 8 } else { 6 }) {
            0 => Value::Null,
            1 => json!(self.below(2) == 0),
            2 => json!(self.below(9) as i64 - 3),
            3 => json!(*self.pick(&[0.5, 1.0, 1.5, 2.0, -2.5])),
            4 | 5 => json!(*self.pick(&["", "a", "ab", "abc", "1", "ä€"])),
            6 => (0..self.below(4)).map(|_| self.value(deep + 1)).collect(),
            _ => {
                let mut map = Map::new();
                for _ in 0..self.below(4) {
                    let name = *self.pick(&["a", "b", "c"]);
                    map.insert(name.into(), self.value(deep + 1));
                }
                map.into()
            }
        }
    }

    fn schema(&mut self, deep: u32) -> Value {
        if deep >= 3 {
            return json!({ "type": self.pick(&TYPES) });
        }
        let mut map = Map::new();
        for _ in 0..=self.below(3) {
            let small = self.below(4);
            let number = *self.pick(&[0.0, 1.0, 1.5, 2.0, -1.0, 0.5]);
            let (key, value) = match self.below(22) {
                0 => ("type", json!(self.pick(&TYPES))),
                1 => ("enum", json!([self.value(2), self.value(2)])),
                2 => ("const", self.value(2)),
                3 => ("minimum", json!(number)),
                4 => ("maximum", json!(number)),
                5 => ("exclusiveMinimum", json!(number)),
                6 => ("exclusiveMaximum", json!(number)),
                7 => ("multipleOf", json!(self.pick(&[1.0, 0.5, 2.0, 0.25]))),
                8 => ("minLength", json!(small)),
                9 => ("maxLength", json!(small)),
                10 => ("pattern", json!(self.pick(&["a", "^ab?$", "\\d", "."]))),
                11 => ("items", self.schema(deep + 1)),
                12 => ("prefixItems", json!([self.schema(deep + 1)])),
                13 => (*self.pick(&["minItems", "maxItems"]), json!(small)),
                14 => ("uniqueItems", json!(true)),
                15 => ("properties", json!({ "a": self.schema(deep + 1) })),
                16 => ("required", json!([self.pick(&["a", "b"])])),
                17 => ("additionalProperties", self.schema(deep + 1)),
                18 => (
                    *self.pick(&["minProperties", "maxProperties"]),
                    json!(small),
                ),
                19 => (
                    *self.pick(&["allOf", "anyOf", "oneOf"]),
                    json!([self.schema(deep + 1), self.schema(deep + 1)]),
                ),
                20 => ("not", self.schema(deep + 1)),
                _ => ("additionalProperties", json!(false)),
            };
            map.insert(key.into(), value);
        }
        map.into()
    }
}

/// A second opinion, on schemas and values that nobody thought of.
#[test]
fn agrees_with_another_checker() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let (mut fits, mut not) = (0, 0);
    for _ in 0..4000 {
        let schema = random.schema(0);
        // An `enum` of two equal values is not allowed by all checkers.
        let (Ok(own), Ok(other)) = (
            Checker::new(&schema, &schema),
            jsonschema::draft202012::new(&schema),
        ) else {
            continue;
        };
        for _ in 0..50 {
            let value = random.value(0);
            let expected = other.is_valid(&value);
            let got = own.check(&value).is_ok();
            assert_eq!(got, expected, "schema {schema}, value {value}");
            *(if got { &mut fits } else { &mut not }) += 1;
        }
    }
    assert!(fits > 5000 && not > 5000, "{fits} fit, {not} do not");
}

fn load(schema: Value) -> Result<Checker, String> {
    let root = json!({ "components": { "schemas": {
        "Tree": { "type": "object", "properties": { "kids": { "type": "array", "items": { "$ref": "#/components/schemas/Tree" } } } },
        "A": { "anyOf": [{ "$ref": "#/components/schemas/B" }] },
        "B": { "not": { "$ref": "#/components/schemas/A" } },
    } }, "here": schema });
    Checker::new(&root, &root["here"])
}

#[test]
fn a_schema_may_hold_itself_but_not_for_the_same_value() {
    let tree = load(json!({ "$ref": "#/components/schemas/Tree" })).unwrap();
    assert!(tree.check(&json!({ "kids": [{ "kids": [] }] })).is_ok());
    let wrong = tree.check(&json!({ "kids": [{ "kids": 1 }] })).unwrap_err();
    assert_eq!(wrong.line(), " /kids/0/kids: must be of the type array");
    let problem = load(json!({ "$ref": "#/components/schemas/A" })).unwrap_err();
    assert!(problem.contains("circle"), "{problem}");
}

#[test]
fn checking_has_an_end() {
    // Each doubles the work of the one inside it.
    let mut schema = json!({ "type": "string" });
    for _ in 0..30 {
        schema = json!({ "anyOf": [schema.clone(), schema] });
        if schema.to_string().len() > 100_000 {
            break;
        }
    }
    let list = json!({ "items": schema });
    let checker = Checker::new(&list, &list).unwrap();
    let many = Value::from(vec![1; 10_000]);
    assert!(matches!(checker.check(&many), Err(Wrong::No { .. })));
    // What is long costs by its length, however often the schema looks at it.
    let started = std::time::Instant::now();
    let long = Value::from(vec![Value::from(vec!["a"; 900_000])]);
    let _ = checker.check(&long);
    let strings = (0..2000).map(|_| json!({ "type": "string", "maxLength": 1 }));
    let strings = json!({ "anyOf": strings.collect::<Vec<_>>() });
    let checker = Checker::new(&strings, &strings).unwrap();
    let text = Value::from("a".repeat(500_000));
    assert!(matches!(checker.check(&text), Err(Wrong::TooMuch)));
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    // `not` of something that takes too long is not a yes.
    let inner = json!({ "not": { "items": { "type": "integer" } } });
    let checker = Checker::new(&inner, &inner).unwrap();
    let huge = Value::from(vec![1; 1_100_000]);
    assert!(matches!(checker.check(&huge), Err(Wrong::TooMuch)));
}
