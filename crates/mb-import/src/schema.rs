//! Shared JSON Schema normalisation: ref rewriting and OpenAPI 3.0 dialect fixes.

use std::fmt::Write as _;

use serde_json::{Map, Value};

const DEFS_PREFIX: &str = "#/$defs/";

/// `schema`, a parameter's, with the parameter object `param`'s own `description` when
/// the schema has none: the engine tells a model what a parameter the request sends
/// means. On a schema that refers to another it goes beside the `$ref`, an
/// annotation JSON Schema 2020-12 allows there, which validates as the reference
/// alone does. A schema that is no object is left as it is.
pub(crate) fn with_param_description(mut schema: Value, param: &Value) -> Value {
    let Some(description) = param.get("description").and_then(Value::as_str) else {
        return schema;
    };
    if let Some(obj) = schema.as_object_mut()
        && !obj.contains_key("description")
        && !description.trim().is_empty()
    {
        obj.insert("description".into(), Value::String(description.to_owned()));
    }
    schema
}

/// `schema` with the `style` and `explode` an OpenAPI query parameter `param` declares,
/// as `x-style` and `x-explode`: how a request writes an array (`ids=1,2` for a
/// `form` array that does not explode, `a|b` for `pipeDelimited`). Neither is added
/// where the parameter declares neither.
pub(crate) fn with_param_style(mut schema: Value, param: &Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        if let Some(style) = param.get("style").and_then(Value::as_str) {
            obj.insert("x-style".into(), Value::String(style.to_owned()));
        }
        if let Some(explode) = param.get("explode").and_then(Value::as_bool) {
            obj.insert("x-explode".into(), Value::Bool(explode));
        }
    }
    schema
}

/// `schema` with the OpenAPI 3 `style` and `explode` a Swagger 2 array query
/// parameter's `collectionFormat` stands for (see [`with_param_style`]): `csv`, the
/// default, a `form` that does not explode; `ssv` and `pipes` delimited by a space and a
/// pipe; `multi` an exploded `form`. `tsv`, which OpenAPI 3 has no style for, and
/// anything but an array, get neither.
pub(crate) fn with_collection_format(mut schema: Value, param: &Value) -> Value {
    if param.get("type").and_then(Value::as_str) != Some("array") {
        return schema;
    }
    let format = param
        .get("collectionFormat")
        .and_then(Value::as_str)
        .unwrap_or("csv");
    let (style, explode) = match format {
        "csv" => ("form", false),
        "ssv" => ("spaceDelimited", false),
        "pipes" => ("pipeDelimited", false),
        "multi" => ("form", true),
        _ => return schema,
    };
    if let Some(obj) = schema.as_object_mut() {
        obj.insert("x-style".into(), Value::String(style.to_owned()));
        obj.insert("x-explode".into(), Value::Bool(explode));
    }
    schema
}

/// Convert an OpenAPI/Swagger schema into JSON Schema 2020-12.
///
/// `ref_prefix` is the source component prefix (e.g. `#/components/schemas/`)
/// which is rewritten to `#/$defs/`. When `oas30` is set, the OpenAPI 3.0
/// dialect keywords (`nullable`, boolean `exclusiveMinimum`, ...) are converted,
/// and a singular `example` joins `examples`, the keyword the engine reads.
/// Refs are rewritten, never inlined, so recursive schemas are safe.
pub(crate) fn normalize_schema(schema: &Value, ref_prefix: &str, oas30: bool) -> Value {
    match schema {
        Value::Object(obj) => Value::Object(normalize_object(obj, ref_prefix, oas30)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| normalize_schema(v, ref_prefix, oas30))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn normalize_map_of_schemas(map: &Map<String, Value>, ref_prefix: &str, oas30: bool) -> Value {
    Value::Object(
        map.iter()
            .map(|(k, v)| (k.clone(), normalize_schema(v, ref_prefix, oas30)))
            .collect(),
    )
}

fn normalize_object(obj: &Map<String, Value>, ref_prefix: &str, oas30: bool) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in obj {
        if oas30
            && matches!(
                key.as_str(),
                "example" | "xml" | "discriminator" | "externalDocs"
            )
        {
            continue;
        }
        let new = match (key.as_str(), value) {
            ("$ref", Value::String(r)) => Value::String(match r.strip_prefix(ref_prefix) {
                Some(name) => format!("{DEFS_PREFIX}{name}"),
                None => r.clone(),
            }),
            ("properties" | "patternProperties" | "$defs" | "definitions", Value::Object(m)) => {
                normalize_map_of_schemas(m, ref_prefix, oas30)
            }
            (
                "items"
                | "additionalProperties"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contains"
                | "propertyNames"
                | "unevaluatedProperties"
                | "unevaluatedItems",
                v,
            )
            | ("allOf" | "anyOf" | "oneOf" | "prefixItems", v) => {
                normalize_schema(v, ref_prefix, oas30)
            }
            _ => value.clone(),
        };
        out.insert(key.clone(), new);
    }
    if oas30 {
        if let Some(example) = obj.get("example") {
            merge_example(&mut out, example);
        }
        fix_exclusive_bounds(&mut out);
        apply_nullable(&mut out);
    }
    out
}

/// 3.0 `example: v` -> `examples: [v]`, or `v` appended to the `examples` already
/// there unless they hold it. An `examples` that is no array is left as it is.
fn merge_example(obj: &mut Map<String, Value>, example: &Value) {
    let examples = obj
        .entry("examples")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(list) = examples
        && !list.contains(example)
    {
        list.push(example.clone());
    }
}

/// 3.0: `exclusiveMinimum: true` + `minimum: n` -> `exclusiveMinimum: n` (same for max).
fn fix_exclusive_bounds(obj: &mut Map<String, Value>) {
    for (flag, bound) in [
        ("exclusiveMinimum", "minimum"),
        ("exclusiveMaximum", "maximum"),
    ] {
        match obj.get(flag) {
            Some(Value::Bool(true)) => {
                obj.remove(flag);
                if let Some(n) = obj.remove(bound) {
                    obj.insert(flag.into(), n);
                }
            }
            Some(Value::Bool(false)) => {
                obj.remove(flag);
            }
            _ => {}
        }
    }
}

/// 3.0 `nullable: true` / 2.0 `x-nullable: true` -> `type: [T, "null"]`.
fn apply_nullable(obj: &mut Map<String, Value>) {
    // `x-nullable` is the Swagger 2.0 vendor spelling of the same flag.
    let flags = [obj.remove("nullable"), obj.remove("x-nullable")];
    if !flags.contains(&Some(Value::Bool(true))) {
        return;
    }
    let null = || Value::String("null".into());
    match obj.get_mut("type") {
        Some(Value::String(t)) => {
            let t = Value::String(std::mem::take(t));
            obj.insert("type".into(), Value::Array(vec![t, null()]));
        }
        Some(Value::Array(types)) => {
            if !types.contains(&null()) {
                types.push(null());
            }
        }
        _ => {
            // No `type` (e.g. a bare `$ref`): allow null alongside the schema.
            let inner = Value::Object(std::mem::take(obj));
            obj.insert(
                "anyOf".into(),
                Value::Array(vec![inner, serde_json::json!({"type": "null"})]),
            );
            return;
        }
    }
    if let Some(Value::Array(values)) = obj.get_mut("enum")
        && !values.contains(&Value::Null)
    {
        values.push(Value::Null);
    }
}

/// Keywords whose object value maps names (not keywords) to schemas.
pub(crate) const NAME_MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

/// Collect every `$ref` string found in `value`, with the JSON pointer (relative
/// to `value`) of the object holding it. Vendor extensions (`x-*` keywords)
/// are annotations and are skipped: their refs are neither rewritten by
/// [`normalize_schema`] nor resolved by anything downstream.
pub(crate) fn collect_refs<'a>(value: &'a Value, out: &mut Vec<(String, &'a str)>) {
    walk_refs(value, &mut String::new(), false, out);
}

/// Walks `value`, whose pointer is `at`. `at` is one buffer extended and
/// truncated around each child, so a pointer `String` is allocated only
/// for a collected `$ref`.
fn walk_refs<'a>(value: &'a Value, at: &mut String, names: bool, out: &mut Vec<(String, &'a str)>) {
    let len = at.len();
    match value {
        Value::Object(m) => {
            for (k, v) in m {
                let recurse_names = match (k.as_str(), v) {
                    _ if names => false,
                    ("$ref", Value::String(r)) => {
                        out.push((at.clone(), r));
                        continue;
                    }
                    ("enum" | "const" | "default" | "examples", _) => continue,
                    (k, _) if k.starts_with("x-") => continue,
                    (k, _) => NAME_MAPS.contains(&k),
                };
                at.push('/');
                for c in k.chars() {
                    match c {
                        '~' => at.push_str("~0"),
                        '/' => at.push_str("~1"),
                        c => at.push(c),
                    }
                }
                walk_refs(v, at, recurse_names, out);
                at.truncate(len);
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                // Writing to a String cannot fail.
                let _ = write!(at, "/{i}");
                walk_refs(v, at, false, out);
                at.truncate(len);
            }
        }
        _ => {}
    }
}

/// Resolve a `#/$defs/Name` ref to its definition name, if it has that shape.
pub(crate) fn defs_name(r: &str) -> Option<&str> {
    r.strip_prefix(DEFS_PREFIX)
}

/// The most body examples a response keeps ([`mb_mcm::OutputVariant::examples`]).
pub(crate) const MAX_MEDIA_EXAMPLES: usize = 4;

/// The items a list in a kept body example keeps ([`cut_lists`]).
const MAX_EXAMPLE_ITEMS: usize = 3;

/// The longest a kept body example is, as JSON text, after [`cut_lists`]; a longer
/// one is not kept.
const MAX_EXAMPLE_BYTES: usize = 16 * 1024;

/// `example` as a response keeps it: every list in it cut to its first
/// [`MAX_EXAMPLE_ITEMS`] items (what an offline answer reads of a body example is its
/// members' values and shapes, which a few items show: an issue list's `open` and
/// `closed`); `None` for a `null` example or one still longer than
/// [`MAX_EXAMPLE_BYTES`].
pub(crate) fn kept_example(example: &Value) -> Option<Value> {
    let cut = cut_lists(example);
    let size = serde_json::to_string(&cut).map_or(usize::MAX, |t| t.len());
    (!cut.is_null() && size <= MAX_EXAMPLE_BYTES).then_some(cut)
}

fn cut_lists(example: &Value) -> Value {
    match example {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(MAX_EXAMPLE_ITEMS)
                .map(cut_lists)
                .collect(),
        ),
        Value::Object(members) => Value::Object(
            members
                .iter()
                .map(|(k, v)| (k.clone(), cut_lists(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod perf {
    use super::collect_refs;
    use serde_json::{Map, Value, json};

    /// A schema tree of about `n` nodes with one `$ref` in each property.
    fn wide(n: usize) -> Value {
        let mut props = Map::new();
        for i in 0..n / 8 {
            props.insert(
                format!("p/{i}~x"),
                json!({"type": "object", "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "array", "items": [{"type": "integer"}, {"type": "number"}]},
                    "c": {"$ref": "#/$defs/C"}
                }}),
            );
        }
        json!({"type": "object", "properties": props})
    }

    /// MB-IMPORT-PERF-8: `collect_refs` over `n` and `10n` nodes. Run with
    /// `cargo test -p mockingbird-import --release --lib perf -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing harness"]
    fn perf_8_collect_refs() {
        for n in [100_000, 1_000_000] {
            let schema = wide(n);
            let t = (0..3)
                .map(|_| {
                    let start = std::time::Instant::now();
                    let mut refs = Vec::new();
                    collect_refs(&schema, &mut refs);
                    std::hint::black_box(refs);
                    start.elapsed()
                })
                .min()
                .unwrap_or_default();
            println!("PERF-8 n={n}: collect_refs {t:?}");
        }
    }

    #[test]
    fn oas30_example_joins_examples_at_every_level() {
        let schema = json!({
            "type": "object",
            "example": {"id": "a"},
            "properties": {
                "id": {"type": "string", "example": "pi_1"},
                "tags": {"type": "array", "items": {"type": "string", "example": "t"}},
                "kind": {"allOf": [{"type": "string", "example": "k"}]},
                "both": {"type": "string", "example": "b", "examples": ["a"]},
                "held": {"type": "string", "example": "a", "examples": ["a"]},
                "note": {"type": "string", "nullable": true, "example": "n"}
            }
        });
        let out = super::normalize_schema(&schema, "#/components/schemas/", true);
        assert_eq!(out.get("example"), None);
        assert_eq!(out["examples"], json!([{"id": "a"}]));
        let props = &out["properties"];
        assert_eq!(props["id"], json!({"type": "string", "examples": ["pi_1"]}));
        assert_eq!(props["tags"]["items"]["examples"], json!(["t"]));
        assert_eq!(props["kind"]["allOf"][0]["examples"], json!(["k"]));
        assert_eq!(props["both"]["examples"], json!(["a", "b"]));
        assert_eq!(props["held"]["examples"], json!(["a"]));
        assert_eq!(
            props["note"],
            json!({"type": ["string", "null"], "examples": ["n"]})
        );
    }

    #[test]
    fn collect_refs_escapes_pointer_segments() {
        let schema = json!({
            "properties": {"a/b~c": {"items": [{"$ref": "#/$defs/X"}]}},
            "allOf": [{"$ref": "#/$defs/Y"}],
            "x-skip": {"$ref": "#/$defs/Z"},
            "enum": [{"$ref": "#/$defs/E"}],
            "$defs": {"$ref": {"$ref": "#/$defs/D"}},
            "$ref": "#/$defs/R"
        });
        let mut refs = Vec::new();
        collect_refs(&schema, &mut refs);
        refs.sort();
        assert_eq!(
            refs,
            vec![
                (String::new(), "#/$defs/R"),
                ("/$defs/$ref".to_string(), "#/$defs/D"),
                ("/allOf/0".to_string(), "#/$defs/Y"),
                ("/properties/a~1b~0c/items/0".to_string(), "#/$defs/X"),
            ]
        );
    }
}
