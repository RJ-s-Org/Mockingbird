#![cfg(test)]
#![cfg(feature = "graphql")]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use mb_engine::{Engine, EngineConfig};
use mb_import::compile;
use mb_llm::{Provider, ScriptedProvider};
use mb_mcm::Bundle;
use mb_protocols::{MockRuntime, graphql};
use mb_state::MemoryStore;
use serde_json::{Value, json};

use crate::support::Records;

fn github() -> Arc<Bundle> {
    let path = format!(
        "{}/../../fixtures/graphql/github.graphql",
        env!("CARGO_MANIFEST_DIR")
    );
    Arc::new(compile(&std::fs::read(path).unwrap()).unwrap())
}

fn runtime(provider: Option<Arc<ScriptedProvider>>) -> MockRuntime {
    let dyn_provider = provider.map(|p| p as Arc<dyn Provider>);
    MockRuntime::new(
        "github",
        github(),
        Arc::new(Engine::new(dyn_provider, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
}

fn scripted(script: Vec<Value>) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        script.into_iter().map(|v| Ok(v.to_string())).collect(),
    ))
}

/// Serves `rt` on an ephemeral port; returns its base URL.
async fn serve(rt: MockRuntime) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = graphql::try_router(Arc::new(rt)).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

struct Answer {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

async fn answer(resp: reqwest::Response) -> Answer {
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer {
        status,
        headers,
        body,
    }
}

async fn post(base: &str, body: Value, headers: &[(&str, &str)]) -> Answer {
    let mut req = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .header("content-type", "application/json")
        .body(body.to_string());
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    answer(req.send().await.unwrap()).await
}

/// [`post`] of a create, seeded: a seeded create takes the generated path, which
/// stores the record the model answered under the id it chose, as these tests expect.
async fn seeded(base: &str, body: Value, headers: &[(&str, &str)]) -> Answer {
    let mut headers = headers.to_vec();
    headers.push(crate::support::SEED);
    post(base, body, &headers).await
}

/// Sends only the head of a POST declaring a `len`-byte body and returns the
/// answer's status and its lowercased head. The server refuses an oversized body from its
/// `Content-Length` and closes the connection, so a client still uploading the
/// body can get a reset instead of the 413.
async fn post_oversized_head(base: &str, len: usize) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /graphql HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {len}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("no answer to an oversized request head")
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, head)
}

fn get_url(base: &str, params: &[(&str, &str)]) -> reqwest::Url {
    reqwest::Url::parse_with_params(&format!("{base}/graphql"), params).unwrap()
}

async fn query(base: &str, q: &str) -> Answer {
    post(base, json!({ "query": q }), &[]).await
}

fn user(login: &str) -> Value {
    json!({
        "__typename": "User",
        "id": format!("u-{login}"),
        "login": login,
        "name": null,
        "createdAt": "2024-01-01T00:00:00Z",
        "repositories": [],
    })
}

fn repository(name: &str) -> Value {
    json!({
        "__typename": "Repository",
        "id": format!("r-{name}"),
        "name": name,
        "owner": user("octocat"),
        "isPrivate": false,
        "stargazerCount": 42,
        "issues": [],
    })
}

fn issue(id: &str, title: &str) -> Value {
    json!({
        "__typename": "Issue",
        "id": id,
        "number": 7,
        "title": title,
        "body": null,
        "state": "OPEN",
        "author": null,
        "repository": repository("hello"),
        "createdAt": "2024-01-01T00:00:00Z",
        "labels": ["bug"],
    })
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn query_with_variables_fragments_aliases() {
    let provider = scripted(vec![
        json!({"a": repository("one"), "b": repository("one")}),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let q = r#"
        query Q($owner: String!, $name: String!) {
          a: repository(owner: $owner, name: $name) { ...Repo }
          b: repository(owner: "x", name: "y") { name stargazerCount }
        }
        fragment Repo on Repository { id name owner { login } }
    "#;
    let r = post(
        &base,
        json!({"query": q, "variables": {"owner": "octocat", "name": "one"}, "operationName": "Q"}),
        &[],
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    let data = &r.body["data"];
    assert_eq!(keys(&data["a"]), set(&["id", "name", "owner"]));
    assert_eq!(keys(&data["a"]["owner"]), set(&["login"]));
    assert_eq!(data["a"]["owner"]["login"], "octocat");
    assert_eq!(keys(&data["b"]), set(&["name", "stargazerCount"]));
    assert_eq!(data["b"]["stargazerCount"], 42);
}

#[tokio::test]
async fn aliases_are_answered_in_one_joint_call() {
    let provider = scripted(vec![json!({"first": user("a"), "second": user("b")})]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let r = query(
        &base,
        "{ first: viewer { login } second: viewer { login name } }",
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert_eq!(provider.requests().len(), 1);
    let logins: BTreeSet<String> = ["first", "second"]
        .iter()
        .map(|k| r.body["data"][k]["login"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(logins, set(&["a", "b"]));
}

/// Two aliases of one field with different arguments are separate
/// properties of the prompt and get separate values.
#[tokio::test]
async fn aliases_with_different_arguments_get_different_values() {
    let repo = |n: &str| json!({"__typename": "Repository", "name": n});
    let provider = scripted(vec![json!({
        "__typename": "User",
        "login": "octocat",
        "small": [repo("one")],
        "large": [repo("one"), repo("two")],
    })]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let r = query(
        &base,
        "{ viewer { login small: repositories(first: 1) { name } large: repositories(first: 5) { name } } }",
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.headers["x-mockingbird-source"],
        "llm",
        "{:?}",
        r.headers.get("x-mockingbird-fallback-reason")
    );
    assert_eq!(r.body["data"]["viewer"]["small"], json!([{"name": "one"}]));
    assert_eq!(
        r.body["data"]["viewer"]["large"],
        json!([{"name": "one"}, {"name": "two"}])
    );
    let system = &provider.requests()[0].messages[0].content;
    assert!(
        system.contains(r#"{\"first\":1}"#) && system.contains(r#"{\"first\":5}"#),
        "{system}"
    );
}

/// Aliases with identical arguments share one generated value; the model
/// is not asked for the second one.
#[tokio::test]
async fn aliases_with_identical_arguments_share_one_value() {
    let provider = scripted(vec![json!({
        "__typename": "User",
        "a": [{"__typename": "Repository", "name": "x", "stargazerCount": 7}],
    })]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(
        &base,
        "{ viewer { a: repositories(first: 2) { name } b: repositories(first: 2) { stargazerCount } } }",
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-mockingbird-source"], "llm");
    assert_eq!(r.body["data"]["viewer"]["a"], json!([{"name": "x"}]));
    assert_eq!(
        r.body["data"]["viewer"]["b"],
        json!([{"stargazerCount": 7}])
    );
}

/// Swapped names in a narrowed read keep their own fields' values.
#[tokio::test]
async fn swapped_aliases_in_a_read_keep_their_fields() {
    let provider = scripted(vec![
        json!({"__typename": "Issue", "title": null, "body": "T"}),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(&base, r#"{ issue(id: "I_1") { title: body body: title } }"#).await;
    assert_eq!(r.headers["x-mockingbird-source"], "llm", "{}", r.body);
    assert_eq!(r.body["data"]["issue"], json!({"title": null, "body": "T"}));
}

/// A mutation answered for its selection serves swapped aliases, then an
/// aliased read of the stored issue reflects it.
#[tokio::test]
async fn aliases_after_a_mutation_reflect_state() {
    let provider = scripted(vec![
        // Keyed by response key: `title` reads `body`, `body` reads `title`.
        json!({"__typename": "Issue", "id": "i-1", "title": null, "body": "Crash on start"}),
        json!({"__typename": "Issue", "ref": "other", "heading": "Something else"}),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({
            "query": "mutation($in: CreateIssueInput!) { createIssue(input: $in) { id title: body body: title } }",
            "variables": {"in": {"repositoryId": "r-1", "title": "Crash on start"}},
        }),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let made = &created.body["data"]["createIssue"];
    assert_eq!(made["title"], Value::Null);
    assert_eq!(made["body"], "Crash on start");
    let id = made["id"].as_str().unwrap();
    let read = post(
        &base,
        json!({
            "query": "query($id: ID!) { issue(id: $id) { ref: id heading: title } }",
            "variables": {"id": id},
        }),
        &session,
    )
    .await;
    assert!(read.body.get("errors").is_none(), "{}", read.body);
    assert_eq!(
        read.body["data"]["issue"],
        json!({"ref": id, "heading": "Crash on start"})
    );
}

/// A stored issue read with swapped and nested aliases: each key carries
/// its own field of the stored resource.
#[tokio::test]
async fn swapped_aliases_on_a_stored_read_reflect_state() {
    let mut created = issue("i-1", "Crash on start");
    created["body"] = json!("Stack trace");
    let provider = scripted(vec![
        created,
        json!({
            "__typename": "Issue",
            "title": "model body",
            "body": "model title",
            "repository": {"__typename": "Repository", "n": "model", "owner": {"__typename": "User", "name": "model"}},
        }),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({
            "query": "mutation($in: CreateIssueInput!) { createIssue(input: $in) { id } }",
            "variables": {"in": {"repositoryId": "r-1", "title": "Crash on start"}},
        }),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let id = created.body["data"]["createIssue"]["id"].as_str().unwrap();
    let read = post(
        &base,
        json!({
            "query": "query($id: ID!) { issue(id: $id) { title: body body: title repository { n: name owner { name: login } } } }",
            "variables": {"id": id},
        }),
        &session,
    )
    .await;
    assert!(read.body.get("errors").is_none(), "{}", read.body);
    assert_eq!(
        read.body["data"]["issue"],
        json!({
            "title": "Stack trace",
            "body": "Crash on start",
            "repository": {"n": "hello", "owner": {"name": "octocat"}},
        })
    );
}

/// A key the model left out is null, not a sibling's same-named member.
#[tokio::test]
async fn a_missing_alias_is_null() {
    let provider = scripted(vec![json!({"__typename": "Issue", "body": "T"})]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(&base, r#"{ issue(id: "I_1") { title: body body: title } }"#).await;
    assert_eq!(r.headers["x-mockingbird-source"], "llm", "{}", r.body);
    assert_eq!(r.body["data"]["issue"], json!({"title": null, "body": "T"}));
}

/// Identical-argument aliases whose sub-selections give one key different
/// fields are generated separately.
#[tokio::test]
async fn aliases_with_conflicting_sub_selections_are_not_shared() {
    let provider = scripted(vec![json!({
        "__typename": "User",
        "a": [{"__typename": "Repository", "n": "x"}],
        "b": [{"__typename": "Repository", "n": 7}],
    })]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(
        &base,
        "{ viewer { a: repositories(first: 2) { n: name } b: repositories(first: 2) { n: stargazerCount } } }",
    )
    .await;
    assert_eq!(r.headers["x-mockingbird-source"], "llm", "{}", r.body);
    assert_eq!(r.body["data"]["viewer"]["a"], json!([{"n": "x"}]));
    assert_eq!(r.body["data"]["viewer"]["b"], json!([{"n": 7}]));
}

/// One response key naming different fields on different union members.
#[tokio::test]
async fn one_alias_across_union_members() {
    let provider = scripted(vec![json!([
        {"__typename": "User", "label": "octocat"},
        {"__typename": "Issue", "label": "Crash"},
    ])]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(
        &base,
        r#"{ search(query: "x") { ... on Issue { label: title } ... on User { label: login } } }"#,
    )
    .await;
    assert_eq!(r.headers["x-mockingbird-source"], "llm", "{}", r.body);
    assert_eq!(
        r.body["data"]["search"],
        json!([{"label": "octocat"}, {"label": "Crash"}])
    );
}

#[tokio::test]
async fn mutation_then_query_reflects_state() {
    let provider = scripted(vec![
        issue("i-1", "Crash on start"),
        issue("i-1", "Something else"),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = post(
        &base,
        json!({
            "query": "mutation($in: CreateIssueInput!) { createIssue(input: $in) { id title } }",
            "variables": {"in": {"repositoryId": "r-1", "title": "Crash on start"}},
        }),
        &session,
    )
    .await;
    assert_eq!(created.status, 200);
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let made = &created.body["data"]["createIssue"];
    let id = made["id"].as_str().unwrap();
    let title = made["title"].as_str().unwrap();

    let read = post(
        &base,
        json!({"query": "query($id: ID!) { issue(id: $id) { id title } }", "variables": {"id": id}}),
        &session,
    )
    .await;
    assert!(read.body.get("errors").is_none(), "{}", read.body);
    assert_eq!(read.body["data"]["issue"]["id"], id);
    assert_eq!(read.body["data"]["issue"]["title"], title);
}

#[tokio::test]
async fn introspection_returns_schema() {
    let base = serve(runtime(None)).await;
    let r = query(
        &base,
        "{ __schema { queryType { name } mutationType { name } types { name } } }",
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    let schema = &r.body["data"]["__schema"];
    assert_eq!(schema["queryType"]["name"], "Query");
    assert_eq!(schema["mutationType"]["name"], "Mutation");
    let names: BTreeSet<String> = schema["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for want in [
        "Repository",
        "Issue",
        "User",
        "Node",
        "SearchResult",
        "IssueState",
        "CreateIssueInput",
        "DateTime",
    ] {
        assert!(names.contains(want), "missing {want}");
    }
}

#[tokio::test]
async fn introspection_disabled_by_setting() {
    let mut rt = runtime(None);
    rt.protocols.graphql_introspection = false;
    let base = serve(rt).await;
    let r = query(&base, "{ __schema { queryType { name } } }").await;
    assert_eq!(r.status, 200);
    assert!(
        !r.body["errors"].as_array().unwrap().is_empty(),
        "{}",
        r.body
    );
    assert!(r.body["data"]["__schema"].is_null());
}

#[tokio::test]
async fn forced_status_maps_to_error_code() {
    let provider = scripted(vec![]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let r = post(
        &base,
        json!({"query": r#"{ repository(owner: "a", name: "b") { name } }"#}),
        &[("x-mockingbird-status", "404")],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body["data"], json!({"repository": null}), "{}", r.body);
    let error = &r.body["errors"][0];
    assert_eq!(error["extensions"]["code"], "NOT_FOUND");
    assert_eq!(error["extensions"]["status"], 404);
    assert_eq!(error["path"], json!(["repository"]), "{}", r.body);
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn query_depth_and_complexity_limits() {
    let provider = scripted(vec![]);
    let mut rt = runtime(Some(provider.clone()));
    // The root-field cap would refuse the wide query first.
    rt.protocols.graphql_max_root_fields = 1000;
    let base = serve(rt).await;

    // viewer, then 16 more levels: 17 deep.
    let deep = format!(
        "{{ viewer {{ {} login {} }} }}",
        "repositories { owner { ".repeat(8),
        "} } ".repeat(8)
    );
    let r = query(&base, &deep).await;
    assert_eq!(r.status, 200);
    let message = r.body["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("deep"), "{message}");

    // 501 aliased `viewer { login }`: complexity 1002.
    let wide: String = (0..501)
        .map(|i| format!("v{i}: viewer {{ login }} "))
        .collect();
    let r = query(&base, &format!("{{ {wide} }}")).await;
    assert_eq!(r.status, 200);
    let message = r.body["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("complex"), "{message}");

    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn sources_in_extensions_and_header() {
    // The joint answer and its repair are invalid, so the fields are
    // generated separately: the first gets a valid answer, the second finds
    // the script exhausted and falls back.
    let provider = scripted(vec![json!("bad"), json!("bad"), user("a")]);
    let base = serve(runtime(Some(provider))).await;
    let r = query(&base, "{ x: viewer { login } y: viewer { login } }").await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    let sources = &r.body["extensions"]["mockingbird"]["sources"];
    assert_eq!(keys(sources), set(&["x", "y"]));
    let values: BTreeSet<String> = ["x", "y"]
        .iter()
        .map(|k| sources[k].as_str().unwrap().to_string())
        .collect();
    assert_eq!(values, set(&["llm", "fallback"]));
    assert_eq!(r.headers["x-mockingbird-source"], "fallback");
    assert_eq!(r.headers["content-type"], "application/json");
}

#[tokio::test]
async fn get_query_supported_and_get_mutation_rejected() {
    let base = serve(runtime(None)).await;
    let client = reqwest::Client::new();
    let r = answer(
        client
            .get(get_url(
                &base,
                &[
                    ("query", "query V { viewer { login } }"),
                    ("operationName", "V"),
                ],
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body["data"]["viewer"]["login"].is_string(), "{}", r.body);

    let r = answer(
        client
            .get(get_url(
                &base,
                &[("query", r#"mutation { deleteIssue(id: "i-1") { id } }"#)],
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 405);
    assert_eq!(r.headers["content-type"], "application/problem+json");
    assert_eq!(r.body["status"], 405);
}

#[tokio::test]
async fn invalid_query_returns_graphql_errors() {
    let base = serve(runtime(None)).await;
    for q in ["{ viewer { login ", "{ nope }"] {
        let r = query(&base, q).await;
        assert_eq!(r.status, 200, "{q}");
        assert!(r.body["errors"][0]["message"].is_string(), "{}", r.body);
    }
}

#[tokio::test]
async fn raw_graphql_body_accepted() {
    let base = serve(runtime(None)).await;
    let r = answer(
        reqwest::Client::new()
            .post(format!("{base}/graphql"))
            .header("content-type", "application/graphql")
            .body("{ viewer { login } }")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body["data"]["viewer"]["login"].is_string(), "{}", r.body);
}

#[tokio::test]
async fn http_errors_are_problems() {
    let base = serve(runtime(None)).await;
    let client = reqwest::Client::new();

    let r = answer(client.get(format!("{base}/other")).send().await.unwrap()).await;
    assert_eq!(r.status, 404);
    assert_eq!(r.headers["content-type"], "application/problem+json");

    let r = answer(client.put(format!("{base}/graphql")).send().await.unwrap()).await;
    assert_eq!(r.status, 405);
    assert_eq!(r.headers["content-type"], "application/problem+json");

    let r = answer(
        client
            .post(format!("{base}/graphql"))
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.headers["content-type"], "application/problem+json");

    let (status, head) = post_oversized_head(&base, 2 * 1024 * 1024).await;
    assert_eq!(status, 413);
    assert!(
        head.contains("\r\ncontent-type: application/problem+json\r\n"),
        "{head}"
    );
}

/// The root fields of one HTTP request are metered one by one but logged
/// as one request.
#[tokio::test]
async fn one_record_per_request() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let r = post(
        &base,
        json!({
            "query": "query($o: String!) { viewer { login } repository(owner: $o, name: \"n\") { name } }",
            "variables": {"o": "octocat"},
        }),
        &[("x-mockingbird-session", "s9")],
    )
    .await;
    assert_eq!(r.status, 200);
    let recs = records.0.lock().unwrap();
    assert_eq!(recs.len(), 1);
    let rec = &recs[0];
    assert_eq!(
        rec.operation_id.as_deref(),
        Some("Query.repository,Query.viewer")
    );
    assert_eq!(rec.method, "POST");
    assert_eq!(rec.path, "/graphql");
    assert_eq!(rec.status, 200);
    assert_eq!(rec.session, "s9");
    assert_eq!(rec.source.as_deref(), Some("fallback"));
    assert_eq!(rec.request["variables"], json!({"o": "octocat"}));
    assert_eq!(rec.request["headers"]["x-mockingbird-session"], "s9");
    assert_eq!(
        rec.request["args"]["repository"],
        json!({"owner": "octocat", "name": "n"})
    );
    assert_eq!(rec.request["args"]["viewer"], json!({}));
    assert!(rec.response.as_ref().unwrap()["data"]["viewer"]["login"].is_string());
}

/// A query with several root fields is cached per field like a single
/// one: the identical repeat makes no LLM call.
#[tokio::test]
async fn several_root_fields_are_cached() {
    let provider = scripted(vec![json!({
        "repository": {"__typename": "Repository", "name": "n"},
        "issue": {"__typename": "Issue", "title": "t"},
    })]);
    let rt = MockRuntime::new(
        "github",
        github(),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        mb_state::CachingStateStore::wrap(
            Arc::new(MemoryStore::new(Duration::from_secs(3600))),
            Duration::from_secs(3600),
            mb_state::DEFAULT_CACHE_ENTRIES,
        ),
    );
    let base = serve(rt).await;
    let q = r#"{ repository(owner: "o", name: "n") { name } issue(id: "I_1") { title } }"#;
    let first = query(&base, q).await;
    assert_eq!(
        first.headers["x-mockingbird-source"], "llm",
        "{}",
        first.body
    );
    let again = query(&base, q).await;
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.body["data"], first.body["data"]);
    assert_eq!(again.headers["x-mockingbird-source"], "cache");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn missing_sdl_is_an_error() {
    let path = format!(
        "{}/../../fixtures/openapi/orders-3.0.yaml",
        env!("CARGO_MANIFEST_DIR")
    );
    let bundle = Arc::new(compile(&std::fs::read(path).unwrap()).unwrap());
    let rt = MockRuntime::new(
        "orders",
        bundle,
        Arc::new(Engine::new(None, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    assert!(matches!(
        graphql::try_router(Arc::new(rt)),
        Err(graphql::GraphqlError::MissingSdl)
    ));
}

/// `{ a0: viewer { login } … }` with `n` aliases.
fn aliased_viewers(n: usize) -> String {
    let fields: Vec<String> = (0..n)
        .map(|i| format!("a{i}: viewer {{ login }}"))
        .collect();
    format!("{{ {} }}", fields.join(" "))
}

#[tokio::test]
async fn root_field_cap_rejects_before_engine() {
    let joint: serde_json::Map<String, Value> = (0..20)
        .map(|i| (format!("a{i}"), user(&format!("u{i}"))))
        .collect();
    let provider = scripted(vec![Value::Object(joint)]);
    let records = Arc::new(Records::default());
    let mut rt = runtime(Some(provider.clone()));
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;

    let r = query(&base, &aliased_viewers(21)).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body,
        json!({"errors": [{
            "message": "too many root fields: 21 (maximum 20)",
            "type": "TOO_MANY_ROOT_FIELDS",
            "extensions": {"code": "TOO_MANY_ROOT_FIELDS"},
        }]})
    );
    assert!(provider.requests().is_empty());
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].status, 400);
    assert_eq!(recs[0].path, "/graphql");

    // At the cap, every field runs (in one joint call).
    let r = query(&base, &aliased_viewers(20)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(r.body["data"]["a19"]["login"], "u19");
}

#[tokio::test]
async fn fragment_spread_counts_toward_cap() {
    let mut rt = runtime(None);
    rt.protocols.graphql_max_root_fields = 2;
    let base = serve(rt).await;

    let spread = "query { ...Two c: viewer { login } } \
                  fragment Two on Query { a: viewer { login } b: viewer { login } }";
    let r = query(&base, spread).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body["errors"][0]["message"],
        "too many root fields: 3 (maximum 2)"
    );
    assert_eq!(
        r.body["errors"][0]["extensions"]["code"],
        "TOO_MANY_ROOT_FIELDS"
    );

    let inline = "{ ... on Query { a: viewer { login } b: viewer { login } } c: viewer { login } }";
    let r = query(&base, inline).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body["errors"][0]["message"],
        "too many root fields: 3 (maximum 2)"
    );

    // Only the selected operation counts.
    let named = json!({
        "query": "query Small { viewer { login } } query Big { a: viewer { login } b: viewer { login } c: viewer { login } }",
        "operationName": "Small",
    });
    let r = post(&base, named, &[]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body["data"]["viewer"]["login"].is_string(), "{}", r.body);
}

/// A fragment chain `n` levels deep where each fragment spreads the next
/// one twice (2^n leaves), on `on`; `leaf` is the last fragment's body and
/// `root` wraps the first spread.
fn fragment_bomb(n: usize, on: &str, root: &str, leaf: &str) -> String {
    let mut doc = root.replace("{spread}", "...F0");
    for i in 0..n {
        doc.push_str(&format!(
            " fragment F{i} on {on} {{ ...F{next} ...F{next} }}",
            next = i + 1
        ));
    }
    doc.push_str(&format!(" fragment F{n} on {on} {{ {leaf} }}"));
    doc
}

/// Serves a fresh mock on its own two-worker runtime and posts `q` from
/// another thread, giving up after one second. Plain threads and channels
/// keep the clock honest even when every worker is stuck in the request;
/// a stuck server thread is abandoned rather than joined.
fn answer_within_a_second(q: String) -> Option<Answer> {
    let (base_tx, base_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let workers = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        workers.block_on(async move {
            let base = serve(runtime(Some(scripted(vec![])))).await;
            base_tx.send(base).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let base = base_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (answer_tx, answer_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let client = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = answer_tx.send(client.block_on(query(&base, &q)));
    });
    answer_rx.recv_timeout(Duration::from_secs(1)).ok()
}

#[test]
fn root_fragment_bomb_answers_within_a_second() {
    // 32 levels: 2^32 root fields once expanded, about 1.2 KB of query.
    let q = fragment_bomb(32, "Query", "query { {spread} }", "viewer { login }");
    let r = answer_within_a_second(q).expect("no answer within 1 s");
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body["errors"][0]["extensions"]["code"], "QUERY_TOO_LARGE",
        "{}",
        r.body
    );
}

#[test]
fn nested_fragment_bomb_answers_within_a_second() {
    // One root field; the bomb sits under it, where the root-field cap
    // does not look. 28 levels stays inside async-graphql's recursion
    // limit (32), which would otherwise refuse it first.
    let q = fragment_bomb(28, "User", "query { viewer { {spread} } }", "login");
    let r = answer_within_a_second(q).expect("no answer within 1 s");
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body,
        json!({"errors": [{
            "message": "query too large: more than 10000 selections once fragments are expanded",
            "type": "QUERY_TOO_LARGE",
            "extensions": {"code": "QUERY_TOO_LARGE"},
        }]})
    );
}

/// A linear fragment chain `n` links long, each fragment spreading the
/// next once (`n + 1` fragments, nested `n + 1` deep), in compact syntax
/// with base-36 names so 30,000 links stay under the 1 MiB body limit.
fn fragment_chain(n: usize, root: &str) -> String {
    fn name(mut i: usize) -> String {
        let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut out = Vec::new();
        loop {
            out.push(digits[i % 36]);
            i /= 36;
            if i == 0 {
                break;
            }
        }
        out.reverse();
        format!("F{}", String::from_utf8(out).unwrap())
    }
    let mut doc = root.replace("{spread}", &format!("...{}", name(0)));
    for i in 0..n {
        doc.push_str(&format!(
            "fragment {} on User{{...{}}}",
            name(i),
            name(i + 1)
        ));
    }
    doc.push_str(&format!("fragment {} on User{{login}}", name(n)));
    doc
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_fragment_chain_is_refused_without_overflowing_the_stack() {
    // 30,000 links: one stack frame pair per link would overflow a 2 MiB
    // Tokio worker stack and abort the process (before auth runs).
    let q = fragment_chain(30_000, "query{viewer{{spread}}}");
    assert!(q.len() < 1 << 20, "{} bytes", q.len());
    let base = serve(runtime(Some(scripted(vec![user("octo")])))).await;
    let r = query(&base, &q).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body["errors"][0]["extensions"]["code"], "QUERY_TOO_LARGE",
        "{}",
        r.body
    );
}

#[tokio::test]
async fn short_fragment_chain_still_runs() {
    let provider = scripted(vec![user("octo")]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let q = fragment_chain(20, "query{viewer{{spread}}}");
    let r = query(&base, &q).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert!(r.body["data"]["viewer"]["login"].is_string(), "{}", r.body);
}

#[tokio::test]
async fn shared_fragments_below_the_size_bound_still_run() {
    // Eight levels: 256 `login` selections, well inside the bound.
    let provider = scripted(vec![user("octo")]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let q = fragment_bomb(8, "User", "query { viewer { {spread} } }", "login");
    let r = query(&base, &q).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert!(r.body["data"]["viewer"]["login"].is_string(), "{}", r.body);
}

// ------------------------------------------------------- WebSocket caps

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const SUBSCRIPTION: &str = r#"subscription { issueAdded(repositoryId: "r-1") { id title } }"#;

fn ws_request(
    base: &str,
    protocol: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("{}/graphql", base.replacen("http://", "ws://", 1));
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", protocol.parse().unwrap());
    req
}

async fn ws_send(ws: &mut Ws, msg: Value) {
    use futures::SinkExt;
    ws.send(tokio_tungstenite::tungstenite::Message::text(
        msg.to_string(),
    ))
    .await
    .unwrap();
}

/// The next text message as JSON, skipping pings and pongs.
async fn ws_recv(ws: &mut Ws) -> Value {
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out")
            .unwrap()
            .unwrap();
        match msg {
            Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The next message of `ty` for operation `id`, skipping the others.
async fn ws_recv_for(ws: &mut Ws, ty: &str, id: &str) -> Value {
    loop {
        let msg = ws_recv(ws).await;
        if msg["type"] == ty && msg["id"] == id {
            return msg;
        }
    }
}

/// An initialised connection speaking `protocol`.
async fn ws_init(base: &str, protocol: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(base, protocol))
        .await
        .unwrap();
    ws_send(
        &mut ws,
        json!({"type": "connection_init", "payload": {"x-mockingbird-stream-items": "1"}}),
    )
    .await;
    assert_eq!(ws_recv(&mut ws).await["type"], "connection_ack");
    ws
}

#[tokio::test]
async fn subscription_cap_per_connection() {
    // (subprotocol, subscribe type, stop type, item type)
    let protocols = [
        ("graphql-transport-ws", "subscribe", "complete", "next"),
        ("graphql-ws", "start", "stop", "data"),
    ];
    for (protocol, subscribe, stop, item) in protocols {
        let records = Arc::new(Records::default());
        let mut rt = runtime(None);
        rt.protocols.graphql_max_subscriptions_per_connection = 2;
        rt.recorder = Some(records.clone());
        let base = serve(rt).await;
        let mut ws = ws_init(&base, protocol).await;
        let start =
            |id: &str| json!({"type": subscribe, "id": id, "payload": {"query": SUBSCRIPTION}});
        for id in ["1", "2"] {
            ws_send(&mut ws, start(id)).await;
            ws_recv_for(&mut ws, item, id).await;
        }
        ws_send(&mut ws, start("3")).await;
        let refused = ws_recv_for(&mut ws, "error", "3").await;
        let message = match protocol {
            "graphql-transport-ws" => &refused["payload"][0]["message"],
            _ => &refused["payload"]["message"],
        };
        assert_eq!(
            message, "too many subscriptions on this connection (maximum 2)",
            "{protocol}: {refused}"
        );
        // The connection stays open: stopping one makes room for another.
        ws_send(&mut ws, json!({"type": stop, "id": "1"})).await;
        // The slot is freed once the server has processed the stop, which
        // the client cannot observe: start with fresh ids until one is
        // accepted. A refusal is an `error` for that id.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for n in 4.. {
            let id = n.to_string();
            ws_send(&mut ws, start(&id)).await;
            let reply = loop {
                let msg = ws_recv(&mut ws).await;
                if msg["id"] == id.as_str() && (msg["type"] == item || msg["type"] == "error") {
                    break msg;
                }
            };
            if reply["type"] == item {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{protocol}: stopping a subscription freed no slot: {reply}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let recs = records.wait(2).await;
        assert!(
            recs.iter()
                .any(|r| r.status == 429 && r.operation_id.is_none()),
            "{protocol}: {recs:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_fragment_bomb_refused_before_validation() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let mut ws = ws_init(&base, "graphql-transport-ws").await;
    let bomb = fragment_bomb(
        28,
        "Issue",
        r#"subscription { issueAdded(repositoryId: "r-1") { {spread} } }"#,
        "id",
    );
    ws_send(
        &mut ws,
        json!({"type": "subscribe", "id": "1", "payload": {"query": bomb}}),
    )
    .await;
    let refused = ws_recv_for(&mut ws, "error", "1").await;
    assert_eq!(
        refused["payload"][0]["extensions"]["code"], "QUERY_TOO_LARGE",
        "{refused}"
    );
    // The connection stays usable.
    ws_send(
        &mut ws,
        json!({"type": "subscribe", "id": "2", "payload": {"query": SUBSCRIPTION}}),
    )
    .await;
    ws_recv_for(&mut ws, "next", "2").await;
    let recs = records.wait(1).await;
    assert!(recs.iter().any(|r| r.status == 400), "{recs:?}");
}

#[tokio::test]
async fn connection_cap_per_mock_503() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.protocols.graphql_max_connections_per_mock = 2;
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let first = ws_init(&base, "graphql-transport-ws").await;
    let _second = ws_init(&base, "graphql-transport-ws").await;

    let err = tokio_tungstenite::connect_async(ws_request(&base, "graphql-transport-ws"))
        .await
        .unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected an HTTP refusal, got {err:?}");
    };
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(resp.headers()["retry-after"], "1");
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    let body: Value = serde_json::from_slice(resp.body().as_deref().unwrap()).unwrap();
    assert_eq!(body["detail"], "too many GraphQL WebSocket connections");
    let recs = records.wait(1).await;
    assert!(recs.iter().any(|r| r.status == 503), "{recs:?}");

    // Closing a connection releases its slot.
    drop(first);
    let mut reopened = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok((ws, _)) =
            tokio_tungstenite::connect_async(ws_request(&base, "graphql-transport-ws")).await
        {
            reopened = Some(ws);
            break;
        }
    }
    assert!(reopened.is_some(), "the slot was not released");
}

/// The GitHub bundle with every operation requiring a bearer token.
fn bearer_github() -> Arc<Bundle> {
    let mut bundle = (*github()).clone();
    for op in &mut bundle.operations {
        op.security = vec![mb_mcm::SecurityRequirement {
            schemes: vec![mb_mcm::SecurityScheme::Bearer],
        }];
    }
    Arc::new(bundle)
}

#[tokio::test]
async fn rejections_are_recorded() {
    use mb_protocols::{DataPlaneAuth, DataPlaneAuthMode};
    let client = reqwest::Client::new();
    let recorded = || {
        let records = Arc::new(Records::default());
        let mut rt = runtime(None);
        rt.recorder = Some(records.clone());
        (records, rt)
    };

    // 400: an unparseable body.
    let (records, rt) = recorded();
    let base = serve(rt).await;
    let r = answer(
        client
            .post(format!("{base}/graphql"))
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 400);
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "400: {recs:?}");
    assert_eq!(recs[0].status, 400);

    // 405: an unsupported method, and a mutation over GET.
    let (records, rt) = recorded();
    let base = serve(rt).await;
    let r = answer(client.put(format!("{base}/graphql")).send().await.unwrap()).await;
    assert_eq!(r.status, 405);
    let url = get_url(&base, &[("query", "mutation { a }")]);
    let r = answer(client.get(url).send().await.unwrap()).await;
    assert_eq!(r.status, 405);
    let recs = records.wait(2).await;
    assert_eq!(recs.len(), 2, "405: {recs:?}");
    assert!(recs.iter().all(|r| r.status == 405), "{recs:?}");

    // 413: an oversized body.
    let (records, rt) = recorded();
    let base = serve(rt).await;
    assert_eq!(post_oversized_head(&base, 2 * 1024 * 1024).await.0, 413);
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "413: {recs:?}");
    assert_eq!(recs[0].status, 413);

    // 401, api_key mode over HTTP: no key.
    let (records, mut rt) = recorded();
    rt.set_data_plane_auth(DataPlaneAuth {
        mode: DataPlaneAuthMode::ApiKey,
        header: "x-api-key".into(),
    });
    let base = serve(rt).await;
    assert_eq!(query(&base, "{ viewer { login } }").await.status, 401);
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "401 api_key: {recs:?}");
    assert_eq!(recs[0].status, 401);

    // 401, passthrough mode over HTTP: no bearer token.
    let records = Arc::new(Records::default());
    let mut rt = MockRuntime::new(
        "github",
        bearer_github(),
        Arc::new(Engine::new(None, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    rt.recorder = Some(records.clone());
    rt.set_data_plane_auth(DataPlaneAuth {
        mode: DataPlaneAuthMode::PassthroughValidate,
        header: "x-api-key".into(),
    });
    let base = serve(rt).await;
    let r = query(&base, "{ viewer { login } }").await;
    assert_eq!(
        r.body["errors"][0]["extensions"]["code"], "UNAUTHENTICATED",
        "{}",
        r.body
    );
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "401 passthrough: {recs:?}");
    assert_eq!(recs[0].status, 401);

    // 401 over WebSocket: `connection_init` without a key.
    let (records, mut rt) = recorded();
    rt.set_data_plane_auth(DataPlaneAuth {
        mode: DataPlaneAuthMode::ApiKey,
        header: "x-api-key".into(),
    });
    let base = serve(rt).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(&base, "graphql-ws"))
        .await
        .unwrap();
    ws_send(&mut ws, json!({"type": "connection_init", "payload": {}})).await;
    assert_eq!(ws_recv(&mut ws).await["type"], "connection_error");
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "401 ws: {recs:?}");
    assert_eq!(recs[0].status, 401);
}

#[tokio::test]
async fn unknown_path_is_reported_at_the_requested_path() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let r = answer(
        reqwest::Client::new()
            .get(format!("{base}/other/path"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 404);
    let recs = records.wait(1).await;
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].status, 404);
    assert_eq!(recs[0].path, "/other/path");
}

fn starwars_runtime(provider: Option<Arc<ScriptedProvider>>) -> MockRuntime {
    let path = format!(
        "{}/../../fixtures/graphql/starwars.graphql",
        env!("CARGO_MANIFEST_DIR")
    );
    let bundle = Arc::new(compile(&std::fs::read(path).unwrap()).unwrap());
    let dyn_provider = provider.map(|p| p as Arc<dyn Provider>);
    MockRuntime::new(
        "starwars",
        bundle,
        Arc::new(Engine::new(dyn_provider, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
}

const EPISODES: [&str; 3] = ["NEWHOPE", "EMPIRE", "JEDI"];

fn assert_episodes(body: &Value) {
    assert!(body.get("errors").is_none(), "{body}");
    let items = body["data"]["hero"]["appearsIn"].as_array().unwrap();
    for item in items {
        assert!(
            item.is_null() || EPISODES.contains(&item.as_str().unwrap_or_default()),
            "{body}"
        );
    }
}

/// `appearsIn: [Episode]!`: faker items are always Episode values (or null).
#[tokio::test]
async fn list_of_enums_from_the_faker_is_valid() {
    let base = serve(starwars_runtime(None)).await;
    for _ in 0..40 {
        let a = query(&base, "{ hero { name appearsIn } }").await;
        assert_eq!(a.status, 200);
        assert_episodes(&a.body);
    }
}

/// An LLM answer with invalid enum items is repaired or replaced by the
/// faker, never served.
#[tokio::test]
async fn list_of_enums_from_the_llm_is_repaired() {
    let bad = json!({"__typename": "Human", "id": "1000", "name": "Luke",
                     "appearsIn": ["A New Hope", "empire", 4], "friends": []});
    let provider = scripted(vec![bad.clone(), bad]);
    let base = serve(starwars_runtime(Some(provider))).await;
    let a = query(&base, "{ hero { name appearsIn } }").await;
    assert_eq!(a.status, 200);
    assert_episodes(&a.body);
}

/// A null item in `[Episode]!` cannot be served as an enum item, so it is
/// treated as invalid output: never passed through.
#[tokio::test]
async fn list_of_enums_with_null_item_is_never_served() {
    let with_null = json!({"__typename": "Human", "id": "1000", "name": "Luke",
                           "appearsIn": ["NEWHOPE", null], "friends": []});
    let provider = scripted(vec![with_null.clone(), with_null]);
    let base = serve(starwars_runtime(Some(provider))).await;
    let a = query(&base, "{ hero { name appearsIn } }").await;
    assert_eq!(a.status, 200);
    assert_episodes(&a.body);
    let items = a.body["data"]["hero"]["appearsIn"].as_array().unwrap();
    assert!(items.iter().all(Value::is_string), "{}", a.body);
}

/// Interface fields implemented covariantly, as GitHub's schema does
/// (`User.email: String!` for `ProfileOwner.email: String`).
const COVARIANT_SDL: &str = r#"
interface Node { id: ID! }
interface ProfileOwner { email: String  owner: Node  friends: [Node]  pick: Item }
union Item = User | Org
type Org implements Node { id: ID! }
type User implements Node & ProfileOwner {
  id: ID!
  email: String!
  owner: User
  friends: [User!]!
  pick: Org
}
type Query { viewer: User  profile: ProfileOwner }
"#;

fn sdl_runtime(sdl: &str, provider: Option<Arc<ScriptedProvider>>) -> MockRuntime {
    let dyn_provider = provider.map(|p| p as Arc<dyn Provider>);
    MockRuntime::new(
        "sdl",
        Arc::new(compile(sdl.as_bytes()).unwrap()),
        Arc::new(Engine::new(dyn_provider, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
}

#[tokio::test]
async fn covariant_interface_fields_are_served() {
    let user = |id: &str, email: &str| json!({"__typename": "User", "id": id, "email": email, "friends": []});
    let mut viewer = user("u1", "a@example.com");
    viewer["owner"] = user("u0", "o@example.com");
    viewer["friends"] = json!([user("u2", "f@example.com")]);
    viewer["pick"] = json!({"__typename": "Org", "id": "o1"});
    let base = serve(sdl_runtime(COVARIANT_SDL, Some(scripted(vec![viewer])))).await;
    let r = query(
        &base,
        "{ viewer { email owner { id email } friends { id } pick { id } } }",
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    let v = &r.body["data"]["viewer"];
    assert_eq!(v["email"], "a@example.com");
    assert_eq!(v["owner"], json!({"id": "u0", "email": "o@example.com"}));
    assert_eq!(v["friends"], json!([{"id": "u2"}]));
    assert_eq!(v["pick"], json!({"id": "o1"}));

    // async-graphql 7 cannot register these as declared: a field narrowing
    // nullability takes its interface's type, and the interface leaves out
    // fields that narrow a named type, which keep their declared type.
    let r = query(
        &base,
        r#"{ u: __type(name: "User") { fields { name type { kind name } } }
             p: __type(name: "ProfileOwner") { fields { name } } }"#,
    )
    .await;
    let fields = r.body["data"]["u"]["fields"].as_array().unwrap();
    let field = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap()["type"].clone();
    assert_eq!(field("email"), json!({"kind": "SCALAR", "name": "String"}));
    assert_eq!(field("owner"), json!({"kind": "OBJECT", "name": "User"}));
    assert_eq!(r.body["data"]["p"]["fields"], json!([{"name": "email"}]));
}

#[test]
fn invalid_interface_implementations_are_rejected() {
    for (field, why) in [
        ("email: Int", "a different named type"),
        ("email: [String]", "a list for a scalar"),
    ] {
        let sdl = format!(
            "interface P {{ email: String }}\ntype U implements P {{ {field} }}\ntype Query {{ u: U }}"
        );
        let err = graphql::try_router(Arc::new(sdl_runtime(&sdl, None)))
            .err()
            .unwrap_or_else(|| panic!("{why} was accepted"));
        assert!(err.to_string().contains("U.email"), "{why}: {err}");
    }
    let sdl = "interface P { email: String! }\ntype U implements P { email: String }\ntype Query { u: U }";
    let err = graphql::try_router(Arc::new(sdl_runtime(sdl, None)))
        .err()
        .unwrap();
    assert!(err.to_string().contains("U.email"), "{err}");
}

/// The model is asked only for the selected fields: the prompt carries the
/// narrowed schema (with nested arguments), and an answer holding only
/// those fields is an LLM answer, not a fallback.
#[tokio::test]
async fn generation_follows_the_selection_set() {
    let provider = scripted(vec![json!({
        "__typename": "User",
        "login": "octocat",
        "repositories": [{"__typename": "Repository", "name": "hello"}],
    })]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let a = query(
        &base,
        r#"{ viewer { login ...R } } fragment R on User { repositories(first: 3) { name } }"#,
    )
    .await;
    assert_eq!(a.status, 200, "{}", a.body);
    assert_eq!(
        a.headers["x-mockingbird-source"],
        "llm",
        "{:?}",
        a.headers.get("x-mockingbird-fallback-reason")
    );
    assert_eq!(a.body["data"]["viewer"]["repositories"][0]["name"], "hello");
    let system = &provider.requests()[0].messages[0].content;
    for unselected in ["createdAt", "stargazerCount", "isPrivate"] {
        assert!(!system.contains(unselected), "{unselected} in {system}");
    }
    assert!(
        system.contains(r#"Queried with arguments {\"first\":3}"#),
        "{system}"
    );
}

/// A query's root fields are answered by one LLM call, so they can agree
/// (GitHub's `user(login:)` and `organization(login:)`: one is null).
#[tokio::test]
async fn root_fields_of_one_query_share_one_call() {
    let provider = scripted(vec![json!({
        "repository": {"__typename": "Repository", "name": "n"},
        "issue": null,
    })]);
    let base = serve(runtime(Some(provider.clone()))).await;
    let a = query(
        &base,
        r#"{ repository(owner: "o", name: "n") { name } issue(id: "I_1") { title } }"#,
    )
    .await;
    assert_eq!(a.status, 200, "{}", a.body);
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(a.body["data"]["repository"]["name"], "n");
    assert_eq!(a.body["data"]["issue"], Value::Null);
    assert_eq!(a.headers["x-mockingbird-source"], "llm");
    let system = &provider.requests()[0].messages[0].content;
    assert!(
        system.contains("`repository`") && system.contains("`issue`"),
        "{system}"
    );
}

const STOREFRONT: &str = r#"
type ProductVariant { id: ID! title: String! product: Product! }
type Product { id: ID! title: String! handle: String! variants: [ProductVariant!]! }
type CartLine { id: ID! quantity: Int! merchandise: ProductVariant! }
type Cart { id: ID! checkoutUrl: String! totalQuantity: Int! lines: [CartLine!]! }
type UserError { field: [String!] message: String! }
type CartCreatePayload { cart: Cart userErrors: [UserError!]! }
type CartLinesAddPayload { cart: Cart userErrors: [UserError!]! }
input CartLineInput { merchandiseId: ID! quantity: Int }
input CartInput { lines: [CartLineInput!] }
type Query {
  product(handle: String): Product
  cart(id: ID!): Cart
}
type Mutation {
  cartCreate(input: CartInput): CartCreatePayload
  cartLinesAdd(cartId: ID!, lines: [CartLineInput!]!): CartLinesAddPayload
}
"#;

fn storefront(provider: Arc<ScriptedProvider>) -> MockRuntime {
    MockRuntime::new(
        "shop",
        Arc::new(compile(STOREFRONT.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
}

const CART_FIELDS: &str =
    "id checkoutUrl totalQuantity lines { id quantity merchandise { id title product { title } } }";

/// A cart created, read back and added to holds together: `cartCreate`'s
/// cart is stored under its type, `cart(id:)` is served from it, and
/// `cartLinesAdd` is generated knowing the cart and the variant (read
/// earlier with its product), then stored over it.
#[tokio::test]
async fn a_graphql_cart_holds_together() {
    let cart_id = "gid://shopify/Cart/c1?key=0123";
    let variant = json!({"__typename": "ProductVariant", "id": "gid://shopify/ProductVariant/42", "title": "M", "product": {"__typename": "Product", "title": "Fern Tee"}});
    let provider = scripted(vec![
        json!({"__typename": "Product", "id": "gid://shopify/Product/7", "title": "Fern Tee", "handle": "fern-tee",
               "variants": [{"__typename": "ProductVariant", "id": "gid://shopify/ProductVariant/42", "title": "M"}]}),
        json!({"__typename": "CartCreatePayload", "cart": {"__typename": "Cart", "id": cart_id, "checkoutUrl": "https://shop/c1", "totalQuantity": 0, "lines": []},
               "userErrors": []}),
        json!({"__typename": "CartLinesAddPayload", "cart": {"__typename": "Cart", "id": cart_id, "checkoutUrl": "https://shop/c1", "totalQuantity": 1,
                        "lines": [{"__typename": "CartLine", "id": "gid://shopify/CartLine/1", "quantity": 1, "merchandise": variant}]},
               "userErrors": []}),
    ]);
    let base = serve(storefront(provider.clone())).await;
    let session = [("x-mockingbird-session", "s1")];
    let product = post(
        &base,
        json!({"query": r#"{ product(handle: "fern-tee") { id title handle variants { id title } } }"#}),
        &session,
    )
    .await;
    assert!(product.body.get("errors").is_none(), "{}", product.body);

    let created = seeded(
        &base,
        json!({"query": format!("mutation {{ cartCreate(input: {{lines: []}}) {{ cart {{ {CART_FIELDS} }} userErrors {{ message }} }} }}")}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    assert_eq!(created.body["data"]["cartCreate"]["cart"]["id"], cart_id);

    // Served from the stored cart: no LLM call.
    let read = post(
        &base,
        json!({"query": format!("query($id: ID!) {{ cart(id: $id) {{ {CART_FIELDS} }} }}"), "variables": {"id": cart_id}}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["cart"]["lines"], json!([]));
    assert_eq!(provider.requests().len(), 2);

    let added = post(
        &base,
        json!({
            "query": format!("mutation($id: ID!, $lines: [CartLineInput!]!) {{ cartLinesAdd(cartId: $id, lines: $lines) {{ cart {{ {CART_FIELDS} }} userErrors {{ message }} }} }}"),
            "variables": {"id": cart_id, "lines": [{"merchandiseId": "gid://shopify/ProductVariant/42", "quantity": 1}]},
        }),
        &session,
    )
    .await;
    assert!(added.body.get("errors").is_none(), "{}", added.body);
    // The prompt carried the stored cart and the variant the line names.
    let prompt: String = provider.requests()[2]
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert!(prompt.contains("https://shop/c1"), "{prompt}");
    let related = prompt
        .split("<related_resources>")
        .nth(1)
        .unwrap_or_default();
    assert!(
        related.contains(r#""id":"gid://shopify/ProductVariant/42""#),
        "{prompt}"
    );
    // The variant was read inside its product, so it knows the product.
    assert!(
        related.contains(r#""product":{"__typename":"Product","handle":"fern-tee","id":"gid://shopify/Product/7","title":"Fern Tee"}"#),
        "{prompt}"
    );

    // The cart now has the line, from state.
    let read = post(
        &base,
        json!({"query": format!("query($id: ID!) {{ cart(id: $id) {{ {CART_FIELDS} }} }}"), "variables": {"id": cart_id}}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["cart"]["totalQuantity"], 1);
    assert_eq!(
        read.body["data"]["cart"]["lines"][0]["merchandise"]["product"]["title"],
        "Fern Tee"
    );
    assert_eq!(provider.requests().len(), 3);
}

const PAYLOADS: &str = r#"
type User { id: ID! login: String! bio: String company: String location: String }
type Label { id: ID! name: String! color: String! description: String }
type Issue {
  id: ID! number: Int! title: String! body: String url: String! state: String!
  author: User labels: [Label!]! createdAt: String! closedAt: String
}
input CreateIssueInput { repositoryId: ID! title: String! body: String }
type CreateIssuePayload { clientMutationId: String issue: Issue }
type Query { node(id: ID!): Issue }
type Mutation { createIssue(input: CreateIssueInput!): CreateIssuePayload }
"#;

/// A create mutation generates only its selection (GitHub's
/// `createIssue { issue { id url } }`), and the stored issue takes the
/// input's title and body.
#[tokio::test]
async fn a_create_mutation_generates_only_its_selection() {
    let provider = scripted(vec![
        json!({"__typename": "CreateIssuePayload", "issue": {"__typename": "Issue", "id": "I_1", "url": "https://github.com/o/r/issues/1"}}),
    ]);
    let rt = MockRuntime::new(
        "gh",
        Arc::new(compile(PAYLOADS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({
            "query": "mutation($in: CreateIssueInput!) { createIssue(input: $in) { issue { id url } } }",
            "variables": {"in": {"repositoryId": "R_1", "title": "Crash on start", "body": "Trace"}},
        }),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    assert_eq!(
        created.body["data"]["createIssue"]["issue"],
        json!({"id": "I_1", "url": "https://github.com/o/r/issues/1"})
    );
    let schema = match &provider.requests()[0].response_format {
        mb_llm::ResponseFormat::JsonSchema { schema, .. } => schema.to_string(),
        other => panic!("{other:?}"),
    };
    for unselected in ["author", "labels", "createdAt", "clientMutationId"] {
        assert!(!schema.contains(unselected), "{unselected} in {schema}");
    }

    let read = post(
        &base,
        json!({"query": r#"{ node(id: "I_1") { id title body url } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["node"],
        json!({"id": "I_1", "title": "Crash on start", "body": "Trace", "url": "https://github.com/o/r/issues/1"})
    );
}

#[tokio::test]
async fn scenario_headers_are_sent() {
    let mut rt = runtime(Some(scripted(vec![json!(repository("one"))])));
    rt.header_overrides = true;
    rt.scenarios.insert(
        "throttled".into(),
        mb_protocols::ScenarioRuntime {
            spec: mb_engine::ScenarioSpec {
                name: "throttled".into(),
                ..mb_engine::ScenarioSpec::default()
            },
            headers: vec![("X-RateLimit-Remaining".into(), "0".into())],
            ..mb_protocols::ScenarioRuntime::default()
        },
    );
    let base = serve(rt).await;
    let q = json!({"query": r#"{ repository(owner: "o", name: "one") { name } }"#});
    let r = post(&base, q.clone(), &[("x-mockingbird-scenario", "throttled")]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-ratelimit-remaining"], "0");
    let r = post(&base, q, &[]).await;
    assert!(r.headers.get("x-ratelimit-remaining").is_none());
}

const PRICED_STOREFRONT: &str = r#"
type MoneyV2 { amount: String! currencyCode: String! }
type ProductVariant { id: ID! title: String! price: MoneyV2! }
type Product { id: ID! title: String! variants: [ProductVariant!]! }
type CartLineCost { totalAmount: MoneyV2! }
type CartLine { id: ID! quantity: Int! merchandise: ProductVariant! cost: CartLineCost! }
type CartLineEdge { node: CartLine! }
type CartLineConnection { edges: [CartLineEdge!]! }
type CartCost { subtotalAmount: MoneyV2! totalAmount: MoneyV2! }
type Cart { id: ID! totalQuantity: Int! lines: CartLineConnection! cost: CartCost! }
type CartLinesAddPayload { cart: Cart }
input CartLineInput { merchandiseId: ID! quantity: Int }
type Query { product(handle: String): Product }
type Mutation { cartLinesAdd(cartId: ID!, lines: [CartLineInput!]!): CartLinesAddPayload }
"#;

/// A cart line takes the price of the variant it names as the session
/// stored it, and the line and cart totals add up.
#[tokio::test]
async fn cart_costs_come_from_stored_prices() {
    let money =
        |amount: &str| json!({"__typename": "MoneyV2", "amount": amount, "currencyCode": "USD"});
    let provider = scripted(vec![
        json!({"__typename": "Product", "id": "gid://shopify/Product/7", "title": "Fern Tee",
               "variants": [{"__typename": "ProductVariant", "id": "gid://shopify/ProductVariant/42", "title": "M", "price": money("32.00")}]}),
        json!({"__typename": "CartLinesAddPayload", "cart": {"__typename": "Cart", "id": "gid://shopify/Cart/c1", "totalQuantity": 1,
            "lines": {"__typename": "CartLineConnection", "edges": [{"__typename": "CartLineEdge", "node": {"__typename": "CartLine", "id": "gid://shopify/CartLine/1", "quantity": 2,
                "merchandise": {"__typename": "ProductVariant", "id": "gid://shopify/ProductVariant/42", "title": "M", "price": money("28.00")},
                "cost": {"__typename": "CartLineCost", "totalAmount": money("28.00")}}}]},
            "cost": {"__typename": "CartCost", "subtotalAmount": money("28.00"), "totalAmount": money("30.50")}}}),
    ]);
    let rt = MockRuntime::new(
        "shop",
        Arc::new(compile(PRICED_STOREFRONT.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    let base = serve(rt).await;
    let product = post(
        &base,
        json!({"query": r#"{ product(handle: "fern-tee") { id title variants { id title price { amount currencyCode } } } }"#}),
        &[],
    )
    .await;
    assert!(product.body.get("errors").is_none(), "{}", product.body);
    let added = post(
        &base,
        json!({
            "query": "mutation($lines: [CartLineInput!]!) { cartLinesAdd(cartId: \"gid://shopify/Cart/c1\", lines: $lines) { cart { id totalQuantity lines { edges { node { id quantity merchandise { id title price { amount currencyCode } } cost { totalAmount { amount currencyCode } } } } } cost { subtotalAmount { amount currencyCode } totalAmount { amount currencyCode } } } } }",
            "variables": {"lines": [{"merchandiseId": "gid://shopify/ProductVariant/42", "quantity": 2}]},
        }),
        &[],
    )
    .await;
    assert!(added.body.get("errors").is_none(), "{}", added.body);
    let cart = &added.body["data"]["cartLinesAdd"]["cart"];
    let line = &cart["lines"]["edges"][0]["node"];
    assert_eq!(line["merchandise"]["price"]["amount"], "32.00", "{cart}");
    assert_eq!(line["cost"]["totalAmount"]["amount"], "64.00", "{cart}");
    assert_eq!(cart["cost"]["subtotalAmount"]["amount"], "64.00", "{cart}");
    assert_eq!(cart["cost"]["totalAmount"]["amount"], "64.00", "{cart}");
    assert_eq!(cart["totalQuantity"], 2, "{cart}");
}

/// Executable directives the GitHub fixture's SDL is extended with, in the
/// shape of Shopify Storefront's `@inContext`.
const DIRECTIVES: &str = r#"
directive @inContext(country: String, language: String) on QUERY | MUTATION | SUBSCRIPTION
directive @tag(name: String!) repeatable on FIELD | FRAGMENT_SPREAD | INLINE_FRAGMENT | FRAGMENT_DEFINITION
directive @onVar on VARIABLE_DEFINITION
directive @key(fields: String!) on OBJECT
"#;

fn with_directives() -> MockRuntime {
    let path = format!(
        "{}/../../fixtures/graphql/github.graphql",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut sdl = std::fs::read_to_string(path).unwrap();
    sdl.push_str(DIRECTIVES);
    MockRuntime::new(
        "github",
        Arc::new(compile(sdl.as_bytes()).unwrap()),
        Arc::new(Engine::new(None, EngineConfig::default())),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
}

/// MB-PROTOCOLS-STUB-1: executable directives the SDL declares were
/// dropped, so a Storefront-style `@inContext` query failed validation
/// with `Unknown directive`. They are now accepted (and ignored), with the
/// variables only they use.
#[tokio::test]
async fn sdl_declared_executable_directives_are_accepted() {
    let base = serve(with_directives()).await;
    let q = r#"
        query Q($country: String, $lang: String @onVar, $owner: String!)
          @inContext(country: $country, language: $lang) {
          viewer @tag(name: "a") @tag(name: "b") { login ...F @tag(name: "c") }
          repository(owner: $owner, name: "x") {
            ... on Repository @tag(name: $owner) { name }
          }
        }
        fragment F on User @tag(name: "e") { name }
    "#;
    let r = post(
        &base,
        json!({"query": q, "operationName": "Q",
               "variables": {"country": "CA", "lang": "FR", "owner": "octocat"}}),
        &[],
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert_eq!(keys(&r.body["data"]["viewer"]), set(&["login", "name"]));
    // `repository` is nullable, so the fallback may answer null.
    assert!(r.body["data"].get("repository").is_some(), "{}", r.body);

    // Over GET too, and with the built-in directives left alone.
    let q = "query Q($c: String) @inContext(country: $c) { viewer { login name @skip(if: true) } }";
    let r = answer(
        reqwest::get(get_url(
            &base,
            &[("query", q), ("variables", r#"{"c":"CA"}"#)],
        ))
        .await
        .unwrap(),
    )
    .await;
    assert!(r.body.get("errors").is_none(), "{}", r.body);
    assert_eq!(keys(&r.body["data"]["viewer"]), set(&["login"]));
}

#[tokio::test]
async fn undeclared_or_misused_directives_still_fail_validation() {
    let base = serve(with_directives()).await;
    for (q, message) in [
        // Not declared by the SDL.
        ("{ viewer @nope { login } }", "Unknown directive"),
        // Declared for type-system locations only.
        (
            "{ viewer @key(fields: \"id\") { login } }",
            "Unknown directive",
        ),
        // A variable unused before stripping stays an error.
        (
            "query Q($c: String, $unused: Int) @inContext(country: $c) { viewer { login } }",
            "is not used",
        ),
    ] {
        let r = query(&base, q).await;
        let errors = r.body["errors"].to_string();
        assert!(errors.contains(message), "{q}: {}", r.body);
    }
}

/// A bundle compiled before refine(B3) can carry a name defined twice in
/// one type, which async-graphql's dynamic schema panics on: serving it is
/// now an error.
#[test]
fn duplicate_definitions_in_a_stored_sdl_are_an_error() {
    for sdl in [
        "type Query { a: Int a: String }",
        "type Query { a: Int } extend type Query { a: Int }",
        "type Query { a: Int } interface Node { id: ID id: ID }",
        "type Query { a: Int } interface Node { id: ID } type T implements Node & Node { id: ID }",
        "type Query { a: Int } input In { x: Int } extend input In { x: Int }",
        "type Query { a: Int } type Subscription { s: Int s: Int }",
        "type Query { a: Int } enum E { A B A }",
        "type Query { a: Int } type T { b: Int } union U = T | T",
        "type Query { a(x: Int, x: Int): Int }",
    ] {
        let mut bundle = compile(b"type Query { a: Int }").unwrap();
        bundle.protocol_payload = Some(mb_mcm::ProtocolPayload::Graphql { sdl: sdl.into() });
        let rt = MockRuntime::new(
            "dup",
            Arc::new(bundle),
            Arc::new(Engine::new(None, EngineConfig::default())),
            Arc::new(MemoryStore::new(Duration::from_secs(3600))),
        );
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            graphql::try_router(Arc::new(rt)).map(|_| ())
        }));
        let err = match outcome {
            Ok(Err(e)) => e.to_string(),
            Ok(Ok(())) => panic!("{sdl}: served"),
            Err(_) => panic!("{sdl}: panicked"),
        };
        assert!(err.contains("more than once"), "{sdl}: {err}");
    }
}

// ------------------------------------------------------- batched requests

/// MB-PROTOCOLS-STUB-9: a JSON array of operations is answered with an
/// array of responses, in order, each operation recorded as its own
/// request.
#[tokio::test]
async fn batched_operations_are_answered_with_an_array() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let r = post(
        &base,
        json!([
            {"query": "{ viewer { login } }"},
            {
                "query": "query($o: String!) { repository(owner: $o, name: \"n\") { name } }",
                "variables": {"o": "octocat"},
            },
        ]),
        &[("x-mockingbird-session", "s9")],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["content-type"], "application/json");
    let answers = r.body.as_array().expect("an array");
    assert_eq!(answers.len(), 2, "{}", r.body);
    assert!(
        answers[0]["data"]["viewer"]["login"].is_string(),
        "{}",
        r.body
    );
    assert!(answers[1]["data"].get("repository").is_some(), "{}", r.body);
    assert_eq!(
        answers[0]["extensions"]["mockingbird"]["sources"]["viewer"],
        "fallback"
    );
    assert_eq!(r.headers["x-mockingbird-source"], "fallback");

    let recs = records.wait(2).await;
    assert_eq!(recs.len(), 2, "{recs:?}");
    assert_eq!(recs[0].operation_id.as_deref(), Some("Query.viewer"));
    assert_eq!(recs[1].operation_id.as_deref(), Some("Query.repository"));
    for rec in &recs {
        assert_eq!(rec.status, 200);
        assert_eq!(rec.method, "POST");
        assert_eq!(rec.path, "/graphql");
        assert_eq!(rec.session, "s9");
    }
    assert_eq!(recs[1].request["variables"], json!({"o": "octocat"}));
    // A one-field operation records that field's value, as when sent alone.
    assert!(
        recs[0].response.as_ref().unwrap()["login"].is_string(),
        "{:?}",
        recs[0].response
    );
}

/// Batched operations run in order: a query after a mutation in the same
/// batch sees its write.
#[tokio::test]
async fn batched_operations_run_in_order() {
    let provider = scripted(vec![
        issue("i-1", "Crash on start"),
        issue("i-1", "Something else"),
    ]);
    let base = serve(runtime(Some(provider))).await;
    let r = seeded(
        &base,
        json!([
            {
                "query": "mutation($in: CreateIssueInput!) { createIssue(input: $in) { id title } }",
                "variables": {"in": {"repositoryId": "r-1", "title": "Crash on start"}},
            },
            {"query": "{ issue(id: \"i-1\") { id title } }"},
        ]),
        &[("x-mockingbird-session", "s1")],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let made = &r.body[0]["data"]["createIssue"];
    assert_eq!(made["id"], "i-1", "{}", r.body);
    assert_eq!(r.body[1]["data"]["issue"], *made, "{}", r.body);
}

/// A batch larger than the cap, or an empty one, is a 400 problem,
/// reported once, before anything runs.
#[tokio::test]
async fn batch_size_is_capped() {
    let provider = scripted(vec![]);
    let records = Arc::new(Records::default());
    let mut rt = runtime(Some(provider.clone()));
    rt.recorder = Some(records.clone());
    let base = serve(rt).await;
    let max = graphql::MAX_BATCH_OPERATIONS;

    let over: Vec<Value> = (0..=max)
        .map(|_| json!({"query": "{ viewer { login } }"}))
        .collect();
    let r = post(&base, Value::Array(over), &[]).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.headers["content-type"], "application/problem+json");
    assert_eq!(
        r.body["detail"],
        format!("a batch holds at most {max} operations (got {})", max + 1)
    );
    assert!(provider.requests().is_empty());

    let r = post(&base, json!([]), &[]).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.headers["content-type"], "application/problem+json");
    assert_eq!(r.body["detail"], "a batch holds at least one operation");

    let recs = records.wait(2).await;
    assert_eq!(recs.len(), 2, "{recs:?}");
    assert!(recs.iter().all(|r| r.status == 400), "{recs:?}");

    // At the cap, every operation runs.
    let at: Vec<Value> = (0..max)
        .map(|_| json!({"query": "{ viewer { login } }"}))
        .collect();
    let r = post(&base, Value::Array(at), &[]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body.as_array().map(Vec::len), Some(max));
}

/// Each batched operation is checked on its own: one over the root-field
/// cap, or invalid, answers its own errors while the others run.
#[tokio::test]
async fn each_batched_operation_is_checked_on_its_own() {
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    rt.protocols.graphql_max_root_fields = 1;
    let base = serve(rt).await;
    let r = post(
        &base,
        json!([
            {"query": "{ viewer { login } }"},
            {"query": "{ a: viewer { login } b: viewer { login } }"},
            {"query": "{ nope }"},
        ]),
        &[],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        r.body[0]["data"]["viewer"]["login"].is_string(),
        "{}",
        r.body
    );
    assert_eq!(
        r.body[1],
        json!({"errors": [{
            "message": "too many root fields: 2 (maximum 1)",
            "type": "TOO_MANY_ROOT_FIELDS",
            "extensions": {"code": "TOO_MANY_ROOT_FIELDS"},
        }]})
    );
    assert!(r.body[2]["errors"][0]["message"].is_string(), "{}", r.body);
    assert!(r.body[2]["data"].is_null(), "{}", r.body);
    let statuses: Vec<u16> = records.wait(2).await.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [200, 400], "the invalid query runs no field");
}

/// Chaos decides each batched operation on its own: every one gets its
/// injected error, and the injected latency is waited once (the largest),
/// not summed over the batch.
#[tokio::test]
async fn chaos_applies_to_each_batched_operation() {
    use mb_protocols::{ChaosRuntime, ChaosSpec};
    let records = Arc::new(Records::default());
    let mut rt = runtime(None);
    rt.recorder = Some(records.clone());
    rt.chaos = Some(Arc::new(ChaosRuntime::new(
        ChaosSpec {
            error_rate: 1.0,
            latency_jitter: Some((Duration::from_millis(300), Duration::from_millis(300))),
            drop_stream_rate: 0.0,
        },
        Some(7),
    )));
    let base = serve(rt).await;
    let ops: Vec<Value> = (0..3)
        .map(|_| json!({"query": "{ viewer { login } }"}))
        .collect();
    let started = std::time::Instant::now();
    let r = post(&base, Value::Array(ops), &[]).await;
    let elapsed = started.elapsed();
    assert_eq!(r.status, 200, "{}", r.body);
    let answers = r.body.as_array().expect("an array");
    assert_eq!(answers.len(), 3, "{}", r.body);
    for answer in answers {
        assert_eq!(
            answer["errors"][0]["extensions"]["code"], "UNAVAILABLE",
            "{}",
            r.body
        );
    }
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(850), "{elapsed:?}");
    let recs = records.wait(3).await;
    assert_eq!(recs.len(), 3, "{recs:?}");
    assert!(recs.iter().all(|r| r.status == 503), "{recs:?}");
}

/// A Linear-like schema: noun-first mutations (`issueUpdate`) whose payloads
/// need not select the record, beside verb-first ones, and names a write
/// verb ends that name no record.
const NOUN_FIRST: &str = r#"
type Issue { id: ID! title: String! priority: Int! }
type Comment { id: ID! body: String! }
type Product { id: ID! title: String! }
type ProductVariant { id: ID! title: String! }
type Order { id: ID! status: String! }
type Notification { id: ID! readAt: String }
type Item { id: ID! name: String! }
type Run { id: ID! }
type Search { id: ID! }
type Team { id: ID! name: String! role: String }
input TeamMemberInput { role: String }
type IssuePayload { success: Boolean! issue: Issue }
type CommentPayload { success: Boolean! comment: Comment }
type ProductPayload { product: Product }
type ProductVariantDeletePayload { deletedId: ID product: Product }
type OrderPayload { order: Order }
type NotificationPayload { notification: Notification }
type DeletePayload { success: Boolean! entityId: String deletedId: ID }
input IssueCreateInput { title: String! priority: Int }
input IssueUpdateInput { title: String priority: Int stateId: String }
input CommentCreateInput { body: String! }
type Query {
  issue(id: ID!): Issue
  comment(id: ID!): Comment
  product(id: ID!): Product
  order(id: ID!): Order
  issueUpdate(id: ID!): IssuePayload
  team(id: ID!): Team
}
type Mutation {
  issueCreate(input: IssueCreateInput!): IssuePayload!
  issueUpdate(id: String!, input: IssueUpdateInput!): IssuePayload!
  issuesUpdate(input: IssueUpdateInput!): IssuePayload!
  issueArchive(id: String!): IssuePayload!
  updateIssue(id: String!, input: IssueUpdateInput!): IssuePayload!
  commentCreate(input: CommentCreateInput!): CommentPayload!
  commentDelete(id: String!): DeletePayload!
  productCreate(title: String!): ProductPayload!
  productVariantDelete(id: ID!): ProductVariantDeletePayload!
  orderCreate(status: String!): OrderPayload!
  orderCancel(id: ID!): OrderPayload!
  cancelOrder(id: ID!): OrderPayload!
  notificationMarkRead(id: ID!): NotificationPayload!
  markAsRead(id: ID!): Boolean
  SaveSearch(id: ID!): Boolean
  RunQuery(id: ID!): Boolean
  undoDelete(id: ID!): Boolean
  DryRunDelete(id: ID!): Boolean
  ValidateCreate(id: ID!): Boolean
  PreviewUpdate(id: ID!): Boolean
  CanDelete(id: ID!): Boolean
  isNew(id: ID!): Boolean
  canEdit(id: ID!): Boolean
  onCreate(id: ID!): Boolean
  AfterDelete(id: ID!): Boolean
  itemsToDelete(id: ID!): Boolean
  autoCreate(id: ID!): Boolean
  bulkDelete(id: ID!): Boolean
  issuedelete(id: ID!): Boolean
  Issuedelete(id: ID!): Boolean
  issue_delete(id: ID!): Boolean
  createTeam(name: String!, role: String!): Team
  updateTeamMember(id: ID!, userId: ID!, input: TeamMemberInput!): Team
}
"#;

fn noun_first(provider: Arc<ScriptedProvider>) -> (Arc<ScriptedProvider>, MockRuntime) {
    (provider.clone(), sdl_runtime(NOUN_FIRST, Some(provider)))
}

const ISSUE_READ: &str = "query($id: ID!) { issue(id: $id) { id title priority } }";

/// Creates issue `i-1` ("Crash", priority 3) with `issueCreate`; the first
/// scripted answer is its payload.
async fn create_issue(base: &str, session: &[(&str, &str)]) {
    let created = seeded(
        base,
        json!({"query": "mutation { issueCreate(input: {title: \"Crash\", priority: 3}) { success issue { id title priority } } }"}),
        session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    assert_eq!(created.body["data"]["issueCreate"]["issue"]["id"], "i-1");
}

fn issue_payload() -> Value {
    json!({"__typename": "IssuePayload", "success": true,
           "issue": {"__typename": "Issue", "id": "i-1", "title": "Crash", "priority": 3}})
}

async fn read_issue(base: &str, session: &[(&str, &str)]) -> Answer {
    post(
        base,
        json!({"query": ISSUE_READ, "variables": {"id": "i-1"}}),
        session,
    )
    .await
}

fn noun_first_op<'a>(bundle: &'a Bundle, id: &str) -> &'a mb_mcm::Operation {
    bundle
        .operations
        .iter()
        .find(|o| o.id == id)
        .unwrap_or_else(|| panic!("{id}"))
}

#[test]
fn noun_first_mutations_take_their_kind_from_a_verb_suffix() {
    use mb_mcm::{Effect, OperationKind};
    let bundle = compile(NOUN_FIRST.as_bytes()).unwrap();
    let create = OperationKind::Command(Effect::Create);
    let update = OperationKind::Command(Effect::Update);
    let delete = OperationKind::Command(Effect::Delete);
    for (name, kind, resource) in [
        ("issueCreate", create, "issue"),
        ("issueUpdate", update, "issue"),
        ("issuesUpdate", update, "issue"),
        ("commentDelete", delete, "comment"),
        ("productVariantDelete", delete, "productvariant"),
        // `_` is a word boundary too.
        ("issue_delete", delete, "issue"),
        // Verb-first, as before; a payload with no `id` takes the record
        // the name names.
        ("updateIssue", update, "issue"),
    ] {
        let op = noun_first_op(&bundle, &format!("Mutation.{name}"));
        assert_eq!(op.kind, kind, "{name}");
        assert_eq!(op.resource_type.as_deref(), Some(resource), "{name}");
    }
    // `cancel` prefixes a delete as before, but names no record to delete.
    let cancel = noun_first_op(&bundle, "Mutation.cancelOrder");
    assert_eq!(cancel.kind, delete);
    assert_eq!(cancel.resource_type.as_deref(), Some("orderpayload"));
    // A query is no write, whatever its name (the Mutation guard).
    let query = noun_first_op(&bundle, "Query.issueUpdate");
    assert_eq!(query.kind, OperationKind::Query);
    assert_eq!(query.resource_type.as_deref(), Some("issuepayload"));
}

/// Only create, update and delete end a name, and only after a noun that
/// names a record type exactly: no read verb, no `cancel`, no qualifier.
#[test]
fn a_verb_suffix_after_no_record_gives_no_kind() {
    use mb_mcm::{Effect, OperationKind};
    let bundle = compile(NOUN_FIRST.as_bytes()).unwrap();
    let records = [
        "issue",
        "comment",
        "product",
        "productvariant",
        "order",
        "notification",
        "item",
        "run",
        "search",
    ];
    for name in [
        "orderCancel",
        "notificationMarkRead",
        "markAsRead",
        "SaveSearch",
        "RunQuery",
        "undoDelete",
        "DryRunDelete",
        "ValidateCreate",
        "PreviewUpdate",
        "CanDelete",
        "isNew",
        "canEdit",
        "onCreate",
        "AfterDelete",
        "itemsToDelete",
        "autoCreate",
        "bulkDelete",
        // No word boundary before the verb.
        "issuedelete",
        "Issuedelete",
        "issueArchive",
    ] {
        let op = noun_first_op(&bundle, &format!("Mutation.{name}"));
        assert_eq!(op.kind, OperationKind::Command(Effect::Other), "{name}");
        let resource = op.resource_type.as_deref().unwrap_or_default();
        assert!(!records.contains(&resource), "{name}: {resource}");
    }
}

/// `issueUpdate(id:, input:) { success }` selects no issue, yet the stored
/// issue takes the input's members: a later read from state sees them. The
/// input's `stateId`, no member of an issue, is left out of it.
#[tokio::test]
async fn a_noun_first_update_selecting_no_record_changes_the_stored_one() {
    let store = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let provider = scripted(vec![
        issue_payload(),
        json!({"__typename": "IssuePayload", "success": true}),
    ]);
    let rt = MockRuntime::new(
        "sdl",
        Arc::new(compile(NOUN_FIRST.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        store.clone(),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    create_issue(&base, &session).await;

    let updated = post(
        &base,
        json!({"query": "mutation { issueUpdate(id: \"i-1\", input: {priority: 1, stateId: \"st-9\"}) { success } }"}),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    assert_eq!(updated.body["data"]["issueUpdate"]["success"], true);

    let read = read_issue(&base, &session).await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["issue"],
        json!({"id": "i-1", "title": "Crash", "priority": 1})
    );
    assert_eq!(provider.requests().len(), 2);
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "sdl".into(),
        session: "s1".into(),
    };
    let held = mb_state::StateStore::list(store.as_ref(), &key, "issue", 10)
        .await
        .unwrap();
    assert_eq!(held.len(), 1);
    assert!(held[0].data.get("stateId").is_none(), "{:?}", held[0].data);
}

/// When the payload does select the issue, the input still wins over what
/// the answer made up.
#[tokio::test]
async fn an_update_by_id_keeps_its_input_over_the_answer() {
    let (_, rt) = noun_first(scripted(vec![
        issue_payload(),
        json!({"__typename": "IssuePayload", "success": true,
               "issue": {"__typename": "Issue", "id": "i-1", "title": "Crash", "priority": 4}}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    create_issue(&base, &session).await;
    let updated = post(
        &base,
        json!({"query": "mutation { issueUpdate(id: \"i-1\", input: {priority: 1}) { success issue { id priority } } }"}),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = read_issue(&base, &session).await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["issue"]["priority"], 1);
}

/// `commentDelete(id:) { success }` removes the stored comment and leaves a
/// delete marker, as a REST delete does: a later read answers `null` and an
/// error, and is not generated back.
#[tokio::test]
async fn a_noun_first_delete_removes_the_stored_record() {
    let (provider, rt) = noun_first(scripted(vec![
        json!({"__typename": "CommentPayload", "success": true,
               "comment": {"__typename": "Comment", "id": "c-1", "body": "Hi"}}),
        json!({"__typename": "Comment", "id": "c-1", "body": "Made up"}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let read_comment = json!({"query": "query($id: ID!) { comment(id: $id) { id body } }", "variables": {"id": "c-1"}});
    let created = seeded(
        &base,
        json!({"query": "mutation { commentCreate(input: {body: \"Hi\"}) { success comment { id body } } }"}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let before = post(&base, read_comment.clone(), &session).await;
    assert_eq!(
        before.headers["x-mockingbird-source"], "state",
        "{}",
        before.body
    );

    let deleted = post(
        &base,
        json!({"query": "mutation { commentDelete(id: \"c-1\") { success } }"}),
        &session,
    )
    .await;
    assert!(deleted.body.get("errors").is_none(), "{}", deleted.body);
    let after = post(&base, read_comment.clone(), &session).await;
    assert_eq!(after.body["data"]["comment"], Value::Null, "{}", after.body);
    assert!(
        after.body["errors"][0]["message"].is_string(),
        "{}",
        after.body
    );
    // The executor deleted it: no generation.
    assert_eq!(provider.requests().len(), 1);
    // Another session never deleted it: its read is generated.
    let other = post(&base, read_comment, &[("x-mockingbird-session", "s2")]).await;
    assert_eq!(
        other.body["data"]["comment"]["body"], "Made up",
        "{}",
        other.body
    );
    assert_eq!(provider.requests().len(), 2);
}

/// A read by `id` of a record the session deleted answers `null` with no error under
/// `unknown_ids: null`, and `null` with a `NOT_FOUND` (its `type` too) under `404`.
#[tokio::test]
async fn a_deleted_record_read_by_id_is_null_alone_under_null() {
    for unknown_ids in [
        mb_protocols::UnknownIds::Null,
        mb_protocols::UnknownIds::NotFound,
    ] {
        let (_, mut rt) = noun_first(scripted(vec![json!({
            "__typename": "CommentPayload", "success": true,
            "comment": {"__typename": "Comment", "id": "c-1", "body": "Hi"}
        })]));
        rt.unknown_ids = unknown_ids;
        let base = serve(rt).await;
        let session = [("x-mockingbird-session", "s1")];
        let created = seeded(
            &base,
            json!({"query": "mutation { commentCreate(input: {body: \"Hi\"}) { success comment { id body } } }"}),
            &session,
        )
        .await;
        assert!(created.body.get("errors").is_none(), "{}", created.body);
        let deleted = post(
            &base,
            json!({"query": "mutation { commentDelete(id: \"c-1\") { success } }"}),
            &session,
        )
        .await;
        assert!(deleted.body.get("errors").is_none(), "{}", deleted.body);
        let after = post(
            &base,
            json!({"query": "{ comment(id: \"c-1\") { id body } }"}),
            &session,
        )
        .await;
        assert_eq!(after.body["data"]["comment"], Value::Null, "{}", after.body);
        if unknown_ids == mb_protocols::UnknownIds::Null {
            assert!(after.body.get("errors").is_none(), "{}", after.body);
        } else {
            let error = &after.body["errors"][0];
            assert_eq!(error["type"], "NOT_FOUND", "{}", after.body);
            assert_eq!(error["extensions"]["code"], "NOT_FOUND", "{}", after.body);
            assert_eq!(error["path"], json!(["comment"]), "{}", after.body);
        }
    }
}

/// A generated delete whose payload names another id leaves no marker: the
/// record is gone from the store, and a later read is generated, not refused.
/// (The seed keeps the delete off the executor, whose own answer is final.)
#[tokio::test]
async fn a_delete_whose_payload_contradicts_it_leaves_no_marker() {
    let (provider, rt) = noun_first(scripted(vec![
        json!({"__typename": "CommentPayload", "success": true,
               "comment": {"__typename": "Comment", "id": "c-1", "body": "Hi"}}),
        json!({"__typename": "DeletePayload", "success": true, "deletedId": "c-9"}),
        json!({"__typename": "Comment", "id": "c-1", "body": "Still here"}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    seeded(
        &base,
        json!({"query": "mutation { commentCreate(input: {body: \"Hi\"}) { success comment { id body } } }"}),
        &session,
    )
    .await;
    post(
        &base,
        json!({"query": "mutation { commentDelete(id: \"c-1\") { success deletedId } }"}),
        &[("x-mockingbird-session", "s1"), ("x-mockingbird-seed", "7")],
    )
    .await;
    let read = post(
        &base,
        json!({"query": "query($id: ID!) { comment(id: $id) { id body } }", "variables": {"id": "c-1"}}),
        &session,
    )
    .await;
    assert_eq!(
        read.body["data"]["comment"]["body"], "Still here",
        "{}",
        read.body
    );
    assert_eq!(provider.requests().len(), 3);
}

/// `productVariantDelete(id: "1")` deletes a variant: the stored product
/// `1` its payload holds stays.
#[tokio::test]
async fn a_delete_by_id_leaves_its_payload_s_parent() {
    let (_, rt) = noun_first(scripted(vec![
        json!({"__typename": "ProductPayload",
               "product": {"__typename": "Product", "id": "1", "title": "Tee"}}),
        json!({"__typename": "ProductVariantDeletePayload", "deletedId": "1"}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({"query": "mutation { productCreate(title: \"Tee\") { product { id title } } }"}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let deleted = post(
        &base,
        json!({"query": "mutation { productVariantDelete(id: \"1\") { deletedId } }"}),
        &session,
    )
    .await;
    assert!(deleted.body.get("errors").is_none(), "{}", deleted.body);
    let read = post(
        &base,
        json!({"query": "{ product(id: \"1\") { id title } }"}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["product"]["title"], "Tee");
}

/// A cancel keeps the record: neither `orderCancel` nor `cancelOrder`
/// removes the stored order.
#[tokio::test]
async fn a_cancel_keeps_the_stored_record() {
    let order = |status: &str| {
        json!({"__typename": "OrderPayload",
               "order": {"__typename": "Order", "id": "o-1", "status": status}})
    };
    let (_, rt) = noun_first(scripted(vec![
        order("open"),
        order("cancelled"),
        order("cancelled"),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = post(
        &base,
        json!({"query": "mutation { orderCreate(status: \"open\") { order { id status } } }"}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    for q in [
        "mutation { orderCancel(id: \"o-1\") { order { id status } } }",
        "mutation { cancelOrder(id: \"o-1\") { order { id status } } }",
    ] {
        let answer = post(&base, json!({"query": q}), &session).await;
        assert!(answer.body.get("errors").is_none(), "{}", answer.body);
        let read = post(
            &base,
            json!({"query": "{ order(id: \"o-1\") { id status } }"}),
            &session,
        )
        .await;
        assert_eq!(
            read.headers["x-mockingbird-source"], "state",
            "{q}: {}",
            read.body
        );
    }
}

/// `notificationMarkRead` is a write, not a read: a repeat is generated
/// again, never answered from the cache.
#[tokio::test]
async fn a_read_verb_ending_a_mutation_is_no_query() {
    let payload = json!({"__typename": "NotificationPayload",
                         "notification": {"__typename": "Notification", "id": "n-1", "readAt": "2026-11-04T00:00:00Z"}});
    let (provider, rt) = noun_first(scripted(vec![payload.clone(), payload]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let q = json!({"query": "mutation { notificationMarkRead(id: \"n-1\") { notification { id readAt } } }"});
    for _ in 0..2 {
        let answer = post(&base, q.clone(), &session).await;
        assert!(answer.body.get("errors").is_none(), "{}", answer.body);
        assert_ne!(answer.headers["x-mockingbird-source"], "cache");
    }
    assert_eq!(provider.requests().len(), 2);
}

/// A mutation naming no record by `id` (`issuesUpdate(input:)`), and an
/// action (`issueArchive`), leave the stored issue as it was.
#[tokio::test]
async fn a_mutation_with_no_id_argument_changes_nothing() {
    let (_, rt) = noun_first(scripted(vec![
        issue_payload(),
        json!({"__typename": "IssuePayload", "success": true}),
        json!({"__typename": "IssuePayload", "success": true}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    create_issue(&base, &session).await;
    for q in [
        "mutation { issuesUpdate(input: {priority: 1, title: \"Other\"}) { success } }",
        "mutation { issueArchive(id: \"i-1\") { success } }",
    ] {
        let answer = post(&base, json!({"query": q}), &session).await;
        assert!(answer.body.get("errors").is_none(), "{}", answer.body);
    }
    let read = read_issue(&base, &session).await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["issue"],
        json!({"id": "i-1", "title": "Crash", "priority": 3})
    );
}

/// A verb-first update (`updateIssue`) acts by its `id` the same way.
#[tokio::test]
async fn a_verb_first_update_by_id_changes_the_stored_record() {
    let (_, rt) = noun_first(scripted(vec![
        issue_payload(),
        json!({"__typename": "IssuePayload", "success": true}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    create_issue(&base, &session).await;
    let updated = post(
        &base,
        json!({"query": "mutation { updateIssue(id: \"i-1\", input: {title: \"Renamed\"}) { success } }"}),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = read_issue(&base, &session).await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["issue"],
        json!({"id": "i-1", "title": "Renamed", "priority": 3})
    );
}

/// A verb-first update returning a record its name does not name
/// (`updateTeamMember` answers the `Team`) writes no input onto that
/// record: the team keeps its own `role`.
#[tokio::test]
async fn an_update_writes_by_id_only_the_record_its_name_names() {
    let team =
        |role: &str| json!({"__typename": "Team", "id": "t-1", "name": "Core", "role": role});
    let (_, rt) = noun_first(scripted(vec![
        team("team"),
        json!({"__typename": "Team", "id": "t-1"}),
    ]));
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({"query": "mutation { createTeam(name: \"Core\", role: \"team\") { id name role } }"}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let updated = post(
        &base,
        json!({"query": "mutation { updateTeamMember(id: \"t-1\", userId: \"u-1\", input: {role: \"admin\"}) { id } }"}),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = post(
        &base,
        json!({"query": "{ team(id: \"t-1\") { id name role } }"}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["team"]["role"], "team", "{}", read.body);
}

/// An update whose payload's one keyed object is a record its name does not
/// name (`updateTeamMember` answering a `TeamMemberPayload { team }`) writes
/// no input onto it: the team keeps its own `role`.
#[tokio::test]
async fn a_payload_s_record_the_name_does_not_name_is_not_updated() {
    const SDL: &str = r#"
type Team { id: ID! name: String! role: String }
type TeamMemberPayload { team: Team }
input TeamMemberInput { role: String }
type Query { team(id: ID!): Team }
type Mutation {
  createTeam(name: String!, role: String!): Team
  updateTeamMember(id: ID!, input: TeamMemberInput!): TeamMemberPayload!
}
"#;
    let provider = scripted(vec![
        json!({"__typename": "Team", "id": "t-1", "name": "Core", "role": "team"}),
        json!({"__typename": "TeamMemberPayload"}),
    ]);
    let base = serve(sdl_runtime(SDL, Some(provider))).await;
    let session = [("x-mockingbird-session", "s1")];
    let created = seeded(
        &base,
        json!({"query": "mutation { createTeam(name: \"Core\", role: \"team\") { id name role } }"}),
        &session,
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let updated = post(
        &base,
        json!({"query": "mutation { updateTeamMember(id: \"t-1\", input: {role: \"admin\"}) { __typename } }"}),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = post(
        &base,
        json!({"query": "{ team(id: \"t-1\") { id name role } }"}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(read.body["data"]["team"]["role"], "team", "{}", read.body);
}

const PAYLOAD_LISTS: &str = r#"
type MoneyV2 { amount: String! currencyCode: String! }
type CartCost { totalAmount: MoneyV2! }
type CartLine { id: ID! quantity: Int! }
type Cart { id: ID! checkoutUrl: String! totalQuantity: Int! cost: CartCost! lines: [CartLine!]! }
type CartUserError { field: [String!] message: String! }
type CartWarning { message: String! }
type CartCreatePayload { cart: Cart userErrors: [CartUserError!]! warnings: [CartWarning!]! }
input CartInput { note: String }
type Query { cart(id: ID!): Cart }
type Mutation { cartCreate(input: CartInput): CartCreatePayload }
"#;

/// A create whose payload holds lists beside the record (`userErrors`,
/// `warnings`) is answered by the executor, the lists empty: a success
/// reports no errors.
#[tokio::test]
async fn a_create_payload_with_error_lists_is_rendered_locally() {
    let provider = scripted(vec![json!({
        "checkoutUrl": "https://shop/c/1", "totalQuantity": 0,
        "cost": {"__typename": "CartCost", "totalAmount": {"__typename": "MoneyV2", "amount": "0.00", "currencyCode": "USD"}}, "lines": []
    })]);
    let rt = MockRuntime::new(
        "shop",
        Arc::new(compile(PAYLOAD_LISTS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    let base = serve(rt).await;
    let created = post(
        &base,
        json!({"query": "mutation { cartCreate { cart { id totalQuantity lines { id } } userErrors { message } warnings { message } } }"}),
        &[],
    )
    .await;
    assert!(created.body.get("errors").is_none(), "{}", created.body);
    let payload = &created.body["data"]["cartCreate"];
    assert_eq!(payload["userErrors"], json!([]), "{payload}");
    assert_eq!(payload["warnings"], json!([]), "{payload}");
    assert_ne!(created.headers["x-mockingbird-source"], "llm", "{payload}");
}

const CART_LINES: &str = r#"
type CartLine { id: ID! quantity: Int! }
type Cart { id: ID! totalQuantity: Int! lines: [CartLine!]! }
type CartLinesUpdatePayload { cart: Cart }
input CartLineUpdateInput { id: ID! quantity: Int }
type Query { cart(id: ID!): Cart }
type Mutation { cartLinesUpdate(cartId: ID!, lines: [CartLineUpdateInput!]!): CartLinesUpdatePayload }
"#;

/// An effect on a line held inside the cart an action acts on changes that line in
/// the stored cart, so the cart's lines and its totals agree.
#[tokio::test]
async fn an_effect_on_a_line_inside_the_target_cart_changes_it_there() {
    let cart = "gid://shopify/Cart/c1";
    let line = "gid://shopify/CartLine/1";
    let provider = scripted(vec![json!({
        "response": {"__typename": "CartLinesUpdatePayload"},
        "effects": [
            {"type": "cartline", "id": line, "set": {"quantity": 3}},
            {"type": "cart", "id": cart, "set": {"totalQuantity": 3}},
        ],
    })]);
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let rt = MockRuntime::new(
        "shop",
        Arc::new(compile(CART_LINES.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        state.clone(),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "shop".into(),
        session: "s1".into(),
    };
    let held = mb_state::StoredResource {
        resource_type: "cart".into(),
        id: cart.into(),
        data: json!({"__typename": "Cart", "id": cart, "totalQuantity": 1,
                     "lines": [{"__typename": "CartLine", "id": line, "quantity": 1}]}),
    };
    mb_state::StateStore::upsert(state.as_ref(), &key, held)
        .await
        .unwrap();
    let updated = post(
        &base,
        json!({
            "query": "mutation($c: ID!, $l: [CartLineUpdateInput!]!) { cartLinesUpdate(cartId: $c, lines: $l) { cart { totalQuantity lines { id quantity } } } }",
            "variables": {"c": cart, "l": [{"id": line, "quantity": 3}]},
        }),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = post(
        &base,
        json!({"query": "query($c: ID!) { cart(id: $c) { totalQuantity lines { id quantity } } }", "variables": {"c": cart}}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["cart"]["totalQuantity"], 3,
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["cart"]["lines"][0]["quantity"], 3,
        "{}",
        read.body
    );
}

const PRODUCTS: &str = r#"
type Product { id: ID! handle: String! title: String! }
type ProductEdge { node: Product! }
type ProductConnection { edges: [ProductEdge!]! }
type Query { product(id: ID, handle: String): Product products(first: Int): ProductConnection! }
"#;

/// A read whose target is a member other than the record's key (`product(handle:)`,
/// described `target: {member: handle}`) keeps the answer's own id, sets the member,
/// and a second read by that member is served from the record stored under its id.
#[tokio::test]
async fn a_read_by_another_member_than_the_key_keeps_the_id_and_finds_the_record() {
    let provider = scripted(vec![json!({
        "__typename": "Product", "id": "gid://shopify/Product/7", "handle": "other", "title": "Fern Tee"
    })]);
    let mut bundle = compile(PRODUCTS.as_bytes()).unwrap();
    let product = bundle
        .operations
        .iter_mut()
        .find(|o| o.id == "Query.product")
        .unwrap();
    // What the world description's `target: {member: handle}` sets.
    product.identity.as_mut().unwrap().input_field = Some("handle".into());
    let rt = MockRuntime::new(
        "shop",
        Arc::new(bundle),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let q = json!({"query": r#"{ product(handle: "fern-tee") { id handle title } }"#});
    let first = post(&base, q.clone(), &session).await;
    let read = &first.body["data"]["product"];
    assert_eq!(read["id"], "gid://shopify/Product/7", "{}", first.body);
    assert_eq!(read["handle"], "fern-tee", "{}", first.body);
    let second = post(&base, q, &session).await;
    assert_eq!(
        second.headers["x-mockingbird-source"], "state",
        "{}",
        second.body
    );
    assert_eq!(second.body["data"]["product"], *read);
    assert_eq!(provider.requests().len(), 1);
}

const USERS: &str = r#"
type Count { totalCount: Int! }
type User { id: ID! login: String! name: String followers: Count! }
type Query { user(login: String!): User }
"#;

/// A root read with no id argument looks its record up by the argument naming a
/// member (`user(login:)`), with no world: a repeat is answered from state, and a read
/// selecting more keeps what the session holds.
#[tokio::test]
async fn a_read_by_a_lookup_argument_is_answered_from_state() {
    let provider = scripted(vec![
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "The Octocat"}),
        // Generated again for the wider selection, under what the session holds.
        json!({"__typename": "User", "id": "U_9", "login": "octocat", "name": "Someone Else", "followers": {"__typename": "Count", "totalCount": 12}}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(USERS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let first = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { id login name } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        first.body["data"]["user"]["name"], "The Octocat",
        "{}",
        first.body
    );
    // Other variables, the same record: no cache hit, no model call.
    let again = post(
        &base,
        json!({"query": r#"query($l: String!) { user(login: $l) { name login } }"#, "variables": {"l": "octocat"}}),
        &session,
    )
    .await;
    assert_eq!(
        again.headers["x-mockingbird-source"], "state",
        "{}",
        again.body
    );
    assert_eq!(
        again.body["data"]["user"]["name"], "The Octocat",
        "{}",
        again.body
    );
    assert_eq!(provider.requests().len(), 1);
    // More fields: what is held stays.
    let more = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { id name followers { totalCount } } }"#}),
        &session,
    )
    .await;
    let user = &more.body["data"]["user"];
    assert_eq!(user["id"], "U_1", "{}", more.body);
    assert_eq!(user["name"], "The Octocat", "{}", more.body);
    assert_eq!(user["followers"]["totalCount"], 12, "{}", more.body);
    assert_eq!(provider.requests().len(), 2);
}

/// A read by a lookup argument that selects neither the key nor the member still
/// stores the record under its own id with the argument's value, never the value as
/// its id.
#[tokio::test]
async fn a_lookup_read_not_selecting_the_member_keeps_its_own_id() {
    let provider = scripted(vec![
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "The Octocat"}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(USERS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let first = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { name } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        first.body["data"]["user"],
        json!({"name": "The Octocat"}),
        "{}",
        first.body
    );
    let again = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { id login name } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        again.headers["x-mockingbird-source"], "state",
        "{}",
        again.body
    );
    assert_eq!(
        again.body["data"]["user"],
        json!({"id": "U_1", "login": "octocat", "name": "The Octocat"}),
        "{}",
        again.body
    );
    assert_eq!(provider.requests().len(), 1);
}

const OWNERS_REPOS: &str = r#"
type Lang { name: String! }
type LangConn { nodes: [Lang!]! }
type Repo { id: ID! name: String! stars: Int! languages(first: Int): LangConn }
type RepoConn { nodes: [Repo!]! }
type User { id: ID! login: String! name: String repositories(first: Int): RepoConn! }
type Query { user(login: String!): User }
"#;

/// A second read of a held record selecting more below a member the first read
/// answered (the stats card, then the top-langs card) gets those fields, not nulls.
#[tokio::test]
async fn a_lookup_read_selecting_more_below_a_held_member_gets_it() {
    let provider = scripted(vec![
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "The Octocat",
               "repositories": {"__typename": "RepoConn", "nodes": [
                   {"__typename": "Repo", "id": "R_1", "name": "hello", "stars": 3}]}}),
        json!({"__typename": "User", "id": "U_1", "login": "octocat",
               "repositories": {"__typename": "RepoConn", "nodes": [
                   {"__typename": "Repo", "id": "R_1", "name": "hello",
                    "languages": {"__typename": "LangConn", "nodes": [{"__typename": "Lang", "name": "Rust"}]}}]}}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(OWNERS_REPOS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let stats = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { name repositories(first: 100) { nodes { name stars } } } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        stats.body["data"]["user"]["repositories"]["nodes"][0]["stars"], 3,
        "{}",
        stats.body
    );
    let langs = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { repositories(first: 100) { nodes { name languages(first: 10) { nodes { name } } } } } }"#}),
        &session,
    )
    .await;
    let node = &langs.body["data"]["user"]["repositories"]["nodes"][0];
    assert_eq!(
        node["languages"]["nodes"][0]["name"], "Rust",
        "{}",
        langs.body
    );
}

/// The same with aliases, in the other order: a read that stored the languages, then an
/// aliased one asking for the stars keeps both.
#[tokio::test]
async fn an_aliased_lookup_read_selecting_more_below_a_held_member_gets_it() {
    let provider = scripted(vec![
        json!({"__typename": "User", "id": "U_1", "login": "octocat",
               "repositories": {"__typename": "RepoConn", "nodes": [
                   {"__typename": "Repo", "id": "R_1", "name": "hello",
                    "languages": {"__typename": "LangConn", "nodes": [{"__typename": "Lang", "name": "Rust"}]}}]}}),
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "who": "The Octocat",
               "repos": {"__typename": "RepoConn", "nodes": [
                   {"__typename": "Repo", "id": "R_1", "name": "hello", "stars": 3}]}}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(OWNERS_REPOS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { repositories(first: 100) { nodes { name languages(first: 10) { nodes { name } } } } } }"#}),
        &session,
    )
    .await;
    let stats = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { who: name repos: repositories(first: 100) { nodes { name stars } } } }"#}),
        &session,
    )
    .await;
    let user = &stats.body["data"]["user"];
    assert_eq!(user["who"], "The Octocat", "{}", stats.body);
    assert_eq!(user["repos"]["nodes"][0]["stars"], 3, "{}", stats.body);
    assert_eq!(user["repos"]["nodes"][0]["name"], "hello", "{}", stats.body);
}

/// A type with no `id` read by a lookup argument is stored under that member's value,
/// so a later read by it is answered from state.
#[tokio::test]
async fn a_type_with_no_id_is_kept_by_its_lookup_member() {
    let sdl = "type User { login: String! name: String } type Query { user(login: String!): User }";
    let provider = scripted(vec![
        json!({"__typename": "User", "login": "octocat", "name": "The Octocat"}),
        json!({"__typename": "User", "login": "hubot", "name": "Hubot"}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(sdl.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let read =
        |login: &str| json!({"query": format!(r#"{{ user(login: "{login}") {{ name login }} }}"#)});
    let first = post(&base, read("octocat"), &session).await;
    assert_eq!(
        first.body["data"]["user"]["name"], "The Octocat",
        "{}",
        first.body
    );
    let other = post(&base, read("hubot"), &session).await;
    assert_eq!(
        other.body["data"]["user"]["name"], "Hubot",
        "{}",
        other.body
    );
    let again = post(
        &base,
        json!({"query": r#"{ user(login: "octocat") { login name } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        again.headers["x-mockingbird-source"], "state",
        "{}",
        again.body
    );
    assert_eq!(
        again.body["data"]["user"]["name"], "The Octocat",
        "{}",
        again.body
    );
    assert_eq!(provider.requests().len(), 2);
}

/// A nested lookup answers the value it was asked for, whatever the model drew, and
/// a lookup by a value of another type, a list and an unselected member stay as drawn.
#[tokio::test]
async fn a_nested_lookup_answers_its_argument() {
    const SDL: &str = r#"
type Repo { id: ID! name: String! stars: Int! }
type User { id: ID! login: String! repository(name: String!): Repo repositories(name: String): [Repo!]! }
type Query { user(login: String!): User }
"#;
    let provider = scripted(vec![
        json!({"__typename": "User", "id": "U_1", "login": "torvalds",
        "repository": {"__typename": "Repo", "id": "R_1", "name": "alpha", "stars": 3},
        "repositories": [{"__typename": "Repo", "id": "R_2", "name": "beta", "stars": 1}],
        "other": {"__typename": "Repo", "id": "R_3", "stars": 5}}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(SDL.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let read = post(
        &base,
        json!({"query": r#"{ user(login: "torvalds") { login repository(name: "linux") { id name stars }
            repositories(name: "linux") { name } other: repository(name: "git") { stars } } }"#}),
        &[("x-mockingbird-session", "s1")],
    )
    .await;
    let user = &read.body["data"]["user"];
    assert_eq!(user["repository"]["name"], "linux", "{}", read.body);
    assert_eq!(user["repository"]["stars"], 3, "{}", read.body);
    // A list is not a lookup: its items are never renamed (the filter drops `beta`).
    let listed = user["repositories"].as_array().unwrap();
    assert!(listed.iter().all(|r| r["name"] != "linux"), "{}", read.body);
    assert_eq!(user["other"]["stars"], 5, "{}", read.body);
}

/// A root field looked up by two of its own values (`repository(owner:, name:)`)
/// answers the values it was asked for, whatever the model drew (the persona's other
/// repository); the record is stored under them, so the same lookup again finds it,
/// and an argument naming a member of another kind (`owner`, an object) stays as
/// drawn.
#[tokio::test]
async fn a_root_lookup_by_two_arguments_answers_them() {
    const SDL: &str = r#"
type Owner { login: String! }
type Repo { id: ID! name: String! owner: Owner! stars: Int! }
type Query { repository(owner: String!, name: String!): Repo }
"#;
    let provider = scripted(vec![
        json!({"__typename": "Repo", "id": "R_1", "name": "trellis",
        "owner": {"__typename": "Owner", "login": "acme"}, "stars": 3}),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(SDL.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let query = |selected: &str| json!({"query": format!(r#"{{ repository(owner: "acme", name: "sprocket") {{ {selected} }} }}"#)});
    let read = post(
        &base,
        query("id name owner { login }"),
        &[("x-mockingbird-session", "s1")],
    )
    .await;
    let repo = &read.body["data"]["repository"];
    assert_eq!(repo["name"], "sprocket", "{}", read.body);
    assert_eq!(repo["owner"]["login"], "acme", "{}", read.body);
    // Asked again: the record held under it answers.
    let again = post(
        &base,
        query("id owner { login }"),
        &[("x-mockingbird-session", "s1")],
    )
    .await;
    assert_eq!(
        again.body["data"]["repository"]["id"], repo["id"],
        "{}",
        again.body
    );
}

/// A parent read once does not answer a later lookup of another value with the record
/// it held (aliased or not), and a lookup answered `null` stays `null`.
#[tokio::test]
async fn a_held_parent_does_not_answer_another_lookup() {
    const SDL: &str = r#"
type Repo { id: ID! name: String! stars: Int! }
type User { id: ID! login: String! repository(name: String!): Repo }
type Query { user(login: String!): User }
"#;
    let user = |extra: Value| {
        let mut u = json!({"__typename": "User", "id": "U_1", "login": "t"});
        u.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        u
    };
    let repo = |id: &str, name: &str, stars: u32| json!({"__typename": "Repo", "id": id, "name": name, "stars": stars});
    let provider = scripted(vec![
        user(json!({"repository": repo("R_1", "git", 1)})),
        user(json!({"r": {"__typename": "Repo", "n": "alpha", "stars": 9}})),
        user(json!({"repository": repo("R_3", "beta", 7)})),
        user(json!({"repository": null})),
    ]);
    let base = serve(MockRuntime::new(
        "gh",
        Arc::new(compile(SDL.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let q = |body: &str| json!({"query": format!(r#"{{ user(login: "t") {{ {body} }} }}"#)});
    let git = post(
        &base,
        q(r#"repository(name: "git") { id name stars }"#),
        &session,
    )
    .await;
    assert_eq!(
        git.body["data"]["user"]["repository"]["name"], "git",
        "{}",
        git.body
    );
    let aliased = post(
        &base,
        q(r#"r: repository(name: "linux") { n: name stars }"#),
        &session,
    )
    .await;
    let r = &aliased.body["data"]["user"]["r"];
    assert_eq!(r["n"], "linux", "{}", aliased.body);
    assert_eq!(r["stars"], 9, "{}", aliased.body);
    let plain = post(
        &base,
        q(r#"repository(name: "curl") { name stars }"#),
        &session,
    )
    .await;
    let r = &plain.body["data"]["user"]["repository"];
    assert_eq!(r["name"], "curl", "{}", plain.body);
    assert_eq!(r["stars"], 7, "{}", plain.body);
    let none = post(&base, q(r#"repository(name: "nope") { name }"#), &session).await;
    assert!(
        none.body["data"]["user"]["repository"].is_null(),
        "{}",
        none.body
    );
}

const VARIANTS: &str = r#"
type ProductVariant { id: ID! title: String! product: Product }
type Product { id: ID! handle: String! title: String! variants: [ProductVariant!]! }
type Collection { id: ID! handle: String! products: [Product!]! }
type Query { collection(handle: String): Collection product(handle: String): Product }
"#;

/// A generated record reusing another record's id, in the same answer or held by the
/// session, gets a new id in the same shape; the same record shown twice keeps its id.
#[tokio::test]
async fn a_generated_record_reusing_another_records_id_gets_its_own() {
    let reused = "gid://shopify/ProductVariant/44123456789013";
    let variant =
        |title: &str| json!({"__typename": "ProductVariant", "id": reused, "title": title});
    let product = |id: &str, handle: &str, v: Value| json!({"__typename": "Product", "id": id, "handle": handle, "title": handle, "variants": [v]});
    let provider = scripted(vec![
        // One answer: two products whose variants share an id, and the first again.
        json!({"__typename": "Collection", "id": "gid://shopify/Collection/1", "handle": "apparel", "products": [
            product("gid://shopify/Product/1", "hoodie", variant("L")),
            product("gid://shopify/Product/2", "tee", variant("M")),
            product("gid://shopify/Product/1", "hoodie", variant("L")),
        ]}),
        // A later answer reusing the id the session now holds for the hoodie's L.
        product("gid://shopify/Product/3", "cap", variant("One size")),
        // A product read by handle under the hoodie's id, its variant under the
        // hoodie's variant id and with the same title.
        product("gid://shopify/Product/1", "fern-tee", variant("L")),
    ]);
    let mut bundle = compile(VARIANTS.as_bytes()).unwrap();
    let by_handle = bundle
        .operations
        .iter_mut()
        .find(|o| o.id == "Query.product")
        .unwrap();
    // What the world description's `target: {member: handle}` sets.
    by_handle.identity.as_mut().unwrap().input_field = Some("handle".into());
    let base = serve(MockRuntime::new(
        "shop",
        Arc::new(bundle),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let listed = post(
        &base,
        json!({"query": r#"{ collection(handle: "apparel") { id handle products { id handle title variants { id title } } } }"#}),
        &session,
    )
    .await;
    let products = &listed.body["data"]["collection"]["products"];
    let ids: Vec<&str> = (0..3)
        .map(|i| products[i]["variants"][0]["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids[0], reused, "{}", listed.body);
    assert_ne!(ids[1], reused, "{}", listed.body);
    assert!(
        ids[1].starts_with("gid://shopify/ProductVariant/"),
        "{}",
        ids[1]
    );
    assert_eq!(
        ids[2], reused,
        "the same record keeps its id: {}",
        listed.body
    );

    let cap = post(
        &base,
        json!({"query": r#"{ product(handle: "cap") { id variants { id title } } }"#}),
        &session,
    )
    .await;
    let cap_variant = cap.body["data"]["product"]["variants"][0]["id"]
        .as_str()
        .unwrap();
    assert_ne!(cap_variant, reused, "{}", cap.body);
    assert_ne!(cap_variant, ids[1], "{}", cap.body);

    let tee = post(
        &base,
        json!({"query": r#"{ product(handle: "fern-tee") { id handle variants { id title } } }"#}),
        &session,
    )
    .await;
    let tee = &tee.body["data"]["product"];
    assert_ne!(tee["id"], "gid://shopify/Product/1", "{tee}");
    assert!(
        tee["id"]
            .as_str()
            .unwrap()
            .starts_with("gid://shopify/Product/"),
        "{tee}"
    );
    assert_ne!(tee["variants"][0]["id"], reused, "{tee}");
}

const CART_EDGES: &str = r#"
type CartLine { id: ID! quantity: Int! }
type CartLineEdge { node: CartLine! }
type CartLineConnection { edges: [CartLineEdge!]! }
type Cart { id: ID! totalQuantity: Int! lines(first: Int): CartLineConnection! }
type CartLinesUpdatePayload { cart: Cart }
input CartLineUpdateInput { id: ID! quantity: Int }
type Query { cart(id: ID!): Cart }
type Mutation { cartLinesUpdate(cartId: ID!, lines: [CartLineUpdateInput!]!): CartLinesUpdatePayload }
"#;

/// The same, with the cart's lines in a connection (`lines.edges[].node`) and an answer
/// that contradicts the effect: the effect's value stands, and the rest of the answer
/// (a line state did not hold) is kept.
#[tokio::test]
async fn an_effect_on_a_line_in_a_connection_inside_the_target_cart_changes_it_there() {
    let cart = "gid://shopify/Cart/c1";
    let line = "gid://shopify/CartLine/1";
    let edges = |q: u32| json!({"__typename": "CartLineConnection", "edges": [{"__typename": "CartLineEdge", "node": {"__typename": "CartLine", "id": line, "quantity": q}}]});
    let provider = scripted(vec![json!({
        // The answer also holds a line state does not (`l2`), which must stay.
        "response": {"__typename": "CartLinesUpdatePayload", "cart": {"__typename": "Cart", "id": cart, "totalQuantity": 4, "lines": {
            "__typename": "CartLineConnection", "edges": [
                {"__typename": "CartLineEdge", "node": {"__typename": "CartLine", "id": line, "quantity": 1}},
                {"__typename": "CartLineEdge", "node": {"__typename": "CartLine", "id": "l2", "quantity": 1}},
            ]}}},
        "effects": [
            {"type": "cart", "id": cart, "set": {"totalQuantity": 3}},
            {"type": "cartline", "id": line, "set": {"quantity": 3}},
        ],
    })]);
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let rt = MockRuntime::new(
        "shop",
        Arc::new(compile(CART_EDGES.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        state.clone(),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "shop".into(),
        session: "s1".into(),
    };
    let held = mb_state::StoredResource {
        resource_type: "cart".into(),
        id: cart.into(),
        data: json!({"__typename": "Cart", "id": cart, "totalQuantity": 1, "lines": edges(1)}),
    };
    mb_state::StateStore::upsert(state.as_ref(), &key, held)
        .await
        .unwrap();
    let q = "{ totalQuantity lines(first: 5) { edges { node { id quantity } } } }";
    let updated = post(
        &base,
        json!({
            "query": format!("mutation($c: ID!, $l: [CartLineUpdateInput!]!) {{ cartLinesUpdate(cartId: $c, lines: $l) {{ cart {q} }} }}"),
            "variables": {"c": cart, "l": [{"id": line, "quantity": 3}]},
        }),
        &session,
    )
    .await;
    assert!(updated.body.get("errors").is_none(), "{}", updated.body);
    let read = post(
        &base,
        json!({"query": "query($c: ID!) { cart(id: $c) { totalQuantity lines { edges { node { id quantity } } } } }", "variables": {"c": cart}}),
        &session,
    )
    .await;
    let lines = &read.body["data"]["cart"]["lines"]["edges"];
    assert_eq!(lines[0]["node"]["quantity"], 3, "{}", read.body);
    assert_eq!(lines[1]["node"]["id"], "l2", "{}", read.body);
}

const ASSIGN: &str = r#"
type User { id: ID! name: String! }
type Issue { id: ID! title: String! assignee: User }
type IssuePayload { issue: Issue }
type Query { issue(id: ID!): Issue user(id: ID!): User }
type Mutation { issueAssign(issueId: ID!, userId: ID!): IssuePayload }
"#;

/// An effect naming a record only by its id (`assignee: {id}`) stands over the answer
/// as it was stored: the record it names, not the stub.
#[tokio::test]
async fn an_effects_stub_stands_over_the_answer_as_the_record_it_names() {
    let issue = json!({"__typename": "Issue", "id": "i1", "title": "Bug", "assignee": null});
    let user = json!({"__typename": "User", "id": "u1", "name": "Ana"});
    let provider = scripted(vec![json!({
        "response": {"__typename": "IssuePayload", "issue": {"__typename": "Issue", "id": "i1", "title": "Bug",
                     "assignee": {"__typename": "User", "id": "u1", "name": "Ana"}}},
        "effects": [{"type": "issue", "id": "i1", "set": {"assignee": {"id": "u1"}}}],
    })]);
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let rt = MockRuntime::new(
        "shop",
        Arc::new(compile(ASSIGN.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        state.clone(),
    );
    let base = serve(rt).await;
    let session = [("x-mockingbird-session", "s1")];
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "shop".into(),
        session: "s1".into(),
    };
    for (t, id, data) in [("issue", "i1", issue), ("user", "u1", user)] {
        let held = mb_state::StoredResource {
            resource_type: t.into(),
            id: id.into(),
            data,
        };
        mb_state::StateStore::upsert(state.as_ref(), &key, held)
            .await
            .unwrap();
    }
    let assigned = post(
        &base,
        json!({"query": r#"mutation { issueAssign(issueId: "i1", userId: "u1") { issue { id title assignee { id name } } } }"#}),
        &session,
    )
    .await;
    assert!(assigned.body.get("errors").is_none(), "{}", assigned.body);
    let read = post(
        &base,
        json!({"query": r#"{ issue(id: "i1") { assignee { id name } } }"#}),
        &session,
    )
    .await;
    assert_eq!(
        read.body["data"]["issue"]["assignee"]["name"], "Ana",
        "{}",
        read.body
    );
}

const CART_CREATE_LINES: &str = r#"
type ProductVariant { id: ID! title: String! }
type CartLine { id: ID! quantity: Int! merchandise: ProductVariant! }
type CartLineEdge { node: CartLine! }
type CartLineConnection { edges: [CartLineEdge!]! }
type Cart { id: ID! totalQuantity: Int! lines(first: Int): CartLineConnection! }
type CartCreatePayload { cart: Cart }
input CartLineInput { merchandiseId: ID! quantity: Int }
input CartInput { lines: [CartLineInput!] }
type Query { cart(id: ID!): Cart }
type Mutation { cartCreate(input: CartInput): CartCreatePayload }
"#;

/// A create whose input carries child records in another shape than the record holds
/// them (input lines naming variants, a connection of lines) is not filled blind: it is
/// generated knowing the request, and stored as answered.
#[tokio::test]
async fn a_create_with_child_lines_in_its_input_keeps_them() {
    let variant = "gid://shopify/ProductVariant/42";
    let provider = scripted(vec![json!({
        "__typename": "CartCreatePayload",
        "cart": {"__typename": "Cart", "id": "gid://shopify/Cart/c1", "totalQuantity": 2, "lines": {
            "__typename": "CartLineConnection", "edges": [{"__typename": "CartLineEdge", "node": {
                "__typename": "CartLine", "id": "gid://shopify/CartLine/1", "quantity": 2,
                "merchandise": {"__typename": "ProductVariant", "id": variant, "title": "M"}}}]}},
    })]);
    let base = serve(MockRuntime::new(
        "shop",
        Arc::new(compile(CART_CREATE_LINES.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    ))
    .await;
    let session = [("x-mockingbird-session", "s1")];
    let q =
        "{ id totalQuantity lines(first: 5) { edges { node { quantity merchandise { id } } } } }";
    let created = post(
        &base,
        json!({
            "query": format!("mutation($l: [CartLineInput!]) {{ cartCreate(input: {{lines: $l}}) {{ cart {q} }} }}"),
            "variables": {"l": [{"merchandiseId": variant, "quantity": 2}]},
        }),
        &session,
    )
    .await;
    let cart = &created.body["data"]["cartCreate"]["cart"];
    let line = &cart["lines"]["edges"][0]["node"];
    assert_eq!(line["quantity"], 2, "{}", created.body);
    assert_eq!(line["merchandise"]["id"], variant, "{}", created.body);
    let read = post(
        &base,
        json!({"query": format!("query($c: ID!) {{ cart(id: $c) {q} }}"), "variables": {"c": cart["id"]}}),
        &session,
    )
    .await;
    assert_eq!(
        read.headers["x-mockingbird-source"], "state",
        "{}",
        read.body
    );
    assert_eq!(
        read.body["data"]["cart"]["lines"], cart["lines"],
        "{}",
        read.body
    );
}

const OWNERS: &str = r#"
interface RepositoryOwner { login: String! }
type User implements RepositoryOwner { login: String! name: String }
type Organization implements RepositoryOwner { login: String! name: String }
type Book { id: ID! title: String }
type Author { id: ID! name: String }
type Query {
  user(login: String!): User
  organization(login: String!): Organization
  book(id: ID!): Book
  author(id: ID!): Author
}
"#;

/// A runtime of [`OWNERS`] answered by `script`.
fn owners(script: Vec<Value>) -> (Arc<ScriptedProvider>, MockRuntime) {
    let provider = scripted(script);
    let rt = MockRuntime::new(
        "owners",
        Arc::new(compile(OWNERS.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider.clone() as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    );
    (provider, rt)
}

/// `user(login:)` and `organization(login:)` with one login look up one
/// thing (both types are a `RepositoryOwner` with a `login`): exactly one is
/// found, the first in the query, whichever the model answered.
#[tokio::test]
async fn roots_looking_up_one_thing_find_exactly_one() {
    let owner = |t: &str| json!({"__typename": t, "login": "vercel"});
    let both = json!({"user": owner("User"), "organization": owner("Organization")});
    for (q, kept, nulled) in [
        (
            r#"{ user(login: "vercel") { login } organization(login: "vercel") { login } }"#,
            "user",
            "organization",
        ),
        (
            r#"{ organization(login: "vercel") { login } user(login: "vercel") { login } }"#,
            "organization",
            "user",
        ),
    ] {
        let (provider, rt) = owners(vec![both.clone()]);
        let r = query(&serve(rt).await, q).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.body["data"][kept]["login"], "vercel", "{}", r.body);
        assert_eq!(r.body["data"][nulled], Value::Null, "{}", r.body);
        let system = &provider.requests()[0].messages[0].content;
        assert!(system.contains("look up the same thing"), "{system}");
    }

    // An answer finding neither is repaired.
    let (provider, rt) = owners(vec![json!({}), both.clone()]);
    let r = query(
        &serve(rt).await,
        r#"{ user(login: "vercel") { login } organization(login: "vercel") { login } }"#,
    )
    .await;
    assert_eq!(provider.requests().len(), 2, "one repair call");
    assert_eq!(r.body["data"]["user"]["login"], "vercel", "{}", r.body);
}

/// Not one lookup: two aliases of one field, and two types that share only
/// an `id` argument. Every field is answered as found.
#[tokio::test]
async fn other_roots_with_equal_arguments_are_all_kept() {
    let (provider, rt) = owners(vec![json!({
        "book": {"__typename": "Book", "id": "1", "title": "T"},
        "author": {"__typename": "Author", "id": "1", "name": "N"},
    })]);
    let r = query(
        &serve(rt).await,
        r#"{ book(id: "1") { title } author(id: "1") { name } }"#,
    )
    .await;
    assert_eq!(r.body["data"]["book"]["title"], "T", "{}", r.body);
    assert_eq!(r.body["data"]["author"]["name"], "N", "{}", r.body);
    let system = &provider.requests()[0].messages[0].content;
    assert!(!system.contains("look up the same thing"), "{system}");

    let owner = json!({"__typename": "User", "login": "v", "name": "V"});
    let (_, rt) = owners(vec![json!({"a": owner, "b": owner})]);
    let r = query(
        &serve(rt).await,
        r#"{ a: user(login: "v") { login } b: user(login: "v") { name } }"#,
    )
    .await;
    assert_eq!(r.body["data"]["a"]["login"], "v", "{}", r.body);
    assert_eq!(r.body["data"]["b"]["name"], "V", "{}", r.body);
}
