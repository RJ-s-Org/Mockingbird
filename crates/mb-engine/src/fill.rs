//! [`Engine::fill`]: values for the members of a stored record that nothing else
//! decides, the one LLM call of the state-first executor's creates and replaces.

use std::borrow::Cow;

use mb_llm::{ResponseFormat, Usage};
use mb_mcm::{Bundle, Operation};
use serde_json::{Map, Value, json};

use crate::guards::{Checks, Echoes};
use crate::{Engine, FakerHints, OperationCall, compact, consistency, format_name, prompt, seed};

/// The call a record is filled for: the operation that writes it and its request.
#[derive(Clone, Copy, Debug)]
pub struct FillContext<'a> {
    /// The operation writing the record.
    pub op: &'a Operation,
    /// The call it answers.
    pub call: &'a OperationCall,
    /// The members the request sent for the record, where the executor read them
    /// from somewhere other than the body's top level (inside an `input` or
    /// resource-named wrapper); `None` reads the body's top level.
    pub sent: Option<&'a Map<String, Value>>,
    /// What says who the caller is: what the session's routes that name it (a
    /// `/user`, a `/users/@me`) answered, for the objects of the record of the same
    /// schema (an issue's `user`).
    pub caller: &'a [CallerAnswer],
    /// The top-level enum members that are the record's state (a lifecycle member, one
    /// a world rule moves between values) whose start nothing gave: the model picks
    /// each, never the persona's single named value or the first listed one; its
    /// `default`, else its first value that reads as a start (`open`, `active`,
    /// `pending`, `requires_*`...), else its first value, only when the model writes
    /// none.
    pub states: &'a [String],
}

/// What a route that says who the caller is answered ([`FillContext::caller`]).
#[derive(Clone, Debug, PartialEq)]
pub struct CallerAnswer {
    /// The schema of its answer.
    pub schema: Value,
    /// Its scalar members.
    pub members: Map<String, Value>,
}

/// What [`Engine::fill`] wrote.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filled {
    /// A value for each member asked for that `schema` declares.
    pub members: Map<String, Value>,
    /// What the LLM call cost; nothing offline.
    pub usage: Usage,
    /// The model was asked and its call failed, never gave a valid answer, or (for
    /// [`Engine::fill_read`]) answered none of what it was asked: what it was asked for
    /// is the faker's. Never so offline.
    pub fell_back: bool,
    /// The model was asked: there was something to ask, a provider, and a schema to check
    /// its answer by.
    pub called: bool,
}

/// Whether [`Engine::fill`] answers `null` for the member `name` (`member`, its schema)
/// with no model call: a nullable object or list that is a reference to another record,
/// or is optional (not in `required`).
fn nulled_by_fill(bundle: &Bundle, required: &[String], name: &str, member: &Value) -> bool {
    admits_null(bundle, member)
        && structured(bundle, member)
        && (reference(bundle, member) || !required.iter().any(|r| r == name))
}

/// The members of `missing` [`Engine::fill`] answers `null` for with no model call (see
/// its doc): what nothing else may fill in its place.
#[must_use]
pub fn fill_nulls(bundle: &Bundle, schema: &Value, missing: &[String]) -> Vec<String> {
    let required = consistency::required_members(bundle, schema);
    missing
        .iter()
        .filter(|m| {
            consistency::property_schema(bundle, schema, m)
                .is_some_and(|member| nulled_by_fill(bundle, &required, m, &member))
        })
        .cloned()
        .collect()
}

impl Engine {
    /// Values for the `missing` members of a record whose `schema` declares them, the
    /// record holding `known` already. A member that may be null and holds a reference
    /// to another record (an id-or-object member) is null, and so is an optional one
    /// (not in `schema`'s `required`) that holds any other object or list; an optional
    /// object or list of objects that may not be null gets no value unless the request
    /// body sent a member of its name (absent too when the model writes it no valid
    /// value). Of the rest, those holding free text ([`free_text`]) and the objects
    /// and lists the request sent a member of the name of (the model carries the sent
    /// items over) come from one structured-output LLM call whose schema is `schema`
    /// restricted to them, with `known` in the prompt so that the values agree with
    /// it, an object asked for its free-text members alone (the faker writing the rest
    /// of it, and nothing the model wrote unasked kept); none is made when none is
    /// left. A list of objects the request sent nothing for is empty (where the schema
    /// allows). Of what is left, a request value of the same name, letter case and
    /// separators aside, is echoed where it fits (`To` into `to`); a scalar that may be null is null
    /// and a boolean false, as on a fresh record; an enum is the one value the persona
    /// names, the model's when the persona names it otherwise, else its `default`, else
    /// its first value (`enum_choice`), but one of [`FillContext::states`] is the
    /// model's; and every other member (ids, numbers,
    /// formatted, patterned or timestamp strings, objects of nothing else) is the
    /// faker's, with no model call. Inside an object the faker draws, a member the
    /// call's context gives (`Context::nested`: the request at its path; inside an
    /// object of the schema of a [`FillContext::caller`] answer, its member of that
    /// name; right below the top, a path or query parameter of its name) is that value,
    /// where the object still validates; such a string is no free text to ask for.
    /// A member the answer leaves invalid is the faker's too (the answer's local
    /// patch), and so is every member when the call fails or there is no provider,
    /// but an object or list that may be null is null; the faker draws by the engine's
    /// seed, the operation and the request. A member `schema` does not declare gets no
    /// value, nor one the faker draws `null` for.
    pub async fn fill(
        &self,
        bundle: &Bundle,
        schema: &Value,
        known: &Map<String, Value>,
        missing: &[String],
        ctx: FillContext<'_>,
    ) -> Filled {
        self.fill_as(bundle, schema, known, missing, ctx, false)
            .await
    }

    /// [`Engine::fill`] for a record a read answers that nothing stored yet (the first
    /// read of it), the record holding `known` already (what the path says, its ids,
    /// its start states). The model is asked for what only it can write of a record
    /// that already lived: its free text, its links (`*_url`, `href`, a URL `format`:
    /// the model writes a generated read's links today, and nothing builds them), its
    /// booleans (inside the objects asked for too), an enum the persona speaks of, a
    /// scalar the persona names (`vote_average`) and a list of objects it names (a
    /// movie's `genres`); an object is asked for those alone, but for another record
    /// below the top (an object requiring an `id` or `uri` of its own: a pull
    /// request's `base.repo`), which the faker and the call's context write. Its dates
    /// are the model's too (a `date` or `date-time` string, or one named as a date: a
    /// film's `release_date`), but the moments the server stamps on its own record
    /// (`created_at`, `updated`), which the faker writes. Another record at the top
    /// that may be null and is optional (an issue's `assignee`) is null: nothing names
    /// one; a required one (an issue's `user`) is filled as other members are, but a
    /// required reference that may be null (an id or the record), which is an id drawn
    /// in the shape its examples show and not asked of the model. The rest
    /// is filled as a create's is, but that a scalar that may be null is the faker's,
    /// not a fresh record's `null`, and a member the model leaves out of its answer is
    /// the faker's too. [`Filled::fell_back`] says whether the
    /// model was asked and gave nothing.
    pub async fn fill_read(
        &self,
        bundle: &Bundle,
        schema: &Value,
        known: &Map<String, Value>,
        missing: &[String],
        ctx: FillContext<'_>,
    ) -> Filled {
        self.fill_as(bundle, schema, known, missing, ctx, true)
            .await
    }

    /// [`Engine::fill`], or [`Engine::fill_read`] when `read`.
    async fn fill_as(
        &self,
        bundle: &Bundle,
        schema: &Value,
        known: &Map<String, Value>,
        missing: &[String],
        ctx: FillContext<'_>,
        read: bool,
    ) -> Filled {
        let FillContext {
            op,
            call,
            sent,
            caller,
            states,
        } = ctx;
        let declared: Vec<(&str, Value)> = missing
            .iter()
            .filter_map(|m| Some((m.as_str(), consistency::property_schema(bundle, schema, m)?)))
            .collect();
        let mut filled = Filled::default();
        if declared.is_empty() {
            return filled;
        }
        // The request's members: what the executor read the record from (inside a
        // wrapper), else the body's top level.
        let body = call.body.as_ref().and_then(Value::as_object);
        let sent = sent.or(body);
        let was_sent = |name: &str| sent.is_some_and(|s| s.contains_key(name));
        let context = Context {
            call,
            sent,
            body,
            callers: caller_objects(bundle, &declared, caller),
        };
        // A string the context gives is no free text to ask for (and is set after).
        let resolved = |path: &str| context.nested(path).is_some_and(Value::is_string);
        // A nullable object or list that nothing set (not the request, the world
        // description or the executor) is null, not the model's to write, when it is
        // a reference to another record (nothing named a record it could point at) or
        // optional (a fresh payment's `next_action`, a checkout session's dozens of
        // optional settings): null is what the contract allows for it, and writing
        // them out was most of the model's output. A required one (an issue's `user`)
        // stays the model's when it holds free text; a faker object would tell a
        // client to act on it.
        // An optional object, or list of objects, that may not be null is left out
        // when the request did not send a member of that name: absent is what the
        // contract allows for it, and its schema was most of the prompt (a checkout
        // session's branding). One the request sent stays asked (a checkout session's
        // line items, sent as a plain array while the record holds a list object the
        // executor leaves to fill): the model sees the request and carries the sent
        // items over, and leaving it out would drop what the client sent. A world `set`
        // gives a left-out member a client reads.
        let required = consistency::required_members(bundle, schema);
        let hints = echoes(call, &[sent, body], declared.iter().map(|(name, _)| *name));
        let persona = self
            .config
            .persona
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        let mut asked: Vec<(&str, Value)> = Vec::new();
        let mut pruned: Vec<(&str, Value)> = Vec::new();
        let mut enums: Vec<(&str, Value)> = Vec::new();
        let mut left_out = Vec::new();
        let mut referenced: Vec<&str> = Vec::new();
        for (name, schema) in &declared {
            let name = *name;
            // On a read, so is another record that may be null and is optional (an
            // issue's `assignee`): nothing names one. A required one (an issue's
            // `user`) is filled as any other member is.
            let optional = !required.iter().any(|r| r == name);
            // On a read, a required reference that may be null points at a record: an
            // id drawn after (nothing names the record, so it is not the model's).
            if read && !optional && admits_null(bundle, schema) && reference(bundle, schema) {
                referenced.push(name);
                continue;
            }
            if nulled_by_fill(bundle, &required, name, schema)
                || (read && optional && admits_null(bundle, schema) && own_identity(bundle, schema))
            {
                filled.members.insert(name.to_string(), Value::Null);
                continue;
            }
            if optional
                && !was_sent(name)
                && structured(bundle, schema)
                && holds_objects(bundle, schema)
            {
                left_out.push(name);
                continue;
            }
            if was_sent(name) && structured(bundle, schema) {
                asked.push((name, schema.clone()));
                continue;
            }
            // A list of objects the request sent nothing for holds none yet; on a read,
            // one the persona names (a movie's `genres`) is the model's.
            let listed = empty_list_fits(bundle, schema);
            if listed && read && persona_names(&persona, leaf_of(name)) {
                asked.push((name, schema.clone()));
                continue;
            }
            if listed {
                filled
                    .members
                    .insert(name.to_string(), Value::Array(Vec::new()));
                continue;
            }
            // Text the request sent under another spelling of the name (`Body` for
            // `body`) is the faker's echo.
            let echoed = hints
                .echoes
                .get(mb_mcm::leaf_member(name))
                .is_some_and(|value| echo_fits(bundle, schema, value));
            // Free text the request and the call's context (the path, the query, who
            // the caller is) do not give is the model's.
            if free_text_in(bundle, name, schema, &resolved, read, &persona) && !echoed {
                // An object is asked for its free text alone; the faker writes the rest.
                match free_text_schema(bundle, name, schema, &resolved, read, &persona) {
                    Some(only_text) => {
                        pruned.push((name, only_text.clone()));
                        asked.push((name, only_text));
                    }
                    None => asked.push((name, schema.clone())),
                }
                continue;
            }
            if echoed {
                continue;
            }
            // What nothing set of a fresh record: a nullable scalar is null, a
            // boolean false (not a coin's toss of `deleted` or `archived`), and an
            // enum what the persona says of it (`enum_choice`); a state the caller
            // found no start for is the model's.
            // A read's record lived before it: its nullable scalars are the faker's, but a
            // moment that may not have come yet (`closed_at` of an open issue).
            let null = fresh_null(bundle, schema);
            if null && (!read || moment(bundle, name, schema)) {
                filled.members.insert(name.to_string(), Value::Null);
            } else if !read && boolean(bundle, schema) {
                filled.members.insert(name.to_string(), Value::Bool(false));
            } else {
                let choice = match states.iter().any(|s| s == name) {
                    true => enum_fallback(bundle, schema).map(|_| EnumChoice::Ask),
                    false => enum_choice(bundle, name, schema, &persona),
                };
                match choice {
                    Some(EnumChoice::Value(value)) => {
                        filled.members.insert(name.to_string(), value);
                    }
                    Some(EnumChoice::Ask) => {
                        asked.push((name, schema.clone()));
                        enums.push((name, schema.clone()));
                    }
                    // A read's scalar the persona names (`vote_average`) is the model's.
                    None if read && persona_names(&persona, leaf_of(name)) => {
                        asked.push((name, schema.clone()));
                    }
                    None => {}
                }
            }
        }
        if !asked.is_empty() {
            let asked: Vec<&(&str, Value)> = asked.iter().collect();
            self.fill_with_llm(bundle, (op, call, read), known, &asked, &mut filled)
                .await;
        }
        // An enum the model wrote no value for is its `default`, else, for a state
        // nothing gave a start, the value that reads as one ([`initial_state`]), else
        // its first value.
        for (name, schema) in &enums {
            let fallback = match states.iter().any(|s| s == name) {
                true => state_fallback(bundle, schema, (op.input.body.as_ref(), sent)),
                false => enum_fallback(bundle, schema),
            };
            if !filled.members.contains_key(*name)
                && let Some(value) = fallback
            {
                filled.members.insert((*name).to_string(), value);
            }
        }
        let [path, query, body] = seed::call_parts(call);
        let mut draws = seed::Draws::new(
            seed::request_seed(call).or(self.faker_seed),
            &[&bundle.source_digest, &op.id, "fill"],
            &[&path, &query, &body],
        );
        for (name, member) in &declared {
            // What the model wrote of an object's free text (and nothing it was not
            // asked), the rest the faker's.
            if let Some((_, only_text)) = pruned.iter().find(|(p, _)| p == name)
                && let Some(Value::Object(text)) = filled.members.get(*name)
            {
                let mut text = text.clone();
                keep_asked(&mut text, only_text);
                // A read's links and moments the answer's repair wrote as words.
                if read {
                    let mut written = Value::Object(text);
                    self.settle_drawn(bundle, member, &mut written, (&mut draws, true), 0);
                    text = match written {
                        Value::Object(text) => text,
                        _ => Map::new(),
                    };
                }
                let member = timestamp_string(bundle, name, member);
                // The rest is drawn as an object (a nullable one's faker draw may be
                // `null`); a draw that is still no object stands whole, as the model's
                // free text alone lacks the rest.
                let mut drawn = self.fake_member(bundle, name, &member, &hints, &mut draws);
                if !drawn.is_object() {
                    let shape = object_shape(bundle, &member);
                    drawn = self.fake_member(bundle, name, &shape, &hints, &mut draws);
                }
                mint_nested_ids(bundle, &member, &mut drawn, &mut draws.rng, 0);
                if read {
                    self.settle_drawn(bundle, &member, &mut drawn, (&mut draws, false), 0);
                }
                let value = match drawn {
                    Value::Object(whole) => {
                        lay_under(&mut text, whole, only_text, read);
                        Value::Object(text)
                    }
                    other => other,
                };
                let value = self.with_context(bundle, name, &member, value, &context);
                filled.members.insert((*name).to_string(), value);
                continue;
            }
            if left_out.contains(name) || filled.members.contains_key(*name) {
                continue;
            }
            if referenced.contains(name) {
                if let Some(branch) = reference_id_branch(bundle, member) {
                    // In the form it declares, else in the shape its examples show.
                    let id = match branch.get("pattern").or_else(|| branch.get("format")) {
                        Some(_) => self.fake_member(bundle, name, &branch, &hints, &mut draws),
                        None => Value::String(drawn_id(bundle, &branch, &mut draws.rng)),
                    };
                    filled.members.insert((*name).to_string(), id);
                }
                continue;
            }
            // On a read, a required member the model left out is filled as any other
            // (the faker's, the call's context laid over it), never `null`: the record
            // lived, and a required record (an issue's `user`) it holds.
            let given = member;
            let lived;
            let member = if read && required.iter().any(|r| r == name) {
                lived = non_null_shape(bundle, given);
                &lived
            } else {
                given
            };
            // The model wrote no valid value: an object or list that may be null is
            // null, not a faker object a client would act on (a payment's next step).
            if admits_null(bundle, member) && structured(bundle, member) {
                filled.members.insert((*name).to_string(), Value::Null);
                continue;
            }
            // An optional object or list of objects the request sent and the model did
            // not carry over is absent, like one left out: faker items would stand for
            // what the client sent.
            if !required.iter().any(|r| r == name)
                && structured(bundle, member)
                && holds_objects(bundle, member)
            {
                continue;
            }
            let member = timestamp_string(bundle, name, member);
            let mut value = self.fake_member(bundle, name, &member, &hints, &mut draws);
            // An id the model was asked for and left out is minted, never a word.
            let echoed = hints.echoes.contains_key(mb_mcm::leaf_member(name));
            if value.is_string()
                && !echoed
                && one_id_name(leaf_of(name))
                && plain_string(bundle, &member)
            {
                value = Value::String(drawn_id(bundle, &member, &mut draws.rng));
            }
            mint_nested_ids(bundle, &member, &mut value, &mut draws.rng, 0);
            // On a read, the faker's links and moments are settled, at the top too (a
            // create's are as they were: its links are built after, from the call).
            if read {
                self.settle_drawn(bundle, &member, &mut value, (&mut draws, false), 0);
                self.settle_scalar(bundle, (name, &member), &mut value, (&mut draws, false));
            }
            let value = self.with_context(bundle, name, given, value, &context);
            if !value.is_null() {
                filled.members.insert((*name).to_string(), value);
            }
        }
        filled
    }

    /// The model's values for the `asked` members, into `filled`; nothing when the
    /// call fails or there is no provider (the faker fills them after).
    async fn fill_with_llm(
        &self,
        bundle: &Bundle,
        (op, call, read): (&Operation, &OperationCall, bool),
        known: &Map<String, Value>,
        asked: &[&(&str, Value)],
        filled: &mut Filled,
    ) {
        let properties: Map<String, Value> = asked
            .iter()
            .map(|(name, schema)| ((*name).to_string(), schema.clone()))
            .collect();
        let names: Vec<&str> = asked.iter().map(|(name, _)| *name).collect();
        let restricted = json!({"type": "object", "properties": properties, "required": names});
        // A read's answer stands without a member the model left out: the faker writes
        // it, as it writes what the model was not asked.
        let checked = match read {
            true => json!({"type": "object", "properties": restricted["properties"]}),
            false => restricted.clone(),
        };
        if let (Ok(provider), Ok(validator)) = (
            self.live_provider(),
            self.schema_validator(bundle, &checked),
        ) {
            filled.called = true;
            let prompt_schema = compact::response_prompt_schema(
                bundle,
                &restricted,
                &compact::expanded_members(call),
            );
            let messages = prompt::fill_messages(
                bundle,
                (op, read),
                &prompt_schema,
                call,
                known,
                self.config.persona.as_deref(),
            );
            let format = ResponseFormat::JsonSchema {
                name: format_name(&op.id),
                schema: prompt_schema,
            };
            let checks = Checks {
                echoes: Echoes::of([call]),
                seed: self.repair_seed(bundle, &op.id, [call]),
                ..Checks::default()
            };
            match self
                .generate_with_llm(
                    provider.as_ref(),
                    &validator,
                    messages,
                    &format,
                    &checks,
                    &mut filled.usage,
                )
                .await
            {
                Ok(answer) => {
                    let mut wrote = false;
                    if let Value::Object(mut answered) = answer.value {
                        for name in &names {
                            if let Some(value) = answered.remove(*name) {
                                filled.members.insert((*name).to_string(), value);
                                wrote = true;
                            }
                        }
                    }
                    // A read's answer of none of them gave nothing.
                    filled.fell_back = read && !wrote;
                }
                Err(reason) if crate::provider_down(&reason) => {}
                Err(reason) => {
                    tracing::warn!(operation = %op.id, %reason, "fill fell back to the faker");
                    filled.fell_back = true;
                }
            }
        }
    }
}

/// Whether `schema` (a member's, through one `$ref`) admits `null`: a `null`
/// type, `nullable: true`, or a `null` branch of an `anyOf`/`oneOf`.
fn admits_null(bundle: &Bundle, schema: &Value) -> bool {
    fn direct(schema: &Value) -> bool {
        let null_type = match schema.get("type") {
            Some(Value::String(t)) => t == "null",
            Some(Value::Array(ts)) => ts.iter().any(|t| t == "null"),
            _ => false,
        };
        null_type
            || schema.get("nullable") == Some(&Value::Bool(true))
            || ["anyOf", "oneOf"].iter().any(|k| {
                schema
                    .get(*k)
                    .and_then(Value::as_array)
                    .is_some_and(|bs| bs.iter().any(direct))
            })
    }
    direct(schema) || direct(bundle.resolve(schema))
}

/// Whether `schema` (a member's) holds an object, an array, or a reference to
/// another record (a union with an object branch, such as an id-or-object member):
/// anything but a plain scalar, `null` branches aside.
fn structured(bundle: &Bundle, schema: &Value) -> bool {
    fn walk(bundle: &Bundle, schema: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let schema = bundle.resolve(schema);
        let typed = |t: &str| t == "object" || t == "array";
        let by_type = match schema.get("type") {
            Some(Value::String(t)) => typed(t),
            Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).any(typed),
            _ => false,
        };
        by_type
            || schema.get("properties").is_some()
            || schema.get("items").is_some()
            || ["anyOf", "oneOf", "allOf"].iter().any(|k| {
                schema
                    .get(*k)
                    .and_then(Value::as_array)
                    .is_some_and(|bs| bs.iter().any(|b| walk(bundle, b, depth + 1)))
            })
    }
    walk(bundle, schema, 0)
}

/// Whether `schema` (a member's) holds an object or a list of objects (through
/// `$ref`s and unions), not only scalars or lists of them.
fn holds_objects(bundle: &Bundle, schema: &Value) -> bool {
    fn walk(bundle: &Bundle, schema: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let schema = bundle.resolve(schema);
        let has_type = |t: &str| match schema.get("type") {
            Some(Value::String(s)) => s == t,
            Some(Value::Array(ts)) => ts.iter().any(|x| x == t),
            _ => false,
        };
        if has_type("object") || schema.get("properties").is_some() {
            return true;
        }
        if let Some(items) = schema.get("items")
            && walk(bundle, items, depth + 1)
        {
            return true;
        }
        ["anyOf", "oneOf", "allOf"].iter().any(|k| {
            schema
                .get(*k)
                .and_then(Value::as_array)
                .is_some_and(|bs| bs.iter().any(|b| walk(bundle, b, depth + 1)))
        })
    }
    walk(bundle, schema, 0)
}

/// Whether `schema` (a member's) names another record by id or holds it whole:
/// a union of a plain string and an object branch, `null` branches aside.
fn reference(bundle: &Bundle, schema: &Value) -> bool {
    fn walk(bundle: &Bundle, schema: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let schema = bundle.resolve(schema);
        ["anyOf", "oneOf"].iter().any(|k| {
            let Some(branches) = schema.get(*k).and_then(Value::as_array) else {
                return false;
            };
            let string = |b: &Value| {
                let b = bundle.resolve(b);
                b.get("type").and_then(Value::as_str) == Some("string")
                    && b.get("enum").is_none()
                    && b.get("const").is_none()
            };
            (branches.iter().any(string) && branches.iter().any(|b| structured(bundle, b)))
                || branches.iter().any(|b| walk(bundle, b, depth + 1))
        })
    }
    walk(bundle, schema, 0)
}

/// How deep [`free_text`] looks into a member's objects and lists.
const FREE_TEXT_DEPTH: usize = 8;

/// Whether member `name` of schema `schema` holds free text, the one kind of value
/// worth a model call to fill: a string with no `format`, `pattern`, `enum` or `const`
/// whose name does not say it is an identifier (`id`, `*_id`, `*Id`), a link (`url`,
/// `*_uri`, `href`) or a moment (`created`, `*_at`); or an object, list or union
/// holding one at any depth (a list's items go by the list's name, an object's members
/// by their own). Ids, enums, numbers, booleans and formatted, patterned or timestamp
/// strings are not: the faker writes them as well as a model would.
#[must_use]
pub fn free_text(bundle: &Bundle, name: &str, schema: &Value) -> bool {
    free_text_in(bundle, name, schema, &|_| false, false, "")
}

/// What decides which members are asked of the model: the paths the call's context
/// gives, whether the record is a read's, and the persona (lower case).
type Asking<'a> = (&'a dyn Fn(&str) -> bool, bool, &'a str);

/// [`free_text`] of member `path` (dotted below the record's top), but a string at a
/// path `resolved` says the call's context gives (inside an object; a list's items are
/// never resolved). On a `read` ([`Engine::fill_read`]) a link, a boolean and a date the
/// record lived through count too ([`asked_scalar`]).
fn free_text_in(
    bundle: &Bundle,
    path: &str,
    schema: &Value,
    resolved: &dyn Fn(&str) -> bool,
    read: bool,
    persona: &str,
) -> bool {
    fn walk(
        bundle: &Bundle,
        name: &str,
        schema: &Value,
        depth: usize,
        (resolved, read, persona): Asking<'_>,
    ) -> bool {
        if depth > FREE_TEXT_DEPTH {
            return false;
        }
        // On a read, another record below the top (a pull request's `base.repo`) is
        // the faker's and the context's, not the model's to write out again.
        if read && name.contains('.') && own_identity(bundle, schema) {
            return false;
        }
        let Some(s) = bundle.resolve(schema).as_object() else {
            return false;
        };
        if s.contains_key("const") || s.contains_key("enum") {
            return false;
        }
        let never = |_: &str| false;
        // Cheapest first, each part only while none said yes.
        (asked_scalar(s, leaf_of(name), read, persona) && !resolved(name))
            || s.get("items")
                .is_some_and(|items| walk(bundle, name, items, depth + 1, (&never, read, persona)))
            || s.get("properties")
                .and_then(Value::as_object)
                .is_some_and(|ms| {
                    ms.iter().any(|(member, schema)| {
                        walk(
                            bundle,
                            &format!("{name}.{member}"),
                            schema,
                            depth + 1,
                            (resolved, read, persona),
                        )
                    })
                })
            || ["anyOf", "oneOf", "allOf"].iter().any(|k| {
                s.get(*k).and_then(Value::as_array).is_some_and(|bs| {
                    bs.iter()
                        .any(|b| walk(bundle, name, b, depth + 1, (resolved, read, persona)))
                })
            })
    }
    walk(bundle, path, schema, 0, (resolved, read, persona))
}

/// Whether scalar schema `s` of member `leaf` is the model's to write: free text (a
/// string of no `format` or `pattern` whose name says no identifier, link or moment),
/// an id of no declared form the persona names (`node_id values use GitHub's
/// prefixes`: the model writes it in the persona's shape), and on a `read` a link too
/// (named as one, or of a URL `format`), a boolean and a date the record lived through
/// ([`lived_date`]).
fn asked_scalar(s: &Map<String, Value>, leaf: &str, read: bool, persona: &str) -> bool {
    if string_typed(s) {
        let formless = !s.contains_key("format") && !s.contains_key("pattern");
        let url_format = s
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|f| URL_FORMATS.contains(&f));
        let link = !s.contains_key("pattern") && (link_named(leaf) || url_format);
        // A compound id name (`node_id`, `nodeId`): a persona speaking of "ids" names
        // no bare `id`, which every nested record holds.
        let compound = !["id", "uuid", "guid"].contains(&leaf.to_ascii_lowercase().as_str());
        let named_id = formless && compound && one_id_name(leaf) && persona_names(persona, leaf);
        return (formless && !structured_name(leaf))
            || named_id
            || (read && link)
            || (read && lived_date(s, leaf));
    }
    let boolean = match s.get("type") {
        Some(Value::String(t)) => t == "boolean",
        Some(Value::Array(ts)) => ts.iter().any(|t| t == "boolean"),
        _ => false,
    };
    read && boolean
}

/// Whether string schema `s` of member `leaf` holds a date the record lived through,
/// which only the model knows of a record that already existed (a film's release, a
/// series' first and last air dates): a string of no `pattern` in the `date` or
/// `date-time` format, or named as a date (`date`, `*_date`, `*-date`, `*Date`), but a moment the
/// server stamps on its own record ([`stamp_named`]), which the faker writes as well.
fn lived_date(s: &Map<String, Value>, leaf: &str) -> bool {
    let formatted = matches!(
        s.get("format").and_then(Value::as_str),
        Some("date" | "date-time")
    );
    let lower = leaf.to_ascii_lowercase();
    let named = lower == "date"
        || lower.ends_with("_date")
        || lower.ends_with("-date")
        || (leaf.len() > 4 && leaf.ends_with("Date"));
    !s.contains_key("pattern") && (formatted || named) && !stamp_named(leaf)
}

/// Whether a member's name says it is a moment the server stamps on its own record
/// rather than one of the world's: `created`, `updated`, `modified`, `deleted` (and the
/// names opening with them: `created_date`, `updatedTime`, or with `last` or `date`
/// before them: `last_updated`, `dateCreated`), `timestamp`, `*timestamp`, `*_at` and
/// `*At` (`closed_at`, `mergedAt`).
fn stamp_named(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let bare = lower
        .strip_prefix("last")
        .or_else(|| lower.strip_prefix("date"))
        .map_or(lower.as_str(), |rest| rest.trim_start_matches(['_', '-']));
    ["created", "updated", "modified", "deleted"]
        .iter()
        .any(|word| bare.starts_with(word))
        || lower.ends_with("timestamp")
        || lower.ends_with("_at")
        || lower.ends_with("-at")
        || (name.len() > 2 && name.ends_with("At"))
}

/// The string formats that hold a URL.
const URL_FORMATS: [&str; 6] = [
    "uri",
    "url",
    "uri-reference",
    "iri",
    "iri-reference",
    "uri-template",
];

/// The last segment of a dotted member path.
fn leaf_of(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

/// Whether schema `s` declares the `string` type (alone or beside others).
fn string_typed(s: &Map<String, Value>) -> bool {
    match s.get("type") {
        Some(Value::String(t)) => t == "string",
        Some(Value::Array(ts)) => ts.iter().any(|t| t == "string"),
        _ => false,
    }
}

/// Whether a string member's name says what it holds without free text: an
/// identifier, a link or a moment.
fn structured_name(name: &str) -> bool {
    id_like(name) || link_named(name) || crate::faker::timestamp_field(name)
}

/// Whether a member's name says it holds a link: `url`, `uri`, `href`, `*_url`,
/// `*-uri`, `*Url`, `*Href`.
fn link_named(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let camel = |suffixes: &[&str]| {
        suffixes
            .iter()
            .any(|suffix| name.len() > suffix.len() && name.ends_with(suffix))
    };
    ["url", "uri", "href"].iter().any(|word| {
        lower == *word
            || lower.ends_with(&format!("_{word}"))
            || lower.ends_with(&format!("-{word}"))
    }) || camel(&["Url", "URL", "Uri", "URI", "Href"])
}

/// Gives each id member below the top of `value`, a faker draw of `schema` (an id
/// [`one_id_name`] names, whose schema is a plain string: no format, pattern, enum or
/// const), an id drawn from `rng` in place of the faker's word ([`drawn_id`]: in the
/// shape its examples show, else 20 letters and digits), in objects and list items
/// alike.
fn mint_nested_ids(
    bundle: &Bundle,
    schema: &Value,
    value: &mut Value,
    rng: &mut rand::rngs::StdRng,
    depth: usize,
) {
    if depth > FREE_TEXT_DEPTH {
        return;
    }
    match value {
        Value::Object(members) => {
            for (key, inner) in members.iter_mut() {
                let Some(member) = consistency::property_schema(bundle, schema, key) else {
                    continue;
                };
                if inner.is_string() && one_id_name(key) && plain_string(bundle, &member) {
                    *inner = Value::String(drawn_id(bundle, &member, rng));
                } else {
                    mint_nested_ids(bundle, &member, inner, rng, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            if let Some(item) = items_schema(bundle, schema) {
                for inner in items {
                    mint_nested_ids(bundle, &item, inner, rng, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// An id for a member of schema `schema` (a plain string), drawn from `rng` in the
/// shape its first text example shows: the example's prefix up to its last `_` or `-`
/// where that is letters (`R_kgDO`... keeps `R_`), then as many characters of the
/// classes (digits, lower and upper case letters) its rest holds
/// (`MDEwOlJlcG9zaXRvcnkxMjk2MjY5`: 28 letters and digits); else 20 letters and digits.
fn drawn_id(bundle: &Bundle, schema: &Value, rng: &mut rand::rngs::StdRng) -> String {
    use rand::RngExt;
    const DIGITS: &[u8] = b"0123456789";
    const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let example = text_examples(bundle, schema).into_iter().find(|e| {
        e.len() >= 8
            && e.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-=+/".contains(c))
    });
    let (prefix, rest) = match &example {
        Some(example) => {
            let cut = example.rfind(['_', '-']).map_or(0, |at| at + 1);
            let (prefix, rest) = example.split_at(cut);
            match prefix
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '-')
            {
                true => (prefix.to_string(), rest.to_string()),
                false => (String::new(), example.clone()),
            }
        }
        None => (String::new(), String::new()),
    };
    let rest: Vec<u8> = rest.bytes().filter(u8::is_ascii_alphanumeric).collect();
    let mut alphabet: Vec<u8> = Vec::new();
    for class in [DIGITS, LOWER, UPPER] {
        if rest.iter().any(|b| class.contains(b)) {
            alphabet.extend_from_slice(class);
        }
    }
    let len = match rest.len() {
        0..8 => 20,
        n => n,
    };
    if alphabet.len() < DIGITS.len() + LOWER.len() || rest.len() < 8 {
        alphabet = [DIGITS, LOWER, UPPER].concat();
    }
    let drawn: String = (0..len)
        .filter_map(|_| alphabet.get(rng.random_range(0..alphabet.len())))
        .map(|&b| char::from(b))
        .collect();
    format!("{prefix}{drawn}")
}

/// The text `example` and `examples` of `schema` (through `$ref`s and a nullable
/// union's branch).
fn text_examples(bundle: &Bundle, schema: &Value) -> Vec<String> {
    let s = bundle.resolve(schema);
    let mut parts = vec![s];
    for key in ["anyOf", "oneOf"] {
        parts.extend(
            s.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|b| bundle.resolve(b)),
        );
    }
    parts
        .into_iter()
        .flat_map(|p| {
            p.get("example").into_iter().chain(
                p.get("examples")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            )
        })
        .filter_map(|e| e.as_str().map(str::to_owned))
        .collect()
}

impl Engine {
    /// Settles what the faker drew below the top of `value` (a draw of `schema`), each
    /// scalar as [`Engine::settle_scalar`] settles it; with `only_wrong`, what the model
    /// wrote, where it holds no link or moment at all (a faker word the answer's repair
    /// put in for a member it left out).
    fn settle_drawn(
        &self,
        bundle: &Bundle,
        schema: &Value,
        value: &mut Value,
        (draws, only_wrong): (&mut seed::Draws, bool),
        depth: usize,
    ) {
        if depth > FREE_TEXT_DEPTH {
            return;
        }
        match value {
            Value::Object(members) => {
                for (key, inner) in members.iter_mut() {
                    let Some(member) = consistency::property_schema(bundle, schema, key) else {
                        continue;
                    };
                    match inner {
                        Value::Object(_) | Value::Array(_) => {
                            self.settle_drawn(
                                bundle,
                                &member,
                                inner,
                                (&mut *draws, only_wrong),
                                depth + 1,
                            );
                        }
                        _ => self.settle_scalar(
                            bundle,
                            (key, &member),
                            inner,
                            (&mut *draws, only_wrong),
                        ),
                    }
                }
            }
            Value::Array(items) => {
                if let Some(item) = items_schema(bundle, schema) {
                    for inner in items {
                        self.settle_drawn(
                            bundle,
                            &item,
                            inner,
                            (&mut *draws, only_wrong),
                            depth + 1,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    /// Settles `value`, the faker's draw of member `key` (of schema `member`): a moment
    /// ([`moment`]) that may be null is null, as on a fresh record, and any other is a
    /// timestamp (a `*date` or `date` one a date), never a word; a link (named as one, or
    /// of a URL format) that may be null is null, else the contract's example of it,
    /// else a URL: what the faker writes there is a word or a placeholder.
    fn settle_scalar(
        &self,
        bundle: &Bundle,
        (key, member): (&str, &Value),
        value: &mut Value,
        (draws, only_wrong): (&mut seed::Draws, bool),
    ) {
        let Value::String(text) = value else {
            return;
        };
        let decided = whole_of(bundle, member).iter().any(|p| {
            ["enum", "const", "pattern"]
                .iter()
                .any(|k| p.get(*k).is_some())
        });
        if decided {
            return;
        }
        // A link standing (an `https://` URL, a path, a `spotify:track:` URI) is kept,
        // but one on a placeholder host.
        let placeholder = ["example.com", "example.org", "example.net", ".invalid"]
            .iter()
            .any(|host| text.contains(host));
        let linked = (text.contains(':') || text.starts_with('/')) && !placeholder;
        if only_wrong && (dated(text) || linked) {
            return;
        }
        let draw = |format: &str, draws: &mut seed::Draws| {
            self.fake_member(
                bundle,
                key,
                &json!({"type": "string", "format": format}),
                &FakerHints::default(),
                draws,
            )
        };
        let dated_format = matches!(format_of(bundle, member), Some("date" | "date-time"));
        if moment(bundle, key, member) && (dated_format || format_of(bundle, member).is_none()) {
            if admits_null(bundle, member) {
                *value = Value::Null;
            } else if !dated(text) {
                let date = key.to_ascii_lowercase().ends_with("date")
                    || format_of(bundle, member) == Some("date");
                let drawn = draw(if date { "date" } else { "date-time" }, draws);
                if drawn.is_string() {
                    *value = drawn;
                }
            }
        } else if (link_named(leaf_of(key)) || url_formatted(bundle, member)) && !linked {
            if admits_null(bundle, member) {
                *value = Value::Null;
            } else if let Some(example) = text_examples(bundle, member).into_iter().next() {
                *value = Value::String(example);
            } else {
                let drawn = draw("uri", draws);
                if drawn.is_string() {
                    *value = drawn;
                }
            }
        }
    }
}

/// `schema` and the branches of its union, through `$ref`s.
fn whole_of<'a>(bundle: &'a Bundle, schema: &'a Value) -> Vec<&'a Value> {
    let s = bundle.resolve(schema);
    let mut parts = vec![s];
    for key in ["anyOf", "oneOf", "allOf"] {
        parts.extend(
            s.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|b| bundle.resolve(b)),
        );
    }
    parts
}

/// Whether `text` opens as a date (`2026-01-02`).
fn dated(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 10
        && b.iter().take(4).all(u8::is_ascii_digit)
        && b.get(4) == Some(&b'-')
        && b.get(7) == Some(&b'-')
}

/// The `format` of `schema` (through `$ref`s and a union's branches).
fn format_of<'a>(bundle: &'a Bundle, schema: &'a Value) -> Option<&'a str> {
    let s = bundle.resolve(schema);
    s.get("format").and_then(Value::as_str).or_else(|| {
        ["anyOf", "oneOf"]
            .iter()
            .filter_map(|k| s.get(*k).and_then(Value::as_array))
            .flatten()
            .find_map(|b| bundle.resolve(b).get("format").and_then(Value::as_str))
    })
}

/// Whether `schema` is a string in a URL format.
fn url_formatted(bundle: &Bundle, schema: &Value) -> bool {
    format_of(bundle, schema).is_some_and(|f| URL_FORMATS.contains(&f))
}

/// The item schema of list `schema` (through `$ref`s and a nullable `anyOf`/`oneOf`).
fn items_schema(bundle: &Bundle, schema: &Value) -> Option<Value> {
    let s = bundle.resolve(schema);
    if let Some(items) = s.get("items") {
        return Some(items.clone());
    }
    ["anyOf", "oneOf"]
        .iter()
        .filter_map(|k| s.get(*k).and_then(Value::as_array))
        .flatten()
        .find_map(|branch| bundle.resolve(branch).get("items").cloned())
}

/// Whether `schema` (through `$ref`s and a nullable `anyOf`/`oneOf`) is a string of no
/// declared form: no `format`, `pattern`, `enum` or `const`.
fn plain_string(bundle: &Bundle, schema: &Value) -> bool {
    let s = bundle.resolve(schema);
    let branches: Vec<&Value> = ["anyOf", "oneOf"]
        .iter()
        .filter_map(|k| s.get(*k).and_then(Value::as_array))
        .flatten()
        .map(|b| bundle.resolve(b))
        .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"))
        .collect();
    let s = match branches.as_slice() {
        [] => s,
        [only] => *only,
        _ => return false,
    };
    s.as_object().is_some_and(|o| {
        string_typed(o)
            && !["format", "pattern", "enum", "const"]
                .iter()
                .any(|k| o.contains_key(*k))
    })
}

/// Whether member `name` names one identifier: `id`, `uuid`, `guid`, `*_id`, `*-id`, or
/// a camel-case `*Id` / `*ID` (`nodeId`, `parentID`; not `PAID`).
fn one_id_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["id", "uuid", "guid"].contains(&lower.as_str())
        || ["_id", "-id", "_uuid", "_guid"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || ["Id", "ID", "Uuid", "UUID"].iter().any(|suffix| {
            name.strip_suffix(suffix)
                .and_then(|rest| rest.chars().next_back())
                .is_some_and(char::is_lowercase)
        })
}

/// Whether member `name` names an identifier (`id`, `*_id`, `*Id`, `uuid`).
fn id_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["id", "ids", "uuid", "guid"].contains(&lower.as_str())
        || ["_id", "-id", "_ids", "-ids", "_uuid", "_guid"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || ["Id", "ID", "Ids", "IDs", "Uuid", "UUID"]
            .iter()
            .any(|suffix| name.len() > suffix.len() && name.ends_with(suffix))
}

/// `member` (member `name`'s schema) when it is a plain string the name says holds a
/// moment, with the `date` (a `*date` name) or `date-time` format the faker then draws
/// it in, not a word; any other member as it is.
fn timestamp_string<'a>(bundle: &Bundle, name: &str, member: &'a Value) -> Cow<'a, Value> {
    let leaf = mb_mcm::leaf_member(name);
    let resolved = bundle.resolve(member);
    let plain = resolved.as_object().is_some_and(|s| {
        string_typed(s)
            && ![
                "format", "pattern", "enum", "const", "anyOf", "oneOf", "allOf",
            ]
            .iter()
            .any(|k| s.contains_key(*k))
            // Room for an RFC 3339 date-time (`2026-01-01T00:00:00Z`).
            && s.get("maxLength")
                .and_then(Value::as_u64)
                .is_none_or(|max| max >= 20)
    });
    if !plain || !crate::faker::timestamp_field(leaf) {
        return Cow::Borrowed(member);
    }
    let mut out = resolved.clone();
    if let Value::Object(s) = &mut out {
        let format = if leaf.to_ascii_lowercase().ends_with("date") {
            "date"
        } else {
            "date-time"
        };
        s.insert("format".into(), Value::String(format.into()));
    }
    Cow::Owned(out)
}

/// The request's scalar path and query values, then those of `more` (what it sent,
/// its body), each under the name of the member of `names` it
/// names, letter case and `_`/`-` separators aside (`To` for `to`, `callerName` for
/// `caller_name`), for the faker to echo where it fits.
fn echoes<'a>(
    call: &OperationCall,
    more: &[Option<&Map<String, Value>>],
    names: impl Iterator<Item = &'a str>,
) -> FakerHints {
    let mut sources = vec![Some(&call.path_params), Some(&call.query)];
    sources.extend_from_slice(more);
    let mut echoes = Map::new();
    for name in names {
        let leaf = mb_mcm::leaf_member(name);
        if let Some(value) = by_name(&sources, leaf) {
            echoes.insert(leaf.to_string(), value.clone());
        }
    }
    FakerHints {
        echoes,
        ..FakerHints::default()
    }
}

/// `name` with letter case and `_`/`-` separators aside (`caller_name`, `callerName`).
fn plain(name: &str) -> String {
    name.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The first scalar of `sources` under a member named `name` ([`plain`]ly).
fn by_name<'v>(sources: &[Option<&'v Map<String, Value>>], name: &str) -> Option<&'v Value> {
    let wanted = plain(name);
    sources.iter().flatten().find_map(|source| {
        source.iter().find_map(|(k, v)| {
            (plain(k) == wanted
                && matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_)))
            .then_some(v)
        })
    })
}

/// Whether request value `value` fits string member schema `schema` as the faker
/// echoes it: a string within its length bounds.
fn echo_fits(bundle: &Bundle, schema: &Value, value: &Value) -> bool {
    let (Some(s), Value::String(text)) = (bundle.resolve(schema).as_object(), value) else {
        return false;
    };
    let n = text.chars().count() as u64;
    let bound = |k: &str| s.get(k).and_then(Value::as_u64);
    string_typed(s)
        && !s.contains_key("enum")
        && !s.contains_key("const")
        && bound("minLength").is_none_or(|m| n >= m)
        && bound("maxLength").is_none_or(|m| n <= m)
}

/// Whether `schema` (a member's) is a list of objects an empty list satisfies (no
/// `minItems` above zero).
fn empty_list_fits(bundle: &Bundle, schema: &Value) -> bool {
    let Some(s) = bundle.resolve(schema).as_object() else {
        return false;
    };
    let list = match s.get("type") {
        Some(Value::String(t)) => t == "array",
        Some(Value::Array(ts)) => ts.iter().any(|t| t == "array"),
        _ => false,
    };
    list && s.get("minItems").and_then(Value::as_u64).unwrap_or(0) == 0
        && s.get("items")
            .is_some_and(|items| holds_objects(bundle, items))
}

/// `schema` (an object member's, through `$ref`s, a one-shape `allOf` and a union
/// with `null`) with only the members holding free text ([`free_text`]), each pruned
/// the same way, and only those of its `required`; `null` stays allowed where it
/// was. `None` when `schema` is no plain object (a list, a union of several shapes):
/// it is asked whole.
fn free_text_schema(
    bundle: &Bundle,
    path: &str,
    schema: &Value,
    resolved: &dyn Fn(&str) -> bool,
    read: bool,
    persona: &str,
) -> Option<Value> {
    fn prune(
        bundle: &Bundle,
        path: &str,
        schema: &Value,
        depth: usize,
        (resolved, read, persona): Asking<'_>,
    ) -> Option<Value> {
        if depth > FREE_TEXT_DEPTH {
            return None;
        }
        let s = bundle.resolve(schema).as_object()?;
        let nullable = s.get("nullable") == Some(&Value::Bool(true))
            || matches!(s.get("type"), Some(Value::Array(ts)) if ts.iter().any(|t| t == "null"));
        let null_branch =
            |b: &Value| bundle.resolve(b).get("type").and_then(Value::as_str) == Some("null");
        for key in ["anyOf", "oneOf", "allOf"] {
            if let Some(branches) = s.get(key).and_then(Value::as_array) {
                let shapes: Vec<&Value> = branches.iter().filter(|b| !null_branch(b)).collect();
                let [only] = shapes.as_slice() else {
                    return None;
                };
                if s.contains_key("properties") {
                    return None;
                }
                let inner = prune(bundle, path, only, depth + 1, (resolved, read, persona))?;
                return Some(match nullable || shapes.len() < branches.len() {
                    true => json!({"anyOf": [inner, {"type": "null"}]}),
                    false => inner,
                });
            }
        }
        let members = s.get("properties")?.as_object()?;
        let kept: Map<String, Value> = members
            .iter()
            .filter(|(name, member)| {
                free_text_in(
                    bundle,
                    &format!("{path}.{name}"),
                    member,
                    resolved,
                    read,
                    persona,
                )
            })
            .map(|(name, member)| {
                let below = format!("{path}.{name}");
                let member = prune(bundle, &below, member, depth + 1, (resolved, read, persona))
                    .unwrap_or_else(|| member.clone());
                (name.clone(), member)
            })
            .collect();
        let required: Vec<Value> = s
            .get("required")
            .and_then(Value::as_array)
            .map(|r| {
                r.iter()
                    .filter(|n| n.as_str().is_some_and(|n| kept.contains_key(n)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let object = json!({"type": "object", "properties": kept, "required": required});
        Some(match nullable {
            true => json!({"anyOf": [object, {"type": "null"}]}),
            false => object,
        })
    }
    prune(bundle, path, schema, 0, (resolved, read, persona))
}

/// The members of `schema` when it is an object [`free_text_schema`] pruned (alone or
/// in a union with `null`); `None` for a member it kept whole.
fn pruned_members(schema: &Value) -> Option<&Map<String, Value>> {
    let s = schema.as_object()?;
    if let Some(branches) = s.get("anyOf").and_then(Value::as_array) {
        let [object, null] = branches.as_slice() else {
            return None;
        };
        if null.get("type").and_then(Value::as_str) != Some("null") {
            return None;
        }
        return pruned_members(object);
    }
    if s.contains_key("oneOf") || s.contains_key("allOf") {
        return None;
    }
    s.get("properties")?.as_object()
}

/// Drops from `text` (the model's answer for a pruned object) every member `only_text`
/// (its pruned schema) did not ask for, at every depth it pruned: what the model was
/// not asked is the faker's.
fn keep_asked(text: &mut Map<String, Value>, only_text: &Value) {
    let Some(members) = pruned_members(only_text) else {
        return;
    };
    text.retain(|name, _| members.contains_key(name));
    for (name, value) in text.iter_mut() {
        if let (Value::Object(inner), Some(schema)) = (value, members.get(name)) {
            keep_asked(inner, schema);
        }
    }
}

/// Lays `whole` (the faker's draw of a pruned object) under `over` (the model's free
/// text of it, its schema `only_text`): each member `over` lacks is set, and a member
/// pruned in turn takes what it lacks the same way. A member kept whole (a union of
/// several shapes) is the model's as written, never mixed with another draw. On a
/// `read`, a member the model was asked for and left out (an optional one: it was
/// required of it otherwise) stays out, never a faker word or placeholder link.
fn lay_under(
    over: &mut Map<String, Value>,
    whole: Map<String, Value>,
    only_text: &Value,
    read: bool,
) {
    let members = pruned_members(only_text);
    for (name, value) in whole {
        match (over.get_mut(&name), value) {
            (None, _) if read && members.is_some_and(|m| m.contains_key(&name)) => {}
            (None, value) => {
                over.insert(name, value);
            }
            (Some(Value::Object(held)), Value::Object(below)) => {
                if let Some(schema) = members.and_then(|m| m.get(&name))
                    && pruned_members(schema).is_some()
                {
                    lay_under(held, below, schema, read);
                }
            }
            _ => {}
        }
    }
}

/// Whether `schema` (a member's) is a scalar that admits `null`: what a fresh record
/// holds where nothing set it.
fn fresh_null(bundle: &Bundle, schema: &Value) -> bool {
    admits_null(bundle, schema) && !structured(bundle, schema)
}

/// Whether `schema` (a member's, through one `$ref`) is a boolean.
fn boolean(bundle: &Bundle, schema: &Value) -> bool {
    bundle.resolve(schema).get("type").and_then(Value::as_str) == Some("boolean")
}

/// How [`Engine::fill`] settles an enum member nothing set.
enum EnumChoice {
    /// This value.
    Value(Value),
    /// The model's to pick: the persona speaks of it but names no one value.
    Ask,
}

/// The shortest enum value looked for in the persona: shorter ones (`a`, `on`) are
/// words of any text.
const MIN_NAMED_VALUE: usize = 3;

/// How enum member `name` (`schema`, through one `$ref`) is settled, `persona` (lower
/// case) being the mock's persona: the one value it names (`direction "outbound-api"`),
/// the model's pick when it names several or the member itself but none, else the
/// schema's `default`, else its first value. `None` for a member with no `enum`.
fn enum_choice(bundle: &Bundle, name: &str, schema: &Value, persona: &str) -> Option<EnumChoice> {
    let s = bundle.resolve(schema);
    let values: Vec<&Value> = s
        .get("enum")?
        .as_array()?
        .iter()
        .filter(|v| !v.is_null())
        .collect();
    values.first()?;
    let named: Vec<&&Value> = values
        .iter()
        .filter(|v| {
            v.as_str().is_some_and(|text| {
                text.chars().count() >= MIN_NAMED_VALUE && spoken_of(persona, text)
            })
        })
        .collect();
    if let [only] = named.as_slice() {
        return Some(EnumChoice::Value((**only).clone()));
    }
    if named.len() > 1 || spoken_of(persona, leaf_of(name)) {
        return Some(EnumChoice::Ask);
    }
    enum_fallback(bundle, schema).map(EnumChoice::Value)
}

/// An enum member's (`schema`'s, through one `$ref`) value when nothing says which:
/// its `default` where that is one of its values, else its first value (`null`
/// aside).
fn enum_fallback(bundle: &Bundle, schema: &Value) -> Option<Value> {
    let s = bundle.resolve(schema);
    let values: Vec<&Value> = s
        .get("enum")?
        .as_array()?
        .iter()
        .filter(|v| !v.is_null())
        .collect();
    s.get("default")
        .filter(|d| values.contains(d))
        .or_else(|| values.first().copied())
        .cloned()
}

/// Enum values that read as the state a record starts in, compared with case, `_`,
/// `-` and spaces ignored; [`INITIAL_PREFIXES`] begin one.
const INITIAL_STATES: [&str; 8] = [
    "open", "opened", "active", "pending", "new", "draft", "queued", "created",
];

/// Prefixes of a start state's value (`requires_payment_method`).
const INITIAL_PREFIXES: [&str; 1] = ["requires"];

/// The start of a state member (`schema`, through one `$ref`) nothing gave one, when no
/// model wrote it: its `default` where that is one of its values, else its first value
/// that reads as a start ([`initial_state`]), else its first value. When that first
/// start is one of several values that each require something (`requires_*`), it is the
/// one whose rest names a member of the create's request (`request`, its body schema,
/// at its top or one object below) that `sent` holds no value for (absent, `null` or
/// `false`), a missing value before a missing flag (`requires_payment_method` when
/// neither a payment method nor `confirm` was sent, `requires_confirmation` once the
/// payment method was), else the first.
fn state_fallback(
    bundle: &Bundle,
    schema: &Value,
    (request, sent): (Option<&Value>, Option<&Map<String, Value>>),
) -> Option<Value> {
    let s = bundle.resolve(schema);
    let default = s.get("default");
    let values: Vec<&Value> = s
        .get("enum")?
        .as_array()?
        .iter()
        .filter(|v| !v.is_null())
        .collect();
    let requiring: Vec<&Value> = values
        .iter()
        .copied()
        .filter(|v| {
            v.as_str()
                .map(squeeze)
                .is_some_and(|t| t.starts_with(INITIAL_PREFIXES[0]))
        })
        .collect();
    // The request's members, at the body's top and one level into each object it
    // declares (a GraphQL `input`, a resource-named wrapper), with their schemas.
    let mut members: Vec<(String, Value)> = Vec::new();
    if let Some(request) = request {
        for name in consistency::declared_members(bundle, request).unwrap_or_default() {
            let Some(member) = consistency::property_schema(bundle, request, &name) else {
                continue;
            };
            for inner in consistency::declared_members(bundle, &member).unwrap_or_default() {
                if let Some(below) = consistency::property_schema(bundle, &member, &inner) {
                    members.push((inner, below));
                }
            }
            members.push((name, member));
        }
    }
    // A member is sent when the request holds a value for it: not `null`, not `false`.
    let was_sent = |name: &str| {
        sent.and_then(|sent| sent.get(name))
            .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
    };
    let unsent = |v: &&Value| -> Option<bool> {
        let rest = squeeze(v.as_str()?);
        let rest = rest.strip_prefix(INITIAL_PREFIXES[0])?;
        // The longest member the rest begins with (`payment_method` over `payment`).
        let (name, member) = members
            .iter()
            .filter(|(name, _)| {
                let name = squeeze(name);
                name.len() >= MIN_REQUIRED_NAME && rest.starts_with(&name)
            })
            .max_by_key(|(name, _)| name.len())?;
        if was_sent(name) {
            return None;
        }
        let flag = bundle.resolve(member).get("type").and_then(Value::as_str) == Some("boolean");
        Some(!flag)
    };
    let first_start = values.iter().copied().find(|v| initial_state(v));
    let required_start =
        match requiring.len() > 1 && first_start.is_some_and(|f| requiring.contains(&f)) {
            true => requiring
                .iter()
                .filter_map(|v| Some((*v, unsent(v)?)))
                // A missing value before a missing flag, in enum order otherwise.
                .min_by_key(|(_, value)| !*value)
                .map(|(v, _)| v),
            false => None,
        };
    default
        .filter(|d| values.contains(d))
        .or(required_start)
        .or(first_start)
        .or_else(|| values.first().copied())
        .cloned()
}

/// The shortest request member a `requires_*` value is read as naming.
const MIN_REQUIRED_NAME: usize = 4;

/// `text` lower-cased with only its ASCII letters and digits.
fn squeeze(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Whether enum value `value` reads as the state a record starts in (see
/// [`INITIAL_STATES`]).
fn initial_state(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let squeezed = squeeze(text);
    INITIAL_STATES.contains(&squeezed.as_str())
        || INITIAL_PREFIXES.iter().any(|p| squeezed.starts_with(p))
}

/// Whether `persona` (lower case) names member `member`: speaks of it as written, or
/// with its `_`s and camel-case humps as spaces, in the singular or the plural
/// (`node_id values`, `node ids`).
#[must_use]
pub fn persona_names(persona: &str, member: &str) -> bool {
    !persona.is_empty() && (spoken_of(persona, member) || spoken_of(persona, &format!("{member}s")))
}

/// Whether `persona` (lower case) speaks of `word` (a member's name or an enum value):
/// as written, or with its `_`s and camel-case humps as spaces (`past_due` as "past
/// due", `billingCycle` as "billing cycle").
fn spoken_of(persona: &str, word: &str) -> bool {
    let mut spaced = String::with_capacity(word.len() + 4);
    for (i, c) in word.chars().enumerate() {
        if c == '_' {
            spaced.push(' ');
        } else if c.is_uppercase() && i > 0 {
            spaced.push(' ');
            spaced.extend(c.to_lowercase());
        } else {
            spaced.extend(c.to_lowercase());
        }
    }
    names(persona, &word.to_lowercase()) || names(persona, &spaced)
}

/// Whether `text` holds `word` as a whole token: not inside a longer word (letters,
/// digits, `_` and `-` around it end no token).
fn names(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let joins = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(joins) && !after.is_some_and(joins)
    })
}

/// What the call says beyond the request's top level: the request (what it sent, its
/// body), its path and query parameters, and the objects of the record that stand for
/// the caller.
struct Context<'a> {
    call: &'a OperationCall,
    sent: Option<&'a Map<String, Value>>,
    body: Option<&'a Map<String, Value>>,
    /// Each object of the record (by its dotted path) whose schema is that of a
    /// caller's answer ([`CallerAnswer`]), with that answer's members.
    callers: Vec<(String, &'a Map<String, Value>)>,
}

/// The scalar `root` holds at dotted `path`.
fn scalar_at<'v>(root: Option<&'v Map<String, Value>>, path: &str) -> Option<&'v Value> {
    let mut segments = path.split('.');
    let mut value = root?.get(segments.next()?)?;
    for segment in segments {
        value = value.as_object()?.get(segment)?;
    }
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)).then_some(value)
}

/// The objects among `declared` (members of a record, at any depth below them through
/// objects, not lists) whose schema has the shape of one of `callers`' answers
/// ([`object_shape`]), each with that answer's members.
fn caller_objects<'a>(
    bundle: &Bundle,
    declared: &[(&str, Value)],
    callers: &'a [CallerAnswer],
) -> Vec<(String, &'a Map<String, Value>)> {
    fn walk<'a>(
        bundle: &Bundle,
        path: &str,
        schema: &Value,
        callers: &[(Value, &'a CallerAnswer)],
        depth: usize,
        out: &mut Vec<(String, &'a Map<String, Value>)>,
    ) {
        if depth > FREE_TEXT_DEPTH {
            return;
        }
        let shape = object_shape(bundle, schema);
        let Some(members) = shape.get("properties").and_then(Value::as_object) else {
            return;
        };
        if let Some((_, caller)) = callers.iter().find(|(s, _)| *s == shape) {
            out.push((path.to_string(), &caller.members));
        }
        for (name, member) in members {
            walk(
                bundle,
                &format!("{path}.{name}"),
                member,
                callers,
                depth + 1,
                out,
            );
        }
    }
    let mut out = Vec::new();
    if callers.is_empty() {
        return out;
    }
    let shapes: Vec<(Value, &CallerAnswer)> = callers
        .iter()
        .map(|c| (object_shape(bundle, &c.schema), c))
        .collect();
    for (name, schema) in declared {
        walk(bundle, name, schema, &shapes, 0, &mut out);
    }
    out
}

impl<'a> Context<'a> {
    /// The scalar the call gives for member `path` below the record's top (dotted, at
    /// least one level down): the request's at that very path; else, inside an object
    /// that stands for the caller, the caller's member of the same name ([`plain`]ly);
    /// else, for a member right below a top-level one whose name is no identifier's, a
    /// path or query parameter of its name (`repository.owner` of `{owner}`). `None`
    /// at the top, which the echoes cover.
    fn nested(&self, path: &str) -> Option<&'a Value> {
        let (parent, leaf) = path.rsplit_once('.')?;
        scalar_at(self.sent, path)
            .or_else(|| scalar_at(self.body, path))
            .or_else(|| {
                let (_, caller) = self.callers.iter().find(|(p, _)| p == parent)?;
                by_name(&[Some(caller)], leaf)
            })
            .or_else(|| {
                (!parent.contains('.') && !id_like(leaf)).then(|| {
                    by_name(
                        &[Some(&self.call.path_params), Some(&self.call.query)],
                        leaf,
                    )
                })?
            })
    }
}

impl Engine {
    /// `value`, member `name`'s (of schema `member`), with each scalar inside its
    /// objects that the call's context gives ([`Context::nested`]) set to it, where it
    /// is of the same JSON type and the member still validates with it: all of them
    /// when it does, else each that does on its own.
    fn with_context(
        &self,
        bundle: &Bundle,
        name: &str,
        member: &Value,
        value: Value,
        context: &Context<'_>,
    ) -> Value {
        fn given<'a>(
            held: &Value,
            path: &str,
            context: &Context<'a>,
            out: &mut Vec<(String, &'a Value)>,
        ) {
            match held {
                Value::Object(map) => {
                    for (key, inner) in map {
                        given(inner, &format!("{path}.{key}"), context, out);
                    }
                }
                Value::String(_) | Value::Number(_) | Value::Bool(_) => {
                    if let Some(given) = context.nested(path)
                        && std::mem::discriminant(given) == std::mem::discriminant(held)
                        && given != held
                    {
                        out.push((path.to_string(), given));
                    }
                }
                _ => {}
            }
        }
        fn set(value: &mut Value, path: &str, to: &Value) {
            let mut at = value;
            for segment in path.split('.').skip(1) {
                let Some(next) = at.get_mut(segment) else {
                    return;
                };
                at = next;
            }
            *at = to.clone();
        }
        if !value.is_object() {
            return value;
        }
        let mut changes = Vec::new();
        given(&value, name, context, &mut changes);
        if changes.is_empty() {
            return value;
        }
        let Ok(validator) = self.schema_validator(bundle, member) else {
            return value;
        };
        let mut all = value.clone();
        for (path, to) in &changes {
            set(&mut all, path, to);
        }
        if validator.is_valid(&all) {
            return all;
        }
        let mut kept = value;
        for (path, to) in &changes {
            let mut tried = kept.clone();
            set(&mut tried, path, to);
            if validator.is_valid(&tried) {
                kept = tried;
            }
        }
        kept
    }
}

/// Whether member `name` (`schema`, through `$ref`s and a union's branches) holds a
/// moment: named as one (`closed_at`), or a string in the `date` or `date-time` format.
fn moment(bundle: &Bundle, name: &str, schema: &Value) -> bool {
    if crate::faker::timestamp_field(mb_mcm::leaf_member(name)) {
        return true;
    }
    let s = bundle.resolve(schema);
    let dated = |part: &Value| {
        matches!(
            bundle.resolve(part).get("format").and_then(Value::as_str),
            Some("date" | "date-time")
        )
    };
    dated(s)
        || ["anyOf", "oneOf"].iter().any(|k| {
            s.get(*k)
                .and_then(Value::as_array)
                .is_some_and(|bs| bs.iter().any(dated))
        })
}

/// Whether `schema` (a member's, [`object_shape`]) is another record: an object that
/// requires an `id` or `uri` of its own.
fn own_identity(bundle: &Bundle, schema: &Value) -> bool {
    let shape = object_shape(bundle, schema);
    shape.get("properties").is_some()
        && shape
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|r| r.iter().any(|n| n == "id" || n == "uri"))
}

/// `schema` (a member's) without the `null` it admits: its one shape beside `null`
/// ([`object_shape`]), or a union of its shapes when it has several (`null` left out),
/// with `null` taken out of a list of types and no `nullable`. A schema admitting
/// nothing but `null` is as it is.
fn non_null_shape(bundle: &Bundle, schema: &Value) -> Value {
    let mut shape = object_shape(bundle, schema);
    if let Value::Object(s) = &mut shape {
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = s.get_mut(key) {
                let shapes: Vec<Value> = branches
                    .iter()
                    .filter(|b| {
                        bundle.resolve(b).get("type").and_then(Value::as_str) != Some("null")
                    })
                    .cloned()
                    .collect();
                if !shapes.is_empty() {
                    *branches = shapes;
                }
            }
        }
        if let Some(Value::Array(types)) = s.get("type") {
            let others: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
            match others.as_slice() {
                [] => return shape,
                [only] => {
                    s.insert("type".to_owned(), only.clone());
                }
                _ => {
                    s.insert("type".to_owned(), Value::Array(others));
                }
            }
        }
        if s.get("type").and_then(Value::as_str) != Some("null") {
            s.remove("nullable");
        }
    }
    shape
}

/// The id branch of reference `schema` (a member's): its plain string branch, through
/// `$ref`s and nested unions (an expandable reference beside `null`), as [`reference`]
/// finds it.
fn reference_id_branch(bundle: &Bundle, schema: &Value) -> Option<Value> {
    fn walk(bundle: &Bundle, schema: &Value, depth: usize) -> Option<Value> {
        if depth > 8 {
            return None;
        }
        let s = bundle.resolve(schema);
        let branches: Vec<&Value> = ["anyOf", "oneOf"]
            .iter()
            .filter_map(|k| s.get(*k).and_then(Value::as_array))
            .flatten()
            .map(|b| bundle.resolve(b))
            .collect();
        branches
            .iter()
            .find(|b| {
                b.get("type").and_then(Value::as_str) == Some("string")
                    && b.get("enum").is_none()
                    && b.get("const").is_none()
            })
            .map(|b| (*b).clone())
            .or_else(|| branches.iter().find_map(|b| walk(bundle, b, depth + 1)))
    }
    walk(bundle, schema, 0)
}

/// The one object shape of `schema` (a member's): through `$ref`s and a union or
/// `allOf` with a single shape beside `null`, so the faker draws the object, never the
/// `null` the member also allows; `schema` itself when it has no single shape.
fn object_shape(bundle: &Bundle, schema: &Value) -> Value {
    let mut at = bundle.resolve(schema);
    for _ in 0..FREE_TEXT_DEPTH {
        let Some(s) = at.as_object() else { break };
        if s.contains_key("properties") {
            break;
        }
        let shapes: Vec<&Value> = ["anyOf", "oneOf", "allOf"]
            .iter()
            .filter_map(|k| s.get(*k).and_then(Value::as_array))
            .flatten()
            .filter(|b| bundle.resolve(b).get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        let [only] = shapes.as_slice() else { break };
        at = bundle.resolve(only);
    }
    at.clone()
}

#[cfg(test)]
mod tests {
    use super::stamp_named;

    #[test]
    fn the_servers_own_stamps_are_told_from_the_worlds_dates() {
        for stamp in [
            "created_at",
            "updatedAt",
            "created",
            "created_date",
            "last_modified",
            "lastModified",
            "last_updated",
            "lastUpdated",
            "date_created",
            "dateCreated",
            "date_modified",
            "timestamp",
        ] {
            assert!(stamp_named(stamp), "{stamp}");
        }
        for date in [
            "release_date",
            "first_air_date",
            "last_air_date",
            "birthday",
            "date",
            "dateOfBirth",
        ] {
            assert!(!stamp_named(date), "{date}");
        }
    }
}
