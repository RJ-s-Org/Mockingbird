//! A generated answer with no world description, so nothing ties its objects to a type
//! by name, whose object carries the id of a record the session holds, in the member the
//! held type is identified by, and is shaped like that type's records, shows the held
//! record's members: a search result naming a place a details read stored keeps the
//! stored place's name. An object that only mentions the id (a bookmark of the place,
//! another member holding the same text) or that its schema names as another type stays
//! as generated.

#[cfg(feature = "http-rest")]
mod rest {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use crate::support;

    const CONTRACT: &str = r##"
openapi: 3.0.0
info: {title: Places, version: "1"}
paths:
  /search/v1/forward:
    get:
      operationId: searchForward
      parameters: [{name: q, in: query, required: true, schema: {type: string}}]
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  type: {type: string}
                  features:
                    type: array
                    items:
                      type: object
                      properties:
                        type: {type: string}
                        properties:
                          type: object
                          properties:
                            mapbox_id: {type: string}
                            name: {type: string}
                            full_address: {type: string}
                            category: {type: string}
  /search/v1/suggest:
    get:
      operationId: suggest
      parameters: [{name: q, in: query, required: true, schema: {type: string}}]
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: array
                items:
                  type: object
                  properties:
                    mapbox_id: {type: string}
                    name: {type: string}
                    full_address: {type: string}
                    category: {type: string}
  /places/v1/details/retrieve/{mapbox_id}:
    parameters: [{name: mapbox_id, in: path, required: true, schema: {type: string}}]
    get:
      operationId: retrievePlace
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  mapbox_id: {type: string}
                  name: {type: string}
                  full_address: {type: string}
                  category: {type: string}
                  phone: {type: string}
  /me/bookmarks:
    get:
      operationId: listBookmarks
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  bookmarks:
                    type: array
                    items:
                      type: object
                      properties:
                        bookmark_id: {type: string}
                        mapbox_id: {type: string}
                        name: {type: string}
                        note: {type: string}
                        created_at: {type: string}
                  reviews:
                    type: array
                    items:
                      type: object
                      properties:
                        review_id: {type: string}
                        place_ref: {type: string}
                        name: {type: string}
                        full_address: {type: string}
                        category: {type: string}
  /venues/{venue_id}:
    parameters: [{name: venue_id, in: path, required: true, schema: {type: string}}]
    get:
      operationId: getVenue
      responses:
        "200": {description: ok, content: {application/json: {schema: {$ref: "#/components/schemas/Venue"}}}}
  /venues/v1/nearby:
    get:
      operationId: nearbyVenues
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  venues: {type: array, items: {$ref: "#/components/schemas/Venue"}}
  /users/{id}:
    parameters: [{name: id, in: path, required: true, schema: {type: string}}]
    get:
      operationId: getUser
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  id: {type: string}
                  name: {type: string}
                  email: {type: string}
                  created_at: {type: string}
  /dashboard:
    get:
      operationId: getDashboard
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema:
                type: object
                properties:
                  greeting: {type: string}
                  orders_panel:
                    type: object
                    properties:
                      title: {type: string}
                      recent:
                        type: array
                        items:
                          type: object
                          properties:
                            id: {type: string}
                            name: {type: string}
                            created_at: {type: string}
                            status: {type: string}
components:
  schemas:
    Venue:
      type: object
      properties:
        venue_id: {type: string}
        mapbox_id: {type: string}
        name: {type: string}
        full_address: {type: string}
        category: {type: string}
"##;

    const HELD: &str = "dXJuOm1ieHBvaToxMjM0";

    fn held_place() -> Value {
        json!({"mapbox_id": HELD, "name": "Bluebird Coffee Roasters",
               "full_address": "1 Main St", "category": "cafe", "phone": "+1 555 0100"})
    }

    /// A place the session holds by its details read, answered again by the model as
    /// a search result (inside a feature's `properties`) or a flat suggestion with
    /// other members, shows the held members; a later details read still answers them.
    #[tokio::test]
    async fn a_generated_list_item_naming_a_held_record_shows_its_held_members() {
        let other = json!({"mapbox_id": "other-1", "name": "Other Place",
                           "full_address": "2 Side St", "category": "shop"});
        let h = support::harness(
            CONTRACT,
            vec![
                held_place(),
                json!({"type": "FeatureCollection", "features": [
                    {"type": "Feature", "properties": {"mapbox_id": HELD,
                        "name": "Marina View Medical Centre", "full_address": "9 Harbour Rd",
                        "category": "clinic"}},
                    {"type": "Feature", "properties": other}
                ]}),
                json!([{"mapbox_id": HELD, "name": "Made up", "full_address": "3 Elm St",
                        "category": "bar"}, other]),
            ],
            &support::HarnessOptions::default(),
            |rt| rt,
        );
        let details = format!("/places/v1/details/retrieve/{HELD}");
        let (status, _, body) = h.send("GET", &details, None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Bluebird Coffee Roasters", "{body}");

        let (status, _, search) = h
            .send("GET", "/search/v1/forward?q=coffee", None, &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{search}");
        let held = &search["features"][0]["properties"];
        assert_eq!(held["mapbox_id"], HELD, "{search}");
        assert_eq!(held["name"], "Bluebird Coffee Roasters", "{search}");
        assert_eq!(held["full_address"], "1 Main St", "{search}");
        assert_eq!(held["category"], "cafe", "{search}");
        // A member the item's schema does not declare is not added.
        assert!(held.get("phone").is_none(), "{search}");
        assert_eq!(search["features"][1]["properties"], other, "{search}");

        // A flat list of place-shaped items, which the list's own overlay covers.
        let (status, _, suggest) = h
            .send("GET", "/search/v1/suggest?q=coffee", None, &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{suggest}");
        assert_eq!(suggest[0]["name"], "Bluebird Coffee Roasters", "{suggest}");
        assert_eq!(suggest[0]["category"], "cafe", "{suggest}");
        assert_eq!(suggest[1], other, "{suggest}");

        let (status, _, again) = h.send("GET", &details, None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["name"], "Bluebird Coffee Roasters", "{again}");
        assert_eq!(again["full_address"], "1 Main St", "{again}");
    }

    /// Objects that hold a held record's id but are not that record stay as generated:
    /// a bookmark naming the place by its `mapbox_id` (shaped like no place), a review
    /// holding the id in another member, a venue, which its schema names as a type of
    /// its own (with its own id or without), and an order whose generic `id` is a held
    /// user's.
    #[tokio::test]
    async fn an_object_only_mentioning_a_held_id_stays_as_generated() {
        let bookmark = json!({"bookmark_id": "b1", "mapbox_id": HELD, "name": "My spot",
                              "note": "go early", "created_at": "2026-01-01"});
        let review = json!({"review_id": "r1", "place_ref": HELD, "name": "Great coffee",
                            "full_address": "elsewhere", "category": "review"});
        let venue = json!({"venue_id": "v1", "mapbox_id": HELD, "name": "Venue name",
                           "full_address": "4 Pier", "category": "venue"});
        let unnamed_venue = json!({"mapbox_id": HELD, "name": "Venue name",
                                   "full_address": "4 Pier", "category": "venue"});
        let order = json!({"id": "1", "name": "Order one", "created_at": "2026-02-02",
                           "status": "paid"});
        let h = support::harness(
            CONTRACT,
            vec![
                held_place(),
                json!({"bookmarks": [bookmark], "reviews": [review]}),
                json!({"venues": [venue, unnamed_venue]}),
                json!({"id": "1", "name": "Alice", "email": "a@example.com",
                       "created_at": "2025-01-01"}),
                json!({"greeting": "hi", "orders_panel": {"title": "Orders", "recent": [order]}}),
            ],
            &support::HarnessOptions::default(),
            |rt| rt,
        );
        let details = format!("/places/v1/details/retrieve/{HELD}");
        let (status, _, body) = h.send("GET", &details, None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, _, mine) = h.send("GET", "/me/bookmarks", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{mine}");
        assert_eq!(mine["bookmarks"][0], bookmark, "{mine}");
        assert_eq!(mine["reviews"][0], review, "{mine}");

        let (status, _, nearby) = h.send("GET", "/venues/v1/nearby", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{nearby}");
        assert_eq!(nearby["venues"][0], venue, "{nearby}");
        assert_eq!(nearby["venues"][1], unnamed_venue, "{nearby}");

        let (status, _, user) = h.send("GET", "/users/1", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{user}");
        assert_eq!(user["name"], "Alice", "{user}");
        let (status, _, dashboard) = h.send("GET", "/dashboard", None, &[]).await;

        assert_eq!(status, StatusCode::OK, "{dashboard}");
        assert_eq!(dashboard["orders_panel"]["recent"][0], order, "{dashboard}");

        let (status, _, again) = h.send("GET", &details, None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["name"], "Bluebird Coffee Roasters", "{again}");
    }
}
