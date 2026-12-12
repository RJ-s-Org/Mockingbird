//! Mockingbird Contract Model: protocol-neutral description of an API contract.
//!
//! This is an internal crate of Mockingbird, published so that
//! [`mockingbird-cli`](https://crates.io/crates/mockingbird-cli) can depend
//! on it; it makes no API stability promise. Extensions use
//! [`mb-ext`](https://crates.io/crates/mb-ext) instead.
//!
//! The importers (`mockingbird-import`) compile OpenAPI, GraphQL, gRPC,
//! WSDL and AsyncAPI contracts into a [`Bundle`]: its request/response
//! [`Operation`]s, event [`Channel`]s and outbound [`WebhookDef`]s, with
//! every schema as JSON Schema 2020-12 referring to [`Bundle::defs`].
//!
//! ```
//! use mb_mcm::{HttpMethod, OperationKind, Effect};
//!
//! assert_eq!(HttpMethod::Get.to_string(), "GET");
//! assert_eq!(OperationKind::Command(Effect::Create).as_str(), "create");
//! ```
#![warn(missing_debug_implementations, missing_docs)]

pub mod credentials;
pub mod identity_headers;
pub mod world;

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The namespace of the uploaded XML Schemas embedded in a
/// [`ProtocolPayload::Soap`] WSDL.
pub const EMBEDDED_SCHEMAS_NS: &str = "urn:mockingbird:embedded-schemas";

/// The shortest interval a [`Trigger::Schedule`] may fire at.
pub const MIN_SCHEDULE_INTERVAL: Duration = Duration::from_millis(100);

/// A compiled contract.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Bundle {
    /// Slug derived from the title, e.g. `orders-api`.
    pub id: String,
    /// The contract's title.
    pub title: String,
    /// The contract's `info.version`.
    pub version: String,
    /// The contract's API-level description (`info.description`; a WSDL's
    /// `wsdl:documentation` of its `definitions` and services), where it
    /// often states rules that hold across operations; absent when it has none
    /// and in bundles compiled before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Hex sha256 of the source bytes.
    pub source_digest: String,
    /// The request/response operations.
    pub operations: Vec<Operation>,
    /// JSON Schema 2020-12 definitions.
    pub defs: Map<String, Value>,
    /// The protocol-native source the adapters need on the wire (SDL,
    /// descriptor set or WSDL); absent for HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_payload: Option<ProtocolPayload>,
    /// Event-driven channels (AsyncAPI); absent for request/response contracts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<Channel>,
    /// Outbound events the contract describes (OpenAPI `webhooks` and
    /// `callbacks`); used as webhook payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<WebhookDef>,
    /// Every name an API-key security scheme of the contract declares
    /// (`securitySchemes`, `securityDefinitions`), whether or not a requirement
    /// the mock compiled references it: what carries a credential, wherever it
    /// appears. `None` for a bundle compiled before the importers kept them (or by
    /// one that has no such schemes to keep): nothing then says which names an
    /// unreferenced scheme uses, and what depends on knowing them stays cautious
    /// (see [`Bundle::knows_api_key_names`]). `Some`, possibly empty, once an
    /// OpenAPI 3 or Swagger 2.0 import looked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_names: Option<Vec<ApiKeyName>>,
    /// The contract was inferred by Mockingbird's smart import (from documentation
    /// pages, text or recorded traffic; `info.x-mockingbird-inferred: true` in an
    /// OpenAPI document), so its request schemas are guesses: requests are validated
    /// leniently unless the mock asks for strict validation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
    /// The links of the response examples the contract gives (OpenAPI 3 `example` and
    /// `examples` of a success response's media type, Swagger 2 `examples`; an
    /// operation repeating an earlier one's links of the same record left out): what the
    /// mock reads the layout of a record's URL members from when the member's schema
    /// gives no example of its own. Kept beside the schemas, never served; empty for
    /// other contracts and in bundles compiled before they were kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub example_links: Vec<ExampleLinks>,
}

/// The link members of the record one operation's success response example shows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct ExampleLinks {
    /// The operation whose response the example is.
    pub operation: String,
    /// The definition the example's record is (`pull-request`), when the response's
    /// schema names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// The record's string members holding an absolute URL or a path, by name, and
    /// those one object down by `<member>.<name>` (`user.html_url`); a list example's
    /// first record.
    pub members: std::collections::BTreeMap<String, String>,
}

/// A name an API-key security scheme carries a key under.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct ApiKeyName {
    /// Where the key is carried.
    pub location: ApiKeyLocation,
    /// The header, parameter or cookie name, as written.
    pub name: String,
}

impl Bundle {
    /// Whether the bundle knows every API-key name its contract declares
    /// ([`Bundle::api_key_names`] is set), not only those its compiled requirements use.
    #[must_use]
    pub fn knows_api_key_names(&self) -> bool {
        self.api_key_names.is_some()
    }

    /// Whether an API-key scheme of the contract declares `name` (any case), at any
    /// location, by [`Bundle::api_key_names`] alone; `false` when it is `None`.
    #[must_use]
    pub fn declares_api_key(&self, name: &str) -> bool {
        self.api_key_names
            .iter()
            .flatten()
            .any(|k| k.name.eq_ignore_ascii_case(name))
    }

    /// Whether a security scheme of the contract carries a credential under `name`
    /// (any case): an API-key name it declares, or one a compiled requirement of any
    /// operation uses, at any location.
    #[must_use]
    pub fn is_security_name(&self, name: &str) -> bool {
        self.declares_api_key(name)
            || self
                .operations
                .iter()
                .flat_map(|op| &op.security)
                .flat_map(|r| &r.schemes)
                .any(|s| matches!(s, SecurityScheme::ApiKey { name: n, .. } if n.eq_ignore_ascii_case(name)))
    }
}

/// An outbound event the contract describes: OpenAPI 3.1 `webhooks` or an
/// operation's `callbacks`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct WebhookDef {
    /// The `webhooks` key, or `<operationId>.<callbackName>`.
    pub name: String,
    /// For a callback, the operation that declares it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// JSON Schema 2020-12 of the request body (refs as in `defs`).
    pub payload_schema: Value,
    /// The contract's summary of the event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Protocol-native material carried next to the operations.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolPayload {
    /// A serialized `google.protobuf.FileDescriptorSet` (standard base64 in JSON).
    Grpc {
        /// The encoded descriptor set.
        #[serde(with = "base64_bytes")]
        file_descriptor_set: Vec<u8>,
    },
    /// GraphQL SDL.
    Graphql {
        /// The schema document.
        sdl: String,
    },
    /// The WSDL document. The documents uploaded with it that its
    /// `wsdl:import`s and `schemaLocation`s reach (imported WSDLs, then
    /// schemas) are embedded at the end of its root element,
    /// in one `<schemas wsdl="<the WSDL's upload path>">` element of
    /// namespace [`EMBEDDED_SCHEMAS_NS`] holding a `<schema path="…">`
    /// element per schema, its text in CDATA sections.
    Soap {
        /// The WSDL text.
        wsdl: String,
    },
}

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

/// The wire protocol of an operation.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Protocol {
    /// HTTP (OpenAPI or Swagger).
    Http,
    /// GraphQL over HTTP.
    Graphql,
    /// gRPC.
    Grpc,
    /// SOAP over HTTP.
    Soap,
}

/// The root type a GraphQL operation's field belongs to.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GraphqlOperationType {
    /// A field of `Query`.
    Query,
    /// A field of `Mutation`.
    Mutation,
    /// A field of `Subscription`.
    Subscription,
}

impl GraphqlOperationType {
    /// `query`, `mutation` or `subscription`, also the
    /// [`Display`](fmt::Display) form.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            GraphqlOperationType::Query => "query",
            GraphqlOperationType::Mutation => "mutation",
            GraphqlOperationType::Subscription => "subscription",
        }
    }
}

impl fmt::Display for GraphqlOperationType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The SOAP version of a binding.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SoapVersion {
    /// SOAP 1.1 (`text/xml`, `SOAPAction` header).
    #[serde(rename = "soap11")]
    Soap11,
    /// SOAP 1.2 (`application/soap+xml`).
    #[serde(rename = "soap12")]
    Soap12,
}

/// How an operation is reached on the wire.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Binding {
    /// `path` uses `{param}` placeholders.
    Http {
        /// The HTTP method.
        method: HttpMethod,
        /// The path template.
        path: String,
    },
    /// A root field of the `Query`, `Mutation` or `Subscription` type.
    Graphql {
        /// The root type.
        operation_type: GraphqlOperationType,
        /// The field name.
        field: String,
    },
    /// `service` is the short service name; `package` may be empty.
    Grpc {
        /// The protobuf package.
        package: String,
        /// The service name.
        service: String,
        /// The method name.
        method: String,
    },
    /// A WSDL operation reached through `service`/`port` at `address_path`.
    Soap {
        /// The WSDL service.
        service: String,
        /// The WSDL port.
        port: String,
        /// The WSDL operation.
        operation: String,
        /// The `soapAction` the binding declares, if any.
        soap_action: Option<String>,
        /// The SOAP version.
        version: SoapVersion,
        /// The path of the port's address.
        address_path: String,
    },
}

impl Binding {
    /// The gRPC request path, `/pkg.Service/Method` (`/Service/Method` for
    /// an empty package); `None` for other bindings.
    #[must_use]
    pub fn grpc_path(&self) -> Option<String> {
        match self {
            Binding::Grpc {
                package,
                service,
                method,
            } if package.is_empty() => Some(format!("/{service}/{method}")),
            Binding::Grpc {
                package,
                service,
                method,
            } => Some(format!("/{package}.{service}/{method}")),
            _ => None,
        }
    }
}

/// An HTTP method.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HttpMethod {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
    /// `HEAD`.
    Head,
    /// `OPTIONS`.
    Options,
}

impl HttpMethod {
    /// The method as sent on the wire (`GET`, `POST`...), also the
    /// [`Display`](fmt::Display) form.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Patch => "PATCH",
            HttpMethod::Delete => "DELETE",
            HttpMethod::Head => "HEAD",
            HttpMethod::Options => "OPTIONS",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an operation does. For the streaming kinds, the success
/// [`OutputVariant`]'s schema is the schema of ONE stream item (or of the
/// single response, for [`OperationKind::StreamClient`]).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    /// Reads without changing state.
    Query,
    /// Changes state as `Effect` says.
    Command(Effect),
    /// One request, a stream of responses.
    StreamServer,
    /// A stream of requests, one response.
    StreamClient,
    /// Streams in both directions.
    StreamBidi,
}

impl OperationKind {
    /// Whether the response is a stream of items.
    #[must_use]
    pub fn streams_response(&self) -> bool {
        matches!(
            self,
            OperationKind::StreamServer | OperationKind::StreamBidi
        )
    }

    /// Whether the request is a stream of items.
    #[must_use]
    pub fn streams_request(&self) -> bool {
        matches!(
            self,
            OperationKind::StreamClient | OperationKind::StreamBidi
        )
    }

    /// `query`, `create`, `update`, `delete`, `other`, `stream-server`,
    /// `stream-client` or `stream-bidi`.
    #[deprecated(since = "0.1.1", note = "use `OperationKind::as_str` or `Display`")]
    #[must_use]
    pub fn label(&self) -> &'static str {
        self.as_str()
    }

    /// `query`, `create`, `update`, `delete`, `other`, `stream-server`,
    /// `stream-client` or `stream-bidi`, also the [`Display`](fmt::Display)
    /// form.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            OperationKind::Query => "query",
            OperationKind::Command(Effect::Create) => "create",
            OperationKind::Command(Effect::Update) => "update",
            OperationKind::Command(Effect::Delete) => "delete",
            OperationKind::Command(Effect::Other) => "other",
            OperationKind::StreamServer => "stream-server",
            OperationKind::StreamClient => "stream-client",
            OperationKind::StreamBidi => "stream-bidi",
        }
    }
}

impl fmt::Display for OperationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a command does to its resource.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Creates a resource.
    Create,
    /// Changes an existing resource.
    Update,
    /// Removes a resource.
    Delete,
    /// Anything else (an action, a search by POST...).
    Other,
}

/// The writes a name says it makes and the nouns it makes them on: `create`,
/// `update` or `delete` starting it before an uppercase letter or `_`
/// (`deleteComment`), then ending it after a noun, at an uppercase letter
/// or after `_` (`issueUpdate`, `product_variant_delete`). Each noun is
/// lowercased, with `_` removed and one trailing `s` (not `ss`) dropped
/// (`issue`, `productvariant`); empty ones are left out. Whether a noun
/// names a record is the caller's to tell.
#[must_use]
pub fn write_nouns(name: &str) -> Vec<(Effect, String)> {
    const VERBS: [(&str, Effect); 3] = [
        ("create", Effect::Create),
        ("update", Effect::Update),
        ("delete", Effect::Delete),
    ];
    let noun = |raw: &str| {
        let mut n: String = raw.chars().filter(|c| *c != '_').collect();
        n.make_ascii_lowercase();
        if n.ends_with('s') && !n.ends_with("ss") {
            n.pop();
        }
        (!n.is_empty()).then_some(n)
    };
    let mut out = Vec::new();
    for (verb, effect) in VERBS {
        if let Some((head, rest)) = name.split_at_checked(verb.len())
            && head.eq_ignore_ascii_case(verb)
            && rest.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && let Some(n) = noun(rest)
        {
            out.push((effect, n));
        }
    }
    for (verb, effect) in VERBS {
        if let Some((head, tail)) = name
            .len()
            .checked_sub(verb.len())
            .and_then(|at| name.split_at_checked(at))
            && tail.eq_ignore_ascii_case(verb)
            && (tail.starts_with(|c: char| c.is_ascii_uppercase()) || head.ends_with('_'))
            && let Some(n) = noun(head)
        {
            out.push((effect, n));
        }
    }
    out
}

/// A request/response operation.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Operation {
    /// `operationId` or a `{method}_{path}` slug.
    pub id: String,
    /// The wire protocol.
    pub protocol: Protocol,
    /// How the operation is reached.
    pub binding: Binding,
    /// What the operation does.
    pub kind: OperationKind,
    /// The contract's summary (a WSDL operation's `wsdl:documentation`, of
    /// its portType operation then its binding operation).
    pub summary: Option<String>,
    /// The request schemas.
    pub input: InputSchemas,
    /// The declared responses.
    pub outputs: Vec<OutputVariant>,
    /// e.g. `orders`.
    pub resource_type: Option<String>,
    /// How the target resource is identified, for operations on one.
    pub identity: Option<Identity>,
    /// Description text and tags.
    pub semantic_hints: Vec<String>,
    /// Security requirements, any one of which satisfies the operation (OR
    /// across requirements). Empty means the operation is unsecured; a
    /// requirement with no schemes makes authentication optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security: Vec<SecurityRequirement>,
}

/// Where an API key is carried.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyLocation {
    /// A request header.
    Header,
    /// A query parameter.
    Query,
    /// A cookie.
    Cookie,
}

/// A credential form an operation accepts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SecurityScheme {
    /// `Authorization: Bearer <token>`.
    Bearer,
    /// `Authorization: Basic <base64(user:password)>`.
    Basic,
    /// A named header, query parameter or cookie.
    ApiKey {
        /// Where the key is carried.
        location: ApiKeyLocation,
        /// The header, parameter or cookie name.
        name: String,
    },
    /// An OAuth 2 access token (presented as a bearer token).
    #[serde(rename = "oauth2")]
    OAuth2 {
        /// The scopes the operation requires.
        scopes: Vec<String>,
    },
    /// An OpenID Connect token (presented as a bearer token).
    OpenIdConnect {
        /// The scopes the operation requires.
        scopes: Vec<String>,
    },
}

/// Schemes that must all be satisfied together (AND).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct SecurityRequirement {
    /// The schemes.
    pub schemes: Vec<SecurityScheme>,
}

/// The request schemas of an operation, each an object schema over its
/// parameters (or the body's schema).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct InputSchemas {
    /// Path parameters.
    pub path: Option<Value>,
    /// Query parameters.
    pub query: Option<Value>,
    /// Request headers.
    pub headers: Option<Value>,
    /// The request body (GraphQL arguments, gRPC and SOAP request messages).
    pub body: Option<Value>,
    /// Whether a request body must be present (OpenAPI 3
    /// `requestBody.required`, Swagger 2 `in: body` `required` or any
    /// required `formData` parameter).
    #[serde(default)]
    pub body_required: bool,
    /// Every request body the contract declares, by media type, when it
    /// declares more than one (an OpenAPI 3 `requestBody.content` with
    /// several entries); empty otherwise. `body` is the default among them:
    /// the one a request whose `Content-Type` matches none is held to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bodies: Vec<BodyVariant>,
}

/// One declared request body media type and its schema.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct BodyVariant {
    /// The media type as declared, parameters included
    /// (`application/json; domain-model=x.semanticpatch`).
    pub media_type: String,
    /// The body schema for requests sent as this media type.
    pub schema: Value,
}

/// The status an output variant answers.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum StatusSelector {
    /// Exactly this status.
    Code(u16),
    /// Any status no other variant declares.
    Default,
}

/// One declared response of an operation.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct OutputVariant {
    /// The status it answers.
    pub status: StatusSelector,
    /// The media type, when it declares one.
    pub content_type: Option<String>,
    /// The body schema; `None` for a response without a body.
    pub schema: Option<Value>,
    /// Response headers the contract declares, by name as written, each
    /// with its JSON Schema (`Retry-After`, `X-RateLimit-Remaining`).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub headers: serde_json::Map<String, Value>,
    /// What the contract says this response is ("The queued message."), when
    /// it says more than the status's reason phrase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The body examples a JSON response's media type gives (OpenAPI 3
    /// `content.<json>.example` or its `examples` entries' values, Swagger 2
    /// `examples.<json>`), the named ones in name order, at most four, each list in
    /// them cut to its first three items, none `null` or over 16 KiB as JSON. Kept apart
    /// from `schema`, so a prompt does not carry them: the faker reads them (an enum
    /// member's success value, and an id's shape in an object body). A schema's own
    /// examples stay in the schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<Value>,
}

/// How an operation names the resource it acts on.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Identity {
    /// The path parameter carrying the id.
    pub path_param: Option<String>,
    /// The resource's id field: a top-level member (`id`), or a dotted path to a member
    /// of an object member (`metadata.name`, an object-metadata convention). A dotted
    /// field is read as a path only where the record has no member of that very name
    /// (see [`member_at`]), so a plain field reads as it always has.
    pub field: String,
    /// Top-level request-body field carrying the target id (non-HTTP protocols).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_field: Option<String>,
    /// The response field the path parameter names when it is not `field`:
    /// GitHub's `issue_number` reads by `number`, Jira's `issueIdOrKey` by
    /// `key` (or `field`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_field: Option<String>,
    /// Where the answer holds the record, when it is not the answer itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<RecordAt>,
}

/// Where an answer holds the record its operation's identity is of.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordAt {
    /// A member of an envelope: Square's `{"payment": {...}}`.
    Member(String),
    /// The one item of an array: SendGrid's `GET /bounces/{email}` answering
    /// `[{"email": ...}]`, or none when nothing matches.
    Item,
    /// The one item of an array member of an envelope: an answer of
    /// `{"Id": ..., "Status": ..., "Contacts": [{"ContactID": ...}]}` for one contact.
    MemberItem(String),
    /// Deeper than the three forms above: the RFC 6901 reference tokens of a
    /// world description's `answer.record` (`/data/result/0` is
    /// `["data", "result", "0"]`). A token `"0"` is the one item of an array
    /// where the value there is an array, and a member named `0` otherwise. A world
    /// description writes it, and the GraphQL import for a create whose payload holds
    /// its record through a Relay edge (`["noteEdge", "node"]`).
    Pointer(Vec<String>),
}

/// The value `tokens` lead to in `value` (see [`RecordAt::Pointer`]): an object's
/// member, or the one item of an array at a `"0"`. `None` where a step is missing or
/// an array does not hold exactly one object.
fn walk_tokens<'a>(value: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    tokens.iter().try_fold(value, |at, token| match at {
        Value::Array(items) if token == "0" => match items.as_slice() {
            [one] if one.is_object() => Some(one),
            _ => None,
        },
        Value::Object(map) => map.get(token),
        _ => None,
    })
}

/// [`walk_tokens`], mutably.
fn walk_tokens_mut<'a>(value: &'a mut Value, tokens: &[String]) -> Option<&'a mut Value> {
    tokens.iter().try_fold(value, |at, token| match at {
        Value::Array(items) if token == "0" => match items.as_mut_slice() {
            [one] if one.is_object() => Some(one),
            _ => None,
        },
        Value::Object(map) => map.get_mut(token),
        _ => None,
    })
}

/// `record` placed at `tokens` in a copy of `at` (the answer's other members, kept
/// beside it): a `"0"` over an array, or where nothing is there, is an array holding
/// the one item; any other token is an object's member.
fn place_at(at: Option<&Value>, tokens: &[String], record: Value) -> Value {
    let Some((token, rest)) = tokens.split_first() else {
        return record;
    };
    if token == "0" && at.is_none_or(Value::is_array) {
        let inner = place_at(at.and_then(|a| a.get(0)), rest, record);
        return Value::Array(vec![inner]);
    }
    let mut envelope = at.and_then(Value::as_object).cloned().unwrap_or_default();
    let inner = place_at(envelope.get(token), rest, record);
    envelope.insert(token.clone(), inner);
    Value::Object(envelope)
}

impl Identity {
    /// The record `answer` holds: the answer itself, the member of its envelope, or
    /// its one item. `None` when it holds none, or an array holds several.
    #[must_use]
    pub fn record_in<'a>(&self, answer: &'a Value) -> Option<&'a Value> {
        match &self.record {
            None => Some(answer),
            Some(RecordAt::Member(member)) => answer.get(member).filter(|v| v.is_object()),
            Some(RecordAt::Item) => match answer.as_array()?.as_slice() {
                [one] if one.is_object() => Some(one),
                _ => None,
            },
            Some(RecordAt::MemberItem(member)) => {
                match answer.get(member)?.as_array()?.as_slice() {
                    [one] if one.is_object() => Some(one),
                    _ => None,
                }
            }
            Some(RecordAt::Pointer(tokens)) => {
                walk_tokens(answer, tokens).filter(|v| v.is_object())
            }
        }
    }

    /// [`Identity::record_in`], mutably.
    pub fn record_in_mut<'a>(&self, answer: &'a mut Value) -> Option<&'a mut Value> {
        match &self.record {
            None => Some(answer),
            Some(RecordAt::Member(member)) => answer.get_mut(member).filter(|v| v.is_object()),
            Some(RecordAt::Item) => match answer.as_array_mut()?.as_mut_slice() {
                [one] if one.is_object() => Some(one),
                _ => None,
            },
            Some(RecordAt::MemberItem(member)) => {
                match answer.get_mut(member)?.as_array_mut()?.as_mut_slice() {
                    [one] if one.is_object() => Some(one),
                    _ => None,
                }
            }
            Some(RecordAt::Pointer(tokens)) => {
                walk_tokens_mut(answer, tokens).filter(|v| v.is_object())
            }
        }
    }

    /// `record` as the answer holds it: in its envelope, with `rest` (the envelope's
    /// other members) beside it, or as the one item of an array.
    #[must_use]
    pub fn answer_holding(&self, record: Value, rest: Option<&Value>) -> Value {
        match &self.record {
            None => record,
            Some(RecordAt::Member(member)) => {
                let mut envelope = rest.and_then(Value::as_object).cloned().unwrap_or_default();
                envelope.insert(member.clone(), record);
                Value::Object(envelope)
            }
            Some(RecordAt::Item) => Value::Array(vec![record]),
            Some(RecordAt::MemberItem(member)) => {
                let mut envelope = rest.and_then(Value::as_object).cloned().unwrap_or_default();
                envelope.insert(member.clone(), Value::Array(vec![record]));
                Value::Object(envelope)
            }
            Some(RecordAt::Pointer(tokens)) => place_at(rest, tokens, record),
        }
    }

    /// The envelope member holding the record, as [`RecordAt::Member`] or
    /// [`RecordAt::MemberItem`] name it, or the first token of a
    /// [`RecordAt::Pointer`] (the top-level member the record is somewhere in);
    /// `None` for an answer that is the record or an array.
    #[must_use]
    pub fn envelope_member(&self) -> Option<&str> {
        match &self.record {
            Some(RecordAt::Member(member) | RecordAt::MemberItem(member)) => Some(member),
            Some(RecordAt::Pointer(tokens)) => tokens.first().map(String::as_str),
            None | Some(RecordAt::Item) => None,
        }
    }

    /// The objects an answer holds its record in, outermost first: each as the tokens
    /// leading to it from the answer and the member of it the record is in or under.
    /// One level, the answer itself, for [`RecordAt::Member`] and
    /// [`RecordAt::MemberItem`]; for a [`RecordAt::Pointer`] one per token, but a
    /// `"0"` past the first (an array, not an object around the record):
    /// `/noteEdge/node` is the answer around `noteEdge`, then `noteEdge` around
    /// `node`. Empty for an answer that is the record or an array.
    #[must_use]
    pub fn envelope_levels(&self) -> Vec<(&[String], &str)> {
        match &self.record {
            Some(RecordAt::Member(member) | RecordAt::MemberItem(member)) => {
                vec![(&[], member.as_str())]
            }
            Some(RecordAt::Pointer(tokens)) => (0..tokens.len())
                .filter(|&i| i == 0 || tokens[i] != "0")
                .map(|i| (&tokens[..i], tokens[i].as_str()))
                .collect(),
            None | Some(RecordAt::Item) => Vec::new(),
        }
    }

    /// The member the path's value is in: [`Identity::path_field`] where the path
    /// names another member than the key and only it (`/issues/{issue_iid}` the `iid`),
    /// else the key. A parameter whose words name the key too (Jira's `issueIdOrKey`
    /// names `id`) may hold either, so it is the key, and a record the key finds is it.
    #[must_use]
    pub fn path_member(&self) -> &str {
        match (&self.path_field, &self.path_param) {
            (Some(named), Some(param)) if !names_member(param, &self.field) => named,
            _ => &self.field,
        }
    }

    /// The record's key, as [`member_at`] reads [`Identity::field`].
    #[must_use]
    pub fn id_in<'a>(&self, record: &'a Value) -> Option<&'a Value> {
        member_at(record, &self.field)
    }
}

/// The member of `record` that `field` names: the member of that very name, else, for
/// a dotted field whose record has no member of that name (an [`Identity::field`] of
/// `metadata.name`, a key held in a nested object), the member each step names in
/// turn. `None` when a step is missing or is not an object.
#[must_use]
pub fn member_at<'a>(record: &'a Value, field: &str) -> Option<&'a Value> {
    if let Some(found) = record.get(field) {
        return Some(found);
    }
    if !field.contains('.') {
        return None;
    }
    field.split('.').try_fold(record, |at, step| at.get(step))
}

/// [`member_at`], mutably.
pub fn member_at_mut<'a>(record: &'a mut Value, field: &str) -> Option<&'a mut Value> {
    if !field.contains('.') || record.get(field).is_some() {
        return record.get_mut(field);
    }
    field
        .split('.')
        .try_fold(record, |at, step| at.get_mut(step))
}

/// Sets the member of object `record` that `field` names, as [`member_at`] reads it, to
/// `value`. A dotted field's missing steps are added as objects; a step that is there
/// but not an object is left as it is, and nothing is set. Whether it was set.
pub fn set_member_at(record: &mut Value, field: &str, value: Value) -> bool {
    let Some(obj) = record.as_object_mut() else {
        return false;
    };
    if !field.contains('.') || obj.contains_key(field) {
        obj.insert(field.to_owned(), value);
        return true;
    }
    let mut steps: Vec<&str> = field.split('.').collect();
    let Some(last) = steps.pop() else {
        return false;
    };
    let mut at = obj;
    for step in steps {
        let next = at
            .entry(step.to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        let Some(next) = next.as_object_mut() else {
            return false;
        };
        at = next;
    }
    at.insert(last.to_owned(), value);
    true
}

/// The last step of `field` ([`member_at`]): the member's own name, `name` for
/// `metadata.name`, and the field itself when it is not dotted.
#[must_use]
pub fn leaf_member(field: &str) -> &str {
    field.rsplit('.').next().unwrap_or(field)
}

/// The words of a name, split at `_`, `-`, `.` and changes of case: `issueIdOrKey` is
/// `issue Id Or Key`, `task_gid` is `task gid`, `HTTPStatus` is `HTTP Status`.
#[must_use]
pub fn words(name: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = name.char_indices().collect();
    let mut words = Vec::new();
    let mut start = None;
    for (k, &(at, c)) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if let Some(from) = start.take() {
                words.push(&name[from..at]);
            }
            continue;
        }
        let prev = k.checked_sub(1).map(|p| chars[p].1);
        let next = chars.get(k + 1).map(|n| n.1);
        let starts_word = c.is_uppercase()
            && prev.is_some_and(|p| {
                p.is_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if starts_word && let Some(from) = start.take() {
            words.push(&name[from..at]);
        }
        start.get_or_insert(at);
    }
    if let Some(from) = start {
        words.push(&name[from..]);
    }
    words
}

/// A name lowercased without its separators, so `id_or_key` and `IdOrKey` are one.
#[must_use]
pub fn joined_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A member name with ASCII case, `_` and `-` left out: `SmsUrl`, `sms_url` and
/// `sms-url` are one member (a form API's request parameter and its record's member).
#[must_use]
pub fn member_key(member: &str) -> String {
    member
        .chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The one of `members` whose [`member_key`] is `name`'s; `None` when none is, or more
/// than one is (`sms_url` and `smsUrl` both). A name listed twice is one member.
#[must_use]
pub fn member_named<'m>(name: &str, members: impl IntoIterator<Item = &'m str>) -> Option<&'m str> {
    let key = member_key(name);
    let mut matching = members.into_iter().filter(|m| member_key(m) == key);
    let found = matching.next()?;
    matching.all(|m| m == found).then_some(found)
}

/// Whether `name` is, or ends with the [`words`] of, `tail`, separators and case aside:
/// `next_page_token` ends with `page_token` and `pageToken`, not with `token_id`.
#[must_use]
pub fn ends_with_words(name: &str, tail: &str) -> bool {
    let wanted = joined_name(tail);
    let words = words(name);
    (0..words.len()).any(|from| joined_name(&words[from..].concat()) == wanted)
}

/// Whether a run of `name`'s [`words`] names `member`, separators and case aside:
/// `issueIdOrKey` names `id`, `key` and `id_or_key`; `issue_iid` names `iid`, not `id`.
#[must_use]
pub fn names_member(name: &str, member: &str) -> bool {
    let words = words(name);
    let member = joined_name(member);
    (0..words.len()).any(|from| {
        (from + 1..=words.len()).any(|to| joined_name(&words[from..to].concat()) == member)
    })
}

/// Whether a path parameter's name is a bare id with no resource in it (`id`,
/// `Id`, `_id`). Such a name says nothing about a member of the same name in
/// an action's answer, which is the answer's own; `bookingId` and `intent` do.
#[must_use]
pub fn is_generic_id(name: &str) -> bool {
    name.strip_prefix('_')
        .unwrap_or(name)
        .eq_ignore_ascii_case("id")
}

/// What a word and a member name share when one names the other: lower case, with
/// no plural ending or final `e` or `y`, so `track` and `tracks`, `category` and
/// `categories`, `release` and `releases` meet. Cheap and approximate.
#[must_use]
pub fn stem(word: &str) -> String {
    let word = word.to_lowercase();
    let base = word.as_str();
    let singular = if let Some(root) = base.strip_suffix("ies").filter(|r| r.len() >= 2) {
        return format!("{root}i");
    } else if let Some(root) = base.strip_suffix("es").filter(|r| r.len() >= 2) {
        root
    } else if base.len() >= 3
        && base.ends_with('s')
        && !["ss", "us", "is"].iter().any(|e| base.ends_with(e))
    {
        &base[..base.len() - 1]
    } else {
        base
    };
    let trimmed = singular
        .strip_suffix('e')
        .filter(|r| r.len() >= 2)
        .unwrap_or(singular);
    match trimmed.strip_suffix('y').filter(|r| r.len() >= 2) {
        Some(root) => format!("{root}i"),
        None => trimmed.to_string(),
    }
}

impl Bundle {
    /// The payload definition of the webhook `op_id` fires as `event_type`:
    /// a callback of the operation, else a webhook named (ASCII
    /// case-insensitively) after the event type or the operation id.
    #[must_use]
    pub fn webhook_for(&self, op_id: &str, event_type: &str) -> Option<&WebhookDef> {
        self.webhooks
            .iter()
            .find(|w| w.operation.as_deref() == Some(op_id))
            .or_else(|| {
                self.webhooks.iter().find(|w| {
                    w.name.eq_ignore_ascii_case(event_type) || w.name.eq_ignore_ascii_case(op_id)
                })
            })
    }

    /// The first operation's protocol; [`Protocol::Http`] when there are none.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        self.operations
            .first()
            .map_or(Protocol::Http, |o| o.protocol)
    }

    /// The operation with [`Operation::id`] `id`.
    #[must_use]
    pub fn operation(&self, id: &str) -> Option<&Operation> {
        self.operations.iter().find(|o| o.id == id)
    }

    /// The channel with [`Channel::id`] `id`.
    #[must_use]
    pub fn channel(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// Full names (`pkg.Service`, or `Service` without a package) of the
    /// gRPC services this bundle's operations bind to, sorted.
    #[must_use]
    pub fn grpc_services(&self) -> std::collections::BTreeSet<String> {
        self.operations
            .iter()
            .filter_map(|op| match &op.binding {
                Binding::Grpc {
                    package, service, ..
                } if package.is_empty() => Some(service.clone()),
                Binding::Grpc {
                    package, service, ..
                } => Some(format!("{package}.{service}")),
                _ => None,
            })
            .collect()
    }

    /// `schema` with its `$ref`s to `#/$defs/<name>` followed into
    /// [`Bundle::defs`] (at most 16 hops, so a cycle ends); `schema` itself
    /// when it is not such a reference or its definition is missing.
    #[must_use]
    pub fn resolve<'a>(&'a self, mut schema: &'a Value) -> &'a Value {
        for _ in 0..16 {
            let Some(target) = schema
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/$defs/"))
                .and_then(|rest| self.def_target(rest))
            else {
                break;
            };
            schema = target;
        }
        schema
    }

    /// The schema `rest` (a `$ref` after `#/$defs/`) names: a definition by
    /// its name (raw, or RFC 6901-unescaped), or, split at the first `/`, a
    /// definition followed by an RFC 6901 pointer into its interior
    /// (`Folder/properties/meta`).
    fn def_target(&self, rest: &str) -> Option<&Value> {
        let unescape = |t: &str| t.replace("~1", "/").replace("~0", "~");
        if let Some(d) = self
            .defs
            .get(rest)
            .or_else(|| self.defs.get(&unescape(rest)))
        {
            return Some(d);
        }
        let (name, tail) = rest.split_once('/')?;
        self.defs.get(&unescape(name))?.pointer(&format!("/{tail}"))
    }

    /// Clone `schema` with this bundle's definitions attached as `$defs`, so
    /// it can be validated or faked standalone.
    #[must_use]
    pub fn with_defs(&self, schema: &Value) -> Value {
        attach_defs(schema, self.defs.clone())
    }

    /// Like [`Bundle::with_defs`], but attaches only the definitions
    /// reachable from `schema` through `#/$defs/...` references (the
    /// transitive closure), keeping prompts and validators small.
    #[must_use]
    pub fn with_reachable_defs(&self, schema: &Value) -> Value {
        let mut reachable = Map::new();
        let mut pending: Vec<String> = Vec::new();
        collect_def_refs(schema, &mut pending);
        while let Some(name) = pending.pop() {
            if reachable.contains_key(&name) {
                continue;
            }
            if let Some(def) = self.defs.get(&name) {
                collect_def_refs(def, &mut pending);
                reachable.insert(name, def.clone());
            }
        }
        attach_defs(schema, reachable)
    }
}

/// A channel's direction from the mock's point of view.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Mockingbird produces messages on the channel.
    Publish,
    /// Mockingbird consumes messages from the channel.
    Subscribe,
}

/// Where a channel's messages travel. Topics, routing keys and paths keep
/// the contract's `{param}` placeholders.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ChannelBinding {
    /// A Kafka topic.
    Kafka {
        /// The topic.
        topic: String,
        /// The partition count the contract suggests.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partitions_hint: Option<u32>,
    },
    /// An AMQP 0-9-1 exchange and routing key.
    Amqp {
        /// `""` is the default exchange.
        exchange: String,
        /// `direct`, `topic`, `fanout` or `headers`.
        exchange_type: String,
        /// The routing key.
        routing_key: String,
        /// The queue consumed from, when the contract names one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue: Option<String>,
    },
    /// An MQTT topic.
    Mqtt {
        /// The topic.
        topic: String,
        /// 0..=2.
        qos: u8,
        /// Whether published messages are retained.
        retain: bool,
    },
    /// A WebSocket path.
    #[serde(rename = "websocket")]
    WebSocket {
        /// The path.
        path: String,
    },
}

impl ChannelBinding {
    /// `kafka`, `amqp`, `mqtt` or `websocket`.
    #[must_use]
    pub fn protocol(&self) -> &'static str {
        match self {
            ChannelBinding::Kafka { .. } => "kafka",
            ChannelBinding::Amqp { .. } => "amqp",
            ChannelBinding::Mqtt { .. } => "mqtt",
            ChannelBinding::WebSocket { .. } => "websocket",
        }
    }

    /// The Kafka topic, the AMQP routing key (the queue when the routing
    /// key is empty), the MQTT topic or the WebSocket path.
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            ChannelBinding::Kafka { topic, .. } | ChannelBinding::Mqtt { topic, .. } => topic,
            ChannelBinding::Amqp {
                routing_key, queue, ..
            } if routing_key.is_empty() => queue.as_deref().unwrap_or(routing_key),
            ChannelBinding::Amqp { routing_key, .. } => routing_key,
            ChannelBinding::WebSocket { path } => path,
        }
    }
}

/// Which resource changes fire a [`Trigger::OnStateChange`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum StateChangeKind {
    /// Creates and replacements.
    Upserted,
    /// Deletes.
    Deleted,
    /// Every change.
    #[default]
    Any,
}

/// When a publish channel produces a message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Every `every` (serialized as whole milliseconds, `every_ms`).
    Schedule {
        /// The interval, at least [`MIN_SCHEDULE_INTERVAL`].
        #[serde(rename = "every_ms", with = "duration_ms")]
        every: Duration,
    },
    /// A 5- or 6-field cron expression (see [`Trigger::normalized_cron`]).
    Cron {
        /// The expression.
        expr: String,
    },
    /// When a resource of `resource_type` changes in the mock's state.
    OnStateChange {
        /// The resource type watched.
        resource_type: String,
        /// Which changes fire.
        #[serde(default)]
        kind: StateChangeKind,
    },
    /// Only on demand.
    Manual,
}

impl Trigger {
    /// A 5-field expression gains a leading seconds field (`0 ` + expr);
    /// anything else is returned trimmed.
    #[must_use]
    pub fn normalized_cron(expr: &str) -> String {
        let trimmed = expr.trim();
        if trimmed.split_whitespace().count() == 5 {
            format!("0 {trimmed}")
        } else {
            trimmed.to_string()
        }
    }
}

mod duration_ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        u64::deserialize(d).map(Duration::from_millis)
    }
}

/// Where a subscribe channel answers each consumed message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Reply {
    /// The id of a [`Direction::Publish`] channel.
    pub channel: String,
    /// A message header naming the reply address, overriding the channel's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address_header: Option<String>,
}

/// How a consumed message changes the mock's state.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct StateEffect {
    /// The resource type changed.
    pub resource_type: String,
    /// The message field carrying the resource id.
    pub id_field: String,
    /// Deletes the resource instead of upserting the message as it.
    #[serde(default)]
    pub delete: bool,
}

/// An event-driven channel.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Channel {
    /// Unique within the bundle.
    pub id: String,
    /// A human-readable name.
    pub title: String,
    /// As in the contract, with `{param}` placeholders kept.
    pub address: String,
    /// Where the messages travel.
    pub binding: ChannelBinding,
    /// Whether the mock produces or consumes.
    pub direction: Direction,
    /// JSON Schema 2020-12; a `oneOf` over the messages when several.
    pub message_schema: Value,
    /// The contract's names of the messages.
    pub message_names: Vec<String>,
    /// Usually `application/json`.
    pub content_type: String,
    /// The schema of the message key (Kafka), if declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_schema: Option<Value>,
    /// The schema of the message headers, if declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_schema: Option<Value>,
    /// Address parameter name → schema.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub parameters: Map<String, Value>,
    /// When a publish channel produces (see [`Channel::effective_triggers`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<Trigger>,
    /// Where a subscribe channel answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Reply>,
    /// How a consumed message changes the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_effect: Option<StateEffect>,
    /// Description text and tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub semantic_hints: Vec<String>,
}

impl Channel {
    /// Publish channels: their triggers, or `[Manual]` when none are
    /// declared. Subscribe channels never fire triggers.
    #[must_use]
    pub fn effective_triggers(&self) -> Vec<Trigger> {
        self.effective_trigger_slice().to_vec()
    }

    /// [`Channel::effective_triggers`] without the copy.
    #[must_use]
    pub fn effective_trigger_slice(&self) -> &[Trigger] {
        static MANUAL: [Trigger; 1] = [Trigger::Manual];
        match self.direction {
            Direction::Publish if self.triggers.is_empty() => &MANUAL,
            Direction::Publish => &self.triggers,
            Direction::Subscribe => &[],
        }
    }
}

fn attach_defs(schema: &Value, defs: Map<String, Value>) -> Value {
    let mut out = schema.clone();
    match out.as_object_mut() {
        Some(obj) => {
            obj.insert("$defs".into(), Value::Object(defs));
            out
        }
        // Boolean schemas (`true`/`false`) cannot carry `$defs`; wrap them.
        None => {
            let mut obj = Map::new();
            obj.insert("allOf".into(), Value::Array(vec![out]));
            obj.insert("$defs".into(), Value::Object(defs));
            Value::Object(obj)
        }
    }
}

/// Push the definition name of every `#/$defs/<name>[/...]` reference in
/// `value` (JSON-pointer unescaped).
fn collect_def_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(obj) => {
            for (k, v) in obj {
                if k == "$ref"
                    && let Some(r) = v.as_str()
                    && let Some(rest) = r.strip_prefix("#/$defs/")
                {
                    let name = rest.split('/').next().unwrap_or(rest);
                    out.push(name.replace("~1", "/").replace("~0", "~"));
                } else {
                    collect_def_refs(v, out);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_def_refs(v, out);
            }
        }
        _ => {}
    }
}

impl Operation {
    /// Whether this is an action route: an HTTP call on a resource named
    /// earlier in its path (`POST /payment_intents/{intent}/confirm`), so
    /// its identity's path parameter is not the path's last segment.
    #[must_use]
    pub fn is_action(&self) -> bool {
        let Binding::Http { path, .. } = &self.binding else {
            return false;
        };
        let Some(param) = self.identity.as_ref().and_then(|i| i.path_param.as_deref()) else {
            return false;
        };
        let last = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or_default();
        !last.contains(&format!("{{{param}}}"))
    }

    /// Whether path parameter `param` names the record this operation writes
    /// itself: an HTTP `PUT` (whose target URI is the resource it stores, RFC
    /// 9110 section 9.3.4) whose route's last segment is that parameter
    /// (`PUT /buckets/{name}`). A `POST`'s path parameter names the collection
    /// or parent it posts to (section 9.3.3), so it never does.
    #[must_use]
    pub fn route_names_record(&self, param: &str) -> bool {
        let Binding::Http {
            method: HttpMethod::Put,
            path,
        } = &self.binding
        else {
            return false;
        };
        let last = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or_default();
        last.matches('{').count() == 1 && last.contains(&format!("{{{param}}}"))
    }

    /// The schema of one response stream item (the single response, for
    /// client streaming): the success output's schema, for streaming kinds.
    #[must_use]
    pub fn stream_item_schema(&self) -> Option<&Value> {
        match self.kind {
            OperationKind::StreamServer
            | OperationKind::StreamClient
            | OperationKind::StreamBidi => self.success_output().and_then(|o| o.schema.as_ref()),
            _ => None,
        }
    }

    /// A human-readable call target: `GET /orders/{id}`, `query user`,
    /// `/pkg.Service/Method` or `Service/Port Operation`.
    #[must_use]
    pub fn target(&self) -> String {
        match &self.binding {
            Binding::Http { method, path } => format!("{method} {path}"),
            Binding::Graphql {
                operation_type,
                field,
            } => format!("{operation_type} {field}"),
            Binding::Grpc { .. } => self.binding.grpc_path().unwrap_or_default(),
            Binding::Soap {
                service,
                port,
                operation,
                ..
            } => format!("{service}/{port} {operation}"),
        }
    }

    /// Lowest `Code` in 200..=299, else `Default`.
    #[must_use]
    pub fn success_output(&self) -> Option<&OutputVariant> {
        self.outputs
            .iter()
            .filter_map(|o| match o.status {
                StatusSelector::Code(c) if (200..300).contains(&c) => Some((c, o)),
                _ => None,
            })
            .min_by_key(|(c, _)| *c)
            .map(|(_, o)| o)
            .or_else(|| self.default_output())
    }

    /// Exact `Code` match, else `Default`.
    #[must_use]
    pub fn output_for_status(&self, code: u16) -> Option<&OutputVariant> {
        self.outputs
            .iter()
            .find(|o| o.status == StatusSelector::Code(code))
            .or_else(|| self.default_output())
    }

    /// Whether `op` declares a response for the error status `code`: by that very
    /// code, else, for a 4xx or 5xx, by a `default` response, which covers every status
    /// the operation does not list.
    #[must_use]
    pub fn declares_status(&self, code: u16) -> bool {
        self.outputs.iter().any(|o| match o.status {
            StatusSelector::Code(c) => c == code,
            StatusSelector::Default => (400..600).contains(&code),
        })
    }

    /// First exact match from `preferred`, else any 4xx `Code`.
    #[must_use]
    pub fn error_output(&self, preferred: &[u16]) -> Option<&OutputVariant> {
        preferred
            .iter()
            .find_map(|c| {
                self.outputs
                    .iter()
                    .find(|o| o.status == StatusSelector::Code(*c))
            })
            .or_else(|| {
                self.outputs.iter().find(
                    |o| matches!(o.status, StatusSelector::Code(c) if (400..500).contains(&c)),
                )
            })
    }

    fn default_output(&self) -> Option<&OutputVariant> {
        self.outputs
            .iter()
            .find(|o| o.status == StatusSelector::Default)
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;
    use serde_json::{Map, json};

    fn bundle(defs: Map<String, Value>) -> Bundle {
        Bundle {
            id: "t".into(),
            title: "t".into(),
            version: "1".into(),
            description: None,
            source_digest: String::new(),
            operations: vec![],
            defs,
            protocol_payload: None,
            channels: vec![],
            webhooks: vec![],
            api_key_names: None,
            inferred: false,
            example_links: Vec::new(),
        }
    }

    #[test]
    fn resolve_follows_ref_into_definition_interior() {
        let mut defs = Map::new();
        defs.insert(
            "X".into(),
            json!({"type": "object", "properties": {
                "y": {"$ref": "#/$defs/Y"},
                "a~b": {"type": "integer"}
            }}),
        );
        defs.insert("Y".into(), json!({"type": "string"}));
        defs.insert("Odd/Name".into(), json!({"type": "boolean"}));
        let b = bundle(defs);
        assert_eq!(
            b.resolve(&json!({"$ref": "#/$defs/X/properties/y"})),
            &json!({"type": "string"})
        );
        assert_eq!(
            b.resolve(&json!({"$ref": "#/$defs/X/properties/a~0b"})),
            &json!({"type": "integer"})
        );
        // A definition whose name holds `/`, written escaped, still resolves.
        assert_eq!(
            b.resolve(&json!({"$ref": "#/$defs/Odd~1Name"})),
            &json!({"type": "boolean"})
        );
        // A pointer to nothing is left as it is.
        let missing = json!({"$ref": "#/$defs/X/properties/z"});
        assert_eq!(b.resolve(&missing), &missing);
        // Cycles stay bounded.
        let mut defs = Map::new();
        defs.insert("L".into(), json!({"$ref": "#/$defs/L"}));
        let b = bundle(defs);
        let l = json!({"$ref": "#/$defs/L"});
        assert!(b.resolve(&l).get("$ref").is_some());
    }
}

#[cfg(test)]
mod member_path_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_member_is_named_by_its_key_when_exactly_one_member_has_it() {
        assert_eq!(member_key("SmsUrl"), "smsurl");
        assert_eq!(member_key("sms-url"), member_key("sms_url"));
        let members = ["sms_url", "friendly_name", "friendly_name"];
        assert_eq!(member_named("SmsUrl", members), Some("sms_url"));
        assert_eq!(member_named("FriendlyName", members), Some("friendly_name"));
        assert_eq!(member_named("To", members), None);
        assert_eq!(member_named("SmsUrl", ["sms_url", "smsUrl"]), None);
    }

    #[test]
    fn a_dotted_field_reads_a_nested_member_unless_the_record_has_one_of_its_name() {
        let record = json!({"metadata": {"name": "web"}, "odata.id": "x"});
        assert_eq!(member_at(&record, "metadata.name"), Some(&json!("web")));
        assert_eq!(member_at(&record, "odata.id"), Some(&json!("x")));
        assert_eq!(member_at(&record, "metadata.uid"), None);
        assert_eq!(member_at(&record, "name"), None);
        assert_eq!(
            member_at(&json!({"metadata": "flat"}), "metadata.name"),
            None
        );
    }

    #[test]
    fn setting_a_dotted_field_adds_the_missing_steps_and_keeps_the_rest() {
        let mut record = json!({"metadata": {"uid": "u"}});
        assert!(set_member_at(&mut record, "metadata.name", json!("web")));
        assert_eq!(record, json!({"metadata": {"uid": "u", "name": "web"}}));
        let mut bare = json!({});
        assert!(set_member_at(&mut bare, "a.b", json!(1)));
        assert_eq!(bare, json!({"a": {"b": 1}}));
        let mut flat = json!({"metadata": "flat"});
        assert!(!set_member_at(&mut flat, "metadata.name", json!("web")));
        assert_eq!(flat, json!({"metadata": "flat"}));
        let mut plain = json!({"id": 1});
        assert!(set_member_at(&mut plain, "id", json!(2)));
        assert_eq!(plain, json!({"id": 2}));
        if let Some(name) = member_at_mut(&mut record, "metadata.name") {
            *name = json!("api");
        }
        assert_eq!(member_at(&record, "metadata.name"), Some(&json!("api")));
        assert_eq!(leaf_member("metadata.name"), "name");
        assert_eq!(leaf_member("id"), "id");
    }
}
