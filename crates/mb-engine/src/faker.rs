//! Schema-driven value generation: [`Faker`] draws values that satisfy a
//! JSON Schema, used when no LLM answers and to fill what an answer lacks.

use base64::Engine as _;
use mb_mcm::{Operation, OperationKind};
use rand::{Rng, RngExt};
use serde_json::{Map, Number, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};

use dashmap::DashMap;

use crate::OperationCall;

const WORDS: &[&str] = &[
    "alpha", "bravo", "cedar", "delta", "ember", "fjord", "garnet", "harbor", "iris", "juniper",
    "kestrel", "lumen", "meadow", "nectar", "onyx", "pebble", "quartz", "raven", "sable", "tundra",
];

/// Extra levels allowed beyond `max_depth` for schemas that cannot terminate
/// by omitting optional members (for example a required self-reference).
/// Bounds the stack; the node caps below bound the total work.
const HARD_DEPTH_SLACK: usize = 32;

/// Values generated per `fake` call before every further position switches
/// to its minimal instance (cheapest branch, no optional properties,
/// `minItems` elements).
const NODE_BUDGET: usize = 10_000;

/// Values generated past [`NODE_BUDGET`] before containers are emitted
/// empty. Only reached when a schema has no finite instance (or a very large
/// minimal one); keeps the worst case linear.
const HARD_NODE_EXTRA: usize = 100_000;

/// Extra repeats drawn for an unbounded `*`, `+` or `{n,}` in a pattern.
pub const PATTERN_MAX_REPEAT: u32 = 64;

/// Most characters in a string whose schema sets no `maxLength`.
pub const UNCONSTRAINED_MAX_CHARS: usize = 64;

/// Width of the window an integer without tight bounds is drawn from.
pub const SMALL_INT_WINDOW: i64 = 100;

/// Width of the window an id-like integer (`id`, `*_id`, `*Id`) without
/// tight bounds is drawn from, starting at 1.
pub const ID_WINDOW: i64 = 1_000_000;

/// Cost of a schema with no finite instance.
const INFINITE: u64 = u64::MAX;

/// Deterministic-shape, seeded-random generator of values that satisfy a
/// JSON Schema.
pub struct Faker {
    max_depth: usize,
    hints: FakerHints,
    /// The Unix time generated moments are drawn back from; `None` reads
    /// the clock once per fake call.
    now: Option<i64>,
}

/// Prints the hint names, not their values (request values may be
/// credentials passed in a query string).
impl std::fmt::Debug for Faker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Faker")
            .field("max_depth", &self.max_depth)
            .field("hints", &self.hints.echoes.keys().collect::<Vec<_>>())
            .field("now", &self.now)
            .finish()
    }
}

/// Request values the faker copies into same-named fields of the root
/// object (`login`, `id`, `page`...); an object field takes the value in
/// its handle member (`owner` → `owner.login`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FakerHints {
    /// Field name to the value echoed into it.
    pub echoes: Map<String, Value>,
    /// Draw a nullable object as an object, short of the depth limit: the schema is
    /// what a client selected (a GraphQL query's fields), so each object in it is one
    /// the client reads. Elsewhere a nullable object stays `null` on some draws, as a
    /// REST body's `last_payment_error` or `parent` repository is.
    pub objects: bool,
    /// Member name to the values (an array) the answer's own examples give that
    /// member: an enum member of that name (drawn by its declared type) draws one of
    /// them while one is among its values. Set for a success answer, from its operation's 2xx examples.
    pub prefer: std::sync::Arc<Map<String, Value>>,
    /// Member name to the values (an array) the contract ties to errors for that
    /// member: an enum member of that name draws another of its values while one is
    /// left. Set for a success answer, from the non-2xx responses' schemas and
    /// examples.
    pub avoid: std::sync::Arc<Map<String, Value>>,
}

impl FakerHints {
    /// The call's scalar path parameters, scalar query parameters and, for
    /// a read, its body's top-level scalars (GraphQL arguments); an earlier
    /// source wins over a later one.
    pub fn from_call(op: &Operation, call: &OperationCall) -> Self {
        let mut echoes = Map::new();
        let mut add = |source: &Map<String, Value>| {
            for (k, v) in source {
                if is_scalar(v) && !echoes.contains_key(k) {
                    echoes.insert(k.clone(), v.clone());
                }
            }
        };
        add(&call.path_params);
        add(&call.query);
        if matches!(op.kind, OperationKind::Query)
            && let Some(Value::Object(body)) = &call.body
        {
            add(body);
        }
        Self {
            echoes,
            objects: op.protocol == mb_mcm::Protocol::Graphql,
            prefer: std::sync::Arc::default(),
            avoid: std::sync::Arc::default(),
        }
    }
}

fn is_scalar(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

impl Default for Faker {
    fn default() -> Self {
        Self::new(6)
    }
}

/// Per-call state: the root (for `$ref`), its minimal-cost table and the
/// number of values generated so far.
struct Ctx<'a> {
    root: &'a Value,
    costs: &'a Costs,
    generated: usize,
    /// Unix seconds generated moments are drawn back from.
    now: i64,
}

/// A `pattern` ready to draw from, with the regex its draws must match.
struct Pattern {
    generator: rand_regex::Regex,
    check: Arc<regex::Regex>,
}

/// Entries each compiled-pattern cache keeps; a full cache is emptied.
const PATTERN_CACHE_MAX: usize = 1024;

/// Compiled `pattern`s shared by every fake call, by repeat cap and source
/// text; `None` when unsupported. Compiling is a pure function of the key.
static PATTERNS: LazyLock<PatternCache> = LazyLock::new(DashMap::new);

impl Ctx<'_> {
    /// Whether `schema` has a finite instance (see [`Costs`]). Where the
    /// schema leaves a choice (an optional member, list items beyond
    /// `minItems`, a `oneOf`/`anyOf` branch, a non-null type), only positions
    /// that can terminate are generated: entering one that cannot would end
    /// at the hard limit with members missing.
    fn finite(&self, schema: &Value) -> bool {
        self.costs.of(self.root, schema) != INFINITE
    }
}

/// Compiled patterns by (repeat cap, source text).
type PatternCache = DashMap<(u32, String), Option<Arc<Pattern>>>;

/// The regexes of `pattern`s (what a draw or an echoed value must match),
/// by source text; `None` when it does not compile.
static CHECKS: LazyLock<DashMap<String, Option<Arc<regex::Regex>>>> = LazyLock::new(DashMap::new);

/// `map[key]`, computed by `make` and kept (emptying a full map first).
fn cached<K, V>(map: &DashMap<K, V>, key: K, make: impl FnOnce() -> V) -> V
where
    K: std::hash::Hash + Eq,
    V: Clone,
{
    if let Some(hit) = map.get(&key) {
        return hit.clone();
    }
    let value = make();
    if map.len() >= PATTERN_CACHE_MAX {
        map.clear();
    }
    map.insert(key, value.clone());
    value
}

/// The compiled regex of `pattern`, cached.
pub(crate) fn check_regex(pattern: &str) -> Option<Arc<regex::Regex>> {
    cached(&CHECKS, pattern.to_string(), || {
        regex::Regex::new(pattern).ok().map(Arc::new)
    })
}

/// `pattern` compiled for drawing with `max_repeat`, cached.
fn cached_pattern(pattern: &str, max_repeat: u32) -> Option<Arc<Pattern>> {
    cached(&PATTERNS, (max_repeat, pattern.to_string()), || {
        compile_pattern(pattern, max_repeat).map(Arc::new)
    })
}

impl Faker {
    /// A faker nesting at most `max_depth` levels before it generates only
    /// required members.
    #[must_use]
    pub fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            hints: FakerHints::default(),
            now: None,
        }
    }

    /// This faker, drawing dates, times and timestamps back from
    /// `unix_secs` instead of the clock, so that the same draws give the
    /// same values at any time (a seeded, reproducible run).
    #[must_use]
    pub fn with_now(mut self, unix_secs: i64) -> Self {
        self.now = Some(unix_secs);
        self
    }

    /// This faker, echoing `hints` into same-named root fields.
    #[must_use]
    pub fn with_hints(mut self, hints: FakerHints) -> Self {
        self.hints = hints;
        self
    }

    /// A value for `schema_with_defs` (a schema carrying its own `$defs`),
    /// drawn from `rng`.
    #[must_use]
    pub fn fake(&self, schema_with_defs: &Value, rng: &mut impl Rng) -> Value {
        self.fake_with_branch(schema_with_defs, None, rng)
    }

    /// Like [`Faker::fake`], but the outermost `oneOf`/`anyOf` choice is
    /// branch `branch` (modulo the branch count; counting only branches
    /// with a finite instance when some have none) instead of a random one.
    /// Callers that validate the output can try each branch in turn.
    pub fn fake_with_branch(
        &self,
        schema_with_defs: &Value,
        branch: Option<usize>,
        rng: &mut impl Rng,
    ) -> Value {
        let costs = Costs::compute(schema_with_defs);
        self.fake_with_costs(schema_with_defs, branch, &costs, rng)
    }

    /// Like [`Faker::fake_with_branch`], with the cost table precomputed by
    /// [`Costs::compute`] on the same `schema_with_defs`. Callers that fake
    /// one schema repeatedly compute it once and reuse it.
    pub fn fake_with_costs(
        &self,
        schema_with_defs: &Value,
        branch: Option<usize>,
        costs: &Costs,
        rng: &mut impl Rng,
    ) -> Value {
        self.fake_node(schema_with_defs, schema_with_defs, branch, costs, rng)
    }

    /// A value for `node`, a schema inside `root` whose `$ref`s resolve
    /// against `root`; `costs` is `root`'s table. Saves copying `root`'s
    /// `$defs` into each node faked.
    pub(crate) fn fake_node(
        &self,
        root: &Value,
        node: &Value,
        branch: Option<usize>,
        costs: &Costs,
        rng: &mut impl Rng,
    ) -> Value {
        let mut ctx = Ctx {
            root,
            costs,
            generated: 0,
            now: self.now.unwrap_or_else(|| chrono::Utc::now().timestamp()),
        };
        self.gen_value(&mut ctx, node, None, 0, branch, rng)
    }

    /// A value for `schema`; `field` is the object member it fills, if any.
    fn gen_value<R: Rng>(
        &self,
        ctx: &mut Ctx<'_>,
        schema: &Value,
        field: Option<&str>,
        depth: usize,
        branch: Option<usize>,
        rng: &mut R,
    ) -> Value {
        ctx.generated = ctx.generated.saturating_add(1);
        // Past the depth limit or the node budget, every position takes its
        // minimal instance.
        let at_limit = depth >= self.max_depth || ctx.generated > NODE_BUDGET;
        // Absolute cutoff: past it, containers are emitted empty so that even
        // an unsatisfiable required self-reference terminates. Choices avoid
        // positions with no finite instance (see `Ctx::finite`), so only a
        // schema with no valid instance at all gets here.
        let hard_limit = depth >= self.max_depth + HARD_DEPTH_SLACK || hard_exhausted(ctx);
        let pick = match branch {
            Some(i) => Pick::Forced(i),
            None if at_limit => Pick::Shallow,
            None => Pick::Random {
                objects: self.hints.objects,
            },
        };
        let flat = flatten(ctx.root, ctx.costs, schema, 0, pick, rng);
        let Some(s) = flat.as_object() else {
            // `true` accepts anything, `false` accepts nothing.
            return Value::String(word(rng));
        };

        if let Some(c) = s.get("const") {
            return c.clone();
        }
        let types = type_names(s);
        if let Some(Value::Array(options)) = s.get("enum")
            && !options.is_empty()
        {
            // Options of another type than the declared one are skipped (a
            // YAML `enum: [d, n]` reads `n` as `false`).
            let typed: Vec<&Value> = options
                .iter()
                .filter(|o| types.is_empty() || types.iter().any(|t| has_type(o, t)))
                .collect();
            if !typed.is_empty() {
                return self.enum_value(field, &typed, rng);
            }
            return options[rng.random_range(0..options.len())].clone();
        }

        let chosen = types
            .iter()
            .copied()
            .find(|t| *t != "null")
            .or(types.first().copied())
            .unwrap_or_else(|| infer_type(s));
        // A value is null only where every part of its schema admits null
        // (an `allOf`/`$ref` beside a nullable `type` may not): at the limit
        // (where a list is empty instead), and whenever its other type has
        // no finite instance.
        if chosen != "null"
            && types.contains(&"null")
            && admits_null(ctx.root, schema, 0)
            && ((at_limit && chosen != "array")
                || (matches!(chosen, "object" | "array") && !ctx.finite(&with_type(s, chosen))))
        {
            return Value::Null;
        }

        if depth == 1
            && let Some(echo) = field
                .and_then(|f| self.hints.echoes.get(f))
                .and_then(|v| echo_as(v, chosen, s))
        {
            return echo;
        }

        match chosen {
            "null" => Value::Null,
            "boolean" => Value::Bool(rng.random_bool(0.5)),
            "integer" => fake_integer(s, field, ctx.now, rng),
            "number" => fake_number(s, rng),
            "string" => Value::String(fake_string(s, ctx.now, rng)),
            "array" if hard_limit => Value::Array(Vec::new()),
            "object" if hard_limit => Value::Object(Map::new()),
            "array" => self.fake_array(ctx, s, depth, at_limit, rng),
            "object" => {
                let mut object = self.fake_object(ctx, s, depth, at_limit, rng);
                if depth == 1
                    && let Some(Value::String(name)) = field.and_then(|f| self.hints.echoes.get(f))
                {
                    name_object(&mut object, name, s, ctx.root);
                }
                object
            }
            _ => Value::String(word(rng)),
        }
    }

    fn fake_object<R: Rng>(
        &self,
        ctx: &mut Ctx<'_>,
        s: &Map<String, Value>,
        depth: usize,
        at_limit: bool,
        rng: &mut R,
    ) -> Value {
        let props = s.get("properties").and_then(Value::as_object);
        let required: Vec<&str> = s
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let count = |k: &str| s.get(k).and_then(Value::as_u64).map(|n| n as usize);
        let min = count("minProperties").unwrap_or(0);
        let max = count("maxProperties");
        let any = Value::Bool(true);
        let mut out = Map::new();
        for name in &required {
            let sub = props.and_then(|p| p.get(*name)).unwrap_or(&any);
            let sub = with_member_examples(ctx.root, s, name, sub);
            out.insert(
                (*name).to_string(),
                self.gen_value(ctx, &sub, Some(name), depth + 1, None, rng),
            );
        }
        if let Some(props) = props {
            for (name, sub) in props {
                // Re-checked per property: the budget may run out mid-object.
                if at_limit || ctx.generated >= NODE_BUDGET || max.is_some_and(|m| out.len() >= m) {
                    break;
                }
                if !out.contains_key(name) && ctx.finite(sub) {
                    let sub = with_member_examples(ctx.root, s, name, sub);
                    let value = self.gen_value(ctx, &sub, Some(name), depth + 1, None, rng);
                    out.insert(name.clone(), value);
                }
            }
        }
        // A map (no declared members, values from `patternProperties` or an
        // `additionalProperties` schema) gets one entry, as a list gets one
        // item; `minProperties` adds members to any object.
        let map_like =
            props.is_none_or(Map::is_empty) && map_value_schema(s).is_some_and(|v| ctx.finite(v));
        let wanted = if map_like && !at_limit {
            min.max(1)
        } else {
            min
        };
        let wanted = max.map_or(wanted, |m| wanted.min(m));
        if out.len() < wanted {
            self.fake_extra_members(ctx, s, &mut out, wanted, depth, rng);
        }
        Value::Object(out)
    }

    /// Adds members to `out` until it has `wanted`: keys drawn from each
    /// `patternProperties` pattern in turn (valued by its schema), else words
    /// matching no pattern and no declared property (valued by
    /// `additionalProperties`, unless it is `false`). Gives up after a bounded
    /// number of clashing draws or when the hard node budget runs out.
    fn fake_extra_members<R: Rng>(
        &self,
        ctx: &mut Ctx<'_>,
        s: &Map<String, Value>,
        out: &mut Map<String, Value>,
        wanted: usize,
        depth: usize,
        rng: &mut R,
    ) {
        let patterns: Vec<(&str, &Value)> = s
            .get("patternProperties")
            .and_then(Value::as_object)
            .map(|p| p.iter().map(|(k, v)| (k.as_str(), v)).collect())
            .unwrap_or_default();
        let any = Value::Bool(true);
        let additional = match s.get("additionalProperties") {
            Some(Value::Bool(false)) => None,
            Some(schema) => Some(schema),
            None => Some(&any),
        };
        let declared = s.get("properties").and_then(Value::as_object);
        let matches =
            |pattern: &str, key: &str| check_regex(pattern).is_some_and(|re| re.is_match(key));
        let draws = wanted.saturating_mul(2).saturating_add(EXTRA_KEY_DRAWS);
        for turn in 0..draws {
            if out.len() >= wanted || hard_exhausted(ctx) {
                break;
            }
            let from_pattern = (!patterns.is_empty())
                .then(|| turn % patterns.len())
                .and_then(|i| {
                    let (pattern, schema) = patterns[i];
                    let key = pattern_string(pattern, 1, Some(MAX_KEY_CHARS), rng)?;
                    // A key another pattern matches must satisfy both.
                    let shared = patterns
                        .iter()
                        .enumerate()
                        .any(|(j, (other, _))| j != i && matches(other, &key));
                    (!shared).then_some((key, schema))
                });
            let drawn = from_pattern.or_else(|| {
                let schema = additional?;
                let key = extra_key(rng, out.len());
                let patterned = patterns.iter().any(|(p, _)| matches(p, &key));
                (!patterned).then_some((key, schema))
            });
            let Some((key, schema)) = drawn else {
                continue;
            };
            if out.contains_key(&key) || declared.is_some_and(|d| d.contains_key(&key)) {
                continue;
            }
            let value = self.gen_value(ctx, schema, None, depth + 1, None, rng);
            out.insert(key, value);
        }
    }

    fn fake_array<R: Rng>(
        &self,
        ctx: &mut Ctx<'_>,
        s: &Map<String, Value>,
        depth: usize,
        at_limit: bool,
        rng: &mut R,
    ) -> Value {
        let count = |k: &str| s.get(k).and_then(Value::as_u64).map(|n| n as usize);
        let prefix: &[Value] = s
            .get("prefixItems")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let contains = s.get("contains");
        let (min_contains, min) = min_items(s);
        let max = count("maxItems");
        let any = Value::Bool(true);
        let items = s.get("items").unwrap_or(&any);
        let mut len = if at_limit {
            min
        } else {
            min.max(1).max(prefix.len())
        };
        // Items beyond the required ones stop at the first with no finite
        // instance.
        if let Some(stop) = (min..len).find(|&i| !ctx.finite(prefix.get(i).unwrap_or(items))) {
            len = stop;
        }
        // `items: false` closes the list after its `prefixItems`.
        if matches!(items, Value::Bool(false)) {
            len = len.min(prefix.len());
        }
        if let Some(max) = max {
            len = len.min(max);
        }
        let unique = s.get("uniqueItems").and_then(Value::as_bool) == Some(true);
        let mut out: Vec<Value> = Vec::with_capacity(len.min(NODE_BUDGET));
        for i in 0..len {
            if hard_exhausted(ctx) || (i >= min && ctx.generated >= NODE_BUDGET) {
                break;
            }
            let base = prefix.get(i).unwrap_or(items);
            // The first `minContains` items satisfy `contains` too.
            let both;
            let schema = match contains {
                Some(c) if i < min_contains => {
                    both = json!({"allOf": [c, base]});
                    &both
                }
                _ => base,
            };
            let mut candidate = self.gen_value(ctx, schema, None, depth + 1, None, rng);
            if unique {
                let mut tries = 0;
                while out.contains(&candidate) && tries < 32 && !hard_exhausted(ctx) {
                    candidate = self.gen_value(ctx, schema, None, depth + 1, None, rng);
                    tries += 1;
                }
            }
            out.push(candidate);
        }
        Value::Array(out)
    }
}

impl Faker {
    /// A value of the enum `options` of member `field`: one the hints' `prefer`
    /// gives that member, else one their `avoid` does not, else any.
    fn enum_value<R: Rng>(&self, field: Option<&str>, options: &[&Value], rng: &mut R) -> Value {
        let listed = |hints: &Map<String, Value>| {
            field
                .and_then(|f| hints.get(f))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let preferred = listed(&self.hints.prefer);
        let shown: Vec<&Value> = options
            .iter()
            .copied()
            .filter(|o| preferred.contains(o))
            .collect();
        if !shown.is_empty() {
            return shown[rng.random_range(0..shown.len())].clone();
        }
        let avoided = listed(&self.hints.avoid);
        let kept: Vec<&Value> = options
            .iter()
            .copied()
            .filter(|o| !avoided.contains(o))
            .collect();
        // A nullable enum's `null` is no success value of its own: with every other
        // value tied to errors, the draw is as before.
        let pool = if kept.iter().all(|o| o.is_null()) {
            options
        } else {
            &kept
        };
        pool[rng.random_range(0..pool.len())].clone()
    }
}

/// `sub`, the schema of member `name` of the object schema `s`, with the values the
/// object's examples (`examples`, `example`) give that member added to its own
/// examples, after them: an id's pattern is then drawn in the shape the contract
/// shows ([`like_example`]), from the first example that matches it. Only a member
/// with a pattern takes a text, and only an object member an object (for its own
/// members); `sub` stays as it is otherwise.
fn with_member_examples<'a>(
    root: &Value,
    s: &Map<String, Value>,
    name: &str,
    sub: &'a Value,
) -> std::borrow::Cow<'a, Value> {
    let given: Vec<Value> = s
        .get("examples")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(s.get("example"))
        .filter_map(|example| example.get(name))
        .filter(|v| v.is_object() || (v.is_string() && has_pattern(root, sub, 0)))
        .cloned()
        .collect();
    match given.is_empty() || !sub.is_object() {
        true => std::borrow::Cow::Borrowed(sub),
        false => std::borrow::Cow::Owned(json!({"allOf": [sub, {"examples": given}]})),
    }
}

/// Whether `schema`, or a part of it (`$ref`, `allOf`, `anyOf`, `oneOf`), declares a
/// `pattern`.
fn has_pattern(root: &Value, schema: &Value, hops: usize) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if obj.contains_key("pattern") {
        return true;
    }
    if hops > MAX_INLINE_HOPS {
        return false;
    }
    let target = obj
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| resolve_ref(root, r));
    let parts = ["allOf", "anyOf", "oneOf"]
        .iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_array))
        .flatten();
    target
        .into_iter()
        .chain(parts)
        .any(|part| has_pattern(root, part, hops + 1))
}

/// `(minContains, minItems)` of a list schema: the items a minimal instance
/// has, the first `minContains` of them also satisfying `contains`.
fn min_items(s: &Map<String, Value>) -> (usize, usize) {
    let count = |k: &str| s.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let min_contains = s
        .get("contains")
        .map_or(0, |_| count("minContains").unwrap_or(1));
    (
        min_contains,
        count("minItems").unwrap_or(0).max(min_contains),
    )
}

/// Draws allowed beyond twice the wanted member count when keys clash.
const EXTRA_KEY_DRAWS: usize = 16;

/// Most characters in a key drawn from a `patternProperties` pattern.
const MAX_KEY_CHARS: usize = 32;

/// The schema a map's values take: its first `patternProperties` schema,
/// else a schema (not a boolean) under `additionalProperties`.
fn map_value_schema(s: &Map<String, Value>) -> Option<&Value> {
    s.get("patternProperties")
        .and_then(Value::as_object)
        .and_then(|p| p.values().next())
        .or_else(|| {
            s.get("additionalProperties")
                .filter(|a| !matches!(a, Value::Bool(_)))
        })
}

/// A map key: a word, numbered once the words could run out.
fn extra_key<R: Rng>(rng: &mut R, n: usize) -> String {
    let w = word(rng);
    if n < WORDS.len() / 2 {
        w
    } else {
        format!("{w}_{n}")
    }
}

/// Members that name an object, a handle before a display name: a request
/// value echoed into an object field (`repository(owner: "octo")`, `owner:
/// {login, name}`) is its handle.
const NAME_MEMBERS: [&str; 4] = ["login", "slug", "key", "name"];

/// `object`, generated from `s` for a field a request value names, named by
/// it: the first string member of [`NAME_MEMBERS`] whose schema the value
/// fits (no `enum` or `const`, and its `format`, length and `pattern` allow
/// it; see [`echo_as`]) takes the value, so that the record read is the one
/// the request named. Otherwise `object` stays as drawn.
fn name_object(object: &mut Value, name: &str, s: &Map<String, Value>, root: &Value) {
    let Value::Object(members) = object else {
        return;
    };
    let props = s.get("properties").and_then(Value::as_object);
    let value = Value::String(name.to_string());
    for key in NAME_MEMBERS {
        if !members.get(key).is_some_and(Value::is_string) {
            continue;
        }
        let mut member = props.and_then(|p| p.get(key));
        // A member declared by reference: what it names (a few hops at most).
        for _ in 0..4 {
            match member.and_then(|m| m.get("$ref")).and_then(Value::as_str) {
                Some(reference) => member = resolve_ref(root, reference),
                None => break,
            }
        }
        let Some(member) = member.and_then(Value::as_object) else {
            continue;
        };
        if member.contains_key("enum") || member.contains_key("const") {
            continue;
        }
        if let Some(fits) = echo_as(&value, "string", member) {
            members.insert(key.to_string(), fits);
            return;
        }
    }
}

/// `value` as a `chosen`-typed instance of `s`, when it fits: strings as
/// they are (when no `format` applies and the length and pattern allow
/// them), numbers and booleans from their text.
fn echo_as(value: &Value, chosen: &str, s: &Map<String, Value>) -> Option<Value> {
    let text = match value {
        Value::String(t) => t.clone(),
        other => other.to_string(),
    };
    match chosen {
        "string" => {
            let n = text.chars().count();
            let num = |k: &str| s.get(k).and_then(Value::as_u64).map(|m| m as usize);
            let fits = !s.contains_key("format")
                && num("minLength").is_none_or(|m| n >= m)
                && num("maxLength").is_none_or(|m| n <= m)
                && s.get("pattern")
                    .and_then(Value::as_str)
                    .is_none_or(|p| check_regex(p).is_some_and(|re| re.is_match(&text)));
            fits.then_some(Value::String(text))
        }
        "integer" => text
            .parse::<i64>()
            .ok()
            .filter(|n| within(s, *n as f64))
            .map(Value::from),
        "number" => text
            .parse::<f64>()
            .ok()
            .filter(|x| within(s, *x))
            .and_then(Number::from_f64)
            .map(Value::Number),
        "boolean" => match text.as_str() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `x` meets the numeric bounds of `s` (`minimum`, `maximum`, their exclusive
/// forms and `multipleOf`), so an echoed request number never breaks them.
fn within(s: &Map<String, Value>, x: f64) -> bool {
    let num = |k: &str| s.get(k).and_then(Value::as_f64);
    num("minimum").is_none_or(|m| x >= m)
        && num("maximum").is_none_or(|m| x <= m)
        && num("exclusiveMinimum").is_none_or(|m| x > m)
        && num("exclusiveMaximum").is_none_or(|m| x < m)
        && num("multipleOf")
            .filter(|m| *m > 0.0)
            .is_none_or(|m| ((x / m) - (x / m).round()).abs() < 1e-9)
}

fn hard_exhausted(ctx: &Ctx<'_>) -> bool {
    ctx.generated > NODE_BUDGET + HARD_NODE_EXTRA
}

/// `$ref` targets inlined through `allOf` before falling back to the
/// fixed-point table (bounds `allOf` reference cycles).
const MAX_INLINE_HOPS: usize = 32;

/// Minimal instance cost (roughly, the number of values a smallest instance
/// generates) of every `$ref` target reachable from a root, computed as a
/// fixed point so that recursion is accounted for: a definition whose only
/// instances recurse forever stays infinite.
///
/// Computing it walks every definition, so callers that fake the same
/// schema repeatedly compute it once (see [`Faker::fake_with_costs`]).
pub struct Costs {
    by_ref: HashMap<String, u64>,
}

impl std::fmt::Debug for Costs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Costs")
            .field("refs", &self.by_ref.len())
            .finish_non_exhaustive()
    }
}

/// The object keywords of a schema merged across its `allOf` members (and
/// their inlined `$ref` targets), as [`flatten`] merges them for the faker.
#[derive(Default)]
struct Parts<'a> {
    props: HashMap<&'a str, Vec<&'a Value>>,
    required: Vec<&'a str>,
    /// Cost of everything other than the required members.
    extra: u64,
    /// A merged `const`/`enum` ends generation with a single value.
    terminal: bool,
    /// The largest merged `minProperties`.
    min_props: u64,
    /// Schemas members beyond the declared ones take (`patternProperties`,
    /// `additionalProperties`).
    map_values: Vec<&'a Value>,
}

thread_local! {
    /// Cost tables computed on this thread; read by
    /// [`Costs::computed_on_this_thread`].
    static COSTS_COMPUTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Costs {
    /// How many cost tables [`Costs::compute`] has built on the calling
    /// thread. Test support: lets a test check that a caller computes the
    /// table once instead of timing it. Not part of the stable API.
    #[doc(hidden)]
    pub fn computed_on_this_thread() -> u64 {
        COSTS_COMPUTED.with(std::cell::Cell::get)
    }

    /// The cost table for `root` (a schema with its `$defs` attached).
    pub fn compute(root: &Value) -> Self {
        COSTS_COMPUTED.with(|n| n.set(n.get().wrapping_add(1)));
        let mut refs = Vec::new();
        collect_refs(root, &mut refs);
        refs.sort_unstable();
        refs.dedup();
        let targets: Vec<(String, &Value)> = refs
            .into_iter()
            .filter_map(|r| resolve_ref(root, &r).map(|t| (r, t)))
            .collect();
        let index: HashMap<&str, usize> = targets
            .iter()
            .enumerate()
            .map(|(i, (r, _))| (r.as_str(), i))
            .collect();
        // dependents[j]: targets whose cost reads target j's cost.
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); targets.len()];
        for (i, (_, target)) in targets.iter().enumerate() {
            let mut deps = Vec::new();
            let mut visited = HashSet::new();
            cost_deps(root, target, false, &mut deps, &mut visited);
            deps.sort_unstable();
            deps.dedup();
            for d in deps {
                if let Some(&j) = index.get(d.as_str()) {
                    dependents[j].push(i);
                }
            }
        }
        let mut costs = Self {
            by_ref: targets.iter().map(|(r, _)| (r.clone(), INFINITE)).collect(),
        };
        // Worklist fixed point: costs only decrease from infinity, and a
        // target is re-evaluated only when a cost it reads has decreased.
        // The evaluation cap matches the round-robin bound (`n + 1` rounds
        // of `n` targets) and is not reached in practice.
        let mut queue: VecDeque<usize> = (0..targets.len()).rev().collect();
        let mut queued = vec![true; targets.len()];
        let mut budget = (targets.len() + 1).saturating_mul(targets.len());
        while let Some(i) = queue.pop_front() {
            queued[i] = false;
            if budget == 0 {
                break;
            }
            budget -= 1;
            let (r, target) = &targets[i];
            let cost = costs.of(root, target);
            if let Some(slot) = costs.by_ref.get_mut(r)
                && cost < *slot
            {
                *slot = cost;
                for &d in &dependents[i] {
                    if !queued[d] {
                        queued[d] = true;
                        queue.push_back(d);
                    }
                }
            }
        }
        costs
    }

    /// `1 +` the cost of everything a minimal instance of `schema` must
    /// contain: required properties (with `properties` and `required`
    /// merged across `allOf` members and their `$ref` targets), `minItems`
    /// elements, the cheapest `oneOf`/`anyOf` branch and the `$ref`
    /// target's current cost. Mirrors what [`Faker`] generates past its
    /// limits.
    fn of(&self, root: &Value, schema: &Value) -> u64 {
        let Some(obj) = schema.as_object() else {
            return 1;
        };
        if obj.contains_key("const")
            || matches!(obj.get("enum"), Some(Value::Array(a)) if !a.is_empty())
            || (type_names(obj).contains(&"null") && admits_null(root, schema, 0))
        {
            return 1;
        }
        let mut cost = 1u64;
        if let Some(Value::String(r)) = obj.get("$ref")
            && resolve_ref(root, r).is_some()
        {
            cost = cost.saturating_add(self.ref_cost(r));
        }
        let mut parts = Parts::default();
        self.gather(root, obj, false, 0, &mut parts);
        if parts.terminal {
            return 1;
        }
        cost = cost.saturating_add(parts.extra);
        for name in &parts.required {
            let member = match parts.props.get(name) {
                None => 1,
                Some(decls) => decls
                    .iter()
                    .fold(0u64, |acc, p| acc.saturating_add(self.of(root, p))),
            };
            cost = cost.saturating_add(member);
        }
        // Members `minProperties` asks for beyond the required ones, each
        // valued by the costliest schema extra members may take.
        let extra_members = parts.min_props.saturating_sub(parts.required.len() as u64);
        if extra_members > 0 {
            let each = parts
                .map_values
                .iter()
                .map(|v| self.of(root, v))
                .max()
                .unwrap_or(1);
            cost = cost.saturating_add(each.saturating_mul(extra_members));
        }
        cost
    }

    /// Cost of the items a minimal instance of the list `obj` has (see
    /// [`min_items`]): its `prefixItems`, then `items`, the first
    /// `minContains` of them also satisfying `contains`.
    fn elements(&self, root: &Value, obj: &Map<String, Value>) -> u64 {
        let (min_contains, min) = min_items(obj);
        if min == 0 {
            return 0;
        }
        let prefix: &[Value] = obj
            .get("prefixItems")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let leading = prefix.len().min(min);
        let mut cost = prefix[..leading]
            .iter()
            .fold(0u64, |acc, p| acc.saturating_add(self.of(root, p)));
        let item = obj.get("items").map_or(1, |i| self.of(root, i));
        cost = cost.saturating_add(item.saturating_mul((min - leading) as u64));
        if let Some(c) = obj.get("contains") {
            cost = cost.saturating_add(self.of(root, c).saturating_mul(min_contains as u64));
        }
        cost
    }

    fn ref_cost(&self, r: &str) -> u64 {
        self.by_ref.get(r).copied().unwrap_or(INFINITE)
    }

    /// Adds `obj`'s keywords to `parts`, then those of its `allOf` members.
    /// With `inline_ref`, `obj`'s own `$ref` target is merged in too (an
    /// `allOf` member's reference is part of the same object); otherwise
    /// the caller costs it from the table.
    fn gather<'a>(
        &self,
        root: &'a Value,
        obj: &'a Map<String, Value>,
        inline_ref: bool,
        hops: usize,
        parts: &mut Parts<'a>,
    ) {
        if hops > 0
            && (obj.contains_key("const")
                || matches!(obj.get("enum"), Some(Value::Array(a)) if !a.is_empty()))
        {
            parts.terminal = true;
        }
        if inline_ref
            && let Some(Value::String(r)) = obj.get("$ref")
            && let Some(target) = resolve_ref(root, r)
        {
            match target.as_object() {
                Some(t) if hops < MAX_INLINE_HOPS => self.gather(root, t, true, hops + 1, parts),
                Some(_) => parts.extra = parts.extra.saturating_add(self.ref_cost(r)),
                None => {}
            }
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(Value::Array(branches)) = obj.get(key)
                && let Some(min) = branches.iter().map(|b| self.of(root, b)).min()
            {
                parts.extra = parts.extra.saturating_add(min);
            }
        }
        parts.extra = parts.extra.saturating_add(self.elements(root, obj));
        if let Some(n) = obj.get("minProperties").and_then(Value::as_u64) {
            parts.min_props = parts.min_props.max(n);
        }
        if let Some(Value::Object(patterns)) = obj.get("patternProperties") {
            parts.map_values.extend(patterns.values());
        }
        if let Some(additional) = obj.get("additionalProperties")
            && !matches!(additional, Value::Bool(false))
        {
            parts.map_values.push(additional);
        }
        if let Some(Value::Object(props)) = obj.get("properties") {
            for (name, sub) in props {
                parts.props.entry(name.as_str()).or_default().push(sub);
            }
        }
        if let Some(Value::Array(required)) = obj.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !parts.required.contains(&name) {
                    parts.required.push(name);
                }
            }
        }
        if let Some(Value::Array(all)) = obj.get("allOf") {
            for member in all.iter().filter_map(Value::as_object) {
                self.gather(root, member, true, hops + 1, parts);
            }
        }
    }
}

/// Every `$ref` whose table cost [`Costs::of`] may read while costing
/// `value`: all references inside it, plus those inside the targets it
/// inlines through `allOf` (see [`Costs::gather`]).
fn cost_deps(
    root: &Value,
    value: &Value,
    inline_ref: bool,
    out: &mut Vec<String>,
    visited: &mut HashSet<String>,
) {
    match value {
        Value::Object(obj) => {
            if inline_ref
                && let Some(Value::String(r)) = obj.get("$ref")
                && visited.insert(r.clone())
                && let Some(target) = resolve_ref(root, r)
            {
                cost_deps(root, target, true, out, visited);
            }
            for (k, v) in obj {
                match (k.as_str(), v) {
                    ("$ref", Value::String(r)) => out.push(r.clone()),
                    ("allOf", Value::Array(members)) => {
                        for m in members {
                            cost_deps(root, m, true, out, visited);
                        }
                    }
                    _ => cost_deps(root, v, false, out, visited),
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                cost_deps(root, v, false, out, visited);
            }
        }
        _ => {}
    }
}

fn collect_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(obj) => {
            for (k, v) in obj {
                match (k.as_str(), v) {
                    ("$ref", Value::String(r)) => out.push(r.clone()),
                    _ => collect_refs(v, out),
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_refs(v, out);
            }
        }
        _ => {}
    }
}

fn type_names(s: &Map<String, Value>) -> Vec<&str> {
    s.get("type").map(type_list).unwrap_or_default()
}

/// The type names a `type` keyword's value lists.
fn type_list(t: &Value) -> Vec<&str> {
    match t {
        Value::String(t) => vec![t.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Whether `value` is an instance of the JSON Schema type `name`.
fn has_type(value: &Value, name: &str) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_f64().is_some_and(|f| f.fract() == 0.0),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

/// Whether `null` satisfies `schema`: its `type`, `const` and `enum`, its
/// `$ref` target and every `allOf` member allow it, and so does some
/// `oneOf`/`anyOf` branch. `false` past [`MAX_INLINE_HOPS`] references.
fn admits_null(root: &Value, schema: &Value, hops: usize) -> bool {
    let Some(obj) = schema.as_object() else {
        return schema.as_bool() != Some(false);
    };
    if hops > MAX_INLINE_HOPS
        || (obj.contains_key("type") && !type_names(obj).contains(&"null"))
        || obj.get("const").is_some_and(|c| !c.is_null())
        || matches!(obj.get("enum"), Some(Value::Array(a)) if !a.iter().any(Value::is_null))
    {
        return false;
    }
    if let Some(Value::String(r)) = obj.get("$ref")
        && let Some(target) = resolve_ref(root, r)
        && !admits_null(root, target, hops + 1)
    {
        return false;
    }
    if let Some(Value::Array(all)) = obj.get("allOf")
        && !all.iter().all(|m| admits_null(root, m, hops + 1))
    {
        return false;
    }
    ["oneOf", "anyOf"].iter().all(|key| match obj.get(*key) {
        Some(Value::Array(branches)) if !branches.is_empty() => {
            branches.iter().any(|b| admits_null(root, b, hops + 1))
        }
        _ => true,
    })
}

/// `s` with its `type` narrowed to `name`.
fn with_type(s: &Map<String, Value>, name: &str) -> Value {
    let mut narrowed = s.clone();
    narrowed.insert("type".into(), Value::String(name.into()));
    Value::Object(narrowed)
}

fn infer_type(s: &Map<String, Value>) -> &'static str {
    let has = |keys: &[&str]| keys.iter().any(|k| s.contains_key(*k));
    if has(&[
        "properties",
        "required",
        "additionalProperties",
        "patternProperties",
        "minProperties",
        "maxProperties",
    ]) {
        "object"
    } else if has(&[
        "items",
        "prefixItems",
        "contains",
        "minItems",
        "maxItems",
        "uniqueItems",
    ]) {
        "array"
    } else if has(&[
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
    ]) {
        "number"
    } else {
        "string"
    }
}

/// How [`flatten`] chooses among `oneOf`/`anyOf` branches.
#[derive(Clone, Copy)]
enum Pick {
    /// This branch index (modulo the branch count).
    Forced(usize),
    /// A uniformly random branch; with `objects` ([`FakerHints::objects`]), a nullable
    /// object's object branch.
    Random { objects: bool },
    /// The branch with the smallest minimal-instance cost (see [`Costs`]),
    /// so that recursion past the limits converges on a finite instance.
    Shallow,
}

/// Resolve `$ref` (against the root's `$defs`), and merge `allOf` and one
/// `oneOf`/`anyOf` branch (chosen by `pick`) into a single schema object.
fn flatten<R: Rng>(
    root: &Value,
    costs: &Costs,
    schema: &Value,
    hops: usize,
    pick: Pick,
    rng: &mut R,
) -> Value {
    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };
    if hops > 64 {
        return Value::Object(Map::new());
    }
    let mut out = Map::new();
    let mut extras: Vec<Value> = Vec::new();

    if let Some(Value::String(r)) = obj.get("$ref")
        && let Some(target) = resolve_ref(root, r)
    {
        extras.push(flatten(root, costs, target, hops + 1, pick, rng));
    }
    if let Some(Value::Array(all)) = obj.get("allOf") {
        for sub in all {
            extras.push(flatten(root, costs, sub, hops + 1, pick, rng));
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(branches)) = obj.get(key)
            && !branches.is_empty()
        {
            // A nullable list takes its list branch: lists are never null. For a
            // client's selection (`FakerHints::objects`), short of the limit (where
            // `Shallow` takes the cheapest branch, so recursion ends), a nullable
            // object takes its object branch when it has a finite instance: the client
            // reading it (a GraphQL `repository { name }`, an `owner`) gets one, as
            // the API would answer for a record that exists.
            let has_list = branches.iter().any(|b| is_array_schema(root, b));
            let has_object = matches!(pick, Pick::Random { objects: true })
                && branches
                    .iter()
                    .any(|b| is_object_schema(root, b) && costs.of(root, b) != INFINITE);
            let mut eligible: Vec<usize> = (0..branches.len())
                .filter(|i| !((has_list || has_object) && is_null_schema(&branches[*i])))
                .collect();
            // An id or the record it names (an expandable reference) is drawn as the
            // id: an API answers the object only when the request asks to expand it,
            // and the read that does puts the record there itself.
            if !has_object && is_reference_choice(root, branches) {
                eligible.retain(|i| !is_object_schema(root, &branches[*i]));
            }
            // Branches with no finite instance are taken only when every
            // branch is one.
            let finite: Vec<usize> = eligible
                .iter()
                .copied()
                .filter(|i| costs.of(root, &branches[*i]) != INFINITE)
                .collect();
            if !finite.is_empty() {
                eligible = finite;
            }
            let index = match pick {
                Pick::Forced(i) if eligible.len() < branches.len() => eligible[i % eligible.len()],
                Pick::Forced(i) => i % branches.len(),
                Pick::Random { .. } => eligible[rng.random_range(0..eligible.len())],
                Pick::Shallow => eligible
                    .iter()
                    .copied()
                    .min_by_key(|i| costs.of(root, &branches[*i]))
                    .unwrap_or(0),
            };
            extras.push(flatten(root, costs, &branches[index], hops + 1, pick, rng));
        }
    }

    for (k, v) in obj {
        if !matches!(k.as_str(), "$ref" | "allOf" | "oneOf" | "anyOf" | "$defs") {
            out.insert(k.clone(), v.clone());
        }
    }
    for extra in extras {
        let Value::Object(extra) = extra else {
            continue;
        };
        for (k, v) in extra {
            merge_keyword(&mut out, k, v);
        }
    }
    Value::Object(out)
}

/// Whether `schema` (through `$ref`s) is an object: `type: object`, `properties`, an
/// `allOf` with an object part, or a union whose every branch is one (a GraphQL
/// interface such as `RepositoryOwner`).
fn is_object_schema(root: &Value, schema: &Value) -> bool {
    fn object(root: &Value, schema: &Value, hops: usize) -> bool {
        if hops > 8 {
            return false;
        }
        let schema = match schema.get("$ref").and_then(Value::as_str) {
            Some(r) => resolve_ref(root, r).unwrap_or(schema),
            None => schema,
        };
        let Some(obj) = schema.as_object() else {
            return false;
        };
        if obj.contains_key("properties") || type_names(obj) == ["object"] {
            return true;
        }
        // An `allOf` composite (OpenAPI inheritance) is one when a part is.
        if obj
            .get("allOf")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|p| object(root, p, hops + 1)))
        {
            return true;
        }
        ["anyOf", "oneOf"].iter().any(|k| {
            obj.get(*k)
                .and_then(Value::as_array)
                .is_some_and(|b| !b.is_empty() && b.iter().all(|b| object(root, b, hops + 1)))
        })
    }
    object(root, schema, 0)
}

/// Whether `schema` (through one `$ref`) is a list: `type: array` or `items`.
fn is_array_schema(root: &Value, schema: &Value) -> bool {
    let schema = match schema.get("$ref").and_then(Value::as_str) {
        Some(r) => resolve_ref(root, r).unwrap_or(schema),
        None => schema,
    };
    let Some(obj) = schema.as_object() else {
        return false;
    };
    obj.contains_key("items") || type_names(obj) == ["array"]
}

/// Whether `branches` are an id or the record it names: a text branch, and every other
/// branch but `null` an object that declares an `id` member (Stripe's `customer`:
/// `anyOf [string, $ref customer]`).
fn is_reference_choice(root: &Value, branches: &[Value]) -> bool {
    let resolved = |b: &'_ Value| -> Option<Map<String, Value>> {
        let b = match b.get("$ref").and_then(Value::as_str) {
            Some(r) => resolve_ref(root, r)?,
            None => b,
        };
        b.as_object().cloned()
    };
    let mut text = false;
    let mut records = false;
    for branch in branches {
        if is_null_schema(branch) {
            continue;
        }
        let Some(obj) = resolved(branch) else {
            return false;
        };
        if type_names(&obj) == ["string"] && !obj.contains_key("properties") {
            text = true;
        } else if obj
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key("id"))
        {
            records = true;
        } else {
            return false;
        }
    }
    text && records
}

/// Whether `schema` admits only `null`.
fn is_null_schema(schema: &Value) -> bool {
    schema
        .as_object()
        .is_some_and(|obj| type_names(obj) == ["null"])
}

fn merge_keyword(out: &mut Map<String, Value>, key: String, value: Value) {
    match (key.as_str(), out.get_mut(&key), &value) {
        ("properties", Some(Value::Object(existing)), Value::Object(incoming)) => {
            // A property declared on both sides must satisfy both (e.g. a
            // base `petType: string` narrowed by a branch to `const: cat`).
            for (k, v) in incoming {
                match existing.get_mut(k) {
                    None => {
                        existing.insert(k.clone(), v.clone());
                    }
                    Some(current) if current != v => {
                        let both = json!({"allOf": [current.clone(), v.clone()]});
                        *current = both;
                    }
                    Some(_) => {}
                }
            }
        }
        // A value must have a type both sides allow (a nullable `type`
        // beside the chosen `null` branch is null). Contradicting types
        // keep the first.
        ("type", Some(existing), _) => {
            let theirs = type_list(&value);
            let both: Vec<&str> = type_list(existing)
                .into_iter()
                .filter_map(|t| match t {
                    _ if theirs.contains(&t) => Some(t),
                    "number" | "integer"
                        if theirs.contains(&"number") || theirs.contains(&"integer") =>
                    {
                        Some("integer")
                    }
                    _ => None,
                })
                .collect();
            let merged = match both.as_slice() {
                [] => None,
                [one] => Some(Value::String((*one).to_string())),
                many => Some(Value::Array(
                    many.iter()
                        .map(|t| Value::String((*t).to_string()))
                        .collect(),
                )),
            };
            if let Some(merged) = merged {
                *existing = merged;
            }
        }
        // Examples add up: the first part's first (a member's own, then those its
        // object's examples give it).
        ("examples", Some(Value::Array(existing)), Value::Array(incoming)) => {
            for v in incoming {
                if !existing.contains(v) {
                    existing.push(v.clone());
                }
            }
        }
        ("required", Some(Value::Array(existing)), Value::Array(incoming)) => {
            for v in incoming {
                if !existing.contains(v) {
                    existing.push(v.clone());
                }
            }
        }
        (_, Some(_), _) => {}
        _ => {
            out.insert(key, value);
        }
    }
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    root.pointer(pointer)
}

fn word<R: Rng>(rng: &mut R) -> String {
    WORDS[rng.random_range(0..WORDS.len())].to_string()
}

fn fake_string<R: Rng>(s: &Map<String, Value>, now: i64, rng: &mut R) -> String {
    match s.get("format").and_then(Value::as_str) {
        Some("uuid") => {
            let mut bytes = [0u8; 16];
            rng.fill(&mut bytes[..]);
            return uuid::Builder::from_random_bytes(bytes)
                .into_uuid()
                .to_string();
        }
        Some("date-time") => {
            return random_datetime(now, rng).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        }
        Some("date") => return random_datetime(now, rng).format("%Y-%m-%d").to_string(),
        Some("email") => return format!("{}@example.com", word(rng)),
        Some("uri") => return format!("https://example.com/{}", word(rng)),
        Some("uri-reference") => return format!("/{}/{}", word(rng), word(rng)),
        Some("hostname") => return format!("{}.example.com", word(rng)),
        Some("ipv4") => {
            return (0..4)
                .map(|_| rng.random_range(0..=255u8).to_string())
                .collect::<Vec<_>>()
                .join(".");
        }
        Some("ipv6") => {
            return (0..8)
                .map(|_| format!("{:04x}", rng.random_range(0..=u16::MAX)))
                .collect::<Vec<_>>()
                .join(":");
        }
        Some("int64") => return rng.random_range(-1_000_000_i64..1_000_000).to_string(),
        Some("uint64") => return rng.random_range(0_u64..1_000_000).to_string(),
        Some("byte") => {
            let mut bytes = vec![0u8; rng.random_range(4..17usize)];
            rng.fill(&mut bytes[..]);
            return base64::engine::general_purpose::STANDARD.encode(bytes);
        }
        Some("time") => return random_datetime(now, rng).format("%H:%M:%SZ").to_string(),
        Some("duration") => {
            return format!(
                "PT{}H{}M{}S",
                rng.random_range(0..24u8),
                rng.random_range(0..60u8),
                rng.random_range(0..60u8)
            );
        }
        Some("proto-duration") => {
            let secs = rng.random_range(0..86_400u32);
            return if rng.random_bool(0.5) {
                format!("{secs}s")
            } else {
                format!("{secs}.{:03}s", rng.random_range(0..1000u16))
            };
        }
        Some("hex") => {
            let len = rng.random_range(1..17usize);
            return (0..len)
                .map(|_| format!("{:02x}", rng.random_range(0..=255u8)))
                .collect();
        }
        _ => {}
    }
    let min = s.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
    if let Some(pattern) = s.get("pattern").and_then(Value::as_str) {
        let declared_max = s
            .get("maxLength")
            .and_then(Value::as_u64)
            .map(|m| m as usize);
        if let Some(out) = example_string(s, pattern, min, declared_max, rng) {
            return out;
        }
        if let Some(out) = pattern_string(pattern, min, declared_max, rng) {
            return out;
        }
        if let Some(lit) = fixed_literal(pattern) {
            return lit;
        }
    }
    let max = Some(
        s.get("maxLength")
            .and_then(Value::as_u64)
            .map_or(UNCONSTRAINED_MAX_CHARS, |m| m as usize)
            .max(min),
    );
    let mut out = word(rng);
    let mut len = out.chars().count();
    if len < min {
        out.reserve(min - len);
        while len < min {
            out.push(char::from(b'a' + rng.random_range(0..26u8)));
            len += 1;
        }
    }
    if let Some(max) = max
        && len > max
    {
        out = out.chars().take(max).collect();
    }
    out
}

/// A moment in the 30 days before `now` (Unix seconds), mostly in the
/// last 3: generated records read as recent activity.
fn random_datetime<R: Rng>(now: i64, rng: &mut R) -> chrono::DateTime<chrono::Utc> {
    let window = if rng.random_bool(0.7) {
        3 * 86_400
    } else {
        30 * 86_400
    };
    let secs = now - rng.random_range(0..window);
    chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default()
}

/// Whether an integer member holds a Unix timestamp (`created`,
/// `updated_at`, `expires_at`, `timestamp`).
pub(crate) fn timestamp_field(field: &str) -> bool {
    let f = field.to_ascii_lowercase();
    ["created", "updated", "timestamp", "date"].contains(&f.as_str())
        || f.ends_with("_at")
        || f.ends_with("_time")
        || f.ends_with("_date")
        || f.ends_with("timestamp")
        || (field.ends_with("At") && field.len() > 2)
}

/// A string matching `pattern` with `min..=max` characters, drawn by
/// `rand_regex`; `None` when the pattern is unsupported (lookaround,
/// backreferences) or no draw fits.
fn pattern_string<R: Rng>(
    pattern: &str,
    min: usize,
    max: Option<usize>,
    rng: &mut R,
) -> Option<String> {
    // With a `maxLength`, unbounded repeats are first drawn short (a quarter
    // of it), then up to the full length.
    let repeats = match max {
        Some(m) => {
            let full = u32::try_from(m).unwrap_or(u32::MAX).min(PATTERN_MAX_REPEAT);
            vec![(full / 4).max(1), full.max(1)]
        }
        None => vec![PATTERN_MAX_REPEAT],
    };
    for repeat in repeats {
        let compiled = cached_pattern(pattern, repeat)?;
        let found = (0..PATTERN_DRAWS).find_map(|_| {
            let drawn: Result<String, std::string::FromUtf8Error> =
                rand::distr::Distribution::sample(&compiled.generator, rng);
            let drawn = drawn.ok()?;
            let n = drawn.chars().count();
            let fits = n >= min && max.is_none_or(|m| n <= m) && compiled.check.is_match(&drawn);
            fits.then_some(drawn)
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Draws tried for a string matching its pattern.
const PATTERN_DRAWS: usize = 8;

/// A string matching `pattern` in the shape of the first example `s` gives of itself
/// (`example`, then `examples`: a member's own, then those its object's examples give
/// it, [`with_member_examples`]) that matches it with `min..=max` characters: see
/// [`like_example`]. `None` when it gives no such example, or no draw of its shape is.
fn example_string<R: Rng>(
    s: &Map<String, Value>,
    pattern: &str,
    min: usize,
    max: Option<usize>,
    rng: &mut R,
) -> Option<String> {
    if !s.contains_key("examples") && !s.contains_key("example") {
        return None;
    }
    let check = check_regex(pattern)?;
    s.get("example")
        .into_iter()
        .chain(
            s.get("examples")
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        )
        .filter_map(Value::as_str)
        .find(|e| {
            let n = e.chars().count();
            n >= min && max.is_none_or(|m| n <= m) && check.is_match(e)
        })
        .and_then(|example| like_example(pattern, example, rng))
}

/// A string matching `pattern` drawn in the shape of `example` (which matches it):
/// the literal the pattern starts it with is kept (of an alternation, the alternative
/// the example takes: `SM` of `^(SM|MM)[0-9a-f]{32}$` for `SM0a…`), and so is every
/// character the pattern holds fixed where it stands; each other letter or digit is
/// drawn among the digits and letters of its own case (a digit among the digits and
/// the one letter case the example's drawn part shows, if just one) that the pattern
/// takes in its place. So lowercase hex stays lowercase hex, at the example's length.
/// `None` when the example does not match, the shape leaves under a billion draws
/// (too few to tell apart, as [`EXAMPLE_MIN_DRAWS`] says), or no draw matches the
/// whole pattern.
fn like_example<R: Rng>(pattern: &str, example: &str, rng: &mut R) -> Option<String> {
    let check = check_regex(pattern)?;
    let slots = example_slots(pattern, example)?;
    (0..PATTERN_DRAWS).find_map(|_| {
        let drawn: String = slots
            .iter()
            .filter_map(|slot| slot.get(rng.random_range(0..slot.len())).copied())
            .collect();
        check.is_match(&drawn).then_some(drawn)
    })
}

/// The characters each position of a draw in `example`'s shape takes (see
/// [`like_example`]), cached by pattern and example; `None` when the example does not
/// match or the shape is too narrow.
fn example_slots(pattern: &str, example: &str) -> Option<Arc<Vec<Vec<char>>>> {
    cached(
        &EXAMPLE_SLOTS,
        (pattern.to_string(), example.to_string()),
        || compute_slots(pattern, example).map(Arc::new),
    )
}

/// Draws an example's shape must leave, at least, for it to be taken: a billion, so a
/// session's minted ids stay its own (as an id shape's, in mb-protocols).
const EXAMPLE_MIN_DRAWS: f64 = 1e9;

/// Longest example whose shape is drawn.
const EXAMPLE_MAX_CHARS: usize = 256;

/// Each position's characters for drawing in `example`'s shape, by source text of
/// the pattern and the example.
static EXAMPLE_SLOTS: LazyLock<SlotCache> = LazyLock::new(DashMap::new);

/// Each position's characters of an example's shape, by (pattern, example).
type SlotCache = DashMap<(String, String), Option<Arc<Vec<Vec<char>>>>>;

fn compute_slots(pattern: &str, example: &str) -> Option<Vec<Vec<char>>> {
    let check = check_regex(pattern)?;
    let chars: Vec<char> = example.chars().collect();
    if chars.len() > EXAMPLE_MAX_CHARS || !check.is_match(example) {
        return None;
    }
    // The literal the pattern starts with: of its alternatives, the longest the
    // example starts with. A class is never expanded into literals (`[0-9]` is drawn,
    // not taken from the example); an alternation of literals is.
    let kept = regex_syntax::ParserBuilder::new()
        .build()
        .parse(pattern)
        .ok()
        .and_then(|hir| {
            let seq = regex_syntax::hir::literal::Extractor::new()
                .limit_class(1)
                .extract(&hir);
            seq.literals().map(|lits| {
                lits.iter()
                    .filter_map(|l| std::str::from_utf8(l.as_bytes()).ok())
                    .filter(|l| example.starts_with(l))
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
            })
        })
        .unwrap_or(0);
    let rest = chars.get(kept..)?;
    let lower = rest.iter().any(char::is_ascii_lowercase);
    let upper = rest.iter().any(char::is_ascii_uppercase);
    let digits = || '0'..='9';
    let mut slots = Vec::with_capacity(chars.len());
    let mut draws = 1.0_f64;
    for (i, &c) in chars.iter().enumerate() {
        let candidates: Vec<char> = match c {
            _ if i < kept => Vec::new(),
            'a'..='z' => digits().chain('a'..='z').collect(),
            'A'..='Z' => digits().chain('A'..='Z').collect(),
            '0'..='9' if lower && !upper => digits().chain('a'..='z').collect(),
            '0'..='9' if upper && !lower => digits().chain('A'..='Z').collect(),
            '0'..='9' => digits().collect(),
            _ => Vec::new(),
        };
        // A character stands where the pattern takes it in the example's place.
        let mut probe = chars.clone();
        let mut slot: Vec<char> = candidates
            .into_iter()
            .filter(|&o| {
                probe[i] = o;
                o == c || check.is_match(&probe.iter().collect::<String>())
            })
            .collect();
        if slot.is_empty() {
            slot.push(c);
        }
        draws *= slot.len() as f64;
        slots.push(slot);
    }
    (draws >= EXAMPLE_MIN_DRAWS).then_some(slots)
}

fn compile_pattern(pattern: &str, max_repeat: u32) -> Option<Pattern> {
    let check = check_regex(pattern)?;
    let body = pattern.strip_prefix('^').unwrap_or(pattern);
    let body = match body.strip_suffix('$') {
        // An escaped `\$` is a literal dollar sign.
        Some(rest) if !rest.ends_with('\\') || rest.ends_with("\\\\") => rest,
        _ => body,
    };
    // ASCII first, so `\d` and `\w` draw readable characters.
    let ascii = regex_syntax::ParserBuilder::new()
        .unicode(false)
        .utf8(true)
        .build()
        .parse(body)
        .ok()
        .and_then(|hir| rand_regex::Regex::with_hir(hir, max_repeat).ok());
    // A pattern the ASCII parse refuses (`.` or `[^/]` can match bytes that
    // are not UTF-8, `\p{L}` needs Unicode) is parsed with Unicode and each
    // class narrowed to readable ASCII, so draws stay printable.
    let generator = match ascii {
        Some(g) => g,
        None => {
            let hir = regex_syntax::ParserBuilder::new()
                .build()
                .parse(body)
                .ok()?;
            rand_regex::Regex::with_hir(readable(hir), max_repeat).ok()?
        }
    };
    Some(Pattern { generator, check })
}

/// `hir` with every class narrowed to readable ASCII where it has some: a
/// broad class (`.`, `[^/]`, `\S`) that holds every ASCII letter and digit
/// draws only those, any other keeps its printable ASCII part, and a class
/// with none keeps its members. Each draw is still a match of `hir`.
fn readable(hir: regex_syntax::hir::Hir) -> regex_syntax::hir::Hir {
    use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind};
    let set = |ranges: &[(char, char)]| {
        ClassUnicode::new(ranges.iter().map(|&(a, b)| ClassUnicodeRange::new(a, b)))
    };
    match hir.into_kind() {
        HirKind::Class(Class::Unicode(class)) => {
            let alnum = set(&[('0', '9'), ('A', 'Z'), ('a', 'z')]);
            let mut printable = class.clone();
            printable.intersect(&set(&[(' ', '~')]));
            let mut narrowed = printable.clone();
            narrowed.intersect(&alnum);
            let pick = if narrowed == alnum {
                narrowed
            } else if printable.ranges().is_empty() {
                class
            } else {
                printable
            };
            Hir::class(Class::Unicode(pick))
        }
        HirKind::Repetition(mut rep) => {
            rep.sub = Box::new(readable(*rep.sub));
            Hir::repetition(rep)
        }
        HirKind::Capture(mut cap) => {
            cap.sub = Box::new(readable(*cap.sub));
            Hir::capture(cap)
        }
        HirKind::Concat(subs) => Hir::concat(subs.into_iter().map(readable).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.into_iter().map(readable).collect()),
        HirKind::Class(class) => Hir::class(class),
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(lit) => Hir::literal(lit.0),
        HirKind::Look(look) => Hir::look(look),
    }
}

/// A pattern that is just a literal (optionally anchored) can be satisfied
/// verbatim; anything else is ignored.
fn fixed_literal(pattern: &str) -> Option<String> {
    let body = pattern.strip_prefix('^').unwrap_or(pattern);
    let body = body.strip_suffix('$').unwrap_or(body);
    let is_literal = !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ' | ':' | '/' | '@'));
    is_literal.then(|| body.to_string())
}

struct Bounds {
    lo: f64,
    hi: f64,
    lo_exclusive: bool,
    hi_exclusive: bool,
}

fn bounds(s: &Map<String, Value>) -> Bounds {
    let num = |k: &str| s.get(k).and_then(Value::as_f64);
    let (mut lo, mut lo_exclusive) = (num("minimum"), false);
    if let Some(x) = num("exclusiveMinimum")
        && lo.is_none_or(|l| x >= l)
    {
        lo = Some(x);
        lo_exclusive = true;
    }
    let (mut hi, mut hi_exclusive) = (num("maximum"), false);
    if let Some(x) = num("exclusiveMaximum")
        && hi.is_none_or(|h| x <= h)
    {
        hi = Some(x);
        hi_exclusive = true;
    }
    let (lo, hi) = match (lo, hi) {
        (Some(l), Some(h)) => (l, h),
        (Some(l), None) => (l, l + 1000.0),
        (None, Some(h)) => (h - 1000.0, h),
        (None, None) => (0.0, 1000.0),
    };
    Bounds {
        lo,
        hi,
        lo_exclusive,
        hi_exclusive,
    }
}

/// Field names whose integers are counts: small and non-negative.
const COUNT_SUFFIXES: [&str; 8] = [
    "count", "total", "size", "length", "page", "pages", "limit", "offset",
];

/// An integer within the declared bounds. Without tight bounds (missing,
/// wider than 10 000, or at the 32-bit limits) and for count-like fields,
/// it comes from a small non-negative window instead.
fn fake_integer<R: Rng>(
    s: &Map<String, Value>,
    field: Option<&str>,
    now: i64,
    rng: &mut R,
) -> Value {
    let num = |k: &str| s.get(k).and_then(Value::as_f64);
    let mut lo = num("minimum").map(f64::ceil);
    if let Some(x) = num("exclusiveMinimum") {
        let x = x.floor() + 1.0;
        lo = Some(lo.map_or(x, |l| l.max(x)));
    }
    let mut hi = num("maximum").map(f64::floor);
    if let Some(x) = num("exclusiveMaximum") {
        let x = x.ceil() - 1.0;
        hi = Some(hi.map_or(x, |h| h.min(x)));
    }
    // Unix seconds, unless the bounds rule recent ones out.
    if field.is_some_and(timestamp_field) {
        let secs = random_datetime(now, rng).timestamp() as f64;
        if lo.is_none_or(|l| l <= secs) && hi.is_none_or(|h| h >= secs) {
            return Value::from(secs as i64);
        }
    }
    const I32_MIN: f64 = -2_147_483_648.0;
    const I32_MAX: f64 = 2_147_483_647.0;
    let window = SMALL_INT_WINDOW as f64;
    let huge = match (lo, hi) {
        (Some(l), Some(h)) => h - l > 10_000.0 || l <= I32_MIN || h >= I32_MAX,
        _ => true,
    };
    let id_like = field.is_some_and(|f| {
        f.eq_ignore_ascii_case("id") || f.ends_with("_id") || f.ends_with("Id") || f.ends_with("ID")
    });
    // Identifiers keep a wide positive range: a small window would make
    // ids collide.
    if huge && id_like {
        let base = lo.unwrap_or(1.0).max(1.0);
        let top = hi.unwrap_or(f64::INFINITY).min(base + ID_WINDOW as f64);
        if top >= base {
            let span = (top - base) as i64;
            return Value::from(base as i64 + rng.random_range(0..=span));
        }
    }
    let county = field.is_some_and(|f| {
        let f = f.to_ascii_lowercase();
        COUNT_SUFFIXES.iter().any(|suffix| f.ends_with(suffix))
    });
    let wide = match (lo, hi) {
        (Some(l), Some(h)) => h - l > window,
        _ => true,
    };
    let (w_lo, w_hi) = if huge || (county && wide) {
        let base = lo.unwrap_or(0.0).max(0.0);
        match hi {
            Some(h) if h < base => (lo.map_or(h - window, |l| l.max(h - window)), h),
            Some(h) => (base, h.min(base + window)),
            None => (base, base + window),
        }
    } else {
        (lo.unwrap_or(0.0), hi.unwrap_or(0.0))
    };
    let step = s
        .get("multipleOf")
        .and_then(Value::as_f64)
        .filter(|m| *m > 0.0)
        .unwrap_or(1.0);
    // Candidate multiples k*step within the window.
    let k_lo = (w_lo / step).ceil();
    let k_hi = (w_hi / step).floor();
    let k = if k_hi >= k_lo {
        let span = (k_hi - k_lo) as i64;
        k_lo + rng.random_range(0..=span) as f64
    } else {
        k_lo
    };
    Value::from((k * step) as i64)
}

fn fake_number<R: Rng>(s: &Map<String, Value>, rng: &mut R) -> Value {
    let b = bounds(s);
    let multiple = s
        .get("multipleOf")
        .and_then(Value::as_f64)
        .filter(|m| *m > 0.0);
    let inside = |x: f64| {
        (x > b.lo || (x == b.lo && !b.lo_exclusive)) && (x < b.hi || (x == b.hi && !b.hi_exclusive))
    };
    let value = if let Some(m) = multiple {
        let mut k_lo = (b.lo / m).ceil();
        if b.lo_exclusive && k_lo * m <= b.lo {
            k_lo += 1.0;
        }
        let mut k_hi = (b.hi / m).floor();
        if b.hi_exclusive && k_hi * m >= b.hi {
            k_hi -= 1.0;
        }
        let k_hi = k_hi.min(k_lo + 1000.0);
        let k = if k_hi >= k_lo {
            k_lo + rng.random_range(0..=((k_hi - k_lo) as i64)) as f64
        } else {
            k_lo
        };
        round_to(k * m, 10)
    } else {
        let u: f64 = rng.random_range(0.0..=1.0);
        let candidate = round_to(b.lo + (b.hi - b.lo) * u, 2);
        if inside(candidate) {
            candidate
        } else {
            (b.lo + b.hi) / 2.0
        }
    };
    Number::from_f64(value).map_or_else(|| json!(0), Value::Number)
}

fn round_to(x: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (x * f).round() / f
}
