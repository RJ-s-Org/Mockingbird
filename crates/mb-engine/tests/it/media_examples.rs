//! A response's media-type example ([`mb_mcm::OutputVariant::examples`]) shapes an
//! offline answer as an example in its schema does: an id is drawn in the shape the
//! example shows.

use mb_engine::{Engine, EngineConfig, OperationCall};
use mb_import::compile;
use serde_json::{Map, json};

use crate::success_enum::ctx;

#[test]
fn an_id_is_drawn_in_the_shape_a_media_type_example_shows() {
    let src = r##"
openapi: 3.0.3
info: {title: Trips, version: "1"}
paths:
  /trips/{id}:
    get:
      operationId: trip
      parameters: [{name: id, in: path, required: true, schema: {type: string}}]
      responses:
        "200":
          description: OK
          content:
            application/json:
              schema:
                type: object
                required: [ref]
                properties:
                  ref: {type: string, pattern: "^(TR|TP)-[0-9a-f]{12}$"}
              example: {ref: TP-0a1b2c3d4e5f}
"##;
    let bundle = compile(src.as_bytes()).unwrap();
    let op = bundle.operation("trip").unwrap();
    let engine = Engine::new(None, EngineConfig::default());
    for i in 0..20 {
        let mut path_params = Map::new();
        path_params.insert("id".into(), json!(format!("t{i}")));
        let call = OperationCall {
            operation_id: "trip".into(),
            path_params,
            ..OperationCall::default()
        };
        let out = futures::executor::block_on(engine.generate(&bundle, op, &call, ctx())).unwrap();
        let body = out.body.clone().unwrap();
        let drawn = body["ref"].as_str().unwrap();
        assert!(
            drawn.starts_with("TP-"),
            "{body} {:?} {:?}",
            out.source,
            out.fallback_reason
        );
    }
}
