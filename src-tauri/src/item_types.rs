//! Item types — the framework's typed inventory vocabulary.
//!
//! `item_types.json` in the agent sandbox (`agent_data/item_types.json`)
//! declares what an inventory item can be:
//!
//! ```json
//! { "types": [
//!   { "id": "toy", "name": "Toy", "description": "…", "tags": ["device", "quiet"],
//!     "metadata": [ { "id": "size", "label": "Size", "type": "number", "unit": "cm",
//!                     "required": true, "min": 0, "max": 100, "default": 10 } ] },
//!   { "id": "plug", "parent": "toy", "tags": ["insertable"],
//!     "metadata": [ { "id": "vibrates", "type": "bool", "default": false } ] } ] }
//! ```
//!
//! (a bare array is accepted too)
//!
//! A type names its optional parent, its tags — the categories an item
//! of the type can carry — and its metadata fields (`number`, `string`
//! or `bool`, with an optional unit, range, default and `required`). A
//! child inherits its parent's tags and fields. `other` always exists:
//! the implicit, untyped catch-all — it declares nothing, so an `other`
//! item carries whatever tags and metadata it is given (scalar values).
//! Whatever the type, every item has a name and a description.
//!
//! Loading is tolerant — the file is the framework author's, but a broken
//! one must not take the inventory down. Whatever parses is used and
//! every problem is reported in [`TypesDoc::problems`]: the validators
//! show them to the author, the app carries on.
//!
//! Items are fitted to the vocabulary by [`fit_item`] — strictly from
//! the UI (a problem is an error), leniently on import (unknown things
//! are dropped or coerced, and reported).

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, Value};

/// The types file's sandbox path.
pub const TYPES_FILE: &str = "item_types.json";

/// The implicit type's id — reserved, always present, never declared.
pub const OTHER: &str = "other";

const KINDS: [&str; 3] = ["number", "string", "bool"];

// ============================================================================
// Resolved vocabulary
// ============================================================================

/// One metadata field of an item type.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct MetaField {
    pub id: String,
    /// Human label (defaults to the id).
    pub label: String,
    /// `number`, `string` or `bool`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Display unit of a number (`cm`, `min`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

/// An item type with its inheritance applied: `tags` and `metadata` are
/// the type's own plus everything its parent chain passes down.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ItemType {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub tags: Vec<String>,
    pub metadata: Vec<MetaField>,
}

/// The parsed vocabulary: resolved types (implicit `other` last) plus
/// what was wrong with the file.
#[derive(Clone, Debug)]
pub struct TypesDoc {
    pub types: Vec<ItemType>,
    pub problems: Vec<String>,
}

impl TypesDoc {
    fn only_other(problems: Vec<String>) -> Self {
        Self {
            types: vec![other_type()],
            problems,
        }
    }

    /// The vocabulary a sandbox declares. A missing file is the bare
    /// `other` type — not a problem (a framework may leave its items
    /// untyped, and `other` holds whatever an item brings).
    pub fn load(agent_dir: &Path) -> Self {
        match std::fs::read_to_string(agent_dir.join(TYPES_FILE)) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::only_other(Vec::new()),
        }
    }

    /// Parse the types file's text.
    pub fn parse(text: &str) -> Self {
        let root: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                return Self::only_other(vec![format!("{TYPES_FILE} is not valid JSON: {e}")])
            }
        };
        let entries: Vec<Value> = match &root {
            Value::Array(entries) => entries.clone(),
            Value::Object(map) => match map.get("types") {
                Some(Value::Array(entries)) => entries.clone(),
                Some(other) => {
                    return Self::only_other(vec![format!(
                        "{TYPES_FILE}: `types` must be an array, found {}",
                        kind_name(other)
                    )])
                }
                None => {
                    return Self::only_other(vec![format!(
                        "{TYPES_FILE}: expected a `types` array (or a bare array of types)"
                    )])
                }
            },
            other => {
                return Self::only_other(vec![format!(
                    "{TYPES_FILE}: expected an object with a `types` array, found {}",
                    kind_name(other)
                )])
            }
        };
        Self::from_entries(&entries)
    }

    fn from_entries(entries: &[Value]) -> Self {
        let mut problems = Vec::new();
        let mut raws: Vec<RawType> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for (n, entry) in entries.iter().enumerate() {
            let raw: RawType = match serde_json::from_value(entry.clone()) {
                Ok(raw) => raw,
                Err(e) => {
                    problems.push(format!(
                        "{TYPES_FILE}: type #{} is not a type definition: {e}",
                        n + 1
                    ));
                    continue;
                }
            };
            let id = raw.id.trim().to_string();
            if id.is_empty() {
                problems.push(format!("{TYPES_FILE}: type #{} has no `id`", n + 1));
                continue;
            }
            if id == OTHER {
                problems.push(format!(
                    "{TYPES_FILE}: type `{OTHER}` is implicit (every item can be `other`) — \
                     it cannot be declared"
                ));
                continue;
            }
            if index.contains_key(&id) {
                problems.push(format!(
                    "{TYPES_FILE}: type `{id}` is declared twice — keeping the first"
                ));
                continue;
            }
            let fields = validate_fields(&id, &raw.metadata, &mut problems);
            index.insert(id.clone(), raws.len());
            raws.push(RawType { id, fields, ..raw });
        }

        // Parent links: unknown parents and cycles are reported and cut,
        // which leaves a forest.
        let mut parent: Vec<Option<usize>> = Vec::with_capacity(raws.len());
        for (i, raw) in raws.iter().enumerate() {
            let link = match raw.parent.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                Some(p) if p == raw.id => {
                    problems.push(format!(
                        "{TYPES_FILE}: type `{}` is its own parent — ignored",
                        raw.id
                    ));
                    None
                }
                Some(p) => match index.get(p) {
                    Some(&target) if target != i => Some(target),
                    _ => {
                        problems.push(format!(
                            "{TYPES_FILE}: type `{}`: parent `{p}` is not a type — ignored",
                            raw.id
                        ));
                        None
                    }
                },
                None => None,
            };
            parent.push(link);
        }
        for start in 0..raws.len() {
            let mut seen = vec![start];
            let mut cur = start;
            while let Some(p) = parent[cur] {
                if seen.contains(&p) {
                    problems.push(format!(
                        "{TYPES_FILE}: type `{}`: the `parent` chain forms a cycle at `{}` — \
                         the link is ignored",
                        raws[cur].id, raws[p].id
                    ));
                    parent[cur] = None;
                    break;
                }
                seen.push(p);
                cur = p;
            }
        }

        let mut memo: Vec<Option<ItemType>> = vec![None; raws.len()];
        let mut types: Vec<ItemType> = (0..raws.len())
            .map(|i| resolve_type(i, &raws, &parent, &mut memo))
            .collect();
        types.push(other_type());
        Self { types, problems }
    }

    pub fn get(&self, id: &str) -> Option<&ItemType> {
        self.types.iter().find(|t| t.id == id)
    }

    /// The resolved types as the JSON `inventory_types` and
    /// `tm:data.itemTypes()` hand out.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(&self.types).unwrap_or(Value::Null)
    }
}

fn other_type() -> ItemType {
    ItemType {
        id: OTHER.to_string(),
        name: "Other".to_string(),
        description: String::new(),
        parent: None,
        tags: Vec::new(),
        metadata: Vec::new(),
    }
}

/// An item type as the file declares it (inheritance not applied).
#[derive(serde::Deserialize, Clone)]
struct RawType {
    // Defaults so a type without one is reported as "has no `id`"
    // rather than as an unreadable definition.
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    metadata: Vec<Value>,
    /// Set while parsing: `metadata` validated field by field.
    #[serde(skip)]
    fields: Vec<MetaField>,
}

#[derive(serde::Deserialize)]
struct RawField {
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
    #[serde(default)]
    default: Option<Value>,
}

/// A type's metadata fields, validated one by one: a bad field is
/// reported and skipped, the rest of the type stands.
fn validate_fields(type_id: &str, fields: &[Value], problems: &mut Vec<String>) -> Vec<MetaField> {
    let mut out: Vec<MetaField> = Vec::new();
    for (n, entry) in fields.iter().enumerate() {
        let raw: RawField = match serde_json::from_value(entry.clone()) {
            Ok(raw) => raw,
            Err(e) => {
                problems.push(format!(
                    "{TYPES_FILE}: metadata field #{} of type `{type_id}` is not a field: {e}",
                    n + 1
                ));
                continue;
            }
        };
        let id = raw.id.trim().to_string();
        if id.is_empty() {
            problems.push(format!(
                "{TYPES_FILE}: metadata field #{} of type `{type_id}` has no `id`",
                n + 1
            ));
            continue;
        }
        let kind = raw.kind.trim().to_ascii_lowercase();
        if !KINDS.contains(&kind.as_str()) {
            problems.push(format!(
                "{TYPES_FILE}: metadata field `{id}` of type `{type_id}`: `type` must be \
                 number, string or bool (found `{kind}`) — field skipped"
            ));
            continue;
        }
        if out.iter().any(|f| f.id == id) {
            problems.push(format!(
                "{TYPES_FILE}: metadata field `{id}` of type `{type_id}` is declared twice — \
                 keeping the first"
            ));
            continue;
        }
        let default = match raw.default {
            Some(v) if !v.is_null() => match coerce(&v, &kind) {
                Some(v) => Some(v),
                None => {
                    problems.push(format!(
                        "{TYPES_FILE}: metadata field `{id}` of type `{type_id}`: default {v} \
                         is not a {kind} — ignored"
                    ));
                    None
                }
            },
            _ => None,
        };
        let (min, max) = (
            raw.min.filter(|n| n.is_finite()),
            raw.max.filter(|n| n.is_finite()),
        );
        if let (Some(a), Some(b)) = (min, max) {
            if a > b {
                problems.push(format!(
                    "{TYPES_FILE}: metadata field `{id}` of type `{type_id}`: min {a} is \
                     above max {b}"
                ));
            }
        }
        out.push(MetaField {
            label: raw
                .label
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| id.clone()),
            id,
            kind,
            unit: raw.unit.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()),
            required: raw.required,
            min,
            max,
            default,
        });
    }
    out
}

/// Flatten one type onto its parent chain (memoised — a parent is
/// resolved once however many children it has). The type's own tags come
/// first, then the inherited ones not already there; inherited fields
/// lead, and a field the type redefines keeps the inherited slot with the
/// new definition.
fn resolve_type(
    i: usize,
    raws: &[RawType],
    parent: &[Option<usize>],
    memo: &mut [Option<ItemType>],
) -> ItemType {
    if let Some(done) = &memo[i] {
        return done.clone();
    }
    // Mark before recursing: the cycle cut leaves a forest, and this
    // keeps a bug in that cut from recursing forever.
    memo[i] = Some(other_type());
    let raw = &raws[i];
    let mut tags: Vec<String> = Vec::new();
    for tag in &raw.tags {
        let tag = tag.trim();
        if !tag.is_empty() && !tags.iter().any(|t| t == tag) {
            tags.push(tag.to_string());
        }
    }
    let mut metadata: Vec<MetaField> = Vec::new();
    if let Some(p) = parent[i] {
        let inherited = resolve_type(p, raws, parent, memo);
        for tag in inherited.tags {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        metadata = inherited.metadata;
    }
    for field in &raw.fields {
        match metadata.iter_mut().find(|f| f.id == field.id) {
            Some(slot) => *slot = field.clone(),
            None => metadata.push(field.clone()),
        }
    }
    let resolved = ItemType {
        id: raw.id.clone(),
        name: raw
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&raw.id)
            .to_string(),
        description: raw.description.as_deref().map(str::trim).unwrap_or("").to_string(),
        parent: parent[i].map(|p| raws[p].id.clone()),
        tags,
        metadata,
    };
    memo[i] = Some(resolved.clone());
    resolved
}

// ============================================================================
// Fitting items to the vocabulary
// ============================================================================

/// An item as submitted — no id, no timestamps.
#[derive(serde::Deserialize, Clone, Debug)]
pub struct ItemInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type", default = "default_type")]
    pub item_type: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

fn default_type() -> String {
    OTHER.to_string()
}

/// An item fitted to its type: tags in the type's vocabulary, `meta`
/// keyed by the type's fields in their order, every value of its kind.
#[derive(Clone, Debug, PartialEq)]
pub struct Fitted {
    pub name: String,
    pub description: String,
    pub item_type: String,
    pub tags: Vec<String>,
    pub meta: Map<String, Value>,
}

/// Fit an item to the vocabulary. The returned problems are what was
/// wrong with the input as measured against its type: a strict caller
/// (the UI) gets `None` when there are any; a lenient one (import) gets
/// the fitted item, which has dropped or coerced whatever each problem
/// names.
///
/// A name is the one thing leniency cannot supply: an item without one
/// comes back `None` in both modes.
pub fn fit_item(input: &ItemInput, types: &TypesDoc, lenient: bool) -> (Option<Fitted>, Vec<String>) {
    let mut problems = Vec::new();
    let name = input.name.trim();
    if name.is_empty() {
        return (None, vec!["the item has no name".to_string()]);
    }
    let asked = input.item_type.trim();
    let item_type = match (!asked.is_empty()).then(|| types.get(asked)).flatten() {
        Some(t) => t,
        None => {
            problems.push(format!(
            "type `{asked}` is not an item type — stored as `{OTHER}`"
        ));
            types.get(OTHER).expect("the vocabulary always has `other`")
        }
    };

    // `other` declares nothing, so nothing is measured against it: an
    // `other` item keeps the tags and metadata it is given.
    let free = item_type.id == OTHER;
    let mut tags: Vec<String> = Vec::new();
    for tag in &input.tags {
        let tag = tag.trim();
        if tag.is_empty() || tags.iter().any(|t| t == tag) {
            continue;
        }
        if free || item_type.tags.iter().any(|t| t == tag) {
            tags.push(tag.to_string());
        } else {
            problems.push(format!("tag `{tag}` is not a tag of type `{}`", item_type.id));
        }
    }

    let mut meta = Map::new();
    if free {
        for (key, value) in &input.meta {
            match value {
                Value::Null => {}
                Value::Number(_) | Value::String(_) | Value::Bool(_) => {
                    meta.insert(key.clone(), value.clone());
                }
                _ => problems.push(format!(
                    "`{key}` must be a number, string or bool, got {}",
                    kind_name(value)
                )),
            }
        }
        return finish(name, input, item_type, tags, meta, problems, lenient);
    }
    for field in &item_type.metadata {
        let value = match input.meta.get(&field.id).filter(|v| !v.is_null()) {
            Some(v) => fit_value(v, field, &mut problems),
            None => {
                if !field.required {
                    continue;
                }
                problems.push(format!("`{}` is required", field.id));
                field.default.clone().unwrap_or_else(|| zero(&field.kind))
            }
        };
        meta.insert(field.id.clone(), value);
    }
    for key in input.meta.keys() {
        if !item_type.metadata.iter().any(|f| &f.id == key) {
            problems.push(format!("`{key}` is not a field of type `{}`", item_type.id));
        }
    }

    finish(name, input, item_type, tags, meta, problems, lenient)
}

/// The end of [`fit_item`] both item shapes share.
fn finish(
    name: &str,
    input: &ItemInput,
    item_type: &ItemType,
    tags: Vec<String>,
    meta: Map<String, Value>,
    problems: Vec<String>,
    lenient: bool,
) -> (Option<Fitted>, Vec<String>) {
    if !lenient && !problems.is_empty() {
        return (None, problems);
    }
    (
        Some(Fitted {
            name: name.to_string(),
            description: input.description.trim().to_string(),
            item_type: item_type.id.clone(),
            tags,
            meta,
        }),
        problems,
    )
}

/// Fit one metadata value to its field. A value of the field's kind (a
/// number inside its range) passes as is; anything else is coerced,
/// clamped or replaced by the default — and every change is reported.
fn fit_value(v: &Value, field: &MetaField, problems: &mut Vec<String>) -> Value {
    if field.kind == "number" {
        let parsed = match v {
            Value::Number(n) => Some(n.as_f64()),
            Value::String(s) => Some(s.trim().parse::<f64>().ok()),
            _ => None,
        }
        .flatten()
        .filter(|x| x.is_finite());
        return match parsed {
            Some(x) if in_range(x, field) => {
                if matches!(v, Value::String(_)) {
                    problems.push(format!(
                        "`{}` must be a number — read {} from {v}",
                        field.id,
                        num_text(x)
                    ));
                }
                number(x)
            }
            Some(x) => {
                problems.push(format!(
                    "`{}` must be {} (got {v})",
                    field.id,
                    range_text(field.min, field.max)
                ));
                number(clamp(x, field.min, field.max))
            }
            None => {
                problems.push(format!(
                    "`{}` must be a number, got {} — set to its default",
                    field.id,
                    kind_name(v)
                ));
                field.default.clone().unwrap_or_else(|| number(0.0))
            }
        };
    }
    let exact = matches!(
        (field.kind.as_str(), v),
        ("string", Value::String(_)) | ("bool", Value::Bool(_))
    );
    if exact {
        return v.clone();
    }
    match coerce(v, &field.kind) {
        Some(coerced) => {
            problems.push(format!(
                "`{}` must be a {} — read {coerced} from {v}",
                field.id, field.kind
            ));
            coerced
        }
        None => {
            problems.push(format!(
                "`{}` must be a {}, got {} — set to its default",
                field.id,
                field.kind,
                kind_name(v)
            ));
            field.default.clone().unwrap_or_else(|| zero(&field.kind))
        }
    }
}

/// Coerce a JSON value to a field kind, or `None` when it does not read
/// as one: a numeric string is a number, a `true`/`false` (or `yes`/`no`,
/// `1`/`0`) string is a bool, any scalar is its string form.
fn coerce(v: &Value, kind: &str) -> Option<Value> {
    match kind {
        "number" => match v {
            Value::Number(n) => n.as_f64().filter(|x| x.is_finite()).map(number),
            Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()).map(number),
            _ => None,
        },
        "bool" => match v {
            Value::Bool(b) => Some(Value::Bool(*b)),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some(Value::Bool(true)),
                "false" | "no" | "0" => Some(Value::Bool(false)),
                _ => None,
            },
            _ => None,
        },
        _ => match v {
            Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(Value::String(text_of(v))),
            _ => None,
        },
    }
}

/// A finite number as JSON: whole numbers stay integers (`8`, not `8.0`).
fn number(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        Value::from(x as i64)
    } else {
        Value::from(x)
    }
}

fn zero(kind: &str) -> Value {
    match kind {
        "number" => Value::from(0),
        "bool" => Value::Bool(false),
        _ => Value::String(String::new()),
    }
}

fn in_range(x: f64, field: &MetaField) -> bool {
    field.min.map_or(true, |min| x >= min) && field.max.map_or(true, |max| x <= max)
}

fn clamp(x: f64, min: Option<f64>, max: Option<f64>) -> f64 {
    x.max(min.unwrap_or(f64::NEG_INFINITY)).min(max.unwrap_or(f64::INFINITY))
}

fn num_text(x: f64) -> String {
    number(x).to_string()
}

fn range_text(min: Option<f64>, max: Option<f64>) -> String {
    match (min, max) {
        (Some(a), Some(b)) => format!("between {} and {}", num_text(a), num_text(b)),
        (Some(a), None) => format!("at least {}", num_text(a)),
        (None, Some(b)) => format!("at most {}", num_text(b)),
        (None, None) => "a finite number".to_string(),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn kind_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOC: &str = r#"{
        "types": [
            { "id": "toy", "name": "Toy", "description": "anything playable",
              "tags": ["device", "quiet"],
              "metadata": [
                { "id": "size", "label": "Size", "type": "number", "unit": "cm",
                  "required": true, "min": 0, "max": 100, "default": 10 },
                { "id": "color", "type": "string" },
                { "id": "note", "type": "string" }
              ] },
            { "id": "plug", "parent": "toy", "tags": ["insertable", "device"],
              "metadata": [
                { "id": "vibrates", "type": "bool", "default": false },
                { "id": "note", "type": "bool" }
              ] }
        ]
    }"#;

    fn input(name: &str, item_type: &str, tags: &[&str], meta: Value) -> ItemInput {
        ItemInput {
            name: name.into(),
            description: String::new(),
            item_type: item_type.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            meta: meta.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn missing_file_is_the_bare_other_type() {
        let dir = tempfile::tempdir().unwrap();
        let doc = TypesDoc::load(dir.path());
        assert!(doc.problems.is_empty());
        assert_eq!(doc.types.len(), 1);
        assert_eq!(doc.types[0].id, OTHER);
        assert_eq!(doc.types[0].name, "Other");
        assert!(doc.types[0].tags.is_empty() && doc.types[0].metadata.is_empty());
    }

    #[test]
    fn inheritance_flattens_tags_and_fields() {
        let doc = TypesDoc::parse(DOC);
        assert!(doc.problems.is_empty(), "{:?}", doc.problems);
        assert_eq!(
            doc.types.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["toy", "plug", "other"]
        );
        let toy = doc.get("toy").unwrap();
        assert_eq!(toy.tags, vec!["device", "quiet"]);
        assert_eq!(
            toy.metadata.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            vec!["size", "color", "note"]
        );
        assert_eq!(toy.metadata[0].label, "Size");
        assert_eq!(toy.metadata[0].unit.as_deref(), Some("cm"));
        assert!(toy.metadata[0].required);
        assert_eq!((toy.metadata[0].min, toy.metadata[0].max), (Some(0.0), Some(100.0)));
        assert_eq!(toy.metadata[0].default, Some(json!(10)));
        assert_eq!(toy.description, "anything playable");
        // The label defaults to the id.
        assert_eq!(toy.metadata[1].label, "color");

        let plug = doc.get("plug").unwrap();
        assert_eq!(plug.parent.as_deref(), Some("toy"));
        // Own tags first, the inherited ones after, no duplicates.
        assert_eq!(plug.tags, vec!["insertable", "device", "quiet"]);
        // Inherited fields lead; a redefined field keeps its slot.
        let fields: Vec<(&str, &str)> = plug
            .metadata
            .iter()
            .map(|f| (f.id.as_str(), f.kind.as_str()))
            .collect();
        assert_eq!(
            fields,
            vec![("size", "number"), ("color", "string"), ("note", "bool"), ("vibrates", "bool")]
        );

        // The JSON the UI and scripts see.
        let v = doc.to_json();
        assert_eq!(v[1]["metadata"][0]["unit"], "cm");
        assert!(v[0].get("parent").is_none());
    }

    #[test]
    fn a_bare_array_is_accepted() {
        let doc = TypesDoc::parse(r#"[ { "id": "rope", "tags": ["soft", " soft ", ""] } ]"#);
        assert!(doc.problems.is_empty(), "{:?}", doc.problems);
        // The name defaults to the id; blank and duplicate tags are dropped.
        assert_eq!(doc.get("rope").unwrap().name, "rope");
        assert_eq!(doc.get("rope").unwrap().tags, vec!["soft"]);
    }

    #[test]
    fn problems_are_reported_not_fatal() {
        let doc = TypesDoc::parse(r#"{
            "types": [
                { "id": "a", "parent": "ghost" },
                { "id": "a" },
                { "id": "other", "tags": ["nope"] },
                { "name": "no id" },
                { "id": "b", "parent": "c", "metadata": [
                    { "id": "x", "type": "colour" },
                    { "id": "q" },
                    { "type": "number" },
                    { "id": "y", "type": "number" },
                    { "id": "y", "type": "number" },
                    { "id": "z", "type": "number", "default": "wide" },
                    { "id": "w", "type": "bool", "default": "true" },
                    { "id": "r", "type": "number", "min": 5, "max": 2 }
                ] },
                { "id": "c", "parent": "b" },
                { "id": "self", "parent": "self" },
                "nonsense"
            ]
        }"#);
        let joined = doc.problems.join("\n");
        for want in [
            "parent `ghost` is not a type",
            "`a` is declared twice",
            "`other` is implicit",
            "type #4 has no `id`",
            "`type` must be number, string or bool",
            "has no `id`",
            "`y` of type `b` is declared twice",
            "default \"wide\" is not a number",
            "is above max",
            "cycle at `b`",
            "is its own parent",
            "is not a type definition",
        ] {
            assert!(joined.contains(want), "missing `{want}` in:\n{joined}");
        }
        assert_eq!(
            doc.types.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c", "self", "other"]
        );
        // The cycle is cut at the link that closes it, so both resolve.
        let b = doc.get("b").unwrap();
        assert_eq!(b.parent.as_deref(), Some("c"));
        assert!(doc.get("c").unwrap().parent.is_none());
        assert_eq!(
            b.metadata.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            vec!["y", "z", "w", "r"]
        );
        assert_eq!(b.metadata[2].default, Some(json!(true)));

        assert!(TypesDoc::parse("{ not json").problems[0].contains("not valid JSON"));
        assert!(TypesDoc::parse(r#"{"types": 4}"#).problems[0].contains("must be an array"));
        assert!(TypesDoc::parse("{}").problems[0].contains("`types` array"));
        assert!(TypesDoc::parse("7").problems[0].contains("expected an object"));
    }

    #[test]
    fn strict_fit_accepts_a_well_formed_item() {
        let doc = TypesDoc::parse(DOC);
        let (fitted, problems) = fit_item(
            &input(
                "  Small plug ",
                "plug",
                &["insertable", "quiet", "quiet", " "],
                json!({ "size": 8, "color": "black", "vibrates": true, "note": false }),
            ),
            &doc,
            false,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let fitted = fitted.unwrap();
        assert_eq!(fitted.name, "Small plug");
        assert_eq!(fitted.tags, vec!["insertable", "quiet"]);
        // Meta follows the type's field order; optional blanks stay out.
        assert_eq!(
            fitted.meta.keys().cloned().collect::<Vec<_>>(),
            vec!["size", "color", "note", "vibrates"]
        );
        assert_eq!(fitted.meta["size"], json!(8));
        assert_eq!(fitted.meta["note"], json!(false));
        assert_eq!(fitted.description, "");
    }

    #[test]
    fn strict_fit_refuses_every_mismatch() {
        let doc = TypesDoc::parse(DOC);
        let (fitted, problems) = fit_item(
            &input(
                "Plug",
                "plug",
                &["pink"],
                json!({ "vibrates": "true", "note": 3, "colour": "red" }),
            ),
            &doc,
            false,
        );
        assert!(fitted.is_none());
        let joined = problems.join("\n");
        for want in [
            "`size` is required",
            "tag `pink` is not a tag of type `plug`",
            "`vibrates` must be a bool",
            "`note` must be a bool",
            "`colour` is not a field of type `plug`",
        ] {
            assert!(joined.contains(want), "missing `{want}` in:\n{joined}");
        }

        let (_, problems) = fit_item(&input("Plug", "wand", &[], json!({})), &doc, false);
        assert!(problems.iter().any(|p| p.contains("`wand` is not an item type")));

        let (_, problems) = fit_item(&input("Plug", "plug", &[], json!({ "size": 500 })), &doc, false);
        assert!(problems.iter().any(|p| p.contains("must be between 0 and 100")), "{problems:?}");

        let (_, problems) = fit_item(&input("Plug", "plug", &[], json!({ "size": -1 })), &doc, false);
        assert!(problems.iter().any(|p| p.contains("must be between 0 and 100 (got -1)")), "{problems:?}");
        // Only one bound set: the one-sided wording.
        let half = TypesDoc::parse(
            r#"{ "types": [ { "id": "h", "metadata": [ { "id": "n", "type": "number", "min": 3 } ] } ] }"#,
        );
        let (_, problems) = fit_item(&input("X", "h", &[], json!({ "n": 1 })), &half, false);
        assert_eq!(problems, vec!["`n` must be at least 3 (got 1)".to_string()]);
        let (_, problems) = fit_item(&input("X", "h", &[], json!({ "n": "big" })), &half, false);
        assert!(problems[0].contains("must be a number, got a string"), "{problems:?}");
        let (_, problems) = fit_item(&input("X", "h", &[], json!({ "n": [1] })), &half, false);
        assert!(problems[0].contains("got an array"), "{problems:?}");

        let (_, problems) = fit_item(&input("Plug", "plug", &[], json!({ "size": "8" })), &doc, false);
        assert!(problems.iter().any(|p| p.contains("read 8 from \"8\"")), "{problems:?}");

        // An unnamed item is refused in both modes.
        assert!(fit_item(&input("  ", "other", &[], json!({})), &doc, false).0.is_none());
        assert!(fit_item(&input("  ", "other", &[], json!({})), &doc, true).0.is_none());
    }

    #[test]
    fn lenient_fit_repairs_and_reports() {
        let doc = TypesDoc::parse(DOC);
        let (fitted, problems) = fit_item(
            &input("Plug", "wand", &["pink", "insertable"], json!({ "size": 8 })),
            &doc,
            true,
        );
        let fitted = fitted.unwrap();
        // An unknown type falls back to other — and `other` keeps
        // whatever the item brought.
        assert_eq!(fitted.item_type, "other");
        assert_eq!(fitted.tags, vec!["pink", "insertable"]);
        assert_eq!(fitted.meta, json!({ "size": 8 }).as_object().unwrap().clone());
        assert_eq!(problems, vec!["type `wand` is not an item type — stored as `other`"]);

        // An `other` item is free-form in both modes, down to scalars only.
        let (fitted, _) = fit_item(
            &input("Odd", "other", &["x"], json!({ "a": 1, "b": "two", "c": true })),
            &doc,
            false,
        );
        let fitted = fitted.unwrap();
        assert_eq!(fitted.tags, vec!["x"]);
        assert_eq!(fitted.meta.len(), 3);
        let (fitted, problems) = fit_item(
            &input("Odd", "other", &[], json!({ "a": [1], "b": null })),
            &doc,
            false,
        );
        assert!(fitted.is_none());
        assert_eq!(problems, vec!["`a` must be a number, string or bool, got an array"]);
        let (fitted, _) = fit_item(
            &input("Odd", "other", &[], json!({ "a": [1], "b": null })),
            &doc,
            true,
        );
        assert!(fitted.unwrap().meta.is_empty());

        // Coercion and repair inside a known type.
        let (fitted, problems) = fit_item(
            &input(
                "Plug",
                "plug",
                &[],
                json!({ "size": "8.5", "vibrates": "true", "note": 3, "colour": "red" }),
            ),
            &doc,
            true,
        );
        let fitted = fitted.unwrap();
        assert_eq!(fitted.meta["size"], json!(8.5));
        assert_eq!(fitted.meta["vibrates"], json!(true));
        // Unreadable → the field's default (false for a bool).
        assert_eq!(fitted.meta["note"], json!(false));
        assert!(fitted.meta.get("colour").is_none());
        assert!(problems.iter().any(|p| p.contains("read 8.5 from \"8.5\"")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("`colour` is not a field")), "{problems:?}");

        // Missing required → the field's default; out of range → clamped.
        let (fitted, _) = fit_item(&input("Plug", "plug", &[], json!({ "size": 500 })), &doc, true);
        assert_eq!(fitted.unwrap().meta["size"], json!(100));
        let (fitted, _) = fit_item(&input("Toy", "toy", &[], json!({})), &doc, true);
        assert_eq!(fitted.unwrap().meta["size"], json!(10));
        // An unreadable number falls back to the default too.
        let (fitted, _) = fit_item(&input("Toy", "toy", &[], json!({ "size": "big" })), &doc, true);
        assert_eq!(fitted.unwrap().meta["size"], json!(10));
        // A string field read from a number.
        let (fitted, _) = fit_item(&input("Toy", "toy", &[], json!({ "size": 1, "color": 7 })), &doc, true);
        assert_eq!(fitted.unwrap().meta["color"], json!("7"));
    }
}
