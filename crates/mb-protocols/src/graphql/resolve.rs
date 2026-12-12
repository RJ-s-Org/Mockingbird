//! Field resolvers: root fields call the engine through the shared
//! [`call`](crate::call) pipeline; nested fields project from their
//! parent's generated JSON.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_graphql::dynamic::{FieldValue, ResolverContext};
use async_graphql::parser::types::{BaseType, Type};
use async_graphql::{Error, ErrorExtensions, Name};
use axum::http::{HeaderMap, StatusCode};
use mb_engine::{EngineError, OperationCall, Source};
use mb_ext::{Rejection, Tenancy};
use mb_mcm::OperationKind;
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tracing::Instrument;
use tracing::field::Empty;

use super::error_code;
use crate::MockRuntime;
use crate::call::{
    self, DEFAULT_SESSION, PlanError, PlanFailure, Presented, Report, credential_headers,
    forwarded_headers, recorded_headers,
};

/// How a named type's values are turned into field values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// Built-in or custom scalar: the JSON value as is.
    Scalar,
    /// An enum value, from a JSON string.
    Enum,
    /// An object: nested resolvers project from the JSON object.
    Object,
    /// An interface or union: an object tagged with its `__typename`.
    Abstract,
}

/// Every named type's [`Shape`]; built-in scalars are absent.
pub(crate) type Shapes = HashMap<String, Shape>;

/// One HTTP request being executed, shared by its root resolvers through
/// the request data; or one query or mutation root field sent over a
/// subscription WebSocket (see [`super::subscription::http_call`]).
pub(crate) struct HttpCall {
    /// The headers forwarded, recorded and reported.
    headers: HeaderMap,
    /// The headers the call is admitted and authenticated with, when they
    /// differ from `headers` (a WebSocket's `connection_init` credentials).
    auth_headers: Option<HeaderMap>,
    /// The raw query pairs (a WebSocket upgrade URL's), which may carry a
    /// key; empty over HTTP.
    query: Vec<(String, String)>,
    /// The data-plane key was already checked: once for the whole HTTP
    /// request, or once for the WebSocket connection in `api_key` mode.
    key_verified: bool,
    /// `POST` or `GET`.
    method: String,
    /// The request's variables, for the request record.
    variables: Value,
    /// The tenancy the whole request was admitted with, in `api_key` mode
    /// (admission runs before the key check); root fields are then not
    /// admitted again.
    admitted: Option<Tenancy>,
    /// Whether the root fields are recorded as one request (an HTTP
    /// request) rather than one each (WebSocket operations).
    one_record: bool,
    collected: Mutex<Collected>,
    /// The query's shared LLM call, set up by the first root resolver.
    pub(crate) batch: std::sync::OnceLock<Option<Arc<super::batch::Batch>>>,
    /// The `NOT_FOUND` of each lookup below a root field that answered `null` for a
    /// record the session does not hold, by its path (`user.repository`), reported by
    /// [`nested`] at that field.
    missing: Mutex<HashMap<String, Error>>,
}

/// What the root resolvers learned, read once execution is done.
#[derive(Default)]
pub(crate) struct Collected {
    /// Response key → `llm`, `patched`, `repaired` or `fallback`.
    pub sources: Map<String, Value>,
    /// The worst source over the generated root fields.
    pub worst: Option<Source>,
    /// Response key → why the faker answered that root field.
    pub fallback_reasons: Map<String, Value>,
    /// The largest injected latency among the root fields.
    pub delay: Option<Duration>,
    /// Over HTTP, each root field's report (by response key), recorded as
    /// one request once execution is done.
    pub reports: Vec<(String, Report)>,
}

impl HttpCall {
    pub(crate) fn new(
        headers: HeaderMap,
        method: String,
        variables: Value,
        admitted: Option<Tenancy>,
    ) -> Self {
        Self {
            headers,
            auth_headers: None,
            query: Vec::new(),
            key_verified: true,
            method,
            variables,
            admitted,
            one_record: true,
            collected: Mutex::new(Collected::default()),
            batch: std::sync::OnceLock::new(),
            missing: Mutex::new(HashMap::new()),
        }
    }

    /// A call over a WebSocket: admitted per root field (no whole-request
    /// admission), authenticated with `auth_headers` and `query` unless
    /// the connection's key was `key_verified`.
    pub(crate) fn websocket(
        headers: HeaderMap,
        auth_headers: HeaderMap,
        query: Vec<(String, String)>,
        key_verified: bool,
        variables: Value,
    ) -> Self {
        Self {
            auth_headers: Some(auth_headers),
            query,
            key_verified,
            one_record: false,
            ..Self::new(headers, "GET".into(), variables, None)
        }
    }

    fn lock(&self) -> MutexGuard<'_, Collected> {
        self.collected.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Takes what the root resolvers collected.
    pub(crate) fn collected(&self) -> Collected {
        std::mem::take(&mut *self.lock())
    }

    fn missing(&self) -> MutexGuard<'_, HashMap<String, Error>> {
        self.missing.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn add_delay(&self, delay: Option<Duration>) {
        if let Some(d) = delay {
            let mut c = self.lock();
            c.delay = Some(c.delay.map_or(d, |old| old.max(d)));
        }
    }

    fn add_source(&self, key: String, source: Source, fallback_reason: Option<&str>) {
        let mut c = self.lock();
        if let Some(reason) = fallback_reason {
            c.fallback_reasons.insert(key.clone(), json!(reason));
        }
        c.sources.insert(key, json!(source.as_str()));
        c.worst = Some(c.worst.map_or(source, |w| w.worst(source)));
    }
}

/// How a root field that will generate gets its answer.
enum Route<'a, 'b> {
    /// With the query's other root fields, in one LLM call.
    Join(&'b super::batch::Batch, Box<call::Pending<'a>>),
    /// Without generating: an unknown id, a stored resource, a cached answer.
    Answered(Box<mb_engine::GeneratedResponse>),
    /// A lookup of a record the session does not hold (see [`super::held_lists`]).
    Missing(Failure),
    /// On its own.
    Alone,
}

/// Whether root field `op` answers a record the session does not hold `null` without
/// an error: under `unknown_ids: null`, when the field is nullable (a non-null one
/// keeps its error: `null` there would null the whole `data`).
fn null_for_unknown(rt: &MockRuntime, op: &mb_mcm::Operation) -> bool {
    rt.unknown_ids == crate::UnknownIds::Null
        && op
            .success_output()
            .and_then(|o| o.schema.as_ref())
            .is_some_and(super::held_lists::nullable)
}

/// A root field failure: the HTTP status it stands for and the field error.
pub(crate) struct Failure {
    pub(crate) status: u16,
    pub(crate) error: Error,
}

impl Failure {
    pub(crate) fn new(status: u16, message: impl Into<String>) -> Self {
        let error = Error::new(message).extend_with(|_, e| {
            e.set("code", error_code(status));
            e.set("status", i32::from(status));
        });
        Self { status, error }
    }

    /// The field error for a failed [`call::plan`] of mock `mock`.
    pub(crate) fn plan(error: PlanError, mock: &str) -> Self {
        match error {
            PlanError::Rejected(r) | PlanError::RateLimited(r) => Self::rejected(r),
            PlanError::Unauthorized(u) => Self::new(401, u.detail),
            PlanError::BadOverride(detail) => Self::new(400, detail),
            PlanError::UnknownScenario(name) => {
                Self::new(400, format!("mock {mock} has no scenario {name:?}"))
            }
        }
    }

    /// The field error of an error injected by chaos: the declared
    /// `status` when the operation has one, else `UNAVAILABLE` (503).
    /// Carries `extensions.chaos = "error"`.
    pub(crate) fn chaos(status: Option<u16>) -> Self {
        let detail = crate::chaos::CHAOS_ERROR_DETAIL;
        let mut failure = match status {
            Some(status) => {
                let reason = canonical_reason(status).unwrap_or("Error");
                Self::new(status, format!("{reason} ({detail})"))
            }
            None => Self::unavailable(format!("Service Unavailable ({detail})")),
        };
        failure.error = failure.error.extend_with(|_, e| e.set("chaos", "error"));
        failure
    }

    /// An `UNAVAILABLE` field error (HTTP 503).
    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        let error = Error::new(message).extend_with(|_, e| {
            e.set("code", "UNAVAILABLE");
            e.set("status", 503);
        });
        Self { status: 503, error }
    }

    fn rejected(r: Rejection) -> Self {
        let mut failure = Self::new(r.status, r.detail);
        if let Some(after) = r.retry_after {
            let secs = after.as_secs() + u64::from(after.subsec_nanos() > 0);
            failure.error = failure.error.extend_with(|_, e| e.set("retryAfter", secs));
        }
        failure
    }
}

/// Resolves a root field of operation `op_id`: plans the call, generates
/// one response (unless a non-2xx status is forced or planning fails),
/// reports it and projects the result.
pub(crate) async fn root(
    rt: &MockRuntime,
    op_id: &str,
    ty: &Type,
    shapes: &Shapes,
    ctx: &ResolverContext<'_>,
) -> async_graphql::Result<Option<FieldValue<'static>>> {
    // Over a subscription WebSocket there is no HTTP request: the field
    // is its own call, which sleeps its own injected latency.
    let (http, websocket) = match ctx.data_opt::<Arc<HttpCall>>() {
        Some(http) => (Arc::clone(http), false),
        None => (Arc::new(super::subscription::http_call(ctx)?), true),
    };
    let key = ctx.ctx.item.node.response_key().node.to_string();
    let span = tracing::info_span!(
        "mock.request",
        mock = %rt.name,
        operation = %op_id,
        session = Empty,
        status = Empty,
        source = Empty,
    );
    let args: Map<String, Value> = span.in_scope(|| {
        tracing::info_span!("mb.decode").in_scope(|| {
            ctx.args
                .as_index_map()
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone().into_json().unwrap_or(Value::Null)))
                .collect()
        })
    });
    let selection = super::select::Selection::of(&ctx.ctx.field());
    // Over HTTP, a query's root fields share one LLM call.
    let batch = if websocket {
        None
    } else {
        http.batch
            .get_or_init(|| super::batch::Batch::for_query(ctx.ctx))
            .clone()
    };
    let result = generate(rt, op_id, &http, key, args, &selection, batch.as_deref())
        .instrument(span.clone())
        .await;
    if websocket && let Some(delay) = http.collected().delay {
        tokio::time::sleep(delay).await;
    }
    // Over a WebSocket no nested resolver finds this call: its lookups' errors are
    // reported here, at their paths.
    if websocket {
        for (path, error) in http.missing().drain() {
            let mut error = error.into_server_error(ctx.ctx.item.pos);
            error.path = path
                .split('.')
                .map(|s| match s.parse::<usize>() {
                    Ok(i) => async_graphql::PathSegment::Index(i),
                    Err(_) => async_graphql::PathSegment::Field(s.to_string()),
                })
                .collect();
            ctx.ctx.add_error(error);
        }
    }
    match result {
        Ok(body) => Ok(span
            .in_scope(|| tracing::info_span!("mb.encode").in_scope(|| project(body, ty, shapes)))),
        // A nullable field answers null and reports the error at its path;
        // the dynamic executor would otherwise drop the field from `data`
        // and the error's path.
        Err(error) if ty.nullable => {
            let error = error.into_server_error(ctx.ctx.item.pos);
            ctx.ctx.add_error(ctx.ctx.set_error_path(error));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn generate(
    rt: &MockRuntime,
    op_id: &str,
    http: &HttpCall,
    key: String,
    args: Map<String, Value>,
    selection: &super::select::Selection,
    batch: Option<&super::batch::Batch>,
) -> Result<Value, Error> {
    let mut batch = batch;
    let result = generate_in(rt, op_id, http, key, args, selection, &mut batch).await;
    // A root field that did not join the batch must not hold it up.
    if let Some(batch) = batch {
        batch.withdraw();
    }
    result
}

/// [`generate`]; takes `batch` (leaving `None`) when it joins it.
async fn generate_in(
    rt: &MockRuntime,
    op_id: &str,
    http: &HttpCall,
    key: String,
    args: Map<String, Value>,
    selection: &super::select::Selection,
    batch: &mut Option<&super::batch::Batch>,
) -> Result<Value, Error> {
    let started = Instant::now();
    let Some(op) = rt.operation(op_id) else {
        return Err(Failure::new(500, format!("unknown operation {op_id}")).error);
    };
    // A create generates its record's lookup keys too, so that what a
    // later query finds it by (an issue's `number`) is stored.
    let widened;
    let selection = match (op.kind, op.success_output().and_then(|o| o.schema.as_ref())) {
        (OperationKind::Command(mb_mcm::Effect::Create), Some(schema)) => {
            widened = super::select::with_lookup_keys(selection, schema, &rt.bundle.defs, |ty| {
                Some(
                    rt.narrowed()
                        .lookup_keys(&rt.bundle, ty)?
                        .iter()
                        .cloned()
                        .collect(),
                )
            });
            &widened
        }
        // A read by a lookup argument (`user(login:)`) generates the key and that
        // member, so the record is stored and found by it again.
        (OperationKind::Query, Some(schema)) => {
            let props = super::nested::def_of(&rt.bundle, schema)
                .and_then(|d| d.get("properties"))
                .and_then(Value::as_object);
            let declared = |name: &str| props.is_some_and(|p| p.contains_key(name));
            match op
                .identity
                .as_ref()
                .and_then(|i| Some((i.field.as_str(), i.input_field.as_deref()?)))
                .filter(|(_, input)| *input != "id" && declared(input))
            {
                Some((field, input)) => {
                    let names: Vec<&str> =
                        [field, input].into_iter().filter(|n| declared(n)).collect();
                    widened = super::select::with_members(selection, &names);
                    &widened
                }
                None => selection,
            }
        }
        _ => selection,
    };
    let mut report = Report {
        operation_id: Some(op_id.to_string()),
        session: DEFAULT_SESSION.into(),
        method: http.method.clone(),
        path: rt.protocols.graphql_path.clone(),
        status: 200,
        source: None,
        fallback_reason: None,
        usage: Default::default(),
        latency: Default::default(),
        tenancy: None,
        admission_ran: true,
        request: if rt.recorder.is_some() {
            json!({
                "variables": http.variables,
                "args": args,
                "headers": recorded_headers(rt, &http.headers),
            })
        } else {
            Value::Null
        },
        request_body_bytes: None,
        response: None,
    };
    let mut delay = None;

    // Over HTTP the data-plane key was checked once for the whole request
    // (after admitting it, in `api_key` mode).
    let presented = Presented {
        query: &http.query,
        key_verified: http.key_verified,
        admitted: http.admitted.as_ref(),
    };
    let auth_headers = http.auth_headers.as_ref().unwrap_or(&http.headers);
    let outcome = match call::plan(rt, op, auth_headers, presented).await {
        Err(PlanFailure {
            error,
            tenancy,
            session,
        }) => {
            report.tenancy = tenancy;
            if let Some(s) = session {
                report.session = s;
            }
            Err(Failure::plan(error, &rt.name))
        }
        Ok(mut plan) => {
            plan.renames = selection.aliased();
            report.tenancy = Some(plan.tenancy.clone());
            report.session = plan.session.session.clone();
            delay = plan.delay;
            match plan.forced_status.filter(|s| !(200..300).contains(s)) {
                _ if plan.chaos.inject_error => Err(Failure::chaos(plan.forced_status)),
                Some(status) => Err(Failure::new(status, forced_message(status))),
                None => {
                    let call = OperationCall {
                        operation_id: op.id.clone(),
                        headers: forwarded_headers(rt, &http.headers),
                        credentials: credential_headers(rt, &http.headers),
                        body: Some(Value::Object(args)),
                        ..Default::default()
                    };
                    // Only the selected fields are generated, mutations
                    // included: a whole return type (GitHub's `Issue`) is
                    // tens of thousands of prompt tokens and an answer no
                    // model finishes. What the answer holds is stored below.
                    let narrowed =
                        op.success_output()
                            .and_then(|o| o.schema.as_ref())
                            .map(|schema| {
                                rt.narrowed()
                                    .narrow(&op.id, schema, &rt.bundle.defs, selection)
                            });
                    let was_narrowed = narrowed.is_some();
                    // The engine overlays a read's stored target by field
                    // name, which an aliased selection must re-key (unless
                    // a scenario's `set`, applied after it, wins).
                    let rekeys_target = was_narrowed
                        && op.kind == OperationKind::Query
                        && plan.scenario.is_none()
                        && selection.aliased();
                    let mut stored = None;
                    let engine_failure = |e: EngineError| match e {
                        EngineError::UndeclaredStatus(code) => Failure::new(
                            400,
                            format!("operation {} declares no response for status {code}", op.id),
                        ),
                        e => Failure::new(500, e.to_string()),
                    };
                    // A root field of a batch reads its state, cache and
                    // stored resource like any call; only what is left to
                    // generate joins the shared LLM call, and its answer
                    // is seeded and cached per field.
                    // A connection the session's records answer, or a lookup of one
                    // it does not hold, generates nothing.
                    let held =
                        super::held_lists::answer(rt, &plan, &call, selection, narrowed.as_deref())
                            .await;
                    let route = match (held, batch.take()) {
                        (Some(super::held_lists::Held::Served(mut answer)), b) => {
                            *batch = b;
                            call::seed_world_gaps(rt, op, &mut answer);
                            Route::Answered(answer)
                        }
                        (Some(super::held_lists::Held::Missing(failure)), b) => {
                            *batch = b;
                            Route::Missing(failure)
                        }
                        (None, Some(b)) => {
                            match call::prepare(rt, &plan, &call, narrowed.as_deref()).await {
                                call::Prepared::Answered(mut answer) => {
                                    // Not generating: give up the batch place.
                                    *batch = Some(b);
                                    call::seed_world_gaps(rt, op, &mut answer);
                                    Route::Answered(answer)
                                }
                                call::Prepared::Pending(pending) => Route::Join(b, pending),
                            }
                        }
                        (None, None) => Route::Alone,
                    };
                    if rekeys_target {
                        stored = match &route {
                            Route::Join(_, pending) => {
                                pending.target.as_ref().map(|t| t.data.clone())
                            }
                            _ => call::read_state(rt, &plan, &call).await.0.map(|t| t.data),
                        };
                    }
                    // The answer names no record the session holds (a lookup's
                    // NOT_FOUND, or a read state answers 404): `unknown_ids: null`
                    // answers a nullable field `null` instead.
                    let mut unknown = false;
                    let generated = match route {
                        Route::Join(b, pending) => {
                            let pending = *pending;
                            let part = super::batch::Part {
                                key: key.clone(),
                                op_id: op.id.clone(),
                                call: call.clone(),
                                schema: narrowed.clone(),
                                target: pending.target.clone(),
                                related: pending.related.clone(),
                                scenario: plan.scenario.map(|s| s.spec.clone()),
                                engine: plan.engine.clone(),
                            };
                            match b.join(rt, part).await {
                                Some(Ok(joined)) => Ok(call::complete(
                                    rt,
                                    &plan,
                                    &call,
                                    pending,
                                    joined,
                                    narrowed.as_deref(),
                                )
                                .await),
                                Some(Err(reason)) => Err(Failure::new(500, reason)),
                                None => call::generate_pending(
                                    rt,
                                    &plan,
                                    &call,
                                    pending,
                                    narrowed.as_deref(),
                                )
                                .await
                                .map_err(engine_failure),
                            }
                        }
                        Route::Answered(answer) => Ok(*answer),
                        Route::Missing(failure) => {
                            unknown = true;
                            Err(failure)
                        }
                        Route::Alone => {
                            call::generate_narrowed(rt, &plan, &call, narrowed.as_deref())
                                .await
                                .map_err(engine_failure)
                        }
                    };
                    let generated = match generated {
                        // A read of what the session deleted: no record, but an error.
                        Ok(gone) if gone.status == 404 && gone.source == Source::State => {
                            unknown = true;
                            let detail = gone
                                .body
                                .as_ref()
                                .and_then(|b| b.get("detail"))
                                .and_then(Value::as_str)
                                .map_or_else(|| forced_message(404), str::to_string);
                            Err(Failure::new(404, detail))
                        }
                        Ok(mut generated) => {
                            // A nested lookup answers the value it was asked for
                            // (`repository(name: "linux")` → `name: "linux"`).
                            if was_narrowed
                                && op.kind == OperationKind::Query
                                && (200..300).contains(&generated.status)
                                && generated.source != Source::State
                                && plan.scenario.is_none()
                                && let (Some(body), Some(schema)) = (
                                    generated.body.as_mut(),
                                    op.success_output().and_then(|o| o.schema.as_ref()),
                                )
                            {
                                super::select::echo_lookups(&rt.bundle, schema, selection, body);
                            }
                            if was_narrowed
                                && rt.consistency
                                && op.kind == OperationKind::Query
                                && (200..300).contains(&generated.status)
                                && generated.source != Source::State
                                && let Some(body) = generated.body.as_mut()
                            {
                                let args = match &call.body {
                                    Some(Value::Object(args)) => args.clone(),
                                    _ => Map::new(),
                                };
                                super::nested::from_state(
                                    rt,
                                    &plan.session,
                                    op,
                                    selection,
                                    args,
                                    body,
                                )
                                .await;
                            }
                            // A connection below a held record answers from its items.
                            if was_narrowed
                                && (200..300).contains(&generated.status)
                                && let Some(body) = generated.body.as_mut()
                            {
                                let drawn = generated.source != Source::State;
                                super::held_lists::below_held(
                                    rt,
                                    (&plan, &call),
                                    selection,
                                    (body, drawn),
                                )
                                .await;
                            }
                            // A lookup below it of a record the session does not hold
                            // answers null and NOT_FOUND there, as the root's does.
                            if was_narrowed
                                && (200..300).contains(&generated.status)
                                && let Some(body) = generated.body.as_mut()
                            {
                                let missing = super::held_lists::nested_missing(
                                    rt,
                                    (&plan, &call),
                                    selection,
                                    body,
                                )
                                .await;
                                let mut marks = http.missing();
                                for (path, failure) in missing {
                                    marks.insert(format!("{key}.{path}"), failure.error);
                                }
                            }
                            reconcile_money(rt, &plan, &call, &mut generated).await;
                            store_answer(rt, &plan, op, selection, &call, &generated).await;
                            write_by_id(rt, &plan, op, &call, &generated).await;
                            // After the writes, which note what their expressions did;
                            // the notes replace any seeded before.
                            call::seed_notes(&plan, &mut generated);
                            Ok(generated)
                        }
                        Err(e) => Err(e),
                    };
                    let answered = generated.map(|generated| {
                        call::record_effects(&mut report.request, &generated);
                        report.usage = generated.usage;
                        report.source = Some(generated.source);
                        report.fallback_reason = generated.fallback_reason;
                        let body = generated.body.unwrap_or(Value::Null);
                        // A narrowed answer is keyed by response key; a full
                        // one by field name.
                        if was_narrowed {
                            let mut body = body;
                            let identity = op.identity.as_ref().map(|i| i.field.as_str());
                            super::select::settle(&mut body, selection, stored.as_ref(), identity);
                            body
                        } else {
                            super::select::rekey(body, selection)
                        }
                    });
                    match answered {
                        Err(_) if unknown && null_for_unknown(rt, op) => {
                            report.source = Some(Source::State);
                            Ok(Value::Null)
                        }
                        answered => answered,
                    }
                }
            }
        }
    };

    let span = tracing::Span::current();
    let record_key = key.clone();
    match &outcome {
        Ok(body) => {
            if let Some(source) = report.source {
                span.record("source", source.as_str());
                http.add_source(key, source, report.fallback_reason.as_deref());
            }
            if rt.recorder.is_some() {
                report.response = Some(body.clone());
            }
        }
        Err(failure) => {
            report.status = failure.status;
            if rt.recorder.is_some() {
                let mut logged = json!({
                    "message": failure.error.message,
                    "extensions": failure.error.extensions,
                });
                super::type_error(&mut logged);
                report.response = Some(logged);
            }
        }
    }
    span.record("status", report.status);
    http.add_delay(delay);
    report.latency = started.elapsed() + delay.unwrap_or_default();
    if http.one_record {
        call::report_usage(rt, &http.headers, report.clone()).await;
        http.lock().reports.push((record_key, report));
    } else {
        call::report(rt, &http.headers, report).await;
    }
    outcome.map_err(|f| f.error)
}

/// A generated 2xx answer's money made to agree with state: the objects
/// its arguments name take their stored prices, and totals add up (see
/// [`super::ledger`]). Answers from state or the cache are left alone.
async fn reconcile_money(
    rt: &MockRuntime,
    plan: &call::CallPlan<'_>,
    call: &OperationCall,
    generated: &mut mb_engine::GeneratedResponse,
) {
    if !(200..300).contains(&generated.status)
        || matches!(generated.source, Source::State | Source::Cache)
    {
        return;
    }
    let Some(body) = generated.body.as_mut() else {
        return;
    };
    let stored = match &call.body {
        Some(Value::Object(args)) => call::referenced(rt, &plan.session, args).await,
        _ => Vec::new(),
    };
    super::ledger::reconcile(body, &stored);
}

/// Links the records of a create the executor answered (the objects of its
/// answer the session holds) to the records its id arguments name, as
/// [`store_answer`] links a generated answer's: `createIssue(input:
/// {repositoryId})` makes the issue the repository's. A record whose member
/// already names a record is left as it is; with no id argument nothing is
/// read.
async fn link_held(
    rt: &MockRuntime,
    plan: &call::CallPlan<'_>,
    op: &mb_mcm::Operation,
    selection: &super::select::Selection,
    args: &serde_json::Map<String, Value>,
    body: &Value,
) {
    let names_a_record = |(name, value): (&String, &Value)| {
        value.as_str().is_some_and(|v| !v.is_empty())
            && (name.ends_with("Id") || name.ends_with("_id"))
    };
    let nested = args.values().filter_map(Value::as_object).flatten();
    if !args.iter().chain(nested).any(names_a_record) {
        return;
    }
    let mut held = Vec::new();
    for object in super::state::objects(&rt.bundle, op, selection, body, args) {
        if let Some(record) =
            call::stored(rt, &plan.session, &object.resource_type, &object.id).await
        {
            held.push(record);
        }
    }
    let before: Vec<Value> = held.iter().map(|r| r.data.clone()).collect();
    super::nested::link_args(rt, &plan.session, &mut held, args).await;
    let linked: Vec<_> = held
        .into_iter()
        .zip(before)
        .filter(|(record, was)| record.data != *was)
        .map(|(record, _)| record)
        .collect();
    if !linked.is_empty() {
        call::store_resources(rt, &plan.session, linked, true).await;
    }
}

/// Stores the objects a generated 2xx answer holds (see [`super::state`]):
/// a mutation's always, a query's under consistency unless the faker stood
/// in for a failed LLM call. Answers from state or the cache are already
/// stored; a create answered from state is linked ([`link_held`]).
async fn store_answer(
    rt: &MockRuntime,
    plan: &call::CallPlan<'_>,
    op: &mb_mcm::Operation,
    selection: &super::select::Selection,
    call: &OperationCall,
    generated: &mb_engine::GeneratedResponse,
) {
    let Some(mode) = super::state::mode(op) else {
        return;
    };
    let seeding = mode == super::state::Store::Seed;
    if matches!(generated.source, Source::State) {
        // The executor stored its write; a create's new record is linked to
        // the records its id arguments name. An update or action wrote what it
        // meant to, a reference it cleared included.
        let creates = rt
            .described()
            .op(&op.id)
            .and_then(|d| d.kind)
            .or_else(|| mb_mcm::world::OpKind::of(op))
            == Some(mb_mcm::world::OpKind::Create);
        if creates
            && !seeding
            && (200..300).contains(&generated.status)
            && let (Some(body), Some(Value::Object(args))) = (&generated.body, &call.body)
        {
            link_held(rt, plan, op, selection, args, body).await;
        }
        return;
    }
    if !(200..300).contains(&generated.status)
        || matches!(generated.source, Source::State | Source::Cache)
        || (seeding && (!rt.consistency || call::transient_fallback(generated)))
    {
        return;
    }
    let (Some(body), Some(Value::Object(args))) = (&generated.body, &call.body) else {
        return;
    };
    let named;
    let body = if seeding {
        body
    } else {
        let mut copy = body.clone();
        super::nested::name_written(&rt.bundle, op, selection, args, &mut copy);
        named = copy;
        &named
    };
    // An answer no model wrote seeds no invented list items (see `held_lists`).
    let mut objects = if seeding {
        let placed = super::state::placed_objects(&rt.bundle, op, selection, body, args);
        super::held_lists::seedable(rt, &plan.session, generated, placed).await
    } else {
        // A held record the payload mentions keeps its held members, and an update's
        // own record changes only by its input (see `keep_held`).
        let update = rt
            .described()
            .op(&op.id)
            .and_then(|d| d.kind)
            .or_else(|| mb_mcm::world::OpKind::of(op))
            == Some(mb_mcm::world::OpKind::Update);
        let written = super::state::written_objects(&rt.bundle, op, selection, body, args, update);
        let mut objects = Vec::with_capacity(written.len());
        let mut mentions = Vec::new();
        for (mut record, role) in written {
            if super::state::keeps_held(role, update)
                && let Some(held) =
                    call::stored(rt, &plan.session, &record.resource_type, &record.id).await
            {
                super::state::keep_held(args, &mut record, role, &held);
                if role == super::state::Role::Mention {
                    mentions.push(record.clone());
                }
            }
            objects.push(record);
        }
        super::state::embed_mentions(&rt.bundle, &mut objects, &mentions);
        objects
    };
    if !seeding {
        super::nested::link_args(rt, &plan.session, &mut objects, args).await;
    }
    // A query's own object (the first found) keeps what it was read by
    // (`repository(owner:, name:)` → its `name`), so that a later read by
    // the same arguments finds it.
    let read_by = match objects.first_mut() {
        Some(root) if seeding && super::nested::answers_type(op, &root.resource_type) => {
            let members = super::state::read_args(&rt.bundle, op, args);
            if let Value::Object(data) = &mut root.data {
                for (name, value) in &members {
                    data.entry(name.clone()).or_insert_with(|| value.clone());
                }
            }
            (!members.is_empty()).then(|| (root.resource_type.clone(), root.id.clone(), members))
        }
        _ => None,
    };
    // What the answer's effects asked for stands over the answer, which is stored
    // after them (a cart line's new quantity).
    if !seeding {
        call::lay_effects(&mut objects, &generated.effects, &generated.effect_outcomes);
    }
    if !objects.is_empty() {
        call::store_resources(rt, &plan.session, objects, !seeding).await;
    }
    // The engine may have stored the object before (a seed is then left
    // alone): the members it lacks are added to what the session holds. A
    // deleted record is not held, so nothing brings it back.
    if let Some((t, id, members)) = read_by
        && let Some(held) = call::stored(rt, &plan.session, &t, &id).await
        && let Value::Object(data) = &held.data
        && members.keys().any(|k| !data.contains_key(k))
    {
        let mut data = data.clone();
        for (name, value) in members {
            data.entry(name).or_insert(value);
        }
        let held = mb_state::StoredResource {
            data: Value::Object(data),
            ..held
        };
        call::store_resources(rt, &plan.session, vec![held], true).await;
    }
}

/// The write a 2xx update or delete makes on the stored record its `id`
/// argument names (see [`super::state::by_id`]), whether or not its
/// payload selects it: an update merges its input's members of the record
/// over it, after what the answer held, and a delete removes it, or moves it
/// to its type's described soft-delete state (see [`call::delete_resource`]). Answers
/// from state or the cache wrote already.
async fn write_by_id(
    rt: &MockRuntime,
    plan: &call::CallPlan<'_>,
    op: &mb_mcm::Operation,
    call: &OperationCall,
    generated: &mb_engine::GeneratedResponse,
) {
    if !writes_by_id(generated.status, generated.source) {
        return;
    }
    let Some(Value::Object(args)) = &call.body else {
        return;
    };
    let Some(target) = super::state::by_id(&rt.bundle, op, args) else {
        return;
    };
    let held = call::stored(rt, &plan.session, &target.resource_type, &target.id).await;
    let delete = op.kind == OperationKind::Command(mb_mcm::Effect::Delete);
    // A record the mock this one shares stored (a REST issue, under its repository)
    // goes as a read of this type finds it.
    if delete
        && held.is_none()
        && !contradicts(
            generated.body.as_ref(),
            Some(&target.resource_type),
            &target.id,
        )
    {
        let target = (target.resource_type.as_str(), target.id.as_str());
        call::delete_shared(rt, plan, call, target).await;
        return;
    }
    let Some(held) = held else {
        return;
    };
    if delete {
        let marks = !contradicts(generated.body.as_ref(), Some(&held.resource_type), &held.id);
        call::delete_resource(rt, plan, call, held, marks).await;
        return;
    }
    let update = super::state::update_of(&rt.bundle, &held, args);
    if !update.is_empty() {
        let resource = mb_state::StoredResource {
            resource_type: held.resource_type,
            id: held.id,
            data: Value::Object(update),
        };
        call::store_resources(rt, &plan.session, vec![resource], true).await;
    }
}

/// Whether a delete's payload says the record `id` was not deleted (see
/// [`contradicts`]), the record's type untold.
#[cfg(test)]
fn payload_contradicts(payload: Option<&Value>, id: &str) -> bool {
    contradicts(payload, None, id)
}

/// Whether a delete's payload says record `id`, of type `t`, was not deleted: it
/// holds a non-empty `userErrors` or `errors` list, or a member naming the deleted
/// record that is `null` or another id. Only `id`, a `deleted…Id` (`deletedId`,
/// `deletedCommentId`, `deleted_comment_id`) and `<type>Id` / `<type>_id` for `t`
/// name it: a Relay `clientMutationId`, or the parent's `issueId`, says nothing of
/// the record. A delete so answered is no evidence the record is gone, and leaves
/// no marker.
pub(crate) fn contradicts(payload: Option<&Value>, t: Option<&str>, id: &str) -> bool {
    let Some(Value::Object(members)) = payload else {
        return false;
    };
    let own = t.map(|t| format!("{}id", t.to_lowercase().replace(['_', '-'], "")));
    members.iter().any(|(name, value)| {
        let errors = matches!(name.as_str(), "userErrors" | "errors")
            && value.as_array().is_some_and(|list| !list.is_empty());
        let flat = name.to_lowercase().replace('_', "");
        let names_record = flat == "id"
            || (flat.starts_with("deleted") && flat.ends_with("id"))
            || own.as_deref() == Some(flat.as_str());
        let other_id = names_record
            && match value {
                Value::Null => true,
                Value::String(text) => text != id,
                Value::Number(n) => n.to_string() != id,
                _ => false,
            };
        errors || other_id
    })
}

/// Whether an answer of `status` from `source` makes [`write_by_id`]'s
/// write: a 2xx one generated now, not one from state or the cache, which
/// wrote when it was first answered.
///
/// No update or delete reaches here otherwise today: state and the response
/// cache answer only queries (`call::prepare`), and a forced non-2xx status
/// fails before generation. The guard stays as defence in depth, like
/// [`store_answer`]'s, so a later path that serves a write from either
/// cannot apply it twice.
fn writes_by_id(status: u16, source: Source) -> bool {
    (200..300).contains(&status) && !matches!(source, Source::State | Source::Cache)
}

/// The one request-log record of an HTTP request's root fields: a single
/// field's own; for several, their operations (comma-separated, by
/// response key), the highest status, the worst source, the summed tokens,
/// the longest latency, `request.args` keyed by response key and the whole
/// GraphQL `response`.
pub(crate) fn merged_record(
    mut reports: Vec<(String, Report)>,
    response: impl FnOnce() -> Option<Value>,
) -> Option<Report> {
    if reports.len() <= 1 {
        return reports.pop().map(|(_, r)| r);
    }
    reports.sort_by(|a, b| a.0.cmp(&b.0));
    let mut args = Map::new();
    let mut effects: Vec<Value> = Vec::new();
    let mut world_gap: Vec<Value> = Vec::new();
    let mut operations: Vec<String> = Vec::new();
    let (_, first) = reports.first()?;
    let mut merged = first.clone();
    merged.source = None;
    merged.fallback_reason = None;
    merged.usage = Default::default();
    for (key, r) in &reports {
        if let Some(op) = &r.operation_id
            && !operations.contains(op)
        {
            operations.push(op.clone());
        }
        args.insert(
            key.clone(),
            r.request.get("args").cloned().unwrap_or(Value::Null),
        );
        if let Some(Value::Array(list)) = r.request.get("effects") {
            effects.extend(list.iter().cloned());
        }
        for gap in r
            .request
            .get("world_gap")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !world_gap.contains(gap) {
                world_gap.push(gap.clone());
            }
        }
        merged.status = merged.status.max(r.status);
        merged.source = match (merged.source, r.source) {
            (Some(a), Some(b)) => Some(a.worst(b)),
            (a, b) => a.or(b),
        };
        if merged.fallback_reason.is_none() {
            merged.fallback_reason = r.fallback_reason.clone();
        }
        merged.usage = merged.usage + r.usage;
        merged.latency = merged.latency.max(r.latency);
    }
    merged.operation_id = Some(operations.join(","));
    if let Value::Object(request) = &mut merged.request {
        request.insert("args".into(), Value::Object(args));
        if !effects.is_empty() {
            request.insert("effects".into(), Value::Array(effects));
        }
        // Each field's own, once each; the first field's alone came with the clone.
        request.remove("world_gap");
        if !world_gap.is_empty() {
            request.insert("world_gap".into(), Value::Array(world_gap));
        }
    }
    if merged.response.is_some() {
        merged.response = response();
    }
    Some(merged)
}

pub(crate) fn forced_message(status: u16) -> String {
    match canonical_reason(status) {
        Some(reason) => format!("{reason} (forced status {status})"),
        None => format!("forced status {status}"),
    }
}

fn canonical_reason(status: u16) -> Option<&'static str> {
    StatusCode::from_u16(status)
        .ok()
        .and_then(|c| c.canonical_reason())
}

/// Resolves a nested field: the parent object's member under this field's
/// response key (alias or name), missing members being null. Arguments are
/// ignored. Every parent is keyed by response key (see
/// [`super::select::rekey`] and [`super::select::settle`]).
pub(crate) fn nested(
    ty: &Type,
    shapes: &Shapes,
    ctx: &ResolverContext<'_>,
) -> async_graphql::Result<Option<FieldValue<'static>>> {
    let parent = ctx.parent_value.try_downcast_ref::<Value>()?;
    let key = ctx.ctx.item.node.response_key().node.as_str();
    let value = parent.get(key).and_then(|v| project(v.clone(), ty, shapes));
    // A lookup of a record the session does not hold: null, and its NOT_FOUND here.
    if value.is_none()
        && ty.nullable
        && let Some(http) = ctx.data_opt::<Arc<HttpCall>>()
        && let Some(path) = ctx.path_node
        && let Some(error) = {
            let mut marks = http.missing();
            if marks.is_empty() {
                None
            } else {
                marks.remove(&path.to_string())
            }
        }
    {
        let error = error.into_server_error(ctx.ctx.item.pos);
        ctx.ctx.add_error(ctx.ctx.set_error_path(error));
    }
    Ok(value)
}

/// `value` as a field value of type `ty`: enums from strings, objects as
/// owned JSON for nested resolvers, interfaces and unions tagged with
/// their `__typename`. `None` (null) for a null or mismatched value.
pub(crate) fn project(value: Value, ty: &Type, shapes: &Shapes) -> Option<FieldValue<'static>> {
    if value.is_null() {
        return None;
    }
    match &ty.base {
        BaseType::List(inner) => match value {
            Value::Array(items) => {
                Some(FieldValue::list(items.into_iter().map(|item| {
                    project(item, inner, shapes).unwrap_or(FieldValue::NULL)
                })))
            }
            _ => None,
        },
        BaseType::Named(name) => match shapes.get(name.as_str()).copied() {
            None | Some(Shape::Scalar) => async_graphql::Value::from_json(value)
                .ok()
                .map(FieldValue::value),
            Some(Shape::Enum) => match value {
                Value::String(s) => {
                    Some(FieldValue::value(async_graphql::Value::Enum(Name::new(s))))
                }
                _ => None,
            },
            Some(Shape::Object) => Some(FieldValue::owned_any(value)),
            Some(Shape::Abstract) => {
                let typename = value.get("__typename")?.as_str()?.to_string();
                Some(FieldValue::owned_any(value).with_type(typename))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_contradicting_the_delete_leaves_no_marker() {
        use serde_json::json;
        let marks = |payload: Value| !payload_contradicts(Some(&payload), "c-1");
        assert!(marks(json!({"success": true, "entityId": "c-1"})));
        assert!(marks(json!({"deletedId": "c-1", "userErrors": []})));
        assert!(!marks(json!({"deletedId": null})));
        assert!(!marks(json!({"deletedId": "c-2"})));
        assert!(!marks(
            json!({"deletedId": "c-1", "userErrors": [{"message": "no"}]})
        ));
        assert!(!marks(json!({"errors": [{"message": "no"}]})));
        // The record's own type names it too.
        assert!(contradicts(
            Some(&json!({"commentId": "c-2"})),
            Some("comment"),
            "c-1"
        ));
        assert!(!contradicts(
            Some(&json!({"commentId": "c-1"})),
            Some("comment"),
            "c-1"
        ));
    }

    // A Relay payload: the deleted id plus the standard clientMutationId echo.
    #[test]
    fn g1_relay_client_mutation_id_does_not_contradict_the_delete() {
        let payload = serde_json::json!({"deletedId": "c-1", "clientMutationId": "abc"});
        assert!(!payload_contradicts(Some(&payload), "c-1"));
    }

    // A delete payload naming the parent the record belonged to.
    #[test]
    fn g1_a_parent_id_does_not_contradict_the_delete() {
        let payload = serde_json::json!({"deletedCommentId": "c-1", "issueId": "i-9"});
        assert!(!payload_contradicts(Some(&payload), "c-1"));
    }

    #[test]
    fn only_a_generated_2xx_answer_writes_by_id() {
        assert!(writes_by_id(200, Source::Llm));
        assert!(writes_by_id(201, Source::Fallback));
        assert!(!writes_by_id(200, Source::State));
        assert!(!writes_by_id(200, Source::Cache));
        assert!(!writes_by_id(404, Source::Llm));
    }
}
