//! What a GraphQL answer leaves in the session: every object it holds that
//! has an `id`, stored under its type (`Cart` → `cart`), so a later root
//! read by id (`cart(id:)`) finds it and a mutation naming it (`cartId`,
//! a `gid://shopify/ProductVariant/…`) is generated knowing it.
//!
//! A mutation's objects are merged into what the session holds (the cart
//! `cartLinesAdd` answers is the cart now); a query's are only added when
//! the session holds none under their id, like a list read's seeded items.
//! A held record a mutation's payload only mentions (an updated issue's
//! author) keeps its held members, and an update's own record changes its
//! scalars and references only by its input ([`keep_held`]).

use mb_mcm::{Binding, Bundle, Effect, Operation, OperationKind};
use mb_state::StoredResource;
use serde_json::{Map, Value};

use super::select::Selection;

/// Objects stored per answer, at most.
const MAX_OBJECTS: usize = 50;

/// Bounds the walk (recursive types).
const MAX_DEPTH: usize = 12;

/// How an answer's objects are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Store {
    /// Merged over the stored resource (a mutation).
    Merge,
    /// Added unless one is stored (a query).
    Seed,
}

/// How `op`'s answers are stored: `None` for a delete, whose answer is
/// what no longer exists, and for subscriptions.
pub(crate) fn mode(op: &Operation) -> Option<Store> {
    match op.kind {
        OperationKind::Query => Some(Store::Seed),
        OperationKind::Command(Effect::Delete) => None,
        OperationKind::Command(_) => Some(Store::Merge),
        _ => None,
    }
}

/// The objects with an `id` in `body`, `op`'s answer for `sel` keyed by
/// response key, each keyed by field name and typed by its GraphQL type
/// (lowercased). For a mutation, the objects at the top of its answer
/// (the payload's `cart`, or a returned object itself) also take the
/// arguments' scalar values their type declares and the answer left out
/// (`createIssue(input: {title})` → the issue's `title`).
pub(crate) fn objects(
    bundle: &Bundle,
    op: &Operation,
    sel: &Selection,
    body: &Value,
    args: &Map<String, Value>,
) -> Vec<StoredResource> {
    placed_objects(bundle, op, sel, body, args)
        .into_iter()
        .map(|(r, _)| r)
        .collect()
}

/// [`objects`], each with whether it was found inside a list (an item of a list, a
/// connection's `nodes` or `edges`, at any depth).
pub(crate) fn placed_objects(
    bundle: &Bundle,
    op: &Operation,
    sel: &Selection,
    body: &Value,
    args: &Map<String, Value>,
) -> Vec<(StoredResource, bool)> {
    walked(bundle, op, sel, body, args)
        .into_iter()
        .map(|(r, _, listed, _)| (r, listed))
        .collect()
}

/// What a held record a mutation's answer holds is to the mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// It writes the record: one nearest the payload's top (the issue `updateIssue`
    /// answers, or the record a mutation returns itself), or one an `id` in the
    /// arguments names (a cart line `cartLinesUpdate(lines: [{id, quantity}])` changes).
    Own,
    /// An item of a list of a record a create or an action writes (a cart's line
    /// `cartLinesAdd` adds to): a child the write may change. An update changes only
    /// the items its arguments name; the others (an issue's labels) are mentions.
    Item,
    /// Any other record: one it only mentions (the issue's author, its repository).
    Mention,
}

/// [`placed_objects`] of a mutation's answer (an `update` or not), each with its
/// [`Role`].
pub(crate) fn written_objects(
    bundle: &Bundle,
    op: &Operation,
    sel: &Selection,
    body: &Value,
    args: &Map<String, Value>,
    update: bool,
) -> Vec<(StoredResource, Role)> {
    let found = walked(bundle, op, sel, body, args);
    let top_depth = top(found.iter().map(|(_, d, _, _)| *d));
    let mut named = Vec::new();
    ids_named(args, &mut named, 0);
    let mut roles: Vec<Role> = Vec::with_capacity(found.len());
    for (record, depth, _, item_of) in &found {
        let role = if *depth <= top_depth || named.contains(&record.id) {
            Role::Own
        } else if !update && item_of.and_then(|i| roles.get(i)) == Some(&Role::Own) {
            Role::Item
        } else {
            Role::Mention
        };
        roles.push(role);
    }
    found
        .into_iter()
        .zip(roles)
        .map(|((record, ..), role)| (record, role))
        .collect()
}

/// The objects of [`objects`], each with its depth, whether it sits in a list, and
/// the record it is an item of (see `Walk::item_of`).
fn walked(
    bundle: &Bundle,
    op: &Operation,
    sel: &Selection,
    body: &Value,
    args: &Map<String, Value>,
) -> Vec<(StoredResource, usize, bool, Option<usize>)> {
    let Some(schema) = op.success_output().and_then(|o| o.schema.as_ref()) else {
        return Vec::new();
    };
    let mut walk = Walk {
        bundle,
        root_key: op
            .identity
            .as_ref()
            .filter(|i| op.kind == OperationKind::Query && i.field != "id")
            .filter(|i| i.input_field.as_deref() == Some(i.field.as_str()))
            .map(|i| i.field.as_str()),
        found: Vec::new(),
        listed: Vec::new(),
        in_list: false,
        item_of: Vec::new(),
        enclosing: (None, false),
    };
    walk.value(schema, sel, body, 0, None);
    if mode(op) == Some(Store::Merge) {
        let inputs = scalar_args(args);
        let top_depth = top(walk.found.iter().map(|(_, d)| *d));
        for (resource, depth) in &mut walk.found {
            if *depth <= top_depth {
                fill_from_args(bundle, resource, &inputs);
            }
        }
    }
    walk.found
        .into_iter()
        .zip(walk.listed)
        .zip(walk.item_of)
        .map(|(((r, depth), listed), item_of)| (r, depth, listed, item_of))
        .collect()
}

/// The depth of the records nearest a mutation payload's top, of the `depths` they
/// were found at: what its input writes (the payload's `issue`, or the record a
/// mutation returns itself, not the records that one embeds).
fn top(depths: impl Iterator<Item = usize>) -> usize {
    depths.min().unwrap_or(0)
}

/// The `id` values of the objects in `members` (a mutation's arguments), its input
/// objects and their lists.
fn ids_named(members: &Map<String, Value>, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for (name, member) in members {
        match member {
            Value::String(id) if name == "id" && !id.is_empty() => out.push(id.clone()),
            Value::Number(n) if name == "id" => out.push(n.to_string()),
            Value::Object(inner) => ids_named(inner, out, depth + 1),
            Value::Array(items) => {
                for inner in items.iter().filter_map(Value::as_object) {
                    ids_named(inner, out, depth + 1);
                }
            }
            _ => {}
        }
    }
}

/// Whether [`keep_held`] lays the session's copy over a record of `role` in the
/// answer of a mutation (an `update` or not): over one it only mentions, and over
/// an update's own record.
pub(crate) fn keeps_held(role: Role, update: bool) -> bool {
    role == Role::Mention || (role == Role::Own && update)
}

/// `answered`, a record of `role` a generated mutation answer holds (see
/// [`keeps_held`]), with the members of `held`, the session's copy of it, standing
/// over the answer's. A mentioned record keeps all of them. An update's own record
/// keeps its scalars and the records it refers to (an object with an `id`), but for
/// those its input sets ([`input_sets`]); what it holds below (a cart's `cost`, its
/// `lines`) is the answer's. The answer adds the members the session's copy lacks.
pub(crate) fn keep_held(
    args: &Map<String, Value>,
    answered: &mut StoredResource,
    role: Role,
    held: &StoredResource,
) {
    let (Value::Object(data), Value::Object(held)) = (&mut answered.data, &held.data) else {
        return;
    };
    if role == Role::Mention {
        data.extend(held.clone());
        return;
    }
    let sets = input_sets(args, &answered.id);
    for (name, value) in held {
        let kept = match value {
            Value::Object(inner) => inner.get("id").is_some_and(|id| !id.is_null()),
            Value::Array(_) => false,
            _ => true,
        };
        if kept && !sets.contains(name) {
            data.insert(name.clone(), value.clone());
        }
    }
}

/// Sets each object inside `objects` (an answer's records, at any depth: a member,
/// a list's item, a connection's `nodes`) that is one of `mentions` (held records the
/// answer only mentions, as [`keep_held`] kept them) to that record, so a record the
/// answer writes holds the held author, or a cart's held line, not the model's
/// restatement of it. An object is one of them when it has its id and the type its
/// field declares, so with ids shared across types (a user and a repository both
/// `1`) a held reference with no `__typename` takes the record of its field's type.
/// Under an interface or union field it takes its `__typename`'s record, or with none
/// the one mention of a member type that has its id.
pub(crate) fn embed_mentions(
    bundle: &Bundle,
    objects: &mut [StoredResource],
    mentions: &[StoredResource],
) {
    if mentions.is_empty() {
        return;
    }
    for object in objects {
        let Some(props) = props_of(bundle, &object.resource_type) else {
            continue;
        };
        if let Value::Object(data) = &mut object.data {
            embed_members(bundle, props, data, mentions, 0);
        }
    }
}

/// The declared members of the type stored as `resource_type` (lowercased).
fn props_of<'a>(bundle: &'a Bundle, resource_type: &str) -> Option<&'a Map<String, Value>> {
    bundle
        .defs
        .iter()
        .find(|(name, _)| name.to_lowercase() == resource_type)
        .and_then(|(_, def)| def.get("properties"))
        .and_then(Value::as_object)
}

/// [`embed_mentions`] within the members of `data`, an object whose type declares
/// `props`; a member it doesn't declare is left as it is.
fn embed_members(
    bundle: &Bundle,
    props: &Map<String, Value>,
    data: &mut Map<String, Value>,
    mentions: &[StoredResource],
    depth: usize,
) {
    for (name, member) in data.iter_mut() {
        if let Some(schema) = props.get(name) {
            embed(bundle, schema, member, mentions, depth);
        }
    }
}

/// [`embed_mentions`] within `value`, answered for `schema`.
fn embed(
    bundle: &Bundle,
    schema: &Value,
    value: &mut Value,
    mentions: &[StoredResource],
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    match value {
        Value::Array(items) => {
            if let Some(item) = list_item(schema) {
                for v in items {
                    embed(bundle, item, v, mentions, depth + 1);
                }
            }
        }
        Value::Object(inner) => {
            let Some((name, def)) = object_type(bundle, schema, inner) else {
                // An interface's or union's member with no `__typename` (a seeded
                // reference): the one mention of a member type with its id.
                let id = inner.get("id").and_then(Value::as_str);
                let members = member_types(bundle, schema);
                let mut found = mentions
                    .iter()
                    .filter(|m| id == Some(m.id.as_str()) && members.contains(&m.resource_type));
                if let (Some(record), None) = (found.next(), found.next()) {
                    *value = record.data.clone();
                }
                return;
            };
            let t = name.to_lowercase();
            let held = inner
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| mentions.iter().find(|m| m.id == id && m.resource_type == t));
            match held {
                Some(record) => *value = record.data.clone(),
                None => {
                    if let Some(props) = def.get("properties").and_then(Value::as_object) {
                        embed_members(bundle, props, inner, mentions, depth + 1);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The member types (lowercased) of the interface or union `schema` refers to
/// (through a nullable `anyOf`); none for any other schema.
fn member_types(bundle: &Bundle, schema: &Value) -> Vec<String> {
    let mut schema = schema;
    for _ in 0..4 {
        if let Some(name) = def_name(schema) {
            return bundle
                .defs
                .get(name)
                .and_then(|def| def.get("oneOf"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(def_name)
                .map(str::to_lowercase)
                .collect();
        }
        let Some(branch) = schema
            .get("anyOf")
            .and_then(Value::as_array)
            .and_then(|b| b.iter().find(|b| def_name(b).is_some()))
        else {
            break;
        };
        schema = branch;
    }
    Vec::new()
}

/// The members an update's input sets on its record `id`: the members of the
/// arguments and of the input objects below them that name no record of their own
/// (`input: {id, title}`, PostGraphile's `input: {id, patch: {title}}`), and of any
/// input object naming `id` (`lines: [{id, quantity}]`); a reference by id sets the
/// member it names (`stateId` → `state`, `labelIds` → `labels`, `categoryIds` →
/// `categories`).
fn input_sets(args: &Map<String, Value>, id: &str) -> Vec<String> {
    let mut keys = Vec::new();
    input_keys(args, id, &mut keys, 0);
    let mut out: Vec<String> = Vec::new();
    let mut add = |name: String| {
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    };
    for key in keys {
        if let Some(stem) = key.strip_suffix("Ids").or_else(|| key.strip_suffix("_ids")) {
            add(format!("{stem}s"));
            if let Some(stem) = stem.strip_suffix('y') {
                add(format!("{stem}ies"));
            }
        } else if let Some(stem) = key.strip_suffix("Id").or_else(|| key.strip_suffix("_id")) {
            add(stem.to_string());
        }
        add(key);
    }
    out
}

/// The member names [`input_sets`] reads in `members`: all of them at the top or in
/// an object naming `id`, and those of the objects below that name no other record.
fn input_keys(members: &Map<String, Value>, id: &str, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    let names = |m: &Map<String, Value>| match m.get("id") {
        Some(Value::String(own)) => Some(own == id),
        Some(Value::Number(own)) => Some(own.to_string() == id),
        _ => None,
    };
    if depth == 0 || names(members) != Some(false) {
        out.extend(members.keys().cloned());
    }
    for member in members.values() {
        match member {
            Value::Object(inner) => input_keys(inner, id, out, depth + 1),
            Value::Array(items) => {
                // An item counts only when it names the record.
                for inner in items.iter().filter_map(Value::as_object) {
                    if names(inner) == Some(true) {
                        input_keys(inner, id, out, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The scalar arguments a query's own object was read by that its type
/// declares (`repository(owner:, name:)` → `name`), so that a later read by
/// the same arguments finds it.
pub(crate) fn read_args(
    bundle: &Bundle,
    op: &Operation,
    args: &Map<String, Value>,
) -> Map<String, Value> {
    scalar_args(args)
        .into_iter()
        .filter(|(name, _)| declares_scalar(bundle, op, name))
        .collect()
}

/// Whether the object type `op` answers declares `name` as a scalar
/// (`Repository.name`, not `Repository.owner`).
fn declares_scalar(bundle: &Bundle, op: &Operation, name: &str) -> bool {
    let Some(schema) = op.success_output().and_then(|o| o.schema.as_ref()) else {
        return false;
    };
    let Some(def) = super::nested::def_of(bundle, schema) else {
        return false;
    };
    def.get("properties")
        .and_then(|p| p.get(name))
        .is_some_and(|p| super::nested::is_scalar(p, &bundle.defs))
}

/// What an update or a delete mutation names by its `id` argument: the
/// type the record is stored under and its id.
#[derive(Debug, PartialEq)]
pub(crate) struct ById {
    /// Lowercased.
    pub resource_type: String,
    pub id: String,
}

/// The record `op`, an update or a delete, acts on by its `id` argument
/// (`issueUpdate(id:, input:)`, `commentDelete(id:)`), whatever its
/// payload selects: an `id` of a type with an `id` key that the name says
/// it writes ([`mb_mcm::write_nouns`]: `issueUpdate`, `deleteComment`).
/// That is the operation's resource type; for an update whose resource
/// type has no `id` key, the one type with one among its payload's object
/// members. A delete never takes a payload's member: another object there
/// is the parent that stays (`productVariantDelete`'s `product`). A record
/// the name does not name is never written (`updateTeamMember` returning
/// its `Team`, or a `TeamMemberPayload` holding it). `None` for any other
/// mutation, or with no `id`.
pub(crate) fn by_id(bundle: &Bundle, op: &Operation, args: &Map<String, Value>) -> Option<ById> {
    let delete = match op.kind {
        OperationKind::Command(Effect::Delete) => true,
        OperationKind::Command(Effect::Update) => false,
        _ => return None,
    };
    let Binding::Graphql { field, .. } = &op.binding else {
        return None;
    };
    let id = match args.get("id")? {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let keyed = |name: &str| {
        bundle
            .defs
            .iter()
            .find(|(n, _)| n.to_lowercase() == name)
            .and_then(|(_, def)| def.get("properties")?.as_object())
            .is_some_and(|p| p.contains_key("id"))
    };
    let nouns = mb_mcm::write_nouns(field);
    let named = |t: &str| {
        let t = t.replace('_', "");
        nouns
            .iter()
            .any(|(effect, noun)| OperationKind::Command(*effect) == op.kind && *noun == t)
    };
    let target = |t: &str| {
        named(t).then(|| ById {
            resource_type: t.to_string(),
            id: id.clone(),
        })
    };
    if let Some(own) = op.resource_type.as_deref().filter(|t| keyed(t)) {
        return target(own);
    }
    if delete {
        return None;
    }
    let payload = op
        .success_output()
        .and_then(|o| o.schema.as_ref())
        .and_then(ref_name)
        .and_then(|name| bundle.defs.get(name)?.get("properties")?.as_object())?;
    let mut members: Vec<String> = Vec::new();
    for member in payload.values() {
        if let Some(name) = ref_name(member).map(str::to_lowercase)
            && keyed(&name)
            && !members.contains(&name)
        {
            members.push(name);
        }
    }
    match members.as_slice() {
        [one] => target(one),
        _ => None,
    }
}

/// The input objects' members of an update (`input: {priority, title}`)
/// that `held`, a stored record, has or its type declares: what the
/// update sets on it. Its `id` is left alone.
pub(crate) fn update_of(
    bundle: &Bundle,
    held: &StoredResource,
    args: &Map<String, Value>,
) -> Map<String, Value> {
    let declared = bundle
        .defs
        .iter()
        .find(|(name, _)| name.to_lowercase() == held.resource_type)
        .and_then(|(_, def)| def.get("properties"))
        .and_then(Value::as_object);
    let has = |name: &str| {
        held.data.get(name).is_some() || declared.is_some_and(|d| d.contains_key(name))
    };
    let mut out = Map::new();
    for (name, value) in args.values().filter_map(Value::as_object).flatten() {
        if name != "id" && has(name) {
            out.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    out
}

/// The type a schema refers to, through a nullable `anyOf`.
fn ref_name(schema: &Value) -> Option<&str> {
    def_name(schema).or_else(|| schema.get("anyOf")?.as_array()?.iter().find_map(def_name))
}

struct Walk<'a> {
    bundle: &'a Bundle,
    /// The member a query's own object is keyed by when its type has no `id`: the
    /// one its lookup argument names (`user(login:)` → `login`).
    root_key: Option<&'a str>,
    /// With the depth each was found at.
    found: Vec<(StoredResource, usize)>,
    /// Whether each of `found` sits inside a list.
    listed: Vec<bool>,
    /// Whether the walk is inside a list now.
    in_list: bool,
    /// For each of `found`, the one it sits in a list of (a cart's line): the
    /// nearest record found above it, with a list between them.
    item_of: Vec<Option<usize>>,
    /// The nearest record found above the walk now, and whether a list was entered
    /// below it.
    enclosing: (Option<usize>, bool),
}

impl Walk<'_> {
    /// Walks `value` (answered for `schema` and `sel`); `parent` is the
    /// nearest enclosing stored object: its type and scalar fields.
    fn value(
        &mut self,
        schema: &Value,
        sel: &Selection,
        value: &Value,
        depth: usize,
        parent: Option<&(String, Map<String, Value>)>,
    ) {
        if depth > MAX_DEPTH || self.found.len() >= MAX_OBJECTS || sel.fields.is_empty() {
            return;
        }
        match value {
            Value::Array(items) => {
                let Some(item) = list_item(schema) else {
                    return;
                };
                let was = std::mem::replace(&mut self.in_list, true);
                let enclosing = self.enclosing;
                self.enclosing.1 = true;
                for v in items {
                    self.value(item, sel, v, depth, parent);
                }
                self.in_list = was;
                self.enclosing = enclosing;
            }
            Value::Object(obj) => {
                let Some((name, def)) = object_type(self.bundle, schema, obj) else {
                    return;
                };
                let props = def.get("properties").and_then(Value::as_object);
                let mut own = None;
                let enclosing = self.enclosing;
                let key = match (obj.get("id"), props) {
                    (Some(Value::String(id)), Some(p)) if p.contains_key("id") => Some(id.clone()),
                    // A query's own object of a type with no `id`, by its lookup member.
                    (_, Some(p)) if depth == 0 && !p.contains_key("id") => self
                        .root_key
                        .filter(|k| p.contains_key(*k))
                        .and_then(|k| match obj.get(k) {
                            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                            Some(Value::Number(n)) => Some(n.to_string()),
                            _ => None,
                        }),
                    _ => None,
                };
                if let Some(id) = key
                    && let Some(props) = props
                {
                    let mut data = by_field_name(value, sel);
                    // A member looked up by its own arguments (`repository(name:)`) is
                    // another record for each value, stored under its own type: the
                    // parent does not hold it, or a read asking for another one would
                    // be answered with this one.
                    if let Value::Object(fields) = &mut data {
                        for child in sel.fields.values() {
                            if let Some(field) = props.get(&child.name)
                                && super::select::lookup_argument(field, &self.bundle.defs, child)
                                    .is_some()
                            {
                                fields.remove(&child.name);
                            }
                        }
                    }
                    if let (Some(parent), Value::Object(fields)) = (parent, &mut data) {
                        link_parent(props, parent, fields);
                    }
                    own = Some((name.to_string(), scalars(&data)));
                    self.listed.push(self.in_list);
                    self.item_of
                        .push(self.enclosing.0.filter(|_| self.enclosing.1));
                    self.enclosing = (Some(self.found.len()), false);
                    self.found.push((
                        StoredResource {
                            resource_type: name.to_lowercase(),
                            id,
                            data,
                        },
                        depth,
                    ));
                }
                let Some(props) = props else {
                    return;
                };
                let parent = own.as_ref().or(parent);
                for (key, child) in &sel.fields {
                    let (Some(member), Some(field)) = (obj.get(key), props.get(&child.name)) else {
                        continue;
                    };
                    self.value(field, child, member, depth + 1, parent);
                }
                if own.is_some() {
                    self.enclosing = enclosing;
                }
            }
            _ => {}
        }
    }
}

/// Sets the field of `fields` (an object whose type declares `props`) that
/// refers to the enclosing object's type, when the answer left it out, to
/// that object's scalars: a variant read inside its product knows the
/// product (`ProductVariant.product`).
fn link_parent(
    props: &Map<String, Value>,
    (parent_type, parent): &(String, Map<String, Value>),
    fields: &mut Map<String, Value>,
) {
    let refers = |schema: &Value| {
        let mut schema = schema;
        for _ in 0..4 {
            if def_name(schema) == Some(parent_type.as_str()) {
                return true;
            }
            match schema
                .get("anyOf")
                .and_then(Value::as_array)
                .and_then(|b| b.iter().find(|b| def_name(b).is_some()))
            {
                Some(branch) => schema = branch,
                None => return false,
            }
        }
        false
    };
    if let Some((field, _)) = props
        .iter()
        .find(|(field, schema)| !fields.contains_key(*field) && refers(schema))
    {
        fields.insert(field.clone(), Value::Object(parent.clone()));
    }
}

/// The scalar members of `data` (an object), `__typename` included.
fn scalars(data: &Value) -> Map<String, Value> {
    data.as_object()
        .map(|obj| {
            obj.iter()
                .filter(|(_, v)| !v.is_object() && !v.is_array())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The object type `schema` refers to (through a nullable `anyOf`, and
/// for an interface or union the member `obj`'s `__typename` names),
/// with its definition.
pub(crate) fn object_type<'a>(
    bundle: &'a Bundle,
    schema: &Value,
    obj: &Map<String, Value>,
) -> Option<(&'a str, &'a Value)> {
    let mut schema = schema;
    for _ in 0..4 {
        if let Some(name) = def_name(schema) {
            let def = bundle.defs.get(name)?;
            // An interface or union: a `oneOf` of its members.
            if def.get("oneOf").is_some() {
                let typename = obj.get("__typename").and_then(Value::as_str)?;
                let (name, def) = bundle.defs.get_key_value(typename)?;
                return Some((name.as_str(), def));
            }
            let (name, def) = bundle.defs.get_key_value(name)?;
            return Some((name.as_str(), def));
        }
        schema = schema
            .get("anyOf")
            .and_then(Value::as_array)?
            .iter()
            .find(|b| def_name(b).is_some())?;
    }
    None
}

/// The item schema of a list schema (nullable or not).
pub(super) fn list_item(schema: &Value) -> Option<&Value> {
    if let Some(items) = schema.get("items") {
        return Some(items);
    }
    schema
        .get("anyOf")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|b| b.get("items"))
}

pub(super) fn def_name(schema: &Value) -> Option<&str> {
    schema.get("$ref")?.as_str()?.strip_prefix("#/$defs/")
}

/// An answer keyed by response key re-keyed by field name, recursively; a
/// member under no selected key (a model's extra field) is kept.
pub(crate) fn by_field_name(value: &Value, sel: &Selection) -> Value {
    if sel.fields.is_empty() {
        return value.clone();
    }
    match value {
        Value::Array(items) => Value::Array(items.iter().map(|v| by_field_name(v, sel)).collect()),
        Value::Object(obj) => {
            let mut out = Map::new();
            for (key, child) in &sel.fields {
                if let Some(member) = obj.get(key)
                    && !out.contains_key(&child.name)
                {
                    out.insert(child.name.clone(), by_field_name(member, child));
                }
            }
            for (key, member) in obj {
                if !sel.fields.contains_key(key) && !out.contains_key(key) {
                    out.insert(key.clone(), member.clone());
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The scalar arguments of a mutation, and those of its input objects (one
/// level: `input: {title, body}`). Ids and references are left out.
fn scalar_args(args: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let nested = args.values().filter_map(Value::as_object).flatten();
    for (name, value) in args.iter().chain(nested) {
        let scalar = matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_));
        let reference = name == "id" || name.ends_with("Id") || name.ends_with("_id");
        if scalar && !reference {
            out.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    out
}

/// `resource` with each of `inputs` its type declares and it lacks.
fn fill_from_args(bundle: &Bundle, resource: &mut StoredResource, inputs: &Map<String, Value>) {
    let declared = props_of(bundle, &resource.resource_type);
    let (Some(declared), Value::Object(data)) = (declared, &mut resource.data) else {
        return;
    };
    for (name, value) in inputs {
        if declared.contains_key(name) && !data.contains_key(name) {
            data.insert(name.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn sel(fields: &[(&str, &str, Selection)]) -> Selection {
        Selection {
            fields: fields
                .iter()
                .map(|(k, n, c)| {
                    (
                        k.to_string(),
                        Selection {
                            name: n.to_string(),
                            ..c.clone()
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
            ..Selection::default()
        }
    }

    #[test]
    fn by_field_name_undoes_aliases() {
        let s = sel(&[
            ("ref", "id", Selection::default()),
            ("heading", "title", Selection::default()),
        ]);
        assert_eq!(
            by_field_name(&json!({"ref": "i-1", "heading": "Crash", "extra": 1}), &s),
            json!({"id": "i-1", "title": "Crash", "extra": 1})
        );
    }

    #[test]
    fn scalar_args_skip_references() {
        let args = json!({"input": {"repositoryId": "r", "title": "T", "labels": ["a"]}, "id": "x", "draft": true});
        assert_eq!(
            Value::Object(scalar_args(args.as_object().unwrap())),
            json!({"draft": true, "title": "T"})
        );
    }

    const SDL: &str = r#"
type Issue { id: ID! title: String! priority: Int! }
type Product { id: ID! title: String! }
type ProductVariant { id: ID! title: String! }
type Note { body: String! }
type IssuePayload { success: Boolean! issue: Issue }
type VariantDeletePayload { deletedId: ID product: Product }
type PairPayload { issue: Issue product: Product }
type NotePayload { note: Note }
type Team { id: ID! role: String }
type TeamMemberPayload { team: Team }
input IssueInput { title: String priority: Int stateId: String }
type Query { issue(id: ID!): Issue }
type Mutation {
  issueUpdate(id: ID!, input: IssueInput!): IssuePayload!
  setIssuePriority(id: ID!, priority: Int!): IssuePayload!
  setPair(id: ID!, input: IssueInput!): PairPayload!
  productVariantDelete(id: ID!): VariantDeletePayload!
  cancelOrder(id: ID!): IssuePayload!
  setNote(id: ID!, input: IssueInput!): NotePayload!
  issueBulkUpdate(input: IssueInput!): IssuePayload!
  updateTeamMember(id: ID!, input: IssueInput!): TeamMemberPayload!
}
"#;

    fn by_id_of(name: &str, args: Value) -> Option<ById> {
        let bundle = mb_import::compile(SDL.as_bytes()).unwrap();
        let op = bundle
            .operations
            .iter()
            .find(|o| o.id == format!("Mutation.{name}"))
            .unwrap();
        by_id(&bundle, op, args.as_object().unwrap())
    }

    fn target(t: &str, id: &str) -> Option<ById> {
        Some(ById {
            resource_type: t.into(),
            id: id.into(),
        })
    }

    #[test]
    fn by_id_takes_the_operation_s_own_keyed_type() {
        assert_eq!(
            by_id_of("issueUpdate", json!({"id": "i-1"})),
            target("issue", "i-1")
        );
        // A numeric id is its decimal text.
        assert_eq!(
            by_id_of("issueUpdate", json!({"id": 5})),
            target("issue", "5")
        );
        assert_eq!(by_id_of("issueUpdate", json!({"id": ""})), None);
        assert_eq!(by_id_of("issueBulkUpdate", json!({"input": {}})), None);
    }

    #[test]
    fn a_delete_acts_only_on_its_own_type() {
        // The payload's `product` is the parent that stays.
        assert_eq!(
            by_id_of("productVariantDelete", json!({"id": "1"})),
            target("productvariant", "1")
        );
        // `cancelOrder` names no record: its payload's issue is not it.
        assert_eq!(by_id_of("cancelOrder", json!({"id": "i-1"})), None);
    }

    #[test]
    fn an_update_falls_back_to_its_payload_s_one_keyed_member_it_names() {
        let bundle = mb_import::compile(SDL.as_bytes()).unwrap();
        // An `issueUpdate` whose resource type is its payload's: the
        // payload's one keyed member, the issue its name names.
        let mut op = bundle
            .operations
            .iter()
            .find(|o| o.id == "Mutation.issueUpdate")
            .unwrap()
            .clone();
        op.resource_type = Some("issuepayload".into());
        let args = json!({"id": "i-1"});
        assert_eq!(
            by_id(&bundle, &op, args.as_object().unwrap()),
            target("issue", "i-1")
        );
        // A member the name does not name: nothing.
        assert_eq!(by_id_of("setIssuePriority", json!({"id": "i-1"})), None);
        assert_eq!(by_id_of("updateTeamMember", json!({"id": "t-1"})), None);
        // Two keyed members: which one is unknown.
        assert_eq!(by_id_of("setPair", json!({"id": "i-1"})), None);
        // A member type with no `id` key is none (`keyed`).
        assert_eq!(by_id_of("setNote", json!({"id": "n-1"})), None);
    }

    #[test]
    fn update_of_keeps_the_record_s_members_only() {
        let bundle = mb_import::compile(SDL.as_bytes()).unwrap();
        let held = StoredResource {
            resource_type: "issue".into(),
            id: "i-1".into(),
            data: json!({"id": "i-1", "title": "Crash", "priority": 3, "extra": 0}),
        };
        let args =
            json!({"id": "i-2", "input": {"id": "x", "priority": 1, "stateId": "s", "extra": 9}});
        assert_eq!(
            Value::Object(update_of(&bundle, &held, args.as_object().unwrap())),
            json!({"priority": 1, "extra": 9})
        );
    }

    #[test]
    fn an_update_s_input_sets_its_members_and_the_ones_its_references_name() {
        let args = json!({"input": {"id": "I_1", "title": "T", "stateId": "s",
                "labelIds": ["l"], "categoryIds": ["c"], "patch": {"body": "B"}},
            "lines": [{"id": "L_1", "quantity": 2}, {"id": "L_2", "note": "x"}]});
        let args = args.as_object().unwrap();
        let sets = input_sets(args, "I_1");
        for member in ["title", "state", "labels", "categories", "body"] {
            assert!(sets.iter().any(|s| s == member), "{member}: {sets:?}");
        }
        assert!(!sets.iter().any(|s| s == "quantity"), "{sets:?}");
        let line = input_sets(args, "L_1");
        assert!(line.iter().any(|s| s == "quantity"), "{line:?}");
        assert!(!line.iter().any(|s| s == "note"), "{line:?}");
    }

    #[test]
    fn an_update_s_own_record_keeps_its_held_scalars_and_references_but_not_its_parts() {
        let held = StoredResource {
            resource_type: "cart".into(),
            id: "C_1".into(),
            data: json!({"id": "C_1", "note": "held", "total": 1, "owner": {"id": "U_1"},
                "cost": {"amount": 1}, "lines": [{"id": "L_1"}]}),
        };
        let mut answered = StoredResource {
            data: json!({"id": "C_1", "note": "model", "total": 2, "owner": {"id": "U_2"},
                "cost": {"amount": 2}, "lines": [{"id": "L_1"}, {"id": "L_2"}], "extra": 1}),
            ..held.clone()
        };
        let args = json!({"id": "C_1", "input": {"total": 2}});
        keep_held(args.as_object().unwrap(), &mut answered, Role::Own, &held);
        assert_eq!(
            answered.data,
            json!({"id": "C_1", "note": "held", "total": 2, "owner": {"id": "U_1"},
                "cost": {"amount": 2}, "lines": [{"id": "L_1"}, {"id": "L_2"}], "extra": 1})
        );
        let mut mentioned = StoredResource {
            data: json!({"id": "C_1", "note": "model", "extra": 1}),
            ..held.clone()
        };
        keep_held(
            args.as_object().unwrap(),
            &mut mentioned,
            Role::Mention,
            &held,
        );
        let mut expected = held.data.clone();
        expected["extra"] = json!(1);
        assert_eq!(mentioned.data, expected);
        assert!(keeps_held(Role::Mention, false));
        assert!(keeps_held(Role::Own, true));
        assert!(!keeps_held(Role::Own, false));
        assert!(!keeps_held(Role::Item, true));
    }
}
