//! Claude tool input schemas on the translated routes (util/claude_schema.go).
//!
//! Claude takes a tool's `input_schema` only as an object schema without a root `anyOf`,
//! `oneOf` or `allOf`, and clients and MCP servers declare discriminated unions there. The
//! Chat Completions and Responses translators therefore fold the root branches into one
//! object schema, which goes out with its keys sorted and values compacted, as Go
//! re-marshals it.
//!
//! An `allOf`, like an `anyOf` or `oneOf` with one alternative, is a conjunction: its
//! object branches' properties and `required` names join the root, and a property the
//! root or an earlier branch already declares keeps that schema. Any other `anyOf` or
//! `oneOf` is a disjunction (#260): every property an object branch declares joins the
//! root as optional, and a property several branches declare takes one schema that each
//! of those branches' schemas satisfies ([`Shared`]), so a value any declaring branch
//! allows for it stays allowed. A branch that does not declare a property may allow
//! values the declaration refuses; the declaration is kept, as in Go, since it is the
//! only description of the property Claude gets. A root property that every object branch (a `true` branch included) also
//! declares is the conjunction of both: it takes the branches' `type` when it has none,
//! and keeps only the discrete values (`const`, `enum`) the branches also allow
//! ([`conjoin`]).
//!
//! The fold cannot keep which branch the arguments take or the branches' `required`
//! names, so a folded `anyOf` or `oneOf` of several alternatives accepts arguments the
//! caller's schema rejects, as does an `allOf` whose branches hold more than agreeing
//! declarations or add members the root's `additionalProperties` judged.
//! So does a fold that leaves a reference pointing into the removed keyword
//! (`#/allOf/0/properties/b`): that reference no longer resolves. A root `type` that
//! allows no object becomes `object` here, which accepts what it refused.
//! [`ToolSchema::widened`] names each loss, and [`ToolSchema::strict_refusal`] is the
//! 400 a translator returns for a tool whose caller set `strict: true`, rather than send
//! Claude a wider schema to enforce. Chat Completions and Responses document a strict
//! tool's arguments as always matching its schema, and refuse a root `anyOf` or an
//! `allOf` under `strict: true` themselves; without `strict` (Chat) or with
//! `strict: false`, the call is best effort, and Responses falls back to that for a
//! schema strict mode cannot take when `strict` is omitted. Such tools get the fold.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::protocol::json::{self as gj, Kind, Res, WALK_DEPTH_LIMIT};
use crate::protocol::schema::{SCHEMA_MAP_KEYWORDS, SCHEMA_VALUE_KEYWORDS};
use crate::translation::Error;
use crate::translation::claude_property_keys::{UriCache, percent_decode, remove_dot_segments, uri_parts};

const EMPTY_SCHEMA: &[u8] = br#"{"type":"object","properties":{}}"#;

/// The keys an `allOf` branch may hold for its fold into the root to keep its meaning.
const FOLDED_EXACTLY: [&str; 6] = ["type", "properties", "required", "title", "description", "$comment"];

/// Annotations a merged property keeps from the first branch that has them.
const ANNOTATIONS: [&str; 2] = ["title", "description"];

/// Keywords whose meaning depends on others beside them: each is kept only while those
/// keep their schema too. Without `properties`, `additionalProperties: false` would
/// refuse every member a branch declared.
/// `contains` alone requires one match, so without its `minContains` it could refuse
/// what a branch's `minContains: 0` allowed.
const DEPENDENT: [(&str, &[&str]); 4] = [
    ("additionalProperties", &["properties", "patternProperties"]),
    ("items", &["prefixItems"]),
    ("additionalItems", &["items"]),
    ("contains", &["minContains"]),
];

/// Keywords that refer to a schema elsewhere.
const REFERENCES: [&str; 3] = ["$ref", "$dynamicRef", "$recursiveRef"];

/// Keywords that see what every other applicator beside them evaluates.
const UNEVALUATED: [&str; 2] = ["unevaluatedProperties", "unevaluatedItems"];

/// A Claude tool input schema.
pub(crate) struct ToolSchema {
    pub(crate) schema: Vec<u8>,
    /// Why `schema` accepts arguments the caller's schema rejects; `None` when the fold
    /// kept its meaning.
    pub(crate) widened: Option<Widened>,
}

/// What makes a folded schema accept more than the caller's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Widened {
    /// The fold of this root keyword (`anyOf`, `oneOf`, `allOf`) cannot keep what its
    /// branches required.
    Branches(&'static str),
    /// A reference may point into this removed root keyword, and would not resolve.
    Reference(&'static str),
    /// The root `type` (or a `false` schema) allows no object, and the fold sends
    /// `type: object`.
    RootType,
}

impl ToolSchema {
    /// The refusal of a tool the caller declared with `strict: true`, named `tool` as
    /// the caller sent it, when the fold widened its schema.
    pub(crate) fn strict_refusal(&self, tool: &[u8]) -> Option<Error> {
        let tool = String::from_utf8_lossy(tool);
        let message = match self.widened? {
            Widened::Branches(keyword) => format!(
                "tool `{tool}` is strict, but Claude cannot take its root `{keyword}`: an input schema there must be one object, and folding the branches into one would accept arguments the schema rejects; send it without `strict: true` or as one object schema"
            ),
            Widened::Reference(keyword) => format!(
                "tool `{tool}` is strict, but Claude cannot take its root `{keyword}`: an input schema there must be one object, and a reference into `{keyword}` would not resolve once its branches are folded; send it without `strict: true` or without references into `{keyword}`"
            ),
            Widened::RootType => format!(
                "tool `{tool}` is strict, but its schema allows no object: Claude takes tool arguments only as an object schema; send it without `strict: true` or as an object schema"
            ),
        };
        Some(Error(message))
    }
}

/// [`tool_input_schema`]'s schema.
pub(crate) fn normalize_tool_input_schema(schema: Option<&[u8]>) -> Vec<u8> {
    tool_input_schema(schema).schema
}

/// util.NormalizeClaudeToolInputSchema: always an object schema, with root union
/// branches folded into the root (module docs).
pub(crate) fn tool_input_schema(schema: Option<&[u8]>) -> ToolSchema {
    let schema = schema.filter(|s| !s.is_empty());
    let Some(mut root) = schema.and_then(raw_object) else {
        // `false` refuses every argument; anything else here is no schema (`null` and
        // a missing `parameters` mean no parameters).
        let refuses_all = schema.is_some_and(|s| gj::valid(s) && gj::parse(s).kind == Kind::False);
        return ToolSchema {
            schema: EMPTY_SCHEMA.to_vec(),
            widened: refuses_all.then_some(Widened::RootType),
        };
    };
    let mut widened = (!schema_can_be_object(&root)).then_some(Widened::RootType);
    let mut properties = object(root.get("properties"));
    let mut removed = vec![];
    for union in ["anyOf", "oneOf", "allOf"] {
        let Some(raw) = root.remove(union) else {
            continue;
        };
        removed.push(union);
        let exact = match branches(&raw) {
            None => false,
            // One alternative is a conjunction with the root, as `allOf` is.
            Some(branches) if union == "allOf" || branches.len() == 1 => {
                fold_all_of(&mut root, &mut properties, branches)
            }
            Some(branches) => {
                let exact = branches.is_empty();
                fold_union(&mut properties, branches);
                exact
            }
        };
        if !exact {
            widened.get_or_insert(Widened::Branches(union));
        }
    }
    if widened.is_none()
        && !removed.is_empty()
        && let Some(keyword) = reference_into(
            schema.unwrap_or_default(),
            &removed,
            root.get("$id")
                .and_then(|id| gj::go_unquote(id))
                .as_deref()
                .map(str::as_bytes),
        )
    {
        widened = Some(Widened::Reference(keyword));
    }
    root.insert("type".into(), br#""object""#.to_vec());
    root.insert("properties".into(), marshal_raw_map(&properties));
    ToolSchema {
        schema: marshal_raw_map(&root),
        widened,
    }
}

/// The branches of a union keyword: none for `null`, `None` for anything but an array.
fn branches(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    if gj::valid(raw) && gj::parse(raw).kind == Kind::Null {
        return Some(vec![]);
    }
    array(raw)
}

/// The items of a JSON array; `None` for anything else.
fn array(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    if !gj::valid(raw) {
        return None;
    }
    let value = gj::parse(raw);
    value
        .is_array()
        .then(|| value.array().iter().map(|b| b.raw.to_vec()).collect())
}

/// Folds `allOf` branches into the root; whether the result means what they did.
fn fold_all_of(
    root: &mut BTreeMap<String, Vec<u8>>,
    properties: &mut BTreeMap<String, Vec<u8>>,
    branches: Vec<Vec<u8>>,
) -> bool {
    // The root's `additionalProperties` also judges members a branch declares; in the
    // root's `properties` they escape it.
    let closed = root
        .get("additionalProperties")
        .is_some_and(|a| gj::parse(a).kind != Kind::True);
    let mut compared: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    let mut required = Required::of(root);
    let mut exact = true;
    for raw in branches {
        let Some(branch) = raw_object(&raw) else {
            exact &= gj::parse(&raw).kind == Kind::True;
            continue;
        };
        if !schema_can_be_object(&branch) {
            exact = false;
            continue;
        }
        exact &= branch.keys().all(|k| FOLDED_EXACTLY.contains(&k.as_str()))
            && branch.get("properties").is_none_or(|p| raw_object(p).is_some())
            && branch.get("required").is_none_or(|r| raw_strings(r).is_some());
        for (name, property) in branch_properties(&branch) {
            match properties.entry(name) {
                Entry::Vacant(e) => {
                    exact &= !closed;
                    e.insert(property);
                }
                Entry::Occupied(e) if exact => {
                    let existing = compared.entry(e.key().clone()).or_insert_with(|| canonical(e.get()));
                    exact = existing.is_some() && *existing == canonical(&property);
                }
                Entry::Occupied(_) => {}
            }
        }
        required.add(branch.get("required"));
    }
    required.write(root);
    exact
}

/// Folds `anyOf`/`oneOf` branches into the root properties.
fn fold_union(properties: &mut BTreeMap<String, Vec<u8>>, branches: Vec<Vec<u8>>) {
    let mut shared: BTreeMap<String, Shared> = BTreeMap::new();
    let mut object_branches = 0;
    for raw in branches {
        let Some(branch) = raw_object(&raw) else {
            // `true` accepts every object and declares nothing.
            object_branches += usize::from(gj::parse(&raw).kind == Kind::True);
            continue;
        };
        if !schema_can_be_object(&branch) {
            continue;
        }
        object_branches += 1;
        for (name, property) in branch_properties(&branch) {
            match shared.entry(name) {
                Entry::Vacant(e) => {
                    e.insert(Shared::new(property));
                }
                Entry::Occupied(mut e) => e.get_mut().add(&property),
            }
        }
    }
    for (name, property) in shared {
        let every_branch = property.count == object_branches;
        let schema = property.schema();
        match properties.entry(name) {
            Entry::Vacant(e) => {
                e.insert(schema);
            }
            Entry::Occupied(mut e) if every_branch => {
                let conjoined = conjoin(e.get(), &schema);
                e.insert(conjoined);
            }
            Entry::Occupied(_) => {}
        }
    }
}

/// A branch's property schemas as they read once moved to the root. Under a branch's own
/// `$id`, a reference resolved against that resource; at the root it would not, so a
/// property holding one becomes `true` there.
/// ponytail: a JSON Pointer into a branch (`#/oneOf/0/$defs/d`) dangles once the branch
/// is folded, as in Go. A strict tool is refused then ([`reference_into`]); other tools
/// are sent so. Rewriting such pointers to the folded locations is the upgrade.
fn branch_properties(branch: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    let mut properties = object(branch.get("properties"));
    if branch.contains_key("$id") {
        for property in properties.values_mut() {
            if canonical(property).is_none_or(|c| holds_reference(&c)) {
                *property = b"true".to_vec();
            }
        }
    }
    properties
}

/// The removed root keyword a reference in `schema` may point into, read in one walk of
/// its subschemas (data such as `const` or `default` holds no reference). Each `$id`
/// names a resource, resolved against the enclosing one's URI (RFC 3986 §5.2), and a
/// reference against the closest enclosing resource. A reference whose fragment,
/// percent-decoded, is a JSON Pointer starting at a removed keyword (none holds `~` or
/// `/`) points into the root unless it names another resource: a fragment-only one
/// inside a nested resource, or one whose URI resolves exactly to a nested `$id`'s that
/// is not the root's. A URI is the root's when its [`resource_key`] is, which errs
/// toward equal; with a root `$id`, one that names neither counts as the root's too.
/// Without a root `$id`, the root's URI is empty, and a URI that resolves to anything
/// else names another document. Resolution is charged against [`UriCache`]'s budget,
/// linear in the schema's size; past it, or past [`WALK_DEPTH_LIMIT`], a removed keyword
/// is reported.
fn reference_into(schema: &[u8], removed: &[&'static str], root_id: Option<&[u8]>) -> Option<&'static str> {
    let mut walk = References {
        removed,
        root: vec![],
        root_key: vec![],
        has_id: false,
        uris: UriCache::new(schema),
        resources: HashSet::new(),
        pending: vec![],
    };
    if let Some(id) = root_id.filter(|id| id.first() != Some(&b'#')) {
        let Some(root) = walk.uris.resolve(b"", without_fragment(id)) else {
            return Some(removed[0]);
        };
        walk.root_key = resource_key(&root);
        walk.root = root;
        walk.has_id = true;
    }
    let base = walk.root.clone();
    if let Err(keyword) = walk.schema(&gj::parse(schema), 0, &base, true) {
        return Some(keyword);
    }
    let References { pending, resources, .. } = walk;
    pending
        .into_iter()
        .find(|(uri, _)| !resources.contains(uri))
        .map(|(_, keyword)| keyword)
}

fn without_fragment(uri: &[u8]) -> &[u8] {
    &uri[..uri.iter().position(|&b| b == b'#').unwrap_or(uri.len())]
}

/// A resolved URI with RFC 3986 §6.2.2 normalization and then some, so that equivalent
/// URIs get equal keys and a few others may too: split first, then every escape in a
/// part decoded (`%2F` meets `/`), the scheme and authority lower-cased, dot segments removed again, an empty
/// path with an authority as `/`, and an HTTP(S) default port dropped. The path's case
/// is kept: `T.json` and `t.json` are different resources.
/// ponytail: other scheme-based forms (IDN hosts, IPv6 spellings) are not normalized;
/// a schema that names one resource twice that way, which JSON Schema says to refuse
/// anyway, can clear a reference into the root. Fuller normalization is the upgrade.
fn resource_key(uri: &[u8]) -> Vec<u8> {
    // Each part is decoded after the split, so a decoded `/` or `@` moves no boundary.
    let decode = |part: &[u8]| percent_decode(part).map_or_else(|| part.to_vec(), |(d, _)| d);
    let parts = uri_parts(uri);
    let mut key = vec![];
    let scheme = parts.scheme.map(<[u8]>::to_ascii_lowercase);
    if let Some(scheme) = &scheme {
        key.extend_from_slice(scheme);
        key.push(b':');
    }
    if let Some(authority) = parts.authority {
        let mut authority = decode(authority).to_ascii_lowercase();
        for (name, port) in [(&b"http"[..], &b":80"[..]), (b"https", b":443"), (b"", b":")] {
            if (name.is_empty() || scheme.as_deref() == Some(name)) && authority.ends_with(port) {
                authority.truncate(authority.len() - port.len());
            }
        }
        key.extend_from_slice(b"//");
        key.extend_from_slice(&authority);
    }
    let path = remove_dot_segments(&decode(parts.path));
    if path.is_empty() && parts.authority.is_some() {
        key.push(b'/');
    }
    key.extend_from_slice(&path);
    if let Some(query) = parts.query {
        key.push(b'?');
        key.extend_from_slice(&decode(query));
    }
    key
}

/// [`reference_into`]'s walk.
struct References<'a> {
    removed: &'a [&'static str],
    /// The root resource's URI: its `$id`, resolved, or empty.
    root: Vec<u8>,
    /// `root`'s [`resource_key`].
    root_key: Vec<u8>,
    /// The root has an `$id`.
    has_id: bool,
    uris: UriCache,
    /// The URIs nested `$id`s name, other than the root's.
    resources: HashSet<Vec<u8>>,
    /// References with a URI part into a removed keyword: their resolved URI.
    pending: Vec<(Vec<u8>, &'static str)>,
}

impl References<'_> {
    /// Whether a resolved URI may name the root's resource; costs `uri`'s length.
    fn is_root(&self, uri: &[u8]) -> bool {
        resource_key(uri) == self.root_key
    }

    /// A subschema of the resource `base` names; `in_root` when that is the root's.
    fn schema(&mut self, value: &Res<'_>, depth: usize, base: &[u8], in_root: bool) -> Result<(), &'static str> {
        if !value.is_object() {
            return Ok(());
        }
        if depth >= WALK_DEPTH_LIMIT {
            return Err(self.removed[0]);
        }
        // A nested `$id` other than a plain-name fragment starts another resource.
        let id = value.get("$id");
        let own;
        let (base, in_root) = if depth > 0 && id.kind == Kind::String && id.s.first() != Some(&b'#') {
            own = self
                .uris
                .resolve(base, without_fragment(&id.s))
                .ok_or(self.removed[0])?;
            let in_root = self.is_root(&own);
            if !in_root {
                self.resources.insert(own.clone());
            }
            (&own[..], in_root)
        } else {
            (base, in_root)
        };
        let mut found = Ok(());
        value.each(|key, member| {
            found = self.member(&key.s, &member, depth, base, in_root);
            found.is_ok()
        });
        found
    }

    fn member(
        &mut self,
        key: &[u8],
        member: &Res<'_>,
        depth: usize,
        base: &[u8],
        in_root: bool,
    ) -> Result<(), &'static str> {
        if REFERENCES.iter().any(|r| r.as_bytes() == key) {
            return match member.kind {
                Kind::String => self.reference(&member.s, base, in_root),
                _ => Ok(()),
            };
        }
        let value_keyword = SCHEMA_VALUE_KEYWORDS.contains(&key);
        let list = value_keyword && member.is_array() || SCHEMA_MAP_KEYWORDS.contains(&key) && member.is_object();
        if !list {
            return if value_keyword {
                self.schema(member, depth + 1, base, in_root)
            } else {
                Ok(())
            };
        }
        let mut found = Ok(());
        member.each(|_, schema| {
            found = self.schema(&schema, depth + 1, base, in_root);
            found.is_ok()
        });
        found
    }

    fn reference(&mut self, reference: &[u8], base: &[u8], in_root: bool) -> Result<(), &'static str> {
        let Some(hash) = reference.iter().position(|&b| b == b'#') else {
            return Ok(());
        };
        let Some((decoded, _)) = percent_decode(&reference[hash + 1..]) else {
            return Ok(());
        };
        let Some(pointer) = decoded.strip_prefix(b"/") else {
            return Ok(());
        };
        let first = pointer.split(|&b| b == b'/').next().unwrap_or_default();
        let Some(&keyword) = self.removed.iter().find(|k| k.as_bytes() == first) else {
            return Ok(());
        };
        if hash == 0 {
            return if in_root { Err(keyword) } else { Ok(()) };
        }
        let uri = self.uris.resolve(base, &reference[..hash]).ok_or(keyword)?;
        if self.is_root(&uri) {
            return Err(keyword);
        }
        if self.has_id {
            self.pending.push((uri, keyword));
        }
        Ok(())
    }
}

/// A property schema, as a merge reads it.
enum Shape {
    Object(BTreeMap<String, Vec<u8>>),
    /// `false`: no value.
    Nothing,
    /// `true`, or anything else that is not a schema object: any value.
    Open,
}

impl Shape {
    fn of(raw: &[u8]) -> Shape {
        match raw_object(raw) {
            Some(map) => Shape::Object(map),
            None if gj::parse(raw).kind == Kind::False => Shape::Nothing,
            None => Shape::Open,
        }
    }
}

/// One property across the union branches that declare it.
struct Shared {
    first: Vec<u8>,
    count: usize,
    merged: Merged,
}

enum Merged {
    Nothing,
    Open(Vec<u8>),
    Object(Box<ObjectMerge>),
}

impl Merged {
    fn of(raw: &[u8]) -> Merged {
        match Shape::of(raw) {
            Shape::Object(map) => Merged::Object(Box::new(ObjectMerge::new(map))),
            Shape::Nothing => Merged::Nothing,
            Shape::Open => Merged::Open(raw.to_vec()),
        }
    }
}

impl Shared {
    fn new(raw: Vec<u8>) -> Shared {
        Shared {
            merged: Merged::of(&raw),
            first: raw,
            count: 1,
        }
    }

    fn add(&mut self, raw: &[u8]) {
        self.count += 1;
        self.merged = match std::mem::replace(&mut self.merged, Merged::Nothing) {
            Merged::Nothing => Merged::of(raw),
            open @ Merged::Open(_) => open,
            Merged::Object(mut merged) => match Shape::of(raw) {
                Shape::Object(map) => {
                    merged.add(map);
                    Merged::Object(merged)
                }
                Shape::Nothing => Merged::Object(merged),
                Shape::Open => Merged::Open(raw.to_vec()),
            },
        };
    }

    /// One branch keeps its schema as written; several get the merged one.
    fn schema(self) -> Vec<u8> {
        if self.count == 1 {
            return self.first;
        }
        match self.merged {
            Merged::Nothing => b"false".to_vec(),
            Merged::Open(raw) => raw,
            Merged::Object(merged) => merged.schema(),
        }
    }
}

/// The weakest schema object the merged branches' schemas each satisfy: the union of
/// their types and discrete values, and the other keywords they all hold alike.
struct ObjectMerge {
    annotations: BTreeMap<String, Vec<u8>>,
    /// Keywords every branch so far holds with the same value, with its canonical form.
    kept: BTreeMap<String, (Vec<u8>, Option<Vec<u8>>)>,
    /// Keywords some branch holds and another does not hold alike.
    dropped: HashSet<String>,
    /// `None` once a branch declares no (or an unreadable) `type`.
    types: Option<Vec<String>>,
    /// `None` once a branch allows any value.
    values: Option<Values>,
}

fn separate(key: &str) -> bool {
    ANNOTATIONS.contains(&key) || matches!(key, "type" | "enum" | "const")
}

impl ObjectMerge {
    fn new(map: BTreeMap<String, Vec<u8>>) -> ObjectMerge {
        let types = map.get("type").and_then(|t| types(t));
        let values = discrete(&map).map(Values::from);
        let mut annotations = BTreeMap::new();
        let mut kept = BTreeMap::new();
        for (key, value) in map {
            if ANNOTATIONS.contains(&key.as_str()) {
                annotations.insert(key, value);
            } else if !separate(&key) {
                let canonical = canonical(&value);
                kept.insert(key, (value, canonical));
            }
        }
        ObjectMerge {
            annotations,
            kept,
            dropped: HashSet::new(),
            types,
            values,
        }
    }

    fn add(&mut self, map: BTreeMap<String, Vec<u8>>) {
        let ObjectMerge {
            kept,
            dropped,
            annotations,
            ..
        } = self;
        kept.retain(|key, (_, canonical)| {
            let same = canonical.is_some() && map.get(key).and_then(|v| self::canonical(v)) == *canonical;
            if !same {
                dropped.insert(key.clone());
            }
            same
        });
        for key in map.keys() {
            if !separate(key) && !kept.contains_key(key) {
                dropped.insert(key.clone());
            }
        }
        for key in ANNOTATIONS {
            if !annotations.contains_key(key)
                && let Some(value) = map.get(key)
            {
                annotations.insert(key.into(), value.clone());
            }
        }
        self.types = match (self.types.take(), map.get("type").and_then(|t| types(t))) {
            (Some(mut merged), Some(incoming)) => {
                for t in incoming {
                    if !merged.contains(&t) {
                        merged.push(t);
                    }
                }
                Some(merged)
            }
            _ => None,
        };
        self.values = match (self.values.take(), discrete(&map)) {
            (Some(mut merged), Some(incoming)) => {
                incoming.into_iter().for_each(|v| merged.push(v));
                Some(merged)
            }
            _ => None,
        };
    }

    fn schema(self) -> Vec<u8> {
        let ObjectMerge {
            mut annotations,
            mut kept,
            mut dropped,
            types,
            values,
        } = self;
        if dropped.contains("$schema") {
            kept.clear();
        } else if !dropped.is_empty() {
            // A reference may lead into what was dropped (`$defs`, an `$anchor`, the
            // `$id` it resolves against), so none is kept beside a loss.
            kept.retain(|key, (_, canonical)| {
                let keep =
                    !REFERENCES.contains(&key.as_str()) && canonical.as_deref().is_some_and(|c| !holds_reference(c));
                if !keep {
                    dropped.insert(key.clone());
                }
                keep
            });
        }
        for (keyword, depends_on) in DEPENDENT {
            if depends_on.iter().any(|d| dropped.contains(*d)) && kept.remove(keyword).is_some() {
                dropped.insert(keyword.into());
            }
        }
        if !dropped.is_empty() {
            UNEVALUATED.iter().for_each(|k| _ = kept.remove(*k));
        }
        annotations.extend(kept.into_iter().map(|(k, (raw, _))| (k, raw)));
        match types.as_deref() {
            Some([single]) => {
                let mut name = vec![];
                gj::marshal_str(&mut name, single.as_bytes(), true);
                annotations.insert("type".into(), name);
            }
            Some(list @ [_, _, ..]) => _ = annotations.insert("type".into(), gj::quote_all(list)),
            _ => {}
        }
        if let Some(values) = values {
            annotations.insert("enum".into(), gj::join(&values.raw));
        }
        marshal_raw_map(&annotations)
    }
}

/// Whether a canonical value has a reference keyword as a member key at any depth (a
/// string spelling one, escaped, can match too; that only drops more).
fn holds_reference(canonical: &[u8]) -> bool {
    REFERENCES.iter().any(|r| {
        let key = format!("\"{r}\":");
        canonical.windows(key.len()).any(|w| w == key.as_bytes())
    })
}

/// Discrete values in first-seen order, without repeats.
#[derive(Default)]
struct Values {
    raw: Vec<Vec<u8>>,
    seen: HashSet<Vec<u8>>,
    /// A value has no canonical form, so it may equal any other.
    unknown: bool,
}

impl Values {
    fn from(list: Vec<Vec<u8>>) -> Values {
        let mut values = Values::default();
        list.into_iter().for_each(|v| values.push(v));
        values
    }

    fn push(&mut self, value: Vec<u8>) {
        match canonical(&value) {
            Some(key) => {
                if self.seen.insert(key) {
                    self.raw.push(value);
                }
            }
            None => {
                self.unknown = true;
                self.raw.push(value);
            }
        }
    }

    /// Whether `value` may be one of these.
    fn may_hold(&self, value: &[u8]) -> bool {
        self.unknown || canonical(value).is_none_or(|key| self.seen.contains(&key))
    }
}

/// The values a schema object's `enum` and `const` allow together; `None` when neither
/// limits them.
fn discrete(map: &BTreeMap<String, Vec<u8>>) -> Option<Vec<Vec<u8>>> {
    let listed = map.get("enum").and_then(|e| array(e));
    match (listed, map.get("const")) {
        (Some(listed), Some(constant)) => {
            let allowed =
                canonical(constant).is_none_or(|key| listed.iter().any(|v| canonical(v).is_none_or(|v| v == key)));
            Some(if allowed { vec![constant.clone()] } else { vec![] })
        }
        (Some(listed), None) => Some(listed),
        (None, Some(constant)) => Some(vec![constant.clone()]),
        (None, None) => None,
    }
}

/// A root property and the merged schema of every object branch that declares it, both
/// applying to one value: the branches' `type` where the root has none, and the root's
/// discrete values the branches also allow.
fn conjoin(root_raw: &[u8], union_raw: &[u8]) -> Vec<u8> {
    let Some(mut root) = raw_object(root_raw) else {
        if gj::parse(root_raw).kind == Kind::True {
            return union_raw.to_vec();
        }
        return root_raw.to_vec();
    };
    let Some(union) = raw_object(union_raw) else {
        return root_raw.to_vec();
    };
    let mut changed = false;
    if !root.contains_key("type")
        && let Some(t) = union.get("type")
    {
        root.insert("type".into(), t.clone());
        changed = true;
    }
    if let Some(allowed) = discrete(&union) {
        let effective = match discrete(&root) {
            None => Values::from(allowed).raw,
            Some(values) => {
                let allowed = Values::from(allowed);
                Values::from(values.into_iter().filter(|v| allowed.may_hold(v)).collect()).raw
            }
        };
        // ponytail: values the root and the branches share nowhere make the property
        // unsatisfiable; the root's own list is kept as Go keeps it.
        if !effective.is_empty() {
            root.remove("const");
            root.insert("enum".into(), gj::join(&effective));
            changed = true;
        }
    }
    if changed {
        marshal_raw_map(&root)
    } else {
        root_raw.to_vec()
    }
}

/// A value's canonical form: members sorted (the last of repeated keys wins), strings
/// re-escaped and numbers as exact decimals (`1`, `1.0` and `10e-1` agree). `None` past
/// [`WALK_DEPTH_LIMIT`] or for a number whose exponent overflows.
fn canonical(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len());
    write_canonical(&gj::parse(raw), 0, &mut out).then_some(out)
}

fn write_canonical(value: &Res<'_>, depth: usize, out: &mut Vec<u8>) -> bool {
    match value.kind {
        Kind::Null => out.extend_from_slice(b"null"),
        Kind::True => out.extend_from_slice(b"true"),
        Kind::False => out.extend_from_slice(b"false"),
        Kind::String => gj::marshal_str(out, &value.s, false),
        Kind::Number => return canonical_number(&value.raw, out),
        Kind::Json if depth >= WALK_DEPTH_LIMIT => return false,
        Kind::Json if value.is_object() => {
            let mut members = BTreeMap::new();
            value.each(|k, v| {
                members.insert(k.s.into_owned(), v);
                true
            });
            out.push(b'{');
            for (i, (key, member)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                gj::marshal_str(out, key, false);
                out.push(b':');
                if !write_canonical(member, depth + 1, out) {
                    return false;
                }
            }
            out.push(b'}');
        }
        Kind::Json if value.is_array() => {
            out.push(b'[');
            for (i, item) in value.array().iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                if !write_canonical(item, depth + 1, out) {
                    return false;
                }
            }
            out.push(b']');
        }
        Kind::Json => return false,
    }
    true
}

/// A JSON number literal as `[-]<digits>e<exponent>`, digits without leading or trailing
/// zeros, or `0`.
fn canonical_number(raw: &[u8], out: &mut Vec<u8>) -> bool {
    let (negative, rest) = match raw.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, raw),
    };
    let (mantissa, exponent) = match rest.iter().position(|b| matches!(b, b'e' | b'E')) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let (int, frac) = match mantissa.iter().position(|&b| b == b'.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, &[][..]),
    };
    let exponent = match exponent {
        None => Some(0i64),
        Some(e) => std::str::from_utf8(e).ok().and_then(|e| e.parse::<i64>().ok()),
    };
    let digits: Vec<u8> = int.iter().chain(frac).copied().collect();
    let (Some(exponent), false) = (exponent, digits.is_empty() || !digits.iter().all(u8::is_ascii_digit)) else {
        return false;
    };
    let Some(start) = digits.iter().position(|&d| d != b'0') else {
        out.push(b'0');
        return true;
    };
    let end = digits.iter().rposition(|&d| d != b'0').map_or(start, |i| i + 1);
    let Some(exponent) = i64::try_from(frac.len())
        .ok()
        .and_then(|f| exponent.checked_sub(f))
        .and_then(|e| e.checked_add(i64::try_from(digits.len() - end).ok()?))
    else {
        return false;
    };
    if negative {
        out.push(b'-');
    }
    out.extend_from_slice(&digits[start..end]);
    out.push(b'e');
    out.extend_from_slice(exponent.to_string().as_bytes());
    true
}

/// A `type` value's names; `None` unless a string or an array of strings.
fn types(raw: &[u8]) -> Option<Vec<String>> {
    let value = gj::parse(raw);
    match value.kind {
        Kind::String => Some(vec![String::from_utf8_lossy(&value.s).into_owned()]),
        Kind::Json if value.is_array() => value
            .array()
            .iter()
            .map(|t| (t.kind == Kind::String).then(|| String::from_utf8_lossy(&t.s).into_owned()))
            .collect(),
        _ => None,
    }
}

fn object(raw: Option<&Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    raw.and_then(|r| raw_object(r)).unwrap_or_default()
}

/// `json.Unmarshal(raw, &map[string]json.RawMessage)`; `None` for errors and `null`.
fn raw_object(raw: &[u8]) -> Option<BTreeMap<String, Vec<u8>>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    if !root.is_object() {
        return None;
    }
    let mut map = BTreeMap::new();
    root.each(|k, v| {
        map.insert(gj::go_unquote(&k.raw).unwrap_or_default(), v.raw.to_vec());
        true
    });
    Some(map)
}

/// `json.Unmarshal(raw, &[]string)`.
fn raw_strings(raw: &[u8]) -> Option<Vec<String>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    match root.kind {
        Kind::Null => Some(vec![]),
        Kind::Json if root.is_array() => root
            .array()
            .iter()
            .map(|v| match v.kind {
                Kind::String => gj::go_unquote(&v.raw),
                Kind::Null => Some(String::new()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn marshal_raw_map(map: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = vec![b'{'];
    for (i, (k, v)) in map.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, k.as_bytes(), true);
        out.push(b':');
        out.extend(gj::compact(v, true));
    }
    out.push(b'}');
    out
}

fn schema_can_be_object(schema: &BTreeMap<String, Vec<u8>>) -> bool {
    let Some(raw) = schema.get("type") else {
        return true;
    };
    if gj::valid(raw) {
        let value = gj::parse(raw);
        match value.kind {
            Kind::String => return &*value.s == b"object",
            Kind::Null => return false,
            _ => {}
        }
    }
    raw_strings(raw).is_some_and(|types| types.iter().any(|t| t == "object"))
}

/// The root's `required` names with each conjoined branch's appended once, in order.
struct Required {
    names: Vec<String>,
    seen: HashSet<String>,
    /// A branch listed names, so the root's `required` is written again.
    changed: bool,
}

impl Required {
    fn of(root: &BTreeMap<String, Vec<u8>>) -> Required {
        let names = root.get("required").and_then(|r| raw_strings(r)).unwrap_or_default();
        Required {
            seen: names.iter().cloned().collect(),
            names,
            changed: false,
        }
    }

    fn add(&mut self, branch: Option<&Vec<u8>>) {
        let Some(names) = branch.and_then(|b| raw_strings(b)) else {
            return;
        };
        self.changed = true;
        for name in names {
            if self.seen.insert(name.clone()) {
                self.names.push(name);
            }
        }
    }

    fn write(self, root: &mut BTreeMap<String, Vec<u8>>) {
        if self.changed && !self.names.is_empty() {
            root.insert("required".into(), gj::quote_all(&self.names));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fold(schema: Value) -> (Value, Option<Widened>) {
        let out = tool_input_schema(Some(schema.to_string().as_bytes()));
        (serde_json::from_slice(&out.schema).unwrap(), out.widened)
    }

    fn object(properties: Value) -> Value {
        json!({"type": "object", "properties": properties})
    }

    /// Inputs from Go 5bb82b20's table; each expectation is the weakest property schema
    /// every declaring branch satisfies, or, beside a root property, the conjunction.
    #[test]
    fn union_branches_merge_shared_properties_so_every_branch_stays_valid() {
        let s = |p: Value| object(p);
        for (input, expected) in [
            // Discriminator: either branch's action stays allowed.
            (
                json!({"oneOf": [
                    s(json!({"action": {"type": "string", "enum": ["read"]}, "path": {"type": "string"}})),
                    s(json!({"action": {"type": "string", "enum": ["write"]}, "content": {"type": "string"}}))
                ]}),
                json!({"action": {"type": "string", "enum": ["read", "write"]},
                       "path": {"type": "string"}, "content": {"type": "string"}}),
            ),
            // Repeats are dropped by JSON Schema equality: 2.0 is 2.
            (
                json!({"anyOf": [
                    s(json!({"action": {"enum": ["read", "list"]}, "level": {"type": "integer", "enum": [1, 2]}})),
                    s(json!({"action": {"enum": ["list", "write"]}, "level": {"type": "integer", "enum": [2.0, 3]}}))
                ]}),
                json!({"action": {"enum": ["read", "list", "write"]}, "level": {"type": "integer", "enum": [1, 2, 3]}}),
            ),
            // A branch without values allows any string, in either order.
            (
                json!({"oneOf": [s(json!({"mode": {"type": "string", "enum": ["fast"]}})), s(json!({"mode": {"type": "string"}}))]}),
                json!({"mode": {"type": "string"}}),
            ),
            (
                json!({"anyOf": [s(json!({"mode": {"type": "string"}})), s(json!({"mode": {"type": "string", "const": "fast"}}))]}),
                json!({"mode": {"type": "string"}}),
            ),
            // `const` values join as an `enum`.
            (
                json!({"oneOf": [s(json!({"action": {"type": "string", "const": "read"}})), s(json!({"action": {"type": "string", "const": "write"}}))]}),
                json!({"action": {"type": "string", "enum": ["read", "write"]}}),
            ),
            // One branch's `const` and `enum` intersect before the branches join.
            (
                json!({"oneOf": [
                    s(json!({"action": {"type": "string", "const": "read", "enum": ["read", "delete"]}})),
                    s(json!({"action": {"type": "string", "const": "write"}}))
                ]}),
                json!({"action": {"type": "string", "enum": ["read", "write"]}}),
            ),
            // Types join; a keyword only one branch holds goes.
            (
                json!({"oneOf": [
                    s(json!({"value": {"type": "string", "minLength": 4, "enum": ["read"]}})),
                    s(json!({"value": {"type": "integer", "enum": [1]}}))
                ]}),
                json!({"value": {"type": ["string", "integer"], "enum": ["read", 1]}}),
            ),
            // Keywords every branch holds alike stay; the first description is kept.
            (
                json!({"oneOf": [
                    s(json!({"n": {"type": "integer", "minimum": 1, "description": "first"}})),
                    s(json!({"n": {"type": "integer", "minimum": 1.0, "maximum": 9, "description": "second"}}))
                ]}),
                json!({"n": {"type": "integer", "minimum": 1, "description": "first"}}),
            ),
            // `true` allows anything, in either position; `false` adds nothing.
            (
                json!({"oneOf": [s(json!({"mode": {"type": "string", "enum": ["fast"]}})), s(json!({"mode": true}))]}),
                json!({"mode": true}),
            ),
            (
                json!({"oneOf": [s(json!({"mode": true})), s(json!({"mode": {"type": "string", "enum": ["fast"]}}))]}),
                json!({"mode": true}),
            ),
            (
                json!({"oneOf": [s(json!({"mode": false})), s(json!({"mode": {"const": "fast"}})), s(json!({"mode": {"const": "safe"}}))]}),
                json!({"mode": {"enum": ["fast", "safe"]}}),
            ),
            // Integers past f64 precision stay apart.
            (
                json!({"oneOf": [
                    s(json!({"id": {"type": "integer", "enum": [9007199254740992_u64]}})),
                    s(json!({"id": {"type": "integer", "enum": [9007199254740993_u64]}}))
                ]}),
                json!({"id": {"type": "integer", "enum": [9007199254740992_u64, 9007199254740993_u64]}}),
            ),
            // `additionalProperties: false` without the members each branch declares
            // would refuse every member, so it goes with them.
            (
                json!({"oneOf": [
                    s(json!({"opts": {"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": false}})),
                    s(json!({"opts": {"type": "object", "properties": {"b": {"type": "string"}}, "additionalProperties": false}}))
                ]}),
                json!({"opts": {"type": "object"}}),
            ),
            (
                json!({"oneOf": [
                    s(json!({"opts": {"type": "object", "properties": {"a": {}}, "additionalProperties": false}})),
                    s(json!({"opts": {"type": "object", "properties": {"a": {}}, "additionalProperties": false, "minProperties": 1}}))
                ]}),
                json!({"opts": {"type": "object", "properties": {"a": {}}, "additionalProperties": false}}),
            ),
            (
                json!({"anyOf": [
                    s(json!({"list": {"type": "array", "prefixItems": [{"type": "string"}], "items": false, "unevaluatedItems": false}})),
                    s(json!({"list": {"type": "array", "prefixItems": [{"type": "integer"}], "items": false, "unevaluatedItems": false}}))
                ]}),
                json!({"list": {"type": "array"}}),
            ),
            // Without its `minContains: 0`, `contains` would require one match.
            (
                json!({"anyOf": [
                    s(json!({"list": {"type": "array", "contains": {"type": "string"}, "minContains": 0}})),
                    s(json!({"list": {"type": "array", "contains": {"type": "string"}, "minContains": 2}}))
                ]}),
                json!({"list": {"type": "array"}}),
            ),
            (
                json!({"anyOf": [
                    s(json!({"list": {"contains": {"type": "string"}, "maxContains": 1}})),
                    s(json!({"list": {"contains": {"type": "string"}}}))
                ]}),
                json!({"list": {"contains": {"type": "string"}}}),
            ),
            // `allOf` keeps the first declaration of a property.
            (
                json!({"allOf": [s(json!({"mode": {"type": "string", "enum": ["fast"]}})), s(json!({"mode": {"type": "string"}}))]}),
                json!({"mode": {"type": "string", "enum": ["fast"]}}),
            ),
            // A root property and one every branch declares both apply.
            (
                json!({"properties": {"mode": {"type": "string", "enum": ["fast", "safe"]}}, "oneOf": [
                    s(json!({"mode": {"type": "string", "enum": ["fast"]}, "a": {"type": "string"}})),
                    s(json!({"mode": {"type": "string"}, "b": {"type": "string"}}))
                ]}),
                json!({"mode": {"type": "string", "enum": ["fast", "safe"]}, "a": {"type": "string"}, "b": {"type": "string"}}),
            ),
            (
                json!({"properties": {"action": {"type": "string"}}, "oneOf": [
                    s(json!({"action": {"enum": ["read"]}, "path": {"type": "string"}})),
                    s(json!({"action": {"enum": ["write"]}, "content": {"type": "string"}}))
                ]}),
                json!({"action": {"type": "string", "enum": ["read", "write"]}, "path": {"type": "string"}, "content": {"type": "string"}}),
            ),
            (
                json!({"properties": {"action": {"enum": ["read", "write", "delete"], "description": "op"}}, "oneOf": [
                    s(json!({"action": {"type": "string", "const": "read"}})),
                    s(json!({"action": {"type": "string", "const": "delete"}}))
                ]}),
                json!({"action": {"type": "string", "enum": ["read", "delete"], "description": "op"}}),
            ),
            (
                json!({"properties": {"action": {"const": "write"}}, "oneOf": [
                    s(json!({"action": {"enum": ["read", "write"]}})),
                    s(json!({"action": {"enum": ["write"]}}))
                ]}),
                json!({"action": {"enum": ["write"]}}),
            ),
            // A branch without the property leaves the root's alone.
            (
                json!({"properties": {"action": {"type": "string"}}, "oneOf": [
                    s(json!({"action": {"enum": ["read"]}, "path": {"type": "string"}})),
                    s(json!({"url": {"type": "string"}}))
                ]}),
                json!({"action": {"type": "string"}, "path": {"type": "string"}, "url": {"type": "string"}}),
            ),
            // A `true` branch allows any value, so the root's property stays as it is.
            (
                json!({"properties": {"q": {"type": "string"}}, "anyOf": [true, s(json!({"q": {"const": "x"}}))]}),
                json!({"q": {"type": "string"}}),
            ),
            // A reference may lead into the definitions that differ, so it goes with them.
            (
                json!({"oneOf": [
                    s(json!({"v": {"$id": "a.json", "$defs": {"d": {"type": "string"}}, "$ref": "#/$defs/d"}})),
                    s(json!({"v": {"$id": "b.json", "$defs": {"d": {"type": "integer"}}, "$ref": "#/$defs/d"}}))
                ]}),
                json!({"v": {}}),
            ),
            (
                json!({"oneOf": [
                    s(json!({"v": {"items": {"$ref": "#/$defs/d"}, "minItems": 1}})),
                    s(json!({"v": {"items": {"$ref": "#/$defs/d"}}}))
                ]}),
                json!({"v": {}}),
            ),
            (
                json!({"oneOf": [
                    s(json!({"v": {"items": {"$ref": "#/$defs/d"}, "type": "array"}})),
                    s(json!({"v": {"items": {"$ref": "#/$defs/d"}, "type": "array"}}))
                ]}),
                json!({"v": {"items": {"$ref": "#/$defs/d"}, "type": "array"}}),
            ),
            // Without `properties`, `additionalProperties: false` would refuse every member.
            (
                json!({"oneOf": [
                    s(json!({"o": {"properties": {"x": {"$ref": "#/$defs/d"}}, "additionalProperties": false, "minProperties": 1}})),
                    s(json!({"o": {"properties": {"x": {"$ref": "#/$defs/d"}}, "additionalProperties": false}}))
                ]}),
                json!({"o": {}}),
            ),
            // Under a branch's `$id`, the same reference names that branch's definition.
            (
                json!({"oneOf": [
                    {"$id": "a.json", "$defs": {"d": {"type": "string"}}, "properties": {"v": {"$ref": "#/$defs/d"}, "w": {"type": "string"}}},
                    {"$id": "b.json", "$defs": {"d": {"type": "integer"}}, "properties": {"v": {"$ref": "#/$defs/d"}}}
                ]}),
                json!({"v": true, "w": {"type": "string"}}),
            ),
            // Non-object branches do not count.
            (
                json!({"properties": {"q": {"type": "string"}}, "anyOf": [{"type": "string"}, s(json!({"q": {"const": "x"}}))]}),
                json!({"q": {"type": "string", "enum": ["x"]}}),
            ),
        ] {
            let (out, _) = fold(input.clone());
            assert_eq!(out["properties"], expected, "{input}");
            assert_eq!(out["type"], "object");
            assert!(out.get("oneOf").is_none() && out.get("anyOf").is_none() && out.get("allOf").is_none());
        }
    }

    #[test]
    fn folds_that_accept_more_name_their_keyword() {
        let s = |p: Value| object(p);
        for (input, widened) in [
            (s(json!({"a": {"type": "string"}})), None),
            (json!({"properties": {"a": {}}, "anyOf": null}), None),
            (
                json!({"oneOf": [s(json!({"a": {}})), s(json!({"b": {}}))]}),
                Some(Widened::Branches("oneOf")),
            ),
            (
                json!({"anyOf": [s(json!({"a": {}})), s(json!({"c": {}}))], "oneOf": [s(json!({"b": {}})), true]}),
                Some(Widened::Branches("anyOf")),
            ),
            (json!({"anyOf": {"type": "object"}}), Some(Widened::Branches("anyOf"))),
            // Conjunctions of declarations fold exactly.
            (
                json!({"properties": {"a": {"type": "string"}}, "allOf": [
                    {"type": "object", "properties": {"b": {"type": "integer"}}, "required": ["b"], "description": "x"},
                    {"properties": {"a": {"type": "string"}}},
                    true
                ]}),
                None,
            ),
            (
                json!({"properties": {"a": {"type": "string"}}, "allOf": [s(json!({"a": {"minLength": 1}}))]}),
                Some(Widened::Branches("allOf")),
            ),
            (
                json!({"allOf": [{"type": "object", "minProperties": 1}]}),
                Some(Widened::Branches("allOf")),
            ),
            (json!({"allOf": [{"type": "string"}]}), Some(Widened::Branches("allOf"))),
            // The root's `additionalProperties` judged the branch's member.
            (
                json!({"properties": {"a": {}}, "additionalProperties": false, "allOf": [{"properties": {"b": {}}}]}),
                Some(Widened::Branches("allOf")),
            ),
            (
                json!({"properties": {"a": {}}, "additionalProperties": false, "allOf": [{"properties": {"a": {}}, "required": ["a"]}]}),
                None,
            ),
            (
                json!({"additionalProperties": true, "allOf": [{"properties": {"b": {}}}]}),
                None,
            ),
            // One alternative is a conjunction.
            (
                json!({"properties": {"a": {"type": "string"}}, "anyOf": [{"properties": {"a": {"type": "string"}}, "required": ["a"]}]}),
                None,
            ),
            (json!({"oneOf": [true]}), None),
            (
                json!({"oneOf": [{"type": "object", "minProperties": 1}]}),
                Some(Widened::Branches("oneOf")),
            ),
            (json!({"allOf": [false]}), Some(Widened::Branches("allOf"))),
        ] {
            assert_eq!(fold(input.clone()).1, widened, "{input}");
        }
        let (out, _) = fold(
            json!({"properties": {"a": {}}, "allOf": [{"properties": {"b": {}}, "required": ["b"]}], "required": ["a"]}),
        );
        assert_eq!(out["required"], json!(["a", "b"]));
        let (out, _) = fold(json!({"oneOf": [{"properties": {"b": {}}, "required": ["b"]}]}));
        assert_eq!(out["required"], json!(["b"]));
    }

    /// An exact fold removes the root keyword, so a reference into it would dangle; a
    /// reference elsewhere, or one a nested resource resolves, keeps its target.
    #[test]
    fn references_into_a_removed_keyword_widen_an_exact_fold() {
        let all_of = |extra: Value| {
            let mut schema = json!({"properties": {"a": {"type": "string"}},
                "allOf": [{"properties": {"b": {"type": "integer"}}, "required": ["b"]}]});
            schema
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            schema
        };
        let reference = Some(Widened::Reference("allOf"));
        for (input, widened) in [
            (all_of(json!({})), None),
            // Into the removed branch, from a root property, a definition or the
            // branch itself; percent-encoded too.
            (
                all_of(json!({"properties": {"c": {"$ref": "#/allOf/0/properties/b"}}})),
                reference,
            ),
            (
                all_of(json!({"$defs": {"d": {"items": {"$ref": "#/all%4Ff/0"}}}})),
                reference,
            ),
            (
                json!({"allOf": [{"properties": {"b": {"type": "integer"}, "c": {"$ref": "#/allOf/0/properties/b"}}}]}),
                reference,
            ),
            (
                json!({"oneOf": [{"properties": {"c": {"$dynamicRef": "#/oneOf/0/properties/b", "type": "string"}}}]}),
                Some(Widened::Reference("oneOf")),
            ),
            // Under the root's `$id`, a URI part may name the root.
            (
                all_of(json!({"$id": "https://example.test/t.json", "properties": {"c": {"$ref": "t.json#/allOf/0"}}})),
                reference,
            ),
            // Elsewhere, the root itself, or a nested resource's own `allOf`.
            (
                all_of(json!({"properties": {"c": {"$ref": "#/properties/a"}, "d": {"$ref": "#"}}})),
                None,
            ),
            (
                all_of(json!({"$defs": {"n": {"$id": "n.json", "allOf": [{"type": "string"}], "$ref": "#/allOf/0"}}})),
                None,
            ),
            (
                all_of(json!({"properties": {"c": {"$ref": "other.json#/allOf/0"}}})),
                None,
            ),
            // Under the root's `$id`, a URI part names the resource it resolves to.
            (
                all_of(json!({"$id": "https://example.test/t.json",
                    "$defs": {"n": {"$id": "child.json", "allOf": [{"type": "string"}]}},
                    "properties": {"c": {"$ref": "child.json#/allOf/0"}}})),
                None,
            ),
            (
                all_of(json!({"$id": "https://example.test/dir/t.json",
                    "properties": {"c": {"$ref": "../dir/t.json#/allOf/0"}}})),
                reference,
            ),
            (
                all_of(json!({"$id": "https://example.test/t.json",
                    "$defs": {"n": {"$id": "child.json", "$ref": "t.json#/allOf/0"}}})),
                reference,
            ),
            // URIs are not normalized: one that may name the root counts as the root's.
            (
                all_of(json!({"$id": "https://example.test/t.json",
                    "properties": {"c": {"$ref": "https://EXAMPLE.test/t.json#/allOf/0/properties/b"}}})),
                reference,
            ),
            (
                all_of(json!({"$id": "https://example.test/t.json",
                    "properties": {"c": {"$ref": "https://example.test/%74.json#/allOf/0"}}})),
                reference,
            ),
            // An escape's hex case does not: `t%3a.json` is the root's `t%3A.json`.
            (
                all_of(json!({"$id": "https://example.test/t%3A.json",
                    "$defs": {"n": {"$id": "t%3a.json", "allOf": [{"type": "string"}]}},
                    "properties": {"c": {"$ref": "t%3a.json#/allOf/0"}}})),
                reference,
            ),
            (
                all_of(json!({"$id": "https://example.test:443/a/t.json",
                    "$defs": {"n": {"$id": "HTTPS://Example.test/a/x/%2E%2E/%74.json", "$ref": "#/allOf/0"}}})),
                reference,
            ),
            // An escape decodes within its part: the host stays a host.
            (
                all_of(json!({"$id": "ftp://u%2Fv@EXAMPLE.test/t.json",
                    "$defs": {"n": {"$id": "ftp://u%2Fv@example.test/t.json", "allOf": [{"type": "string"}]}},
                    "properties": {"c": {"$ref": "ftp://u%2Fv@example.test/t.json#/allOf/0"}}})),
                reference,
            ),
            // A path's case matters: `T.json` is another resource.
            (
                all_of(json!({"$id": "https://example.test/t.json",
                    "$defs": {"n": {"$id": "T.json", "allOf": [{"type": "string"}]}},
                    "properties": {"c": {"$ref": "T.json#/allOf/0"}}})),
                None,
            ),
            // Without a root `$id`, a URI that resolves to the empty one names the root.
            (all_of(json!({"properties": {"c": {"$ref": "./#/allOf/0"}}})), reference),
            // A plain-name fragment `$id` is an anchor and starts no resource.
            (
                all_of(json!({"$defs": {"n": {"$id": "#n", "$ref": "#/allOf/0"}}})),
                reference,
            ),
            // A property named like a reference keyword holds a schema, and data holds
            // no reference.
            (all_of(json!({"properties": {"$ref": {"type": "string"}}})), None),
            (
                all_of(
                    json!({"properties": {"c": {"default": {"$ref": "#/allOf/0"}, "examples": [{"$ref": "#/allOf/0"}]}}}),
                ),
                None,
            ),
            (
                all_of(json!({"properties": {"c": {"not": {"anyOf": [{"$ref": "#/allOf/0"}]}}}})),
                reference,
            ),
        ] {
            let (out, got) = fold(input.clone());
            assert_eq!(got, widened, "{input}");
            assert!(out.get("allOf").is_none() && out.get("oneOf").is_none());
        }
        // A fold that is already wider names its branches.
        let (_, got) = fold(json!({"oneOf": [
            {"properties": {"a": {}}}, {"properties": {"b": {"$ref": "#/oneOf/0/properties/a"}}}
        ]}));
        assert_eq!(got, Some(Widened::Branches("oneOf")));
        // Past the walk's depth, the reference cannot be ruled out.
        let deep = format!(
            r#"{{"allOf":[{{"properties":{{"b":{{}}}}}}],"$defs":{{"d":{}{{}}{}}}}}"#,
            r#"{"items":"#.repeat(WALK_DEPTH_LIMIT),
            "}".repeat(WALK_DEPTH_LIMIT)
        );
        assert_eq!(
            tool_input_schema(Some(deep.as_bytes())).widened,
            Some(Widened::Reference("allOf"))
        );
    }

    #[test]
    fn a_root_that_allows_no_object_is_widened() {
        for (input, widened) in [
            (json!({"type": "string"}), Some(Widened::RootType)),
            (json!({"type": ["string", "null"]}), Some(Widened::RootType)),
            (json!(false), Some(Widened::RootType)),
            (json!({"type": ["object", "null"]}), None),
            (json!(true), None),
            (Value::Null, None),
        ] {
            let (out, got) = fold(input.clone());
            assert_eq!(got, widened, "{input}");
            assert_eq!(out["type"], "object");
        }
        assert_eq!(tool_input_schema(None).widened, None);
        let refusal = fold_refusal(json!({"type": "string"}));
        assert!(
            refusal.contains("tool `t` is strict, but its schema allows no object"),
            "{refusal}"
        );
        let refusal =
            fold_refusal(json!({"allOf": [{"properties": {"b": {}}}], "properties": {"c": {"$ref": "#/allOf/0"}}}));
        assert!(
            refusal.contains("a reference into `allOf` would not resolve"),
            "{refusal}"
        );
    }

    fn fold_refusal(schema: Value) -> String {
        tool_input_schema(Some(schema.to_string().as_bytes()))
            .strict_refusal(b"t")
            .unwrap()
            .0
    }

    #[test]
    fn canonical_values_compare_by_json_schema_equality() {
        let c = |raw: &str| canonical(raw.as_bytes());
        for (a, b) in [
            ("1", "1.0"),
            ("1", "10e-1"),
            ("100", "1E2"),
            ("0.5", "5e-1"),
            ("-0", "0"),
            ("0.000", "0e5"),
            (r#"{"a":1,"b":[true,null]}"#, r#"{ "b" : [true, null], "a" : 1.00 }"#),
            (r#""A""#, r#""A""#),
        ] {
            assert_eq!(c(a), c(b), "{a} == {b}");
            assert!(c(a).is_some());
        }
        for (a, b) in [
            ("1", "\"1\""),
            ("9007199254740992", "9007199254740993"),
            ("0.1", "0.10000000000000001"),
            ("[1,2]", "[2,1]"),
            ("{}", "[]"),
            ("true", "1"),
        ] {
            assert_ne!(c(a), c(b), "{a} != {b}");
        }
        assert_eq!(c("1e99999999999999999999"), None);
        let deep = format!(
            "{}{}",
            "[".repeat(WALK_DEPTH_LIMIT + 1),
            "]".repeat(WALK_DEPTH_LIMIT + 1)
        );
        assert_eq!(c(&deep), None);
        // Values without a canonical form never merge away another value.
        let branch = format!(r#"{{"properties":{{"x":{{"enum":[{deep}]}}}}}}"#);
        let schema = format!(r#"{{"oneOf":[{branch},{branch}]}}"#);
        let out = tool_input_schema(Some(schema.as_bytes())).schema;
        assert_eq!(gj::get(&out, "properties.x.enum.#").int(), 2);
    }
}
