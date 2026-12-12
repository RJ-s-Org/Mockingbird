//! A faked success answer takes, for an enum member, a value the contract gives a
//! success: the value the operation's own 2xx example uses, else a value the contract
//! does not tie to an error (one the same member of a non-2xx response of the
//! operation, or of the API, lists). With neither signal the draw is as before.

use std::collections::BTreeSet;

use mb_engine::{Engine, EngineConfig, GenerationContext, OperationCall};
use mb_import::compile;
use mb_mcm::Bundle;
use serde_json::{Map, Value, json};

fn offline() -> Engine {
    Engine::new(None, EngineConfig::default())
}

pub(crate) fn ctx() -> GenerationContext<'static> {
    GenerationContext {
        related: &[],
        target: None,
        forced_status: None,
        scenario: None,
        response_schema: None,
        earlier_requests: &[],
        earlier_own_body: None,
        earlier_answers: &[],
        earlier_writes: &[],
        earlier_origins: &[],
        served_cursors: &[],
        created_since: &[],
        alongside: &[],
        same_values: &[],
        changes_by_effects: false,
        update_guard: None,
        answer_records: None,
        restates: None,
        shown_target: None,
    }
}

/// `GET /trips/{coordinates}` (operation `optimize`) whose `200` body has a required
/// `code` listing success and error codes alike, as a hand-written routing contract
/// does. `success` is extra keywords of the `200`'s body schema (an example), `error`
/// the `422`'s body schema, `other` the schema of a `400` of another operation.
fn contract(success: &str, error: &str, other: &str) -> Bundle {
    contract_at(success, error, other, "\"400\"")
}

/// [`contract`], with the other operation's error response at `other_status` (a
/// status, or `default`).
fn contract_at(success: &str, error: &str, other: &str, other_status: &str) -> Bundle {
    let src = format!(
        r##"
openapi: 3.0.3
info: {{title: Routing, version: "1"}}
components:
  schemas:
    Trip:
      type: object
      required: [code]
      properties:
        code: {{type: string, enum: [Fine, NoRoute, NoSegment, InvalidInput]}}
        message: {{type: string}}
        distance: {{type: number}}
paths:
  /trips/{{coordinates}}:
    get:
      operationId: optimize
      parameters: [{{name: coordinates, in: path, required: true, schema: {{type: string}}}}]
      responses:
        "200":
          description: OK
          content:
            application/json:
              schema: {{allOf: [{{$ref: "#/components/schemas/Trip"}}]{success}}}
        "422":
          description: Unprocessable
          content: {{application/json: {{schema: {error}}}}}
  /status:
    get:
      operationId: status
      responses:
        "200": {{description: OK, content: {{application/json: {{schema: {{type: object, properties: {{ok: {{type: boolean}}}}}}}}}}}}
        {other_status}:
          description: Bad
          content: {{application/json: {{schema: {other}}}}}
"##
    );
    compile(src.as_bytes()).unwrap()
}

const PLAIN_ERROR: &str = "{type: object, properties: {message: {type: string}}}";

/// The `code` values 40 faked `optimize` answers (different coordinates) give.
fn codes(bundle: &Bundle) -> BTreeSet<String> {
    let op = bundle.operation("optimize").unwrap();
    (0..40)
        .map(|i| {
            let mut path_params = Map::new();
            path_params.insert("coordinates".into(), json!(format!("{i},1;2,{i}")));
            let call = OperationCall {
                operation_id: "optimize".into(),
                path_params,
                ..OperationCall::default()
            };
            let out =
                futures::executor::block_on(offline().generate(bundle, op, &call, ctx())).unwrap();
            assert_eq!(out.status, 200);
            let body: Value = out.body.unwrap();
            body["code"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn the_value_the_success_example_uses_is_drawn() {
    let bundle = contract(
        ", example: {code: NoSegment, distance: 12.5}",
        PLAIN_ERROR,
        PLAIN_ERROR,
    );
    assert_eq!(codes(&bundle), BTreeSet::from(["NoSegment".to_owned()]));
}

#[test]
fn values_an_error_response_of_the_operation_lists_are_not_drawn() {
    let bundle = contract(
        "",
        "{type: object, properties: {code: {type: string, enum: [NoRoute, NoSegment, InvalidInput]}, message: {type: string}}}",
        PLAIN_ERROR,
    );
    assert_eq!(codes(&bundle), BTreeSet::from(["Fine".to_owned()]));
}

#[test]
fn values_an_error_example_of_the_api_shows_are_not_drawn() {
    let bundle = contract(
        "",
        PLAIN_ERROR,
        "{type: object, properties: {code: {type: string}}, example: {code: InvalidInput}}",
    );
    let codes = codes(&bundle);
    assert!(!codes.contains("InvalidInput"), "{codes:?}");
    assert!(
        codes.len() > 1,
        "the other values are still drawn: {codes:?}"
    );
}

#[test]
fn with_no_signal_every_value_is_still_drawn() {
    let bundle = contract("", PLAIN_ERROR, PLAIN_ERROR);
    let codes = codes(&bundle);
    assert!(codes.len() > 2, "{codes:?}");
}

#[test]
fn a_resource_an_error_embeds_is_not_an_error() {
    // `{error: {trip: {code}}}`: the error's own members and its envelope's count, the
    // members of a resource it carries (as an error carries the failed payment) do not.
    let bundle = contract(
        "",
        PLAIN_ERROR,
        "{type: object, properties: {error: {type: object, properties: {trip: {type: object, properties: {code: {type: string, enum: [NoRoute, NoSegment, InvalidInput]}}}}}}}",
    );
    let codes = codes(&bundle);
    assert!(codes.len() > 2, "{codes:?}");
}

#[test]
fn values_an_error_envelope_lists_are_not_drawn() {
    for error in [
        "{type: object, properties: {error: {type: object, properties: {code: {type: string, enum: [NoRoute, NoSegment, InvalidInput]}}}}}",
        "{type: object, properties: {errors: {type: array, items: {type: object, properties: {code: {allOf: [{type: string, enum: [NoRoute, NoSegment, InvalidInput]}], description: Why.}}}}}}",
    ] {
        let bundle = contract("", error, PLAIN_ERROR);
        assert_eq!(
            codes(&bundle),
            BTreeSet::from(["Fine".to_owned()]),
            "{error}"
        );
    }
}

#[test]
fn a_default_response_beside_a_success_is_an_error() {
    let bundle = contract_at(
        "",
        PLAIN_ERROR,
        "{type: object, properties: {code: {type: string, enum: [NoRoute, NoSegment, InvalidInput]}}}",
        "default",
    );
    assert_eq!(codes(&bundle), BTreeSet::from(["Fine".to_owned()]));
}

#[test]
fn the_success_example_wins_over_an_error_listing_its_value() {
    let bundle = contract(
        ", example: {code: NoSegment}",
        "{type: object, properties: {code: {type: string, enum: [NoRoute, NoSegment, InvalidInput]}}}",
        PLAIN_ERROR,
    );
    assert_eq!(codes(&bundle), BTreeSet::from(["NoSegment".to_owned()]));
}

#[test]
fn with_every_value_tied_to_errors_every_value_is_still_drawn() {
    let bundle = contract(
        "",
        "{type: object, properties: {code: {type: string, enum: [Fine, NoRoute, NoSegment, InvalidInput]}}}",
        PLAIN_ERROR,
    );
    let codes = codes(&bundle);
    assert!(codes.len() > 2, "{codes:?}");
}

/// `optimize` as in [`contract`], its `200` and `422` each with `extra` YAML on their
/// media type (a media-type example) and no schema example.
fn contract_with_media(success: &str, error: &str) -> Bundle {
    let src = format!(
        r##"
openapi: 3.0.3
info: {{title: Routing, version: "1"}}
components:
  schemas:
    Trip:
      type: object
      required: [code]
      properties:
        code: {{type: string, enum: [Fine, NoRoute, NoSegment, InvalidInput]}}
paths:
  /trips/{{coordinates}}:
    get:
      operationId: optimize
      parameters: [{{name: coordinates, in: path, required: true, schema: {{type: string}}}}]
      responses:
        "200":
          description: OK
          content:
            application/json:
              schema: {{$ref: "#/components/schemas/Trip"}}
              {success}
        "422":
          description: Unprocessable
          content:
            application/json:
              schema: {{type: object, properties: {{code: {{type: string}}}}}}
              {error}
"##
    );
    compile(src.as_bytes()).unwrap()
}

#[test]
fn the_value_a_media_type_example_uses_is_drawn() {
    let bundle = contract_with_media("example: {code: NoSegment}", "");
    assert_eq!(codes(&bundle), BTreeSet::from(["NoSegment".to_owned()]));
}

#[test]
fn values_an_error_media_type_example_shows_are_not_drawn() {
    let bundle = contract_with_media(
        "",
        "examples: {route: {value: {code: NoRoute}}, segment: {value: {code: NoSegment}}, input: {value: {code: InvalidInput}}}",
    );
    assert_eq!(codes(&bundle), BTreeSet::from(["Fine".to_owned()]));
}
