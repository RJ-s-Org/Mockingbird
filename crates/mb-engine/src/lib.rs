//! Mock response engine: prompt building, LLM generation with
//! validate → repair → fallback, schema validation and schema-driven faking.
//!
//! This is an internal crate of Mockingbird, published so that
//! [`mockingbird-cli`](https://crates.io/crates/mockingbird-cli) can depend
//! on it; it makes no API stability promise. Extensions use
//! [`mb-ext`](https://crates.io/crates/mb-ext) instead.
//!
//! An [`Engine`] answers an [`OperationCall`] of a contract
//! ([`mb_mcm::Bundle`]) with a [`GeneratedResponse`]: from the LLM when it
//! has a provider and the answer validates (or is repaired), otherwise
//! from the [`Faker`]. The faker and the [`SchemaValidator`] also work on
//! their own:
//!
//! ```
//! # fn demo() -> Result<(), mb_engine::EngineError> {
//! use mb_engine::{Faker, SchemaValidator};
//! use serde_json::json;
//!
//! let schema = json!({
//!     "type": "object",
//!     "required": ["id", "name"],
//!     "properties": {
//!         "id": { "type": "integer", "minimum": 1 },
//!         "name": { "type": "string" }
//!     }
//! });
//! let value = Faker::new(4).fake(&schema, &mut rand::rng());
//! assert!(SchemaValidator::new(&schema)?.is_valid(&value));
//! # Ok(())
//! # }
//! # demo().unwrap();
//! ```
#![warn(missing_debug_implementations, missing_docs)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use mb_llm::{ChatMessage, ChatRequest, LlmError, Provider, ResponseFormat, Role, Usage};
use mb_mcm::{
    Binding, Bundle, Effect, HttpMethod, Operation, OperationKind, OutputVariant, StatusSelector,
};
use mb_state::StoredResource;
use serde_json::{Map, Value};
use tokio::time::Instant;
use tracing::Instrument;
use tracing::field::Empty;

use crate::guards::{Checked, Checks, Echoes, Fill};

pub mod budget;
pub mod compact;
pub mod consistency;
pub mod contract_values;
mod encoded;
pub mod error_body;
pub mod extract;
pub mod faker;
mod fill;
pub mod guards;
pub mod headers;
mod media;
pub mod member_names;
mod merge_patch;
pub mod message;
pub mod ndjson;
pub mod persona;
pub mod pii;
mod pool;
pub mod prompt;
mod salvage;
pub mod scenario;
pub mod seed;
pub mod stream;
mod success_values;
pub mod validate;

pub use extract::extract_json;
pub use faker::{Costs, Faker, FakerHints};
pub use fill::{CallerAnswer, FillContext, Filled, fill_nulls, free_text};
pub use guards::{
    EngineGuards, GenerationLimiter, TokenBudget, without_effects_schema, without_items_schema,
};
pub use member_names::mend_member_names;
pub use message::{GeneratedMessage, MessageContext};
pub use pool::{POOL_CALL_TIMEOUT, Pooled};
pub use prompt::{build_message_messages, build_messages, build_stream_messages};
pub use scenario::{ScenarioSpec, apply_set};
pub use seed::{DEFAULT_FAKER_SEED, SEED_HEADER};
pub use validate::{Leniency, SchemaValidator};

/// Why the engine could not answer at all (a contract problem, not an LLM
/// failure: those fall back to the faker).
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// A schema does not compile; the text is the compiler's message.
    #[error("invalid schema: {0}")]
    Schema(String),
    /// The forced status is not one the operation declares.
    #[error("status {0} is not declared by the operation")]
    UndeclaredStatus(u16),
    /// The operation declares no success output to answer with.
    #[error("operation declares no success output")]
    NoOutput,
}

/// A decoded, protocol-neutral invocation of an operation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OperationCall {
    /// The [`Operation::id`] called.
    pub operation_id: String,
    /// Path parameters by name, typed by their schemas.
    pub path_params: Map<String, Value>,
    /// Query parameters by name (an array for a repeated one).
    pub query: Map<String, Value>,
    /// Only non-sensitive headers; the protocol adapter filters them.
    pub headers: Map<String, Value>,
    /// The decoded request body, if any.
    pub body: Option<Value>,
    /// The credential headers withheld from [`headers`](Self::headers).
    pub credentials: Credentials,
}

/// Credential headers of a call (names lower case), kept apart from its other
/// headers: only world expressions read them (`request.headers`), so a mock can
/// refuse an unknown key. They never reach the model, the request record or a
/// cache key, and `Debug` prints their names only.
#[derive(Clone, Default, PartialEq)]
pub struct Credentials(pub Map<String, Value>);

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// One root field of a GraphQL query answered by
/// [`Engine::generate_joint`]: its response key, operation, call and context
/// (a 2xx response; `ctx.response_schema` narrows it).
#[derive(Clone, Copy, Debug)]
pub struct JointPart<'a> {
    /// The root field's response key (its alias, or its name).
    pub key: &'a str,
    /// The operation the root field maps to.
    pub op: &'a Operation,
    /// The field's arguments as a call.
    pub call: &'a OperationCall,
    /// The state the field's answer must stay consistent with.
    pub ctx: GenerationContext<'a>,
    /// Parts with the same group look up one thing under different types
    /// (GitHub's `user(login: "vercel")` and `organization(login: "vercel")`):
    /// exactly one of them is found. The protocol decides it from the schema.
    pub lookup_group: Option<usize>,
}

/// The parts of each lookup group (see [`JointPart::lookup_group`]) with two
/// or more members, in the parts' order.
pub(crate) fn lookup_groups(parts: &[JointPart<'_>]) -> Vec<Vec<usize>> {
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let Some(g) = part.lookup_group else {
            continue;
        };
        match groups.iter_mut().find(|(id, _)| *id == g) {
            Some((_, members)) => members.push(i),
            None => groups.push((g, vec![i])),
        }
    }
    groups
        .into_iter()
        .map(|(_, members)| members)
        .filter(|members| members.len() > 1)
        .collect()
}

/// The joint answer's schema with the rule a lookup group keeps, checked
/// (and repaired) but not sent to the provider: some structured-output
/// modes refuse an `anyOf` at the root. Every part of a group may be null,
/// so `{}` was a valid answer finding none of them, and models gave it
/// (`user` and `organization` both null). The query names what it looks
/// up, so one of them is found.
fn joint_checks(parts: &[JointPart<'_>], may_be_null: &[bool], combined: &Value) -> Value {
    let found = |key: &str| serde_json::json!({"required": [key], "properties": {key: {"not": {"type": "null"}}}});
    let rules: Vec<Value> = lookup_groups(parts)
        .into_iter()
        .filter(|members| members.iter().all(|&i| may_be_null[i]))
        .map(|members| {
            serde_json::json!({"anyOf": members.iter().map(|&i| found(parts[i].key)).collect::<Vec<_>>()})
        })
        .collect();
    let mut checked = combined.clone();
    if !rules.is_empty() {
        checked["allOf"] = Value::Array(rules);
    }
    checked
}

/// Keeps one found part per lookup group and makes the others null: models,
/// and parts generated on their own after a failed joint answer, often find
/// all of them, which clients read as an ambiguous answer. The part kept is
/// one answered from session state or a scenario, else the first found in
/// the query.
fn one_per_lookup(
    parts: &[JointPart<'_>],
    may_be_null: &[bool],
    results: &mut [Result<GeneratedResponse, EngineError>],
) {
    let found = |r: &Result<GeneratedResponse, EngineError>| {
        r.as_ref().is_ok_and(|g| {
            (200..300).contains(&g.status) && g.body.as_ref().is_some_and(|b| !b.is_null())
        })
    };
    for members in lookup_groups(parts) {
        let held =
            |i: &&usize| parts[**i].ctx.target.is_some() || parts[**i].ctx.scenario.is_some();
        let keep = members
            .iter()
            .filter(|i| found(&results[**i]))
            .find(held)
            .or_else(|| members.iter().find(|i| found(&results[**i])))
            .copied();
        let Some(keep) = keep else {
            continue;
        };
        for &i in &members {
            if i != keep
                && may_be_null[i]
                && !held(&&i)
                && let Ok(g) = &mut results[i]
            {
                g.body = Some(Value::Null);
            }
        }
    }
}

/// State the response must stay consistent with.
#[derive(Clone, Copy, Debug, Default)]
pub struct GenerationContext<'a> {
    /// Stored resources the answer may refer to.
    pub related: &'a [StoredResource],
    /// Existing resource for query/update/delete.
    pub target: Option<&'a StoredResource>,
    /// Answer with this declared status instead of the success one.
    pub forced_status: Option<u16>,
    /// The active scenario: its instructions go in the prompt and its `set`
    /// patches 2xx object bodies.
    pub scenario: Option<&'a ScenarioSpec>,
    /// A narrower schema for a 2xx response, used instead of the operation's
    /// (in the prompt, for validation and by the faker): the fields a
    /// GraphQL selection set asks for. Self-contained (no `$ref`).
    pub response_schema: Option<&'a Value>,
    /// Successful writes the target does not show yet, oldest first: what the
    /// answer must reflect. Scrubbed by whoever kept them. For the prompt only.
    pub earlier_requests: &'a [Value],
    /// What the latest write said of the target itself, when that was an update's
    /// or a create's own body (only what the contract says the target holds): it
    /// stands over what the answer wrote. Last write wins, so with any later write
    /// there is none, and a child's or an action's body is never one.
    pub earlier_own_body: Option<&'a Value>,
    /// What routes with no parameters answered earlier in the session, oldest first,
    /// which may have changed since. Scrubbed by whoever kept them. For the prompt only.
    pub earlier_answers: &'a [Value],
    /// Successful writes to this list read's own path that stored no record of its type,
    /// oldest first, which may have changed since. Scrubbed by whoever kept them. For the
    /// prompt only: unlike [`Self::earlier_requests`], no answer has to reflect them.
    pub earlier_writes: &'a [Value],
    /// The answers earlier in the session that minted a value this request carries, each
    /// with the request that got it, oldest first, which may have changed since. Scrubbed
    /// by whoever kept them, the values themselves included. For the prompt only.
    pub earlier_origins: &'a [Value],
    /// The query parameters of the call, of those a prompt hides by name that are the
    /// cursor of a member of the answer ([`prompt::hidden_cursor_pairs`]: Zoom's
    /// `next_page_token`), whose value an answer of the operation served at that member
    /// earlier in the session: the prompt shows them, as they carry what the mock said,
    /// not a credential. For the prompt only.
    pub served_cursors: &'a [String],
    /// Related records that writes of [`Self::earlier_requests`] created after the target
    /// was stored, so that what counts them has moved: shown as new, not among
    /// [`Self::related`]. Scrubbed by whoever found them. For the prompt only.
    pub created_since: &'a [StoredResource],
    /// The type and id of those of [`Self::related`] that creates put in the very
    /// collection this create runs in (`/posts/p1/comments`): what a create can
    /// conflict with by being of their type. A record of that type that only the
    /// request names by value is not among them.
    pub alongside: &'a [(String, String)],
    /// The type, id and member of those of [`Self::related`] that are of the type this
    /// create makes and already hold the value its request gives that same member (a
    /// contact's `email`): what it can conflict with by repeating them. Found only for a
    /// create that may be offered a refusal (see
    /// [`Engine::may_refuse`]), and carries no idempotency key
    /// ([`guards::carries_an_idempotency_key`]).
    pub same_values: &'a [(String, String, String)],
    /// A read's target changes only through the effects its answer lists: it is behind
    /// writes that only referred to it, so the answer is the stored copy, and the read is
    /// offered the effects envelope to say what those writes changed on it.
    pub changes_by_effects: bool,
    /// Lets an update's LLM answer settle on the stored target (see [`UpdateGuard`]).
    /// With none it does not.
    pub update_guard: Option<&'a dyn UpdateGuard>,
    /// Where the mock's world description says a successful answer holds its records
    /// (`answer.records`): shaping to the output budget never leaves them out.
    pub answer_records: Option<&'a mb_mcm::world::Pointer>,
    /// The representation a read asks its target in (`language=fr-FR`), when that is
    /// not the one the target was stored in: the answer is the target itself, with its
    /// text in that representation (see `restate`).
    pub restates: Option<&'a str>,
    /// The target as the prompt shows it, trimmed to what the answer needs (its parts a
    /// query embedded that this read does not ask for left out, say): `None` shows
    /// [`Self::target`] whole. For the prompt only: the answer is still reflected over the
    /// whole target, and a read that [`Self::restates`] it takes text only where this
    /// holds some (see `restate`), so what this leaves out is answered as stored.
    pub shown_target: Option<&'a Value>,
}

/// What only the runtime knows of an update's stored target, for the answer to settle
/// on it.
pub trait UpdateGuard: std::fmt::Debug + Sync {
    /// Whether an answer of this status has the schema of the resource's read.
    fn settles(&self, status: u16) -> bool;
    /// `candidate` with the identity the target holds, and the keys its path reads by.
    fn keep_identity(&self, candidate: Value) -> Value;
    /// Whether `candidate` is still the target's owner's.
    fn keeps_owner(&self, candidate: &Value) -> bool;
    /// Whether the update advances the target's top-level `member`, a concurrency token
    /// the contract ties to a refusal that the request sends no new value for: an LLM
    /// answer's new value (another string, a greater integer) stands over the stored
    /// copy's, and the request's echo of the held value does not stand over it. The
    /// target's identity and owner are kept after. None does by default.
    fn advances(&self, member: &str) -> bool {
        let _ = member;
        false
    }
}

/// What a credential's value becomes in a body kept beyond its request (see
/// [`GenerationContext::earlier_requests`]): the request log's text.
pub const REDACTED: &str = "[redacted]";

/// Where a response or item came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// The LLM's answer, valid as it came.
    Llm,
    /// The LLM's first answer after a local fix (a patched value, a
    /// truncated runaway string), with no second LLM call.
    Patched,
    /// The LLM's answer after a repair round trip (a second LLM call).
    Repaired,
    /// The faker's answer (no LLM, or the LLM's answer was unusable).
    Fallback,
    /// Served from the session's stored resource, without the LLM.
    State,
    /// A repeat of an earlier answer in the same session.
    Cache,
    /// The request failed validation: the contract's error shape (or a
    /// problem) answered it, without the LLM.
    Rejected,
    /// The contract's declared example of a response in a non-JSON media type,
    /// or the value its schema fixes (a `const`, a one-value `enum` or,
    /// failing those, a `default`: Slack's literal `ok`), which the LLM never
    /// writes: a normal answer.
    Example,
}

impl Source {
    /// The less trustworthy of two sources: `Fallback` > `Repaired` >
    /// `Patched` > `Llm`.
    #[must_use]
    pub fn worst(self, other: Source) -> Source {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    fn rank(self) -> u8 {
        match self {
            Source::Llm | Source::State | Source::Cache | Source::Rejected | Source::Example => 0,
            Source::Patched => 1,
            Source::Repaired => 2,
            Source::Fallback => 3,
        }
    }

    /// The lowercase name (`llm`, `patched`, `repaired`, `fallback`...), also its
    /// [`Display`](fmt::Display) form.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Llm => "llm",
            Source::Patched => "patched",
            Source::Repaired => "repaired",
            Source::Fallback => "fallback",
            Source::State => "state",
            Source::Cache => "cache",
            Source::Rejected => "rejected",
            Source::Example => "example",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A change an LLM answer asks for on another stored resource: the fields
/// of `set` merged into resource `id` of `resource_type`. The engine only
/// reads it from the answer; the caller checks it against the session's state
/// and applies it.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceEffect {
    /// The resource's type.
    pub resource_type: String,
    /// The resource's id.
    pub id: String,
    /// The members to set on it.
    pub set: Map<String, Value>,
}

/// What became of a [`ResourceEffect`].
#[derive(Clone, Debug, PartialEq)]
pub struct EffectOutcome {
    /// The effect.
    pub effect: ResourceEffect,
    /// Why it was not applied; `None` when it was.
    pub rejected: Option<String>,
    /// The whole resource after it, when it was applied.
    pub merged: Option<Value>,
    /// The top-level members of `effect.set` it applied, when it was applied: a check
    /// may keep only some of them. Empty when it was rejected.
    pub applied: Vec<String>,
}

/// A generated answer to one call.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedResponse {
    /// The declared status answered.
    pub status: u16,
    /// The variant's media type, when it declares one.
    pub content_type: Option<String>,
    /// The body; `None` for a variant without a schema.
    pub body: Option<Value>,
    /// Where the body came from.
    pub source: Source,
    /// Tokens spent on this response, summed over the primary and repair
    /// calls; zero when no LLM call was made.
    pub usage: Usage,
    /// Why the faker answered instead of the LLM, when it did because an LLM
    /// call failed or was not made (`None` for LLM answers and for
    /// deliberate fallbacks such as a forced status with no LLM). A faker
    /// answer that matched no schema-valid draw carries
    /// [`FAKER_INVALID_REASON`], after the primary reason when there is one.
    pub fallback_reason: Option<String>,
    /// What the LLM's answer changes in other stored resources, as it said
    /// (see [`ResourceEffect`]); empty for anything but an LLM's answer to a
    /// command that holds stored context.
    pub effects: Vec<ResourceEffect>,
    /// What became of [`GeneratedResponse::effects`], for the record: filled
    /// by the caller that applies them.
    pub effect_outcomes: Vec<EffectOutcome>,
    /// Effects the answer listed that never reached
    /// [`GeneratedResponse::effects`]: malformed, over the limit of 10, or
    /// too large for the response-size cap.
    pub dropped_effects: usize,
    /// Whether this answer of an action is a new record of its target's type,
    /// not the target (see `reflect`): it is stored under its own
    /// identity and the target is left as it is.
    pub new_record: bool,
    /// For a [`Source::Patched`] answer, the top-level members its local patch
    /// touched, when the model's own answer could be read to tell; `None` otherwise.
    pub patched: Option<PatchedMembers>,
    /// Response headers the caller settled, served over the values the contract's
    /// declared headers would otherwise get (the header naming a created record's id).
    /// Empty from the engine.
    pub headers: Vec<(String, String)>,
    /// What the mock's world description leaves open about this answer's operation
    /// (`no_identity`, `no_target`, `no_record`), for the request log: filled by the
    /// caller, like [`GeneratedResponse::effect_outcomes`]. The engine adds only what
    /// an update's request left unsettled: a scalar sent for an object member that no
    /// one member admits (`ambiguous_choice`), or that one does but whose object cannot
    /// be told whole (`unapplied_choice`). A gap never changes the answer.
    pub world_gaps: Vec<String>,
    /// What the state-first executor noted of the call, for the request log, each
    /// under its own name: why it went on to generation (`exec_fallback`, with
    /// `exec_fallback_on` naming the parameter or member that caused it) and the
    /// world expressions that failed (`expr_failed`). Filled by the caller, like
    /// [`GeneratedResponse::world_gaps`]; it never changes the answer.
    pub exec_notes: serde_json::Map<String, Value>,
}

/// The top-level members of an answer a local patch touched, against the model's own
/// answer (see [`GeneratedResponse::patched`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PatchedMembers {
    /// Members the patch filled, removed or replaced whole: one the model left out or
    /// that held something else than an object.
    pub replaced: Vec<String>,
    /// Object members the patch changed inside: a record whose timestamp broke its
    /// format.
    pub changed_inside: Vec<String>,
}

impl PatchedMembers {
    /// What a local patch made of `answer`, the model's own answer `raw` (its
    /// `response` when the model answered in the effects envelope). `None` when either
    /// is no object.
    #[must_use]
    pub fn between(raw: &Value, answer: &Value) -> Option<Self> {
        let raw = match (raw, answer) {
            (Value::Object(r), Value::Object(a))
                if r.contains_key("response") && !a.contains_key("response") =>
            {
                r.get("response")?
            }
            _ => raw,
        };
        let (Value::Object(raw), Value::Object(answer)) = (raw, answer) else {
            return None;
        };
        let mut out = Self::default();
        for (name, value) in answer {
            match raw.get(name) {
                Some(was) if was == value => {}
                Some(was) if was.is_object() && value.is_object() => {
                    out.changed_inside.push(name.clone());
                }
                _ => out.replaced.push(name.clone()),
            }
        }
        out.replaced
            .extend(raw.keys().filter(|k| !answer.contains_key(*k)).cloned());
        Some(out)
    }
}

/// How an [`Engine`] generates; [`Default`] gives the documented defaults.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Deadline of one generation, LLM calls and repairs included.
    pub timeout: Duration,
    /// Sampling temperature of the LLM calls.
    pub temperature: f32,
    /// Completion-token cap of one LLM call.
    pub max_tokens: u32,
    /// The mock's persona text, added to every prompt; the formats it
    /// declares are kept on generated bodies.
    pub persona: Option<String>,
    /// How deep the faker nests before it stops at required members.
    pub faker_depth: usize,
    /// Limits and pacing of streams.
    pub stream: StreamConfig,
    /// Completion tokens an answer is shaped to (see [`budget`]); 0 turns
    /// shaping off.
    pub output_budget: u32,
    /// How long an LLM call may go unanswered before the same request is sent
    /// once more, the first answer that passes its check being taken
    /// (`limits.hedge_after`), and once more at three times it while no answer
    /// has passed; `None` or zero: never.
    pub hedge_after: Option<Duration>,
    /// The longest a served answer's LLM calls may take in all, whatever a
    /// provider chain's hops add up to (`limits.generation_timeout`); `None`:
    /// the provider's total.
    pub generation_timeout: Option<Duration>,
}

/// Limits and pacing for [`Engine::generate_stream`].
#[derive(Clone, Debug)]
pub struct StreamConfig {
    /// Items generated when the caller asks for no particular count.
    pub default_items: usize,
    /// Upper bound on items per stream.
    pub max_items: usize,
    /// Pause before every item except the first.
    pub item_interval: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            default_items: 5,
            max_items: 50,
            item_interval: Duration::ZERO,
        }
    }
}

/// Owned state a stream's items must stay consistent with.
#[derive(Clone, Debug, Default)]
pub struct StreamContext {
    /// Stored resources the items may refer to.
    pub related: Vec<StoredResource>,
    /// The existing resource the stream is about, if any.
    pub target: Option<StoredResource>,
    /// The active scenario: its instructions go in the prompt and its `set`
    /// patches object items.
    pub scenario: Option<ScenarioSpec>,
    /// Items the client has sent so far (client and bidi streams).
    pub request_stream: Vec<Value>,
    /// Overrides [`StreamConfig::item_interval`].
    pub item_interval: Option<Duration>,
}

/// One generated stream item.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamItem {
    /// The item.
    pub value: Value,
    /// Where the item came from.
    pub source: Source,
    /// Tokens attributed to this item: its share of the provider stream's
    /// estimate (see [`Engine::generate_stream`]) plus any repair call; zero
    /// for a faker item that read nothing from the provider.
    pub usage: Usage,
}

/// The fallback reason of a mock with no LLM provider. A reason starting
/// with it (see [`FAKER_INVALID_REASON`]) is an offline answer too.
pub const OFFLINE_REASON: &str = "no LLM is configured for this mock (offline)";

pub use mb_llm::{BACKING_OFF_REASON, UNUSABLE_REASON};

/// Whether a fallback `reason` is that the provider was not called at all: it
/// is marked unusable for the run or backing off a rate limit (see
/// [`mb_llm::health`]). Such a fallback is logged once, when the provider is
/// marked, not per call.
#[must_use]
pub fn provider_down(reason: &str) -> bool {
    reason.starts_with(UNUSABLE_REASON) || reason.starts_with(BACKING_OFF_REASON)
}

/// Added to a faker answer's fallback reason (after `; ` when there is one)
/// when no faker draw validated against the schema, so the answer is not
/// passed off as schema-valid. The faker does not generate for `not` or
/// `if`/`then`/`else`; such schemas rely on its retries and can end here.
pub const FAKER_INVALID_REASON: &str = "faker output does not validate against the schema";

/// The fallback reason of a REST answer in a non-JSON media type (`text/*`, an
/// empty binary body) with no declared example or fixed value, which the LLM
/// never writes. A declared example or a value the schema fixes is source
/// [`Source::Example`], not a fallback.
pub const NON_JSON_MEDIA_REASON: &str =
    "the response media type is not JSON: answered by the faker";

/// Counter of faker answers that matched no schema-valid draw.
pub const FAKER_INVALID_METRIC: &str = "mb_faker_invalid_total";

/// Counter of the effects-only calls of writes answering no body (see
/// [`Engine::generate`]), labelled by `outcome`: `answered` (its effects, if any, go to
/// the runtime) or `failed` (it changes nothing).
pub const BODYLESS_EFFECTS_METRIC: &str = "mb_bodyless_effects_calls_total";

/// Counter of scenario `set` patches dropped at request time, labelled by
/// `reason`: `invalid` (the patched body would not validate) or
/// `not_an_object` (the body is not a JSON object).
pub const SCENARIO_SET_IGNORED_METRIC: &str = "mb_scenario_set_ignored_total";

/// `reason`, followed by the faker's own note when it has one.
fn with_faker_note(reason: String, faker: Option<String>) -> String {
    match faker {
        Some(note) => format!("{reason}; {note}"),
        None => reason,
    }
}

/// Faker attempts (cycling through top-level `oneOf`/`anyOf` branches and
/// fresh random draws) before an unvalidated fallback body is accepted.
const FALLBACK_ATTEMPTS: usize = 12;

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(3),
            temperature: 0.7,
            max_tokens: 2048,
            persona: None,
            faker_depth: 6,
            stream: StreamConfig::default(),
            output_budget: budget::DEFAULT_OUTPUT_BUDGET,
            hedge_after: None,
            generation_timeout: None,
        }
    }
}

/// Generates schema-valid responses, preferring the LLM and falling back to
/// the faker.
pub struct Engine {
    /// `None` means offline: every response comes from the faker.
    provider: Option<Arc<dyn Provider>>,
    config: EngineConfig,
    /// Keyed by (`<source digest>/<operation id>`, status).
    validators: DashMap<(String, u16), Arc<SchemaValidator>>,
    /// Keyed like `validators`, plus the narrowed schema and the requested
    /// words that name a member.
    shapes: DashMap<ShapeKey, Option<Arc<budget::Shaped>>>,
    /// The member names of each (`<source digest>/<operation id>`, status)
    /// schema, which decide which requested words matter for its shape.
    member_names: DashMap<(String, u16), Arc<MemberNames>>,
    /// Validators of schemas that are not an operation's own (a narrowed
    /// GraphQL selection, a joint answer, an event key, header or address
    /// parameter schema), keyed by (`<source digest>`, schema text); at most
    /// [`SCHEMA_VALIDATORS_MAX`], emptied when full.
    schema_validators: DashMap<(String, String), Arc<SchemaValidator>>,
    /// What the faker needs of a schema (it with the bundle's definitions
    /// it reaches, and its cost table), keyed and bounded like
    /// `schema_validators`.
    fake_setups: DashMap<(String, String), Arc<FakeSetup>>,
    /// The enum values success answers prefer (keyed by `<source digest>/<operation
    /// id>`) and avoid (keyed by `<source digest>`), see [`success_values`]; never for
    /// a bundle without a digest. At most [`SUCCESS_VALUES_MAX`], emptied when full.
    success_values: DashMap<String, Arc<Map<String, Value>>>,
    /// The formats the persona declares, kept on every generated body.
    persona_formats: persona::PersonaFormats,
    guards: EngineGuards,
    /// Seeds the faker's draws (see [`seed`]); `None` draws at random.
    faker_seed: Option<u64>,
    /// The error bodies the model wrote (see [`error_body`]), keyed by
    /// (`<source digest>/<operation id>`, status, cause); `None` when its answer
    /// failed. Each is written once: concurrent misses wait for the one generation.
    /// At most [`error_body::MAX_ERROR_BODIES`]; a new one drops another.
    error_bodies: DashMap<error_body::ErrorKey, error_body::ErrorCell>,
}

/// The schema a response answers and what it belongs to: the input of
/// [`Engine::finish`].
#[derive(Clone, Copy)]
struct Target<'a> {
    validator: &'a SchemaValidator,
    bundle: &'a Bundle,
    schema: &'a Value,
    op: &'a Operation,
}

/// (`<source digest>/<operation id>`, status, narrowed schema digest,
/// requested member names, page limit, the tokens of the described records' pointer).
type ShapeKey = (
    String,
    u16,
    Option<u64>,
    Vec<String>,
    Option<budget::PageLimit>,
    Option<Vec<String>>,
);

/// A schema's member names, by their stem (see [`budget::stem`]).
type MemberNames = HashMap<String, Vec<String>>;

/// Most validators [`Engine::schema_validator`] keeps.
const SCHEMA_VALIDATORS_MAX: usize = 512;

/// Most faker setups [`Engine::fake_setup`] keeps.
const FAKE_SETUPS_MAX: usize = 512;

/// The most entries `Engine::success_values` holds.
const SUCCESS_VALUES_MAX: usize = 1024;

/// What the faker draws one answer with: the request values it echoes
/// and the answer's generator.
struct AnswerDraws<'a> {
    hints: FakerHints,
    draws: &'a mut seed::Draws,
}

/// A schema ready for the faker: with the definitions it reaches, and the
/// cost table of that.
struct FakeSetup {
    schema: Value,
    costs: Costs,
}

impl FakeSetup {
    fn new(bundle: &Bundle, schema: &Value) -> Self {
        let schema = bundle.with_reachable_defs(schema);
        let costs = Costs::compute(&schema);
        Self { schema, costs }
    }
}

/// Prints the configuration and cache sizes; never the provider, which
/// holds the LLM credentials.
impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("has_provider", &self.provider.is_some())
            .field("config", &self.config)
            .field("faker_seed", &self.faker_seed)
            .field("guards", &self.guards)
            .field("validators", &self.validators.len())
            .field("schema_validators", &self.schema_validators.len())
            .field("fake_setups", &self.fake_setups.len())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// An engine generating with `provider`, or offline (faker only) when
    /// it is `None`, with no guards (see [`Engine::with_guards`]). An
    /// offline engine's faker is seeded with [`DEFAULT_FAKER_SEED`]; one
    /// with a provider draws its fallbacks at random until
    /// [`Engine::with_faker_seed`] sets a seed.
    #[must_use]
    pub fn new(provider: Option<Arc<dyn Provider>>, config: EngineConfig) -> Self {
        let persona_formats = config
            .persona
            .as_deref()
            .map(persona::PersonaFormats::parse)
            .unwrap_or_default();
        Self {
            faker_seed: provider.is_none().then_some(DEFAULT_FAKER_SEED),
            persona_formats,
            provider,
            config,
            validators: DashMap::new(),
            shapes: DashMap::new(),
            member_names: DashMap::new(),
            schema_validators: DashMap::new(),
            fake_setups: DashMap::new(),
            success_values: DashMap::new(),
            guards: EngineGuards::default(),
            error_bodies: DashMap::new(),
        }
    }

    /// The configuration the engine was built with.
    #[must_use]
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// This engine with its faker seeded by `seed`: the same seed, contract
    /// and call give the same faker values (see [`seed`]). A call's
    /// [`SEED_HEADER`] overrides it.
    #[must_use]
    pub fn with_faker_seed(mut self, seed: u64) -> Self {
        self.faker_seed = Some(seed);
        self
    }

    /// The seed of the faker's draws when a call names none; `None` when
    /// they are random.
    #[must_use]
    pub fn faker_seed(&self) -> Option<u64> {
        self.faker_seed
    }

    /// The faker draws of one answer: seeded by the call's [`SEED_HEADER`],
    /// else the engine's seed, mixed with what identifies the answer (the
    /// contract, operation, status and request); random without a seed.
    fn call_draws(
        &self,
        bundle: &Bundle,
        op_id: &str,
        status: u16,
        call: &OperationCall,
    ) -> seed::Draws {
        let [path, query, body] = seed::call_parts(call);
        let status = status.to_string();
        seed::Draws::new(
            seed::request_seed(call).or(self.faker_seed),
            &[&bundle.source_digest, op_id, &status],
            &[&path, &query, &body],
        )
    }

    /// The seed of the local repairs of `op_id`'s answer to `calls` (values
    /// the faker refills in an LLM answer and its PII replacements, see
    /// [`guards`]): the calls' [`SEED_HEADER`], else the engine's seed,
    /// mixed with the contract, the operation and each call's path
    /// parameters, query and body, so identical calls repair alike and
    /// different calls differ. The PII the scrubber finds in the request is
    /// masked first (see [`Engine::masked`]), so no original value seeds a
    /// replacement. `None` without a seed: the repairs are random.
    fn repair_seed<'c>(
        &self,
        bundle: &Bundle,
        op_id: &str,
        calls: impl IntoIterator<Item = &'c OperationCall> + Clone,
    ) -> Option<u64> {
        let seed = calls
            .clone()
            .into_iter()
            .find_map(seed::request_seed)
            .or(self.faker_seed)?;
        let parts: Vec<Value> = calls
            .into_iter()
            .flat_map(|call| {
                let [path, query, body] = seed::call_parts(call);
                [
                    Value::from(call.operation_id.as_str()),
                    self.masked(path),
                    self.masked(query),
                    self.masked(body),
                ]
            })
            .collect();
        let parts: Vec<&Value> = parts.iter().collect();
        Some(seed::derive(
            seed,
            &[&bundle.source_digest, op_id, "repair"],
            &parts,
        ))
    }

    /// `value` with each PII value the scrubber finds replaced by one that
    /// depends on its place and kind alone (a fixed seed, see
    /// [`pii::Scrubber::scrub_value_seeded`]), so that what seeds a repair
    /// stays the same whatever PII the request held. `value` itself without
    /// a scrubber. Not counted as replacements.
    fn masked(&self, mut value: Value) -> Value {
        if let Some(scrubber) = &self.guards.scrubber {
            scrubber.scrub_value_seeded(&mut value, Some(0));
        }
        value
    }

    /// The headers `op` declares for `status`, each with a value (see
    /// [`headers::declared_headers`]), drawn as the answer's faker values
    /// are: seeded by the call's [`SEED_HEADER`], else the engine's seed,
    /// mixed with the contract, operation, status and request, so identical
    /// calls get identical headers; random without a seed.
    #[must_use]
    pub fn declared_headers(
        &self,
        bundle: &Bundle,
        op: &Operation,
        status: u16,
        call: &OperationCall,
    ) -> Vec<(String, String)> {
        let [path, query, body] = seed::call_parts(call);
        let status_label = status.to_string();
        let mut draws = seed::Draws::new(
            seed::request_seed(call).or(self.faker_seed),
            &[&bundle.source_digest, &op.id, &status_label, "headers"],
            &[&path, &query, &body],
        );
        headers::declared_headers_with(bundle, op, status, &mut draws.rng)
    }

    /// The faker draws of a value that answers no call (an event message,
    /// a request value): always random.
    fn unseeded_draws() -> seed::Draws {
        seed::Draws::random()
    }

    /// Whether the engine has an LLM provider; without one every response
    /// comes from the faker, and prompt-only inputs (such as
    /// [`StreamContext::request_stream`]) are never read.
    #[must_use]
    pub fn has_provider(&self) -> bool {
        self.provider.is_some()
    }

    /// Why the provider must not be called now (marked unusable for the
    /// run, or backing off a rate limit; see [`mb_llm::health`]); `None`
    /// offline or when it may be. Counts nothing.
    #[must_use]
    pub fn provider_blocked(&self) -> Option<String> {
        self.provider.as_ref()?.blocked()
    }

    /// The provider to call now, or why the answer goes without one:
    /// [`OFFLINE_REASON`] without a provider, else the reason it is marked
    /// unusable or backing off, that call then counted as fallen back
    /// without contacting it. Every served LLM call asks this first, so a
    /// marked provider costs no prompt, slot, retry, hedge or timeout.
    pub(crate) fn live_provider(&self) -> Result<&Arc<dyn Provider>, String> {
        let provider = self
            .provider
            .as_ref()
            .ok_or_else(|| OFFLINE_REASON.to_string())?;
        match provider.skip() {
            Some(reason) => Err(reason),
            None => Ok(provider),
        }
    }

    /// The provider, unless offline or it must not be called now; counts
    /// nothing (for calls off the request path).
    pub(crate) fn callable_provider(&self) -> Option<&Arc<dyn Provider>> {
        self.provider.as_ref().filter(|p| p.blocked().is_none())
    }

    /// Whether a 2xx answer to `op`, with no forced status or scenario, may be offered a
    /// refusal by what the contract says alone, as the effects envelope's refusal is
    /// decided before what the prompt shows is looked at: an LLM answers, `op` is a write on an HTTP route
    /// declaring a refusal status, and its success answer has a schema that can be put
    /// in the effects envelope with no member named as the refusal. The runtime asks this
    /// before showing a create the records it repeats
    /// ([`GenerationContext::same_values`]).
    #[must_use]
    pub fn may_refuse(&self, bundle: &Bundle, op: &Operation) -> bool {
        let Some(variant) = op.success_output() else {
            return false;
        };
        let status = success_status(variant.status);
        let Some(schema) = variant.schema.as_ref() else {
            return false;
        };
        self.has_provider()
            && media::answer(bundle, op, variant, schema).is_none()
            && self
                .validator(bundle, op, status, schema)
                .is_ok_and(|v| guards::refusable(op, status, &v))
    }

    /// Whether `value` is a valid stream item of `op`; `false` when `op`
    /// has no stream item schema.
    #[must_use]
    pub fn conform_item(&self, bundle: &Bundle, op: &Operation, value: &Value) -> bool {
        let Some(schema) = op.stream_item_schema() else {
            return false;
        };
        let Some(status) = op.success_output().map(|o| success_status(o.status)) else {
            return false;
        };
        match self.validator(bundle, op, status, schema) {
            Ok(validator) => validator.is_valid(value),
            Err(e) => {
                tracing::warn!(operation = %op.id, error = %e, "stream item schema cannot be validated");
                false
            }
        }
    }

    /// Answers `call` of `op`: with the success output, or the variant of
    /// `ctx.forced_status`. The LLM answers when there is a provider and its
    /// answer validates (after a local patch or a repair round); otherwise
    /// the faker does, and [`GeneratedResponse::fallback_reason`] says why.
    /// The body is then made consistent with the request, the state and
    /// the scenario.
    ///
    /// # Errors
    ///
    /// [`EngineError::UndeclaredStatus`] when `op` does not declare the
    /// forced status, and [`EngineError::NoOutput`] when it declares no
    /// success output. A failed or invalid LLM answer is not an error.
    pub async fn generate(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        ctx: GenerationContext<'_>,
    ) -> Result<GeneratedResponse, EngineError> {
        let (variant, status) = match ctx.forced_status {
            Some(code) => (
                op.output_for_status(code)
                    .ok_or(EngineError::UndeclaredStatus(code))?,
                code,
            ),
            None => {
                let variant = op.success_output().ok_or(EngineError::NoOutput)?;
                (variant, success_status(variant.status))
            }
        };

        let narrowed = ctx
            .response_schema
            .filter(|_| (200..300).contains(&status) && variant.schema.is_some());
        let Some(schema) = narrowed.or(variant.schema.as_ref()) else {
            // Nothing to generate: the contract decides the answer. Offline,
            // it is labelled the faker's, like every other offline answer. A write
            // shown records besides its target is still asked what it changes there.
            // A provider marked unusable or backing off labels it so too.
            let live = match self.provider_blocked() {
                Some(_) if prompt::asks_bodyless_effects(op, status, &ctx) => self.live_provider(),
                Some(reason) => Err(reason),
                None => self.live_provider(),
            };
            let (source, fallback_reason) = match &live {
                Ok(_) => (Source::Llm, None),
                Err(reason) => (Source::Fallback, Some(reason.clone())),
            };
            let provider = live
                .ok()
                .filter(|_| prompt::asks_bodyless_effects(op, status, &ctx));
            let (effects, usage) = match provider {
                Some(provider) => {
                    self.bodyless_effects(provider.as_ref(), bundle, (op, status), call, &ctx)
                        .await
                }
                None => Default::default(),
            };
            return Ok(GeneratedResponse {
                status,
                content_type: variant.content_type.clone(),
                body: None,
                source,
                usage,
                fallback_reason,
                effects: effects.kept,
                effect_outcomes: Vec::new(),
                dropped_effects: effects.dropped,
                new_record: false,
                patched: None,
                headers: Vec::new(),
                world_gaps: Vec::new(),
                exec_notes: serde_json::Map::new(),
            });
        };
        if let Some(answer) = media::answer(bundle, op, variant, schema) {
            return Ok(self.media_response(bundle, op, variant, status, call, answer));
        }

        // A narrowed schema varies per query: its validator is cached by
        // the schema itself.
        let validator = match narrowed {
            Some(schema) => self.schema_validator(bundle, schema)?,
            None => self.validator(bundle, op, status, schema)?,
        };
        let mut usage = Usage::default();
        let mut draws = self.call_draws(bundle, &op.id, status, call);
        let mut response = match self.live_provider() {
            Err(reason) => {
                let mut fake = self.fake_response(
                    bundle,
                    variant,
                    status,
                    schema,
                    Some(&validator),
                    &mut AnswerDraws {
                        hints: self.answer_hints(bundle, op, status, call),
                        draws: &mut draws,
                    },
                );
                fake.fallback_reason = Some(with_faker_note(reason, fake.fallback_reason.take()));
                fake
            }
            Ok(provider) => {
                let shaped = self.shaped(
                    bundle,
                    op,
                    status,
                    schema,
                    (narrowed.is_some(), ctx.answer_records),
                    call,
                );
                let written = shaped.as_ref().map_or(schema, |s| &s.schema);
                let mut messages = tracing::info_span!("mb.prompt").in_scope(|| {
                    build_messages(
                        bundle,
                        op,
                        status,
                        written,
                        call,
                        &ctx,
                        self.config.persona.as_deref(),
                    )
                });
                let effects_envelope = guards::effects_envelope(op, status, &ctx, &validator);
                let refusals =
                    guards::refusals(op, status, &ctx, call, &validator, effects_envelope);
                // The refusals' shared error body, written by the model as well.
                let refusal_error = guards::refusal_error_schema(op, &refusals)
                    .map(|error| compact::response_prompt_schema(bundle, error, &HashSet::new()));
                // The effects envelope's root is an object already.
                let items_envelope = !effects_envelope
                    && guards::items_envelope(provider.capabilities(), validator.schema());
                if let Some(user) = messages.last_mut() {
                    if effects_envelope {
                        user.content.push_str("\n\n");
                        user.content
                            .push_str(&prompt::effects_note(op, status, &ctx));
                        if !refusals.is_empty() {
                            user.content.push_str(&guards::refusal_note(
                                op,
                                &ctx,
                                &refusals,
                                refusal_error.is_some(),
                            ));
                        }
                    } else if items_envelope {
                        user.content.push_str("\n\n");
                        user.content.push_str(guards::ITEMS_ENVELOPE_NOTE);
                    }
                }
                // Some models write only what a schema requires: in the prompt's copy
                // of a 2xx answer every member is asked for (or `null`), and the ones
                // it is sure to need are required outright.
                // Echoes first: what they require stays required and not null.
                let prompt_schema = compact::with_content_required(
                    status,
                    compact::with_echoes_required(
                        bundle,
                        op,
                        status,
                        call,
                        compact::response_prompt_schema(
                            bundle,
                            written,
                            &compact::expanded_members(call),
                        ),
                    ),
                );
                let format = ResponseFormat::JsonSchema {
                    name: format_name(&op.id),
                    schema: if effects_envelope {
                        guards::with_refusal(
                            guards::effects_schema(prompt_schema),
                            &refusals,
                            refusal_error,
                        )
                    } else if items_envelope {
                        guards::items_schema(prompt_schema)
                    } else {
                        prompt_schema
                    },
                };
                let hints = self.answer_hints(bundle, op, status, call);
                let fill = shaped.as_deref().map(|shaped| Fill {
                    shaped,
                    hints: &hints,
                });
                match self
                    .generate_with_llm(
                        provider.as_ref(),
                        &validator,
                        messages,
                        &format,
                        &Checks {
                            fill: fill.as_ref(),
                            echoes: Echoes::of([call]),
                            items_envelope,
                            effects_envelope,
                            refusals: &refusals,
                            seed: self.repair_seed(bundle, &op.id, [call]),
                            cut_lists: ctx.shown_target.is_some(),
                        },
                        &mut usage,
                    )
                    .await
                {
                    Ok(LlmAnswer {
                        source,
                        effects:
                            guards::AnswerEffects {
                                refused: Some(code),
                                refusal_body,
                                ..
                            },
                        ..
                    }) => {
                        // The model's refusal may be of anything: no repeat's prose
                        // speaks for it.
                        let refusal = Refusal {
                            code,
                            repeated: &[],
                            written: refusal_body,
                        };
                        return Ok(self.refused(bundle, op, call, refusal, (source, usage)));
                    }
                    Ok(answer) => GeneratedResponse {
                        status,
                        content_type: variant.content_type.clone(),
                        body: Some(answer.value),
                        source: answer.source,
                        usage: Usage::default(),
                        fallback_reason: None,
                        effects: answer.effects.kept,
                        effect_outcomes: Vec::new(),
                        dropped_effects: answer.effects.dropped,
                        new_record: false,
                        patched: answer.patched,
                        headers: Vec::new(),
                        world_gaps: Vec::new(),
                        exec_notes: serde_json::Map::new(),
                    },
                    Err(reason) => {
                        if !provider_down(&reason) {
                            tracing::warn!(operation = %op.id, %reason, "LLM generation fell back to faker");
                        }
                        let mut fake = self.fake_response(
                            bundle,
                            variant,
                            status,
                            schema,
                            Some(&validator),
                            &mut AnswerDraws {
                                hints: self.answer_hints(bundle, op, status, call),
                                draws: &mut draws,
                            },
                        );
                        fake.fallback_reason =
                            Some(with_faker_note(reason, fake.fallback_reason.take()));
                        fake
                    }
                }
            }
        };
        response.usage = usage;
        let target = Target {
            validator: &validator,
            bundle,
            schema,
            op,
        };
        Ok(self.finish(target, call, &ctx, response, &mut draws))
    }

    /// Answers every part with one LLM call: one object keyed by the parts'
    /// keys (a nullable part may be left out and reads as null, but not every
    /// part of a lookup group), validated (and repaired) as a whole,
    /// then split and finished per
    /// part. The call's usage is reported on the first part. Without a
    /// provider, for a part with a forced status or no schema, or when the
    /// joint answer stays invalid, every part is generated on its own. Each
    /// lookup group ([`JointPart::lookup_group`]) keeps one found part.
    pub async fn generate_joint(
        &self,
        bundle: &Bundle,
        parts: &[JointPart<'_>],
    ) -> Vec<Result<GeneratedResponse, EngineError>> {
        let may_be_null: Vec<bool> = parts.iter().map(|p| self.may_be_null(bundle, p)).collect();
        let mut results = match self.try_joint(bundle, parts, &may_be_null).await {
            Some(responses) => responses.into_iter().map(Ok).collect(),
            None => {
                futures::future::join_all(
                    parts
                        .iter()
                        .map(|p| self.generate(bundle, p.op, p.call, p.ctx)),
                )
                .await
            }
        };
        one_per_lookup(parts, &may_be_null, &mut results);
        results
    }

    /// Whether `part`'s answer may be null, by the schema [`Self::try_joint`]
    /// validates it with.
    fn may_be_null(&self, bundle: &Bundle, part: &JointPart<'_>) -> bool {
        let Some(variant) = part.op.success_output() else {
            return false;
        };
        let validator = match part.ctx.response_schema {
            Some(s) => self.schema_validator(bundle, s).ok(),
            None => variant.schema.as_ref().and_then(|schema| {
                self.validator(bundle, part.op, success_status(variant.status), schema)
                    .ok()
            }),
        };
        validator.is_some_and(|v| v.is_valid(&Value::Null))
    }

    async fn try_joint(
        &self,
        bundle: &Bundle,
        parts: &[JointPart<'_>],
        may_be_null: &[bool],
    ) -> Option<Vec<GeneratedResponse>> {
        // A marked provider leaves each part to its own generation, which
        // falls back at once.
        let provider = self.callable_provider()?;
        let mut shapes = Vec::with_capacity(parts.len());
        let mut properties = Map::new();
        for part in parts {
            if part.ctx.forced_status.is_some() {
                return None;
            }
            let variant = part.op.success_output()?;
            if media::is_non_json(part.op, variant) {
                return None;
            }
            let status = success_status(variant.status);
            let schema = part.ctx.response_schema.or(variant.schema.as_ref())?;
            let validator = match part.ctx.response_schema {
                Some(s) => self.schema_validator(bundle, s).ok()?,
                None => self.validator(bundle, part.op, status, schema).ok()?,
            };
            properties.insert(part.key.to_string(), schema.clone());
            shapes.push((variant, status, validator));
        }
        // A part that may be null may also be left out: models drop the
        // fields they mean as null.
        let keys: Vec<Value> = parts
            .iter()
            .zip(may_be_null)
            .filter(|(_, null)| !**null)
            .map(|(p, _)| Value::from(p.key))
            .collect();
        let combined = serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": keys,
        });
        let validator = self
            .schema_validator(bundle, &joint_checks(parts, may_be_null, &combined))
            .ok()?;
        let prompt_schema = compact::response_prompt_schema(bundle, &combined, &HashSet::new());
        let messages = tracing::info_span!("mb.prompt").in_scope(|| {
            prompt::build_joint_messages(
                bundle,
                parts,
                &prompt_schema,
                self.config.persona.as_deref(),
            )
        });
        let format = ResponseFormat::JsonSchema {
            name: "query".into(),
            schema: prompt_schema,
        };
        let mut usage = Usage::default();
        let (value, source) = match self
            .generate_with_llm(
                provider.as_ref(),
                &validator,
                messages,
                &format,
                &Checks {
                    fill: None,
                    echoes: Echoes::of(parts.iter().map(|p| p.call)),
                    items_envelope: false,
                    effects_envelope: false,
                    refusals: &[],
                    seed: self.repair_seed(bundle, "query", parts.iter().map(|p| p.call)),
                    cut_lists: false,
                },
                &mut usage,
            )
            .await
        {
            Ok(answer) => (answer.value, answer.source),
            Err(reason) => {
                tracing::info!(%reason, "joint generation failed; answering each field on its own");
                return None;
            }
        };
        let mut responses = Vec::with_capacity(parts.len());
        for (i, (part, (variant, status, validator))) in parts.iter().zip(shapes).enumerate() {
            let response = GeneratedResponse {
                status,
                content_type: variant.content_type.clone(),
                body: Some(value.get(part.key).cloned().unwrap_or(Value::Null)),
                source,
                usage: if i == 0 { usage } else { Usage::default() },
                fallback_reason: None,
                effects: Vec::new(),
                effect_outcomes: Vec::new(),
                dropped_effects: 0,
                new_record: false,
                patched: None,
                headers: Vec::new(),
                world_gaps: Vec::new(),
                exec_notes: serde_json::Map::new(),
            };
            let schema = part
                .ctx
                .response_schema
                .or(variant.schema.as_ref())
                .unwrap_or(&Value::Null);
            let target = Target {
                validator: &validator,
                bundle,
                schema,
                op: part.op,
            };
            let mut draws = self.call_draws(bundle, &part.op.id, status, part.call);
            responses.push(self.finish(target, part.call, &part.ctx, response, &mut draws));
        }
        Some(responses)
    }

    /// A faker-generated response for `variant`, tagged `Fallback`. The body
    /// is validated against the variant's schema (retrying other branches and
    /// draws) and, for 2xx responses, made consistent with the request and
    /// state exactly like an LLM response would be.
    pub fn fallback(
        &self,
        bundle: &Bundle,
        op: &Operation,
        variant: &OutputVariant,
        status: u16,
        call: &OperationCall,
        ctx: &GenerationContext<'_>,
    ) -> GeneratedResponse {
        let Some(schema) = &variant.schema else {
            return GeneratedResponse {
                status,
                content_type: variant.content_type.clone(),
                body: None,
                source: Source::Fallback,
                usage: Usage::default(),
                fallback_reason: None,
                effects: Vec::new(),
                effect_outcomes: Vec::new(),
                dropped_effects: 0,
                new_record: false,
                patched: None,
                headers: Vec::new(),
                world_gaps: Vec::new(),
                exec_notes: serde_json::Map::new(),
            };
        };
        if let Some(answer) = media::answer(bundle, op, variant, schema) {
            return self.media_response(bundle, op, variant, status, call, answer);
        }
        let mut draws = self.call_draws(bundle, &op.id, status, call);
        match self.validator(bundle, op, status, schema) {
            Ok(validator) => {
                let response = self.fake_response(
                    bundle,
                    variant,
                    status,
                    schema,
                    Some(&validator),
                    &mut AnswerDraws {
                        hints: self.answer_hints(bundle, op, status, call),
                        draws: &mut draws,
                    },
                );
                let target = Target {
                    validator: &validator,
                    bundle,
                    schema,
                    op,
                };
                self.finish(target, call, ctx, response, &mut draws)
            }
            Err(e) => {
                tracing::warn!(operation = %op.id, error = %e, "fallback schema cannot be validated");
                self.fake_response(
                    bundle,
                    variant,
                    status,
                    schema,
                    None,
                    &mut AnswerDraws {
                        hints: self.answer_hints(bundle, op, status, call),
                        draws: &mut draws,
                    },
                )
            }
        }
    }

    /// Compiles and caches the validator of `op`'s success answer, which
    /// [`Engine::serve_stored`] and generation check against, so that the first
    /// call needing it does not compile it (seconds for a large contract's
    /// schema). Nothing when the answer has no schema or it does not compile.
    pub fn warm_validator(&self, bundle: &Bundle, op: &Operation) {
        if let Some(variant) = op.success_output()
            && let Some(schema) = variant.schema.as_ref()
        {
            let _ = self.validator(bundle, op, success_status(variant.status), schema);
        }
    }

    /// `stored` served as `op`'s success answer, tagged `State`, when the
    /// success variant has a schema (the narrowed `response_schema` when
    /// given) and `stored` validates against it. `None` otherwise: a partial
    /// resource stored by a create is generated and overlaid instead.
    pub fn serve_stored(
        &self,
        bundle: &Bundle,
        op: &Operation,
        stored: &Value,
        response_schema: Option<&Value>,
    ) -> Option<GeneratedResponse> {
        let variant = op.success_output()?;
        let status = success_status(variant.status);
        let schema = variant.schema.as_ref()?;
        let validator = match response_schema {
            Some(narrowed) => self
                .schema_validator(bundle, narrowed)
                .inspect_err(|e| {
                    tracing::warn!(operation = %op.id, error = %e, "narrowed schema cannot be validated");
                })
                .ok()?,
            None => self
                .validator(bundle, op, status, schema)
                .inspect_err(|e| {
                    tracing::warn!(operation = %op.id, error = %e, "response schema cannot be validated");
                })
                .ok()?,
        };
        validator.is_valid(stored).then_some(())?;
        Some(GeneratedResponse {
            status,
            content_type: variant.content_type.clone(),
            body: Some(stored.clone()),
            source: Source::State,
            usage: Usage::default(),
            fallback_reason: None,
            effects: Vec::new(),
            effect_outcomes: Vec::new(),
            dropped_effects: 0,
            new_record: false,
            patched: None,
            headers: Vec::new(),
            world_gaps: Vec::new(),
            exec_notes: serde_json::Map::new(),
        })
    }

    /// `response`, an answer of `op` about to be served, whatever made it, with its
    /// base64 fields valid base64: a `format: byte` or
    /// `contentEncoding: base64` field, or the `content` beside an `encoding` of
    /// `"base64"` (or one its schema declares, which then says `"base64"`), that does
    /// not decode is encoded from its text. Any value that decodes is kept, to any
    /// bytes (a client's binary file stored and read back): only the model's own
    /// answer, checked in generation, must hold UTF-8 text in a `content`. Only a JSON 2xx body is looked at, by the
    /// narrowed `response_schema` when given, else by its status's schema; the change
    /// is kept when the body validates after it or did not before it either. Nothing is
    /// copied or validated when no field needs it.
    #[must_use]
    pub fn encode_base64(
        &self,
        bundle: &Bundle,
        op: &Operation,
        response_schema: Option<&Value>,
        response: GeneratedResponse,
    ) -> GeneratedResponse {
        if !(200..300).contains(&response.status) || response.body.is_none() {
            return response;
        }
        let Some(variant) = op.output_for_status(response.status) else {
            return response;
        };
        if media::is_non_json(op, variant) {
            return response;
        }
        let Some(schema) = response_schema.or(variant.schema.as_ref()) else {
            return response;
        };
        let Some(patched) = response
            .body
            .as_ref()
            .and_then(|body| encoded::patch(bundle, schema, body, encoded::Writer::Other))
        else {
            return response;
        };
        let validator = match response_schema {
            Some(narrowed) => self.schema_validator(bundle, narrowed),
            None => self.validator(bundle, op, response.status, schema),
        };
        let Ok(validator) = validator else {
            return response;
        };
        let keep = validator.is_valid(&patched)
            || response
                .body
                .as_ref()
                .is_some_and(|body| !validator.is_valid(body));
        if !keep {
            return response;
        }
        tracing::info!(operation = %op.id, source = response.source.as_str(), "encoded base64 fields from their text");
        GeneratedResponse {
            body: Some(patched),
            ..response
        }
    }

    /// The violations (see [`SchemaValidator::violations`]) of `stored` against the
    /// schema [`Engine::serve_stored`] checks it by: `op`'s success variant's, or the
    /// narrowed `response_schema` when given. Empty when `stored` would be served;
    /// `None` when there is no schema to check against or it does not compile.
    #[must_use]
    pub fn stored_violations(
        &self,
        bundle: &Bundle,
        op: &Operation,
        stored: &Value,
        response_schema: Option<&Value>,
    ) -> Option<Vec<(String, String)>> {
        let variant = op.success_output()?;
        let schema = variant.schema.as_ref()?;
        let validator = match response_schema {
            Some(narrowed) => self.schema_validator(bundle, narrowed).ok()?,
            None => self
                .validator(bundle, op, success_status(variant.status), schema)
                .ok()?,
        };
        Some(validator.violations(stored))
    }

    /// The violations (see [`SchemaValidator::violations`]) of `value` against `schema`,
    /// checked as [`Engine::serve_stored`] checks an answer: what a read whose answer
    /// is `schema` would make of `value`. Empty when it validates; `None` when `schema`
    /// does not compile.
    #[must_use]
    pub fn schema_violations(
        &self,
        bundle: &Bundle,
        schema: &Value,
        value: &Value,
    ) -> Option<Vec<(String, String)>> {
        Some(
            self.schema_validator(bundle, schema)
                .ok()?
                .violations(value),
        )
    }

    /// Stored `record` as `op` answers it: in the envelope or the one-item array its
    /// identity says the answer holds it in, else as it is. An envelope also gets the
    /// other members its schema (the narrowed `response_schema` when given) requires,
    /// as Cal.com's `{status, data}` does its `status`: the value `kept` holds for it
    /// (what the API answered in an envelope of this shape before), else the value the
    /// member's schema fixes (a `const`, a one-value `enum`, a `default`), else its
    /// example when that suits it and is not a boolean's. So does each object deeper
    /// around the record ([`mb_mcm::Identity::envelope_levels`]: a Relay edge's
    /// `__typename` and `cursor` around `/noteEdge/node`), from what `kept` holds under
    /// the members leading to it. `None` when a required member has none of these: a
    /// guess is no answer, and the read is generated instead. The record is not
    /// changed; whether the answer suits its schema is for [`Engine::serve_stored`] to
    /// say.
    #[must_use]
    pub fn held_answer(
        &self,
        bundle: &Bundle,
        op: &Operation,
        record: &Value,
        kept: Option<&Map<String, Value>>,
        response_schema: Option<&Value>,
    ) -> Option<Value> {
        let Some(identity) = op.identity.as_ref().filter(|i| i.record.is_some()) else {
            return Some(record.clone());
        };
        let mut answer = identity.answer_holding(record.clone(), None);
        let Some(schema) = response_schema.or_else(|| op.success_output()?.schema.as_ref()) else {
            return Some(answer);
        };
        // Each object around the record, outermost first: a Relay edge's
        // `{noteEdge: {__typename, node}}` as much as the answer's top.
        for (path, member) in identity.envelope_levels() {
            let pointer = json_pointer(path);
            let (Some(level), Some(envelope)) = (
                consistency::schema_at(bundle, schema, &pointer),
                answer.pointer_mut(&pointer).and_then(Value::as_object_mut),
            ) else {
                break;
            };
            let kept = kept.and_then(|kept| {
                path.iter()
                    .try_fold(kept, |at, token| at.get(token)?.as_object())
            });
            self.fill_envelope(bundle, &level, envelope, member, kept)?;
        }
        Some(answer)
    }

    /// Fills the members object `schema` requires of `envelope` that it lacks, but
    /// `member` (what the envelope holds), as [`Engine::held_answer`] does: the value
    /// `kept` holds for it, else the value the member's schema fixes (a `const`, a
    /// one-value `enum`, a `default`), else its example when that suits it and is not
    /// a boolean's. `None` when a required member has none of these.
    #[must_use]
    pub fn fill_envelope(
        &self,
        bundle: &Bundle,
        schema: &Value,
        envelope: &mut Map<String, Value>,
        member: &str,
        kept: Option<&Map<String, Value>>,
    ) -> Option<()> {
        let schema = consistency::non_null(bundle, schema);
        for name in consistency::required_members(bundle, schema) {
            if name == member || envelope.contains_key(&name) {
                continue;
            }
            let member_schema = consistency::property_schema(bundle, schema, &name)?;
            let value = kept
                .and_then(|k| k.get(&name))
                .cloned()
                .or_else(|| self.told_value(bundle, &member_schema))?;
            envelope.insert(name, value);
        }
        Some(())
    }

    /// The value an envelope member's schema tells, as [`Engine::fill_envelope`] takes
    /// it: the one it fixes (a `const`, a one-value `enum`, a `default`), else its
    /// example when that suits it and is not a boolean's.
    fn told_value(&self, bundle: &Bundle, member_schema: &Value) -> Option<Value> {
        consistency::fixed_value(bundle, member_schema).or_else(|| {
            let example = consistency::example_value(bundle, member_schema)?;
            let validator = self.schema_validator(bundle, member_schema).ok()?;
            validator.is_valid(&example).then_some(example)
        })
    }

    /// Values for the members `op`'s answer envelope (its success schema, the narrowed
    /// `response_schema` when given) requires beside its record whose schema tells no
    /// value (see [`Engine::fill_envelope`]): envelope metadata that is not the
    /// record's, which the state-first executor renders from the faker
    /// (`docs/superpowers/specs/2026-11-06-state-first-engine-design.md`, §4). A
    /// boolean is `true`, as the answer it is in is a success (a random one could say
    /// `success: false`), a list that may be empty is `[]` (a success's `userErrors`
    /// lists none); any other is drawn
    /// from the engine's seed (`0` without one) mixed with the contract, the operation
    /// and the member, so every read of the operation answers them the same. Empty
    /// when the answer holds its record in no envelope. The draws of an object deeper
    /// around the record ([`mb_mcm::Identity::envelope_levels`]) are under the members
    /// leading to it (`{noteEdge: {cursor}}`), as [`Engine::held_answer`] reads them;
    /// a level that draws nothing leaves no object.
    #[must_use]
    pub fn envelope_draws(
        &self,
        bundle: &Bundle,
        op: &Operation,
        response_schema: Option<&Value>,
    ) -> Map<String, Value> {
        let mut drawn = Map::new();
        let (Some(identity), Some(schema)) = (
            op.identity.as_ref(),
            response_schema.or_else(|| op.success_output()?.schema.as_ref()),
        ) else {
            return drawn;
        };
        // Each object around the record, outermost first; a deeper one's draws are
        // kept under the members leading to it (`{noteEdge: {cursor}}`).
        for (path, member) in identity.envelope_levels() {
            let Some(level) = consistency::schema_at(bundle, schema, &json_pointer(path)) else {
                break;
            };
            let level = consistency::non_null(bundle, &level);
            let mut here = Map::new();
            for name in consistency::required_members(bundle, level) {
                if name == member {
                    continue;
                }
                let Some(member_schema) = consistency::property_schema(bundle, level, &name) else {
                    continue;
                };
                if self.told_value(bundle, &member_schema).is_some() {
                    continue;
                }
                // The answer is a success: a boolean beside its record says so.
                if consistency::declares_boolean(bundle, &member_schema) {
                    here.insert(name, Value::Bool(true));
                    continue;
                }
                // A list beside the record (GraphQL's `userErrors`, `warnings`) holds
                // nothing on a success.
                if consistency::declares_empty_array(bundle, &member_schema) {
                    here.insert(name, Value::Array(Vec::new()));
                    continue;
                }
                let validator = self.schema_validator(bundle, &member_schema).ok();
                // The top level's draws as they always were; a deeper one's by its path.
                let key = path.iter().fold(String::new(), |k, t| k + t + "/") + &name;
                let mut draws = seed::Draws::seeded(
                    self.faker_seed.unwrap_or_default(),
                    &[&bundle.source_digest, &op.id, "envelope", &key],
                    &[],
                );
                let (value, valid) = self.fake_checked(
                    bundle,
                    &member_schema,
                    validator.as_deref(),
                    &FakerHints::default(),
                    &mut draws,
                );
                if valid {
                    here.insert(name, value);
                }
            }
            // A level that draws nothing leaves no object for it.
            if here.is_empty() {
                continue;
            }
            let into = path.iter().try_fold(&mut drawn, |at, token| {
                at.entry(token.clone())
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
            });
            if let Some(into) = into {
                into.extend(here);
            }
        }
        drawn
    }

    /// The branch of union `schema` that `value` is of: the one its discriminator names
    /// (see [`consistency::tagged_branch`]), else the one contradicting fewest of its
    /// pinned members ([`consistency::pinned_mismatches`]), then with the fewest
    /// violations, the first of equals. `None` when `schema` is no union.
    #[must_use]
    pub fn union_branch(&self, bundle: &Bundle, schema: &Value, value: &Value) -> Option<Value> {
        let (branches, tag) = consistency::union_branches(bundle, schema)?;
        if let Some(tag) = tag
            && let Some(found) = consistency::tagged_branch(bundle, schema, branches, tag, value)
        {
            return Some(found.clone());
        }
        branches
            .iter()
            .enumerate()
            .min_by_key(|(i, branch)| {
                let violations = self
                    .schema_violations(bundle, branch, value)
                    .map_or(usize::MAX, |v| v.len());
                (
                    consistency::pinned_mismatches(bundle, branch, value),
                    violations,
                    *i,
                )
            })
            .map(|(_, branch)| branch.clone())
    }

    /// The schema of the value at JSON `pointer` of `instance`, an instance of
    /// `schema` ([`consistency::schema_at`]), stepping into each union on the way
    /// through the branch the value it is the schema of is of ([`Engine::union_branch`]).
    #[must_use]
    pub fn schema_at(
        &self,
        bundle: &Bundle,
        schema: &Value,
        pointer: &str,
        instance: &Value,
    ) -> Option<Value> {
        consistency::schema_at_with(bundle, schema, pointer, &|union, at| {
            self.union_branch(bundle, union, instance.pointer(at)?)
        })
    }

    /// A faker value for the member at JSON `pointer` of `instance`, an instance of
    /// `schema` ([`Engine::schema_at`]), valid against that member's schema: what
    /// replaces one member of an answer built from a stored record that breaks the
    /// answer's schema, the rest kept. Drawn from `seed` mixed with the contract and
    /// `labels` (what names the member: its record and its place in it), so every
    /// answer holding that member of that record draws it alike. `None` when the
    /// pointer names nothing the schema declares, or no draw validates.
    #[must_use]
    pub fn draw_at(
        &self,
        bundle: &Bundle,
        (schema, instance): (&Value, &Value),
        pointer: &str,
        (seed, labels): (u64, &[&str]),
    ) -> Option<Value> {
        let member_schema = self.schema_at(bundle, schema, pointer, instance)?;
        let validator = self.schema_validator(bundle, &member_schema).ok()?;
        let mut mixed: Vec<&str> = vec![&bundle.source_digest, "redraw"];
        mixed.extend_from_slice(labels);
        let mut draws = seed::Draws::seeded(seed, &mixed, &[]);
        let (value, valid) = self.fake_checked(
            bundle,
            &member_schema,
            Some(validator.as_ref()),
            &FakerHints::default(),
            &mut draws,
        );
        valid.then_some(value)
    }

    /// A `404` for a resource the session does not hold: the operation's
    /// declared `404` response (or its `default`); else the status
    /// it declares for that (a `410`, or its one declared
    /// client error that is not about who asks); else a problem+json `404` body with
    /// `detail`. A declared body is [`Engine::error_answer`]'s for
    /// [`error_body::ErrorCause::Missing`], its message-like members saying `detail`.
    /// Always tagged `State`.
    pub async fn not_found(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        detail: &str,
    ) -> GeneratedResponse {
        let code = op
            .output_for_status(404)
            .map(|_| 404)
            .or_else(|| missing_status(op));
        let declared = match code {
            Some(code) => {
                self.error_answer(bundle, op, call, code, error_body::ErrorCause::Missing)
                    .await
            }
            None => None,
        };
        let declared = declared.map(|response| {
            let response = self.with_facts(
                bundle,
                op,
                response,
                (
                    &error_body::RefusalFacts::message(detail),
                    error_body::ErrorCause::Missing,
                ),
            );
            self.with_own_status(bundle, op, response)
        });
        let mut response = declared.unwrap_or_else(|| GeneratedResponse {
            status: 404,
            content_type: Some("application/problem+json".into()),
            body: Some(serde_json::json!({
                "type": "about:blank",
                "title": "Not Found",
                "status": 404,
                "detail": detail,
            })),
            source: Source::State,
            usage: Usage::default(),
            fallback_reason: None,
            effects: Vec::new(),
            effect_outcomes: Vec::new(),
            dropped_effects: 0,
            new_record: false,
            patched: None,
            headers: Vec::new(),
            world_gaps: Vec::new(),
            exec_notes: serde_json::Map::new(),
        });
        response.source = Source::State;
        response.fallback_reason = None;
        response
    }

    /// The refusal a create answered as a success for a record held already deserves: the
    /// declared status its refusal offer would name first (see [`guards::refusal_codes`]:
    /// a `409` before a `412` or a `422`, a `400` only alone), rendered as an LLM's
    /// refusal is, with `answered`'s source and usage. `None` when `op` declares none.
    #[must_use]
    pub fn refuse_repeat(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        answered: &GeneratedResponse,
    ) -> Option<GeneratedResponse> {
        let code = guards::refusal_codes(op).first().copied()?;
        let field = op.identity.as_ref().map_or("id", |i| i.field.as_str());
        let repeated = [field.to_string()];
        let refusal = Refusal {
            code,
            repeated: &repeated,
            written: None,
        };
        Some(self.refused(bundle, op, call, refusal, (answered.source, answered.usage)))
    }

    /// The refusal `code` of a create that repeats the value of request member `member`
    /// a stored record holds, decided by the caller from what the contract says of it:
    /// `op`'s response declared for `code`, by that status or `default`, rendered as an
    /// LLM's refusal is, its body taking what the contract says of that repeat (see
    /// [`contract_values`]), with `answered`'s source and usage. `None` when `op`
    /// declares no response for `code`.
    #[must_use]
    pub fn refuse_repeated_value(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        (code, member): (u16, &str),
        answered: &GeneratedResponse,
    ) -> Option<GeneratedResponse> {
        let repeated = [member.to_string()];
        guards::declares_code(op, code).then(|| {
            let refusal = Refusal {
                code,
                repeated: &repeated,
                written: None,
            };
            self.refused(bundle, op, call, refusal, (answered.source, answered.usage))
        })
    }

    /// A refusal decided from state alone, before generating (a unique value
    /// another record holds, a stale concurrency token, a record the description says
    /// is gone): `op`'s response declared for `code`, by that status or `default`, its
    /// body [`Engine::error_answer`]'s for `cause` (written once per operation, status and
    /// cause by the model, else the faker's), refusing the repeated value of `facts`'
    /// members, with `facts` laid over it while it still validates: their message in
    /// its message-like member, and their members in its path-like ones (see
    /// [`error_body::with_reasons`]). Tagged `State` (`Fallback` when the faker could
    /// not make its body valid), with the usage of a body written now. `None` when `op`
    /// declares no response for `code`, by that status or, for a 4xx or 5xx, by a
    /// `default` one (whose schema the body then follows).
    pub async fn refuse_held(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        code: u16,
        cause: error_body::ErrorCause,
        facts: &error_body::RefusalFacts,
    ) -> Option<GeneratedResponse> {
        if !guards::declares_code(op, code) {
            return None;
        }
        // A refusal that states its code and message leaves the model nothing to say
        // when the faker's body carries both and has no other free text: it stands,
        // with no wait on a model. Otherwise the body is written as other refusals' are.
        let stated = matches!(cause, error_body::ErrorCause::Refused)
            && facts.code().is_some()
            && !facts.text().is_empty();
        let mut faked = None;
        if stated {
            let response = self
                .error_answer_repeating(bundle, op, call, (code, cause), (facts.members(), false))
                .await?;
            let response = self.with_facts(bundle, op, response, (facts, cause));
            if self.stated_refusal_stands(bundle, op, &response, facts) {
                faked = Some(response);
            }
        }
        let response = match faked {
            Some(response) => response,
            None => {
                let response = self
                    .error_answer_repeating(
                        bundle,
                        op,
                        call,
                        (code, cause),
                        (facts.members(), true),
                    )
                    .await?;
                self.with_facts(bundle, op, response, (facts, cause))
            }
        };
        let mut response = self.with_own_status(bundle, op, response);
        tracing::info!(operation = %op.id, status = code, cause = ?cause, "the call was refused from state with a declared error");
        response.source = if response.fallback_reason.is_some() {
            Source::Fallback
        } else {
            Source::State
        };
        Some(response)
    }

    /// `response`, an error body the mock answers itself, saying its own HTTP status
    /// where its schema shows a member holds it (an integer `status`, or a string
    /// member shown as a 3-digit HTTP status, at the top level or in an array of error
    /// objects), each change kept only while the body still validates: a body the
    /// model wrote once serves every later status it is kept for, and states the
    /// status it is answered with, not the one it wrote. Run once, after the call's
    /// facts are laid over it.
    #[must_use]
    pub fn with_own_status(
        &self,
        bundle: &Bundle,
        op: &Operation,
        response: GeneratedResponse,
    ) -> GeneratedResponse {
        let status = response.status;
        self.with_own_status_in(bundle, op, status, response)
    }

    /// [`Engine::with_own_status`] for a body in the shape of the response `op`
    /// declares for `shape` while answered with another status (an undeclared status
    /// answered in a declared error's shape): the body's status members say the status
    /// it is answered with.
    #[must_use]
    pub fn with_own_status_in(
        &self,
        bundle: &Bundle,
        op: &Operation,
        shape: u16,
        response: GeneratedResponse,
    ) -> GeneratedResponse {
        let schema = op
            .output_for_status(shape)
            .filter(|variant| !media::is_non_json(op, variant))
            .and_then(|variant| variant.schema.as_ref());
        match (schema, self.error_validator(bundle, op, shape)) {
            (Some(schema), Some(validator)) => {
                with_http_status(&validator, bundle, schema, response)
            }
            _ => response,
        }
    }

    /// `response`, an error body the mock answers itself, with `facts` laid over it:
    /// their message in its message-like member ([`error_body::set_message`]), then
    /// their message and members in the members that name the reasons and the
    /// violated field ([`error_body::with_reasons`]), each change kept only while the
    /// body still validates.
    fn with_facts(
        &self,
        bundle: &Bundle,
        op: &Operation,
        mut response: GeneratedResponse,
        (facts, cause): (&error_body::RefusalFacts, error_body::ErrorCause),
    ) -> GeneratedResponse {
        let schema = op
            .output_for_status(response.status)
            .filter(|variant| !media::is_non_json(op, variant))
            .and_then(|variant| variant.schema.as_ref());
        let (Some(schema), Some(body)) = (schema, response.body.take()) else {
            return response;
        };
        let mut body = body;
        let validator = self.error_validator(bundle, op, response.status);
        let message = facts.text();
        if !message.is_empty() {
            let unchanged = body.clone();
            error_body::set_message(&mut body, schema, &bundle.defs, message);
            let reasons = [message.to_string()];
            let violations = facts.violations();
            body = match &validator {
                Some(validator) if validator.is_valid(&body) => {
                    error_body::with_reasons(validator, body, &reasons, &violations)
                }
                Some(validator) => {
                    error_body::with_reasons(validator, unchanged, &reasons, &violations)
                }
                None => body,
            };
        }
        // The code: the one the refusal says, else one the schema itself gives for
        // the cause (an `enum` or `const` value naming it; never an example).
        let code = match facts.code() {
            Some(code) => Some(Value::String(code.to_string())),
            None => error_body::declared_code(schema, &bundle.defs, cause),
        };
        if let (Some(code), Some(validator)) = (code, &validator) {
            body = error_body::place_code(validator, body, schema, &bundle.defs, &code);
        }
        response.body = Some(body);
        response
    }

    /// The declared error status an LLM refused a call with (see [`guards::refusals`]),
    /// rendered as a forced status's is offline: the contract's response for that
    /// status, the body the LLM wrote for it when it is valid against that response's
    /// schema, else faker-filled, then holding what the contract names for its members
    /// (see [`contract_values`]) and saying its own status ([`Self::with_own_status`]).
    /// Tagged with the LLM's `source`, as the LLM chose it,
    /// and with no effects; a body the faker could not make valid is tagged `Fallback`,
    /// with its reason.
    fn refused(
        &self,
        bundle: &Bundle,
        op: &Operation,
        call: &OperationCall,
        refusal: Refusal<'_>,
        (source, usage): (Source, Usage),
    ) -> GeneratedResponse {
        let code = refusal.code;
        let ctx = GenerationContext {
            forced_status: Some(code),
            ..GenerationContext::default()
        };
        let mut response = match op.output_for_status(code) {
            Some(variant) => {
                let written = self.written_refusal(bundle, op, variant, code, refusal.written);
                let only_empty = written.is_some();
                let mut response =
                    written.unwrap_or_else(|| self.fallback(bundle, op, variant, code, call, &ctx));
                self.fill_contract_values(
                    bundle,
                    op,
                    variant,
                    &mut response,
                    (refusal.repeated, only_empty),
                );
                self.with_own_status(bundle, op, response)
            }
            // Not offered: a refusal names only a status the operation declares.
            None => GeneratedResponse {
                status: code,
                content_type: None,
                body: None,
                source,
                usage,
                fallback_reason: None,
                effects: Vec::new(),
                effect_outcomes: Vec::new(),
                dropped_effects: 0,
                new_record: false,
                patched: None,
                headers: Vec::new(),
                world_gaps: Vec::new(),
                exec_notes: serde_json::Map::new(),
            },
        };
        tracing::info!(operation = %op.id, status = code, "the call was refused with a declared error");
        // A body the faker could not make valid says so, as a fallback's does.
        if response.fallback_reason.is_none() {
            response.source = source;
        } else {
            response.source = Source::Fallback;
        }
        response.usage = usage;
        response
    }

    /// The error body an LLM wrote for its refusal with `code`, as the response
    /// `variant` declares it: `None` unless it is JSON valid against the response's
    /// schema, declared by that status itself.
    fn written_refusal(
        &self,
        bundle: &Bundle,
        op: &Operation,
        variant: &OutputVariant,
        code: u16,
        written: Option<Value>,
    ) -> Option<GeneratedResponse> {
        let body = written?;
        if variant.status != StatusSelector::Code(code) || media::is_non_json(op, variant) {
            return None;
        }
        let schema = variant.schema.as_ref()?;
        let validator = self.validator(bundle, op, code, schema).ok()?;
        if !validator.is_valid(&body) {
            tracing::info!(operation = %op.id, status = code, "a refusal's error body is not valid: the faker's is served");
            return None;
        }
        Some(GeneratedResponse {
            status: code,
            content_type: variant.content_type.clone(),
            body: Some(body),
            source: Source::Llm,
            usage: Usage::default(),
            fallback_reason: None,
            effects: Vec::new(),
            effect_outcomes: Vec::new(),
            dropped_effects: 0,
            new_record: false,
            patched: None,
            headers: Vec::new(),
            world_gaps: Vec::new(),
            exec_notes: serde_json::Map::new(),
        })
    }

    /// The members of `response`, a body the mock built itself for `variant`, that the
    /// contract names a value for, holding it (see [`contract_values`]); `repeated`
    /// names the request members whose repeated value it refuses, if any, and with
    /// `only_empty` (a valid body an LLM wrote) only members it left empty take one.
    fn fill_contract_values(
        &self,
        bundle: &Bundle,
        op: &Operation,
        variant: &OutputVariant,
        response: &mut GeneratedResponse,
        (repeated, only_empty): (&[String], bool),
    ) {
        if media::is_non_json(op, variant) {
            return;
        }
        let (Some(schema), Some(body)) = (variant.schema.as_ref(), response.body.take()) else {
            return;
        };
        let body = match self.validator(bundle, op, response.status, schema) {
            Ok(validator) => contract_values::fill(
                bundle,
                &validator,
                (schema, response.status),
                contract_values::Prose {
                    description: variant.description.as_deref(),
                    info: bundle.description.as_deref(),
                    repeated,
                    resource: op.resource_type.as_deref(),
                    request: &guards::request_members(bundle, op),
                    only_empty,
                },
                body,
            ),
            Err(_) => body,
        };
        response.body = Some(body);
    }

    /// Post-process a generated response: reflect request and state, keep
    /// the persona's formats, give a list read unique item ids, then apply
    /// the scenario's `set` patch.
    fn finish(
        &self,
        target: Target<'_>,
        call: &OperationCall,
        ctx: &GenerationContext<'_>,
        response: GeneratedResponse,
        draws: &mut seed::Draws,
    ) -> GeneratedResponse {
        let Target {
            validator,
            bundle,
            schema,
            op,
        } = target;
        // The model's (or the faker's) own answer, before the request is reflected in
        // it: a base64 `content` it wrote must be text.
        let response = encode_base64(validator, bundle, schema, response, encoded::Writer::Model);
        // A create reflects the defaults of what its body leaves out; a scenario's
        // `set` still beats them.
        let defaulted = prompt::with_body_defaults(bundle, op, call);
        let reflected = defaulted.as_ref().unwrap_or(call);
        // A `PATCH`'s `null`s that remove a member are no value to reflect: the member
        // goes from the answer after (see [`merge_patch`]). A request that sends the
        // record an answer holds in an envelope (`{data: Deal}`) names its places in
        // the record, so they are found by the record's schema and removed there.
        let in_record = op.identity.as_ref().and_then(|identity| {
            let body = reflected.body.as_ref()?;
            if identity.record.is_none() || identity.record_in(body).is_some() {
                return None;
            }
            Some((identity, record_schema(bundle, identity, schema)?))
        });
        let removed = merge_patch::removals(
            bundle,
            op,
            reflected,
            in_record.as_ref().map_or(schema, |(_, record)| record),
        );
        let stripped = (!removed.is_empty()).then(|| OperationCall {
            body: reflected
                .body
                .as_ref()
                .map(|body| merge_patch::without(body, &removed)),
            ..reflected.clone()
        });
        let reflected = stripped.as_ref().unwrap_or(reflected);
        let response = match self.record_target(bundle, op, schema) {
            Some((record_op, record_validator)) => reflect_record(
                (validator, &record_validator),
                (op, &record_op),
                reflected,
                ctx,
                response,
            ),
            None => reflect(validator, op, reflected, ctx, response),
        };
        let response = without_removed(
            validator,
            response,
            &removed,
            in_record.map(|(identity, _)| identity),
        );
        let response = self.keep_persona_formats(validator, call, response, draws);
        let response = if matches!(op.kind, OperationKind::Query)
            && ctx.target.is_none()
            && (200..300).contains(&response.status)
        {
            self.unique_list_ids(bundle, schema, op, validator, response, draws)
        } else {
            response
        };
        let response = with_http_status(validator, bundle, schema, response);
        let response = apply_scenario(validator, op, call, ctx, response);
        // Last, so nothing above (a reflected request, a persona format, a
        // scenario's `set`) leaves a base64 field undecodable; what they wrote is kept
        // whenever it decodes (a client's binary file).
        encode_base64(validator, bundle, schema, response, encoded::Writer::Other)
    }

    /// A 2xx body whose values break a format the persona declares, patched
    /// (values the path or request body set are kept).
    fn keep_persona_formats(
        &self,
        validator: &SchemaValidator,
        call: &OperationCall,
        mut response: GeneratedResponse,
        draws: &mut seed::Draws,
    ) -> GeneratedResponse {
        if self.persona_formats.is_empty() || !(200..300).contains(&response.status) {
            return response;
        }
        let Some(body) = &response.body else {
            return response;
        };
        let mut protected: Vec<&Value> = call.path_params.values().collect();
        if let Some(Value::Object(request)) = &call.body {
            protected.extend(request.values());
        }
        if let Some(patched) =
            self.persona_formats
                .apply_with(validator, body, &protected, &mut draws.rng)
        {
            tracing::info!(operation = %call.operation_id, "patched values to the persona's formats");
            response.body = Some(patched);
        }
        response
    }

    /// A list body whose items share an identity gets a fresh value for
    /// each later duplicate, kept only if the whole body still validates.
    fn unique_list_ids(
        &self,
        bundle: &Bundle,
        schema: &Value,
        op: &Operation,
        validator: &SchemaValidator,
        mut response: GeneratedResponse,
        draws: &mut seed::Draws,
    ) -> GeneratedResponse {
        let Some(body) = &response.body else {
            return response;
        };
        let field = consistency::item_identity(bundle, op, body);
        let Some(items) = consistency::list_items(body) else {
            return response;
        };
        let mut seen = std::collections::HashSet::new();
        let duplicate = items
            .iter()
            .filter_map(|item| mb_mcm::member_at(item, &field))
            .any(|id| !seen.insert(id.to_string()));
        if !duplicate {
            return response;
        }
        let Some(id_schema) = consistency::item_schema(bundle, schema, body)
            .and_then(|item| consistency::property_schema(bundle, &item, &field))
        else {
            return response;
        };
        let mut fixed = body.clone();
        let Some(items) = consistency::list_items_mut(&mut fixed) else {
            return response;
        };
        let mut used: std::collections::HashSet<String> = items
            .iter()
            .filter_map(|item| mb_mcm::member_at(item, &field))
            .map(Value::to_string)
            .collect();
        let mut kept = std::collections::HashSet::new();
        for item in items.iter_mut() {
            let Some(id) = mb_mcm::member_at(item, &field) else {
                continue;
            };
            if kept.insert(id.to_string()) {
                continue;
            }
            let fresh = (0..IDENTITY_DRAWS)
                .map(|_| self.fake_field(bundle, &field, &id_schema, draws))
                .find(|v| !v.is_null() && !used.contains(&v.to_string()));
            if let Some(fresh) = fresh {
                used.insert(fresh.to_string());
                kept.insert(fresh.to_string());
                mb_mcm::set_member_at(item, &field, fresh);
            }
        }
        if validator.is_valid(&fixed) {
            response.body = Some(fixed);
        }
        response
    }

    /// For an operation whose answer holds its record (see [`mb_mcm::RecordAt`]):
    /// the operation as one answering the record itself, and the validator of the
    /// record's schema in `schema`, so that the record is what reflects the request
    /// and the stored target.
    fn record_target(
        &self,
        bundle: &Bundle,
        op: &Operation,
        schema: &Value,
    ) -> Option<(Operation, Arc<SchemaValidator>)> {
        let identity = op.identity.as_ref()?;
        let record = record_schema(bundle, identity, schema)?;
        let validator = self.schema_validator(bundle, &record).ok()?;
        let mut record_op = op.clone();
        if let Some(identity) = record_op.identity.as_mut() {
            identity.record = None;
        }
        Some((record_op, validator))
    }

    /// `body` (a create's answer) with its identity field (`op`'s, else
    /// `id`) replaced by a different faker value that keeps it valid
    /// against `op`'s success schema; `None` when none is found.
    pub fn fresh_identity(&self, bundle: &Bundle, op: &Operation, body: &Value) -> Option<Value> {
        let status = success_status(op.success_output()?.status);
        self.fresh_identity_at(bundle, op, status, body, 0)
    }

    /// [`Engine::fresh_identity`] for an answer of `status`, drawn anew for
    /// each `attempt`: a fixed seed and the same body otherwise draw the same
    /// identity, however taken it is. A record that holds no identity (or a
    /// `null` one) is given one, drawn as the schema declares the member.
    pub fn fresh_identity_at(
        &self,
        bundle: &Bundle,
        op: &Operation,
        status: u16,
        body: &Value,
        attempt: u32,
    ) -> Option<Value> {
        let schema = op.output_for_status(status)?.schema.as_ref()?;
        let validator = self.validator(bundle, op, status, schema).ok()?;
        let identity = op.identity.as_ref();
        let field = identity.map_or("id", |i| i.field.as_str());
        let record = match identity {
            Some(identity) => identity.record_in(body)?,
            None => body,
        };
        // A record with no identity at all (a model that wrote only what the schema
        // requires) is given one the same way.
        if !record.is_object() {
            return None;
        }
        let current = mb_mcm::member_at(record, field).filter(|v| !v.is_null());
        let record_schema = match identity {
            Some(identity) if identity.record.is_some() => record_schema(bundle, identity, schema)?,
            _ => schema.clone(),
        };
        let id_schema = consistency::property_schema(bundle, &record_schema, field)?;
        // Seeded by the body whose identity it replaces: the same
        // collision gets the same fresh identity.
        let retry = Value::from(attempt);
        let keys = [body, &retry];
        let keys = if attempt == 0 { &keys[..1] } else { &keys[..] };
        let mut draws = seed::Draws::new(
            self.faker_seed,
            &[&bundle.source_digest, &op.id, "identity"],
            keys,
        );
        (0..IDENTITY_DRAWS).find_map(|_| {
            let fresh = self.fake_field(bundle, field, &id_schema, &mut draws);
            if fresh.is_null() || Some(&fresh) == current {
                return None;
            }
            let mut candidate = body.clone();
            let record = match identity {
                Some(identity) => identity.record_in_mut(&mut candidate)?,
                None => &mut candidate,
            };
            mb_mcm::set_member_at(record, field, fresh).then_some(())?;
            validator.is_valid(&candidate).then_some(candidate)
        })
    }

    fn fake_response(
        &self,
        bundle: &Bundle,
        variant: &OutputVariant,
        status: u16,
        schema: &Value,
        validator: Option<&SchemaValidator>,
        answer: &mut AnswerDraws<'_>,
    ) -> GeneratedResponse {
        // The response's media-type examples shape the draw as the schema's own do
        // (an object body's id in the shape one shows, see `faker`).
        let with_examples = (!variant.examples.is_empty())
            .then(|| serde_json::json!({"allOf": [schema, {"examples": variant.examples}]}));
        let schema = with_examples.as_ref().unwrap_or(schema);
        let (body, valid) =
            self.fake_checked(bundle, schema, validator, &answer.hints, answer.draws);
        GeneratedResponse {
            status,
            content_type: variant.content_type.clone(),
            body: Some(body),
            source: Source::Fallback,
            usage: Usage::default(),
            fallback_reason: (!valid).then(|| FAKER_INVALID_REASON.to_string()),
            effects: Vec::new(),
            effect_outcomes: Vec::new(),
            dropped_effects: 0,
            new_record: false,
            patched: None,
            headers: Vec::new(),
            world_gaps: Vec::new(),
            exec_notes: serde_json::Map::new(),
        }
    }

    /// The answer of a response in a non-JSON media type (see [`media`]):
    /// the declared example, a faker value or no body, never the LLM's.
    fn media_response(
        &self,
        bundle: &Bundle,
        op: &Operation,
        variant: &OutputVariant,
        status: u16,
        call: &OperationCall,
        answer: media::MediaAnswer<'_>,
    ) -> GeneratedResponse {
        let (body, faker_note) = match answer {
            // The declared example (or the value the schema fixes) is the
            // contract's own answer, not a fallback.
            media::MediaAnswer::Example(example) => {
                return GeneratedResponse {
                    status,
                    content_type: variant.content_type.clone(),
                    body: Some(example.into_owned()),
                    source: Source::Example,
                    usage: Usage::default(),
                    fallback_reason: None,
                    effects: Vec::new(),
                    effect_outcomes: Vec::new(),
                    dropped_effects: 0,
                    new_record: false,
                    patched: None,
                    headers: Vec::new(),
                    world_gaps: Vec::new(),
                    exec_notes: serde_json::Map::new(),
                };
            }
            media::MediaAnswer::Empty => (None, None),
            media::MediaAnswer::Fake(schema) => {
                let validator = self.validator(bundle, op, status, schema).ok();
                let mut draws = self.call_draws(bundle, &op.id, status, call);
                let fake = self.fake_response(
                    bundle,
                    variant,
                    status,
                    schema,
                    validator.as_deref(),
                    &mut AnswerDraws {
                        hints: self.answer_hints(bundle, op, status, call),
                        draws: &mut draws,
                    },
                );
                (fake.body, fake.fallback_reason)
            }
        };
        GeneratedResponse {
            status,
            content_type: variant.content_type.clone(),
            body,
            source: Source::Fallback,
            usage: Usage::default(),
            fallback_reason: Some(with_faker_note(
                NON_JSON_MEDIA_REASON.to_string(),
                faker_note,
            )),
            effects: Vec::new(),
            effect_outcomes: Vec::new(),
            dropped_effects: 0,
            new_record: false,
            patched: None,
            headers: Vec::new(),
            world_gaps: Vec::new(),
            exec_notes: serde_json::Map::new(),
        }
    }

    /// A faker value for object member `field` of schema `schema`, so the
    /// faker's name-based rules (id ranges) apply.
    fn fake_field(
        &self,
        bundle: &Bundle,
        field: &str,
        schema: &Value,
        draws: &mut seed::Draws,
    ) -> Value {
        self.fake_member(bundle, field, schema, &FakerHints::default(), draws)
    }

    /// [`Engine::fake_field`], with `hints` (request values echoed into the member
    /// named for them, where they fit its schema).
    fn fake_member(
        &self,
        bundle: &Bundle,
        field: &str,
        schema: &Value,
        hints: &FakerHints,
        draws: &mut seed::Draws,
    ) -> Value {
        let field = mb_mcm::leaf_member(field);
        let wrapper = serde_json::json!({
            "type": "object",
            "required": [field],
            "properties": {field: schema},
        });
        self.fake_value(bundle, &wrapper, None, hints, draws)
            .get(field)
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// A faker value for `schema` from `draws`, validated by `validator`
    /// when given: other `oneOf`/`anyOf` branches and fresh draws are tried
    /// before an invalid value is accepted.
    pub(crate) fn fake_value(
        &self,
        bundle: &Bundle,
        schema: &Value,
        validator: Option<&SchemaValidator>,
        hints: &FakerHints,
        draws: &mut seed::Draws,
    ) -> Value {
        self.fake_checked(bundle, schema, validator, hints, draws).0
    }

    /// [`Engine::fake_value`], and whether the value validated (always
    /// `true` without a validator). An invalid value is logged and counted
    /// ([`FAKER_INVALID_METRIC`]).
    fn fake_checked(
        &self,
        bundle: &Bundle,
        schema: &Value,
        validator: Option<&SchemaValidator>,
        hints: &FakerHints,
        draws: &mut seed::Draws,
    ) -> (Value, bool) {
        // One schema and cost table for every attempt (and every call):
        // building them walks the schema.
        let setup = self.fake_setup(bundle, schema);
        let mut faker = Faker::new(self.config.faker_depth).with_hints(hints.clone());
        if draws.seeded {
            // A seeded answer does not move with the clock.
            faker = faker.with_now(seed::SEEDED_NOW);
        }
        let mut first: Option<Value> = None;
        for attempt in 0..FALLBACK_ATTEMPTS {
            let candidate =
                faker.fake_with_costs(&setup.schema, Some(attempt), &setup.costs, &mut draws.rng);
            match validator {
                Some(v) if !v.is_valid(&candidate) => {
                    first.get_or_insert(candidate);
                }
                _ => return (candidate, true),
            }
        }
        tracing::warn!("{FAKER_INVALID_REASON}");
        metrics::counter!(FAKER_INVALID_METRIC).increment(1);
        (first.unwrap_or(Value::Null), false)
    }

    /// `schema` (a response of `op` with `status`) shaped to the output
    /// budget for `call`, or `None` when its answer fits as it is. `selected` marks a
    /// schema narrowed to a selection; `records` is where the world description says a
    /// successful answer holds its records.
    fn shaped(
        &self,
        bundle: &Bundle,
        op: &Operation,
        status: u16,
        schema: &Value,
        (selected, records): (bool, Option<&mb_mcm::world::Pointer>),
        call: &OperationCall,
    ) -> Option<Arc<budget::Shaped>> {
        if self.config.output_budget == 0 {
            return None;
        }
        use std::hash::{DefaultHasher, Hash, Hasher};
        let id = format!("{}/{}", bundle.source_digest, op.id);
        let names_key = (id.clone(), status);
        let selection = selected.then(|| {
            let mut hasher = DefaultHasher::new();
            schema.to_string().hash(&mut hasher);
            hasher.finish()
        });
        let doc = std::cell::OnceCell::new();
        let doc = || doc.get_or_init(|| bundle.with_reachable_defs(schema));
        let names = match (selection, self.member_names.get(&names_key)) {
            (None, Some(names)) => Arc::clone(&names),
            _ => {
                let mut found = HashSet::new();
                collect_member_names(doc(), &mut found);
                let mut names = MemberNames::new();
                for name in found {
                    names.entry(budget::stem(&name)).or_default().push(name);
                }
                let names = Arc::new(names);
                if selection.is_none() {
                    // Keyed by digest: re-uploads would otherwise pile up.
                    if self.member_names.len() >= MAX_SHAPES {
                        self.member_names.clear();
                    }
                    self.member_names.insert(names_key, Arc::clone(&names));
                }
                names
            }
        };
        let requested: std::collections::BTreeSet<&String> = budget::requested_words(call)
            .iter()
            .filter_map(|w| names.get(&budget::stem(w)))
            .flatten()
            .collect();
        let requested: Vec<String> = requested.into_iter().cloned().collect();
        let limit = budget::requested_limit(op.input.query.as_ref(), doc, call);
        // A successful answer's records are a list's items, or where the world says.
        let success = (200..300).contains(&status);
        let records = records
            .filter(|_| success)
            .map(mb_mcm::world::Pointer::tokens);
        let key = (id, status, selection, requested, limit, records);
        if let Some(hit) = self.shapes.get(&key) {
            return hit.clone();
        }
        let words: HashSet<String> = key.3.iter().cloned().collect();
        let listing = budget::Listing {
            list: success && mb_mcm::world::OpKind::of(op) == Some(mb_mcm::world::OpKind::List),
            records: key.5.as_deref(),
        };
        let shaped = tracing::info_span!("mb.shape")
            .in_scope(|| {
                budget::shape(
                    doc(),
                    &words,
                    selected,
                    self.config.output_budget,
                    limit,
                    listing,
                )
            })
            .map(Arc::new);
        // Every key counts against the bound: narrowed schemas vary per
        // query, requested words per call, and digests per upload.
        if self.shapes.len() >= MAX_SHAPES {
            self.shapes.clear();
        }
        self.shapes.insert(key, shaped.clone());
        shaped
    }

    pub(crate) fn validator(
        &self,
        bundle: &Bundle,
        op: &Operation,
        status: u16,
        schema: &Value,
    ) -> Result<Arc<SchemaValidator>, EngineError> {
        let key = (format!("{}/{}", bundle.source_digest, op.id), status);
        if let Some(v) = self.validators.get(&key) {
            return Ok(Arc::clone(&v));
        }
        let v = Arc::new(SchemaValidator::for_output(
            &bundle.with_reachable_defs(schema),
        )?);
        self.validators.insert(key, Arc::clone(&v));
        Ok(v)
    }

    /// The validator of `schema` (with the bundle's definitions it
    /// reaches), cached by the schema's text under the bundle's source
    /// digest. A bundle without a digest (built by hand, not imported) is
    /// never cached: its definitions are not known to be fixed. Compile
    /// errors are not cached.
    pub(crate) fn schema_validator(
        &self,
        bundle: &Bundle,
        schema: &Value,
    ) -> Result<Arc<SchemaValidator>, EngineError> {
        let compile =
            || SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).map(Arc::new);
        if bundle.source_digest.is_empty() {
            return compile();
        }
        let key = (bundle.source_digest.clone(), schema.to_string());
        if let Some(v) = self.schema_validators.get(&key) {
            return Ok(Arc::clone(&v));
        }
        let v = compile()?;
        // Selections are client-controlled: bound the cache.
        if self.schema_validators.len() >= SCHEMA_VALIDATORS_MAX {
            self.schema_validators.clear();
        }
        self.schema_validators.insert(key, Arc::clone(&v));
        Ok(v)
    }

    /// The faker's hints for an answer of `op` with `status` to `call`: the call's
    /// echoes and, for a 2xx, the enum values the contract shows for a success or ties
    /// to errors (see [`success_values`]).
    fn answer_hints(
        &self,
        bundle: &Bundle,
        op: &Operation,
        status: u16,
        call: &OperationCall,
    ) -> FakerHints {
        let mut hints = FakerHints::from_call(op, call);
        if !(200..300).contains(&status) {
            return hints;
        }
        hints.prefer = self.success_values(bundle, format!("/{}", op.id), || {
            success_values::prefer(bundle, op)
        });
        hints.avoid = self.success_values(bundle, String::new(), || success_values::avoid(bundle));
        hints
    }

    /// The entry `<source digest><suffix>` of [`Engine::success_values`], built by
    /// `build` on a miss (outside the map's lock).
    fn success_values(
        &self,
        bundle: &Bundle,
        suffix: String,
        build: impl FnOnce() -> Map<String, Value>,
    ) -> Arc<Map<String, Value>> {
        if bundle.source_digest.is_empty() {
            return Arc::new(build());
        }
        let key = format!("{}{suffix}", bundle.source_digest);
        if let Some(hit) = self.success_values.get(&key) {
            return Arc::clone(&hit);
        }
        let values = Arc::new(build());
        if self.success_values.len() >= SUCCESS_VALUES_MAX {
            self.success_values.clear();
        }
        self.success_values.insert(key, Arc::clone(&values));
        values
    }

    /// The faker's setup of `schema`, cached like
    /// [`Engine::schema_validator`] (never for a bundle without a digest).
    fn fake_setup(&self, bundle: &Bundle, schema: &Value) -> Arc<FakeSetup> {
        if bundle.source_digest.is_empty() {
            return Arc::new(FakeSetup::new(bundle, schema));
        }
        let key = (bundle.source_digest.clone(), schema.to_string());
        if let Some(hit) = self.fake_setups.get(&key) {
            return Arc::clone(&hit);
        }
        let setup = Arc::new(FakeSetup::new(bundle, schema));
        if self.fake_setups.len() >= FAKE_SETUPS_MAX {
            self.fake_setups.clear();
        }
        self.fake_setups.insert(key, Arc::clone(&setup));
        setup
    }

    /// The effects of a 2xx write whose answer has no body, on the records its prompt
    /// shows (see [`prompt::asks_bodyless_effects`]): one call, asked for
    /// `{"effects": [...], "response": null}`. No body is asked for or kept, there is no
    /// repair round, and an answer that fails, is cut short or holds no list of effects
    /// changes nothing. The runtime applies what it lists under the guards every
    /// answer's effects pass. With what the call spent.
    async fn bodyless_effects(
        &self,
        provider: &dyn Provider,
        bundle: &Bundle,
        (op, status): (&Operation, u16),
        call: &OperationCall,
        ctx: &GenerationContext<'_>,
    ) -> (guards::AnswerEffects, Usage) {
        let mut usage = Usage::default();
        let none = serde_json::json!({"type": "null"});
        let mut messages = tracing::info_span!("mb.prompt").in_scope(|| {
            build_messages(
                bundle,
                op,
                status,
                &none,
                call,
                ctx,
                self.config.persona.as_deref(),
            )
        });
        if let Some(user) = messages.last_mut() {
            user.content.push_str("\n\n");
            user.content
                .push_str(&prompt::effects_note(op, status, ctx));
            user.content.push('\n');
            user.content.push_str(guards::BODYLESS_NOTE);
        }
        let format = ResponseFormat::JsonSchema {
            name: format_name(&op.id),
            schema: guards::effects_schema(none),
        };
        let limit = self.llm_limit(provider);
        let deadline = Instant::now() + limit;
        let reply = match self.admit(deadline).await {
            Ok(_permit) => {
                self.complete(provider, &messages, &format, &mut usage, deadline, 0)
                    .await
            }
            Err(reason) => Err(reason),
        };
        let answered = matches!(
            reply,
            Ok(Reply {
                truncated: None,
                ..
            })
        );
        metrics::counter!(
            BODYLESS_EFFECTS_METRIC,
            "outcome" => if answered { "answered" } else { "failed" }
        )
        .increment(1);
        let effects = match reply {
            Ok(Reply {
                text,
                truncated: None,
            }) => self.effects_only(&text, self.repair_seed(bundle, &op.id, [call])),
            Ok(Reply {
                truncated: Some(reason),
                ..
            })
            | Err(reason) => {
                tracing::warn!(operation = %op.id, %reason, "no effects for a write answering no body");
                guards::AnswerEffects::default()
            }
        };
        (effects, usage)
    }

    /// Ask the LLM, repairing once, under the guards: the budget and a
    /// generation permit (held for both calls) are checked first, waiting
    /// at most the call timeout. `Err` carries the reason to fall back.
    /// Every completed call's tokens are added to `usage` and charged to the
    /// budget, including calls whose output is ultimately discarded.
    ///
    /// An answer the provider cut at `max_tokens` is salvaged when it does
    /// not check as it is (see [`Engine::check_truncated`]): closed and
    /// completed locally, it is `Patched`. Otherwise the repair request
    /// says it was cut, and a fallback reason then starts with the
    /// truncation ("LLM output truncated: …").
    ///
    /// Each provider call runs in an `mb.llm` span, the first output's check
    /// in `mb.validate`, and the repair (only when a repair call is made)
    /// in `mb.repair`.
    async fn generate_with_llm(
        &self,
        provider: &dyn Provider,
        validator: &SchemaValidator,
        messages: Vec<ChatMessage>,
        format: &ResponseFormat,
        checks: &Checks<'_>,
        usage: &mut Usage,
    ) -> Result<LlmAnswer, String> {
        // A fallback chain gets every hop's timeout, not just the first's, up to
        // the generation timeout.
        let limit = self.llm_limit(provider);
        self.generate_with_llm_in(
            provider, validator, messages, format, checks, usage, limit, false,
        )
        .await
    }

    /// [`Self::generate_with_llm`] with `limit` (the time the whole call may take) in
    /// place of the configured one, and, for a `background` call (off the request path,
    /// which may take longer than a request may wait), a slot only when one is spare
    /// ([`Self::admit_spare`]).
    #[allow(clippy::too_many_arguments)]
    async fn generate_with_llm_in(
        &self,
        provider: &dyn Provider,
        validator: &SchemaValidator,
        mut messages: Vec<ChatMessage>,
        format: &ResponseFormat,
        checks: &Checks<'_>,
        usage: &mut Usage,
        limit: Duration,
        background: bool,
    ) -> Result<LlmAnswer, String> {
        let deadline = Instant::now() + limit;
        // A call off the request path makes one call, never a hedge: a hedge would
        // take a second slot. The slot is held for the whole call, repairs included.
        let _permit;
        let (first, (checked, cut, effects)) = if background {
            _permit = self.admit_spare()?;
            let first = self
                .complete(provider, &messages, format, usage, deadline, 0)
                .await?;
            let checked = tracing::info_span!("mb.validate")
                .in_scope(|| self.check_reply(validator, &first, checks));
            (first, checked)
        } else {
            _permit = self.admit(deadline).await?;
            self.hedged(
                provider, &messages, format, validator, checks, usage, deadline,
            )
            .await?
        };
        let truncated = first.truncated.clone().filter(|_| cut);
        let errors = match checked {
            Checked::Valid(value) => {
                return Ok(LlmAnswer {
                    value,
                    source: Source::Llm,
                    effects,
                    patched: None,
                });
            }
            Checked::Patched(value) => {
                let patched = extract::extract_json(&first.text)
                    .and_then(|raw| PatchedMembers::between(&raw, &value));
                return Ok(LlmAnswer {
                    value,
                    source: Source::Patched,
                    effects,
                    patched,
                });
            }
            Checked::Rejected(reason) => return Err(with_cause(truncated.as_deref(), reason)),
            Checked::Invalid(errors) => errors,
        };
        if self.budget_exhausted() {
            return Err(with_cause(
                truncated.as_deref(),
                "token budget exhausted".into(),
            ));
        }
        tracing::info!(errors = %errors.join("; "), cut, "LLM output invalid; asking for a repair");
        async {
            let request = guards::repair_request(validator, &first.text, &errors, checks, cut);
            if !first.text.trim().is_empty() {
                messages.push(ChatMessage {
                    role: Role::Assistant,
                    content: first.text,
                });
            }
            messages.push(ChatMessage {
                role: Role::User,
                content: request,
            });
            let second = self
                .complete(
                    provider,
                    &messages,
                    format,
                    usage,
                    Instant::now() + limit,
                    0,
                )
                .await
                .map_err(|reason| with_cause(truncated.as_deref(), reason))?;
            let (checked, second_cut, effects) = tracing::info_span!("mb.validate")
                .in_scope(|| self.check_reply(validator, &second, checks));
            let cause = if second_cut {
                second.truncated
            } else {
                truncated
            };
            match checked {
                Checked::Valid(value) | Checked::Patched(value) => Ok(LlmAnswer {
                    value,
                    source: Source::Repaired,
                    effects,
                    patched: None,
                }),
                Checked::Rejected(reason) => Err(with_cause(cause.as_deref(), reason)),
                Checked::Invalid(errors) => Err(with_cause(
                    cause.as_deref(),
                    format!("repaired output still invalid: {}", errors.join("; ")),
                )),
            }
        }
        .instrument(tracing::info_span!("mb.repair"))
        .await
    }

    /// One LLM call and its check, hedged: when it has not finished within
    /// [`EngineConfig::hedge_after`] (its whole reply, not its first token), or
    /// finishes with an answer that does not pass its check, the same request is
    /// sent once more, and the first answer that passes is taken. While no answer
    /// has passed, a second hedge goes out at three times `hedge_after` (see
    /// [`HEDGE_MARKS`]), so a call stuck on a stalled provider does not wait out
    /// the whole timeout behind a hedge stuck beside it. Each hedge
    /// carries its number ([`ChatRequest::hedge`]), which a provider router such
    /// as OpenRouter uses to send it elsewhere than the earlier calls. A call
    /// that errors is not hedged: the provider has retried what is worth retrying
    /// (while another call is still running, the next mark still sends a hedge).
    /// A mark with no free slot sends nothing, and the next hedge is never sent
    /// sooner than `hedge_after` after the last call.
    /// A hedge needs what any call does: the token budget, a free generation slot
    /// now (it never waits for one), and time before `deadline`. When no answer
    /// passes, the first (in the order sent) that is merely invalid goes on to the
    /// repair round (else a rejected one); when none answered, the first call's
    /// error is returned. The calls still running when one wins are dropped, which
    /// cancels their requests; each is charged its prompt, estimated at four bytes
    /// a token.
    #[allow(clippy::too_many_arguments)]
    async fn hedged(
        &self,
        provider: &dyn Provider,
        messages: &[ChatMessage],
        format: &ResponseFormat,
        validator: &SchemaValidator,
        checks: &Checks<'_>,
        usage: &mut Usage,
        deadline: Instant,
    ) -> Result<CheckedReply, String> {
        use futures::StreamExt as _;
        let check = |reply: &Reply| {
            tracing::info_span!("mb.validate")
                .in_scope(|| self.check_reply(validator, reply, checks))
        };
        let passes = |c: &Checked| matches!(c, Checked::Valid(_) | Checked::Patched(_));
        let attempt = |hedge: u8| async move {
            let mut spent = Usage::default();
            let reply = self
                .complete(provider, messages, format, &mut spent, deadline, hedge)
                .await;
            (reply, spent)
        };
        let Some(after) = self.config.hedge_after.filter(|d| !d.is_zero()) else {
            let (reply, spent) = attempt(0).await;
            *usage = *usage + spent;
            let reply = reply?;
            let checked = check(&reply);
            return Ok((reply, checked));
        };
        // What each dropped call is charged: its prompt.
        let dropped = || {
            let bytes: usize = messages.iter().map(|m| m.content.len()).sum();
            Usage {
                prompt_tokens: u32::try_from(bytes / 4).unwrap_or(u32::MAX),
                ..Usage::default()
            }
        };
        let charge_dropped = |usage: &mut Usage, calls: usize| {
            for _ in 0..calls {
                let spent = dropped();
                self.spend(spent);
                *usage = *usage + spent;
            }
        };
        let started = Instant::now();
        // The calls in flight, each with its number and the slot it holds (a
        // hedge's; the first call's is held by the caller).
        let launch = |n: u8, permit: Option<guards::GenerationPermit>| {
            Box::pin(async move { (n, permit, attempt(n).await) })
        };
        let mut calls = futures::stream::FuturesUnordered::new();
        calls.push(launch(0, None));
        // Marks passed (each a hedge sent, or given up on for want of a slot or
        // time), hedges sent, and when the last call went out.
        struct Sent {
            marks: usize,
            hedges: u8,
            last: Instant,
        }
        let mut sent = Sent {
            marks: 0,
            hedges: 0,
            last: started,
        };
        let hedge =
            |calls: &mut futures::stream::FuturesUnordered<_>, sent: &mut Sent, why: &str| {
                sent.marks += 1;
                let Some(permit) = self.admit_hedge() else {
                    return;
                };
                if Instant::now() >= deadline {
                    return;
                }
                sent.hedges += 1;
                sent.last = Instant::now();
                calls.push(launch(sent.hedges, permit));
                let after_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                tracing::info!(hedge = sent.hedges, after_ms, "hedging the LLM call: {why}");
            };
        // When the next hedge goes out unless an answer passes first: at its mark,
        // and no sooner than `after` past the last call sent (a hedge sent early,
        // for an answer that did not pass, gets its time too).
        let next_mark = |sent: &Sent| {
            let mark = HEDGE_MARKS[sent.marks.min(HEDGE_MARKS.len() - 1)];
            (started + after * mark).max(sent.last + after)
        };
        let timer = tokio::time::sleep_until(next_mark(&sent));
        tokio::pin!(timer);
        // What came back without passing, by call number.
        let mut failed: Vec<(u8, Result<CheckedReply, String>)> = Vec::new();
        loop {
            tokio::select! {
                // An answer that is ready is taken before a hedge goes out.
                biased;
                next = calls.next() => {
                    // `calls` is never empty here: the loop ends when it is.
                    let Some((n, _permit, (reply, spent))) = next else { break };
                    *usage = *usage + spent;
                    let errored = match reply {
                        Ok(reply) => {
                            let checked = check(&reply);
                            if passes(&checked.0) {
                                charge_dropped(usage, calls.len());
                                return Ok((reply, checked));
                            }
                            failed.push((n, Ok((reply, checked))));
                            false
                        }
                        Err(e) => {
                            failed.push((n, Err(e)));
                            true
                        }
                    };
                    // The first answer did not pass, before any hedge: one now
                    // rather than at its mark. A hedge that did not pass goes on
                    // to the repair round instead, which names its errors.
                    if sent.marks == 0 && !errored {
                        hedge(&mut calls, &mut sent, "the answer did not pass");
                    }
                    if calls.is_empty() {
                        break;
                    }
                    timer.as_mut().reset(next_mark(&sent));
                }
                () = &mut timer, if sent.marks < HEDGE_MARKS.len() => {
                    hedge(&mut calls, &mut sent, "no answer yet");
                    timer.as_mut().reset(next_mark(&sent));
                }
            }
        }
        failed.sort_by_key(|(n, _)| *n);
        let invalid =
            |a: &Result<CheckedReply, String>| matches!(a, Ok((_, (Checked::Invalid(_), _, _))));
        // An invalid answer can be repaired; a rejected one cannot.
        let pick = failed
            .iter()
            .position(|(_, a)| invalid(a))
            .or_else(|| failed.iter().position(|(_, a)| a.is_ok()))
            .or_else(|| (!failed.is_empty()).then_some(0));
        match pick {
            Some(i) => failed.swap_remove(i).1,
            None => Err(TIMED_OUT.into()),
        }
    }

    /// [`Engine::check_output`] of `reply`; when the provider cut it at
    /// `max_tokens` and that fails, [`Engine::check_truncated`] (a complete
    /// value before cut prose is accepted as it is). An answer the provider
    /// did not cut is never salvaged: a missing `}` there is an error to
    /// repair, not a cut. The flag says whether the reply was cut; the
    /// effects are those of the checked answer, and a cut reply applies none
    /// (a `set` may stop mid-value): they count as dropped.
    fn check_reply(
        &self,
        validator: &SchemaValidator,
        reply: &Reply,
        checks: &Checks<'_>,
    ) -> (Checked, bool, guards::AnswerEffects) {
        let (checked, effects) = self.check_output(validator, &reply.text, checks);
        if reply.truncated.is_none() {
            return (checked, false, effects);
        }
        let (checked, effects) = match checked {
            Checked::Invalid(errors) => {
                match self.check_truncated(validator, &reply.text, checks) {
                    (salvaged @ Checked::Patched(_), effects) => (salvaged, effects),
                    _ => (Checked::Invalid(errors), guards::AnswerEffects::default()),
                }
            }
            other => (other, effects),
        };
        (checked, true, effects.all_dropped())
    }

    /// How long one generation's LLM calls may take: the provider's total
    /// timeout (every hop of a fallback chain), at most
    /// [`EngineConfig::generation_timeout`].
    pub(crate) fn llm_limit(&self, provider: &dyn Provider) -> Duration {
        let total = provider.total_timeout(self.config.timeout);
        self.config
            .generation_timeout
            .map_or(total, |cap| total.min(cap))
    }

    async fn complete(
        &self,
        provider: &dyn Provider,
        messages: &[ChatMessage],
        format: &ResponseFormat,
        usage: &mut Usage,
        deadline: Instant,
        hedge: u8,
    ) -> Result<Reply, String> {
        let request = ChatRequest {
            messages: messages.to_vec(),
            response_format: compact::bare_format(format),
            temperature: self.config.temperature,
            max_tokens: self.config.max_tokens,
            max_answer_bytes: answer_cap(format, self.config.output_budget),
            timeout: self.config.timeout,
            hedge,
        };
        let span = llm_span();
        let call = provider.complete(request).instrument(span.clone());
        let mut charge = |spent: Usage| {
            record_usage(&span, spent);
            *usage = *usage + spent;
            self.spend(spent);
        };
        match tokio::time::timeout_at(deadline, call).await {
            Ok(Ok(response)) => {
                charge(response.usage);
                Ok(Reply {
                    text: response.content,
                    truncated: None,
                })
            }
            Ok(Err(LlmError::Truncated {
                message,
                partial,
                usage: spent,
            })) => {
                charge(spent);
                Ok(Reply {
                    text: partial,
                    truncated: Some(format!("LLM output truncated: {message}")),
                })
            }
            // A reply stopped for looping (`LlmError::Repeated`) still spent
            // tokens; its text is not kept, so nothing is salvaged or repaired.
            Ok(Err(e)) => {
                charge(e.spent());
                Err(e.to_string())
            }
            Err(_) => Err(TIMED_OUT.into()),
        }
    }
}

/// When the hedges of a served LLM call go out, in multiples of
/// [`EngineConfig::hedge_after`] from its start (2 s and 6 s by default),
/// unless an answer passed first: one per mark (see `Engine::hedged`). The
/// second hedge is for a call whose first two requests both stalled, which a
/// single hedge left to the generation timeout.
const HEDGE_MARKS: [u32; 2] = [1, 3];

/// The fallback reason of an answer the model did not give in time. It names the
/// setting to raise, which a developer would otherwise have to look for.
const TIMED_OUT: &str = "LLM request timed out: a served answer waits at most \
limits.generation_timeout (20s by default) or the profile's timeout";

/// Times the estimated size of an answer its text may reach before the reply is
/// stopped (see [`answer_cap`]).
const ANSWER_CAP_FACTOR: f64 = 4.0;

/// The fewest bytes of answer text a reply is allowed (see [`answer_cap`]).
const MIN_ANSWER_CAP: usize = 8 * 1024;

/// Most bytes of answer text to read for `format`: [`ANSWER_CAP_FACTOR`] times
/// the larger of the estimated answer to its schema and `output_budget` (the
/// completion tokens answers are shaped to), at least [`MIN_ANSWER_CAP`]. Past
/// it the model is running on (a URL repeating its fragment), and the text so
/// far is salvaged as a truncated reply. `None` without a schema, for one too
/// large to estimate, or with the output budget off (`0`): long answers are then
/// expected.
fn answer_cap(format: &ResponseFormat, output_budget: u32) -> Option<usize> {
    let ResponseFormat::JsonSchema { schema, .. } = format else {
        return None;
    };
    if output_budget == 0 {
        return None;
    }
    let tokens = budget::estimated_tokens(schema)?.max(f64::from(output_budget));
    // Compact JSON runs about 3.5 bytes a token.
    let bytes = (tokens * 3.5 * ANSWER_CAP_FACTOR).ceil();
    Some((bytes as usize).max(MIN_ANSWER_CAP))
}

/// An LLM answer that passed the checks.
struct LlmAnswer {
    value: Value,
    source: Source,
    effects: guards::AnswerEffects,
    /// For a `Patched` answer, what its patch touched (see [`PatchedMembers`]).
    patched: Option<PatchedMembers>,
}

/// A refusal the engine renders (see [`Engine::refused`]).
struct Refusal<'a> {
    /// The declared error status.
    code: u16,
    /// The request members whose repeated value it refuses, if any.
    repeated: &'a [String],
    /// The error body the LLM wrote for it, when it did: not checked yet.
    written: Option<Value>,
}

/// An LLM reply with its check: what [`Engine::check_reply`] made of it.
type CheckedReply = (Reply, (Checked, bool, guards::AnswerEffects));

/// An LLM reply: its text, and, when the provider stopped it at
/// `max_tokens`, the error saying so (the text is then the part received).
struct Reply {
    text: String,
    truncated: Option<String>,
}

/// `reason` to fall back, after the truncation `cause` when there is one.
fn with_cause(cause: Option<&str>, reason: String) -> String {
    match cause {
        Some(cause) => format!("{cause}; not salvaged: {reason}"),
        None => reason,
    }
}

/// The span of one provider call. The provider records `llm.model` on it
/// (the current span while it runs); the caller records the tokens with
/// [`record_usage`].
pub(crate) fn llm_span() -> tracing::Span {
    tracing::info_span!(
        "mb.llm",
        llm.model = Empty,
        llm.tokens.prompt = Empty,
        llm.tokens.completion = Empty,
        llm.tokens.reasoning = Empty,
    )
}

/// Records a provider call's tokens on its [`llm_span`].
pub(crate) fn record_usage(span: &tracing::Span, usage: Usage) {
    span.record("llm.tokens.prompt", usage.prompt_tokens);
    span.record("llm.tokens.completion", usage.completion_tokens);
    if usage.reasoning_tokens > 0 {
        span.record("llm.tokens.reasoning", usage.reasoning_tokens);
    }
}

/// Shapes (and member-name sets) cached in all; a full cache is emptied.
const MAX_SHAPES: usize = 4096;

/// Every object member name in `value` (a schema).
fn collect_member_names(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(obj) => {
            if let Some(Value::Object(props)) = obj.get("properties") {
                out.extend(props.keys().cloned());
            }
            obj.values().for_each(|v| collect_member_names(v, out));
        }
        Value::Array(items) => items.iter().for_each(|v| collect_member_names(v, out)),
        _ => {}
    }
}

/// The status a success variant is served with.
/// Faker draws tried for an unused identity value.
const IDENTITY_DRAWS: usize = 8;

fn success_status(status: StatusSelector) -> u16 {
    match status {
        StatusSelector::Code(c) => c,
        StatusSelector::Default => 200,
    }
}

/// A `response_format` name matching `^[a-zA-Z0-9_-]{1,64}$`.
pub(crate) fn format_name(id: &str) -> String {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if name.is_empty() {
        "response".into()
    } else {
        name
    }
}

/// For a 2xx object body, apply the scenario's `set` merge patch, re-apply
/// the request body (create/update) and the identity so they still win, and
/// validate. Stored state is not re-applied: `set` beats the target. The body
/// of the scenario's own forced status (an error variant) is patched too, but
/// never reflects the request. An invalid result is discarded and the
/// pre-patch body kept.
fn apply_scenario(
    validator: &SchemaValidator,
    op: &Operation,
    call: &OperationCall,
    ctx: &GenerationContext<'_>,
    response: GeneratedResponse,
) -> GeneratedResponse {
    let Some(scenario) = ctx.scenario else {
        return response;
    };
    let Some(set) = &scenario.set else {
        return response;
    };
    let success = (200..300).contains(&response.status);
    if !success && scenario.status != Some(response.status) {
        return response;
    }
    let body = match &response.body {
        Some(body @ Value::Object(_)) => body,
        Some(_) => {
            tracing::warn!(
                operation = %op.id,
                scenario = %scenario.name,
                "scenario set applies to object bodies only; ignoring it"
            );
            metrics::counter!(SCENARIO_SET_IGNORED_METRIC, "reason" => "not_an_object")
                .increment(1);
            return response;
        }
        None => return response,
    };
    let patched = GeneratedResponse {
        body: Some(apply_set(body, set)),
        ..response.clone()
    };
    let patched = if success {
        reassert_request(validator, op, call, ctx, patched)
    } else {
        patched
    };
    // The errors are formatted only for the warning.
    match patched.body.as_ref().map(|b| {
        if validator.is_valid(b) {
            Ok(())
        } else {
            validator.validate(b)
        }
    }) {
        Some(Ok(())) => patched,
        Some(Err(errors)) => {
            tracing::warn!(
                operation = %op.id,
                scenario = %scenario.name,
                errors = %errors.join("; "),
                "scenario set produces an invalid body; ignoring it"
            );
            metrics::counter!(SCENARIO_SET_IGNORED_METRIC, "reason" => "invalid").increment(1);
            response
        }
        None => response,
    }
}

/// A 2xx body whose base64 fields do not decode, with those fields
/// encoded from their text (see [`encoded`]), kept when it validates or the
/// body did not validate before either (only base64 fields changed).
fn encode_base64(
    validator: &SchemaValidator,
    bundle: &Bundle,
    schema: &Value,
    mut response: GeneratedResponse,
    writer: encoded::Writer,
) -> GeneratedResponse {
    if !(200..300).contains(&response.status) {
        return response;
    }
    let Some(body) = &response.body else {
        return response;
    };
    if let Some(patched) = encoded::patch(bundle, schema, body, writer)
        && (validator.is_valid(&patched) || !validator.is_valid(body))
    {
        tracing::info!("encoded base64 fields from their text");
        response.body = Some(patched);
    }
    response
}

/// An error body saying its own HTTP status where its schema shows a member holds it: a
/// problem body (RFC 9457) says its own status, and a faker's or a model's otherwise says
/// another. Two kinds: an integer or number `status` member that may hold the HTTP status
/// ([`with_integer_status`]), and a string member, at the top level or in the items of an
/// array of error objects, whose schema shows it holds the status as text, whatever its
/// name ([`error_body::with_status_text`]). Each change is kept only if the body still
/// validates.
fn with_http_status(
    validator: &SchemaValidator,
    bundle: &Bundle,
    schema: &Value,
    response: GeneratedResponse,
) -> GeneratedResponse {
    let status = response.status;
    if status < 400 {
        return response;
    }
    let mut response = with_integer_status(validator, bundle, schema, response);
    if let Some(body) = response.body.take() {
        response.body = Some(error_body::with_status_text(
            validator,
            (schema, &bundle.defs),
            body,
            status,
        ));
    }
    response
}

/// An error body whose schema declares an integer or number `status` member that may hold
/// the HTTP status, with that member set to it. The schema decides, not the name alone: a
/// string `status`, or one whose bounds or enum leave the HTTP status out, is not set here.
fn with_integer_status(
    validator: &SchemaValidator,
    bundle: &Bundle,
    schema: &Value,
    mut response: GeneratedResponse,
) -> GeneratedResponse {
    const MEMBER: &str = "status";
    let status = response.status;
    let Some(Value::Object(members)) = &response.body else {
        return response;
    };
    if members.get(MEMBER).and_then(Value::as_u64) == Some(u64::from(status)) {
        return response;
    }
    let allowed = consistency::property_schema(bundle, schema, MEMBER)
        .is_some_and(|member| allows_integer(consistency::deref(bundle, &member), status));
    if !allowed {
        return response;
    }
    let mut patched = members.clone();
    patched.insert(MEMBER.to_string(), Value::from(status));
    let patched = Value::Object(patched);
    if validator.is_valid(&patched) {
        response.body = Some(patched);
    }
    response
}

/// Whether `schema` is an integer's or a number's that allows `n`: by its type, bounds, `enum`,
/// `const` and `multipleOf`.
fn allows_integer(schema: &Value, n: u16) -> bool {
    let n = f64::from(n);
    let numeric = |t: &Value| t == "integer" || t == "number";
    let integer = match schema.get("type") {
        Some(t @ Value::String(_)) => numeric(t),
        Some(Value::Array(types)) => types.iter().any(numeric),
        _ => false,
    };
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    let listed = |key: &str| match schema.get(key) {
        Some(Value::Array(values)) => values.iter().any(|v| v.as_f64() == Some(n)),
        Some(value) if key == "const" => value.as_f64() == Some(n),
        _ => true,
    };
    integer
        && bound("minimum").is_none_or(|min| n >= min)
        && bound("maximum").is_none_or(|max| n <= max)
        && bound("exclusiveMinimum").is_none_or(|min| n > min)
        && bound("exclusiveMaximum").is_none_or(|max| n < max)
        && bound("multipleOf").is_none_or(|step| step > 0.0 && (n / step).fract() == 0.0)
        && listed("enum")
        && listed("const")
}

/// Make a 2xx body consistent with the request and state (spec §1.2,
/// criterion 4): queries reflect the stored target, creates reflect the
/// request body, updates reflect the target then the request body, and the
/// identity field always equals the path id. An LLM's answer to an update that has
/// the resource's read schema wins where the request named a member
/// ([`settled_update`]), and the request merges into that ([`apply_request`]). An
/// action's LLM answer is the state after it, so it wins over the target instead (see
/// [`Operation::is_action`]), unless it is a new record ([`is_new_record`]),
/// which takes nothing from the target and keeps its own identity. Every merge
/// is validated; an invalid one keeps the best valid value.
fn reflect(
    validator: &SchemaValidator,
    op: &Operation,
    call: &OperationCall,
    ctx: &GenerationContext<'_>,
    mut response: GeneratedResponse,
) -> GeneratedResponse {
    if !(200..300).contains(&response.status) {
        return response;
    }
    let Some(body) = response.body.take() else {
        return response;
    };
    // An answer told of later writes is ahead of the stored copy, so that copy
    // only fills what it left out. A faker's knows of none, and takes the copy.
    let from_llm = !matches!(response.source, Source::Fallback);
    let ahead = from_llm && !ctx.earlier_requests.is_empty() && !ctx.changes_by_effects;
    let body = match op.kind {
        OperationKind::Query => match ctx.target {
            // A faker's text is no restatement: the stored record answers.
            Some(target) if ctx.restates.is_some() && !from_llm => overlay_target(
                validator,
                target,
                body,
                op.protocol == mb_mcm::Protocol::Graphql,
            ),
            Some(target) if ctx.restates.is_some() => restate(
                validator,
                target,
                ctx.shown_target.unwrap_or(&target.data),
                body,
            ),
            Some(target) if ahead => caught_up(validator, body, target, ctx.earlier_own_body),
            Some(target) => overlay_target(
                validator,
                target,
                body,
                op.protocol == mb_mcm::Protocol::Graphql,
            ),
            None => body,
        },
        OperationKind::Command(Effect::Create) => {
            echo_request(validator, body, call.body.as_ref(), from_llm)
        }
        OperationKind::Command(Effect::Update) => {
            let overlaid = echo_request(validator, body.clone(), call.body.as_ref(), from_llm);
            if is_new_record(op, call, ctx.target, &response, &overlaid) {
                response.new_record = true;
                overlaid
            } else {
                // A concurrency token the update advances is the answer's, not the
                // stored copy's or the request's (see [`UpdateGuard::advances`]).
                let advancing = advancing_members(ctx, from_llm);
                let stripped = (!advancing.is_empty()).then(|| without_members(call, &advancing));
                let call = stripped.as_ref().unwrap_or(call);
                let raw = (!advancing.is_empty()).then(|| body.clone());
                let body = match (ctx.target, settling_guard(op, ctx, &response)) {
                    (Some(target), Some(guard)) => {
                        let named = named_inputs(call);
                        let named = named.as_deref();
                        let body = settled_update(
                            validator,
                            guard,
                            body,
                            target,
                            named,
                            &op.id,
                            &mut response.world_gaps,
                        );
                        // The query's members as it says them, then the body's over them.
                        let body = if call.query.is_empty() {
                            body
                        } else {
                            let query = Value::Object(call.query.clone());
                            overlay_request(validator, body, Some(&query))
                        };
                        apply_request(validator, op, body, call.body.as_ref())
                    }
                    (target, _) => {
                        let body = match target {
                            Some(target) if ahead => {
                                caught_up(validator, body, target, ctx.earlier_own_body)
                            }
                            Some(target) if op.is_action() && from_llm => {
                                fill_omitted(validator, body, target)
                            }
                            Some(target) => overlay(validator, body, Some(&target.data)),
                            // Nothing held: the request goes onto the answer itself.
                            None => {
                                return reflected(
                                    validator,
                                    (op, call, ctx.target),
                                    response,
                                    echo_request(validator, body, call.body.as_ref(), from_llm),
                                );
                            }
                        };
                        overlay_request(validator, body, call.body.as_ref())
                    }
                };
                match (raw, ctx.target, ctx.update_guard) {
                    (Some(raw), Some(target), Some(guard)) => {
                        advanced(validator, guard, body, &raw, target, &advancing)
                    }
                    _ => body,
                }
            }
        }
        OperationKind::Command(_) => body,
        // Streams have no stored target to reflect.
        OperationKind::StreamServer | OperationKind::StreamClient | OperationKind::StreamBidi => {
            body
        }
    };
    reflected(validator, (op, call, ctx.target), response, body)
}

/// `response` answering `body`, with the path's identity forced on it unless it is a
/// new record ([`reflect`]).
fn reflected(
    validator: &SchemaValidator,
    (op, call, target): (&Operation, &OperationCall, Option<&StoredResource>),
    mut response: GeneratedResponse,
    body: Value,
) -> GeneratedResponse {
    response.body = Some(if response.new_record {
        body
    } else {
        let body = force_identity(validator, op, call, target, body);
        // A held record found by its key keeps its own values.
        match target {
            Some(_) => body,
            None => force_lookups(validator, op, call, body),
        }
    });
    response
}

/// `body`, a GraphQL query's answer of one record the session does not hold, with each
/// other argument the query looked it up by in the record's member of its name
/// (`repository(owner: "acme", name: "sprocket")` → `name: "sprocket"`), as the API
/// answers the record it found:
/// a model may draw another value (the persona's other repository), and the record
/// would be stored, and found again, under that. [`force_identity`] sets the one
/// argument a lookup by one value names; this sets the rest. Only a string or number
/// argument goes in, into a member the record's schema declares that holds a string
/// or a number, and only where the record still validates as well as before (an
/// `owner` object, or an enum, keeps its own value).
fn force_lookups(
    validator: &SchemaValidator,
    op: &Operation,
    call: &OperationCall,
    body: Value,
) -> Value {
    if op.kind != OperationKind::Query || op.protocol != mb_mcm::Protocol::Graphql {
        return body;
    }
    let (Some(identity), Some(Value::Object(args))) = (&op.identity, call.body.as_ref()) else {
        return body;
    };
    let Some(declared) = validator.declared_properties_at(identity.record.as_ref()) else {
        return body;
    };
    let mut out = body;
    for (name, given) in args {
        if identity.input_field.as_deref() == Some(name.as_str())
            || !consistency::declares_member(&declared, name)
        {
            continue;
        }
        let Some(held) = identity.record_in(&out).and_then(|r| r.get(name)) else {
            continue;
        };
        let forced = match (held, given) {
            (Value::String(_), Value::String(_)) | (Value::Number(_), Value::Number(_)) => {
                given.clone()
            }
            (Value::String(_), Value::Number(n)) => Value::String(n.to_string()),
            _ => continue,
        };
        if *held == forced {
            continue;
        }
        let mut candidate = out.clone();
        if let Some(Value::Object(record)) = identity.record_in_mut(&mut candidate) {
            record.insert(name.clone(), forced);
        }
        let before = validator.violations(&out);
        if validator
            .violations(&candidate)
            .iter()
            .all(|v| before.contains(v))
        {
            out = candidate;
        }
    }
    out
}

/// `response` without the members a `PATCH` removed ([`merge_patch::removals`]), on a
/// success: all of them where the answer stays valid, else each that keeps it so, and
/// one the schema needs but lets be `null` is set to `null`. The places are in the
/// record `envelope` holds in the answer when there is one (see
/// [`mb_mcm::Identity::record_in`]), else in the answer itself.
fn without_removed(
    validator: &SchemaValidator,
    mut response: GeneratedResponse,
    removed: &[Vec<String>],
    envelope: Option<&mb_mcm::Identity>,
) -> GeneratedResponse {
    if removed.is_empty() || !(200..300).contains(&response.status) {
        return response;
    }
    let Some(body) = response.body.take() else {
        return response;
    };
    let record = match envelope {
        Some(identity) => identity.record_in(&body).cloned(),
        None => Some(body.clone()),
    };
    let Some(mut record) = record else {
        response.body = Some(body);
        return response;
    };
    let holding = |record: Value| match envelope {
        Some(identity) => {
            let mut whole = body.clone();
            if let Some(slot) = identity.record_in_mut(&mut whole) {
                *slot = record;
            }
            whole
        }
        None => record,
    };
    let valid = |record: &Value| validator.is_valid(&holding(record.clone()));
    let all = apply_set(&record, &merge_patch::as_patch(removed));
    if valid(&all) {
        record = all;
    } else {
        for path in removed {
            let one = apply_set(&record, &merge_patch::as_patch(std::slice::from_ref(path)));
            if valid(&one) {
                record = one;
            } else if let Some(nulled) =
                merge_patch::with_null(&record, path).filter(|nulled| valid(nulled))
            {
                record = nulled;
            }
        }
    }
    response.body = Some(holding(record));
    response
}

/// [`overlay_request`] onto an answer no stored record settled: a member the request
/// sends as a list of objects, where the answer holds as many, goes item by item
/// ([`echo_items`]), so the request's items never take away what the answer's say
/// beside them (an id, a status, a time the server assigned).
fn echo_request(
    validator: &SchemaValidator,
    base: Value,
    body: Option<&Value>,
    answer_wins: bool,
) -> Value {
    let (Some(Value::Object(fields)), Value::Object(answer)) = (body, &base) else {
        return overlay_request(validator, base, body);
    };
    let mut fields = fields.clone();
    let root = validator.schema();
    for (name, sent) in &mut fields {
        let Some(answered) = answer.get(name) else {
            continue;
        };
        // An object goes member by member, so what the answer holds beside what the
        // request names (an id, a version the server assigned) stays. A map the request
        // sends is whole: its members are all it names.
        if answered.is_object() && sent.is_object() {
            let inner = schema_level(root, root, Some(name), 0).1;
            *sent = merged_member(root, inner, answered, sent, Maps::Replace);
            continue;
        }
        match echo_items(answered, sent, answer_wins) {
            Echo::Paired(items) => *sent = items,
            // The LLM's list stands as it answered it.
            Echo::Conflict if answer_wins => *sent = answered.clone(),
            Echo::Conflict | Echo::NotLists => {}
        }
    }
    overlay_request(validator, base, Some(&Value::Object(fields)))
}

/// What [`echo_items`] made of two lists.
enum Echo {
    /// The request's items, each on the answer's item it pairs with.
    Paired(Value),
    /// Lists of as many objects, but an item pair disagrees on a value both name.
    Conflict,
    /// Not two lists of as many objects.
    NotLists,
}

/// `sent`'s objects onto `answered`'s, item by item ([`echo_item`]), when both are
/// lists of as many objects and each pair agrees on every single value both name:
/// items listed in another order, or another item, are not paired.
fn echo_items(answered: &Value, sent: &Value, answer_wins: bool) -> Echo {
    let (Value::Array(answered), Value::Array(sent)) = (answered, sent) else {
        return Echo::NotLists;
    };
    let objects = |items: &[Value]| items.iter().all(Value::is_object);
    if answered.len() != sent.len() || !objects(answered) || !objects(sent) {
        return Echo::NotLists;
    }
    let mut items = Vec::with_capacity(answered.len());
    for (a, s) in answered.iter().zip(sent) {
        match echo_item(a, s, answer_wins) {
            Some(item) => items.push(item),
            None => return Echo::Conflict,
        }
    }
    Echo::Paired(Value::Array(items))
}

/// Whether a value is a single one: neither an object, a list nor `null`.
fn is_single(value: &Value) -> bool {
    !value.is_object() && !value.is_array() && !value.is_null()
}

/// The members a request's item sends, onto the answer's item it pairs with: each the
/// answer's lacks or holds as `null`; an object or a list of as many objects member by
/// member, item by item. For an LLM's answer (`answer_wins`), `None` when the two
/// disagree on a single value both name, or inside: they are not one item. A faker's
/// answer takes the request's value where they disagree, keeping what it drew beside
/// (its ids). A list inside that is not paired is the LLM's own, or the request's.
fn echo_item(answered: &Value, sent: &Value, answer_wins: bool) -> Option<Value> {
    let (Value::Object(answered), Value::Object(sent)) = (answered, sent) else {
        return None;
    };
    let mut item = answered.clone();
    for (name, value) in sent {
        let merged = match item.get(name) {
            None | Some(Value::Null) => value.clone(),
            // A faker's value says nothing of which item it is: the request's stands.
            Some(held) if is_single(held) && is_single(value) => match held == value {
                true => held.clone(),
                false if answer_wins => return None,
                false => value.clone(),
            },
            Some(held @ Value::Object(_)) if value.is_object() => {
                echo_item(held, value, answer_wins)?
            }
            Some(held) => match echo_items(held, value, answer_wins) {
                Echo::Paired(items) => items,
                Echo::Conflict | Echo::NotLists if answer_wins || value.is_null() => held.clone(),
                Echo::Conflict | Echo::NotLists => value.clone(),
            },
        };
        item.insert(name.clone(), merged);
    }
    Some(Value::Object(item))
}

/// The top-level members of an update's stored target its LLM answer advances (see
/// [`UpdateGuard::advances`]); none for a faker's answer, which knows of no write.
fn advancing_members(ctx: &GenerationContext<'_>, from_llm: bool) -> Vec<String> {
    let (true, Some(guard), Some(Value::Object(held))) =
        (from_llm, ctx.update_guard, ctx.target.map(|t| &t.data))
    else {
        return Vec::new();
    };
    held.keys().filter(|k| guard.advances(k)).cloned().collect()
}

/// `call` without `members` in its body or its query: what it says of them is a
/// precondition, not a value to write.
fn without_members(call: &OperationCall, members: &[String]) -> OperationCall {
    let mut out = call.clone();
    if let Some(Value::Object(body)) = out.body.as_mut() {
        body.retain(|k, _| !members.contains(k));
    }
    out.query.retain(|k, _| !members.contains(k));
    out
}

/// `body` with each of `members` holding what the LLM's `raw` answer gave it, when that
/// advances what `target` holds: another string, or a greater integer. Each only where
/// `body` stays valid (see [`overlay`]); then the target's identity is kept, and an answer
/// that would show another owner advances nothing.
fn advanced(
    validator: &SchemaValidator,
    guard: &dyn UpdateGuard,
    body: Value,
    raw: &Value,
    target: &StoredResource,
    members: &[String],
) -> Value {
    let moved: Map<String, Value> = members
        .iter()
        .filter_map(|k| {
            let (held, answered) = (target.data.get(k)?, raw.get(k)?);
            let ahead = match (held, answered) {
                (Value::String(a), Value::String(b)) => a != b,
                (Value::Number(a), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
                    (Some(a), Some(b)) => b > a,
                    _ => false,
                },
                _ => false,
            };
            ahead.then(|| (k.clone(), answered.clone()))
        })
        .collect();
    if moved.is_empty() {
        return body;
    }
    let moved = guard.keep_identity(overlay(
        validator,
        body.clone(),
        Some(&Value::Object(moved)),
    ));
    if guard.keeps_owner(&moved) && validator.is_valid(&moved) {
        moved
    } else {
        body
    }
}

/// What an update names of its resource, for its answer to settle on ([`settled_update`]):
/// its body's members, and its query's where the body has none of that name. A query or
/// a form carries an update's members as a JSON body does (Trello's `PUT
/// /cards/{id}?idList=…`); a form body is decoded into the body already. With no query,
/// the body as it is.
fn named_inputs(call: &OperationCall) -> Option<std::borrow::Cow<'_, Value>> {
    use std::borrow::Cow;
    match &call.body {
        _ if call.query.is_empty() => call.body.as_ref().map(Cow::Borrowed),
        Some(Value::Object(body)) => {
            let mut named = call.query.clone();
            named.extend(body.iter().map(|(k, v)| (k.clone(), v.clone())));
            Some(Cow::Owned(Value::Object(named)))
        }
        None => Some(Cow::Owned(Value::Object(call.query.clone()))),
        Some(other) => Some(Cow::Borrowed(other)),
    }
}

/// What lets this update's answer settle on its target ([`settled_update`]): an LLM's
/// to a plain update, not told of earlier requests, with the read's schema. Anything
/// else takes the stored copy, then the request's members whole.
fn settling_guard<'a>(
    op: &Operation,
    ctx: &GenerationContext<'a>,
    response: &GeneratedResponse,
) -> Option<&'a dyn UpdateGuard> {
    let plain = op.kind == OperationKind::Command(Effect::Update)
        && !op.is_action()
        && ctx.target.is_some()
        && ctx.earlier_requests.is_empty()
        && !matches!(response.source, Source::Fallback);
    ctx.update_guard
        .filter(|guard| plain && guard.settles(response.status))
}

/// Whether an action's LLM answer `body` is a new record: of its stored
/// target's schema (an update, see [`Operation::is_action`]), carrying a
/// non-empty identity that is not the target's. A reply `c2` under
/// `/comments/c1/replies` is stored as `c2` and `c1` is untouched. An answer
/// with no identity, or the target's, is about the target; so is any answer
/// with no stored target to tell it from, and a faker's invented id says
/// nothing.
fn is_new_record(
    op: &Operation,
    call: &OperationCall,
    target: Option<&StoredResource>,
    response: &GeneratedResponse,
    body: &Value,
) -> bool {
    if op.kind != OperationKind::Command(Effect::Update)
        || !op.is_action()
        || !matches!(
            response.source,
            Source::Llm | Source::Patched | Source::Repaired
        )
        || op
            .output_for_status(response.status)
            .and_then(|o| o.schema.as_ref())
            != op.success_output().and_then(|o| o.schema.as_ref())
    {
        return false;
    }
    let text = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let (Some(identity), Some(target)) = (op.identity.as_ref(), target) else {
        return false;
    };
    let member = |name: &str| mb_mcm::member_at(body, name).and_then(text);
    let Some(id) = member(&identity.field) else {
        return false;
    };
    // What the path names: the identity, or the member `path_field` says.
    let Some(named) = member(identity.path_field.as_ref().unwrap_or(&identity.field)) else {
        return false;
    };
    let in_path = identity
        .path_param
        .as_ref()
        .and_then(|p| call.path_params.get(p))
        .and_then(text);
    in_path.as_ref() != Some(&named)
        && target.id != id
        && identity.id_in(&target.data).and_then(text).as_ref() != Some(&id)
}

/// After a scenario `set`: re-apply only the request-body overlay (creates
/// and updates) and the path identity (not on a new record), never the stored
/// target.
fn reassert_request(
    validator: &SchemaValidator,
    op: &Operation,
    call: &OperationCall,
    ctx: &GenerationContext<'_>,
    mut response: GeneratedResponse,
) -> GeneratedResponse {
    let settling = settling_guard(op, ctx, &response).is_some();
    let Some(body) = response.body.take() else {
        return response;
    };
    let body = match op.kind {
        OperationKind::Command(Effect::Update) if settling => {
            apply_request(validator, op, body, call.body.as_ref())
        }
        OperationKind::Command(Effect::Create | Effect::Update) => {
            overlay_request(validator, body, call.body.as_ref())
        }
        _ => body,
    };
    response.body = Some(if response.new_record {
        body
    } else {
        force_identity(validator, op, call, ctx.target, body)
    });
    response
}

/// Overlay the request body's members that the response schema declares
/// (all of them when it declares none): an undeclared member, such as a
/// credential or a field in another casing, is never echoed.
fn overlay_request(validator: &SchemaValidator, base: Value, body: Option<&Value>) -> Value {
    let (Some(Value::Object(fields)), Some(declared)) = (body, validator.declared_property_names())
    else {
        return overlay(validator, base, body);
    };
    let kept: Map<String, Value> = fields
        .iter()
        .filter(|(k, _)| declared.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    overlay(validator, base, Some(&Value::Object(kept)))
}

/// A request body on an answer settled on its target ([`settled_update`]). A `PATCH`'s
/// goes member by member at any depth ([`merge_request`]), so naming part of an object
/// keeps the rest. A `PUT` replaces each member it names.
fn apply_request(
    validator: &SchemaValidator,
    op: &Operation,
    base: Value,
    body: Option<&Value>,
) -> Value {
    let replaces = matches!(
        op.binding,
        Binding::Http {
            method: HttpMethod::Put,
            ..
        }
    );
    if replaces {
        overlay_request(validator, base, body)
    } else {
        merge_request(validator, base, body)
    }
}

/// [`overlay_request`], with each named member merged into the one `base` holds. One
/// that does not fit merged goes whole, as it may start another branch of a union; one
/// that fits neither way leaves `base` as it is.
fn merge_request(validator: &SchemaValidator, base: Value, body: Option<&Value>) -> Value {
    let (Some(Value::Object(fields)), Value::Object(current)) = (body, &base) else {
        return overlay_request(validator, base, body);
    };
    let declared = validator.declared_property_names();
    let root = validator.schema();
    let named = fields
        .iter()
        .filter(|(k, _)| declared.is_none_or(|names| names.contains(k.as_str())));
    let merged: Map<String, Value> = named
        .clone()
        .map(|(k, v)| {
            let inner = schema_level(root, root, Some(k), 0).1;
            let value = match current.get(k) {
                Some(held) => merged_member(root, inner, held, v, Maps::Merge),
                None => v.clone(),
            };
            (k.clone(), value)
        })
        .collect();
    let applied = overlay(validator, base, Some(&Value::Object(merged.clone())));
    let whole: Map<String, Value> = named
        .filter(|(k, _)| applied.get(k.as_str()) != merged.get(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    overlay(validator, applied, Some(&Value::Object(whole)))
}

/// What [`merged_member`] does with a map (an object whose schema declares no members:
/// see [`is_map`]) or an object with no schema at all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Maps {
    /// Member by member, as a `PATCH` names the keys it sets.
    Merge,
    /// Whole, as a create's request names every key the map holds.
    Replace,
}

/// `over` on `held`, objects member by member. An object under a `oneOf` or `anyOf` is
/// replaced, as its members could mix with another branch's, and so is a map when
/// `maps` says so.
fn merged_member(
    root: &Value,
    schema: Option<&Value>,
    held: &Value,
    over: &Value,
    maps: Maps,
) -> Value {
    let (Value::Object(held_members), Value::Object(over_members)) = (held, over) else {
        return over.clone();
    };
    let replaced = match schema {
        Some(node) => {
            schema_level(root, node, None, 0).0 || (maps == Maps::Replace && is_map(root, node, 0))
        }
        // Nothing says what the object holds beside what the request names.
        None => maps == Maps::Replace,
    };
    if replaced {
        return over.clone();
    }
    let mut out = held_members.clone();
    for (k, v) in over_members {
        let inner = schema.and_then(|node| schema_level(root, node, Some(k), 0).1);
        let merged = match out.get(k) {
            Some(below) => merged_member(root, inner, below, v, maps),
            None => v.clone(),
        };
        out.insert(k.clone(), merged);
    }
    Value::Object(out)
}

/// An LLM's answer to an update, over the stored copy it replaces: the copy stands. A
/// member of the answer wins only where the request body names the same path, so a
/// value the model drifted on, a faker filled or a budget capped goes, with no list of
/// names or per-API rule. What the copy lacks comes from the answer at the top level.
///
/// Identity, what the path reads by and `readOnly` members never take the answer's
/// value, nor does an owner: an answer that moves the resource leaves the copy as it
/// was, and what it adds goes, unless the schema needs it. Each top-level member that fits
/// (see [`overlay`]), and one that does not keeps what a faker's answer would.
/// What it could not settle goes to `gaps` by kind ([`AMBIGUOUS_CHOICE`],
/// [`UNAPPLIED_CHOICE`]), each once.
fn settled_update(
    validator: &SchemaValidator,
    guard: &dyn UpdateGuard,
    answer: Value,
    target: &StoredResource,
    request: Option<&Value>,
    operation: &str,
    gaps: &mut Vec<String>,
) -> Value {
    let root = validator.schema();
    let found = RefCell::new(Vec::new());
    let at = Settling {
        validator,
        root,
        operation,
        gaps: &found,
    };
    let settled = settled_members(at, Some(root), &answer, &target.data, request, true);
    for kind in found.into_inner() {
        if !gaps.iter().any(|g| g == kind) {
            gaps.push(kind.to_owned());
        }
    }
    let settled = guard.keep_identity(settled);
    if !guard.keeps_owner(&settled) {
        return overlay(
            validator,
            without_other_owners(validator, answer, target),
            Some(&target.data),
        );
    }
    let stored_first = overlay(validator, answer, Some(&target.data));
    overlay(validator, stored_first, Some(&settled))
}

/// `answer` without the members the stored copy lacks, as an answer moving the resource
/// says nothing to go by, unless the schema needs them.
fn without_other_owners(
    validator: &SchemaValidator,
    answer: Value,
    target: &StoredResource,
) -> Value {
    let (Value::Object(members), Value::Object(stored)) = (&answer, &target.data) else {
        return answer;
    };
    let kept: Map<String, Value> = members
        .iter()
        .filter(|(k, _)| stored.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let kept = Value::Object(kept);
    if validator.is_valid(&kept) {
        kept
    } else {
        answer
    }
}

/// [`settled_update`] at one level, `request` being what the request says at this path.
/// Objects go member by member, unless a `oneOf` or `anyOf` says either is a branch,
/// which is taken whole or not at all. A named array takes the request's value, as a cap
/// or an empty answer could have cut the answer's. A null is only the request's to write.
/// A scalar the request sends for a member held as an object goes to the one member of
/// that object that admits it ([`chosen_member`]), unless the member's schema also takes
/// a scalar, which the scalar is then a branch of.
fn settled_members(
    at: Settling<'_>,
    schema: Option<&Value>,
    answer: &Value,
    stored: &Value,
    request: Option<&Value>,
    top: bool,
) -> Value {
    let (Value::Object(answer_members), Value::Object(stored_members)) = (answer, stored) else {
        return stored.clone();
    };
    let root = at.root;
    let union = schema.is_some_and(|node| schema_level(root, node, None, 0).0);
    let mut out = stored_members.clone();
    for (k, v) in answer_members {
        let named = request.and_then(|r| r.get(k));
        let answered = match named {
            Some(array @ Value::Array(_)) if v.is_array() => array,
            _ => v,
        };
        let Some(held) = stored_members.get(k) else {
            if top || named.is_some() {
                out.insert(k.clone(), answered.clone());
            }
            continue;
        };
        let inner = schema.and_then(|node| schema_level(root, node, Some(k), 0).1);
        if inner.is_some_and(|member| is_read_only(root, member, 0)) {
            continue;
        }
        let Some(named) = named else {
            continue;
        };
        if named.is_null() {
            out.insert(k.clone(), Value::Null);
        } else if v.is_null() || (held.is_array() && !named.is_array()) {
            continue;
        } else if let (Value::Object(held), Value::Object(answered), false) = (
            held,
            v,
            named.is_object() || named.is_array() || takes_scalar(root, inner),
        ) {
            // A scalar sent for an object, as a value-of-choice member `{value, label}`
            // takes its value. Only an object (or array) sent goes member by member below.
            match chosen_member(at, inner, held, answered, named) {
                Ok(member) => {
                    out.insert(k.clone(), member);
                }
                Err((kind, reason)) => {
                    tracing::info!(
                        operation = %at.operation,
                        member = %k,
                        reason,
                        world_gap = kind,
                        "a scalar sent for an object member was not applied; the stored object stands"
                    );
                    at.gaps.borrow_mut().push(kind);
                }
            }
        } else if held.is_object() && v.is_object() && !union && !is_union(root, inner) {
            let member = settled_members(at, inner, v, held, Some(named), false);
            out.insert(k.clone(), member);
        } else {
            out.insert(k.clone(), answered.clone());
        }
    }
    Value::Object(out)
}

/// What [`settled_members`] reads at every level: the response's validator and schema
/// root, the operation it logs a gap under, and where it puts the gaps' kinds.
#[derive(Clone, Copy)]
struct Settling<'a> {
    validator: &'a SchemaValidator,
    root: &'a Value,
    operation: &'a str,
    gaps: &'a RefCell<Vec<&'static str>>,
}

/// A request's scalar for an object member that no one member of the object admits
/// (none, or several).
const AMBIGUOUS_CHOICE: &str = "ambiguous_choice";

/// A request's scalar for an object member that one member admits, but the object it
/// makes cannot be told whole: a required member the old value decided, which the
/// schema pairs with no value for the new one, or an object the schema refuses.
const UNAPPLIED_CHOICE: &str = "unapplied_choice";

/// The object a request's scalar `sent` makes of `held`, a member the stored copy holds
/// as an object of schema `schema`, `answered` being the answer's: the one scalar member
/// that admits `sent` takes it. A member admits it by its schema's `enum`, `const` or
/// examples, and failing any such, a member with none of them whose answered value is
/// `sent`. The answered object stands when that member there is `sent`, as the answer
/// applied the change. Else `held` takes it ([`moved_choice`]). No member, or more than
/// one, is the gap returned with its reason, and `held` stands.
fn chosen_member(
    at: Settling<'_>,
    schema: Option<&Value>,
    held: &Map<String, Value>,
    answered: &Map<String, Value>,
    sent: &Value,
) -> Result<Value, (&'static str, &'static str)> {
    let root = at.root;
    let scalar = |v: Option<&Value>| v.is_none_or(|v| !v.is_object() && !v.is_array());
    let keys = held
        .keys()
        .chain(answered.keys().filter(|k| !held.contains_key(*k)))
        .filter(|k| scalar(held.get(*k)) && scalar(answered.get(*k)));
    let (mut declared, mut echoed) = (Vec::new(), Vec::new());
    for key in keys {
        let member = schema
            .and_then(|node| schema_level(root, node, Some(key), 0).1)
            .map(|node| resolved(root, node, 0));
        match member.and_then(|node| admits(node, sent)) {
            Some(true) => declared.push(key),
            Some(false) => {}
            None if answered.get(key) == Some(sent) => echoed.push(key),
            None => {}
        }
    }
    let key = match (declared.as_slice(), echoed.as_slice()) {
        ([key], _) | ([], [key]) => *key,
        ([], []) => return Err((AMBIGUOUS_CHOICE, "no member of the object admits the value")),
        _ => {
            return Err((
                AMBIGUOUS_CHOICE,
                "several members of the object admit the value",
            ));
        }
    };
    if answered.get(key) == Some(sent) {
        return Ok(Value::Object(answered.clone()));
    }
    if held.get(key) == Some(sent) {
        return Ok(Value::Object(held.clone()));
    }
    let schema = schema.ok_or((UNAPPLIED_CHOICE, "the object has no schema"))?;
    moved_choice(at, schema, held, key, sent)
}

/// `held` with its member `key` moved to `sent`, an answer that did not apply the
/// move: the other members the old value decided cannot be trusted. Each takes the value
/// the schema pairs with `sent` ([`paired_with`]); one it pairs none with goes when
/// optional, and when required the move is not made. The object is kept only when it is
/// valid against `schema`.
fn moved_choice(
    at: Settling<'_>,
    schema: &Value,
    held: &Map<String, Value>,
    key: &str,
    sent: &Value,
) -> Result<Value, (&'static str, &'static str)> {
    let root = at.root;
    let paired = paired_with(root, schema, key, sent);
    let required = required_members(root, schema, 0);
    let mut out = Map::new();
    for member in held.keys() {
        if member == key {
            out.insert(member.clone(), sent.clone());
        } else if let Some(value) = paired.as_ref().and_then(|p| p.get(member)) {
            out.insert(member.clone(), value.clone());
        } else if required.iter().any(|r| r == member) {
            return Err((
                UNAPPLIED_CHOICE,
                "a required member of the object pairs with no value for the new choice",
            ));
        }
    }
    for (member, value) in paired.iter().flatten() {
        out.entry(member.clone()).or_insert_with(|| value.clone());
    }
    let out = Value::Object(out);
    if at.validator.is_valid_at(schema, &out) {
        Ok(out)
    } else {
        Err((
            UNAPPLIED_CHOICE,
            "the object the new choice makes is not valid",
        ))
    }
}

/// The members the object schema `node` pairs with `key` being `sent`: the one object
/// its `enum` lists with `key` at `sent`, the `const`s of the one `oneOf` or `anyOf`
/// branch whose `key` is the `const` `sent`, or the one example with `key` at `sent`,
/// in that order. `None` when no source pairs one object, or one names several.
fn paired_with(root: &Value, node: &Value, key: &str, sent: &Value) -> Option<Map<String, Value>> {
    let node = resolved(root, node, 0);
    let one = |found: Vec<Map<String, Value>>| match found.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    };
    let objects = |list: Option<&Value>| -> Vec<Map<String, Value>> {
        let mut found: Vec<Map<String, Value>> = Vec::new();
        for object in list.and_then(Value::as_array).into_iter().flatten() {
            if let Some(object) = object.as_object().filter(|o| o.get(key) == Some(sent))
                && !found.contains(object)
            {
                found.push(object.clone());
            }
        }
        found
    };
    let listed = objects(node.get("enum"));
    if !listed.is_empty() {
        return one(listed);
    }
    let mut branches = Vec::new();
    for union in ["oneOf", "anyOf"] {
        for branch in node
            .get(union)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let branch = resolved(root, branch, 0);
            let consts: Map<String, Value> = branch
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), resolved(root, v, 0).get("const")?.clone())))
                .collect();
            if consts.get(key) == Some(sent) {
                branches.push(consts);
            }
        }
    }
    if !branches.is_empty() {
        return one(branches);
    }
    let mut examples = objects(node.get("examples"));
    if let Some(example) = node.get("example").and_then(Value::as_object)
        && example.get(key) == Some(sent)
        && !examples.contains(example)
    {
        examples.push(example.clone());
    }
    one(examples)
}

/// The members the object schema `node` requires, by its `$ref`s and `allOf`s.
fn required_members(root: &Value, node: &Value, depth: usize) -> Vec<String> {
    if depth > 8 {
        return Vec::new();
    }
    let node = resolved(root, node, 0);
    let mut out: Vec<String> = node
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for part in node
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.extend(required_members(root, part, depth + 1));
    }
    out
}

/// Whether a member's schema takes a scalar beside an object: a `type` naming one, or a
/// `oneOf` or `anyOf` branch that does. A scalar sent for it switches branch.
fn takes_scalar(root: &Value, schema: Option<&Value>) -> bool {
    fn scalar_type(node: &Value) -> bool {
        let named = |t: &Value| {
            t.as_str()
                .is_some_and(|t| !matches!(t, "object" | "array" | "null"))
        };
        match node.get("type") {
            Some(Value::Array(types)) => types.iter().any(named),
            Some(t) => named(t),
            None => false,
        }
    }
    let Some(node) = schema.map(|node| resolved(root, node, 0)) else {
        return false;
    };
    scalar_type(node)
        || ["oneOf", "anyOf"].iter().any(|union| {
            node.get(*union)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|branch| scalar_type(resolved(root, branch, 0)))
        })
}

/// `node` past its `$ref`s.
fn resolved<'a>(root: &'a Value, node: &'a Value, depth: usize) -> &'a Value {
    match node
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
    {
        Some(target) if depth < 8 => resolved(root, target, depth + 1),
        _ => node,
    }
}

/// Whether a member's schema admits `value`: by its `enum` or `const`, which say every
/// value it takes, or its examples, which say only some. `None` when none says.
fn admits(node: &Value, value: &Value) -> Option<bool> {
    if let Some(values) = node.get("enum").and_then(Value::as_array) {
        return Some(values.contains(value));
    }
    if let Some(constant) = node.get("const") {
        return Some(constant == value);
    }
    let listed = node
        .get("examples")
        .and_then(Value::as_array)
        .is_some_and(|examples| examples.contains(value));
    (listed || node.get("example") == Some(value)).then_some(true)
}

/// Whether a member's schema has a `oneOf` or `anyOf`.
fn is_union(root: &Value, schema: Option<&Value>) -> bool {
    schema.is_some_and(|member| schema_level(root, member, None, 0).0)
}

/// Whether the contract says a client does not set this member, by its `$ref`s and
/// `allOf`s.
fn is_read_only(root: &Value, node: &Value, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    if node.get("readOnly").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(target) = node
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
    {
        return is_read_only(root, target, depth + 1);
    }
    node.get("allOf")
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|p| is_read_only(root, p, depth + 1)))
}

/// Add to an answer the stored members it omits, each only if the answer stays
/// valid. The answer is the base because it is valid, which a stored resource
/// need not be: it may come from a create of another shape, or a fixture.
fn fill_omitted(validator: &SchemaValidator, answer: Value, target: &StoredResource) -> Value {
    let (Value::Object(answer_obj), Value::Object(stored)) = (&answer, &target.data) else {
        return answer;
    };
    let omitted: Map<String, Value> = stored
        .iter()
        .filter(|(k, _)| !answer_obj.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    overlay(validator, answer, Some(&Value::Object(omitted)))
}

/// An answer told of earlier requests, over the stored copy it is ahead of: the
/// copy fills what the answer left out, at any depth, and what the latest write said
/// of the target itself (`own`) stands over what the answer wrote, as a request's own
/// body does (see [`overlay_request`]). What was redacted is not a value to keep.
fn caught_up(
    validator: &SchemaValidator,
    answer: Value,
    target: &StoredResource,
    own: Option<&Value>,
) -> Value {
    let root = validator.schema();
    let filled = deep_fill(root, Some(root), &answer, &target.data);
    let body = if validator.is_valid(&filled) {
        filled
    } else {
        fill_omitted(validator, answer, target)
    };
    let Some(Value::Object(fields)) = own.and_then(without_redacted) else {
        return body;
    };
    let Value::Object(current) = &body else {
        return body;
    };
    let over: Map<String, Value> = fields
        .into_iter()
        .map(|(k, v)| {
            let merged = match current.get(&k) {
                Some(held) => deep_over(held, &v),
                None => v,
            };
            (k, merged)
        })
        .collect();
    overlay(validator, body, Some(&Value::Object(over)))
}

/// Whether `node` (by its `$ref`s and `allOf`s) is a map: it declares no members and
/// does not close itself to others with `additionalProperties: false`. A free-form
/// `{type: object}` is one, as JSON Schema leaves `additionalProperties` open.
fn is_map(root: &Value, node: &Value, depth: usize) -> bool {
    fn walk(root: &Value, node: &Value, depth: usize, declares: &mut bool, closed: &mut bool) {
        if depth > 8 {
            return;
        }
        if let Some(target) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix('#'))
            .and_then(|pointer| root.pointer(pointer))
        {
            return walk(root, target, depth + 1, declares, closed);
        }
        *declares |= node
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| !p.is_empty());
        *closed |= node.get("additionalProperties") == Some(&Value::Bool(false));
        for branch in node
            .get("allOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            walk(root, branch, depth + 1, declares, closed);
        }
    }
    let (mut declares, mut closed) = (false, false);
    walk(root, node, depth, &mut declares, &mut closed);
    !declares && !closed
}

/// What one level of a schema in `root` says, by its `$ref`s and `allOf`s: whether it
/// has a `oneOf` or `anyOf`, and member `key`'s schema if asked for.
fn schema_level<'a>(
    root: &'a Value,
    node: &'a Value,
    key: Option<&str>,
    depth: usize,
) -> (bool, Option<&'a Value>) {
    if depth > 8 {
        return (false, None);
    }
    if let Some(target) = node
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
    {
        return schema_level(root, target, key, depth + 1);
    }
    let mut union = node.get("oneOf").is_some() || node.get("anyOf").is_some();
    let mut member = key.and_then(|k| node.get("properties")?.get(k));
    for branch in node
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (below, found) = schema_level(root, branch, key, depth + 1);
        union |= below;
        member = member.or(found);
    }
    (union, member)
}

/// `answer` with every member of `stored` it omits, at any depth, but not within a
/// `oneOf` or `anyOf`: the branch the answer took stands, with no member of another.
fn deep_fill(root: &Value, schema: Option<&Value>, answer: &Value, stored: &Value) -> Value {
    let (Value::Object(answer_members), Value::Object(stored_members)) = (answer, stored) else {
        return answer.clone();
    };
    if schema.is_some_and(|node| schema_level(root, node, None, 0).0) {
        return answer.clone();
    }
    let mut out = answer_members.clone();
    for (k, v) in stored_members {
        let inner = schema.and_then(|node| schema_level(root, node, Some(k), 0).1);
        match out.get_mut(k) {
            Some(held) => *held = deep_fill(root, inner, held, v),
            None => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// `over` on `base`, objects member by member.
fn deep_over(base: &Value, over: &Value) -> Value {
    let (Value::Object(base_members), Value::Object(over_members)) = (base, over) else {
        return over.clone();
    };
    let mut out = base_members.clone();
    for (k, v) in over_members {
        let merged = match out.get(k) {
            Some(held) => deep_over(held, v),
            None => v.clone(),
        };
        out.insert(k.clone(), merged);
    }
    Value::Object(out)
}

/// What an effect's `set` may put on `stored`: a member holding what was redacted, which a
/// prompt may have shown it, stays as stored there, and the rest of it applies. A member
/// without any is as it came, replacing what is stored.
#[must_use]
pub fn effect_without_redacted(stored: &Value, set: &Map<String, Value>) -> Map<String, Value> {
    set.iter()
        .filter_map(|(key, value)| {
            let kept = without_redacted(value)?;
            let merged = match stored.get(key) {
                Some(held) if kept != *value => deep_over(held, &kept),
                _ => kept,
            };
            Some((key.clone(), merged))
        })
        .collect()
}

/// `value` with what was redacted taken out at any depth: an object loses the
/// member, and an array, which is replaced whole, goes altogether. `None` when
/// nothing is left.
#[must_use]
pub fn without_redacted(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) if text == REDACTED => None,
        Value::Object(members) => {
            let kept: Map<String, Value> = members
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), without_redacted(v)?)))
                .collect();
            (kept.len() == members.len() || !kept.is_empty()).then_some(Value::Object(kept))
        }
        Value::Array(items) => {
            let kept: Option<Vec<Value>> = items
                .iter()
                .map(|item| match item {
                    Value::Object(members) => {
                        let whole = without_redacted(item)?;
                        (whole.as_object().map(Map::len) == Some(members.len())).then_some(whole)
                    }
                    other => without_redacted(other),
                })
                .collect();
            kept.map(Value::Array)
        }
        other => Some(other.clone()),
    }
}

/// Overlay `fields`' top-level members onto an object `base`: all at once if
/// that validates, else each member that keeps the object valid.
fn overlay(validator: &SchemaValidator, base: Value, fields: Option<&Value>) -> Value {
    let (Value::Object(base_obj), Some(Value::Object(fields))) = (&base, fields) else {
        return base;
    };
    let mut merged = base_obj.clone();
    for (k, v) in fields {
        merged.insert(k.clone(), v.clone());
    }
    let merged = Value::Object(merged);
    if validator.is_valid(&merged) {
        return merged;
    }
    // Each member is tried in place and taken back out when it breaks the
    // object, instead of validating a fresh copy per member.
    let mut best = base;
    for (k, v) in fields {
        let Value::Object(obj) = &mut best else {
            return best;
        };
        let previous = obj.insert(k.clone(), v.clone());
        if validator.is_valid(&best) {
            continue;
        }
        if let Value::Object(obj) = &mut best {
            match previous {
                // Back in its place: the key keeps its position.
                Some(previous) => {
                    obj.insert(k.clone(), previous);
                }
                // The last key, so removing it moves no other.
                None => {
                    obj.remove(k);
                }
            }
        }
    }
    best
}

/// Set `body[identity.field]` to the path id (the record's
/// [`mb_mcm::Identity::path_member`] where it has one, so `/issues/{issue_iid}` sets
/// `iid` and the key keeps the answer's value; else the request body's
/// `identity.input_field`), as a string or (when the schema wants one) a
/// number. The answer of an action that does not return its resource is a
/// record of its own: only a member named for the path parameter names the
/// target, unless that parameter is a bare id (`{id}`, see
/// [`mb_mcm::is_generic_id`]), and any other `id` is the record's.
fn force_identity(
    validator: &SchemaValidator,
    op: &Operation,
    call: &OperationCall,
    target: Option<&StoredResource>,
    body: Value,
) -> Value {
    let Some(identity) = &op.identity else {
        return body;
    };
    if op.kind == OperationKind::Command(Effect::Other)
        && op.is_action()
        && identity
            .path_param
            .as_deref()
            .is_none_or(|p| p != identity.field || mb_mcm::is_generic_id(p))
    {
        return body;
    }
    let from_path = identity
        .path_param
        .as_ref()
        .and_then(|p| call.path_params.get(p));
    // A dotted input field (`input.id`, a GraphQL field's one input object) is read as
    // a path, as the runtime reads the target.
    let from_body = || {
        let field = identity.input_field.as_ref()?;
        mb_mcm::member_at(call.body.as_ref()?, field)
    };
    let Some(id) = from_path.or_else(from_body) else {
        return body;
    };
    // The record an envelope or a one-item array holds, else the answer.
    let Some(record) = identity.record_in(&body) else {
        return body;
    };
    if !record.is_object() {
        return body;
    }
    if from_path.is_some()
        && let Some(alternatives) = compound_members(identity)
    {
        return force_alternative(validator, identity, call, body, id, alternatives);
    }
    // A path naming another member than the key (`/issues/{issue_iid}`) sets that
    // member, and the key keeps the answer's own value. A record without the member
    // (an action's own record) takes the value in its key, as before.
    let named = identity.path_member();
    let field = if from_path.is_some() && mb_mcm::member_at(record, named).is_some() {
        named
    } else {
        identity.field.as_str()
    };
    // Only a member the record's schema declares takes the value: a write
    // acknowledgement (`{ok, id, rev}`) of a record keyed by `_id` names it in its
    // own `id`, and gets no `_id` an open schema would let in.
    let declared = validator.declared_properties_at(identity.record.as_ref());
    // A delete's answer that declares no members (`{}`) is no record: the deleted
    // record's key is not added to it.
    if declared.is_none() && op.kind == OperationKind::Command(Effect::Delete) {
        return body;
    }
    // A request member naming another member of the record than its key (GraphQL's
    // `product(handle:)`) sets that member: the key keeps the answer's own value.
    let input = identity
        .input_field
        .as_deref()
        .filter(|f| from_path.is_none() && *f != identity.field);
    let declares = |f: &&str| {
        declared
            .as_ref()
            .is_some_and(|d| consistency::declares_member(d, f))
    };
    let field = match input.filter(declares) {
        Some(member) => member,
        None => match declared_member(declared.as_ref(), field) {
            Some(field) => field,
            None => return body,
        },
    };
    // A path value that reached a held record by another member than its key (a
    // template read by its id where its alias is its key) names that record: its key
    // keeps the held value, not the path's.
    let id = match from_path.and(target) {
        Some(target) if field == identity.field => held_key(identity, id, target).unwrap_or(id),
        _ => id,
    };
    if mb_mcm::member_at(record, field) == Some(id) {
        return body;
    }
    let candidates: Vec<(Value, Value)> = id_candidates(id)
        .into_iter()
        .map(|forced| {
            let mut forced_body = body.clone();
            if let Some(record) = identity.record_in_mut(&mut forced_body) {
                mb_mcm::set_member_at(record, field, forced.clone());
            }
            (forced, forced_body)
        })
        .collect();
    if let Some((_, valid)) = candidates.iter().find(|(_, b)| validator.is_valid(b)) {
        return valid.clone();
    }
    // The identity the request named stands even where the schema bounds it otherwise
    // (`/person/99999999` under a `maximum`): a bound gives way. A type, `pattern` or
    // `enum` does not, as breaking one says the value is another kind of identifier
    // than the member holds. What the forced value breaks counts whether or not the
    // answer's own value broke it too; anything else must have been broken before.
    let before = validator.violations(&body);
    candidates
        .into_iter()
        .find(|(forced, b)| {
            validator.violations(b).iter().all(|(pointer, keyword)| {
                if b.pointer(pointer) == Some(forced) {
                    VALUE_CONSTRAINTS.contains(&keyword.as_str())
                } else {
                    before.contains(&(pointer.clone(), keyword.clone()))
                }
            })
        })
        .map_or(body, |(_, b)| b)
}

/// The keywords that bound a value of the right kind, which an identity the request
/// named overrides (see [`force_identity`]).
const VALUE_CONSTRAINTS: &[&str] = &[
    "maximum",
    "minimum",
    "exclusiveMaximum",
    "exclusiveMinimum",
    "multipleOf",
    "maxLength",
    "minLength",
];

/// The member of a record whose schema declares `declared` that takes the value meant
/// for `member`: `member` itself where the schema declares it (a dotted one by its
/// first step) or declares nothing at all, else the bare id it declares (see
/// [`mb_mcm::is_generic_id`], `id` first), as the id of an answer that is not the
/// record names the record written. `None` when it declares neither.
fn declared_member<'a>(declared: Option<&'a HashSet<String>>, member: &'a str) -> Option<&'a str> {
    let Some(names) = declared else {
        return Some(member);
    };
    if consistency::declares_member(names, member) {
        return Some(member);
    }
    if names.contains("id") {
        return Some("id");
    }
    let mut generic: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| mb_mcm::is_generic_id(n))
        .collect();
    generic.sort_unstable();
    generic.first().copied()
}

/// The key `target` holds, when the path value `id` reached it by another member than
/// its key: the value is not its key, and the record's identity member holds the key
/// it is stored under.
fn held_key<'a>(
    identity: &mb_mcm::Identity,
    id: &Value,
    target: &'a StoredResource,
) -> Option<&'a Value> {
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let held = identity.id_in(&target.data)?;
    (text(id).as_deref() != Some(target.id.as_str())
        && text(held).as_deref() == Some(target.id.as_str()))
    .then_some(held)
}

/// The members a path parameter that names both the key and another member may hold
/// (Heroku's `{app_id_or_name}`: `id` and `name`), key first; `None` for a parameter
/// that names one.
fn compound_members(identity: &mb_mcm::Identity) -> Option<[&str; 2]> {
    let param = identity.path_param.as_deref()?;
    let other = identity.path_field.as_deref()?;
    (other != identity.field
        && mb_mcm::names_member(param, &identity.field)
        && mb_mcm::names_member(param, other))
    .then_some([identity.field.as_str(), other])
}

/// [`force_identity`] for a compound path parameter ([`compound_members`]): the value
/// goes to the key, as the key comes first, unless the key's schema refuses it (a name
/// in a `format: uuid` key); then to the other member, when that takes it. A record
/// holding the value in either already is left as it is, and so is a member the
/// request body sets (a rename): it is the request's. With neither to take it, nothing
/// is set.
fn force_alternative(
    validator: &SchemaValidator,
    identity: &mb_mcm::Identity,
    call: &OperationCall,
    body: Value,
    id: &Value,
    [key, other]: [&str; 2],
) -> Value {
    // An item of a list is held nowhere this tells apart.
    let in_a_list = match &identity.record {
        Some(mb_mcm::RecordAt::Item | mb_mcm::RecordAt::MemberItem(_)) => true,
        Some(mb_mcm::RecordAt::Pointer(tokens)) => tokens.iter().any(|t| t == "0"),
        Some(mb_mcm::RecordAt::Member(_)) | None => false,
    };
    if in_a_list {
        return body;
    }
    let Some(record) = identity.record_in(&body) else {
        return body;
    };
    let same = |held: &Value| match (held, id) {
        (Value::Number(a), Value::String(b)) | (Value::String(b), Value::Number(a)) => {
            a.to_string() == *b
        }
        (a, b) => a == b,
    };
    if [key, other]
        .iter()
        .any(|m| mb_mcm::member_at(record, m).is_some_and(same))
    {
        return body;
    }
    let sent = |member: &str| {
        call.body
            .as_ref()
            .and_then(|b| identity.record_in(b).or(Some(b)))
            .and_then(|b| mb_mcm::member_at(b, member))
            .is_some()
    };
    let chosen = fitted(validator, identity, &body, key, id)
        .map(|forced| (key, forced))
        .or_else(|| fitted(validator, identity, &body, other, id).map(|forced| (other, forced)));
    match chosen {
        Some((member, forced)) if !sent(member) => forced,
        _ => body,
    }
}

/// `body` with `id` in `member` of its record, when the answer's schema takes it there,
/// its formats too; a format the answer breaks elsewhere says nothing of this member.
fn fitted(
    validator: &SchemaValidator,
    identity: &mb_mcm::Identity,
    body: &Value,
    member: &str,
    id: &Value,
) -> Option<Value> {
    // The record's full location, as a format error names it: a deep pointer's
    // every token, not only its envelope member.
    let prefix = identity
        .record
        .as_ref()
        .and_then(mb_mcm::world::record_pointer)
        .map_or_else(String::new, |p| p.as_str().to_owned());
    let at = format!("{prefix}/{}", member.replace('.', "/"));
    let declared = validator.declared_properties_at(identity.record.as_ref());
    if declared.is_some_and(|names| !consistency::declares_member(&names, member)) {
        return None;
    }
    let elsewhere = |location: &str, _: &Value| location != at;
    id_candidates(id).into_iter().find_map(|candidate| {
        let mut forced = body.clone();
        mb_mcm::set_member_at(identity.record_in_mut(&mut forced)?, member, candidate);
        (validator.is_valid(&forced) && validator.formats_hold(&forced, &elsewhere))
            .then_some(forced)
    })
}

/// A path's value as the forms a member may hold it in: as sent, and a string of
/// digits as a number or a number as a string.
fn id_candidates(id: &Value) -> Vec<Value> {
    let mut candidates = vec![id.clone()];
    match id {
        Value::String(s) => {
            if let Ok(n) = s.parse::<i64>() {
                candidates.push(Value::from(n));
            } else if let Some(n) = s.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                candidates.push(Value::Number(n));
            }
        }
        Value::Number(n) => candidates.push(Value::String(n.to_string())),
        _ => {}
    }
    candidates
}

/// The schema of the record an answer of `schema` holds where `identity` says: its
/// envelope's member, or its items; along a deep pointer, an array's items at a `"0"`
/// and a member at any other token.
pub(crate) fn record_schema(
    bundle: &Bundle,
    identity: &mb_mcm::Identity,
    schema: &Value,
) -> Option<Value> {
    match identity.record.as_ref()? {
        mb_mcm::RecordAt::Member(member) => consistency::property_schema(bundle, schema, member),
        mb_mcm::RecordAt::Item => consistency::deref(bundle, schema).get("items").cloned(),
        mb_mcm::RecordAt::MemberItem(member) => {
            let list = consistency::property_schema(bundle, schema, member)?;
            consistency::deref(bundle, &list).get("items").cloned()
        }
        mb_mcm::RecordAt::Pointer(tokens) => tokens.iter().try_fold(schema.clone(), |at, token| {
            let items = (token == "0")
                .then(|| consistency::deref(bundle, &at).get("items").cloned())
                .flatten();
            items.or_else(|| consistency::property_schema(bundle, &at, token))
        }),
    }
}

/// [`reflect`] for an operation whose answer holds its record: the record reflects the
/// request (the record a request body holds the same way, else the body) and the stored
/// target, which is a record, as the answer would were it the record. Then the answer
/// holds it again, as long as it is valid; an answer holding no record, as an empty
/// array, is reflected whole.
fn reflect_record(
    (validator, record_validator): (&SchemaValidator, &SchemaValidator),
    (op, record_op): (&Operation, &Operation),
    call: &OperationCall,
    ctx: &GenerationContext<'_>,
    mut response: GeneratedResponse,
) -> GeneratedResponse {
    let Some(identity) = op.identity.as_ref() else {
        return reflect(validator, op, call, ctx, response);
    };
    let Some(body) = response.body.take() else {
        return response;
    };
    let Some(record) = identity.record_in(&body).cloned() else {
        response.body = Some(body);
        return reflect(validator, op, call, ctx, response);
    };
    let mut record_call = call.clone();
    if let Some(request) = &call.body {
        record_call.body = identity
            .record_in(request)
            .cloned()
            .or(Some(request.clone()));
    }
    response.body = Some(record);
    let mut reflected = reflect(record_validator, record_op, &record_call, ctx, response);
    let held = reflected.body.take();
    let mut answer = body.clone();
    if let (Some(held), Some(slot)) = (held, identity.record_in_mut(&mut answer)) {
        *slot = held;
    }
    reflected.body = Some(if validator.is_valid(&answer) {
        answer
    } else {
        body
    });
    reflected
}

/// The stored resource as a read in another representation answers it: its members,
/// structure and every value but its text as stored, each text value as `generated`
/// wrote it at the same place (see [`is_text`]). A string the schema holds to a fixed
/// form (an `enum`, `const`, `format` or `pattern`) or does not declare is no text. A
/// value the schema then refuses is put back as stored. A top-level member the schema
/// declares that the stored resource lacks (a part the read asked to be embedded) is
/// `generated`'s, and is left out again when the schema refuses it. A result that still
/// does not validate is the stored resource when that does, else `generated`, as
/// [`overlay_target`] decides. Text is taken only where `shown`, the target as the prompt
/// showed it ([`GenerationContext::shown_target`]), holds it: what the prompt left out
/// stays as stored.
fn restate(
    validator: &SchemaValidator,
    target: &StoredResource,
    shown: &Value,
    generated: Value,
) -> Value {
    let mut texts = Vec::new();
    // Where the prompt showed text, by construction (see [`restated_view`]).
    let shown = restated_view(shown);
    text_pointers(&shown, &generated, None, String::new(), &mut texts);
    let mut merged = target.data.clone();
    for (pointer, text) in texts.into_iter().take(MAX_RESTATED_TEXTS) {
        if validator.fixes_string(&pointer) {
            continue;
        }
        if let Some(slot) = merged.pointer_mut(&pointer) {
            *slot = Value::String(text);
        }
    }
    let mut added: Vec<String> = Vec::new();
    if let (Value::Object(members), Value::Object(answered), Some(declared)) =
        (&mut merged, &generated, validator.declared_property_names())
    {
        for (name, value) in answered {
            if !members.contains_key(name) && declared.contains(name) {
                members.insert(name.clone(), value.clone());
                added.push(name.clone());
            }
        }
    }
    for _ in 0..MAX_RESTATE_PASSES {
        let violations = validator.violations(&merged);
        if violations.is_empty() {
            return merged;
        }
        for (pointer, _) in violations {
            if let (Some(slot), Some(stored)) =
                (merged.pointer_mut(&pointer), target.data.pointer(&pointer))
            {
                *slot = stored.clone();
                continue;
            }
            // Within a member only the answer has: that member goes.
            let top = pointer.split('/').nth(1).unwrap_or_default();
            let top = top.replace("~1", "/").replace("~0", "~");
            if added.contains(&top)
                && let Value::Object(members) = &mut merged
            {
                members.remove(&top);
            }
        }
    }
    if validator.is_valid(&merged) {
        merged
    } else if validator.is_valid(&target.data) {
        target.data.clone()
    } else {
        generated
    }
}

/// Rounds of putting values the schema refuses back as stored, in [`restate`].
const MAX_RESTATE_PASSES: usize = 3;

/// Text values [`restate`] takes from an answer at most.
const MAX_RESTATED_TEXTS: usize = 256;

/// Each place where `stored` holds a text value (see [`is_text`]) and `generated` holds
/// another non-empty string, with that string: its JSON pointer below `at`. `member` is
/// the name of the member `stored` is the value of. Arrays are matched item by item
/// only when both have the same length; a member only one side has is left out.
fn text_pointers(
    stored: &Value,
    generated: &Value,
    member: Option<&str>,
    at: String,
    out: &mut Vec<(String, String)>,
) {
    match (stored, generated) {
        (Value::Object(stored), Value::Object(generated)) => {
            for (name, value) in stored {
                if let Some(answered) = generated.get(name) {
                    let step = name.replace('~', "~0").replace('/', "~1");
                    text_pointers(value, answered, Some(name), format!("{at}/{step}"), out);
                }
            }
        }
        (Value::Array(stored), Value::Array(generated)) if stored.len() == generated.len() => {
            for (i, (value, answered)) in stored.iter().zip(generated).enumerate() {
                text_pointers(value, answered, member, format!("{at}/{i}"), out);
            }
        }
        (Value::String(text), Value::String(answered))
            if is_text(member, text) && !answered.is_empty() && answered != text =>
        {
            out.push((at, answered.clone()));
        }
        _ => {}
    }
}

/// `value`, a target a read restates in another representation, as its prompt shows it:
/// its members that hold text ([`is_text`]), which is what [`restate`] takes from the
/// answer, each at its place, and its own values besides, which say what it is. A
/// nested object that holds text keeps its values too, and a list that holds text all
/// its items (in their places); one that holds none is left out.
pub(crate) fn restated_view(value: &Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(object_view(members, 0).0),
        other => other.clone(),
    }
}

/// Bounds [`text_view`] (recursive data).
const MAX_VIEW_DEPTH: usize = 16;

/// `members` as [`restated_view`] shows them, and whether they hold text.
fn object_view(members: &Map<String, Value>, depth: usize) -> (Map<String, Value>, bool) {
    let mut shown = Map::new();
    let mut text = false;
    for (name, value) in members {
        match value {
            Value::Object(_) | Value::Array(_) => {
                if let Some(kept) = text_view(value, Some(name), depth + 1) {
                    text = true;
                    shown.insert(name.clone(), kept);
                }
            }
            Value::String(s) => {
                text |= is_text(Some(name), s);
                shown.insert(name.clone(), value.clone());
            }
            scalar => {
                shown.insert(name.clone(), scalar.clone());
            }
        }
    }
    (shown, text)
}

/// `value`, the value of member `member`, as [`restated_view`] shows it: `None` when it
/// holds no text.
fn text_view(value: &Value, member: Option<&str>, depth: usize) -> Option<Value> {
    if depth > MAX_VIEW_DEPTH {
        return None;
    }
    match value {
        Value::String(text) => is_text(member, text).then(|| value.clone()),
        Value::Object(members) => {
            let (shown, text) = object_view(members, depth);
            text.then_some(Value::Object(shown))
        }
        Value::Array(items) => {
            let shown: Vec<Option<Value>> = items
                .iter()
                .map(|item| text_view(item, member, depth + 1))
                .collect();
            shown.iter().any(Option::is_some).then(|| {
                Value::Array(
                    shown
                        .into_iter()
                        .zip(items)
                        .map(|(kept, item)| kept.unwrap_or_else(|| item.clone()))
                        .collect(),
                )
            })
        }
        _ => None,
    }
}

/// Name parts that say a member identifies, locates or codes something.
const FIXED_NAME_PARTS: &[&str] = &[
    "id", "ids", "key", "keys", "code", "codes", "slug", "uuid", "guid", "token", "path", "url",
    "uri", "href", "email", "hash", "etag", "sha", "type", "kind", "status", "state", "currency",
    "locale", "language", "lang", "country", "timezone", "mime", "format",
];

/// The parts of member name `name`, lower case: split at `_`, `-`, `.`, spaces and
/// camelCase boundaries (`genreIds` → `genre`, `ids`; `userID` → `user`, `id`).
fn name_parts(name: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for c in name.chars() {
        if matches!(c, '_' | '-' | '.' | ' ') {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            previous_lower = false;
            continue;
        }
        if c.is_uppercase() && previous_lower && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        previous_lower = c.is_lowercase() || c.is_ascii_digit();
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Whether string `value` of member `member` is text a representation may restate (a
/// title, an overview), not a value that identifies, locates or codes something or is
/// written in a fixed form. It is not when:
/// - the member's last name part is one of [`FIXED_NAME_PARTS`] (`id`, `genreIds`,
///   `country_code`, `poster_path`, `status`);
/// - the value has no letter, or is shaped as a URL, a path, an address or a date;
/// - the value is one token (no space) that is short (3 characters or fewer), all upper
///   case, or mixes letters with digits or `/`, `#`, `:` (`en`, `USD`, `tt0348914`,
///   `image/jpeg`, `#ff0000`).
fn is_text(member: Option<&str>, value: &str) -> bool {
    let fixed_name = member
        .map(name_parts)
        .and_then(|parts| parts.last().cloned())
        .is_some_and(|last| FIXED_NAME_PARTS.contains(&last.as_str()));
    let fixed_shape = value.contains("://")
        || value.starts_with('/')
        || value.contains('@')
        || value
            .as_bytes()
            .get(..5)
            .is_some_and(|head| head[..4].iter().all(u8::is_ascii_digit) && head[4] == b'-');
    let token = !value.chars().any(char::is_whitespace);
    let code = token
        && (value.chars().count() <= 3
            || value.chars().all(|c| !c.is_lowercase())
            || value
                .chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '/' | '#' | ':')));
    value.chars().any(char::is_alphabetic) && !fixed_name && !fixed_shape && !code
}

/// Overlay the stored resource's top-level fields onto a generated object.
/// If the merge is invalid, prefer the stored data when it validates, else
/// keep the generated body.
///
/// `deep` (a GraphQL read, generated for a selection the stored record may hold only
/// part of) merges at every depth instead: a stored member's value stands, and what
/// the generated answer holds that the stored one lacks below it is kept (a user's
/// stored repositories take the `languages` a wider selection asked for), list items
/// paired by `id`, else in order ([`merge_deep`]).
fn overlay_target(
    validator: &SchemaValidator,
    target: &StoredResource,
    generated: Value,
    deep: bool,
) -> Value {
    let (Value::Object(mut merged), Value::Object(stored)) = (generated.clone(), &target.data)
    else {
        return generated;
    };
    for (k, v) in stored {
        let value = match (deep, merged.remove(k)) {
            (true, Some(below)) => merge_deep(v, below, 0),
            _ => v.clone(),
        };
        merged.insert(k.clone(), value);
    }
    let merged = Value::Object(merged);
    if validator.is_valid(&merged) {
        merged
    } else if validator.is_valid(&target.data) {
        target.data.clone()
    } else {
        generated
    }
}

/// Bounds [`merge_deep`] (recursive data).
const MAX_MERGE_DEPTH: usize = 24;

/// `stored` over `generated`: an object keeps `generated`'s members `stored` lacks and
/// merges those both hold; a list keeps `stored`'s items, each over the generated item
/// with its `id`, else over the next generated item no stored item's `id` claims;
/// anything else is `stored`. How a GraphQL read lays the record it holds over what it
/// generated for a wider selection.
pub fn merge_stored(stored: &Value, generated: Value) -> Value {
    merge_deep(stored, generated, 0)
}

/// [`merge_stored`], `depth` deep.
fn merge_deep(stored: &Value, generated: Value, depth: usize) -> Value {
    if depth > MAX_MERGE_DEPTH {
        return stored.clone();
    }
    match (stored, generated) {
        (Value::Object(held), Value::Object(mut below)) => {
            for (k, v) in held {
                let value = match below.remove(k) {
                    Some(g) => merge_deep(v, g, depth + 1),
                    None => v.clone(),
                };
                below.insert(k.clone(), value);
            }
            Value::Object(below)
        }
        (Value::Array(held), Value::Array(mut below)) => {
            let id = |v: &Value| v.get("id").filter(|id| !id.is_null()).cloned();
            let held_ids: Vec<Value> = held.iter().filter_map(id).collect();
            let mut claimed = vec![false; below.len()];
            // By id first, then each unpaired item takes the next generated one that no
            // stored item's id claims.
            let mut pairs: Vec<Option<usize>> = held
                .iter()
                .map(|item| {
                    let want = id(item)?;
                    let at = below.iter().position(|g| id(g).as_ref() == Some(&want))?;
                    claimed[at] = true;
                    Some(at)
                })
                .collect();
            for pair in pairs.iter_mut().filter(|p| p.is_none()) {
                *pair = (0..below.len()).find(|&at| {
                    !claimed[at] && id(&below[at]).is_none_or(|g| !held_ids.contains(&g))
                });
                if let Some(at) = *pair {
                    claimed[at] = true;
                }
            }
            let out = held
                .iter()
                .zip(pairs)
                .map(|(item, at)| match at {
                    Some(at) => merge_deep(item, std::mem::take(&mut below[at]), depth + 1),
                    None => item.clone(),
                })
                .collect();
            Value::Array(out)
        }
        (held, _) => held.clone(),
    }
}

/// Client errors that say who asks, how or how often, or that the record is there but
/// in a state that refuses the call (a conflict, a failed precondition, a range or an
/// expectation it cannot meet), never that a record is missing.
const NOT_OF_A_RECORD: [u16; 18] = [
    401, 403, 405, 406, 407, 408, 409, 411, 412, 413, 414, 415, 416, 417, 426, 428, 429, 431,
];

/// The status `op` declares for a read of what is not there when it declares no
/// `404` (a `4XX` range declares one) and no `default`: a declared `410`, which by
/// its status says the resource is gone; else the one client error it declares by
/// code that is not about who asks, how or how often, nor about a record's state
/// ([`NOT_OF_A_RECORD`]), as an API
/// answering every refusal with one status (a `400` or a `422`) answers this one too.
/// A `403` never stands in, whatever its description says, and keeps the problem+json
/// `404`; nor does one of two such statuses, as which fits is not said.
fn missing_status(op: &Operation) -> Option<u16> {
    if op.output_for_status(404).is_some() {
        return None;
    }
    if op
        .outputs
        .iter()
        .any(|o| o.status == StatusSelector::Code(410))
    {
        return Some(410);
    }
    let mut candidates = op.outputs.iter().filter_map(|o| match o.status {
        StatusSelector::Code(code)
            if (400..500).contains(&code) && !NOT_OF_A_RECORD.contains(&code) =>
        {
            Some(code)
        }
        _ => None,
    });
    let only = candidates.next()?;
    candidates.next().is_none().then_some(only)
}

#[cfg(test)]
mod missing_status_tests {
    use super::missing_status;

    fn op_at(path: &str, responses: &str) -> mb_mcm::Operation {
        let contract = format!(
            r#"
openapi: 3.0.0
info: {{title: t, version: "1"}}
paths:
  {path}:
    get:
      operationId: readOne
      parameters: [{{name: id, in: path, required: true, schema: {{type: string}}}}]
      responses:
        "200": {{description: ok, content: {{application/json: {{schema: {{type: object, properties: {{id: {{type: string}}}}}}}}}}}}
{responses}
"#
        );
        let bundle = mb_import::compile(contract.as_bytes()).unwrap();
        bundle
            .operations
            .into_iter()
            .find(|o| o.id == "readOne")
            .unwrap()
    }

    fn op_of(responses: &str) -> mb_mcm::Operation {
        op_at("/items/products/{id}", responses)
    }

    #[test]
    fn a_declared_410_stands_for_404() {
        let gone = r#"        "400": {description: "Bad query."}
        "410": {description: "Gone."}"#;
        assert_eq!(missing_status(&op_of(gone)), Some(410));
    }

    #[test]
    fn otherwise_the_404_stays() {
        // A 403 of any description, a declared 404, a 4XX range, or a default.
        let fits = r#"        "403": {description: "FORBIDDEN: the item does not exist."}"#;
        assert_eq!(missing_status(&op_of(fits)), None);
        let declared = r#"        "404": {description: "Not found."}
        "410": {description: "Gone."}"#;
        assert_eq!(missing_status(&op_of(declared)), None);
        let range = r#"        "4XX": {description: "A client error."}
        "410": {description: "Gone."}"#;
        assert_eq!(missing_status(&op_of(range)), None);
        let default = r#"        "410": {description: "Gone."}
        default: {description: "An error."}"#;
        assert_eq!(missing_status(&op_of(default)), None);
        assert_eq!(missing_status(&op_of("")), None);
    }

    #[test]
    fn the_one_declared_client_error_stands_for_404() {
        let one = r#"        "401": {description: "No key."}
        "422": {description: "Refused."}"#;
        assert_eq!(missing_status(&op_of(one)), Some(422));
        let alone = r#"        "400": {description: "Bad request."}"#;
        assert_eq!(missing_status(&op_of(alone)), Some(400));
        let two = r#"        "400": {description: "Bad request."}
        "422": {description: "Refused."}"#;
        assert_eq!(missing_status(&op_of(two)), None);
        let limited = r#"        "429": {description: "Slow down."}"#;
        assert_eq!(missing_status(&op_of(limited)), None);
    }

    /// A conflict or a failed precondition says the record is there, not that it is
    /// missing: the problem+json `404` stays.
    #[test]
    fn a_conflict_or_precondition_is_not_a_missing_record() {
        for (code, description) in [
            ("409", "Conflict - the thing is locked."),
            (
                "412",
                "Precondition failed: the If-Match tag does not match.",
            ),
            ("416", "Range not satisfiable."),
            ("417", "Expectation failed."),
        ] {
            let responses = format!("        \"{code}\": {{description: \"{description}\"}}");
            assert_eq!(missing_status(&op_of(&responses)), None, "{code}");
        }
        // Beside one that stands in, it is not a second candidate.
        let beside = r#"        "409": {description: "Conflict."}
        "422": {description: "Refused."}"#;
        assert_eq!(missing_status(&op_of(beside)), Some(422));
    }

    #[test]
    fn n5_api_key_403_is_not_a_missing_record() {
        let op = op_at(
            "/api/accounts/{id}",
            r#"        "401": {description: "No token."}
        "403": {description: "The API key lacks the required scope."}"#,
        );
        assert_eq!(missing_status(&op), None);
    }

    #[test]
    fn n5_user_permission_403_is_not_a_missing_record() {
        let op = op_at(
            "/users/{id}",
            r#"        "403": {description: "The authenticated user does not have permission for this action."}"#,
        );
        assert_eq!(missing_status(&op), None);
    }

    #[test]
    fn n5_permission_403_naming_the_resource() {
        let op = op_at(
            "/items/products/{id}",
            r#"        "403": {description: "You are not allowed to view this product."}"#,
        );
        assert_eq!(missing_status(&op), None);
    }
}

/// The RFC 6901 pointer of `tokens` (`["noteEdge"]` is `/noteEdge`; none is `""`).
fn json_pointer(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| format!("/{}", t.replace('~', "~0").replace('/', "~1")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A member's single `example` admits only what it says, as importers that keep
    /// the keyword hand it over, and pairs the members of an object example.
    #[test]
    fn a_single_example_admits_its_value_and_pairs_its_object() {
        let member = json!({"type": "string", "example": "reserved"});
        assert_eq!(admits(&member, &json!("reserved")), Some(true));
        assert_eq!(admits(&member, &json!("active")), None);
        let object =
            json!({"type": "object", "example": {"value": "reserved", "label": "Reserved"}});
        let paired = paired_with(&object, &object, "value", &json!("reserved"));
        assert_eq!(
            paired.map(Value::Object),
            Some(json!({"value": "reserved", "label": "Reserved"}))
        );
        assert_eq!(
            paired_with(&object, &object, "value", &json!("active")),
            None
        );
    }

    /// Two examples pairing different objects with the same value pair none.
    #[test]
    fn examples_that_disagree_pair_nothing() {
        let object = json!({"examples": [
            {"value": "reserved", "label": "Reserved"},
            {"value": "reserved", "label": "Held"},
        ]});
        assert_eq!(
            paired_with(&object, &object, "value", &json!("reserved")),
            None
        );
    }

    /// A union with a scalar branch takes a scalar; one of objects only does not.
    #[test]
    fn a_union_takes_a_scalar_only_with_a_scalar_branch() {
        let root = json!({"$defs": {"S": {"type": "object"}}});
        let mixed = json!({"oneOf": [{"type": "string"}, {"$ref": "#/$defs/S"}]});
        let objects = json!({"oneOf": [{"$ref": "#/$defs/S"}, {"type": "object"}]});
        assert!(takes_scalar(&root, Some(&mixed)));
        assert!(!takes_scalar(&root, Some(&objects)));
        assert!(takes_scalar(
            &root,
            Some(&json!({"type": ["object", "string"]}))
        ));
        assert!(!takes_scalar(&root, None));
    }

    /// An empty contract with `defs` as its definitions.
    fn with_defs(defs: Value) -> Bundle {
        let mut bundle =
            mb_import::compile(b"openapi: 3.0.3\ninfo: {title: t, version: \"1\"}\npaths: {}\n")
                .unwrap();
        bundle.defs = defs.as_object().cloned().unwrap_or_default();
        bundle
    }

    /// A member's schema is found through escaped steps, `$ref`s, array items, a
    /// nullable union and a map's values; an undeclared member has none.
    #[test]
    fn a_schema_is_found_at_a_pointer() {
        let item = json!({"type": "object", "properties": {"label": {"type": "string", "pattern": "^[a-z]+$"}}});
        let bundle = with_defs(json!({"Item": item}));
        let schema = json!({"type": "object", "properties": {
            "a/b": {"type": "integer"},
            "tags": {"type": "array", "items": {"$ref": "#/$defs/Item"}},
            "maybe": {"anyOf": [{"type": "null"}, {"type": "object", "properties": {"n": {"type": "integer"}}}]},
            "labels": {"type": "object", "additionalProperties": {"type": "string"}}
        }});
        let at = |p: &str| consistency::schema_at(&bundle, &schema, p);
        assert_eq!(at("/a~1b"), Some(json!({"type": "integer"})));
        assert_eq!(
            at("/tags/3/label"),
            Some(json!({"type": "string", "pattern": "^[a-z]+$"}))
        );
        assert_eq!(at("/maybe/n"), Some(json!({"type": "integer"})));
        assert_eq!(at("/labels/any key"), Some(json!({"type": "string"})));
        assert_eq!(at(""), Some(schema.clone()));
        assert_eq!(at("/nope"), None);
        assert_eq!(at("/a~1b/deeper"), None);
    }

    /// Through a union, the branch the instance is of is stepped into: the one its
    /// discriminator names, else the one its pinned members agree with.
    #[test]
    fn a_union_is_stepped_into_through_the_instances_branch() {
        let bundle = with_defs(json!({
            "Done": {"type": "object", "properties": {"status": {"enum": ["done"]}, "code": {"type": "string", "pattern": "^D"}}},
            "Pending": {"type": "object", "properties": {"status": {"enum": ["pending"]}, "code": {"type": "integer"}}}
        }));
        let engine = Engine::new(None, EngineConfig::default());
        let branches = json!([{"$ref": "#/$defs/Pending"}, {"$ref": "#/$defs/Done"}]);
        let tagged = json!({"oneOf": branches, "discriminator": {"propertyName": "status"}});
        let untagged = json!({"anyOf": branches});
        let done = json!({"status": "done", "code": "x"});
        for union in [&tagged, &untagged] {
            assert_eq!(
                engine.schema_at(&bundle, union, "/code", &done),
                Some(json!({"type": "string", "pattern": "^D"})),
                "{union}"
            );
        }
        let pending = json!({"status": "pending", "code": "x"});
        assert_eq!(
            engine.schema_at(&bundle, &tagged, "/code", &pending),
            Some(json!({"type": "integer"}))
        );
    }

    /// A drawn member is valid, the same for the same labels, and apart for others.
    #[test]
    fn a_member_is_drawn_valid_and_alike_for_its_labels() {
        let bundle = with_defs(json!({}));
        let engine = Engine::new(None, EngineConfig::default());
        let schema = json!({"type": "object", "properties": {"code": {"type": "string", "pattern": "^[A-Z]{8}$"}}});
        let instance = json!({"code": "bad"});
        let draw =
            |labels: &[&str]| engine.draw_at(&bundle, (&schema, &instance), "/code", (7, labels));
        let one = draw(&["widgets", "w1", "/code"]).unwrap();
        let code = one.as_str().unwrap();
        assert!(
            code.len() == 8 && code.chars().all(|c| c.is_ascii_uppercase()),
            "{one}"
        );
        assert_eq!(draw(&["widgets", "w1", "/code"]), Some(one.clone()));
        assert_ne!(draw(&["widgets", "w2", "/code"]), Some(one));
        assert_eq!(
            engine.draw_at(&bundle, (&schema, &instance), "/nope", (7, &[])),
            None
        );
    }

    fn orders() -> Bundle {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/openapi/orders-3.0.yaml"
        );
        mb_import::compile(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Every contract upload has a new digest: the shape caches stay
    /// bounded however many there were (MB-ENGINE-PERF-1).
    #[test]
    fn shape_caches_stay_bounded_across_digests() {
        let engine = Engine::new(None, EngineConfig::default());
        let mut bundle = orders();
        let op = bundle.operation("getOrder").unwrap().clone();
        let schema = op.success_output().unwrap().schema.clone().unwrap();
        let call = OperationCall::default();
        for i in 0..MAX_SHAPES + 100 {
            bundle.source_digest = format!("digest-{i}");
            engine.shaped(&bundle, &op, 200, &schema, (false, None), &call);
        }
        assert!(engine.shapes.len() <= MAX_SHAPES, "{}", engine.shapes.len());
        assert!(
            engine.member_names.len() <= MAX_SHAPES,
            "{}",
            engine.member_names.len()
        );
        // Still a memo: the same key is answered from it.
        let before = engine.shapes.len();
        engine.shaped(&bundle, &op, 200, &schema, (false, None), &call);
        assert_eq!(engine.shapes.len(), before);
    }

    /// A list operation's answer keeps the optional array its items are in, and any
    /// answer keeps the one the world description says holds its records; a read's
    /// optional array still goes first.
    #[test]
    fn shaping_keeps_a_lists_items() {
        let engine = Engine::new(
            None,
            EngineConfig {
                output_budget: 40,
                ..EngineConfig::default()
            },
        );
        let bundle = orders();
        let heavy = json!({"type": "object", "properties": {
            "a": {"type": "string"}, "b": {"type": "string"}, "c": {"type": "string"},
            "d": {"type": "string"}, "e": {"type": "string"}, "f": {"type": "string"}
        }});
        let schema = json!({"type": "object", "required": ["count"], "properties": {
            "count": {"type": "integer"},
            "orders": {"type": "array", "items": {
                "type": "object",
                "required": ["id"],
                "properties": {"id": {"type": "string"}, "detail": heavy}
            }}
        }});
        let call = OperationCall::default();
        let kept = |id: &str, records: Option<&mb_mcm::world::Pointer>| {
            let op = bundle.operation(id).unwrap();
            let shaped = engine
                .shaped(&bundle, op, 200, &schema, (false, records), &call)
                .unwrap();
            shaped.schema["properties"].get("orders").is_some()
        };
        assert!(kept("listOrders", None));
        assert!(!kept("getOrder", None));
        let records = mb_mcm::world::Pointer::parse("/orders").unwrap();
        assert!(kept("getOrder", Some(&records)));
    }

    /// The per-member fallback keeps each member that leaves the object
    /// valid, puts back a member it replaced when the new value breaks it,
    /// and leaves the other keys in place (MB-ENGINE-PERF-10).
    #[test]
    fn merge_deep_keeps_what_the_stored_record_lacks_below_it() {
        let stored = json!({"name": "held", "repos": {"nodes": [
            {"id": "R_1", "name": "hello"},
            {"id": "R_2", "name": "world"},
            {"name": "no-id"}
        ]}});
        let generated = json!({"name": "new", "extra": 1, "repos": {"total": 3, "nodes": [
            {"id": "R_2", "name": "w", "langs": ["Go"]},
            {"id": "R_9", "name": "x", "langs": ["C"]},
            {"name": "y", "langs": ["Rust"]}
        ]}});
        assert_eq!(
            merge_deep(&stored, generated, 0),
            json!({"name": "held", "extra": 1, "repos": {"total": 3, "nodes": [
                // The next generated item no stored id claims.
                {"id": "R_1", "name": "hello", "langs": ["C"]},
                // By id.
                {"id": "R_2", "name": "world", "langs": ["Go"]},
                {"name": "no-id", "langs": ["Rust"]}
            ]}})
        );
        // A scalar or a list of scalars stands as stored.
        assert_eq!(
            merge_deep(&json!([1, 2]), json!([3, 4, 5]), 0),
            json!([1, 2])
        );
    }

    #[test]
    fn overlay_falls_back_to_each_member_that_stays_valid() {
        let v = SchemaValidator::new(&json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "integer"},
                "c": {"type": "string"}
            },
            "additionalProperties": {"type": "integer"}
        }))
        .unwrap();
        // The fallback as it was: a validated copy per member.
        let by_copies = |base: Value, fields: &Value| {
            let mut best = base;
            for (k, value) in fields.as_object().unwrap() {
                let mut candidate = best.clone();
                candidate
                    .as_object_mut()
                    .unwrap()
                    .insert(k.clone(), value.clone());
                if v.is_valid(&candidate) {
                    best = candidate;
                }
            }
            best
        };
        let base = json!({"b": 1, "a": "x"});
        let fields = json!({"a": "y", "b": "bad", "c": "z", "d": 2, "e": "bad"});
        let out = overlay(&v, base.clone(), Some(&fields));
        assert_eq!(out, json!({"a": "y", "b": 1, "c": "z", "d": 2}));
        let old = by_copies(base, &fields);
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&out), keys(&old));
        // All at once when that validates.
        let out = overlay(&v, json!({"a": "x"}), Some(&json!({"b": 3})));
        assert_eq!(out, json!({"a": "x", "b": 3}));
    }

    /// A request's list of objects goes onto the answer's item by item: what the
    /// answer's items say beside the request's members stays, and an LLM's answer keeps
    /// its own values where a faker's takes the request's.
    #[test]
    fn a_request_list_echoes_onto_the_answer_item_by_item() {
        let item = json!({"type": "object", "properties": {
            "key": {"type": ["string", "null"]},
            "name": {"type": "string"},
            "email": {"type": "string"},
            "state": {"type": ["string", "null"]},
            "tags": {"type": "array", "items": {"type": "object"}},
        }});
        let v = SchemaValidator::new(&json!({
            "type": "object",
            "properties": {"items": {"type": "array", "items": item}, "count": {"type": "integer"}},
        }))
        .unwrap();
        let answer = json!({"count": 1, "items": [{
            "key": "k-1", "name": "Alpha", "state": "ACTIVE", "tags": [{"id": "t1", "label": "x"}],
        }]});
        let sent = json!({"items": [{
            "name": "Alpha", "email": "a@x", "state": null, "key": null,
            "tags": [{"label": "x", "note": "n"}],
        }]});
        let merged = json!({"count": 1, "items": [{
            "key": "k-1", "name": "Alpha", "email": "a@x", "state": "ACTIVE",
            "tags": [{"id": "t1", "label": "x", "note": "n"}],
        }]});
        for answer_wins in [true, false] {
            let out = echo_request(&v, answer.clone(), Some(&sent), answer_wins);
            assert_eq!(out, merged, "{answer_wins}");
        }
        // Items in another order disagree on `name`: an LLM's list stands; a faker's
        // items take the request's values and keep the keys they drew.
        let answer = json!({"items": [{"key": "1", "name": "B"}, {"key": "2", "name": "A"}]});
        let sent = json!({"items": [{"name": "A", "email": "a@x"}, {"name": "B", "email": "b@x"}]});
        let llm = echo_request(&v, answer.clone(), Some(&sent), true);
        assert_eq!(llm["items"], answer["items"]);
        let faker = echo_request(&v, answer.clone(), Some(&sent), false);
        assert_eq!(
            faker["items"],
            json!([
                {"key": "1", "name": "A", "email": "a@x"},
                {"key": "2", "name": "B", "email": "b@x"},
            ])
        );
        // As many items or none: the request's list replaces the answer's, as before.
        let two = json!({"items": [{"name": "a"}, {"name": "b"}, {"name": "c"}]});
        let out = echo_request(&v, answer, Some(&two), true);
        assert_eq!(out["items"], two["items"]);
    }

    /// A create's free-form object (`{type: object}`, no members declared and
    /// `additionalProperties` left open) or an object with no schema at all is taken
    /// whole from the request: the client never sees keys it did not send. A declared
    /// object still goes member by member.
    #[test]
    fn echo_takes_a_free_form_or_undeclared_object_whole() {
        let v = SchemaValidator::new(&json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "metadata": {"type": "object"},
                "meta": {"type": "object", "properties": {"uid": {"type": "string"}}},
            },
        }))
        .unwrap();
        let answer = json!({
            "id": "x",
            "metadata": {"invented": "yes"},
            "meta": {"uid": "u-1", "extra": {"invented": "yes"}},
        });
        let sent = json!({
            "metadata": {"order": "7"},
            "meta": {"name": "n", "extra": {"order": "7"}},
        });
        let out = echo_request(&v, answer, Some(&sent), true);
        assert_eq!(out["metadata"], json!({"order": "7"}), "{out}");
        assert_eq!(
            out["meta"],
            json!({"uid": "u-1", "name": "n", "extra": {"order": "7"}}),
            "{out}"
        );
    }

    /// Apps read by `{app_id_or_name}`, a compound parameter (`id` or `name`), their
    /// `id` of `id_schema`, with the validator of its answer.
    fn apps(id_schema: &str) -> (Operation, SchemaValidator) {
        let contract = format!(
            r##"
openapi: 3.0.0
info: {{title: Apps, version: "1"}}
paths:
  /apps/{{app_id_or_name}}:
    parameters:
      - {{name: app_id_or_name, in: path, required: true, schema: {{type: string}}}}
    patch:
      operationId: updateApp
      requestBody:
        content:
          application/json:
            schema:
              type: object
              properties:
                id: {id_schema}
                name: {{type: string}}
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema: {{$ref: "#/components/schemas/App"}}
components:
  schemas:
    App:
      type: object
      properties:
        id: {id_schema}
        name: {{type: string}}
"##
        );
        let bundle = mb_import::compile(contract.as_bytes()).unwrap();
        let op = bundle.operation("updateApp").unwrap().clone();
        let identity = op.identity.as_ref().unwrap();
        assert_eq!(
            compound_members(identity),
            Some(["id", "name"]),
            "{identity:?}"
        );
        let schema = op.success_output().unwrap().schema.as_ref().unwrap();
        let v = SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).unwrap();
        (op, v)
    }

    fn by_path(value: &str, body: Option<Value>) -> OperationCall {
        let mut path_params = Map::new();
        path_params.insert("app_id_or_name".into(), json!(value));
        OperationCall {
            operation_id: "updateApp".into(),
            path_params,
            body,
            ..OperationCall::default()
        }
    }

    #[test]
    fn a_path_value_that_reached_a_record_by_another_member_keeps_its_key() {
        let bundle = mb_import::compile(
            br##"
openapi: 3.0.0
info: {title: Tags, version: "1"}
paths:
  /tags/{name}:
    parameters:
      - {name: name, in: path, required: true, schema: {type: string}}
    put:
      operationId: putTag
      requestBody:
        content: {application/json: {schema: {$ref: "#/components/schemas/Tag"}}}
      responses:
        "200": {description: ok, content: {application/json: {schema: {$ref: "#/components/schemas/Tag"}}}}
components:
  schemas:
    Tag:
      type: object
      properties:
        name: {type: string}
        num: {type: integer}
"##,
        )
        .unwrap();
        let op = bundle.operation("putTag").unwrap().clone();
        assert_eq!(op.identity.as_ref().unwrap().field, "name");
        let schema = op.success_output().unwrap().schema.as_ref().unwrap();
        let v = SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).unwrap();
        let mut path_params = Map::new();
        path_params.insert("name".into(), json!("7"));
        let call = OperationCall {
            operation_id: "putTag".into(),
            path_params,
            ..OperationCall::default()
        };
        let answer = json!({"name": "7", "num": 7});
        let held = StoredResource {
            resource_type: "tag".into(),
            id: "red".into(),
            data: json!({"name": "red", "num": 7}),
        };
        // Reached by `num`: the key stays the held one.
        let out = force_identity(&v, &op, &call, Some(&held), answer.clone());
        assert_eq!(out, json!({"name": "red", "num": 7}));
        // Nothing held, or held under the path value: the path's value.
        let out = force_identity(&v, &op, &call, None, json!({"name": "x", "num": 7}));
        assert_eq!(out, answer);
        let under_path = StoredResource {
            id: "7".into(),
            data: json!({"name": "7", "num": 7}),
            ..held
        };
        let out = force_identity(&v, &op, &call, Some(&under_path), json!({"name": "x"}));
        assert_eq!(out, json!({"name": "7"}));
    }

    #[test]
    fn a_compound_path_value_goes_to_the_key_and_else_to_the_member_that_takes_it() {
        let (op, v) = apps("{type: string}");
        let answer = json!({"id": "a1", "name": "blue"});
        // Held already in either member: left as it is.
        let out = force_identity(&v, &op, &by_path("blue", None), None, answer.clone());
        assert_eq!(out, answer);
        let out = force_identity(&v, &op, &by_path("b2", None), None, answer.clone());
        assert_eq!(out, json!({"id": "b2", "name": "blue"}));

        let (uuid, v) = apps("{type: string, format: uuid}");
        let id = "0b7e5f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
        let out = force_identity(
            &v,
            &uuid,
            &by_path("green", None),
            None,
            json!({"id": id, "name": "x"}),
        );
        assert_eq!(
            out,
            json!({"id": id, "name": "green"}),
            "a uuid key refuses a name"
        );
    }

    #[test]
    fn a_compound_path_value_leaves_a_member_the_request_sets() {
        // A rename: the request's name stands, and so does an id it sends.
        let (op, v) = apps("{type: string}");
        let answer = json!({"id": "a2", "name": "green"});
        let call = by_path("blue", Some(json!({"id": "a2", "name": "green"})));
        assert_eq!(force_identity(&v, &op, &call, None, answer.clone()), answer);
    }

    #[test]
    fn a_compound_path_value_forces_nothing_into_a_record_held_as_a_list_item() {
        // The item a list holds may be another record than the one the path names.
        for record in [
            mb_mcm::RecordAt::Item,
            mb_mcm::RecordAt::MemberItem("apps".into()),
        ] {
            let (mut op, _) = apps("{type: string}");
            if let Some(identity) = op.identity.as_mut() {
                identity.record = Some(record.clone());
            }
            let answer = match &record {
                mb_mcm::RecordAt::Item => json!([{"id": "a1", "name": "other"}]),
                _ => json!({"apps": [{"id": "a1", "name": "other"}]}),
            };
            let v = SchemaValidator::new(&json!({})).unwrap();
            let out = force_identity(&v, &op, &by_path("blue", None), None, answer.clone());
            assert_eq!(out, answer, "{record:?}");
        }
    }

    #[test]
    fn a_compound_path_value_into_a_deep_record_keeps_the_key_format() {
        // The record sits at `/data/zone`: a name breaks its uuid key there, so it
        // goes to the other member, as for a record at the top.
        let (mut op, _) = apps("{type: string, format: uuid}");
        if let Some(identity) = op.identity.as_mut() {
            identity.record = Some(mb_mcm::RecordAt::Pointer(vec![
                "data".into(),
                "zone".into(),
            ]));
        }
        let schema = json!({
            "type": "object",
            "properties": {"data": {"type": "object", "properties": {"zone": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "format": "uuid"},
                    "name": {"type": "string"}
                }
            }}}}
        });
        let v = SchemaValidator::for_output(&schema).unwrap();
        let id = "0b7e5f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
        let answer = json!({"data": {"zone": {"id": id, "name": "x"}}});
        let out = force_identity(&v, &op, &by_path("green", None), None, answer);
        assert_eq!(
            out,
            json!({"data": {"zone": {"id": id, "name": "green"}}}),
            "a uuid key refuses a name at a deep pointer"
        );
        assert!(v.is_valid_output(&out), "{out}");
    }

    /// `PUT /{db}/{docid}` whose identity a world description names `_id`, answering
    /// 201 with the write acknowledgement `schema`.
    fn acknowledged_put(schema: &str) -> (Operation, SchemaValidator, OperationCall) {
        let contract = format!(
            r##"
openapi: 3.0.0
info: {{title: Docs, version: "1"}}
paths:
  /{{db}}/{{docid}}:
    parameters:
      - {{name: db, in: path, required: true, schema: {{type: string}}}}
      - {{name: docid, in: path, required: true, schema: {{type: string}}}}
    put:
      operationId: putDoc
      requestBody:
        content: {{application/json: {{schema: {{type: object}}}}}}
      responses:
        "201":
          description: ok
          content:
            application/json:
              schema: {{$ref: "#/components/schemas/WriteResult"}}
components:
  schemas:
    WriteResult: {schema}
"##
        );
        let bundle = mb_import::compile(contract.as_bytes()).unwrap();
        let mut op = bundle.operation("putDoc").unwrap().clone();
        op.kind = OperationKind::Command(Effect::Update);
        op.identity = Some(mb_mcm::Identity {
            field: "_id".into(),
            path_param: Some("docid".into()),
            input_field: None,
            path_field: None,
            record: None,
        });
        let schema = op.output_for_status(201).unwrap().schema.as_ref().unwrap();
        let v = SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).unwrap();
        let mut path_params = Map::new();
        path_params.insert("db".into(), json!("orders"));
        path_params.insert("docid".into(), json!("order-001"));
        let call = OperationCall {
            operation_id: "putDoc".into(),
            path_params,
            ..OperationCall::default()
        };
        (op, v, call)
    }

    #[test]
    fn a_write_acknowledgement_gets_the_id_member_its_schema_declares() {
        let (op, v, call) = acknowledged_put(
            "{type: object, properties: {ok: {type: boolean}, id: {type: string}, rev: {type: string}}}",
        );
        let out = force_identity(&v, &op, &call, None, json!({"ok": true, "rev": "1-abc"}));
        assert_eq!(out, json!({"ok": true, "rev": "1-abc", "id": "order-001"}));
    }

    #[test]
    fn an_answer_declaring_the_identity_member_gets_it() {
        let (op, v, call) = acknowledged_put(
            "{type: object, properties: {_id: {type: string}, id: {type: string}, rev: {type: string}}}",
        );
        let out = force_identity(&v, &op, &call, None, json!({"rev": "1-abc"}));
        assert_eq!(out, json!({"rev": "1-abc", "_id": "order-001"}));
    }

    #[test]
    fn an_input_field_inside_an_input_object_names_the_id() {
        let (mut op, v, mut call) = acknowledged_put("{type: object}");
        if let Some(identity) = op.identity.as_mut() {
            identity.path_param = None;
            identity.input_field = Some("input.id".into());
        }
        call.path_params = Map::new();
        call.body = Some(json!({"input": {"id": "order-001"}}));
        let out = force_identity(&v, &op, &call, None, json!({"ok": true}));
        assert_eq!(out, json!({"ok": true, "_id": "order-001"}));
    }

    #[test]
    fn an_answer_declaring_neither_id_member_gets_none_added() {
        let (op, v, call) = acknowledged_put(
            "{type: object, properties: {ok: {type: boolean}, rev: {type: string}}}",
        );
        let answer = json!({"ok": true, "rev": "1-abc"});
        assert_eq!(force_identity(&v, &op, &call, None, answer.clone()), answer);
        // A schema that declares no members still takes the identity member.
        let (op, v, call) = acknowledged_put("{type: object}");
        let out = force_identity(&v, &op, &call, None, json!({"ok": true}));
        assert_eq!(out, json!({"ok": true, "_id": "order-001"}));
    }

    /// A read's answer carries the id its path named even past the schema's bound
    /// (TMDB's `/person/99999999` under `maximum: 5000000`), as a number where the
    /// member is one.
    #[test]
    fn a_read_keeps_the_path_id_past_a_schema_bound() {
        let contract = r##"
openapi: 3.0.0
info: {title: T, version: "1"}
paths:
  /person/{person_id}:
    get:
      operationId: getPerson
      parameters: [{name: person_id, in: path, required: true, schema: {type: integer}}]
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  id: {type: integer, minimum: 0, maximum: 5000000}
                  name: {type: string}
"##;
        let bundle = mb_import::compile(contract.as_bytes()).unwrap();
        let mut op = bundle.operation("getPerson").unwrap().clone();
        op.identity = Some(mb_mcm::Identity {
            field: "id".into(),
            path_param: Some("person_id".into()),
            input_field: None,
            path_field: None,
            record: None,
        });
        let schema = op.success_output().unwrap().schema.as_ref().unwrap();
        let v = SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).unwrap();
        let mut path_params = Map::new();
        path_params.insert("person_id".into(), json!("99999999"));
        let call = OperationCall {
            operation_id: "getPerson".into(),
            path_params,
            ..OperationCall::default()
        };
        let answer = json!({"id": 5_000_000, "name": "x"});
        let out = force_identity(&v, &op, &call, None, answer);
        assert_eq!(out, json!({"id": 99_999_999, "name": "x"}));
        // A number past the bound, not the string the answer's own wrong value would
        // otherwise excuse.
        let answer = json!({"id": "5000000", "name": "x"});
        let out = force_identity(&v, &op, &call, None, answer);
        assert_eq!(out, json!({"id": 99_999_999, "name": "x"}));
    }

    /// A path value of another kind than the identity member (a word for an integer, a
    /// value its `pattern` or `enum` refuses) is not forced, even past an answer whose
    /// own value broke the same rule.
    #[test]
    fn a_read_does_not_force_a_path_value_of_another_kind() {
        let contract = r##"
openapi: 3.0.0
info: {title: T, version: "1"}
paths:
  /things/{thing_id}:
    get:
      operationId: getThing
      parameters: [{name: thing_id, in: path, required: true, schema: {type: string}}]
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  id: {type: integer, maximum: 100}
                  code: {type: string, pattern: "^[0-9]+$"}
                  kind: {type: string, enum: [a, b]}
"##;
        let bundle = mb_import::compile(contract.as_bytes()).unwrap();
        let mut op = bundle.operation("getThing").unwrap().clone();
        let schema = op.success_output().unwrap().schema.as_ref().unwrap();
        let v = SchemaValidator::for_output(&bundle.with_reachable_defs(schema)).unwrap();
        let mut path_params = Map::new();
        path_params.insert("thing_id".into(), json!("foo"));
        let call = OperationCall {
            operation_id: "getThing".into(),
            path_params,
            ..OperationCall::default()
        };
        for (field, answer) in [
            ("id", json!({"id": 7})),
            ("code", json!({"code": "12"})),
            ("code", json!({"code": "abc"})),
            ("kind", json!({"kind": "a"})),
            ("kind", json!({"kind": "zz"})),
        ] {
            op.identity = Some(mb_mcm::Identity {
                field: field.into(),
                path_param: Some("thing_id".into()),
                input_field: None,
                path_field: None,
                record: None,
            });
            let out = force_identity(&v, &op, &call, None, answer.clone());
            assert_eq!(out, answer, "{field}");
        }
    }

    #[test]
    fn a_delete_answer_declaring_no_members_gets_no_identity() {
        let (mut op, v, call) = acknowledged_put("{type: object, example: {}}");
        op.kind = OperationKind::Command(Effect::Delete);
        assert_eq!(force_identity(&v, &op, &call, None, json!({})), json!({}));
        // A delete answering a schema that declares the member still gets it.
        let (mut op, v, call) =
            acknowledged_put("{type: object, properties: {_id: {type: string}}}");
        op.kind = OperationKind::Command(Effect::Delete);
        let out = force_identity(&v, &op, &call, None, json!({}));
        assert_eq!(out, json!({"_id": "order-001"}));
    }

    /// A read by path answering `{<siblings>, data: Deal}`, its siblings `properties`.
    fn enveloped(required: &str, properties: &str) -> Bundle {
        let contract = format!(
            r##"
openapi: 3.1.0
info: {{title: T, version: "1"}}
paths:
  /deals:
    get:
      operationId: listDeals
      responses: {{"200": {{description: ok, content: {{application/json: {{schema: {{type: object, required: [data], properties: {{data: {{type: array, items: {{$ref: "#/components/schemas/Deal"}}}}}}}}}}}}}}}}
  /deals/{{id}}:
    parameters: [{{name: id, in: path, required: true, schema: {{type: integer}}}}]
    get:
      operationId: getDeal
      responses: {{"200": {{description: ok, content: {{application/json: {{schema: {{$ref: "#/components/schemas/Out"}}}}}}}}}}
components:
  schemas:
    Deal: {{type: object, required: [id], properties: {{id: {{type: integer}}}}}}
    Out:
      allOf:
        - {{type: object, required: [data], properties: {{data: {{$ref: "#/components/schemas/Deal"}}}}}}
        - {{type: object, required: [{required}], properties: {{{properties}}}}}
"##
        );
        mb_import::compile(contract.as_bytes()).unwrap()
    }

    fn held(bundle: &Bundle, kept: Option<&Map<String, Value>>) -> Option<Value> {
        let engine = Engine::new(None, EngineConfig::default());
        let op = bundle.operation("getDeal").unwrap();
        assert!(
            matches!(
                op.identity.as_ref().and_then(|i| i.record.as_ref()),
                Some(mb_mcm::RecordAt::Member(m)) if m == "data"
            ),
            "{:?}",
            op.identity
        );
        engine.held_answer(bundle, op, &json!({"id": 7}), kept, None)
    }

    /// A Relay create answering its note at `/noteEdge/node`: the edge's required
    /// `cursor` is drawn under `noteEdge` and filled there, its `__typename` told by
    /// its schema; levels that draw nothing leave the top-level draws as they were.
    #[test]
    fn deeper_envelope_levels_are_drawn_and_filled_under_their_path() {
        let sdl = r#"
type Note { id: ID! body: String! }
type NoteEdge { cursor: String! node: Note }
type Bare { node: Note }
type Wrap { bare: Bare! }
type AddNotePayload { ok: Boolean! noteEdge: NoteEdge wrap: Wrap! }
type Query { note(id: ID!): Note }
type Mutation { addNote(body: String!): AddNotePayload }
"#;
        let bundle = mb_import::compile(sdl.as_bytes()).unwrap();
        let engine = Engine::new(None, EngineConfig::default());
        let op = bundle.operation("Mutation.addNote").unwrap();
        assert_eq!(
            op.identity.as_ref().and_then(|i| i.record.clone()),
            Some(mb_mcm::RecordAt::Pointer(vec![
                "noteEdge".into(),
                "node".into()
            ]))
        );
        let drawn = engine.envelope_draws(&bundle, op, None);
        assert_eq!(drawn["ok"], json!(true), "{drawn:?}");
        let cursor = drawn["noteEdge"]["cursor"].clone();
        assert!(cursor.is_string(), "{drawn:?}");
        let note = json!({"__typename": "Note", "id": "n1", "body": "hi"});
        let answer = engine
            .held_answer(&bundle, op, &note, Some(&drawn), None)
            .unwrap();
        assert_eq!(answer["noteEdge"]["node"], note);
        assert_eq!(answer["noteEdge"]["cursor"], cursor);
        assert_eq!(answer["noteEdge"]["__typename"], "NoteEdge");

        // Three levels, the deeper two drawing nothing: the top level's draws alone.
        let mut deep = op.clone();
        if let Some(identity) = deep.identity.as_mut() {
            identity.record = Some(mb_mcm::RecordAt::Pointer(vec![
                "wrap".into(),
                "bare".into(),
                "node".into(),
            ]));
        }
        let drawn = engine.envelope_draws(&bundle, &deep, None);
        let top: Vec<&String> = drawn.keys().collect();
        assert!(!top.contains(&&"wrap".to_string()), "{drawn:?}");
        assert_eq!(drawn.get("ok"), Some(&json!(true)), "{drawn:?}");
        assert!(drawn.values().all(|v| !v.is_object()), "{drawn:?}");
    }

    #[test]
    fn patched_members_tell_a_patch_inside_from_one_of_a_member() {
        let raw = json!({"response": {"ok": "yes", "data": {"at": "now"}, "gone": 1}});
        let answer = json!({"ok": true, "data": {"at": "2026-01-01T00:00:00Z"}, "new": 2});
        let patched = PatchedMembers::between(&raw, &answer).unwrap();
        assert_eq!(patched.changed_inside, ["data"]);
        let mut replaced = patched.replaced.clone();
        replaced.sort();
        assert_eq!(replaced, ["gone", "new", "ok"]);
        let same = json!({"ok": true, "data": {}});
        assert_eq!(
            PatchedMembers::between(&same, &same),
            Some(PatchedMembers::default())
        );
        assert_eq!(PatchedMembers::between(&json!([1]), &answer), None);
    }

    #[test]
    fn required_members_look_through_refs_and_all_of() {
        let bundle = enveloped("status", "status: {type: string}");
        let schema = json!({"$ref": "#/$defs/Out"});
        assert_eq!(
            consistency::required_members(&bundle, &schema),
            ["data", "status"]
        );
        assert!(consistency::required_members(&bundle, &json!({"type": "object"})).is_empty());
    }

    #[test]
    fn a_fixed_value_is_what_the_schema_says_and_no_guess() {
        let bundle = enveloped("s", "s: {type: string}");
        let fixed = |schema: Value| consistency::fixed_value(&bundle, &schema);
        assert_eq!(fixed(json!({"const": "ok"})), Some(json!("ok")));
        assert_eq!(fixed(json!({"enum": ["ok"]})), Some(json!("ok")));
        assert_eq!(
            fixed(json!({"enum": ["ok", "error"], "default": "error"})),
            Some(json!("error"))
        );
        // The first of several values, or an example, is a guess.
        assert_eq!(fixed(json!({"enum": ["ok", "error"]})), None);
        assert_eq!(fixed(json!({"type": "string", "example": "ok"})), None);
        assert_eq!(fixed(json!({"type": "boolean"})), None);
    }

    #[test]
    fn held_answer_fills_what_is_fixed_or_kept_and_gives_up_on_the_rest() {
        let record = json!({"id": 7});
        // What the schema fixes.
        let bundle = enveloped(
            "status, ok",
            "status: {type: string, enum: [success]}, ok: {type: boolean, default: true}",
        );
        assert_eq!(
            held(&bundle, None),
            Some(json!({"status": "success", "ok": true, "data": record}))
        );
        // A free boolean: what was kept, else nothing.
        let bundle = enveloped("success", "success: {type: boolean}");
        assert_eq!(held(&bundle, None), None);
        let kept: Map<String, Value> = json!({"success": true}).as_object().unwrap().clone();
        assert_eq!(
            held(&bundle, Some(&kept)),
            Some(json!({"success": true, "data": record}))
        );
        // The first of several enum values is no answer.
        let bundle = enveloped("status", "status: {type: string, enum: [success, error]}");
        assert_eq!(held(&bundle, None), None);
        // A string's example that suits it stands; a boolean's never does.
        let bundle = enveloped("message", "message: {type: string, examples: [Done]}");
        assert_eq!(
            held(&bundle, None),
            Some(json!({"message": "Done", "data": record}))
        );
        let bundle = enveloped("success", "success: {type: boolean, examples: [true]}");
        assert_eq!(held(&bundle, None), None);
        let bundle = enveloped("count", "count: {type: integer, examples: [not-a-number]}");
        assert_eq!(held(&bundle, None), None);
    }

    #[test]
    fn envelope_draws_are_the_members_nothing_tells_and_the_same_each_time() {
        let bundle = enveloped(
            "status, code, message",
            "status: {type: string, enum: [success]}, code: {type: integer, minimum: 1}, \
             message: {type: string, examples: [Done]}",
        );
        let op = bundle.operation("getDeal").unwrap();
        let engine = Engine::new(None, EngineConfig::default());
        let drawn = engine.envelope_draws(&bundle, op, None);
        // What the schema tells is not drawn.
        assert_eq!(drawn.keys().collect::<Vec<_>>(), ["code"]);
        assert!(drawn["code"].as_i64().is_some_and(|c| c >= 1), "{drawn:?}");
        assert_eq!(engine.envelope_draws(&bundle, op, None), drawn);
        let answer = engine
            .held_answer(&bundle, op, &json!({"id": 7}), Some(&drawn), None)
            .unwrap();
        assert!(
            engine.serve_stored(&bundle, op, &answer, None).is_some(),
            "{answer}"
        );
        // A boolean nothing tells is `true`: the answer is a success.
        let bundle = enveloped("ok", "ok: {type: boolean}");
        let op = bundle.operation("getDeal").unwrap();
        assert_eq!(
            engine.envelope_draws(&bundle, op, None),
            json!({"ok": true}).as_object().unwrap().clone()
        );
        // No envelope: nothing.
        let bundle = enveloped("data", "");
        let op = bundle.operation("getDeal").unwrap();
        assert!(engine.envelope_draws(&bundle, op, None).is_empty());
    }
}

#[cfg(test)]
mod answer_cap_tests {
    use super::*;
    use serde_json::json;

    fn schema(schema: Value) -> ResponseFormat {
        ResponseFormat::JsonSchema {
            name: "s".into(),
            schema,
        }
    }

    #[test]
    fn the_cap_is_a_few_times_the_output_budget_or_the_estimate_whichever_is_larger() {
        let small = schema(json!({"type": "object", "properties": {"id": {"type": "string"}}}));
        // 4 x 1500 tokens x 3.5 bytes.
        assert_eq!(answer_cap(&small, 1500), Some(21_000));
        let props: serde_json::Map<String, Value> = (0..2000)
            .map(|i| (format!("member_{i}"), json!({"type": "string"})))
            .collect();
        let large = schema(json!({"type": "object", "properties": props}));
        assert!(answer_cap(&large, 1500).unwrap_or_default() > 21_000);
        assert_eq!(answer_cap(&ResponseFormat::JsonObject, 1500), None);
    }

    /// With the output budget off, answers may be any size: a page of 10 charges or
    /// a map of 20 users is never cut.
    #[test]
    fn no_cap_with_the_output_budget_off() {
        let users = schema(json!({"type": "object", "additionalProperties": {"type": "object"}}));
        assert_eq!(answer_cap(&users, 0), None);
        // A 10 KB map of users fits the default cap.
        assert!(answer_cap(&users, 1500).unwrap_or_default() > 10_000);
    }
}

#[cfg(test)]
mod restate_tests {
    use serde_json::json;

    use super::{StoredResource, is_text, name_parts, restate, restated_view};
    use crate::validate::SchemaValidator;

    fn held(data: serde_json::Value) -> StoredResource {
        StoredResource {
            resource_type: "show".into(),
            id: "1".into(),
            data,
        }
    }

    #[test]
    fn names_split_at_separators_and_camel_case() {
        assert_eq!(name_parts("genreIds"), ["genre", "ids"]);
        assert_eq!(name_parts("userID"), ["user", "id"]);
        assert_eq!(name_parts("country_code"), ["country", "code"]);
        assert_eq!(name_parts("x-api-key"), ["x", "api", "key"]);
    }

    #[test]
    fn only_text_is_text() {
        for (member, value) in [
            ("name", "Deadwood"),
            ("overview", "A western town."),
            ("title", "Law & Order"),
        ] {
            assert!(is_text(Some(member), value), "{member}: {value}");
        }
        for (member, value) in [
            ("id", "Deadwood"),
            ("userID", "Someone"),
            ("genreIds", "Drama"),
            ("slug", "deadwood"),
            ("country_code", "Great Britain"),
            ("poster_path", "dw.jpg"),
            ("status", "Ended"),
            ("original_language", "English"),
            ("name", "en"),
            ("name", "USD"),
            ("name", "tt0348914"),
            ("name", "image/jpeg"),
            ("name", "#ff0000"),
            ("name", "https://example.com/a b"),
            ("name", "/a/b c"),
            ("name", "2004-03-21"),
            ("name", "a@b.c d"),
            ("name", "1234"),
        ] {
            assert!(!is_text(Some(member), value), "{member}: {value}");
        }
    }

    #[test]
    fn a_restatement_takes_only_text_from_the_answer() {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer"},
                "name": {"type": "string"},
                "ref": {"type": "string", "format": "uuid"},
                "network": {"type": "object", "properties": {
                    "id": {"type": "integer"}, "name": {"type": "string"}}},
                "genres": {"type": "array", "items": {"type": "object", "properties": {
                    "id": {"type": "integer"}, "name": {"type": "string"}}}},
                "seasons": {"type": "array", "items": {"type": "object", "properties": {
                    "name": {"type": "string"}}}},
                "summary": {"type": "string"}
            }
        });
        let validator = SchemaValidator::new(&schema).unwrap();
        let stored = held(json!({
            "id": 1,
            "name": "Deadwood",
            "ref": "kept as stored value",
            "network": {"id": 6, "name": "Home Box Office"},
            "genres": [{"id": 37, "name": "Western"}, {"id": 18, "name": "Drama"}],
            "seasons": [{"name": "Season One"}],
            "summary": "A western town."
        }));
        let answer = json!({
            "id": 2,
            "name": "Deadwood (VF)",
            "ref": "a translated value",
            "network": {"id": 7, "name": "Chaîne Payante"},
            "genres": [{"id": 1, "name": "Ouest"}, {"id": 2, "name": "Drame dramatique"}],
            "seasons": [{"name": "Saison Un"}, {"name": "Saison Deux"}],
            "summary": {"text": "an object, not a string"},
            "added": "a member the schema does not declare"
        });
        let merged = restate(&validator, &stored, &stored.data, answer);
        assert_eq!(
            merged,
            json!({
                "id": 1,
                "name": "Deadwood (VF)",
                // Held to a format: never text.
                "ref": "kept as stored value",
                "network": {"id": 6, "name": "Chaîne Payante"},
                "genres": [{"id": 37, "name": "Ouest"}, {"id": 18, "name": "Drame dramatique"}],
                // Another length: matched to nothing.
                "seasons": [{"name": "Season One"}],
                // Not a string in the answer.
                "summary": "A western town."
            })
        );
    }

    #[test]
    fn a_restated_target_is_shown_by_its_text() {
        let stored = json!({
            "id": 1,
            "name": "Deadwood",
            "poster_path": "/a.jpg",
            "genre_ids": [37, 18],
            "network": {"id": 6, "name": "Home Box Office", "logo_path": "/b.png"},
            "genres": [{"id": 37}, {"id": 18, "name": "Drama"}],
            "images": {"posters": [{"file_path": "/c.jpg", "width": 500}]}
        });
        assert_eq!(
            restated_view(&stored),
            json!({
                "id": 1,
                "name": "Deadwood",
                "poster_path": "/a.jpg",
                "network": {"id": 6, "name": "Home Box Office", "logo_path": "/b.png"},
                // Each item keeps its place.
                "genres": [{"id": 37}, {"id": 18, "name": "Drama"}]
            })
        );
    }

    #[test]
    fn a_restatement_takes_text_only_where_it_was_shown() {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer"},
                "name": {"type": "string"},
                "credits": {"type": "object", "properties": {
                    "cast": {"type": "array", "items": {"type": "string"}}}}
            }
        });
        let validator = SchemaValidator::new(&schema).unwrap();
        let stored =
            held(json!({"id": 1, "name": "Deadwood", "credits": {"cast": ["Al Swearengen"]}}));
        let shown = json!({"id": 1, "name": "Deadwood"});
        let answer = json!({"id": 1, "name": "Deadwood (VF)", "credits": {"cast": ["Made Up"]}});
        assert_eq!(
            restate(&validator, &stored, &shown, answer),
            json!({"id": 1, "name": "Deadwood (VF)", "credits": {"cast": ["Al Swearengen"]}})
        );
    }

    #[test]
    fn a_restatement_keeps_what_the_answer_embeds() {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer"},
                "name": {"type": "string"},
                "credits": {"type": "object", "properties": {
                    "cast": {"type": "array", "items": {"type": "string"}}}},
                "videos": {"type": "object", "properties": {
                    "results": {"type": "array"}}}
            }
        });
        let validator = SchemaValidator::new(&schema).unwrap();
        let stored = held(json!({"id": 1, "name": "Deadwood"}));
        let answer = json!({
            "id": 2,
            "name": "Deadwood (VF)",
            "credits": {"cast": ["Timothy Olyphant"]},
            // Refused by the schema: left out.
            "videos": {"results": "none"},
            "undeclared": true
        });
        assert_eq!(
            restate(&validator, &stored, &stored.data, answer),
            json!({"id": 1, "name": "Deadwood (VF)", "credits": {"cast": ["Timothy Olyphant"]}})
        );
    }
}
