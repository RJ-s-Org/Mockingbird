//! A JSON response's media-type example (`content.<json>.example`, its `examples`
//! entries, a Swagger 2 response's `examples`) is kept on its output variant, once,
//! with each list cut to its first three items: what an offline answer reads of it is
//! its members' values, not its length.
#![cfg(test)]

use mb_import::compile;
use mb_mcm::{Bundle, StatusSelector};
use serde_json::{Value, json};

/// The examples `op`'s response with `status` keeps.
fn examples(bundle: &Bundle, op: &str, status: u16) -> Vec<Value> {
    bundle
        .operation(op)
        .unwrap()
        .outputs
        .iter()
        .find(|v| v.status == StatusSelector::Code(status))
        .unwrap()
        .examples
        .clone()
}

const OAS3: &str = r##"
openapi: 3.0.3
info: {title: Trips, version: "1"}
components:
  schemas:
    Trip:
      type: object
      properties:
        code: {type: string, enum: [Ok, NoRoute]}
        legs: {type: array, items: {type: object, properties: {mode: {type: string}}}}
  examples:
    Failed: {value: {message: No route., code: NoRoute}}
paths:
  /trips:
    get:
      operationId: trip
      responses:
        "200":
          description: OK
          content:
            application/json:
              schema: {$ref: "#/components/schemas/Trip"}
              example: {code: Ok, legs: [{mode: walk}, {mode: bus}, {mode: ferry}, {mode: rail}]}
        "422":
          description: Bad
          content:
            application/json:
              schema: {type: object, properties: {message: {type: string}, code: {type: string}}}
              examples:
                failed: {$ref: "#/components/examples/Failed"}
                plain: {value: {message: Bad input.}}
  /plain:
    get:
      operationId: plain
      responses:
        "200":
          description: OK
          content: {application/json: {schema: {type: object, properties: {ok: {type: boolean}}}}}
"##;

#[test]
fn a_media_type_example_is_kept_with_its_lists_cut_to_three_items() {
    let bundle = compile(OAS3.as_bytes()).unwrap();
    assert_eq!(
        examples(&bundle, "trip", 200),
        vec![json!({"code": "Ok", "legs": [{"mode": "walk"}, {"mode": "bus"}, {"mode": "ferry"}]})]
    );
}

#[test]
fn a_null_or_oversized_example_is_not_kept() {
    let long = "x".repeat(20 * 1024);
    for example in ["null".to_owned(), format!("{{code: Ok, note: {long}}}")] {
        let src = OAS3.replace(
            "example: {code: Ok, legs: [{mode: walk}, {mode: bus}, {mode: ferry}, {mode: rail}]}",
            &format!("example: {example}"),
        );
        assert_ne!(src, OAS3);
        let bundle = compile(src.as_bytes()).unwrap();
        assert!(examples(&bundle, "trip", 200).is_empty());
    }
}

#[test]
fn named_media_type_examples_are_kept_in_order_with_refs_followed() {
    let bundle = compile(OAS3.as_bytes()).unwrap();
    assert_eq!(
        examples(&bundle, "trip", 422),
        vec![
            json!({"message": "No route.", "code": "NoRoute"}),
            json!({"message": "Bad input."})
        ]
    );
}

#[test]
fn a_response_without_an_example_keeps_none() {
    let bundle = compile(OAS3.as_bytes()).unwrap();
    assert!(examples(&bundle, "plain", 200).is_empty());
}

#[test]
fn a_swagger_2_response_example_is_kept() {
    let src = r##"
swagger: "2.0"
info: {title: Trips, version: "1"}
produces: [application/json]
paths:
  /trips:
    get:
      operationId: trip
      responses:
        "200":
          description: OK
          schema: {type: object, properties: {code: {type: string, enum: [Ok, NoRoute]}}}
          examples:
            application/json: {code: Ok}
"##;
    let bundle = compile(src.as_bytes()).unwrap();
    assert_eq!(examples(&bundle, "trip", 200), vec![json!({"code": "Ok"})]);
}
