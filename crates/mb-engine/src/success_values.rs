//! What a faked success answer's enum members draw from: the values the operation's
//! own 2xx examples give a member (preferred), and the values the contract ties to
//! errors for a member (avoided), each by member name. A routing contract whose
//! success body lists `code: [Ok, NoRoute, InvalidInput]` then answers a 200 with a
//! code its examples show, or with one no error response lists, instead of an error
//! code inside a success.

use mb_mcm::{Bundle, Operation, StatusSelector};
use std::collections::HashSet;

use serde_json::{Map, Value};

/// How deep a schema is walked (nested members, `allOf` parts, definitions).
const MAX_DEPTH: usize = 12;

/// The object levels of an error body whose members count: its own members and
/// those of an envelope (`{error: {code, type}}`, `errors: [{code}]`), not those of
/// a resource an error embeds (an error's `payment_intent` and its `status`).
const ERROR_LEVELS: usize = 2;

/// `prefer`: the scalar values `op`'s 2xx responses' examples (their media types'
/// and their schemas', of the body and of its members) give each member.
pub(crate) fn prefer(bundle: &Bundle, op: &Operation) -> Map<String, Value> {
    let mut out = Map::new();
    for variant in &op.outputs {
        if !matches!(variant.status, StatusSelector::Code(200..=299)) {
            continue;
        }
        for example in &variant.examples {
            example_values(example, &mut out, 0, MAX_DEPTH);
        }
        if let Some(schema) = &variant.schema {
            Walk::new(bundle, false, MAX_DEPTH).schema(schema, &mut out, 0, 0);
        }
    }
    out
}

/// `avoid`: the enum, `const` and example values (of the schema or the media type)
/// each member of the first
/// [`ERROR_LEVELS`] object levels has in the 4xx and 5xx responses of every operation
/// of `bundle` (a `default` response counts as an error where its operation declares
/// a 2xx). The same for every operation, so built once per contract.
pub(crate) fn avoid(bundle: &Bundle) -> Map<String, Value> {
    let mut out = Map::new();
    for op in &bundle.operations {
        let has_success = op
            .outputs
            .iter()
            .any(|v| matches!(v.status, StatusSelector::Code(200..=299)));
        for variant in &op.outputs {
            let error = match variant.status {
                StatusSelector::Code(c) => c >= 400,
                StatusSelector::Default => has_success,
            };
            if !error {
                continue;
            }
            for example in &variant.examples {
                example_values(example, &mut out, 0, ERROR_LEVELS);
            }
            if let Some(schema) = &variant.schema {
                Walk::new(bundle, true, ERROR_LEVELS).schema(schema, &mut out, 0, 0);
            }
        }
    }
    out
}

/// One walk over a schema, collecting member values.
struct Walk<'a> {
    bundle: &'a Bundle,
    /// Collect a member's `enum` and `const` values as well as its examples'.
    with_enums: bool,
    /// The object levels whose members are collected.
    levels: usize,
    /// Definitions already walked, with the level they were walked at: a definition
    /// many members reference (an expandable resource) is walked once per level.
    walked: HashSet<(String, usize)>,
}

impl<'a> Walk<'a> {
    fn new(bundle: &'a Bundle, with_enums: bool, levels: usize) -> Self {
        Self {
            bundle,
            with_enums,
            levels,
            walked: HashSet::new(),
        }
    }

    /// Collects from `schema`, an object of level `level` (0 for the body), reached
    /// in `depth` steps.
    fn schema(&mut self, schema: &Value, out: &mut Map<String, Value>, level: usize, depth: usize) {
        let Some(obj) = schema.as_object() else {
            return;
        };
        if depth > MAX_DEPTH || level >= self.levels {
            return;
        }
        for example in examples(obj) {
            example_values(example, out, level, self.levels);
        }
        if let Some(name) = obj
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/$defs/"))
            && self.walked.insert((name.to_owned(), level))
        {
            let target = self.bundle.resolve(schema);
            if !std::ptr::eq(target, schema) {
                self.schema(target, out, level, depth + 1);
            }
        }
        for key in ["allOf", "anyOf", "oneOf"] {
            for part in obj.get(key).and_then(Value::as_array).into_iter().flatten() {
                self.schema(part, out, level, depth + 1);
            }
        }
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (name, sub) in props {
                let mut values: Vec<&Value> = Vec::new();
                for part in self.member_parts(sub) {
                    values.extend(examples(part).filter(|v| is_scalar(v)));
                    if self.with_enums {
                        values.extend(part.get("const").filter(|v| is_scalar(v)));
                        values.extend(
                            part.get("enum")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .filter(|v| is_scalar(v)),
                        );
                    }
                }
                for v in values {
                    add(out, name, v);
                }
                self.schema(sub, out, level + 1, depth + 1);
            }
        }
        for key in ["items", "additionalProperties"] {
            if let Some(sub) = obj.get(key) {
                self.schema(sub, out, level, depth + 1);
            }
        }
    }

    /// The schemas a member's own values are declared in: the member, what its `$ref`
    /// names, and its `allOf` parts (`{allOf: [{$ref: ErrorCode}], description}`),
    /// each followed.
    fn member_parts<'v>(&self, sub: &'v Value) -> Vec<&'v Map<String, Value>>
    where
        'a: 'v,
    {
        let mut parts = vec![sub, self.bundle.resolve(sub)];
        for part in [sub, self.bundle.resolve(sub)] {
            for item in part
                .get("allOf")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                parts.push(self.bundle.resolve(item));
            }
        }
        parts.iter().filter_map(|p| p.as_object()).collect()
    }
}

/// A schema's `examples` (an array) and `example`.
fn examples(obj: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    obj.get("examples")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(obj.get("example"))
}

/// Each scalar an example (an object of level `level`) gives a member of the first
/// `levels` object levels, under that member's name.
fn example_values(example: &Value, out: &mut Map<String, Value>, level: usize, levels: usize) {
    if level >= levels {
        return;
    }
    match example {
        Value::Object(members) => {
            for (name, v) in members {
                if is_scalar(v) {
                    add(out, name, v);
                } else {
                    example_values(v, out, level + 1, levels);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                example_values(item, out, level, levels);
            }
        }
        _ => {}
    }
}

fn is_scalar(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn add(out: &mut Map<String, Value>, name: &str, v: &Value) {
    let list = out
        .entry(name.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(list) = list
        && !list.contains(v)
    {
        list.push(v.clone());
    }
}
