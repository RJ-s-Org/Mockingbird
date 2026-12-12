//! A generated update of a held cart (`cartLinesUpdate`): what the world computes
//! (`totalQuantity` from the lines) follows the lines the update wrote, whatever
//! total the model's payload gave, and the held members the input does not set (the
//! cart's note, a line it does not name, the line's merchandise) stay as held.
#![cfg(all(feature = "graphql", feature = "http-rest"))]

use serde_json::json;

use crate::support;

const SDL: &str = r#"
type ProductVariant { id: ID! title: String }
type CartLine { id: ID! quantity: Int! merchandise: ProductVariant! }
type CartLineConnection { nodes: [CartLine!]! }
type Cart { id: ID! totalQuantity: Int! note: String lines: CartLineConnection! }
type CartLinesUpdatePayload { cart: Cart }
input CartLineUpdateInput { id: ID! quantity: Int }
type Query { cart(id: ID!): Cart }
type Mutation { cartLinesUpdate(cartId: ID!, lines: [CartLineUpdateInput!]!): CartLinesUpdatePayload }
"#;

const SELECTION: &str =
    "id totalQuantity note lines { nodes { id quantity merchandise { id title } } }";

#[tokio::test]
async fn a_generated_update_s_computed_total_follows_the_lines_it_wrote() {
    let world = json!({
        "version": 1,
        "types": {"cart": {"computed": {"totalQuantity": "sum(record.lines.nodes, it.quantity)"}}},
        "operations": {
            "Query.cart": {"kind": "read", "type": "cart", "target": {"member": "id"}},
            "Mutation.cartLinesUpdate": {"kind": "update", "type": "cart",
                "target": {"member": "cartId"}, "answer": {"record": "/cart"}}
        }
    });
    let variant = json!({"__typename": "ProductVariant", "id": "V_1", "title": "Held variant"});
    let line = |id: &str, quantity: u64| json!({"__typename": "CartLine", "id": id, "quantity": quantity, "merchandise": variant});
    // The model's payload: the line's new quantity, a stale total, and its own words
    // for the cart's note and the line's merchandise.
    let payload = json!({"__typename": "CartLinesUpdatePayload", "cart": {"__typename": "Cart",
        "id": "C_1", "totalQuantity": 3, "note": "Made-up note",
        "lines": {"__typename": "CartLineConnection", "nodes": [
            {"__typename": "CartLine", "id": "L_1", "quantity": 5,
                "merchandise": {"__typename": "ProductVariant", "id": "V_1", "title": "Made-up variant"}},
            // A line the input does not name: the update leaves it as held.
            line("L_2", 9)]}}});
    let h = support::graphql_described(
        mb_import::compile(SDL.as_bytes()).unwrap(),
        world,
        vec![payload],
    );
    let session = mb_state::SessionKey {
        workspace: h.rt.workspace.clone(),
        mock: h.rt.name.clone(),
        session: "default".into(),
    };
    let record = |t: &str, id: &str, data: serde_json::Value| mb_state::StoredResource {
        resource_type: t.into(),
        id: id.into(),
        data,
    };
    h.rt.state
        .seed(
            &session,
            vec![
                record("productvariant", "V_1", variant.clone()),
                record("cartline", "L_1", line("L_1", 1)),
                record("cartline", "L_2", line("L_2", 2)),
                record(
                    "cart",
                    "C_1",
                    json!({"__typename": "Cart", "id": "C_1", "note": "Held note",
                        "lines": {"nodes": [line("L_1", 1), line("L_2", 2)]}}),
                ),
            ],
        )
        .await
        .unwrap();

    let body = h
        .query(&format!(
            r#"mutation {{ cartLinesUpdate(cartId: "C_1", lines: [{{id: "L_1", quantity: 5}}]) {{
                cart {{ {SELECTION} }} }} }}"#
        ))
        .await;
    assert!(body.get("errors").is_none(), "{body}");
    let records = h.recorded.wait(1).await;
    assert_eq!(
        body["extensions"]["mockingbird"]["sources"]["cartLinesUpdate"], "llm",
        "{body} {records:?}"
    );

    let read = h
        .query(&format!(r#"{{ cart(id: "C_1") {{ {SELECTION} }} }}"#))
        .await;
    assert_eq!(
        read["extensions"]["mockingbird"]["sources"]["cart"], "state",
        "{read}"
    );
    let cart = &read["data"]["cart"];
    assert_eq!(cart["lines"]["nodes"][0]["quantity"], 5, "{read}");
    assert_eq!(cart["lines"]["nodes"][1]["quantity"], 2, "{read}");
    assert_eq!(cart["totalQuantity"], 7, "{read}");
    assert_eq!(cart["note"], "Held note", "{read}");
    assert_eq!(
        cart["lines"]["nodes"][0]["merchandise"]["title"], "Held variant",
        "{read}"
    );
}
