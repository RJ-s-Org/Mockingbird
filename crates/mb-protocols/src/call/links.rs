//! The URL members of a record the mock stores, made to agree with what the call names.
//!
//! A member is a URL member when its schema says it holds a URL (a URL `format`, see
//! [`pages::is_url`]) or it is named `url`, `href`, `resourcePath`, `<x>_url` or `<x>Url`.
//! A model writes such a value blind (`https://example.invalid/issues/142`), so where it
//! shows the record's place, the place is rebuilt from what the server knows:
//!
//! - **A type read by path** (`/projects/{project}/tickets/{number}`): the value's path is
//!   matched against that template ([`align`]), a collection named in the singular
//!   matching one named in the plural. A value showing the template's end (the record
//!   itself) is the template filled: the call's path values for its parameters (by
//!   position against the call's own path), the record's own identity for its last
//!   one, and the base path the contract's `servers` give in front, unless the contract's
//!   example of the member starts it elsewhere (an `html_url` example under another host
//!   leaving `/repos` out), or the value itself starts after the template's leading
//!   literals. Its spelling of each literal stays. A value showing less of it (a parent's
//!   link, `repository_url`) has only the parameters it shows set. The record's own link
//!   (a member whose example shows the record's place, else `url`, `href`,
//!   `resourcePath`, `html_url` or `htmlUrl`) is built from the template whatever it
//!   held (a word the faker drew), a suffix of its last segment kept (`7.diff`);
//!   another link showing the whole template names another record of the type and
//!   keeps its identity, unless it goes on past it (`…/7/comments`); any other value the
//!   template does not match is left as it is.
//! - **A type with no read by path** (a GraphQL type): the value is placed under the URL
//!   the record's parent holds in the same member, the parent being the record a
//!   required id argument of the create names (`createIssue(input: {repositoryId})`'s
//!   repository): its collection segment and own identity follow the parent's path
//!   (`…/owner/repo` + `issues/7`), and a value pointing at the parent's own place
//!   (`…/issues/42#issuecomment-1` for a comment) is the parent's URL, its fragment kept.
//!   The record's own link (`url`, `href`, `resourcePath`, `html_url`, `htmlUrl`)
//!   holding a drawn word, or a link showing no identity that is relative or on a
//!   placeholder host, or, on a record the call creates, a link on any host that is
//!   not under its parent's place (a model's blind guess, owner and name swapped), is
//!   built there: the parent's URL, the type's name in the plural
//!   and the record's numeric identity (`…/owner/repo/issues/7`), else its first. When
//!   the type has a twin, the same type in another mock of its `shares` group read by
//!   path ([`Twin`]), its own link (a drawn word, or a value on a placeholder or known
//!   host not pointing at the parent's place) follows the twin's page link (`html_url`)
//!   when it is named as it, or is a bare `url` described as the HTML page's or of a
//!   type declaring no page link of its own while the twin has both an API `url` and a
//!   page link ([`Known::page_of`]); else the twin's link on the host the parent's URL
//!   is on (a GraphQL `url` under a parent on the page host is the twin's `html_url`),
//!   the one of the same name first, else with no parent URL the twin's link of the
//!   same name: laid out as its example shows the record's place, the
//!   parameters before the collection from the parent's URL or members, the record's
//!   number last. A parent holding no link has its own built first
//!   ([`parent_place`]): its twin's or read path's layout, else the mock's host and its
//!   values of the arguments its type is looked up by (`project(owner:, name:)` →
//!   `https://tracker.test/acme/roadmap`). With no parent link at all, the record's own
//!   link is the mock's host, the plural type name and its identity
//!   (`https://tracker.test/tickets/82`).
//! - **Examples**: a member's example is its schema's, else the record's whole
//!   example's, else its value in the type's success response examples the import
//!   keeps beside the bundle ([`mb_mcm::Bundle::example_links`]), those of its read
//!   first.
//! - **The host**: a value rebuilt along the read path takes the contract's example host
//!   for its member, when it has one. Otherwise a placeholder (`example.com`,
//!   `example.org`, `example.net`, `.invalid`, `.example`) is replaced by the example
//!   host, else the parent's, else the mock's first host ([`crate::MockRuntime::hosts`]:
//!   its own `hosts`, then its contract's `servers`); the record's own link rebuilt along
//!   the read path, and a value placed under its parent, also move to that host when
//!   their own is not one the mock knows (its hosts, those hosts without a leading
//!   `api.`, the hosts of the contract's URL examples and the parent's). Nothing is
//!   changed where no host is known.
//!
//! A member the request sent, or the description sets, is the client's or the author's,
//! and is never changed.
//!
//! What a type's links are built from is worked out once per type ([`TypeLinks`]); a call
//! only matches its values against it. Only the record's top-level members are settled
//! so; the records an answer nests only have a link no client can follow repaired
//! ([`settle_nested`]). For a type with no read by path, the record's own link placed
//! from a relative value is made absolute, but a path-like member (`resourcePath`, or
//! one whose example is a path) stays a path.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use mb_engine::consistency::{property_schema, required_members};
use mb_mcm::{Bundle, GraphqlOperationType};

use super::bundle_index::schema_parts;
use super::entities::type_check;
use super::owners::{path_segments, segment_param};
use super::relations::{Reference, references_in};
use super::*;

/// What a type's URL members are built from, computed once per type.
#[derive(Debug, Default)]
pub(crate) struct TypeLinks {
    /// The path template of the type's read by path, by segment
    /// (`[projects, {project}, tickets, {number}]`); empty when it has none or its path
    /// does not end in a parameter.
    read: Vec<String>,
    /// How many literal segments lead `read` (`repos` of `/repos/{owner}/…`).
    leading: usize,
    /// The record member the read's last parameter names.
    own: Option<String>,
    /// The members whose schema says they hold a URL.
    members: Vec<String>,
    /// Per member, what the contract's example of it shows.
    examples: HashMap<String, Example>,
    /// The hosts of the contract's URL examples, placeholders aside.
    hosts: Vec<String>,
    /// The required arguments of the query that looks one record of the type up by
    /// what names it (`project(owner:, name:)` → `[owner, name]`), in order; empty when
    /// it has none, or only one by id.
    lookup: Vec<String>,
    /// Whether the type declares a URL member named as a page link (`html_url`,
    /// `htmlUrl`).
    html_member: bool,
    /// The URL members whose description says they hold the HTML page's URL.
    html_described: Vec<String>,
}

/// What a contract's example of a URL member shows.
#[derive(Debug, Default)]
struct Example {
    /// Its origin (`https://host`), unless its host is a placeholder.
    origin: Option<String>,
    /// Where its path starts in [`TypeLinks::read`], when it shows the record's place.
    start: Option<usize>,
    /// The segments before that.
    prefix: Vec<String>,
    /// Its spelling of the literals of `read` it shows, by position in `read`.
    spelled: HashMap<usize, String>,
    /// Whether it ends where `read` does, with no suffix on its last segment
    /// (`…/pull/1347`, not `…/pull/1347.diff` or `…/pull/1347/commits`): the record's
    /// own place.
    whole: bool,
    /// Whether its last segment is a number.
    numeric: bool,
    /// Whether it is a path with no scheme and host (`/acme/roadmap`).
    relative: bool,
}

impl TypeLinks {
    fn of(rt: &MockRuntime, t: &str) -> Self {
        let bundle = rt.bundle();
        let mut links = TypeLinks::default();
        let mut schemas: Vec<&Value> = Vec::new();
        let checked = type_check(rt, t);
        if let Some((read, shape)) = checked {
            if let Some(schema) = shape.or_else(|| read.success_output()?.schema.as_ref()) {
                schemas.push(schema);
            }
            if let Binding::Http { path, .. } = &read.binding {
                let read_segments: Vec<String> = path_segments(path)
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if let Some(last) = read_segments.last().and_then(|s| segment_param(s)) {
                    links.own = read
                        .identity
                        .as_ref()
                        .filter(|i| i.path_param.as_deref() == Some(last))
                        .map(|i| i.path_field.clone().unwrap_or_else(|| i.field.clone()));
                    links.leading = read_segments
                        .iter()
                        .take_while(|s| segment_param(s).is_none())
                        .count();
                    links.read = read_segments;
                }
            }
        }
        // A type nothing reads by path (a GraphQL type) is its definition.
        if let Some(def) = bundle.defs.get(t).or_else(|| {
            bundle
                .defs
                .iter()
                .find(|(d, _)| d.eq_ignore_ascii_case(t))
                .map(|(_, s)| s)
        }) {
            schemas.push(def);
        }
        // Where the mock's own API URLs are: its hosts, under its base path.
        let api = Api {
            hosts: &rt.hosts,
            base: rt.base_paths.first().map_or_else(Vec::new, |b| {
                b.split('/').filter(|s| !s.is_empty()).collect()
            }),
        };
        // The links of the type's response examples, for a member with no example of
        // its own: those of its operations' answers or of its record's definition (the
        // type's, or the one its read answers), the read's first.
        let read_id = checked.map(|(read, _)| read.id.as_str());
        let mut records = vec![t];
        if let Some((read, shape)) = checked {
            let answered = read.success_output().and_then(|o| o.schema.as_ref());
            for schema in shape.into_iter().chain(answered) {
                let named = schema
                    .get("$ref")
                    .or_else(|| schema.get("items")?.get("$ref"))
                    .and_then(Value::as_str)
                    .and_then(|r| r.rsplit('/').next());
                records.extend(named);
            }
        }
        let of_type = |op: &str| {
            Some(op) == read_id
                || bundle.operations.iter().any(|o| {
                    o.id == op
                        && o.resource_type
                            .as_deref()
                            .is_some_and(|r| r.eq_ignore_ascii_case(t))
                })
        };
        let mut responded: Vec<&mb_mcm::ExampleLinks> = bundle
            .example_links
            .iter()
            .filter(|e| match e.record.as_deref() {
                // An answer of the type's operation showing another record (a status)
                // shows none of its links.
                Some(r) => records.iter().any(|x| r.eq_ignore_ascii_case(x)),
                None => of_type(&e.operation),
            })
            .collect();
        responded.sort_by_key(|e| Some(e.operation.as_str()) != read_id);
        let responded = |name: &str| {
            responded
                .iter()
                .find_map(|e| e.members.get(name))
                .map(String::as_str)
        };
        let mut drawn: Vec<(String, String)> = Vec::new();
        for schema in schemas {
            let (parts, _) = schema_parts(bundle, Some(schema));
            let whole_example = parts.iter().find_map(|p| {
                p.get("example")
                    .or_else(|| p.get("examples")?.as_array()?.first())
                    .filter(|e| e.is_object())
            });
            let Some(props) = shared::record_props(bundle, schema) else {
                continue;
            };
            for (name, member) in props {
                let declared = pages::is_url(bundle, member);
                if declared && !links.members.contains(name) {
                    links.members.push(name.clone());
                }
                if !(declared || url_named(name)) {
                    continue;
                }
                // A link named as a page link (`html_url`, `htmlUrl`, `htmlLink`); not
                // `bodyHTML`, which is no link.
                if squash(name).contains("html") {
                    links.html_member = true;
                }
                let (member_parts, _) = schema_parts(bundle, Some(member));
                let says_html = member_parts.iter().any(|p| {
                    p.get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.to_ascii_lowercase().contains("html"))
                });
                if says_html && !links.html_described.contains(name) {
                    links.html_described.push(name.clone());
                }
                if links.examples.contains_key(name) {
                    continue;
                }
                let example = member_parts
                    .iter()
                    .find_map(|p| {
                        p.get("example")
                            .or_else(|| p.get("examples")?.as_array()?.first())
                    })
                    .or_else(|| whole_example.and_then(|e| e.get(name)))
                    .map_or_else(|| responded(name), Value::as_str);
                match example {
                    Some(example) => {
                        if let Some(example) = links.example(example, &api) {
                            links.examples.insert(name.clone(), example);
                        }
                    }
                    None => drawn.extend(
                        member_parts
                            .iter()
                            .find_map(|p| p.get("pattern")?.as_str())
                            .and_then(pattern_example)
                            .map(|url| (name.clone(), url)),
                    ),
                }
            }
        }
        // A link with no example in any of the schemas: the URL its anchored `pattern`
        // spells.
        for (name, url) in drawn {
            if !links.examples.contains_key(&name)
                && let Some(example) = links.example(&url, &api)
            {
                links.examples.insert(name, example);
            }
        }
        links.lookup = lookup_arguments(bundle, t);
        links
    }

    /// What `text`, an example of a member, shows; `None` when it is no URL, or when it
    /// is one of the mock's own API URLs ([`Api`]) that reaches the record by another
    /// route than its read (GitHub's issue `url` example
    /// `https://api.github.com/repositories/42/issues/1` beside the read
    /// `/repos/{owner}/{repo}/issues/{issue_number}`, its `repositories` taken for the
    /// `{owner}`): an API URL showing the record's place by part of the read path starts
    /// it at one of the read's literals (`/repos/{owner}/{repo}` of
    /// `/orgs/{org}/teams/{team_slug}/repos/{owner}/{repo}`), and only a link elsewhere
    /// (a page link, `https://github.com/octocat/Hello-World/issues/1347`) starts it at
    /// a parameter, its leading literals left out.
    fn example(&mut self, text: &str, api: &Api<'_>) -> Option<Example> {
        let url = Url::parse(text)?;
        if let Some(origin) = url.origin
            && api
                .hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&host_of(origin)))
            && url.segments.starts_with(&api.base)
            && let Some((_, j, k)) = align(&url.segments, &self.read)
            && j > 0
            && j + k == self.read.len()
            && segment_param(&self.read[j]).is_some()
        {
            return None;
        }
        let origin = url.origin.filter(|o| !placeholder(&host_of(o)));
        if let Some(origin) = origin {
            let host = host_of(origin);
            if !self.hosts.contains(&host) {
                self.hosts.push(host);
            }
        }
        let mut example = Example {
            origin: origin.map(str::to_owned),
            relative: url.origin.is_none(),
            ..Example::default()
        };
        if let Some((i, j, k)) = align(&url.segments, &self.read)
            && j + k == self.read.len()
        {
            example.start = Some(j);
            example.prefix = url.segments[..i].iter().map(|s| (*s).to_owned()).collect();
            example.whole = i + k == url.segments.len()
                && !url.segments[i + k - 1].contains('.')
                && url.rest.is_empty();
            example.numeric = url.segments[i + k - 1].bytes().all(|b| b.is_ascii_digit());
            for x in j..j + k {
                if segment_param(&self.read[x]).is_none() {
                    example
                        .spelled
                        .insert(x, url.segments[i + x - j].to_owned());
                }
            }
        }
        Some(example)
    }

    fn is_url_member(&self, name: &str) -> bool {
        url_named(name) || self.members.iter().any(|m| m == name)
    }
}

/// Where a mock's own API URLs are: on one of its hosts
/// ([`crate::MockRuntime::hosts`]), under its base path.
#[derive(Default)]
struct Api<'a> {
    hosts: &'a [String],
    base: Vec<&'a str>,
}

/// The required arguments of the GraphQL query that reads one record of type `t` by what
/// names it, not by id (`project(owner: String!, name: String!)`), in the order declared;
/// empty when there is none.
fn lookup_arguments(bundle: &Bundle, t: &str) -> Vec<String> {
    bundle
        .operations
        .iter()
        .filter(|op| {
            matches!(
                op.binding,
                Binding::Graphql {
                    operation_type: GraphqlOperationType::Query,
                    ..
                }
            ) && op.identity.is_some()
                && op
                    .resource_type
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(t))
        })
        .filter_map(|op| op.input.body.as_ref())
        .map(|body| required_members(bundle, body))
        .find(|args| !args.is_empty() && !args.iter().any(|a| names_an_id(a)))
        .unwrap_or_default()
}

/// Whether argument `arg` names a record by its id: `id`, `<x>Id`, `<x>ID`, `<x>_id`.
fn names_an_id(arg: &str) -> bool {
    arg.eq_ignore_ascii_case("id")
        || (arg.len() > 2 && (arg.ends_with("Id") || arg.ends_with("ID")))
        || (arg.len() > 3 && arg.ends_with("_id"))
}

/// The links of type `t`, worked out on first use and kept with the bundle's index.
fn type_links(rt: &MockRuntime, t: &str) -> Arc<TypeLinks> {
    let cache = &rt.index().links;
    let held = cache.read().unwrap_or_else(PoisonError::into_inner);
    if let Some(links) = held.get(t) {
        return Arc::clone(links);
    }
    drop(held);
    let made = Arc::new(TypeLinks::of(rt, t));
    cache
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(t.to_owned())
        .or_insert_with(|| Arc::clone(&made));
    made
}

/// What a type of another mock of the `shares` group, the same type as one with no read
/// by path (REST `merges` beside GraphQL `MergeRequest`, see [`shared::equivalents`]),
/// shows of where its records live: the layout of each of its links whose contract
/// example (or, for `url` and `href` with none, whose read path) shows the record's own
/// place. Worked out once per type, when its mock joins the group.
#[derive(Debug)]
pub(crate) struct Twin {
    layouts: Vec<Layout>,
    /// The record member the read's last parameter names (`number`).
    own: Option<String>,
}

/// One link of a [`Twin`] showing the record's own place.
#[derive(Debug)]
struct Layout {
    /// The twin's member (`html_url`).
    member: String,
    /// Its origin (`https://tracker.test`), when known.
    origin: Option<String>,
    /// Its path: literals as the example spells them, the read's parameters, the
    /// record's own last.
    slots: Vec<Slot>,
    /// Whether the example's last segment is a number.
    numeric: bool,
}

#[derive(Debug)]
enum Slot {
    Literal(String),
    Param(String),
}

/// The twin `rt` makes of its type `t`: `None` when `t` is not read by path or no link
/// of it shows the record's own place.
pub(crate) fn twin_of(rt: &MockRuntime, t: &str) -> Option<Twin> {
    let (read, _) = type_check(rt, t)?;
    if !matches!(read.binding, Binding::Http { .. }) {
        return None;
    }
    let base: Vec<String> = rt
        .base_paths
        .first()
        .map(|b| {
            b.split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let host = rt
        .hosts
        .iter()
        .map(String::as_str)
        .find(|h| !placeholder(h));
    Twin::of(&type_links(rt, t), host, base)
}

impl Twin {
    /// The twin of a type of `links`, under `host` and base path `base`.
    fn of(links: &TypeLinks, host: Option<&str>, base: Vec<String>) -> Option<Self> {
        let read = &links.read;
        if read.is_empty() {
            return None;
        }
        let mut names: Vec<&String> = links.examples.keys().chain(&links.members).collect();
        names.sort();
        names.dedup();
        let mut layouts = Vec::new();
        for name in names {
            let (origin, prefix, start, example) = match links.examples.get(name) {
                Some(e) => match e.start {
                    Some(start) if e.whole => (e.origin.clone(), e.prefix.clone(), start, Some(e)),
                    _ => continue,
                },
                // A link with no example named as the record's own: its read path under
                // the mock's host and base path.
                None if matches!(name.as_str(), "url" | "href") => {
                    (host.map(|h| format!("https://{h}")), base.clone(), 0, None)
                }
                None => continue,
            };
            let mut slots: Vec<Slot> = prefix.into_iter().map(Slot::Literal).collect();
            for (x, segment) in read.iter().enumerate().skip(start) {
                slots.push(match segment_param(segment) {
                    Some(param) => Slot::Param(param.to_owned()),
                    None => Slot::Literal(
                        example
                            .and_then(|e| e.spelled.get(&x).cloned())
                            .unwrap_or_else(|| segment.clone()),
                    ),
                });
            }
            layouts.push(Layout {
                member: name.clone(),
                origin,
                slots,
                numeric: example.is_none_or(|e| e.numeric),
            });
        }
        (!layouts.is_empty()).then(|| Twin {
            layouts,
            own: links.own.clone(),
        })
    }
}

/// The URL anchored regular expression `pattern` matches, drawn from it: its literals
/// as they are and the least each class and quantifier asks (`[0-9]{1,4}` → `1`,
/// `[a-z][a-z0-9-]{2,15}` → `aaa`), for a link member a contract shows by a pattern
/// alone (`^https://github\.com/[a-z]+/[a-z]+/pull/[0-9]+$`). `None` unless it is
/// anchored at both ends and spells an `http`/`https` URL, or when it holds a group, an
/// alternative or an optional part (`?`, `*`, `{0,n}`), which leave the URL's shape
/// open.
fn pattern_example(pattern: &str) -> Option<String> {
    let body = pattern.strip_prefix('^')?.strip_suffix('$')?;
    let mut out = String::new();
    // The last unit, which a quantifier repeats.
    let mut last = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        let unit = match c {
            '\\' => match chars.next()? {
                'd' => "1".to_owned(),
                'w' => "a".to_owned(),
                e if e.is_ascii_alphanumeric() => return None,
                e => e.to_string(),
            },
            '[' => {
                let mut class = Vec::new();
                loop {
                    match chars.next()? {
                        ']' => break,
                        '\\' => class.push(match chars.next()? {
                            'd' => '1',
                            'w' => 'a',
                            e if e.is_ascii_alphanumeric() => return None,
                            e => e,
                        }),
                        c => class.push(c),
                    }
                }
                if class.first() == Some(&'^') {
                    return None;
                }
                let first = *class.first()?;
                // A digit class (`[0-9]`) draws `1`, a number with no leading zero.
                let digits = class.len() >= 3 && class[1] == '-' && first == '0' && class[2] >= '1';
                (if digits { '1' } else { first }).to_string()
            }
            // Any character: a lone one is a host's unescaped dot, kept; a repeated one
            // (`.+`, `.{3}`) a run of anything.
            '.' if matches!(chars.peek(), Some('+' | '{')) => "a".to_owned(),
            '.' => ".".to_owned(),
            '+' => continue,
            '{' => {
                let mut bounds = String::new();
                loop {
                    match chars.next()? {
                        '}' => break,
                        c => bounds.push(c),
                    }
                }
                let least: usize = bounds.split(',').next()?.trim().parse().ok()?;
                // None at all is an optional part, open like `?`.
                if least == 0 {
                    return None;
                }
                for _ in 1..least {
                    out.push_str(&last);
                }
                continue;
            }
            '(' | ')' | '|' | '?' | '*' | '^' | '$' => return None,
            c => c.to_string(),
        };
        out.push_str(&unit);
        last = unit;
    }
    (out.starts_with("https://") || out.starts_with("http://")).then_some(out)
}

/// `html_url`, `htmlUrl` → `htmlurl`: a member's name as REST and GraphQL both spell it.
fn squash(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether member `name` is named as a URL is: `url`, `href`, `resourcePath`, `<x>_url`,
/// `<x>Url`.
fn url_named(name: &str) -> bool {
    matches!(name, "url" | "href" | "resourcePath")
        || (name.len() > 4 && name.ends_with("_url"))
        || (name.len() > 3 && name.ends_with("Url"))
}

/// `word` in the plural, as a URL's collection segment names it: `tickets`, `entries`,
/// `boxes`.
fn plural(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if let Some(stem) = lower.strip_suffix('y')
        && !stem.ends_with(['a', 'e', 'i', 'o', 'u'])
    {
        return format!("{stem}ies");
    }
    if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        return format!("{lower}es");
    }
    format!("{lower}s")
}

/// Whether `host` is a placeholder no real API serves: `example.com`, `example.org`,
/// `example.net` and their subdomains, and any host under `.invalid` or `.example`.
fn placeholder(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    ["example.com", "example.org", "example.net"]
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|h| h.ends_with('.')))
        || ["invalid", "example"]
            .iter()
            .any(|tld| host == *tld || host.strip_suffix(tld).is_some_and(|h| h.ends_with('.')))
}

/// The host of `origin` (`https://user@Host:8443`), lower case.
fn host_of(origin: &str) -> String {
    let authority = origin.split_once("://").map_or(origin, |(_, a)| a);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map_or(v6, |(h, _)| h),
        None => host.split(':').next().unwrap_or_default(),
    };
    host.to_ascii_lowercase()
}

/// A URL value, cut where its place can be rebuilt.
struct Url<'a> {
    /// `scheme://authority`; `None` for a path alone.
    origin: Option<&'a str>,
    /// The path's segments, empty ones left out.
    segments: Vec<&'a str>,
    /// Whether the path ends in `/`.
    slash: bool,
    /// The query and fragment, as written.
    rest: &'a str,
}

impl<'a> Url<'a> {
    /// `text` as an absolute URL or an absolute path; `None` for anything else.
    fn parse(text: &'a str) -> Option<Self> {
        if text.is_empty() || text.contains(char::is_whitespace) {
            return None;
        }
        let (origin, after) = match text.find("://") {
            Some(at)
                if at > 0
                    && text[..at]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
            {
                let end = text[at + 3..]
                    .find(['/', '?', '#'])
                    .map_or(text.len(), |p| at + 3 + p);
                if end == at + 3 {
                    return None;
                }
                (Some(&text[..end]), &text[end..])
            }
            _ if text.starts_with('/') && !text.starts_with("//") => (None, text),
            _ => return None,
        };
        let cut = after.find(['?', '#']).unwrap_or(after.len());
        let (path, rest) = after.split_at(cut);
        Some(Url {
            origin,
            segments: path.split('/').filter(|s| !s.is_empty()).collect(),
            slash: path.ends_with('/'),
            rest,
        })
    }

    /// The URL with `origin` and `segments` in place of its own, ending in `/` when
    /// `slash`.
    fn render(&self, origin: Option<&str>, segments: &[String], slash: bool) -> String {
        let mut out = origin.unwrap_or_default().to_owned();
        for segment in segments {
            out.push('/');
            out.push_str(segment);
        }
        if slash || (segments.is_empty() && origin.is_none()) {
            out.push('/');
        }
        out.push_str(self.rest);
        out
    }
}

/// Whether path segment `segment` is template segment `template`'s: anything but a
/// template of its own for a parameter, else the literal regardless of case, in the
/// singular or the plural (`pull` and `pulls`).
fn fits(segment: &str, template: &str) -> bool {
    if segment_param(template).is_some() {
        return !segment.contains(['{', '}']);
    }
    let (a, b) = (segment.to_ascii_lowercase(), template.to_ascii_lowercase());
    a == b || a.strip_suffix('s') == Some(&b) || b.strip_suffix('s') == Some(&a)
}

/// The longest run of `segments` that fits a run of `template`, holding a literal and a
/// parameter of it: `(start in segments, start in template, length)`. Of runs as long,
/// one reaching the template's end, then the earliest.
fn align(segments: &[&str], template: &[String]) -> Option<(usize, usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None;
    for i in 0..segments.len() {
        for j in 0..template.len() {
            let mut k = 0;
            while i + k < segments.len()
                && j + k < template.len()
                && fits(segments[i + k], &template[j + k])
            {
                k += 1;
            }
            let window = &template[j..j + k];
            let params = window.iter().filter(|s| segment_param(s).is_some()).count();
            if params == 0 || params == k {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, bj, bk)) => {
                    k > bk || (k == bk && j + k == template.len() && bj + bk != template.len())
                }
            };
            if better {
                best = Some((i, j, k));
            }
        }
    }
    best
}

/// The values of `read`'s parameters `call` gives: its path values, by position where
/// its own path runs as `read` does (`/projects/{project}/tickets` under
/// `/projects/{project}/tickets/{number}`).
fn read_params(read: &[String], op: &Operation, call: &OperationCall) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Binding::Http { path, .. } = &op.binding else {
        return out;
    };
    let own: Vec<&str> = path_segments(path)
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    for (segment, template) in own.iter().zip(read) {
        match (segment_param(segment), segment_param(template)) {
            (Some(param), Some(name)) => {
                if let Some(value) = call.path_params.get(param).and_then(id_string) {
                    out.insert(name.to_owned(), value);
                }
            }
            (None, None) if fits(segment, template) => {}
            _ => break,
        }
    }
    out
}

/// What a call knows of the record whose links it settles.
struct Known<'a> {
    links: &'a TypeLinks,
    /// The read's parameters' values.
    params: HashMap<String, String>,
    /// The value of the read's last parameter: the record's own.
    own: Option<String>,
    /// The record's identity values, its own first.
    owns: Vec<String>,
    /// The base path's segments.
    base: Vec<String>,
    /// The mock's first host.
    host: Option<&'a str>,
    /// The hosts a value may keep.
    accepted: Vec<String>,
    /// The records the call's required id arguments name.
    parents: &'a [StoredResource],
    /// The type's collection segment under a parent's URL (`tickets`).
    collection: String,
    /// For a type with no read by path, its twin in another mock of the group.
    twin: Option<&'a Twin>,
    /// The record's identity values the twin's own parameter may take: its value of
    /// the twin's own member first.
    twin_owns: Vec<String>,
    /// When no parent holds a link, the first parent's link built as its own would be
    /// ([`parent_place`]).
    built_parent: Option<Built>,
    /// The record is one the call creates: its own link, written blind by a model (a
    /// pool record's, a fill's), is built under its parent's known place when it lies
    /// elsewhere (types with no read by path).
    created: bool,
}

/// A link built afresh: its origin (none for a path alone) and path segments.
#[derive(Debug, Clone)]
struct Built {
    origin: Option<String>,
    segments: Vec<String>,
}

/// The members a record's own link goes by when no contract example says otherwise.
const OWN_LINKS: [&str; 5] = ["url", "href", "resourcePath", "html_url", "htmlUrl"];

impl Known<'_> {
    /// `text`, member `name`'s value, with its place and host as the call says; `None`
    /// when they already are, or nothing better is known.
    fn settle(&self, name: &str, text: &str) -> Option<String> {
        let example = self.links.examples.get(name);
        let own_link = self.own_link(name, example);
        let Some(url) = Url::parse(text) else {
            // No URL at all (a drawn word): the record's own link is built, when its
            // read says where it is, else under its parent's.
            if self.links.read.is_empty() {
                return self
                    .own_by_twin(name)
                    .map(|(origin, path)| BLANK.render(origin.as_deref(), &path, false))
                    .or_else(|| self.own_under_parent(name));
            }
            if !own_link {
                return None;
            }
            let path = self.build(example)?;
            let origin = match name {
                "resourcePath" => None,
                _ => Some(
                    example
                        .and_then(|e| e.origin.clone())
                        .or_else(|| self.host.map(|h| format!("https://{h}")))?,
                ),
            };
            return Some(BLANK.render(origin.as_deref(), &path, false));
        };
        let parent = self.parent_url(name);
        let rebuilt = if self.links.read.is_empty() {
            let placed = parent
                .as_ref()
                .and_then(|p| self.under_parent(&url.segments, &p.segments));
            // The record's own link, unless it points at its parent's place or is on a
            // host the mock does not know, follows its twin's layout.
            let ours = url.origin.is_none_or(|o| {
                let host = host_of(o);
                placeholder(&host) || self.accepted.contains(&host)
            });
            if ours
                && placed.as_ref().is_none_or(|(_, own_place)| *own_place)
                && let Some((origin, path)) = self.own_by_twin(name)
            {
                let built = url.render(origin.as_deref(), &path, false);
                return (built != text).then_some(built);
            }
            let placed = placed.map(|(path, _)| path);
            // A drawn link showing no identity, relative or on a placeholder host (the
            // faker's `/harbor/cedar` or `https://example.com/harbor`), is the record's
            // own link built afresh; so is a created record's own link on any host that
            // is not at or under its parent's place (a model wrote it without knowing where the
            // record is: owner and name swapped), when that place is known.
            let misplaced = self.created
                && self.parent_link(name).is_some_and(|parent| {
                    !(url.segments.len() >= parent.segments.len()
                        && url
                            .segments
                            .iter()
                            .zip(&parent.segments)
                            .all(|(a, b)| a == b))
                });
            if placed.is_none()
                && (misplaced || url.origin.is_none_or(|o| placeholder(&host_of(o))))
                && let Some(built) = self.own_under_parent(name)
            {
                return (built != text).then_some(built);
            }
            placed
        } else {
            self.along_read(&url.segments, example, own_link)
                .or_else(|| own_link.then(|| self.build(example)).flatten())
        };
        // With no read by path, the record's own link placed from a path alone is
        // absolute, unless the member holds paths.
        let absolute = url.origin.is_none()
            && self.links.read.is_empty()
            && rebuilt.is_some()
            && OWN_LINKS.contains(&name)
            && !self.path_like(name);
        let origin = match url.origin {
            None if absolute => example
                .and_then(|e| e.origin.clone())
                .or_else(|| {
                    parent
                        .as_ref()
                        .and_then(|p| p.origin)
                        .filter(|o| !placeholder(&host_of(o)))
                        .map(str::to_owned)
                })
                .or_else(|| self.host.map(|h| format!("https://{h}"))),
            _ => None,
        };
        let origin = origin.or_else(|| {
            url.origin.map(|origin| {
                let host = host_of(origin);
                let example_origin = example.and_then(|e| e.origin.as_deref());
                let parent_origin = parent
                    .as_ref()
                    .and_then(|p| p.origin)
                    .filter(|o| !placeholder(&host_of(o)));
                if rebuilt.is_some()
                    && !self.links.read.is_empty()
                    && let Some(example) = example_origin
                {
                    return example.to_owned();
                }
                // A link to anything but the record (an avatar) may live on any host.
                let off = placeholder(&host)
                    || (rebuilt.is_some()
                        && (own_link || self.links.read.is_empty())
                        && !self.accepted.contains(&host));
                if !off {
                    return origin.to_owned();
                }
                let scheme = origin.split_once("://").map_or("https", |(s, _)| s);
                example_origin
                    .map(str::to_owned)
                    .or_else(|| parent_origin.map(str::to_owned))
                    .or_else(|| self.host.map(|h| format!("{scheme}://{h}")))
                    .unwrap_or_else(|| origin.to_owned())
            })
        });
        let segments: Vec<String> =
            rebuilt.unwrap_or_else(|| url.segments.iter().map(|s| (*s).to_owned()).collect());
        let same_path = segments.len() == url.segments.len()
            && segments.iter().zip(&url.segments).all(|(a, b)| a == b);
        if same_path && origin.as_deref() == url.origin {
            return None;
        }
        let slash = url.slash && (same_path || !url.segments.is_empty());
        Some(url.render(origin.as_deref(), &segments, slash))
    }

    /// Whether member `name` is the record's own link, which may be built whatever it
    /// held: one the contract's example shows the record's place in, else one named
    /// `url`, `href`, `resourcePath`, `html_url` or `htmlUrl`. A link to anything else
    /// (`avatar_url`, `comments_url`) is only ever corrected.
    fn own_link(&self, name: &str, example: Option<&Example>) -> bool {
        !self.links.read.is_empty()
            && match example {
                Some(e) => e.start.is_some(),
                None => OWN_LINKS.contains(&name),
            }
    }

    /// The record's place along the type's read by path: from where the member's example
    /// starts it, else the base path and the whole read path; `None` when a parameter is
    /// unknown.
    fn build(&self, example: Option<&Example>) -> Option<Vec<String>> {
        match example.and_then(|e| e.start.map(|s| (e, s))) {
            Some((e, start)) => self.fill(e.prefix.clone(), start, &|_| None, (Some(e), true)),
            None => self.fill(self.base.clone(), 0, &|_| None, (None, true)),
        }
    }

    /// `out` followed by the type's read path from `start`, filled: the record's own
    /// identity for its last parameter when `own` (a suffix the value gave it, `.diff`,
    /// kept), the call's values for the others, else what `shown` (the value's segment
    /// at that place) says; each literal as `shown` spells it, else as the example does.
    /// `None` when a parameter has no value.
    fn fill(
        &self,
        mut out: Vec<String>,
        start: usize,
        shown: &dyn Fn(usize) -> Option<String>,
        (example, own): (Option<&Example>, bool),
    ) -> Option<Vec<String>> {
        let read = &self.links.read;
        let n = read.len();
        for (x, template) in read.iter().enumerate().skip(start) {
            let value = match segment_param(template) {
                Some(_) if x + 1 == n && own && self.own.is_some() => {
                    let suffix = shown(x)
                        .and_then(|s| s.find('.').map(|at| s[at..].to_owned()))
                        .unwrap_or_default();
                    self.own.as_ref().map(|o| format!("{o}{suffix}"))
                }
                Some(param) => self.params.get(param).cloned().or_else(|| shown(x)),
                None => shown(x)
                    .or_else(|| example.and_then(|e| e.spelled.get(&x).cloned()))
                    .or_else(|| Some(template.clone())),
            };
            out.push(value?);
        }
        Some(out)
    }

    /// The path of a value following the type's read by path; `None` when the value
    /// does not, or a parameter it needs is unknown. The record's own identity goes in
    /// only for its own link (`own_link`), or a value going on past the read path (its
    /// `/comments`): another link of the full path (a `duplicate_of_url`) names another
    /// record of the type.
    fn along_read(
        &self,
        segments: &[&str],
        example: Option<&Example>,
        own_link: bool,
    ) -> Option<Vec<String>> {
        let read = &self.links.read;
        let n = read.len();
        let (i, j, k) = align(segments, read)?;
        let shown = |x: usize| {
            (j..j + k)
                .contains(&x)
                .then(|| segments[i + x - j].to_owned())
        };
        if j + k < n {
            // A link to what holds the record: only the parameters it shows are set.
            let mut out: Vec<String> = segments.iter().map(|s| (*s).to_owned()).collect();
            for x in j..j + k {
                if let Some(value) = segment_param(&read[x]).and_then(|p| self.params.get(p)) {
                    out[i + x - j].clone_from(value);
                }
            }
            return Some(out);
        }
        let (prefix, start) = match example.and_then(|e| e.start.map(|s| (e, s))) {
            Some((e, start)) => (e.prefix.clone(), start),
            None if j == 0 || (i == 0 && j == self.links.leading) => {
                (segments[..i].iter().map(|s| (*s).to_owned()).collect(), j)
            }
            None => (self.base.clone(), 0),
        };
        let own = own_link || i + k < segments.len();
        let mut out = self.fill(prefix, start, &shown, (example, own))?;
        out.extend(segments[i + k..].iter().map(|s| (*s).to_owned()));
        Some(out)
    }

    /// The path of a value placed under its parent's `parent` path, and whether it shows
    /// the record's own place (not the parent's); `None` when it shows no identity to
    /// place.
    fn under_parent(&self, segments: &[&str], parent: &[&str]) -> Option<(Vec<String>, bool)> {
        if parent.is_empty() {
            return None;
        }
        let exact = segments
            .iter()
            .rposition(|s| self.owns.iter().any(|o| o == s));
        let (at, exact) = match exact {
            Some(at) => (at, true),
            None => {
                let last = segments.len().checked_sub(1)?;
                let digits = segments[last].bytes().all(|b| b.is_ascii_digit());
                if !digits {
                    return None;
                }
                (last, false)
            }
        };
        if at == 0 {
            return None;
        }
        let collection = segments[at - 1];
        let mut out: Vec<String> = parent.iter().map(|s| (*s).to_owned()).collect();
        let names_parent =
            parent.len() >= 2 && fits(collection, parent[parent.len() - 2]) && !exact;
        if !names_parent {
            let own = match exact {
                true => segments[at].to_owned(),
                false => self
                    .owns
                    .iter()
                    .find(|o| !o.is_empty() && o.bytes().all(|b| b.is_ascii_digit()))
                    .cloned()
                    .unwrap_or_else(|| segments[at].to_owned()),
            };
            out.push(collection.to_owned());
            out.push(own);
        }
        out.extend(segments[at + 1..].iter().map(|s| (*s).to_owned()));
        Some((out, !names_parent))
    }

    /// For a type with no read by path, member `name` as its twin lays the record's own
    /// link out: origin and path. The twin's link is the one on the host the parent's
    /// URL in `name` is on (a GraphQL `url` whose parent's is on the page host is REST's
    /// page link, `html_url`), the one named as `name` first; with no such parent URL,
    /// the one named as `name`. Its parameters before the record's collection take what
    /// the parent's URL shows there, else the parent's members of their names (an
    /// `owner`'s `login` or `name`) or, for one naming the parent's type (`repo` of a
    /// repository), its `name`; its last the record's own identity. `None` when there
    /// is no twin, no link fits or a parameter has no value.
    fn own_by_twin(&self, name: &str) -> Option<(Option<String>, Vec<String>)> {
        let twin = self.twin?;
        let parent = self.parent_url(name);
        let parent_origin = parent
            .as_ref()
            .and_then(|p| p.origin)
            .filter(|o| !placeholder(&host_of(o)));
        let same = |l: &&Layout| squash(&l.member) == squash(name);
        let layout = match (self.page_of(name, twin), parent_origin.map(host_of)) {
            (Some(page), _) => page,
            (None, Some(host)) => {
                let on_host: Vec<&Layout> = twin
                    .layouts
                    .iter()
                    .filter(|l| l.origin.as_deref().is_some_and(|o| host_of(o) == host))
                    .collect();
                on_host.iter().copied().find(same).or_else(|| {
                    matches!(name, "url" | "href" | "html_url" | "htmlUrl")
                        .then(|| on_host.first().copied())
                        .flatten()
                })?
            }
            (None, None) => twin.layouts.iter().find(same)?,
        };
        let slots = &layout.slots;
        let (Some(Slot::Param(_)), Some(before)) = (slots.last(), slots.len().checked_sub(1))
        else {
            return None;
        };
        let own = self.twin_owns.iter().find(|o| {
            !o.is_empty() && (!layout.numeric || o.bytes().all(|b| b.is_ascii_digit()))
        })?;
        // What the parent's place is: the slots up to the record's collection.
        let upto = slots[..before]
            .iter()
            .rposition(|s| matches!(s, Slot::Literal(_)))
            .unwrap_or(0);
        let shown: Option<&[&str]> =
            parent
                .as_ref()
                .map(|p| p.segments.as_slice())
                .filter(|segments| {
                    segments.len() == upto
                        && slots[..upto]
                            .iter()
                            .zip(segments.iter())
                            .all(|(slot, s)| match slot {
                                Slot::Literal(l) => fits(s, l),
                                Slot::Param(_) => true,
                            })
                });
        let mut path = Vec::with_capacity(slots.len());
        for (x, slot) in slots.iter().enumerate() {
            path.push(match slot {
                Slot::Literal(l) => l.clone(),
                Slot::Param(_) if x == before => own.clone(),
                Slot::Param(param) => match shown {
                    Some(segments) if x < upto => segments[x].to_owned(),
                    _ => self.parents.iter().find_map(|p| param_of(param, p))?,
                },
            });
        }
        let origin = layout
            .origin
            .clone()
            .or_else(|| parent_origin.map(str::to_owned))
            .or_else(|| self.host.map(|h| format!("https://{h}")));
        Some((origin, path))
    }

    /// The twin's page link (`html_url`) that member `name` maps to whatever host the
    /// parent's URL is on: a member named as it (`htmlUrl`); a bare `url` whose
    /// description says it is the HTML page's, or when the type declares no page link
    /// of its own while the twin has both an API `url` and a page link (a GraphQL
    /// API's `url` is the record's page). `None` otherwise, or when the twin has no
    /// page link.
    fn page_of<'t>(&self, name: &str, twin: &'t Twin) -> Option<&'t Layout> {
        let page = twin
            .layouts
            .iter()
            .find(|l| squash(&l.member) == "htmlurl")?;
        let maps = match squash(name).as_str() {
            "htmlurl" => true,
            "url" => {
                self.links.html_described.iter().any(|m| m == name)
                    || (!self.links.html_member
                        && twin.layouts.iter().any(|l| squash(&l.member) == "url"))
            }
            _ => false,
        };
        maps.then_some(page)
    }

    /// For a type with no read by path, the record's own link (member `name` being one
    /// of [`OWN_LINKS`]) built under its parent's link ([`Self::parent_link`]): the
    /// parent's (on the mock's host when the parent's is a placeholder or has none),
    /// the type's collection and the record's numeric identity
    /// (`…/acme/roadmap/tickets/82`), else its first; with no parent link, the mock's
    /// host, the collection and the identity (`https://tracker.test/tickets/82`). A
    /// path-like member ([`Self::path_like`]) takes the same path with no scheme and
    /// host. `None` for any other member, with no identity, or with neither a parent
    /// link nor a host.
    fn own_under_parent(&self, name: &str) -> Option<String> {
        if !OWN_LINKS.contains(&name) {
            return None;
        }
        let own = self
            .owns
            .iter()
            .find(|o| !o.is_empty() && o.bytes().all(|b| b.is_ascii_digit()))
            .or_else(|| self.owns.iter().find(|o| !o.is_empty()))?;
        let parent = self.parent_link(name);
        let host = self.host.map(|h| format!("https://{h}"));
        let origin = match parent.as_ref().map(|p| p.origin.as_deref()) {
            _ if self.path_like(name) => None,
            Some(Some(o)) if !placeholder(&host_of(o)) => Some(o.to_owned()),
            Some(o) => host.or_else(|| o.map(str::to_owned)),
            None => Some(host?),
        };
        let mut segments = parent.map(|p| p.segments).unwrap_or_default();
        segments.push(self.collection.clone());
        segments.push(own.clone());
        Some(BLANK.render(origin.as_deref(), &segments, false))
    }

    /// The link of the record's first parent that member `name` goes under: the URL a
    /// parent holds in `name` (or, for a path-like member, in `url`), else the parent's
    /// link built afresh when no parent holds one.
    fn parent_link(&self, name: &str) -> Option<Built> {
        let held = self.parent_url(name).or_else(|| {
            self.path_like(name)
                .then(|| self.parent_url("url"))
                .flatten()
        });
        match held {
            Some(url) => Some(Built {
                origin: url.origin.map(str::to_owned),
                segments: url.segments.iter().map(|s| (*s).to_owned()).collect(),
            }),
            None => self.built_parent.clone(),
        }
    }

    /// Whether member `name` holds a path with no scheme and host: `resourcePath`, or a
    /// member whose contract example is such a path.
    fn path_like(&self, name: &str) -> bool {
        name == "resourcePath" || self.links.examples.get(name).is_some_and(|e| e.relative)
    }

    /// The URL the first parent holds in member `name`.
    fn parent_url(&self, name: &str) -> Option<Url<'_>> {
        self.parents.iter().find_map(|p| {
            let url = Url::parse(p.data.get(name)?.as_str()?)?;
            (!url.segments.is_empty()).then_some(url)
        })
    }
}

/// No URL: what a link built afresh is rendered from.
const BLANK: Url<'static> = Url {
    origin: None,
    segments: Vec::new(),
    slash: false,
    rest: "",
};

/// The value parent record `parent` gives path parameter `param`: its member of that
/// name (as is, in snake_case or camelCase; an object's `login`, `name` or `slug`), else
/// its `name` when `param` is its type's name or the start of it (`repo` of a
/// `repository`, `project`; not `project_id`).
fn param_of(param: &str, parent: &StoredResource) -> Option<String> {
    let data = parent.data.as_object()?;
    let wanted = squash(param);
    let named = data.iter().find_map(|(key, value)| {
        (squash(key) == wanted).then_some(value)?;
        match value {
            Value::Object(o) => ["login", "name", "slug"]
                .iter()
                .find_map(|k| o.get(*k).and_then(id_string)),
            v => id_string(v),
        }
    });
    if named.is_some() {
        return named;
    }
    let kind = squash(&parent.resource_type);
    let names_type = wanted.len() >= 3 && kind.starts_with(&wanted);
    names_type
        .then(|| data.get("name").and_then(id_string))
        .flatten()
}

/// The link of `parent`, a held record holding none, built as its own link would be:
/// its twin's link (the one named `url` first), else its type's read by path, each
/// filled from its members ([`param_of`]), its own identity for a last parameter none
/// names; else the mock's host and the values its members give the arguments its type
/// is looked up by (`project(owner:, name:)` →
/// `https://tracker.test/<owner login>/<name>`).
/// `None` when a value is missing, or no host is known for a read path or a lookup.
fn parent_place(rt: &MockRuntime, parent: &StoredResource, host: Option<&str>) -> Option<Built> {
    let t = parent.resource_type.as_str();
    let identity = rt.index().identity_fields(t);
    let https = host.map(|h| format!("https://{h}"));
    let by_twin = rt
        .shared_types
        .twin(rt, t)
        .and_then(|twin| place_by_twin(&twin, parent, identity, https.as_deref()));
    if by_twin.is_some() {
        return by_twin;
    }
    let links = type_links(rt, t);
    let base = rt
        .base_paths
        .first()
        .map(String::as_str)
        .unwrap_or_default();
    place_by_read(&links, base, parent, identity, https.as_deref())
        .or_else(|| place_by_lookup(&links, parent, https.as_deref()))
}

/// `parent`'s own identity: its member `member`, else its `identity` members, its
/// `number`, its `id`; a number only when `numeric`.
fn identity_of(
    parent: &StoredResource,
    member: Option<&str>,
    identity: &[String],
    numeric: bool,
) -> Option<String> {
    member
        .into_iter()
        .chain(identity.iter().map(String::as_str))
        .chain(["number", "id"])
        .filter_map(|m| mb_mcm::member_at(&parent.data, m).and_then(id_string))
        .find(|v| !v.is_empty() && (!numeric || v.bytes().all(|b| b.is_ascii_digit())))
}

/// `parent`'s value of path parameter `param` ([`param_of`]), when it can stand in a
/// path segment.
fn segment_of(param: &str, parent: &StoredResource) -> Option<String> {
    param_of(param, parent).filter(|v| !v.is_empty() && !v.contains(char::is_whitespace))
}

/// `parent`'s link as its `twin` lays its links out: the one named `url` first.
fn place_by_twin(
    twin: &Twin,
    parent: &StoredResource,
    identity: &[String],
    https: Option<&str>,
) -> Option<Built> {
    let layout = twin
        .layouts
        .iter()
        .find(|l| squash(&l.member) == "url")
        .or_else(|| twin.layouts.first())?;
    let last = layout.slots.len().saturating_sub(1);
    let segments = layout
        .slots
        .iter()
        .enumerate()
        .map(|(x, slot)| match slot {
            Slot::Literal(l) => Some(l.clone()),
            Slot::Param(param) if x == last => segment_of(param, parent)
                .or_else(|| identity_of(parent, twin.own.as_deref(), identity, layout.numeric)),
            Slot::Param(param) => segment_of(param, parent),
        })
        .collect::<Option<Vec<String>>>()?;
    Some(Built {
        origin: layout.origin.clone().or_else(|| https.map(str::to_owned)),
        segments,
    })
}

/// `parent`'s link along its type's read by path (`links`) under base path `base`, on
/// the mock's host.
fn place_by_read(
    links: &TypeLinks,
    base: &str,
    parent: &StoredResource,
    identity: &[String],
    https: Option<&str>,
) -> Option<Built> {
    let last = links.read.len().checked_sub(1)?;
    let origin = https?.to_owned();
    let segments = base
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| Some(s.to_owned()))
        .chain(links.read.iter().enumerate().map(|(x, segment)| {
            match segment_param(segment) {
                None => Some(segment.clone()),
                Some(param) if x == last => segment_of(param, parent)
                    .or_else(|| identity_of(parent, links.own.as_deref(), identity, false)),
                Some(param) => segment_of(param, parent),
            }
        }))
        .collect::<Option<Vec<String>>>()?;
    Some(Built {
        origin: Some(origin),
        segments,
    })
}

/// `parent`'s link on the mock's host: its values of its type's lookup arguments.
fn place_by_lookup(
    links: &TypeLinks,
    parent: &StoredResource,
    https: Option<&str>,
) -> Option<Built> {
    if links.lookup.is_empty() {
        return None;
    }
    let segments = links
        .lookup
        .iter()
        .map(|arg| segment_of(arg, parent))
        .collect::<Option<Vec<String>>>()?;
    Some(Built {
        origin: Some(https?.to_owned()),
        segments,
    })
}

/// The records `call`'s required id arguments name (`input.repositoryId`), as the
/// session holds them: what the record of a create is placed under.
async fn parents(
    state: &mut StateAccess<'_>,
    session: &SessionKey,
    op: &Operation,
    call: &OperationCall,
) -> Vec<StoredResource> {
    fn required(
        rt: &MockRuntime,
        schema: &Value,
        body: &Map<String, Value>,
        depth: usize,
        out: &mut Vec<Reference>,
    ) {
        if depth > 2 {
            return;
        }
        let bundle = rt.bundle();
        for name in required_members(bundle, schema) {
            match body.get(&name) {
                Some(Value::Object(inner)) => {
                    if let Some(inner_schema) = property_schema(bundle, schema, &name) {
                        required(rt, &inner_schema, inner, depth + 1, out);
                    }
                }
                Some(value @ (Value::String(_) | Value::Number(_))) => {
                    references_in(&name, value, 0, Some(rt.index()), out);
                }
                _ => {}
            }
        }
    }
    let (Some(Value::Object(body)), Some(schema)) = (&call.body, op.input.body.as_ref()) else {
        return Vec::new();
    };
    let rt = state.rt;
    let mut references = Vec::new();
    required(rt, schema, body, 0, &mut references);
    let mut out = Vec::new();
    for (types, id) in references.into_iter().take(4) {
        for t in types {
            if let Some(held) = state.get(session, &t, &id).await {
                out.push(held);
                break;
            }
        }
    }
    out
}

/// The members `call`'s body sends: its top-level names and those one object down
/// (GraphQL's `input: {...}`). What the client sent of a record is its own, and stays.
pub(super) fn sent_members(call: &OperationCall) -> Vec<String> {
    let Some(Value::Object(body)) = &call.body else {
        return Vec::new();
    };
    let inner = body
        .values()
        .filter_map(Value::as_object)
        .flat_map(|o| o.keys());
    body.keys().chain(inner).cloned().collect()
}

/// Settles the URL members of `record`, a record of type `t` that `call` (of `op`) stores,
/// as the module says, but those named in `kept` (what the request sent or the
/// description sets).
pub(super) async fn settle(
    state: &mut StateAccess<'_>,
    session: &SessionKey,
    (op, call): (&Operation, &OperationCall),
    (t, kept): (&str, &[String]),
    record: &mut Value,
) {
    let rt = state.rt;
    let links = type_links(rt, t);
    let Value::Object(members) = &*record else {
        return;
    };
    let urls: Vec<String> = members
        .iter()
        .filter(|(name, value)| {
            value.is_string() && links.is_url_member(name) && !kept.contains(*name)
        })
        .map(|(name, _)| name.clone())
        .collect();
    if urls.is_empty() {
        return;
    }
    let (held, twin) = match links.read.is_empty() {
        true => (
            parents(state, session, op, call).await,
            rt.shared_types.twin(rt, t),
        ),
        false => (Vec::new(), None),
    };
    let mut known = known(
        rt,
        (t, &*links),
        record,
        read_params(&links.read, op, call),
        (&held, twin.as_deref()),
    );
    known.created = op.kind == mb_mcm::OperationKind::Command(mb_mcm::Effect::Create);
    let Value::Object(members) = record else {
        return;
    };
    for name in urls {
        let Some(Value::String(text)) = members.get(&name) else {
            continue;
        };
        if let Some(settled) = known.settle(&name, text) {
            members.insert(name, Value::String(settled));
        }
    }
}

/// What is known of `record`, a record of type `t` whose `links` are its type's, to
/// settle its links by: `params` the read's parameters' values, `held` the records its
/// call's id arguments name and `twin` its type's twin.
fn known<'a>(
    rt: &'a MockRuntime,
    (t, links): (&str, &'a TypeLinks),
    record: &Value,
    params: HashMap<String, String>,
    (held, twin): (&'a [StoredResource], Option<&'a Twin>),
) -> Known<'a> {
    let own = links
        .own
        .as_deref()
        .and_then(|m| mb_mcm::member_at(record, m))
        .and_then(id_string);
    let mut owns: Vec<String> = own.iter().cloned().collect();
    let index = rt.index();
    let identity = index.identity_fields(t).iter().map(String::as_str);
    for member in identity.chain(["number", "id"]) {
        if let Some(value) = mb_mcm::member_at(record, member).and_then(id_string)
            && !owns.contains(&value)
        {
            owns.push(value);
        }
    }
    let twin_owns: Vec<String> = twin
        .as_ref()
        .and_then(|t| t.own.as_deref())
        .and_then(|m| mb_mcm::member_at(record, m))
        .and_then(id_string)
        .into_iter()
        .chain(owns.iter().cloned())
        .collect();
    let mut accepted: Vec<String> = Vec::new();
    let parent_hosts = held
        .iter()
        .flat_map(|p| p.data.as_object())
        .flat_map(|data| {
            data.values()
                .filter_map(Value::as_str)
                .filter_map(Url::parse)
                .filter_map(|u| u.origin.map(host_of))
                .collect::<Vec<_>>()
        });
    let family = rt
        .hosts
        .iter()
        .filter_map(|h| h.strip_prefix("api."))
        .map(str::to_owned);
    for host in rt
        .hosts
        .iter()
        .cloned()
        .chain(family)
        .chain(links.hosts.iter().cloned())
        .chain(parent_hosts)
    {
        if !placeholder(&host) && !accepted.contains(&host) {
            accepted.push(host);
        }
    }
    // A parent holding no link at all has its own built first, for the record's own
    // link to go under.
    let host = rt
        .hosts
        .iter()
        .map(String::as_str)
        .find(|h| !placeholder(h));
    let holds_link = |p: &StoredResource| {
        OWN_LINKS.iter().any(|m| {
            p.data
                .get(*m)
                .and_then(Value::as_str)
                .and_then(Url::parse)
                .is_some_and(|u| !u.segments.is_empty())
        })
    };
    let built_parent = match held.iter().any(holds_link) {
        true => None,
        false => held.iter().find_map(|p| parent_place(rt, p, host)),
    };
    Known {
        links,
        params,
        own,
        owns,
        base: rt
            .base_paths
            .first()
            .map(|b| {
                b.split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        host,
        accepted,
        parents: held,
        collection: plural(t),
        twin,
        twin_owns,
        built_parent,
        created: false,
    }
}

/// How many objects of an answer [`settle_nested`] looks at, at most.
const MAX_NESTED: usize = 256;
/// How deep in an answer [`settle_nested`] looks.
const NESTED_DEPTH: usize = 12;

/// Whether `text` is a link a client can follow: an absolute URI (`https://host/…`,
/// `mailto:a@b.test`), a path (`/acme/roadmap`), a network-path, query or fragment
/// reference. `https//host/…`, `https:/host/…` and a drawn word are not.
fn followable(text: &str) -> bool {
    if text.is_empty() || text.contains(char::is_whitespace) {
        return false;
    }
    if text.starts_with(['/', '?', '#']) {
        return true;
    }
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    let named = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if !named || rest.is_empty() {
        return false;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "ws" | "wss" | "ftp" => {
            rest.strip_prefix("//").is_some_and(|authority| {
                !authority.is_empty() && !authority.starts_with(['/', '?', '#'])
            })
        }
        _ => true,
    }
}

/// `text` with its mistyped `http`/`https` scheme mended (`https//host/…`,
/// `https:/host/…`, `https:host/…` → `https://host/…`); `None` when it starts with no
/// such scheme followed by a host.
fn mended(text: &str) -> Option<String> {
    ["https", "http"].iter().find_map(|scheme| {
        let head = text.get(..scheme.len())?;
        if !head.eq_ignore_ascii_case(scheme) {
            return None;
        }
        let rest = &text[scheme.len()..];
        let after = rest
            .trim_start_matches([':', ';'])
            .trim_start_matches(['/', '\\']);
        if after.len() == rest.len() {
            return None;
        }
        let host = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
        let hostlike = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-.:".contains(c))
            && (host.contains('.') || host.split(':').next() == Some("localhost"));
        hostlike.then(|| format!("{scheme}://{after}"))
    })
}

/// `text`, a link, on the mock's first host `host` when its own is a placeholder.
fn off_placeholder(text: String, host: Option<&str>) -> String {
    let Some(host) = host else {
        return text;
    };
    let moved = Url::parse(&text).and_then(|url| {
        let origin = url.origin?;
        if !placeholder(&host_of(origin)) {
            return None;
        }
        let scheme = origin.split_once("://").map_or("https", |(s, _)| s);
        let segments: Vec<String> = url.segments.iter().map(|s| (*s).to_owned()).collect();
        Some(url.render(Some(&format!("{scheme}://{host}")), &segments, url.slash))
    });
    moved.unwrap_or(text)
}

/// Repairs the links of the records `body`, an answer `schema` describes, nests below
/// its top level (which [`settle`] settles): a URL member whose value is no link a
/// client can follow ([`followable`]: a drawn word, `https//host/…`) is rebuilt as
/// [`settle`] builds its record type's own link, when the record's type (its
/// `__typename`, else the schema's) and identity say where it is; else its scheme is
/// mended ([`mended`]) and a placeholder host takes the mock's. A link that can be
/// followed stays as it is, as does a value the request sent. At most [`MAX_NESTED`]
/// objects, [`NESTED_DEPTH`] levels down, are looked at.
pub(super) fn settle_nested(
    rt: &MockRuntime,
    schema: Option<&Value>,
    call: &OperationCall,
    body: &mut Value,
) {
    fn strings<'v>(value: &'v Value, out: &mut Vec<&'v str>) {
        if out.len() >= MAX_NESTED {
            return;
        }
        match value {
            Value::String(s) => out.push(s),
            Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
            Value::Object(members) => members.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }
    let mut sent = Vec::new();
    if let Some(body) = &call.body {
        strings(body, &mut sent);
    }
    let mut walk = Nested {
        rt,
        sent,
        budget: MAX_NESTED,
    };
    walk.value(schema, body, 0);
}

/// The walk of [`settle_nested`].
struct Nested<'a> {
    rt: &'a MockRuntime,
    /// The strings the request sent.
    sent: Vec<&'a str>,
    /// How many more objects it looks at.
    budget: usize,
}

impl Nested<'_> {
    fn value(&mut self, schema: Option<&Value>, value: &mut Value, depth: usize) {
        if depth > NESTED_DEPTH {
            return;
        }
        let rt = self.rt;
        let defs = &rt.bundle().defs;
        match value {
            Value::Array(items) => {
                let items_schema = schema.and_then(|s| resolved(defs, s).1.get("items"));
                for item in items {
                    if self.budget == 0 {
                        return;
                    }
                    self.value(items_schema, item, depth + 1);
                }
            }
            Value::Object(_) => {
                if self.budget == 0 {
                    return;
                }
                self.budget -= 1;
                let typename = value
                    .get("__typename")
                    .and_then(Value::as_str)
                    .filter(|t| defs.contains_key(*t))
                    .map(str::to_owned);
                let (named, schema) = match (&typename, schema) {
                    (Some(t), _) => (Some(t.as_str()), defs.get(t)),
                    (None, Some(s)) => {
                        let (named, s) = resolved(defs, s);
                        (named, Some(s))
                    }
                    (None, None) => (None, None),
                };
                let named = named.map(str::to_owned);
                let props = schema
                    .and_then(|s| s.get("properties"))
                    .and_then(Value::as_object);
                if depth > 0 {
                    self.repair(named.as_deref(), props, value);
                }
                let Value::Object(members) = value else {
                    return;
                };
                for (key, member) in members.iter_mut() {
                    if member.is_object() || member.is_array() {
                        self.value(props.and_then(|p| p.get(key)), member, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }

    /// The unfollowable links of `record`, of type `t` when known, whose members
    /// `props` declares, repaired.
    fn repair(&self, t: Option<&str>, props: Option<&Map<String, Value>>, record: &mut Value) {
        let rt = self.rt;
        let links = t.map(|t| type_links(rt, t));
        let Value::Object(members) = &*record else {
            return;
        };
        let broken: Vec<String> = members
            .iter()
            .filter(|(name, value)| {
                let Some(text) = value.as_str() else {
                    return false;
                };
                let link = links.as_ref().is_some_and(|l| l.is_url_member(name))
                    || url_named(name)
                    || props
                        .and_then(|p| p.get(*name))
                        .is_some_and(|m| pages::is_url(rt.bundle(), m));
                link && !text.is_empty() && !followable(text) && !self.sent.contains(&text)
            })
            .map(|(name, _)| name.clone())
            .collect();
        if broken.is_empty() {
            return;
        }
        let host = rt
            .hosts
            .iter()
            .map(String::as_str)
            .find(|h| !placeholder(h));
        let twin = match (t, links.as_ref()) {
            (Some(t), Some(l)) if l.read.is_empty() => rt.shared_types.twin(rt, t),
            _ => None,
        };
        let known = t
            .zip(links.as_deref())
            .map(|(t, l)| known(rt, (t, l), record, HashMap::new(), (&[], twin.as_deref())));
        let mut repaired: Vec<(String, String)> = Vec::new();
        for name in broken {
            let Some(text) = members.get(&name).and_then(Value::as_str) else {
                continue;
            };
            let mended = mended(text);
            let candidate = mended.as_deref().unwrap_or(text);
            let settled = known
                .as_ref()
                .and_then(|k| k.settle(&name, candidate))
                .filter(|s| followable(s))
                .or_else(|| mended.map(|m| off_placeholder(m, host)))
                .filter(|s| followable(s));
            if let Some(settled) = settled {
                repaired.push((name, settled));
            }
        }
        if let Value::Object(members) = record {
            for (name, settled) in repaired {
                members.insert(name, Value::String(settled));
            }
        }
    }
}

/// `schema` past its `$ref`s and an `anyOf`/`oneOf` of one type and `null`, and the
/// name of the last definition it went through. A union or an interface (a `oneOf` of
/// types) is left as it is: its record's `__typename` names its type.
fn resolved<'a>(defs: &'a Map<String, Value>, schema: &'a Value) -> (Option<&'a str>, &'a Value) {
    let mut schema = schema;
    let mut named = None;
    for _ in 0..6 {
        if let Some((name, def)) = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/$defs/"))
            .and_then(|n| defs.get_key_value(n))
        {
            named = Some(name.as_str());
            schema = def;
            continue;
        }
        let branches: Vec<&Value> = ["anyOf", "oneOf"]
            .iter()
            .filter_map(|k| schema.get(*k).and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        match branches.as_slice() {
            [one] => schema = one,
            _ => break,
        }
    }
    (named, schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_shown_by_a_pattern_alone_is_drawn_from_it() {
        let drawn = |p: &str| pattern_example(p);
        assert_eq!(
            drawn(
                r"^https://github\.com/[a-z][a-z0-9-]{2,15}/[a-z][a-z0-9-]{2,20}/pull/[0-9]{1,4}$"
            )
            .as_deref(),
            Some("https://github.com/aaa/aaa/pull/1")
        );
        assert_eq!(
            drawn(r"^https://api\.tracker\.test/projects/\w+/\d+$").as_deref(),
            Some("https://api.tracker.test/projects/a/1")
        );
        // An unescaped dot is drawn as a dot, a class escape as what it stands for, a
        // repeated escape as often as it is asked.
        assert_eq!(
            drawn(r"^https://github.com/[\w-]+/r[0-9a-f]{3}/pull/[\d]{1,4}/\d{3}$").as_deref(),
            Some("https://github.com/a/r111/pull/1/111")
        );
        assert_eq!(
            drawn(r"^https://.+\.x\.test/a/.{2}$").as_deref(),
            Some("https://a.x.test/a/aa")
        );
        // Unanchored, open-shaped or no URL: nothing is drawn.
        for open in [
            r"https://github\.com/[a-z]+$",
            r"^https://github\.com/[a-z]+",
            r"^https://(github|gitlab)\.com/[a-z]+$",
            r"^https://github\.com/[a-z]+/?$",
            r"^git@github\.com:[a-z]+\.git$",
            r"^https://github\.com/[^/]+$",
            r"^https://github\.com/[a-z]+/{0,1}$",
            r"^https://github\.com/[\s]+$",
        ] {
            assert_eq!(drawn(open), None, "{open}");
        }
    }

    fn template(path: &str) -> Vec<String> {
        path.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn links_a_client_cannot_follow_are_told_and_their_scheme_mended() {
        for good in [
            "https://tracker.test/acme/roadmap/tickets/1",
            "/acme/roadmap",
            "//tracker.test/x",
            "#top",
            "mailto:a@b.test",
            "urn:isbn:0451450523",
        ] {
            assert!(followable(good), "{good}");
        }
        for bad in [
            "https//tracker.test/acme/issues/412#issuecomment-3521",
            "https:/tracker.test/x",
            "https://",
            "harbor",
            "acme/roadmap",
            "",
            "https://tracker.test/a b",
        ] {
            assert!(!followable(bad), "{bad}");
        }
        assert_eq!(
            mended("https//tracker.test/acme/issues/412#issuecomment-3521").as_deref(),
            Some("https://tracker.test/acme/issues/412#issuecomment-3521")
        );
        assert_eq!(
            mended("http:/localhost:8080/x").as_deref(),
            Some("http://localhost:8080/x")
        );
        assert_eq!(
            mended("HTTPS:tracker.test").as_deref(),
            Some("https://tracker.test")
        );
        for unmendable in ["harbor", "httpsharbor", "https//harbor/x", "https://"] {
            assert_eq!(mended(unmendable), None, "{unmendable}");
        }
        assert_eq!(
            off_placeholder("https://example.com/a/1?x#y".into(), Some("tracker.test")),
            "https://tracker.test/a/1?x#y"
        );
        assert_eq!(
            off_placeholder("https://real.test/a".into(), Some("tracker.test")),
            "https://real.test/a"
        );
    }

    #[test]
    fn collections_are_named_in_the_plural() {
        for (word, collection) in [
            ("ticket", "tickets"),
            ("Issue", "issues"),
            ("entry", "entries"),
            ("key", "keys"),
            ("box", "boxes"),
            ("branch", "branches"),
        ] {
            assert_eq!(plural(word), collection, "{word}");
        }
    }

    #[test]
    fn placeholders_are_the_reserved_example_hosts() {
        for host in [
            "example.com",
            "api.example.org",
            "example.invalid",
            "x.example",
        ] {
            assert!(placeholder(host), "{host}");
        }
        for host in [
            "tracker.test",
            "notexample.com",
            "example.co",
            "examples.com",
        ] {
            assert!(!placeholder(host), "{host}");
        }
    }

    #[test]
    fn urls_parse_and_render_unchanged() {
        for text in [
            "https://api.tracker.test/v1/projects/a/tickets/7",
            "https://tracker.test/a/tickets/7#comment-3",
            "https://tracker.test/a/tickets/?q=1",
            "https://tracker.test/",
            "https://tracker.test",
            "/a/tickets/7",
        ] {
            let url = Url::parse(text).unwrap();
            let segments: Vec<String> = url.segments.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(url.render(url.origin, &segments, url.slash), text);
        }
        for text in ["", "tickets/7", "//host/x", "https://", "has space"] {
            assert!(Url::parse(text).is_none(), "{text}");
        }
        assert_eq!(
            host_of("https://u@API.Tracker.test:8443"),
            "api.tracker.test"
        );
    }

    #[test]
    fn a_value_aligns_with_the_read_path_it_shows() {
        let read = template("/repos/{owner}/{repo}/pulls/{number}");
        // The whole read path.
        assert_eq!(
            align(&["repos", "a", "r", "pulls", "5"], &read),
            Some((0, 0, 5))
        );
        // A link leaving the leading literal out, naming the collection in the singular.
        assert_eq!(align(&["a", "r", "pull", "5"], &read), Some((0, 1, 4)));
        // Only the collection and the number.
        assert_eq!(align(&["pulls", "5"], &read), Some((0, 3, 2)));
        // The parent's link.
        assert_eq!(align(&["repos", "a", "r"], &read), Some((0, 0, 3)));
        // Nothing of it.
        assert_eq!(align(&["u", "1"], &read), None);
    }

    /// What a call under `/repos/a/r/…` knows of record 7 of a type read at
    /// `/repos/{owner}/{repo}/pulls/{number}`, under host `api.tracker.test`, with an
    /// `html_url` example under `tracker.test`.
    fn known_of(links: &TypeLinks) -> Known<'_> {
        Known {
            links,
            params: HashMap::from([
                ("owner".to_owned(), "a".to_owned()),
                ("repo".to_owned(), "r".to_owned()),
            ]),
            own: Some("7".to_owned()),
            owns: vec!["7".to_owned()],
            base: Vec::new(),
            host: Some("api.tracker.test"),
            accepted: vec!["api.tracker.test".to_owned(), "tracker.test".to_owned()],
            parents: &[],
            collection: "pulls".to_owned(),
            twin: None,
            twin_owns: Vec::new(),
            built_parent: None,
            created: false,
        }
    }

    /// A created record of a type with no read by path keeps a link that sits under its
    /// parent's place (a comment's `…/issues/42#issuecomment-1`) and one with no parent
    /// known, and has one placed elsewhere (owner and name swapped) built under it.
    #[test]
    fn a_created_record_s_link_is_built_under_its_parent_only_when_elsewhere() {
        let links = TypeLinks::default();
        let parent = |segments: &[&str]| Built {
            origin: Some("https://api.tracker.test".to_owned()),
            segments: segments.iter().map(|s| (*s).to_owned()).collect(),
        };
        let known = |owns: &[&str], collection: &str, built_parent: Option<Built>| Known {
            links: &links,
            params: HashMap::new(),
            own: None,
            owns: owns.iter().map(|s| (*s).to_owned()).collect(),
            base: Vec::new(),
            host: Some("api.tracker.test"),
            accepted: vec!["api.tracker.test".to_owned()],
            parents: &[],
            collection: collection.to_owned(),
            twin: None,
            twin_owns: Vec::new(),
            built_parent,
            created: true,
        };
        let swapped = known(&["7"], "tickets", Some(parent(&["acme", "roadmap"])));
        assert_eq!(
            swapped
                .settle("url", "https://api.tracker.test/roadmap/acme/tickets/7")
                .as_deref(),
            Some("https://api.tracker.test/acme/roadmap/tickets/7")
        );
        let comment = known(
            &["IC_1"],
            "issuecomments",
            Some(parent(&["acme", "roadmap", "issues", "42"])),
        );
        assert_eq!(
            comment.settle(
                "url",
                "https://api.tracker.test/acme/roadmap/issues/42#issuecomment-1"
            ),
            None
        );
        let orphan = known(&["P_1"], "projects", None);
        assert_eq!(
            orphan.settle("url", "https://api.tracker.test/acme/roadmap"),
            None
        );
    }

    fn pulls() -> TypeLinks {
        let mut links = TypeLinks {
            read: template("/repos/{owner}/{repo}/pulls/{number}"),
            leading: 1,
            own: Some("number".to_owned()),
            ..TypeLinks::default()
        };
        let example = links
            .example("https://tracker.test/octo/demo/pull/1", &Api::default())
            .unwrap();
        links.examples.insert("html_url".to_owned(), example);
        links
    }

    #[test]
    fn values_along_a_read_path_take_the_call_s_place() {
        let links = pulls();
        let known = known_of(&links);
        let settle = |name: &str, text: &str| known.settle(name, text);
        // The own link, from a collection on, under a placeholder host.
        assert_eq!(
            settle("url", "https://example.invalid/pulls/142").as_deref(),
            Some("https://api.tracker.test/repos/a/r/pulls/7")
        );
        // Another link of the whole path takes the call's parameters and keeps the
        // record it names; a placeholder host moves.
        assert_eq!(
            settle("diff_url", "https://example.com/x/y/pull/9.diff").as_deref(),
            Some("https://api.tracker.test/a/r/pull/9.diff")
        );
        // The page link as the example lays it out, a suffix of its last segment kept.
        assert_eq!(
            settle("html_url", "https://github.invalid/x/y/pull/9.diff").as_deref(),
            Some("https://tracker.test/a/r/pull/7.diff")
        );
        // A word the faker drew for the own link is built.
        assert_eq!(
            settle("html_url", "sable").as_deref(),
            Some("https://tracker.test/a/r/pull/7")
        );
        // Another link of the whole path keeps the record it names, and its real host.
        assert_eq!(
            settle("duplicate_of_url", "https://mirror.test/repos/x/y/pulls/3").as_deref(),
            Some("https://mirror.test/repos/a/r/pulls/3")
        );
        // One going on past it is the record's.
        assert_eq!(
            settle(
                "comments_url",
                "https://api.tracker.test/repos/x/y/pulls/3/comments"
            )
            .as_deref(),
            Some("https://api.tracker.test/repos/a/r/pulls/7/comments")
        );
        // A link to what holds the record: only the parameters it shows.
        assert_eq!(
            settle("repository_url", "https://api.tracker.test/repos/x/y").as_deref(),
            Some("https://api.tracker.test/repos/a/r")
        );
        // A link to anything else keeps its real host, a placeholder moves.
        assert_eq!(settle("avatar_url", "https://cdn.test/u/1"), None);
        assert_eq!(
            settle("avatar_url", "https://example.com/u/1").as_deref(),
            Some("https://api.tracker.test/u/1")
        );
        // Already right.
        assert_eq!(
            settle("url", "https://api.tracker.test/repos/a/r/pulls/7"),
            None
        );
    }

    #[test]
    fn with_no_host_known_hosts_stay() {
        let links = TypeLinks {
            read: template("/repos/{owner}/{repo}/pulls/{number}"),
            leading: 1,
            own: Some("number".to_owned()),
            ..TypeLinks::default()
        };
        let known = Known {
            host: None,
            accepted: Vec::new(),
            ..known_of(&links)
        };
        assert_eq!(
            known
                .settle("url", "https://example.invalid/pulls/142")
                .as_deref(),
            Some("https://example.invalid/repos/a/r/pulls/7")
        );
        assert_eq!(known.settle("avatar_url", "https://example.com/u/1"), None);
        // No URL and no host to build one under.
        assert_eq!(known.settle("url", "sable"), None);
    }

    #[test]
    fn values_with_no_read_path_go_under_their_parent() {
        let links = TypeLinks::default();
        let parents = [StoredResource {
            resource_type: "issue".into(),
            id: "I_1".into(),
            data: serde_json::json!({"url": "https://tracker.test/acme/roadmap/issues/7"}),
        }];
        let known = Known {
            params: HashMap::new(),
            own: None,
            owns: vec!["C_1".to_owned(), "42".to_owned()],
            parents: &parents,
            collection: "comments".to_owned(),
            ..known_of(&links)
        };
        // A comment's link pointing at its issue's place is the issue's URL.
        assert_eq!(
            known
                .settle("url", "https://example.com/nectar/issues/9#comment-42")
                .as_deref(),
            Some("https://tracker.test/acme/roadmap/issues/7#comment-42")
        );
        // Its own place goes under the parent's.
        assert_eq!(
            known
                .settle("url", "https://example.invalid/comments/42")
                .as_deref(),
            Some("https://tracker.test/acme/roadmap/issues/7/comments/42")
        );
        // A member the parent holds no URL in only has its placeholder host replaced.
        assert_eq!(
            known
                .settle("href", "https://example.invalid/comments/42")
                .as_deref(),
            Some("https://api.tracker.test/comments/42")
        );
        // A drawn word, or a drawn link on a placeholder host showing no identity, is
        // its own place under the parent's, by its numeric identity.
        let own = "https://tracker.test/acme/roadmap/issues/7/comments/42";
        assert_eq!(known.settle("url", "sable").as_deref(), Some(own));
        assert_eq!(
            known.settle("url", "https://example.com/harbor").as_deref(),
            Some(own)
        );
        assert_eq!(known.settle("url", "/harbor/cedar").as_deref(), Some(own));
        // A real host's link is left as it is, as is a word in a link to anything else.
        assert_eq!(known.settle("url", "https://elsewhere.test/harbor"), None);
        assert_eq!(known.settle("comments_url", "sable"), None);
        // A path-like member takes the same path, with no scheme and host.
        assert_eq!(
            known.settle("resourcePath", "/sable/sable").as_deref(),
            Some("/acme/roadmap/issues/7/comments/42")
        );
        // A relative own link placed under the parent is made absolute.
        assert_eq!(known.settle("url", "/x/comments/42").as_deref(), Some(own));
        // With no parent link, the mock's host, the collection and the identity.
        let orphan = Known {
            parents: &[],
            ..known_of(&links)
        };
        assert_eq!(
            orphan.settle("url", "sable").as_deref(),
            Some("https://api.tracker.test/pulls/7")
        );
        assert_eq!(
            orphan.settle("url", "/harbor/nectar").as_deref(),
            Some("https://api.tracker.test/pulls/7")
        );
        assert_eq!(
            orphan.settle("resourcePath", "/sable/sable").as_deref(),
            Some("/pulls/7")
        );
        // A parent whose link was built (it held none) is what the link goes under.
        let built = Known {
            parents: &[],
            built_parent: Some(Built {
                origin: Some("https://tracker.test".to_owned()),
                segments: vec!["acme".to_owned(), "roadmap".to_owned()],
            }),
            ..known_of(&links)
        };
        assert_eq!(
            built.settle("url", "/harbor/nectar").as_deref(),
            Some("https://tracker.test/acme/roadmap/pulls/7")
        );
        assert_eq!(built.settle("resourcePath", "/acme/roadmap/pulls/7"), None);
        // With no host known and no parent link, a drawn word stays.
        let unknown = Known {
            host: None,
            ..orphan
        };
        assert_eq!(unknown.settle("url", "sable"), None);
        // A parent on a placeholder host gives the mock's host.
        let drawn = [StoredResource {
            resource_type: "issue".into(),
            id: "I_1".into(),
            data: serde_json::json!({"url": "https://example.com/acme/roadmap/issues/7"}),
        }];
        let placed = Known {
            parents: &drawn,
            ..known
        };
        assert_eq!(
            placed.settle("url", "sable").as_deref(),
            Some("https://api.tracker.test/acme/roadmap/issues/7/comments/42")
        );
    }

    /// An example on the mock's own API host reaching the record by another route (a
    /// word in the read's first parameter, its leading literal left out) is no example;
    /// one starting at a later literal of the read, or on another host, is.
    #[test]
    fn an_api_example_reaching_the_record_by_another_route_is_passed_over() {
        let hosts = vec!["api.tracker.test".to_owned()];
        let api = Api {
            hosts: &hosts,
            base: Vec::new(),
        };
        let mut links = TypeLinks {
            read: template("/repos/{owner}/{repo}/issues/{issue_number}"),
            leading: 1,
            ..TypeLinks::default()
        };
        assert!(
            links
                .example("https://api.tracker.test/repositories/42/issues/1", &api)
                .is_none()
        );
        let page = links
            .example("https://tracker.test/octo/demo/issues/1", &api)
            .unwrap();
        assert_eq!(page.start, Some(1));
        let whole = links
            .example("https://api.tracker.test/repos/octo/demo/issues/1", &api)
            .unwrap();
        assert_eq!(whole.start, Some(0));
        let mut nested = TypeLinks {
            read: template("/orgs/{org}/teams/{team_slug}/repos/{owner}/{repo}"),
            leading: 1,
            ..TypeLinks::default()
        };
        let shorter = nested
            .example("https://api.tracker.test/repos/octo/demo", &api)
            .unwrap();
        assert_eq!(shorter.start, Some(4));
    }

    /// A twin read at `/repos/{owner}/{repo}/pulls/{pull_number}`: its API link the
    /// read path, its page link (and a diff link, which is not the record's own place)
    /// under another host, the collection in the singular.
    fn pulls_twin() -> Twin {
        let mut links = TypeLinks {
            read: template("/repos/{owner}/{repo}/pulls/{pull_number}"),
            leading: 1,
            own: Some("number".to_owned()),
            members: vec!["url".to_owned()],
            ..TypeLinks::default()
        };
        for (name, text) in [
            ("diff_url", "https://pages.test/octo/demo/pull/1347.diff"),
            ("html_url", "https://pages.test/octo/demo/pull/1347"),
        ] {
            let example = links.example(text, &Api::default()).unwrap();
            links.examples.insert(name.to_owned(), example);
        }
        Twin::of(&links, Some("api.pages.test"), Vec::new()).unwrap()
    }

    #[test]
    fn a_type_with_a_twin_lays_its_own_link_out_as_the_twin_does() {
        let links = TypeLinks::default();
        let twin = pulls_twin();
        let parents = [StoredResource {
            resource_type: "repository".into(),
            id: "R_1".into(),
            data: serde_json::json!({"url": "https://pages.test/fernwood-labs/trellis",
                "name": "trellis", "owner": {"login": "fernwood-labs"}}),
        }];
        let known = Known {
            params: HashMap::new(),
            own: None,
            owns: vec!["PR_1".to_owned(), "128".to_owned()],
            parents: &parents,
            collection: "pullrequests".to_owned(),
            twin: Some(&twin),
            twin_owns: vec!["128".to_owned(), "PR_1".to_owned()],
            ..known_of(&links)
        };
        // The parent's link is on the page host: the twin's page link, its number last.
        let page = "https://pages.test/fernwood-labs/trellis/pull/128";
        for drawn in ["sable", "https://example.com/harbor", "/pullrequests/128"] {
            assert_eq!(known.settle("url", drawn).as_deref(), Some(page), "{drawn}");
        }
        assert_eq!(known.settle("url", page), None);
        // The number is the link's last segment, as a client reading it back takes it.
        let settled = known.settle("url", "sable").unwrap();
        assert_eq!(settled.rsplit('/').next(), Some("128"));
        // A type declaring a page link of its own (`htmlUrl`), under a parent on the API
        // host: its `url` is the twin's read path, its parameters from the parent's URL.
        let paged = TypeLinks {
            html_member: true,
            ..TypeLinks::default()
        };
        let api = [StoredResource {
            data: serde_json::json!({"url": "https://api.pages.test/repos/fernwood-labs/trellis"}),
            ..parents[0].clone()
        }];
        let on_api = Known {
            parents: &api,
            params: HashMap::new(),
            own: None,
            owns: vec!["128".to_owned()],
            twin: Some(&twin),
            twin_owns: vec!["128".to_owned()],
            ..known_of(&paged)
        };
        let api_link = "https://api.pages.test/repos/fernwood-labs/trellis/pulls/128";
        assert_eq!(on_api.settle("url", "sable").as_deref(), Some(api_link));
        // With no page link of its own, its `url` is the twin's page link whatever host
        // the parent's URL is on, its parameters from the parent's members.
        let api_named = [StoredResource {
            data: serde_json::json!({"url": "https://api.pages.test/repos/fernwood-labs/trellis",
                "name": "trellis", "owner": {"login": "fernwood-labs"}}),
            ..parents[0].clone()
        }];
        let unpaged = Known {
            links: &links,
            parents: &api_named,
            ..on_api
        };
        assert_eq!(unpaged.settle("url", "sable").as_deref(), Some(page));
        // As it is when its description says it holds the HTML page's URL.
        let described = TypeLinks {
            html_member: true,
            html_described: vec!["url".to_owned()],
            ..TypeLinks::default()
        };
        let by_description = Known {
            links: &described,
            ..unpaged
        };
        assert_eq!(by_description.settle("url", "sable").as_deref(), Some(page));
        // A link on a host the mock does not know stays.
        assert_eq!(known.settle("url", "https://elsewhere.test/harbor"), None);
        // With no parent link, the twin's link of the same name, its parameters from
        // the parent's members.
        let bare = [StoredResource {
            data: serde_json::json!({"name": "trellis", "owner": {"login": "fernwood-labs"}}),
            ..parents[0].clone()
        }];
        let by_name = Known {
            parents: &bare,
            links: &paged,
            ..known
        };
        assert_eq!(by_name.settle("url", "sable").as_deref(), Some(api_link));
        assert_eq!(
            by_name.settle("htmlUrl", "sable").as_deref(),
            Some("https://pages.test/fernwood-labs/trellis/pull/128")
        );
        // No twin link fits a link to anything else.
        assert_eq!(by_name.settle("avatarUrl", "sable"), None);
        // A parameter naming the parent's identity, not its name, takes no `name`.
        let project = StoredResource {
            resource_type: "project".into(),
            id: "P_1".into(),
            data: serde_json::json!({"name": "roadmap"}),
        };
        assert_eq!(param_of("project", &project).as_deref(), Some("roadmap"));
        assert_eq!(param_of("proj", &project).as_deref(), Some("roadmap"));
        assert_eq!(param_of("project_id", &project), None);
        assert_eq!(
            param_of("owner", &bare[0]).as_deref(),
            Some("fernwood-labs")
        );
    }

    /// A parent holding no link has it built as its own would be: by its twin, its
    /// read path or its lookup, from its members, a last parameter it names before its
    /// identity.
    #[test]
    fn a_parent_s_link_is_built_from_its_members() {
        let parent = StoredResource {
            resource_type: "project".into(),
            id: "P_1".into(),
            data: serde_json::json!({"id": "P_1", "number": 5, "name": "roadmap",
                "owner": {"login": "acme"}}),
        };
        let built =
            |b: Option<Built>| b.map(|b| BLANK.render(b.origin.as_deref(), &b.segments, false));
        let host = Some("https://tracker.test");
        // A twin: its `url` (the read path on the API host) before its page link.
        let mut links = TypeLinks {
            read: template("/projects/{owner}/{project}"),
            leading: 1,
            own: Some("id".to_owned()),
            members: vec!["url".to_owned()],
            ..TypeLinks::default()
        };
        let example = links
            .example("https://pages.test/octo/demo", &Api::default())
            .unwrap();
        links.examples.insert("html_url".to_owned(), example);
        let twin = Twin::of(&links, Some("api.pages.test"), Vec::new()).unwrap();
        assert_eq!(
            built(place_by_twin(&twin, &parent, &[], None)).as_deref(),
            Some("https://api.pages.test/projects/acme/roadmap")
        );
        // Its read path, under the base path, on the mock's host; a last parameter
        // naming its identity takes it.
        assert_eq!(
            built(place_by_read(&links, "/v1", &parent, &[], host)).as_deref(),
            Some("https://tracker.test/v1/projects/acme/roadmap")
        );
        let numbered = TypeLinks {
            read: template("/projects/{number}"),
            own: Some("number".to_owned()),
            ..TypeLinks::default()
        };
        assert_eq!(
            built(place_by_read(&numbered, "", &parent, &[], host)).as_deref(),
            Some("https://tracker.test/projects/5")
        );
        assert_eq!(
            built(place_by_read(&numbered, "", &parent, &[], None)),
            None
        );
        // Its lookup's arguments on the mock's host.
        let looked_up = TypeLinks {
            lookup: vec!["owner".to_owned(), "name".to_owned()],
            ..TypeLinks::default()
        };
        assert_eq!(
            built(place_by_lookup(&looked_up, &parent, host)).as_deref(),
            Some("https://tracker.test/acme/roadmap")
        );
        assert_eq!(built(place_by_lookup(&looked_up, &parent, None)), None);
        let unnamed = TypeLinks {
            lookup: vec!["owner".to_owned(), "slug".to_owned()],
            ..TypeLinks::default()
        };
        assert_eq!(built(place_by_lookup(&unnamed, &parent, host)), None);
        // A lookup by id is none.
        for arg in ["id", "ID", "projectId", "projectID", "project_id"] {
            assert!(names_an_id(arg), "{arg}");
        }
        for arg in ["owner", "name", "paid", "_id"] {
            assert!(!names_an_id(arg), "{arg}");
        }
    }

    #[test]
    fn url_names() {
        for name in [
            "url",
            "html_url",
            "htmlUrl",
            "href",
            "resourcePath",
            "comments_url",
        ] {
            assert!(url_named(name), "{name}");
        }
        for name in ["_url", "Url", "curl", "urls", "title"] {
            assert!(!url_named(name), "{name}");
        }
    }
}
