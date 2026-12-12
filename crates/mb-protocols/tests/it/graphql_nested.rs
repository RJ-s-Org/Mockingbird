//! Fields below a query's root answered from the session's records.
#![cfg(feature = "graphql")]

use std::sync::Arc;
use std::time::Duration;

use mb_engine::{Engine, EngineConfig};
use mb_import::compile;
use mb_llm::{Provider, ScriptedProvider};
use mb_protocols::{MockRuntime, graphql};
use mb_state::MemoryStore;
use serde_json::{Value, json};

const SDL: &str = r#"
interface Node { id: ID! }
enum IssueState { OPEN CLOSED }
type Repository implements Node {
  id: ID!
  name: String!
  issue(number: Int!): Issue
  issueOrPullRequest(number: Int!): IssueOrPullRequest
  issues(states: [IssueState!], first: Int): IssueConnection!
  pullRequests(headRefName: String, states: [IssueState!], first: Int, after: String): PullRequestConnection!
}
type Issue implements Node {
  id: ID!
  number: Int!
  title: String!
  state: IssueState!
  repository: Repository!
  comments(first: Int): IssueCommentConnection!
}
type IssueComment implements Node { id: ID! body: String! createdAt: String issue: Issue! }
type IssueCommentEdge { node: IssueComment }
type PullRequest implements Node {
  id: ID!
  number: Int!
  title: String!
  state: IssueState!
  headRefName: String!
  repository: Repository!
}
type IssueConnection { nodes: [Issue] totalCount: Int! }
type IssueCommentConnection { nodes: [IssueComment] totalCount: Int! }
type PullRequestEdge { cursor: String! node: PullRequest }
type PageInfo { hasNextPage: Boolean! endCursor: String }
type PullRequestConnection { edges: [PullRequestEdge] totalCount: Int! pageInfo: PageInfo! }
union IssueOrPullRequest = Issue | PullRequest
input CreateIssueInput { repositoryId: ID! title: String! }
input CloseIssueInput { issueId: ID! }
input AddCommentInput { subjectId: ID! body: String! }
type CreateIssuePayload { issue: Issue }
type CloseIssuePayload { issue: Issue }
type AddCommentPayload { commentEdge: IssueCommentEdge }
type Query { repository(owner: String!, name: String!): Repository }
type Mutation {
  createIssue(input: CreateIssueInput!): CreateIssuePayload
  closeIssue(input: CloseIssueInput!): CloseIssuePayload
  addComment(input: AddCommentInput!): AddCommentPayload
}
"#;

async fn serve(script: Vec<Value>) -> String {
    serve_sdl(SDL, script).await
}

async fn serve_sdl(sdl: &str, script: Vec<Value>) -> String {
    serve_on(
        sdl,
        script,
        Arc::new(MemoryStore::new(Duration::from_secs(3600))),
    )
    .await
}

async fn serve_on(sdl: &str, script: Vec<Value>, state: Arc<dyn mb_state::StateStore>) -> String {
    let provider = Arc::new(ScriptedProvider::new(
        script.into_iter().map(|v| Ok(v.to_string())).collect(),
    ));
    let rt = MockRuntime::new(
        "gh",
        Arc::new(compile(sdl.as_bytes()).unwrap()),
        Arc::new(Engine::new(
            Some(provider as Arc<dyn Provider>),
            EngineConfig::default(),
        )),
        state,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = graphql::try_router(Arc::new(rt)).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

async fn gql(base: &str, query: &str) -> Value {
    gql_with(base, query, &[]).await
}

/// [`gql`] with extra headers.
async fn gql_with(base: &str, query: &str, headers: &[(&str, &str)]) -> Value {
    let resp = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .header("content-type", "application/json")
        .header("x-mockingbird-session", "s1")
        .headers(
            headers
                .iter()
                .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
                .collect(),
        )
        .body(json!({ "query": query }).to_string())
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert!(body.get("errors").is_none(), "{body}");
    body["data"].clone()
}

fn issue(id: &str, number: u64, title: &str, state: &str) -> Value {
    json!({"__typename": "Issue", "id": id, "number": number, "title": title, "state": state})
}

fn pull(id: &str, number: u64, head: &str) -> Value {
    json!({"__typename": "PullRequest", "id": id, "number": number, "title": "Generated",
           "state": "OPEN", "headRefName": head})
}

const LIST: &str = r#"{ repository(owner: "o", name: "r") {
    id issues(first: 10, states: [OPEN]) { totalCount nodes { id number title state } } } }"#;

/// A created issue is listed, read by number and by `issueOrPullRequest`,
/// shows its comment, and a closed one leaves the open list for the closed
/// one; a list filter no record matches is empty.
#[tokio::test]
async fn nested_fields_answer_from_state() {
    let repo = |issues: Vec<Value>| json!({"__typename": "Repository", "id": "R_1", "issues": {"__typename": "IssueConnection", "totalCount": issues.len(), "nodes": issues}});
    let base = serve(vec![
        // The first list is generated: one open issue, one the filter rules out.
        repo(vec![issue("I_1", 1, "Seeded", "OPEN"), issue("I_9", 9, "Closed one", "CLOSED")]),
        json!({"__typename": "CreateIssuePayload", "issue": issue("I_2", 2, "Created", "OPEN")}),
        // Later reads of the repository are generated wrong; state wins.
        repo(vec![issue("I_7", 7, "Made up", "OPEN")]),
        // A null answer for a record the session holds.
        json!({"__typename": "Repository", "id": "R_x", "issue": null}),
        json!({"__typename": "Repository", "id": "R_x",
               "issueOrPullRequest": pull("PR_5", 2, "main")}),
        json!({"__typename": "Repository", "id": "R_x",
               "issue": {"__typename": "Issue", "id": "I_1", "comments": {"__typename": "IssueCommentConnection", "totalCount": 1, "nodes": [
                   {"__typename": "IssueComment", "id": "C_5", "body": "Older", "createdAt": "2024-01-01T00:00:00Z"}]}}}),
        json!({"__typename": "Repository", "id": "R_x",
               "issue": {"__typename": "Issue", "id": "I_2", "comments": {"__typename": "IssueCommentConnection", "totalCount": 0, "nodes": []}}}),
        json!({"__typename": "CloseIssuePayload", "issue": {"__typename": "Issue", "id": "I_2", "state": "CLOSED"}}),
        repo(vec![issue("I_2", 2, "Created", "OPEN")]),
        json!({"__typename": "Repository", "id": "R_x", "closed": {"__typename": "IssueConnection", "totalCount": 0, "nodes": []},
               "prs": {"__typename": "PullRequestConnection", "totalCount": 1, "edges": [
                   {"__typename": "PullRequestEdge", "cursor": "c", "node": pull("PR_6", 6, "feature")}]}}),
    ])
    .await;

    let first = gql(&base, LIST).await;
    let nodes = &first["repository"]["issues"]["nodes"];
    assert_eq!(nodes.as_array().unwrap().len(), 1, "{first}");
    assert_eq!(nodes[0]["id"], "I_1");

    // Seeded: the record is stored under the id the answer chose.
    let created = gql_with(
        &base,
        r#"mutation { createIssue(input: {repositoryId: "R_1", title: "Created"}) { issue { id } } }"#,
        &[("x-mockingbird-seed", "1")],
    )
    .await;
    assert_eq!(created["createIssue"]["issue"]["id"], "I_2");

    let listed = gql(&base, LIST).await;
    assert_eq!(listed["repository"]["id"], "R_1", "{listed}");
    let ids: Vec<&str> = listed["repository"]["issues"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"I_1") && ids.contains(&"I_2"), "{listed}");
    assert!(!ids.contains(&"I_7"), "{listed}");
    assert_eq!(listed["repository"]["issues"]["totalCount"], ids.len());

    let by_number = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { id issue(number: 2) { id title state } } }"#,
    )
    .await;
    assert_eq!(by_number["repository"]["id"], "R_1");
    assert_eq!(by_number["repository"]["issue"]["id"], "I_2");
    assert_eq!(by_number["repository"]["issue"]["title"], "Created");

    let either = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { issueOrPullRequest(number: 2) {
            __typename ... on Issue { id title } ... on PullRequest { id headRefName } } } }"#,
    )
    .await;
    let found = &either["repository"]["issueOrPullRequest"];
    assert_eq!(found["__typename"], "Issue", "{either}");
    assert_eq!(found["title"], "Created");

    gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { issue(number: 1) { id
            comments(first: 10) { nodes { id body createdAt } } } } }"#,
    )
    .await;
    gql(
        &base,
        // gh selects no id of the comment it adds, two objects down.
        r#"mutation { addComment(input: {subjectId: "I_2", body: "Reproduced"}) {
            commentEdge { node { __typename } } } }"#,
    )
    .await;
    let comments = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { issue(number: 2) { id
            comments(first: 10) { totalCount nodes { id body createdAt } } } } }"#,
    )
    .await;
    let comments = &comments["repository"]["issue"]["comments"];
    assert_eq!(comments["totalCount"], 1, "{comments}");
    assert_eq!(comments["nodes"][0]["body"], "Reproduced");
    // The executor wrote the comment whole (it answers at `/commentEdge/node`, with
    // no model call): a nullable member the input does not send is stored null, not
    // drawn per read.
    assert_eq!(comments["nodes"][0]["createdAt"], Value::Null, "{comments}");

    gql(
        &base,
        r#"mutation { closeIssue(input: {issueId: "I_2"}) { issue { id state } } }"#,
    )
    .await;
    let open = gql(&base, LIST).await;
    let open_ids: Vec<&str> = open["repository"]["issues"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert!(!open_ids.contains(&"I_2"), "{open}");

    let closed = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") {
            closed: issues(states: [CLOSED]) { totalCount nodes { id state } }
            prs: pullRequests(headRefName: "fix", states: [OPEN]) { totalCount edges { node { id } } } } }"#,
    )
    .await;
    let closed_nodes = &closed["repository"]["closed"]["nodes"];
    assert_eq!(closed_nodes.as_array().unwrap().len(), 1, "{closed}");
    assert_eq!(closed_nodes[0]["id"], "I_2");
    assert_eq!(closed_nodes[0]["state"], "CLOSED");
    // No pull request is stored yet: the generated one is kept unless the
    // filter rules it out, as here.
    assert_eq!(closed["repository"]["prs"]["edges"], json!([]), "{closed}");
}

/// Stored edges page by `first` and `after`, with a cursor per edge, even
/// when the generated connection has no edges.
#[tokio::test]
async fn stored_edges_page_with_cursors() {
    let prs = |edges: Vec<Value>| {
        json!({"__typename": "Repository", "id": "R_1", "pullRequests": {
            "__typename": "PullRequestConnection", "totalCount": edges.len(),
            "pageInfo": {"__typename": "PageInfo", "hasNextPage": false, "endCursor": null},
            "edges": edges}})
    };
    let edge = |id: &str, n: u64| json!({"__typename": "PullRequestEdge", "cursor": "g", "node": pull(id, n, "main")});
    let base = serve(vec![
        prs(vec![edge("PR_1", 1), edge("PR_2", 2)]),
        prs(vec![]),
        prs(vec![]),
    ])
    .await;
    let page = |after: &str| {
        format!(
            r#"{{ repository(owner: "o", name: "r") {{ id pullRequests(first: 1{after}) {{
                totalCount edges {{ cursor node {{ id }} }} pageInfo {{ hasNextPage endCursor }} }} }} }}"#
        )
    };
    gql(&base, &page("")).await;
    let first = gql(&base, &page("")).await;
    let prs = &first["repository"]["pullRequests"];
    assert_eq!(prs["totalCount"], 2, "{first}");
    assert_eq!(prs["edges"].as_array().unwrap().len(), 1);
    let cursor = prs["edges"][0]["cursor"].as_str().unwrap().to_string();
    assert_eq!(prs["pageInfo"]["hasNextPage"], true);
    assert_eq!(prs["pageInfo"]["endCursor"], cursor.as_str());

    let next = gql(&base, &page(&format!(r#", after: "{cursor}""#))).await;
    let prs = &next["repository"]["pullRequests"];
    assert_eq!(prs["edges"].as_array().unwrap().len(), 1, "{next}");
    assert_ne!(
        prs["edges"][0]["node"]["id"],
        first["repository"]["pullRequests"]["edges"][0]["node"]["id"]
    );
    assert_eq!(prs["pageInfo"]["hasNextPage"], false);
}

/// A repository read without its id still holds what is listed under it:
/// gh's `issue list` selects no `repository { id }`.
#[tokio::test]
async fn a_record_read_without_its_id_keeps_its_list() {
    let list =
        r#"{ repository(owner: "o", name: "r") { issues(first: 10) { nodes { id number } } } }"#;
    let repo = |issues: Vec<Value>| json!({"__typename": "Repository", "issues": {"__typename": "IssueConnection", "totalCount": issues.len(), "nodes": issues}});
    let base = serve(vec![
        repo(vec![issue("I_1", 1, "Seeded", "OPEN")]),
        json!({"__typename": "Repository", "id": "R_generated"}),
        json!({"__typename": "CreateIssuePayload", "issue": issue("I_2", 2, "Created", "OPEN")}),
        repo(vec![issue("I_7", 7, "Made up", "OPEN")]),
    ])
    .await;
    gql(&base, list).await;
    let repo_id = gql(&base, r#"{ repository(owner: "o", name: "r") { id } }"#).await;
    let repo_id = repo_id["repository"]["id"].as_str().unwrap().to_string();
    assert_ne!(repo_id, "R_generated");
    gql_with(
        &base,
        &format!(
            r#"mutation {{ createIssue(input: {{repositoryId: "{repo_id}", title: "Created"}}) {{ issue {{ id }} }} }}"#
        ),
        &[("x-mockingbird-seed", "1")],
    )
    .await;
    let listed = gql(&base, list).await;
    let mut ids: Vec<&str> = listed["repository"]["issues"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["I_1", "I_2"], "{listed}");
}

/// Items listed without their ids (gh's `issue list`) are stored under
/// their parent by their lookup key (`number`), once each.
#[tokio::test]
async fn items_listed_without_ids_are_stored_by_their_lookup_keys() {
    let list = r#"{ repository(owner: "o", name: "r") { id issues(first: 10) { nodes { number title } } } }"#;
    let untitled =
        |n: u64, title: &str| json!({"__typename": "Issue", "number": n, "title": title});
    let repo = |issues: Vec<Value>| json!({"__typename": "Repository", "id": "R_1", "issues": {"__typename": "IssueConnection", "totalCount": issues.len(), "nodes": issues}});
    let base = serve(vec![
        repo(vec![untitled(1, "One"), untitled(2, "Two")]),
        repo(vec![untitled(5, "Made up")]),
        json!({"__typename": "Repository", "id": "R_1", "issue": untitled(9, "Made up")}),
    ])
    .await;
    gql(&base, list).await;
    let again = gql(&base, list).await;
    let titles: Vec<&str> = again["repository"]["issues"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles.len(), 2, "{again}");
    assert!(
        titles.contains(&"One") && titles.contains(&"Two"),
        "{again}"
    );
    let one = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { id issue(number: 2) { number title } } }"#,
    )
    .await;
    assert_eq!(one["repository"]["issue"]["title"], "Two", "{one}");
}

/// Of two stored records the arguments name, the one other records refer
/// to answers: a copy written later (a record pool's, a model's) does not
/// take its place.
#[tokio::test]
async fn the_record_others_refer_to_wins_a_lookup() {
    use mb_state::{SessionKey, StateStore, StoredResource};
    let state: Arc<dyn StateStore> = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let session = SessionKey {
        workspace: "default".into(),
        mock: "gh".into(),
        session: "s1".into(),
    };
    let held = |t: &str, id: &str, data: Value| StoredResource {
        resource_type: t.into(),
        id: id.into(),
        data,
    };
    for record in [
        held("repository", "R_1", json!({"id": "R_1", "name": "r"})),
        held(
            "issue",
            "I_1",
            json!({"id": "I_1", "number": 1, "title": "Kept", "repository": {"id": "R_1"}}),
        ),
        held("repository", "R_2", json!({"id": "R_2", "name": "r"})),
    ] {
        state.upsert(&session, record).await.unwrap();
    }
    let base = serve_on(
        SDL,
        vec![
            json!({"__typename": "Repository", "id": "R_y"}),
            json!({"__typename": "Repository", "id": "R_x", "issues": {
                "__typename": "IssueConnection", "totalCount": 0, "nodes": []}}),
        ],
        state,
    )
    .await;
    // Whether or not the query selects the records that refer to it.
    let bare = gql(&base, r#"{ repository(owner: "o", name: "r") { id } }"#).await;
    assert_eq!(bare["repository"]["id"], "R_1", "{bare}");
    let read = gql(
        &base,
        r#"{ repository(owner: "o", name: "r") { id issues(first: 5) { nodes { id title } } } }"#,
    )
    .await;
    assert_eq!(read["repository"]["id"], "R_1", "{read}");
    assert_eq!(read["repository"]["issues"]["nodes"][0]["title"], "Kept");
}

const SHOP: &str = r#"
interface Node { id: ID! }
type Product implements Node { id: ID! handle: String! title: String! }
type ProductEdge { cursor: String! node: Product! }
type ProductConnection { edges: [ProductEdge!]! }
type Query {
  products(first: Int, query: String): ProductConnection!
  product(id: ID, handle: String): Product
}
"#;

/// A product listed under `edges[].node` is the one a later read by its
/// handle or by its id answers (nextjs-commerce's storefront).
#[tokio::test]
async fn a_listed_connection_item_is_read_back_by_its_arguments() {
    let product = |id: &str, handle: &str, title: &str| json!({"__typename": "Product", "id": id, "handle": handle, "title": title});
    let base = serve_sdl(
        SHOP,
        vec![
            json!({"__typename": "ProductConnection", "edges": [
                {"__typename": "ProductEdge", "cursor": "a", "node": product("P_1", "tee", "Organic tee")},
                {"__typename": "ProductEdge", "cursor": "b", "node": product("P_2", "mug", "Mug")}]}),
            product("P_9", "tee", "Made up"),
            product("P_7", "tee", "Made up again"),
            product("P_8", "other", "Made up too"),
            // Another real product's id, answered for the handle "tee".
            product("P_2", "tee", "Made up"),
        ],
    )
    .await;
    gql(
        &base,
        r#"{ products(first: 2) { edges { node { id handle title } } } }"#,
    )
    .await;
    let by_handle = gql(&base, r#"{ product(handle: "tee") { id title } }"#).await;
    assert_eq!(
        by_handle["product"],
        json!({"id": "P_1", "title": "Organic tee"})
    );
    // The answer the engine stored for that read is gone, so a later read
    // is not taken by it either.
    let again = gql(&base, r#"{ product(handle: "tee") { id title } }"#).await;
    assert_eq!(
        again["product"],
        json!({"id": "P_1", "title": "Organic tee"})
    );
    let by_id = gql(&base, r#"{ product(id: "P_2") { id handle title } }"#).await;
    assert_eq!(
        by_id["product"],
        json!({"id": "P_2", "handle": "mug", "title": "Mug"})
    );
    gql(&base, r#"{ product(handle: "tee") { id title } }"#).await;
    // P_2 is a record of its own, not a copy of P_1: it stays.
    let held = gql(&base, r#"{ product(id: "P_2") { id } }"#).await;
    assert_eq!(held["product"], json!({"id": "P_2"}));
}

const GISTS: &str = r"
type Query {
  user(login: String!): User
  viewer: User!
  repository(owner: String!, name: String!): Repository
}
type User { id: ID! login: String! name: String gist(name: String!): Gist repositories: [Repository!]! }
type Gist { id: ID! name: String! owner: User }
type Repository { id: ID! name: String! stargazerCount: Int! }
";

#[tokio::test]
async fn a_generated_mention_of_a_held_record_keeps_its_held_members() {
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "gh".into(),
        session: "s1".into(),
    };
    mb_state::StateStore::seed(
        state.as_ref(),
        &key,
        vec![
            mb_state::StoredResource {
                resource_type: "user".into(),
                id: "U_1".into(),
                data: json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "The Octocat"}),
            },
            mb_state::StoredResource {
                resource_type: "repository".into(),
                id: "R_9".into(),
                data: json!({"__typename": "Repository", "id": "R_9", "name": "next.js", "stargazerCount": 7}),
            },
        ],
    )
    .await
    .unwrap();
    let base = serve_on(
        GISTS,
        vec![
            // The model draws an id of its own for the seeded owner.
            json!({"__typename": "User", "id": "U_me", "gist": {"__typename": "Gist", "id": "G_1", "name": "g",
                "owner": {"__typename": "User", "id": "U_made_up", "login": "octocat", "name": "Made up"}}}),
            // A repository list item named like a held repository of no owner.
            json!({"__typename": "User", "id": "U_me", "repositories": [
                {"__typename": "Repository", "id": "R_new", "name": "next.js", "stargazerCount": 99}]}),
            // Should the lookup below generate, it would say so.
            json!({"__typename": "User", "id": "U_x", "name": "Generated"}),
        ],
        state,
    )
    .await;
    let gist = gql(
        &base,
        r#"{ viewer { gist(name: "g") { owner { id login name } } } }"#,
    )
    .await;
    assert_eq!(gist["viewer"]["gist"]["owner"]["id"], "U_1", "{gist}");
    assert_eq!(
        gist["viewer"]["gist"]["owner"]["name"], "The Octocat",
        "{gist}"
    );
    // A repository's name counts per owner: a list item is not the held one.
    let repos = gql(
        &base,
        r#"{ viewer { repositories { id name stargazerCount } } }"#,
    )
    .await;
    assert_eq!(
        repos["viewer"]["repositories"][0]["stargazerCount"], 99,
        "{repos}"
    );
    let user = gql(&base, r#"{ user(login: "octocat") { id name } }"#).await;
    assert_eq!(user["user"]["id"], "U_1", "{user}");
    assert_eq!(user["user"]["name"], "The Octocat", "{user}");
}

const PAYLOADS: &str = r"
type Query {
  user(login: String!): User
  repository(owner: String!, name: String!): Repository
  issue(id: ID!): Issue
}
enum IssueState { OPEN CLOSED }
type User { id: ID! login: String! name: String }
type Repository { id: ID! name: String! description: String }
type Comment { id: ID! body: String! }
type Label { id: ID! name: String! }
type Issue {
  id: ID! title: String! body: String state: IssueState
  author: User repository: Repository comments: [Comment!] labels: [Label!]
}
input UpdateIssueInput { id: ID! title: String }
type UpdateIssuePayload { issue: Issue }
type Mutation {
  updateIssue(input: UpdateIssueInput!): UpdateIssuePayload
  closeIssue(issueId: ID!): Issue
}
";

/// Serves [`PAYLOADS`] on a session holding user U_1, repository R_1 and their
/// issue I_1 with comment C_1, the model answering `script`.
async fn serve_payloads(script: Vec<Value>) -> String {
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "gh".into(),
        session: "s1".into(),
    };
    let user =
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "The Octocat"});
    let repo = json!({"__typename": "Repository", "id": "R_1", "name": "hello",
        "description": "Seeded description"});
    let comment = json!({"__typename": "Comment", "id": "C_1", "body": "Seeded comment"});
    let label = json!({"__typename": "Label", "id": "LB_1", "name": "bug"});
    let record = |t: &str, id: &str, data: &Value| mb_state::StoredResource {
        resource_type: t.into(),
        id: id.into(),
        data: data.clone(),
    };
    let issue = json!({"__typename": "Issue", "id": "I_1", "title": "Old", "body": "Seeded body",
        "state": "OPEN", "author": user, "repository": repo, "comments": [comment], "labels": [label]});
    mb_state::StateStore::seed(
        state.as_ref(),
        &key,
        vec![
            record("user", "U_1", &user),
            record("repository", "R_1", &repo),
            record("comment", "C_1", &comment),
            record("label", "LB_1", &label),
            record("issue", "I_1", &issue),
        ],
    )
    .await
    .unwrap();
    let mut script = script;
    // Should a read below generate, it would say so.
    script.extend([
        json!({"__typename": "Issue", "id": "I_x", "title": "Generated"}),
        json!({"__typename": "User", "id": "U_x", "login": "x", "name": "Generated"}),
        json!({"__typename": "Repository", "id": "R_x", "name": "x", "description": "Generated"}),
    ]);
    serve_on(PAYLOADS, script, state).await
}

/// The model's restatement of the held issue's author and repository.
fn made_up_mentions() -> (Value, Value) {
    (
        json!({"__typename": "User", "id": "U_1", "login": "octocat", "name": "Made up"}),
        json!({"__typename": "Repository", "id": "R_1", "name": "hello",
            "description": "Made-up description"}),
    )
}

/// The held author and repository read back as held, alone and through the issue.
async fn assert_mentions_held(base: &str) {
    let issue = gql(
        base,
        r#"{ issue(id: "I_1") { author { name } repository { description } } }"#,
    )
    .await;
    assert_eq!(issue["issue"]["author"]["name"], "The Octocat", "{issue}");
    assert_eq!(
        issue["issue"]["repository"]["description"], "Seeded description",
        "{issue}"
    );
    let user = gql(base, r#"{ user(login: "octocat") { id name } }"#).await;
    assert_eq!(user["user"]["name"], "The Octocat", "{user}");
    let repo = gql(
        base,
        r#"{ repository(owner: "octocat", name: "hello") { id description } }"#,
    )
    .await;
    assert_eq!(
        repo["repository"]["description"], "Seeded description",
        "{repo}"
    );
}

#[tokio::test]
async fn a_mutation_payload_embedding_held_records_keeps_their_held_members() {
    let (author, repository) = made_up_mentions();
    // The model's payload restates the held issue, its author and its repository
    // with members of its own.
    let base = serve_payloads(vec![json!({"__typename": "UpdateIssuePayload",
        "issue": {"__typename": "Issue", "id": "I_1", "title": "New", "body": "Made-up body",
            "author": author, "repository": repository,
            "labels": [{"__typename": "Label", "id": "LB_1", "name": "Made-up label"}]}})])
    .await;
    gql(
        &base,
        r#"mutation { updateIssue(input: {id: "I_1", title: "New"}) { issue { id title body
            author { id login name } repository { id name description } labels { id name } } } }"#,
    )
    .await;
    // What the input sets changes; nothing else the session holds does, the
    // records in the issue's lists included.
    let issue = gql(
        &base,
        r#"{ issue(id: "I_1") { title body labels { name } } }"#,
    )
    .await;
    assert_eq!(issue["issue"]["labels"][0]["name"], "bug", "{issue}");
    assert_eq!(issue["issue"]["title"], "New", "{issue}");
    assert_eq!(issue["issue"]["body"], "Seeded body", "{issue}");
    assert_mentions_held(&base).await;
}

#[tokio::test]
async fn an_action_answering_its_record_writes_it_and_leaves_its_mentions_held() {
    let (author, repository) = made_up_mentions();
    // An action returning its record itself, not a payload: the record and the
    // items of its lists are what it writes; its author and repository are mentions.
    let base = serve_payloads(vec![
        json!({"__typename": "Issue", "id": "I_1", "title": "Old",
        "state": "CLOSED", "author": author, "repository": repository,
        "comments": [{"__typename": "Comment", "id": "C_1", "body": "Closing note"}]}),
    ])
    .await;
    gql(
        &base,
        r#"mutation { closeIssue(issueId: "I_1") { id title state comments { id body }
            author { id login name } repository { id name description } } }"#,
    )
    .await;
    let issue = gql(
        &base,
        r#"{ issue(id: "I_1") { state comments { id body } } }"#,
    )
    .await;
    assert_eq!(issue["issue"]["state"], "CLOSED", "{issue}");
    assert_eq!(
        issue["issue"]["comments"][0]["body"], "Closing note",
        "{issue}"
    );
    assert_mentions_held(&base).await;
}

#[tokio::test]
async fn an_untyped_held_reference_keeps_the_record_of_its_field_s_type() {
    // Plain ids shared across types: user "1" and repository "1" are both held, and
    // the seeded issue's references to them carry no `__typename`. The update keeps
    // the issue's held references; its held repository must stay the repository.
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "gh".into(),
        session: "s1".into(),
    };
    let user = json!({"id": "1", "login": "octocat", "name": "The Octocat"});
    let repo = json!({"id": "1", "name": "hello", "description": "Seeded description"});
    let issue = json!({"id": "7", "title": "Old", "body": "Seeded body",
        "author": user, "repository": repo});
    let record = |t: &str, id: &str, data: &Value| mb_state::StoredResource {
        resource_type: t.into(),
        id: id.into(),
        data: data.clone(),
    };
    mb_state::StateStore::seed(
        state.as_ref(),
        &key,
        vec![
            record("user", "1", &user),
            record("repository", "1", &repo),
            record("issue", "7", &issue),
        ],
    )
    .await
    .unwrap();
    let base = serve_on(
        PAYLOADS,
        vec![json!({"__typename": "UpdateIssuePayload",
            "issue": {"__typename": "Issue", "id": "7", "title": "New",
            "author": {"__typename": "User", "id": "1", "login": "octocat", "name": "Made up"},
            "repository": {"__typename": "Repository", "id": "1", "name": "hello",
                "description": "Made up"}}})],
        state,
    )
    .await;
    gql(
        &base,
        r#"mutation { updateIssue(input: {id: "7", title: "New"}) { issue { id title
            author { id login name } repository { id name description } } } }"#,
    )
    .await;
    let read = gql(
        &base,
        r#"{ issue(id: "7") { title author { login name } repository { name description } } }"#,
    )
    .await;
    assert_eq!(read["issue"]["title"], "New", "{read}");
    assert_eq!(read["issue"]["author"]["name"], "The Octocat", "{read}");
    assert_eq!(read["issue"]["repository"]["name"], "hello", "{read}");
    assert_eq!(
        read["issue"]["repository"]["description"], "Seeded description",
        "{read}"
    );
}

const ACTORS: &str = r"
type Query { issue(id: ID!): Issue }
interface Actor { id: ID! login: String! }
type User implements Actor { id: ID! login: String! name: String }
type Bot implements Actor { id: ID! login: String! }
type Repository { id: ID! name: String! }
type Issue { id: ID! title: String! author: Actor repository: Repository }
input UpdateIssueInput { id: ID! title: String }
type UpdateIssuePayload { issue: Issue }
type Mutation { updateIssue(input: UpdateIssueInput!): UpdateIssuePayload }
";

#[tokio::test]
async fn an_untyped_held_reference_under_an_interface_takes_its_one_member_mention() {
    // The seeded issue's author (an `Actor`) and repository carry no `__typename`
    // and share the id "1"; the update keeps them, and the stored issue embeds the
    // held user as its author and the held repository as its repository.
    let state = Arc::new(MemoryStore::new(Duration::from_secs(3600)));
    let key = mb_state::SessionKey {
        workspace: "default".into(),
        mock: "gh".into(),
        session: "s1".into(),
    };
    let user = json!({"__typename": "User", "id": "1", "login": "octocat", "name": "The Octocat"});
    let repo = json!({"__typename": "Repository", "id": "1", "name": "hello"});
    let issue = json!({"id": "7", "title": "Old",
        "author": {"id": "1", "login": "octocat"}, "repository": {"id": "1", "name": "hello"}});
    let record = |t: &str, id: &str, data: &Value| mb_state::StoredResource {
        resource_type: t.into(),
        id: id.into(),
        data: data.clone(),
    };
    mb_state::StateStore::seed(
        state.as_ref(),
        &key,
        vec![
            record("user", "1", &user),
            record("repository", "1", &repo),
            record("issue", "7", &issue),
        ],
    )
    .await
    .unwrap();
    let base = serve_on(
        ACTORS,
        vec![json!({"__typename": "UpdateIssuePayload",
            "issue": {"__typename": "Issue", "id": "7", "title": "New",
            "author": {"__typename": "User", "id": "1", "login": "octocat"},
            "repository": {"__typename": "Repository", "id": "1", "name": "hello"}}})],
        state.clone(),
    )
    .await;
    gql(
        &base,
        r#"mutation { updateIssue(input: {id: "7", title: "New"}) { issue { id title
            author { __typename id login } repository { id name } } } }"#,
    )
    .await;
    let held = mb_state::StateStore::export(state.as_ref(), &key)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.resource_type == "issue" && r.id == "7")
        .unwrap();
    assert_eq!(held.data["title"], "New", "{}", held.data);
    assert_eq!(held.data["author"], user, "{}", held.data);
    assert_eq!(held.data["repository"], repo, "{}", held.data);
}

const UNWRAPPED: &str = r"
type Query { user(id: ID!): User org(id: ID!): Org }
type Org { id: ID! name: String }
type User { id: ID! name: String org: Org }
type Mutation { renameUser(id: ID!, name: String!): User }
";

#[tokio::test]
async fn a_mutation_returning_its_record_gives_its_arguments_to_that_record_only() {
    // `renameUser` returns the user itself; the org it embeds isn't what `name` names.
    let base = serve_sdl(
        UNWRAPPED,
        vec![
            json!({"__typename": "User", "id": "U_1", "name": "New",
                "org": {"__typename": "Org", "id": "O_1"}}),
            // A read the session can't answer is generated: this org's name.
            json!({"__typename": "Org", "id": "O_1", "name": "Generated"}),
        ],
    )
    .await;
    gql(
        &base,
        r#"mutation { renameUser(id: "U_1", name: "New") { id name org { id } } }"#,
    )
    .await;
    let read = gql(&base, r#"{ user(id: "U_1") { name org { id name } } }"#).await;
    assert_eq!(read["user"]["name"], "New", "{read}");
    assert_ne!(read["user"]["org"]["name"], "New", "{read}");
    let org = gql(&base, r#"{ org(id: "O_1") { name } }"#).await;
    assert_ne!(org["org"]["name"], "New", "{org}");
}
