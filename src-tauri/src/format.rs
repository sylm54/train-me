//! Feature-format v3 parser.
//!
//! The single canonical parser for the feature grammar: routines
//! (`routines/*.js`), habits (`habits/*.md`), task templates
//! (`tasks/*.js`), and store entries (`store/*.json`).
//!
//! Routines and tasks are JS scripts with a **comment front-matter**
//! block: the file's first line is exactly `/*---`, the block ends with
//! the first line that is exactly `---*/`, and the interior between them
//! is `key: value` front-matter (the same grammar habits use — see
//! [`parse_kv_block`]). Everything after the closing line is the raw JS
//! body, stored verbatim (byte-exact) and handed to the sandboxed script
//! runtime by the session runner; the Rust side never interprets it
//! beyond a regex scan for `.xml` script references ([`script_srcs_in_body`]).
//! The validator syntax-checks bodies with boa (parse-only, never
//! evaluated).
//!
//! Design constraints:
//!
//!   - **One parser, many consumers.** The validator (`validators.rs`),
//!     the scheduler, and the session runner all consume the
//!     typed structures produced here. Nothing else should re-parse
//!     these files — the v1 lesson was three bespoke frontend parsers
//!     drifted from their validator mirrors.
//!   - **Pure.** No filesystem access: existence checks for referenced
//!     XML scripts / task templates live in the validator, which has the
//!     agent dir. Everything here works on strings, which also keeps the
//!     unit tests trivial.
//!   - **Lenient parse, strict diagnostics.** A file with errors still
//!     yields a best-effort value plus a `Vec<Diag>`; the caller decides
//!     what to do. Diagnostics carry 1-based line numbers so the agent
//!     can jump straight to the offending line.
//!   - **LLM-friendly grammar.** The primary author is the agent, so the
//!     front-matter accepts what models reliably produce — plain
//!     scalars, dotted keys (`success.delta: 15`), and inline JSON — and
//!     rejects what they malform with actionable messages.
//!
//! Front-matter is NOT full YAML: no block nesting, no anchors, no
//! multi-line strings. That is deliberate; `FORMAT.md` §2.1 is the
//! contract.

use serde::ser::SerializeMap as _;
use serde::{Deserialize, Serialize};

// ============================================================================
// Diagnostics
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// One problem found while parsing. Mirrors `validators::Problem` plus a
/// 1-based line number into the source file when known.
#[derive(Clone, Debug)]
pub struct Diag {
    pub severity: Severity,
    pub message: String,
    pub fix: Option<String>,
    pub line: Option<usize>,
}

fn error_at(line: Option<usize>, message: impl Into<String>) -> Diag {
    Diag {
        severity: Severity::Error,
        message: message.into(),
        fix: None,
        line,
    }
}

fn warn_at(line: Option<usize>, message: impl Into<String>) -> Diag {
    Diag {
        severity: Severity::Warning,
        message: message.into(),
        fix: None,
        line,
    }
}

// ============================================================================
// Value tree + front-matter parsing
// ============================================================================

/// A parsed front-matter / feature-config value. Order-preserving so
/// diagnostics can reference keys in source order.
#[derive(Clone, Debug, PartialEq)]
pub enum FValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<FValue>),
    Map(FMap),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FMap {
    entries: Vec<(String, FValue)>,
}

impl FMap {
    pub fn get(&self, key: &str) -> Option<&FValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, key: &str) -> Option<&mut FValue> {
        self.entries
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    /// Take `key` out of the map (used for cross-cutting keys like `when`
    /// that are handled before per-type validation).
    pub fn remove(&mut self, key: &str) -> Option<FValue> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(pos).1)
    }
    /// Insert without a duplicate check (caller must have checked).
    fn insert(&mut self, key: &str, value: FValue) {
        self.entries.push((key.to_string(), value));
    }
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(k, _)| k)
    }
}

impl Serialize for FMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FValue::Map(FMap {
            entries: self.entries.clone(),
        })
        .serialize(serializer)
    }
}

impl Serialize for FValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            FValue::Str(s) => serializer.serialize_str(s),
            FValue::Int(i) => serializer.serialize_i64(*i),
            FValue::Float(f) => serializer.serialize_f64(*f),
            FValue::Bool(b) => serializer.serialize_bool(*b),
            FValue::List(items) => items.serialize(serializer),
            FValue::Map(map) => {
                let mut m = serializer.serialize_map(Some(map.entries.len()))?;
                for (k, v) in &map.entries {
                    m.serialize_entry(k, v)?;
                }
                m.end()
            }
        }
    }
}

/// Extract the front-matter block, if the file starts with one.
/// Returns `(frontmatter text, body)`. A front-matter that never closes
/// is treated as absent (mirrors the v1 parser's behavior).
pub fn split_frontmatter(content: &str) -> (Option<String>, String) {
    let first_line = content.lines().next().unwrap_or("");
    if first_line.trim() != "---" {
        return (None, content.to_string());
    }
    let after_open = &content[content.find('\n').map(|i| i + 1).unwrap_or(content.len())..];
    let mut cursor = 0usize;
    for line in after_open.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let fm = after_open[..cursor].to_string();
            let rest = &after_open[cursor..];
            let body = rest[rest.find('\n').map(|i| i + 1).unwrap_or(rest.len())..].to_string();
            return (Some(fm), body);
        }
        cursor += line.len();
    }
    (None, content.to_string())
}

/// Is `key` a valid bare or dotted key? `a`, `minHz`, `success.type`.
fn valid_key(key: &str) -> bool {
    let seg_ok = |s: &str| {
        let mut chars = s.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    !key.is_empty() && key.split('.').all(seg_ok)
}

/// Parse one `key: value` line into `(dotted key, raw value string)`.
fn parse_kv_line(line: &str) -> Result<(String, String), String> {
    let Some((key, value)) = line.split_once(':') else {
        return Err("expected `key: value`".to_string());
    };
    let key = key.trim();
    if !valid_key(key) {
        return Err(format!(
            "invalid key `{key}` — use lowercase words, optionally dotted (e.g. `limit.daily`)"
        ));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("`{key}` has an empty value"));
    }
    Ok((key.to_string(), value.to_string()))
}

/// Parse a scalar (non-JSON) value: bool → int → float → (quoted) string.
fn parse_scalar(raw: &str) -> FValue {
    let t = raw.trim();
    if t == "true" {
        return FValue::Bool(true);
    }
    if t == "false" {
        return FValue::Bool(false);
    }
    if let Ok(i) = t.parse::<i64>() {
        return FValue::Int(i);
    }
    if let Ok(f) = t.parse::<f64>() {
        if f.is_finite() {
            return FValue::Float(f);
        }
    }
    let stripped = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')));
    FValue::Str(stripped.unwrap_or(t).to_string())
}

/// Convert an inline-JSON value (from `{ ... }` / `[ ... ]` front-matter
/// values, or a whole `store/*.json` file) into an `FValue`.
pub fn json_to_fvalue(v: serde_json::Value) -> FValue {
    match v {
        serde_json::Value::Null => FValue::Str(String::new()),
        serde_json::Value::Bool(b) => FValue::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                FValue::Int(i)
            } else {
                FValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => FValue::Str(s),
        serde_json::Value::Array(items) => {
            FValue::List(items.into_iter().map(json_to_fvalue).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = FMap::default();
            for (k, val) in obj {
                map.insert(&k, json_to_fvalue(val));
            }
            FValue::Map(map)
        }
    }
}

/// Parse a block of `key: value` lines (front-matter or feature-block
/// config) into a map. `first_line` is the 1-based file line of the
/// first line in `text`, so diagnostics point at real lines.
///
/// Lines that fail to parse produce an error diag; the rest of the block
/// still parses (best-effort).
pub fn parse_kv_block(text: &str, first_line: usize) -> (FMap, Vec<Diag>) {
    let mut map = FMap::default();
    let mut diags = Vec::new();

    for (i, raw) in text.lines().enumerate() {
        let line_no = first_line + i;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value_raw) = match parse_kv_line(line) {
            Ok(kv) => kv,
            Err(msg) => {
                diags.push(error_at(Some(line_no), msg));
                continue;
            }
        };
        let value = if value_raw.starts_with('{') || value_raw.starts_with('[') {
            match serde_json::from_str::<serde_json::Value>(&value_raw) {
                Ok(json) => json_to_fvalue(json),
                Err(e) => {
                    diags.push(error_at(
                        Some(line_no),
                        format!("`{key}`: invalid JSON value: {e}"),
                    ));
                    continue;
                }
            }
        } else {
            parse_scalar(&value_raw)
        };
        if let Err(msg) = insert_dotted(&mut map, &key, value) {
            diags.push(error_at(Some(line_no), msg));
        }
    }
    (map, diags)
}

/// Insert `key` (possibly dotted) into `map`, creating intermediate maps.
/// Errors on duplicates and on scalar/map conflicts along the path.
fn insert_dotted(map: &mut FMap, key: &str, value: FValue) -> Result<(), String> {
    let segs: Vec<&str> = key.split('.').collect();
    let (last, parents) = segs.split_last().expect("valid_key guarantees non-empty");
    let mut cur = map;
    for seg in parents {
        if !cur.has(seg) {
            cur.insert(seg, FValue::Map(FMap::default()));
        }
        match cur.get_mut(seg) {
            Some(FValue::Map(m)) => cur = m,
            Some(_) => {
                return Err(format!(
                    "`{key}` conflicts: `{seg}` is already a plain value"
                ))
            }
            None => unreachable!("inserted above"),
        }
    }
    if cur.has(last) {
        return Err(format!("`{key}` is set more than once"));
    }
    cur.insert(last, value);
    Ok(())
}

// ============================================================================
// Typed field extraction helpers
// ============================================================================

fn get_str(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<String> {
    match map.get(key) {
        Some(FValue::Str(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(FValue::Str(_)) => {
            diags.push(error_at(None, format!("{ctx}: `{key}` must not be empty")));
            None
        }
        Some(_) => {
            diags.push(error_at(None, format!("{ctx}: `{key}` must be a string")));
            None
        }
        None => None,
    }
}

fn get_int(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<i64> {
    match map.get(key) {
        Some(FValue::Int(i)) => Some(*i),
        Some(_) => {
            diags.push(error_at(None, format!("{ctx}: `{key}` must be an integer")));
            None
        }
        None => None,
    }
}

/// Durations are strings with a unit (`30s`, `15m`, `4h`, `2d`).
pub fn parse_duration(raw: &str) -> Result<u64, String> {
    let t = raw.trim();
    let Some(digits) = t.strip_suffix(['s', 'm', 'h', 'd']) else {
        return Err("duration must be an integer plus a unit (s, m, h, d), e.g. `15m`".to_string());
    };
    let n: u64 = digits.parse().map_err(|_| {
        "duration must be an integer plus a unit (s, m, h, d), e.g. `15m`".to_string()
    })?;
    let mult = match t.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => unreachable!("strip_suffix guarantees a unit"),
    };
    n.checked_mul(mult)
        .ok_or_else(|| "duration is out of range".to_string())
}

fn get_duration(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<u64> {
    let raw = get_str(map, key, ctx, diags)?;
    match parse_duration(&raw) {
        Ok(secs) => Some(secs),
        Err(msg) => {
            diags.push(error_at(None, format!("{ctx}: `{key}`: {msg}")));
            None
        }
    }
}

/// Required-field variants: absence is an error (the plain `get_*`
/// helpers stay silent when a key is missing, for optional fields).
fn req_str(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<String> {
    if !map.has(key) {
        diags.push(error_at(None, format!("{ctx}: `{key}` is required")));
        return None;
    }
    get_str(map, key, ctx, diags)
}

fn req_int(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<i64> {
    if !map.has(key) {
        diags.push(error_at(None, format!("{ctx}: `{key}` is required")));
        return None;
    }
    get_int(map, key, ctx, diags)
}

fn req_duration(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<u64> {
    if !map.has(key) {
        diags.push(error_at(None, format!("{ctx}: `{key}` is required")));
        return None;
    }
    get_duration(map, key, ctx, diags)
}

/// Validate a cron expression (5-field is normalized to 6). Returns the
/// error message on failure.
pub fn check_cron(expr: &str) -> Option<String> {
    use std::str::FromStr;
    let normalized = crate::validators::normalize_cron(expr);
    match cron::Schedule::from_str(&normalized) {
        Ok(_) => None,
        Err(_) => Some(format!(
            "invalid cron `{expr}` — use 5-field (min hour dom month dow, e.g. `0 8 * * *`), \
             6-field, or an @shorthand"
        )),
    }
}

fn get_cron(map: &FMap, key: &str, ctx: &str, diags: &mut Vec<Diag>) -> Option<String> {
    let raw = get_str(map, key, ctx, diags)?;
    if let Some(msg) = check_cron(&raw) {
        diags.push(error_at(None, format!("{ctx}: {msg}")));
        return None;
    }
    Some(raw)
}

/// Warn about keys in `map` that aren't in `known` (forward compatibility).
fn warn_unknown_keys(map: &FMap, known: &[&str], ctx: &str, diags: &mut Vec<Diag>) {
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            diags.push(warn_at(
                None,
                format!("{ctx}: unknown key `{key}` (ignored)"),
            ));
        }
    }
}

// ============================================================================
// Comment front-matter (.js routines & tasks)
// ============================================================================

/// Outcome of looking for a comment front-matter block in a `.js` feature
/// file (routines / tasks).
pub enum JsFrontmatter {
    /// The file does not start with a `/*---` line.
    Missing,
    /// The file starts with `/*---` but no `---*/` line ever closes it.
    Unterminated,
    /// A well-formed block: the `key: value` interior plus the verbatim JS
    /// body (everything after the `---*/` line).
    Block { fm: String, body: String },
}

/// Split a `routines/*.js` / `tasks/*.js` file into its comment
/// front-matter block and its raw JS body.
///
/// The rule (format v3): the file's **first line is exactly `/*---`**, the
/// block **ends with the first line that is exactly `---*/`**, and the
/// interior between the two is front-matter in the usual `key: value`
/// grammar ([`parse_kv_block`]). Everything after the closing line is the
/// JS body — returned **verbatim**: byte-exact, no trimming, no newline
/// normalization, so the runtime executes exactly what the author wrote.
/// "Exactly" means no surrounding whitespace: ` /*---` or `---*/ ` do not
/// count (a trailing `\r` from CRLF line endings is tolerated).
pub fn split_js_frontmatter(content: &str) -> JsFrontmatter {
    let mut lines = content.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return JsFrontmatter::Missing;
    };
    let first_bare = first.trim_end_matches('\n').trim_end_matches('\r');
    if first_bare != "/*---" {
        return JsFrontmatter::Missing;
    }
    let mut offset = first.len();
    for line in lines {
        let bare = line.trim_end_matches('\n').trim_end_matches('\r');
        if bare == "---*/" {
            let fm = content[first.len()..offset].to_string();
            let body = content[offset + line.len()..].to_string();
            return JsFrontmatter::Block { fm, body };
        }
        offset += line.len();
    }
    JsFrontmatter::Unterminated
}

/// 1-based file line of the first body line after a comment front-matter
/// block whose interior is `fm`: line 1 is `/*---`, the interior follows,
/// then the `---*/` line, then the body.
pub fn js_body_first_line(fm: &str) -> usize {
    fm.lines().count() + 3
}

/// Every quoted string in a JS body that ends in `.xml` — single or double
/// quotes. These are *prioritization hints* for the prerender queue (a
/// routine/task script plays these TTS scripts, so they render first), not
/// validated references: the body is arbitrary JS and the scan deliberately
/// over-approximates rather than parse it.
pub fn script_srcs_in_body(body: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        // A single- or double-quoted run of non-quote, non-newline
        // characters ending in `.xml`. (The regex crate has no
        // backreferences, so both quote kinds are matched by alternation
        // and the quotes are stripped from the match — safe, because the
        // matched content cannot contain either quote character.)
        regex::Regex::new(r#"("[^"\r\n]*\.xml")|('[^'\r\n]*\.xml')"#).expect("valid regex")
    });
    re.captures_iter(body)
        .filter_map(|c| c.get(1).or_else(|| c.get(2)))
        .map(|m| m.as_str().trim_matches(['\'', '"']).to_string())
        .collect()
}

// ============================================================================
// Actions
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Habits,
    Routines,
    Tasks,
    All,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeightedOutcome {
    pub weight: u64,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Action {
    Points { delta: i64 },
    Task { template: String },
    Script { src: String },
    Notification { text: String },
    Exemption { duration_secs: u64, scope: Scope },
    Roulette { outcomes: Vec<WeightedOutcome> },
    /// Wake the agent: the message becomes an invocation note in the working
    /// chat and a turn is queued (FIFO, single-flight). Opt-in self-alerting
    /// for framework authors — nothing wakes the agent unless a feature file
    /// asks for it.
    Agent { message: String },
    /// Start a program (`js/<name>.js`) fire-and-forget. Programs have no
    /// scheduling and no actions of their own — the run just starts
    /// (activity feature `program`, settle is log-only).
    Js { src: String },
}

const MAX_ROULETTE_DEPTH: usize = 3;

/// Parse `success` / `failure` / store `action`: a single action object
/// or an array of them.
fn get_actions(map: &FMap, key: &str, diags: &mut Vec<Diag>) -> Vec<Action> {
    let ctx = format!("`{key}`");
    match map.get(key) {
        None => Vec::new(),
        Some(v) => parse_actions(v, &ctx, 0, diags),
    }
}

fn parse_actions(v: &FValue, ctx: &str, depth: usize, diags: &mut Vec<Diag>) -> Vec<Action> {
    match v {
        FValue::Map(_) => match parse_action(v, ctx, depth, diags) {
            Some(a) => vec![a],
            None => Vec::new(),
        },
        FValue::List(items) => items
            .iter()
            .filter_map(|item| parse_action(item, ctx, depth, diags))
            .collect(),
        _ => {
            diags.push(error_at(
                None,
                format!("{ctx} must be an action object or an array of them"),
            ));
            Vec::new()
        }
    }
}

fn parse_action(v: &FValue, ctx: &str, depth: usize, diags: &mut Vec<Diag>) -> Option<Action> {
    let FValue::Map(map) = v else {
        diags.push(error_at(
            None,
            format!("{ctx} must be an action object with a `type`"),
        ));
        return None;
    };
    let typ = match map.get("type") {
        Some(FValue::Str(s)) => s.clone(),
        _ => {
            diags.push(error_at(
                None,
                format!("{ctx} is missing a string `type` (points, task, script, notification, exemption, roulette, agent, js)"),
            ));
            return None;
        }
    };
    let sub_ctx = format!("{ctx} ({typ})");
    match typ.as_str() {
        "points" => {
            let delta = req_int(map, "delta", &sub_ctx, diags)?;
            warn_unknown_keys(map, &["type", "delta"], &sub_ctx, diags);
            Some(Action::Points { delta })
        }
        "task" => {
            let template = req_str(map, "template", &sub_ctx, diags)?;
            if template.contains("..") {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: `template` must be a task name or `tasks/<name>.md` path"),
                ));
                return None;
            }
            warn_unknown_keys(map, &["type", "template"], &sub_ctx, diags);
            Some(Action::Task { template })
        }
        "script" => {
            let src = req_str(map, "src", &sub_ctx, diags)?;
            if !src.to_ascii_lowercase().ends_with(".xml") {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: `src` must point to a `.xml` TTS script"),
                ));
                return None;
            }
            warn_unknown_keys(map, &["type", "src"], &sub_ctx, diags);
            Some(Action::Script { src })
        }
        "notification" => {
            let text = req_str(map, "text", &sub_ctx, diags)?;
            warn_unknown_keys(map, &["type", "text"], &sub_ctx, diags);
            Some(Action::Notification { text })
        }
        "agent" => {
            let message = req_str(map, "message", &sub_ctx, diags)?;
            warn_unknown_keys(map, &["type", "message"], &sub_ctx, diags);
            Some(Action::Agent { message })
        }
        "js" => {
            let src = req_str(map, "src", &sub_ctx, diags)?;
            // Programs live at `js/<name>.js` (subdirs fine) — anything
            // else would blur the line against routines/tasks/scripts.
            if src.contains("..") || !src.starts_with("js/") || !src.to_ascii_lowercase().ends_with(".js") {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: `src` must be a `js/<name>.js` program path"),
                ));
                return None;
            }
            warn_unknown_keys(map, &["type", "src"], &sub_ctx, diags);
            Some(Action::Js { src })
        }
        "exemption" => {
            let duration_secs = req_duration(map, "duration", &sub_ctx, diags)?;
            let scope = match map.get("scope") {
                Some(FValue::Str(s)) => match s.as_str() {
                    "habits" => Scope::Habits,
                    "routines" => Scope::Routines,
                    "tasks" => Scope::Tasks,
                    "all" => Scope::All,
                    other => {
                        diags.push(error_at(
                            None,
                            format!(
                                "{sub_ctx}: `scope` must be habits, routines, tasks, or all (got `{other}`)"
                            ),
                        ));
                        return None;
                    }
                },
                _ => {
                    diags.push(error_at(
                        None,
                        format!("{sub_ctx}: `scope` is required (habits, routines, tasks, all)"),
                    ));
                    return None;
                }
            };
            warn_unknown_keys(map, &["type", "duration", "scope"], &sub_ctx, diags);
            Some(Action::Exemption {
                duration_secs,
                scope,
            })
        }
        "roulette" => {
            if depth >= MAX_ROULETTE_DEPTH {
                diags.push(error_at(
                    None,
                    format!(
                        "{sub_ctx}: roulette may not nest deeper than {MAX_ROULETTE_DEPTH} levels"
                    ),
                ));
                return None;
            }
            let Some(FValue::List(items)) = map.get("outcomes") else {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: `outcomes` must be an array of {{ weight, action }}"),
                ));
                return None;
            };
            if items.len() < 2 {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: roulette needs at least 2 outcomes"),
                ));
                return None;
            }
            let mut outcomes = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let item_ctx = format!("{sub_ctx} outcomes[{i}]");
                let FValue::Map(om) = item else {
                    diags.push(error_at(
                        None,
                        format!("{item_ctx} must be an object with `weight` and `action`"),
                    ));
                    continue;
                };
                let weight = match om.get("weight") {
                    Some(FValue::Int(w)) if *w >= 0 => *w as u64,
                    None => 1, // weight is optional, default 1
                    Some(_) => {
                        diags.push(error_at(
                            None,
                            format!("{item_ctx}: `weight` must be a non-negative integer"),
                        ));
                        continue;
                    }
                };
                let action = match om.get("action") {
                    Some(a) => match parse_action(a, &item_ctx, depth + 1, diags) {
                        Some(a) => a,
                        None => continue,
                    },
                    None => {
                        diags.push(error_at(None, format!("{item_ctx}: `action` is required")));
                        continue;
                    }
                };
                outcomes.push(WeightedOutcome { weight, action });
            }
            if outcomes.iter().map(|o| o.weight).sum::<u64>() == 0 {
                diags.push(error_at(
                    None,
                    format!("{sub_ctx}: total weight is 0 — at least one outcome needs weight > 0"),
                ));
                return None;
            }
            warn_unknown_keys(map, &["type", "outcomes"], &sub_ctx, diags);
            Some(Action::Roulette { outcomes })
        }
        other => {
            diags.push(error_at(
                None,
                format!(
                    "{ctx}: unknown action type `{other}` — use points, task, script, \
                     notification, exemption, roulette, agent, or js"
                ),
            ));
            None
        }
    }
}

/// References embedded in a list of actions, for the validator's
/// existence checks.
#[derive(Default)]
pub struct ActionRefs {
    pub scripts: Vec<String>,
    pub templates: Vec<String>,
    /// `js` action targets (`js/<name>.js` program paths).
    pub programs: Vec<String>,
}

pub fn collect_action_refs(actions: &[Action], out: &mut ActionRefs) {
    for a in actions {
        match a {
            Action::Script { src } => out.scripts.push(src.clone()),
            Action::Task { template } => out.templates.push(template.clone()),
            Action::Js { src } => out.programs.push(src.clone()),
            Action::Roulette { outcomes } => {
                for o in outcomes {
                    collect_action_refs(std::slice::from_ref(&o.action), out);
                }
            }
            _ => {}
        }
    }
}

/// True if any action in the list awards a positive point delta.
fn awards_positive_points(actions: &[Action]) -> bool {
    actions.iter().any(|a| match a {
        Action::Points { delta } => *delta > 0,
        Action::Roulette { outcomes } => outcomes
            .iter()
            .any(|o| matches!(&o.action, Action::Points { delta } if *delta > 0)),
        _ => false,
    })
}

// ============================================================================
// Containers
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct Limit {
    pub daily: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Routine {
    pub title: String,
    pub schedule: Option<String>,
    pub timeframe_secs: Option<u64>,
    pub cooldown_secs: Option<u64>,
    pub limit: Option<Limit>,
    pub success: Vec<Action>,
    pub failure: Vec<Action>,
    /// The raw JS body — everything after the `---*/` line, verbatim. Run
    /// by the sandboxed script runtime in the session runner; the engine
    /// never interprets it beyond [`script_srcs_in_body`] hints.
    pub body: String,
}

/// Parse a `routines/*.js` file: comment front-matter (first line exactly
/// `/*---`, closed by a line exactly `---*/`) plus the verbatim JS body.
pub fn parse_routine(content: &str) -> (Option<Routine>, Vec<Diag>) {
    let mut diags = Vec::new();
    let (fm, body) = match split_js_frontmatter(content) {
        JsFrontmatter::Missing => {
            diags.push(error_at(
                None,
                "routine has no front-matter — the first line must be exactly `/*---`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Unterminated => {
            diags.push(error_at(
                None,
                "routine front-matter is never closed — add a line that is exactly `---*/`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Block { fm, body } => (fm, body),
    };
    let (mut map, kv_diags) = parse_kv_block(&fm, 2);
    diags.extend(kv_diags);

    // `format:` is gone in v3 (the .js extension is the marker now).
    if map.remove("format").is_some() {
        diags.push(warn_at(
            None,
            "`format:` no longer exists — the .js extension marks the file type; remove the key",
        ));
    }

    let title = req_str(&map, "title", "routine", &mut diags).unwrap_or_default();
    let schedule = get_cron(&map, "schedule", "routine", &mut diags);
    let timeframe_secs = get_duration(&map, "timeframe", "routine", &mut diags);
    let cooldown_secs = get_duration(&map, "cooldown", "routine", &mut diags);
    let success = get_actions(&map, "success", &mut diags);
    let failure = get_actions(&map, "failure", &mut diags);

    let limit = parse_limit(&map, &mut diags);
    warn_unknown_keys(
        &map,
        &[
            "title",
            "schedule",
            "timeframe",
            "success",
            "failure",
            "cooldown",
            "limit",
        ],
        "routine",
        &mut diags,
    );

    // Anti-farming: on-demand + positive points + no explicit limit.
    if schedule.is_none()
        && awards_positive_points(&success)
        && limit
            .as_ref()
            .is_none_or(|l| l.daily.is_none() && l.total.is_none())
    {
        diags.push(warn_at(
            None,
            "on-demand routine awards positive points but sets no `limit` — the default \
             `limit: { daily: 1 }` applies; set `limit` explicitly to silence this",
        ));
    }

    if body.trim().is_empty() {
        diags.push(warn_at(None, "routine body is empty"));
    }

    (
        Some(Routine {
            title,
            schedule,
            timeframe_secs,
            cooldown_secs,
            limit,
            success,
            failure,
            body,
        }),
        diags,
    )
}

fn parse_limit(map: &FMap, diags: &mut Vec<Diag>) -> Option<Limit> {
    match map.get("limit") {
        None => None,
        Some(FValue::Map(l)) => {
            let daily = get_int(l, "daily", "`limit`", diags);
            let total = get_int(l, "total", "`limit`", diags);
            for (k, v) in [("daily", daily), ("total", total)] {
                if let Some(v) = v {
                    if v < 1 {
                        diags.push(error_at(None, format!("`limit.{k}` must be ≥ 1 (got {v})")));
                    }
                }
            }
            if daily.is_none() && total.is_none() {
                diags.push(error_at(
                    None,
                    "`limit` needs `daily` and/or `total` (both missing)",
                ));
            }
            Some(Limit {
                daily: daily.map(|v| v as u64),
                total: total.map(|v| v as u64),
            })
        }
        Some(_) => {
            diags.push(error_at(
                None,
                "`limit` must be a map like { \"daily\": 1, \"total\": 3 }",
            ));
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HabitType {
    Max,
    Min,
}

#[derive(Clone, Debug, Serialize)]
pub struct Habit {
    pub title: String,
    pub htype: HabitType,
    pub count: u64,
    /// Time habits log minutes instead of occurrences: `minutes` replaces
    /// `count` as the daily goal/limit (the two are mutually exclusive).
    pub minutes: Option<u64>,
    pub success: Vec<Action>,
    pub failure: Vec<Action>,
    /// Markdown body below the front-matter (shown in the habit inspector).
    pub body: String,
}

impl Habit {
    /// The daily goal/limit, in the habit's unit (occurrences, or minutes).
    pub fn limit(&self) -> u64 {
        self.minutes.unwrap_or(self.count)
    }

    /// True when the habit logs minutes (`minutes:` set) rather than counts.
    pub fn is_time(&self) -> bool {
        self.minutes.is_some()
    }
}

/// Parse a `habits/*.md` file. Habits are always v2; a `format:` key is
/// accepted but optional (must be 2 if present).
pub fn parse_habit(content: &str) -> (Option<Habit>, Vec<Diag>) {
    let mut diags = Vec::new();
    let (fm, body) = split_frontmatter(content);
    let Some(fm) = fm else {
        diags.push(error_at(
            None,
            "habit has no front-matter — start the file with a `---` block",
        ));
        return (None, diags);
    };
    let (map, kv_diags) = parse_kv_block(&fm, 2);
    diags.extend(kv_diags);

    match map.get("format") {
        None => {}
        Some(FValue::Int(2)) => {}
        _ => diags.push(error_at(None, "`format` must be 2")),
    }

    let title = req_str(&map, "title", "habit", &mut diags).unwrap_or_default();
    let htype = match map.get("type") {
        Some(FValue::Str(s)) if s == "max" => HabitType::Max,
        Some(FValue::Str(s)) if s == "min" => HabitType::Min,
        _ => {
            diags.push(error_at(
                None,
                "habit `type` is required and must be `max` (stay under the count) or \
                 `min` (reach the count)",
            ));
            HabitType::Max
        }
    };
    let count = match get_int(&map, "count", "habit", &mut diags) {
        Some(c) if c >= 0 => c as u64,
        Some(c) => {
            diags.push(error_at(
                None,
                format!("habit `count` must be ≥ 0 (got {c})"),
            ));
            0
        }
        None => 1,
    };
    // Time habits log minutes (`minutes: 40` = "do X for 40 min a day")
    // instead of occurrences; the two units are mutually exclusive.
    let minutes = match get_int(&map, "minutes", "habit", &mut diags) {
        Some(m) if m >= 0 => Some(m as u64),
        Some(m) => {
            diags.push(error_at(
                None,
                format!("habit `minutes` must be ≥ 0 (got {m})"),
            ));
            Some(0)
        }
        None => None,
    };
    if minutes.is_some() && map.has("count") {
        diags.push(error_at(
            None,
            "habit `count` and `minutes` are mutually exclusive — pick one unit",
        ));
    }
    let success = get_actions(&map, "success", &mut diags);
    let failure = get_actions(&map, "failure", &mut diags);
    warn_unknown_keys(
        &map,
        &["format", "title", "type", "count", "minutes", "success", "failure"],
        "habit",
        &mut diags,
    );

    (
        Some(Habit {
            title,
            htype,
            count,
            minutes,
            success,
            failure,
            body: body.trim().to_string(),
        }),
        diags,
    )
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimeoutRule {
    pub after_secs: u64,
    pub actions: Vec<Action>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskTemplate {
    pub title: String,
    pub description: Option<String>,
    pub timeframe_secs: Option<u64>,
    pub timeouts: Vec<TimeoutRule>,
    pub max_timeout_secs: Option<u64>,
    pub success: Vec<Action>,
    pub failure: Vec<Action>,
    /// The raw JS body — everything after the `---*/` line, verbatim (same
    /// contract as [`Routine::body`]).
    pub body: String,
}

/// Parse a `tasks/*.js` file: comment front-matter (first line exactly
/// `/*---`, closed by a line exactly `---*/`) plus the verbatim JS body.
pub fn parse_task(content: &str) -> (Option<TaskTemplate>, Vec<Diag>) {
    let mut diags = Vec::new();
    let (fm, body) = match split_js_frontmatter(content) {
        JsFrontmatter::Missing => {
            diags.push(error_at(
                None,
                "task template has no front-matter — the first line must be exactly `/*---`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Unterminated => {
            diags.push(error_at(
                None,
                "task front-matter is never closed — add a line that is exactly `---*/`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Block { fm, body } => (fm, body),
    };
    let (mut map, kv_diags) = parse_kv_block(&fm, 2);
    diags.extend(kv_diags);

    // `format:` is gone in v3 (the .js extension is the marker now).
    if map.remove("format").is_some() {
        diags.push(warn_at(
            None,
            "`format:` no longer exists — the .js extension marks the file type; remove the key",
        ));
    }

    let title = req_str(&map, "title", "task", &mut diags).unwrap_or_default();
    let description = get_str(&map, "description", "task", &mut diags);
    let timeframe_secs = get_duration(&map, "timeframe", "task", &mut diags);
    let max_timeout_secs = get_duration(&map, "max_timeout", "task", &mut diags);
    let success = get_actions(&map, "success", &mut diags);
    let failure = get_actions(&map, "failure", &mut diags);

    // timeouts: ordered list of { after, action } — flow JSON form.
    let mut timeouts = Vec::new();
    match map.get("timeouts") {
        None => {}
        Some(FValue::List(items)) => {
            for (i, item) in items.iter().enumerate() {
                let ctx = format!("`timeouts`[{i}]");
                let FValue::Map(t) = item else {
                    diags.push(error_at(
                        None,
                        format!("{ctx} must be an object with `after` and `action`"),
                    ));
                    continue;
                };
                let after_secs = get_duration(t, "after", &ctx, &mut diags);
                let actions = get_actions(t, "action", &mut diags);
                if let (Some(after_secs), true) = (after_secs, !actions.is_empty()) {
                    timeouts.push(TimeoutRule {
                        after_secs,
                        actions,
                    });
                }
            }
        }
        Some(_) => diags.push(error_at(
            None,
            "`timeouts` must be an array of { \"after\": <duration>, \"action\": {...} }",
        )),
    }
    if timeouts
        .windows(2)
        .any(|w| w[0].after_secs > w[1].after_secs)
    {
        diags.push(warn_at(
            None,
            "`timeouts` entries are not in ascending `after` order — they are evaluated \
             largest-elapsed-first, so order them small to large",
        ));
    }

    warn_unknown_keys(
        &map,
        &[
            "title",
            "description",
            "timeframe",
            "timeouts",
            "max_timeout",
            "success",
            "failure",
        ],
        "task",
        &mut diags,
    );

    (
        Some(TaskTemplate {
            title,
            description,
            timeframe_secs,
            timeouts,
            max_timeout_secs,
            success,
            failure,
            body,
        }),
        diags,
    )
}

#[derive(Clone, Debug, Serialize)]
pub struct Program {
    pub title: String,
    /// The raw JS body — everything after the `---*/` line, verbatim
    /// (same contract as [`Routine::body`]).
    pub body: String,
}

/// Parse a `js/*.js` program: comment front-matter (same block grammar as
/// routines/tasks) plus the verbatim JS body. The grammar is `title` and
/// nothing else — programs have no scheduling and no actions. The
/// scheduling/success keys a routine would carry are ERRORS (they mean
/// the author expected this file to be scheduled); any other unknown key
/// just warns.
pub fn parse_program(content: &str) -> (Option<Program>, Vec<Diag>) {
    let mut diags = Vec::new();
    let (fm, body) = match split_js_frontmatter(content) {
        JsFrontmatter::Missing => {
            diags.push(error_at(
                None,
                "program has no front-matter — the first line must be exactly `/*---`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Unterminated => {
            diags.push(error_at(
                None,
                "program front-matter is never closed — add a line that is exactly `---*/`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Block { fm, body } => (fm, body),
    };
    let (map, kv_diags) = parse_kv_block(&fm, 2);
    diags.extend(kv_diags);

    // These keys are the routine grammar speaking: error loudly, a
    // program is on-demand only.
    for key in ["schedule", "success", "failure", "timeframe", "cooldown", "limit"] {
        if map.has(key) {
            diags.push(error_at(
                None,
                format!(
                    "`{key}` does not exist on programs — programs have no scheduling and no \
                     actions; they run when an action starts them or the user runs them"
                ),
            ));
        }
    }

    let title = req_str(&map, "title", "program", &mut diags).unwrap_or_default();
    warn_unknown_keys(&map, &["title"], "program", &mut diags);

    (Some(Program { title, body }), diags)
}

#[derive(Clone, Debug, Serialize)]
pub struct Screen {
    pub title: String,
    /// The raw JS body — everything after the `---*/` line, verbatim
    /// (same contract as [`Routine::body`]).
    pub body: String,
}

/// Parse a `screens/<name>.js` screen: comment front-matter (same block
/// grammar as routines/tasks/programs) plus the verbatim JS module body.
/// A screen is a stay-mounted run context — it renders fresh on open,
/// never resolves, and is torn down on navigation. Its grammar is
/// `title` and NOTHING else: no occurrence, no timeframe, no
/// success/failure actions, no scheduling — any other key is an ERROR
/// (stricter than programs, which only warn on non-scheduling keys,
/// because a screen has no second meaning for any of them).
pub fn parse_screen(content: &str) -> (Option<Screen>, Vec<Diag>) {
    let mut diags = Vec::new();
    let (fm, body) = match split_js_frontmatter(content) {
        JsFrontmatter::Missing => {
            diags.push(error_at(
                None,
                "screen has no front-matter — the first line must be exactly `/*---`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Unterminated => {
            diags.push(error_at(
                None,
                "screen front-matter is never closed — add a line that is exactly `---*/`",
            ));
            return (None, diags);
        }
        JsFrontmatter::Block { fm, body } => (fm, body),
    };
    let (map, kv_diags) = parse_kv_block(&fm, 2);
    diags.extend(kv_diags);

    // The scheduling/action grammar speaks on any key: a screen has none
    // of it. Name the usual suspects explicitly (the sharpest message),
    // then reject every other key the same way.
    for key in ["schedule", "success", "failure", "timeframe", "cooldown", "limit"] {
        if map.has(key) {
            diags.push(error_at(
                None,
                format!(
                    "`{key}` does not exist on screens — a screen has no scheduling, no \
                     occurrence, and no actions; it stays mounted until the user navigates away"
                ),
            ));
        }
    }
    for key in map.keys() {
        if key != "title" && !["schedule", "success", "failure", "timeframe", "cooldown", "limit"].contains(&key.as_str()) {
            diags.push(error_at(
                None,
                format!(
                    "`{key}` does not exist on screens — screen front-matter is `title` and \
                     nothing else"
                ),
            ));
        }
    }

    let title = req_str(&map, "title", "screen", &mut diags).unwrap_or_default();

    (Some(Screen { title, body }), diags)
}

#[derive(Clone, Debug, Serialize)]
pub struct StoreEntry {
    pub title: Option<String>,
    pub description: Option<String>,
    pub price: i64,
    pub stock: Option<i64>,
    pub restock: Option<String>,
    pub actions: Vec<Action>,
}

/// Parse a `store/*.json` file.
pub fn parse_store_entry(content: &str) -> (Option<StoreEntry>, Vec<Diag>) {
    let mut diags = Vec::new();
    let json = match serde_json::from_str::<serde_json::Value>(content) {
        Ok(v) => v,
        Err(e) => {
            diags.push(error_at(None, format!("invalid JSON: {e}")));
            return (None, diags);
        }
    };
    let FValue::Map(map) = json_to_fvalue(json) else {
        diags.push(error_at(None, "store entry must be a JSON object"));
        return (None, diags);
    };

    let title = get_str(&map, "title", "store entry", &mut diags);
    if title.is_none() {
        diags.push(warn_at(
            None,
            "store entry has no `title` — the economy view will show the filename",
        ));
    }
    let description = get_str(&map, "description", "store entry", &mut diags);
    let price = match get_int(&map, "price", "store entry", &mut diags) {
        Some(p) if p >= 0 => p,
        Some(p) => {
            diags.push(error_at(None, format!("`price` must be ≥ 0 (got {p})")));
            0
        }
        None => {
            diags.push(error_at(None, "`price` is required (integer ≥ 0)"));
            0
        }
    };
    let stock = match get_int(&map, "stock", "store entry", &mut diags) {
        Some(s) if s >= 0 => Some(s),
        Some(s) => {
            diags.push(error_at(None, format!("`stock` must be ≥ 0 (got {s})")));
            None
        }
        None => None,
    };
    let restock = get_cron(&map, "restock", "store entry", &mut diags);
    let actions = get_actions(&map, "action", &mut diags);
    if !map.has("action") {
        diags.push(error_at(None, "`action` is required (object or array)"));
    }
    warn_unknown_keys(
        &map,
        &[
            "title",
            "description",
            "price",
            "stock",
            "restock",
            "action",
        ],
        "store entry",
        &mut diags,
    );

    (
        Some(StoreEntry {
            title,
            description,
            price,
            stock,
            restock,
            actions,
        }),
        diags,
    )
}

// ============================================================================
// Reference extraction for the validator
// ============================================================================

/// Resolve a `task` action's `template` to a path under the sandbox:
/// bare names map to `tasks/<name>.js`; explicit paths are used as-is.
pub fn template_to_path(template: &str) -> String {
    if template.ends_with(".js") {
        template.to_string()
    } else {
        format!("tasks/{template}.js")
    }
}

// ============================================================================
// Unit tests (pure; no filesystem)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn errs(diags: &[Diag]) -> Vec<String> {
        diags
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message.clone())
            .collect()
    }
    fn warns(diags: &[Diag]) -> Vec<String> {
        diags
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .map(|d| d.message.clone())
            .collect()
    }

    // ── durations ──────────────────────────────────────────────────────

    #[test]
    fn durations_parse_with_units() {
        assert_eq!(parse_duration("30s").unwrap(), 30);
        assert_eq!(parse_duration("15m").unwrap(), 900);
        assert_eq!(parse_duration("4h").unwrap(), 14400);
        assert_eq!(parse_duration("2d").unwrap(), 172800);
        assert!(parse_duration("15").is_err());
        assert!(parse_duration("1.5h").is_err());
        assert!(parse_duration("m").is_err());
    }

    // ── front-matter kv ────────────────────────────────────────────────

    #[test]
    fn kv_scalars_bool_int_float_str() {
        let (map, d) = parse_kv_block("a: true\nb: 15\nc: 2.5\nd: hello world\n", 1);
        assert!(d.is_empty());
        assert_eq!(map.get("a"), Some(&FValue::Bool(true)));
        assert_eq!(map.get("b"), Some(&FValue::Int(15)));
        assert_eq!(map.get("c"), Some(&FValue::Float(2.5)));
        assert_eq!(map.get("d"), Some(&FValue::Str("hello world".into())));
    }

    #[test]
    fn kv_dotted_and_flow_json_agree() {
        let (dotted, d1) = parse_kv_block("success.type: points\nsuccess.delta: 15\n", 1);
        let (flow, d2) = parse_kv_block("success: { \"type\": \"points\", \"delta\": 15 }\n", 1);
        assert!(d1.is_empty() && d2.is_empty());
        // serde_json maps sort their keys (no preserve_order feature),
        // so compare per-key instead of structurally.
        fn as_map(v: Option<&FValue>) -> &FMap {
            match v {
                Some(FValue::Map(m)) => m,
                _ => panic!("expected a map"),
            }
        }
        for m in [as_map(dotted.get("success")), as_map(flow.get("success"))] {
            assert_eq!(m.get("type"), Some(&FValue::Str("points".into())));
            assert_eq!(m.get("delta"), Some(&FValue::Int(15)));
        }
    }

    #[test]
    fn kv_duplicate_key_is_error() {
        let (_, d) = parse_kv_block("title: a\ntitle: b\n", 1);
        assert!(errs(&d).iter().any(|m| m.contains("set more than once")));
    }

    #[test]
    fn kv_comments_and_bad_keys() {
        let (_, d) = parse_kv_block("# comment\n\n1bad: x\nno_colon_line\n", 1);
        assert_eq!(errs(&d).len(), 2);
    }

    #[test]
    fn kv_dotted_conflict_with_scalar() {
        let (_, d) = parse_kv_block("success: 5\nsuccess.delta: 15\n", 1);
        assert!(errs(&d).iter().any(|m| m.contains("conflicts")));
    }

    // ── comment front-matter (.js) ─────────────────────────────────────

    #[test]
    fn js_frontmatter_extracts_fm_and_body() {
        let JsFrontmatter::Block { fm, body } = split_js_frontmatter(
            "/*---\ntitle: Drill\nschedule: 0 8 * * *\n---*/\nawait wait(\"10m\");\n",
        ) else {
            panic!("expected a block");
        };
        assert_eq!(fm, "title: Drill\nschedule: 0 8 * * *\n");
        assert_eq!(body, "await wait(\"10m\");\n");
    }

    #[test]
    fn js_frontmatter_body_is_byte_exact() {
        // No trailing newline after the closer, CRLF interior, indented and
        // blank body lines — the body comes back verbatim.
        let content = "/*---\r\ntitle: X\r\n---*/\r\n\n  const a = 1;\r\n\r\n// comment\n";
        let JsFrontmatter::Block { fm, body } = split_js_frontmatter(content) else {
            panic!("expected a block");
        };
        assert_eq!(fm, "title: X\r\n");
        assert_eq!(body, "\n  const a = 1;\r\n\r\n// comment\n");
        // Closer as the very last line with no trailing newline → empty body.
        let JsFrontmatter::Block { fm, body } =
            split_js_frontmatter("/*---\ntitle: X\n---*/")
        else {
            panic!("expected a block");
        };
        assert_eq!(fm, "title: X\n");
        assert!(body.is_empty());
    }

    #[test]
    fn js_frontmatter_requires_exact_markers() {
        // Not the first line / wrong markers → Missing.
        assert!(matches!(
            split_js_frontmatter("// hi\n/*---\ntitle: X\n---*/\n"),
            JsFrontmatter::Missing
        ));
        assert!(matches!(
            split_js_frontmatter(" /*---\ntitle: X\n---*/\n"),
            JsFrontmatter::Missing
        ));
        assert!(matches!(
            split_js_frontmatter("---\ntitle: X\n---\n"),
            JsFrontmatter::Missing
        ));
        // A `---*/ ` line with trailing space does not close the block.
        assert!(matches!(
            split_js_frontmatter("/*---\ntitle: X\n---*/ \nbody\n"),
            JsFrontmatter::Unterminated
        ));
        // Opener without any closer.
        assert!(matches!(
            split_js_frontmatter("/*---\ntitle: X\n"),
            JsFrontmatter::Unterminated
        ));
        // Empty file.
        assert!(matches!(split_js_frontmatter(""), JsFrontmatter::Missing));
    }

    #[test]
    fn js_body_first_line_accounts_for_fm_lines() {
        assert_eq!(js_body_first_line(""), 3); // /*---, ---*/, body
        assert_eq!(js_body_first_line("title: X\n"), 4);
        assert_eq!(js_body_first_line("a: 1\nb: 2\nc: 3\n"), 6);
    }

    #[test]
    fn script_srcs_in_body_finds_quoted_xml_strings() {
        let body = r#"
            const a = await audio("hypnos/warm.xml");
            const b = await audio('hypnos/other.xml');
            const not1 = "readme.md";      // not .xml
            const not2 = "x.xml.txt";      // doesn't end in .xml
            const not3 = "http://x/y.xml"; // kept — resolution filters later
            const mixed = "a.xml';         // unterminated → no match
        "#;
        let srcs = script_srcs_in_body(body);
        assert!(srcs.contains(&"hypnos/warm.xml".to_string()));
        assert!(srcs.contains(&"hypnos/other.xml".to_string()));
        assert!(srcs.contains(&"http://x/y.xml".to_string()));
        assert!(!srcs.iter().any(|s| s.ends_with(".md")));
        assert!(!srcs.iter().any(|s| s == "x.xml.txt"));
        // A quote in the opposite kind cannot close a string: `"a.xml'` is
        // not a match because the closing quote must match the opening one.
        assert!(!srcs.iter().any(|s| s.contains("a.xml'")));
    }

    // ── actions ────────────────────────────────────────────────────────

    fn actions_from(fm: &str) -> Vec<Diag> {
        let (map, mut d) = parse_kv_block(fm, 1);
        let a = get_actions(&map, "success", &mut d);
        let _ = a;
        d
    }

    #[test]
    fn action_types_parse() {
        assert!(errs(&actions_from(
            "success: { \"type\": \"points\", \"delta\": 15 }"
        ))
        .is_empty());
        assert!(errs(&actions_from(
            "success: [{ \"type\": \"notification\", \"text\": \"hi\" }, { \"type\": \"task\", \"template\": \"x\" }]"
        ))
        .is_empty());
        assert!(errs(&actions_from(
            "success.type: exemption\nsuccess.duration: 24h\nsuccess.scope: habits"
        ))
        .is_empty());
        assert!(errs(&actions_from("success: { \"type\": \"bogus\" }"))
            .iter()
            .any(|m| m.contains("unknown action type")));
        assert!(errs(&actions_from("success: { \"type\": \"points\" }"))
            .iter()
            .any(|m| m.contains("`delta`")));
    }

    #[test]
    fn roulette_rules() {
        let ok = "success: { \"type\": \"roulette\", \"outcomes\": [\
                  { \"weight\": 2, \"action\": { \"type\": \"points\", \"delta\": 5 } }, \
                  { \"weight\": 1, \"action\": { \"type\": \"points\", \"delta\": -5 } }] }";
        assert!(errs(&actions_from(ok)).is_empty());

        let one = "success: { \"type\": \"roulette\", \"outcomes\": [\
                   { \"weight\": 1, \"action\": { \"type\": \"points\", \"delta\": 5 } }] }";
        assert!(errs(&actions_from(one))
            .iter()
            .any(|m| m.contains("at least 2")));

        let zero = "success: { \"type\": \"roulette\", \"outcomes\": [\
                    { \"weight\": 0, \"action\": { \"type\": \"points\", \"delta\": 5 } }, \
                    { \"weight\": 0, \"action\": { \"type\": \"points\", \"delta\": -5 } }] }";
        assert!(errs(&actions_from(zero))
            .iter()
            .any(|m| m.contains("total weight is 0")));
    }

    #[test]
    fn agent_action_message_validation() {
        // Valid: any non-empty string, flow-JSON or dotted form.
        assert!(errs(&actions_from(
            "success: { \"type\": \"agent\", \"message\": \"Routine lapsed — follow up.\" }"
        ))
        .is_empty());
        assert!(errs(&actions_from("success.type: agent\nsuccess.message: check in"))
            .is_empty());
        assert!(errs(&actions_from(
            "success: { \"type\": \"roulette\", \"outcomes\": [\
              { \"weight\": 1, \"action\": { \"type\": \"agent\", \"message\": \"a\" } }, \
              { \"weight\": 1, \"action\": { \"type\": \"points\", \"delta\": 1 } }] }"
        ))
        .is_empty());

        // Missing / empty / non-string message is an error.
        assert!(errs(&actions_from("success: { \"type\": \"agent\" }"))
            .iter()
            .any(|m| m.contains("`message` is required")));
        assert!(errs(&actions_from(
            "success: { \"type\": \"agent\", \"message\": \"   \" }"
        ))
        .iter()
        .any(|m| m.contains("`message` must not be empty")));
        assert!(errs(&actions_from(
            "success: { \"type\": \"agent\", \"message\": 5 }"
        ))
        .iter()
        .any(|m| m.contains("`message` must be a string")));
        // Unknown keys warn (forward compatibility).
        assert!(warns(&actions_from(
            "success: { \"type\": \"agent\", \"message\": \"x\", \"bogus\": 1 }"
        ))
        .iter()
        .any(|m| m.contains("unknown key `bogus`")));
    }

    #[test]
    fn agent_action_serde_round_trip() {
        // Timeout rules are persisted as JSON (`task_instances.timeouts_json`)
        // and re-parsed with serde — the agent action must round-trip there.
        let rule = TimeoutRule {
            after_secs: 60,
            actions: vec![Action::Agent {
                message: "task timed out".into(),
            }],
        };
        let json = serde_json::to_string(&rule).unwrap();
        assert!(json.contains("\"type\":\"agent\""), "{json}");
        let back: TimeoutRule = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rule);
    }

    #[test]
    fn js_action_validation() {
        // Valid: a `js/<name>.js` path (subdirs fine).
        assert!(errs(&actions_from(
            "success: { \"type\": \"js\", \"src\": \"js/night-check.js\" }"
        ))
        .is_empty());
        assert!(errs(&actions_from(
            "success: { \"type\": \"js\", \"src\": \"js/sub/dir/check.js\" }"
        ))
        .is_empty());
        let parsed = parse_actions(
            &parse_kv_block("success: { \"type\": \"js\", \"src\": \"js/night-check.js\" }", 1)
                .0
                .get("success")
                .unwrap()
                .clone(),
            "`success`",
            0,
            &mut Vec::new(),
        );
        assert_eq!(parsed, vec![Action::Js { src: "js/night-check.js".into() }]);

        // Wrong shape: not js/, not .js, traversal, or missing entirely.
        for bad in [
            "success: { \"type\": \"js\", \"src\": \"routines/daily.js\" }",
            "success: { \"type\": \"js\", \"src\": \"js/check.xml\" }",
            "success: { \"type\": \"js\", \"src\": \"js/../secrets.js\" }",
        ] {
            assert!(
                errs(&actions_from(bad))
                    .iter()
                    .any(|m| m.contains("`src` must be a `js/<name>.js` program path")),
                "{bad}"
            );
        }
        assert!(
            errs(&actions_from("success: { \"type\": \"js\" }"))
                .iter()
                .any(|m| m.contains("`src`")),
            "missing src errors"
        );
        // Collected for the validator's existence check.
        let mut refs = ActionRefs::default();
        collect_action_refs(
            &[Action::Js { src: "js/a.js".into() }, Action::Js { src: "js/b.js".into() }],
            &mut refs,
        );
        assert_eq!(refs.programs, vec!["js/a.js".to_string(), "js/b.js".to_string()]);
    }

    #[test]
    fn program_grammar_is_title_only() {
        // Happy path: title + verbatim body.
        let (p, diags) = parse_program("/*---\ntitle: Night check\n---*/\nconst x = 1;\n");
        assert!(errs(&diags).is_empty(), "{diags:?}");
        let p = p.unwrap();
        assert_eq!(p.title, "Night check");
        assert_eq!(p.body, "const x = 1;\n");

        // No body is fine (an empty module).
        let (p, diags) = parse_program("/*---\ntitle: Empty\n---*/\n");
        assert!(errs(&diags).is_empty(), "{diags:?}");
        assert_eq!(p.unwrap().body, "");

        // The routine grammar on a program is an ERROR (programs have no
        // scheduling and no actions).
        for key in ["schedule", "success", "failure", "timeframe", "cooldown", "limit"] {
            let (_, diags) =
                parse_program(&format!("/*---\ntitle: X\n{key}: whatever\n---*/\n"));
            assert!(
                errs(&diags).iter().any(|m| m.contains(&format!("`{key}` does not exist on programs"))),
                "{key}: {diags:?}"
            );
        }

        // A missing title errors; other unknown keys only warn.
        let (_, diags) = parse_program("/*---\ndescription: nope\n---*/\n");
        assert!(errs(&diags).iter().any(|m| m.contains("`title`")), "{diags:?}");
        assert!(warns(&diags).iter().any(|m| m.contains("unknown key `description`")));

    // Front-matter rules carry over.
    assert!(errs(&parse_program("title: X\n").1)
        .iter()
        .any(|m| m.contains("no front-matter")));
    assert!(errs(&parse_program("/*---\ntitle: X\n").1)
        .iter()
        .any(|m| m.contains("never closed")));
}

#[test]
fn screen_grammar_is_title_and_nothing_else() {
    // Happy path: title + verbatim body.
    let (s, diags) = parse_screen("/*---\ntitle: Dashboard\n---*/\nwhile (true) { await wait(60); }\n");
    assert!(errs(&diags).is_empty(), "{diags:?}");
    let s = s.unwrap();
    assert_eq!(s.title, "Dashboard");
    assert_eq!(s.body, "while (true) { await wait(60); }\n");

    // No body is fine (a screen that only shows static blocks).
    let (s, diags) = parse_screen("/*---\ntitle: Static\n---*/\n");
    assert!(errs(&diags).is_empty(), "{diags:?}");
    assert_eq!(s.unwrap().body, "");

    // The routine grammar on a screen is an ERROR — no scheduling, no
    // occurrence, no actions anywhere on a screen.
    for key in ["schedule", "success", "failure", "timeframe", "cooldown", "limit"] {
        let (_, diags) =
            parse_screen(&format!("/*---\ntitle: X\n{key}: whatever\n---*/\n"));
        assert!(
            errs(&diags).iter().any(|m| m.contains(&format!("`{key}` does not exist on screens"))),
            "{key}: {diags:?}"
        );
    }

    // Stricter than programs: EVERY other key is an error too.
    let (_, diags) = parse_screen("/*---\ntitle: X\ndescription: nope\n---*/\n");
    assert!(
        errs(&diags).iter().any(|m| m.contains("`description` does not exist on screens")),
        "{diags:?}"
    );

    // A missing title errors.
    let (_, diags) = parse_screen("/*---\n---*/\n");
    assert!(errs(&diags).iter().any(|m| m.contains("`title`")), "{diags:?}");

    // Front-matter rules carry over.
    assert!(errs(&parse_screen("title: X\n").1)
        .iter()
        .any(|m| m.contains("no front-matter")));
    assert!(errs(&parse_screen("/*---\ntitle: X\n").1)
        .iter()
        .any(|m| m.contains("never closed")));
}

    // ── containers ─────────────────────────────────────────────────────

    #[test]
    fn routine_happy_path_scheduled() {
        let content = "/*---\ntitle: Drill\nschedule: 0 8 * * *\ntimeframe: 45m\n\
                       success: { \"type\": \"points\", \"delta\": 15 }\n---*/\nawait wait(\"45m\");\n";
        let (r, d) = parse_routine(content);
        assert!(errs(&d).is_empty(), "{d:?}");
        let r = r.expect("parsed");
        assert_eq!(r.title, "Drill");
        assert_eq!(r.schedule.as_deref(), Some("0 8 * * *"));
        assert_eq!(r.timeframe_secs, Some(2700));
        assert_eq!(r.success, vec![Action::Points { delta: 15 }]);
        assert_eq!(r.body, "await wait(\"45m\");\n");
    }

    #[test]
    fn routine_missing_title_is_error() {
        let content = "/*---\nschedule: 0 8 * * *\n---*/\nbody\n";
        let (r, d) = parse_routine(content);
        // Best-effort value still parses; the diag carries the error.
        assert!(r.is_some());
        assert!(
            errs(&d).iter().any(|m| m.contains("`title` is required")),
            "{d:?}"
        );
    }

    #[test]
    fn routine_without_frontmatter_is_error() {
        let (r, d) = parse_routine("---\ntitle: x\n---\nbody\n");
        assert!(r.is_none(), "no comment front-matter → no value");
        assert!(errs(&d).iter().any(|m| m.contains("`/*---`")));

        let (r2, d2) = parse_routine("/*---\ntitle: x\n");
        assert!(r2.is_none());
        assert!(errs(&d2).iter().any(|m| m.contains("never closed")));
    }

    #[test]
    fn routine_legacy_format_key_warns() {
        let content = "/*---\nformat: 2\ntitle: x\nsuccess: { \"type\": \"points\", \"delta\": 5 }\n\
                       limit: { \"daily\": 3 }\n---*/\nbody\n";
        let (r, d) = parse_routine(content);
        assert!(r.is_some());
        assert!(
            warns(&d).iter().any(|m| m.contains("`format:` no longer exists")),
            "{d:?}"
        );
        // No unknown-key duplicate for the removed key.
        assert!(!warns(&d).iter().any(|m| m.contains("unknown key `format`")));
    }

    #[test]
    fn routine_on_demand_farm_warning() {
        let base = "/*---\ntitle: x\nsuccess: { \"type\": \"points\", \"delta\": 5 }\n---*/\nbody\n";
        let (_, d) = parse_routine(base);
        assert!(warns(&d).iter().any(|m| m.contains("default")));

        let limited = "/*---\ntitle: x\nsuccess: { \"type\": \"points\", \"delta\": 5 }\n\
                       limit: { \"daily\": 3 }\n---*/\nbody\n";
        let (_, d2) = parse_routine(limited);
        assert!(!warns(&d2).iter().any(|m| m.contains("default")));

        let scheduled = "/*---\ntitle: x\nschedule: 0 8 * * *\n\
                         success: { \"type\": \"points\", \"delta\": 5 }\n---*/\nbody\n";
        let (_, d3) = parse_routine(scheduled);
        assert!(!warns(&d3).iter().any(|m| m.contains("default")));
    }

    #[test]
    fn routine_empty_body_warns() {
        let content = "/*---\ntitle: x\n---*/\n";
        let (_, d) = parse_routine(content);
        assert!(warns(&d).iter().any(|m| m.contains("body is empty")), "{d:?}");
    }

    #[test]
    fn habit_defaults_and_errors() {
        let good = "---\ntitle: No X\ntype: max\ncount: 0\n---\ndescription\n";
        let (h, d) = parse_habit(good);
        assert!(errs(&d).is_empty(), "{d:?}");
        let h = h.expect("parsed");
        assert_eq!(h.count, 0);

        let (h2, d2) = parse_habit("---\ntitle: Y\ntype: min\n---\n");
        assert!(errs(&d2).is_empty());
        assert_eq!(h2.expect("parsed").count, 1, "count defaults to 1");

        let (_, d3) = parse_habit("---\ntitle: Z\ntype: sideways\n---\n");
        assert!(errs(&d3).iter().any(|m| m.contains("`max`")));
    }

    #[test]
    fn habit_minutes_mode() {
        let (h, d) = parse_habit("---\ntitle: Practice\ntype: min\nminutes: 40\n---\n");
        assert!(errs(&d).is_empty(), "{d:?}");
        let h = h.expect("parsed");
        assert_eq!(h.minutes, Some(40));
        assert_eq!(h.limit(), 40);
        assert!(h.is_time());

        // Both units is an authoring mistake.
        let (_, d2) = parse_habit("---\ntitle: Q\ntype: min\ncount: 2\nminutes: 40\n---\n");
        assert!(errs(&d2).iter().any(|m| m.contains("mutually exclusive")), "{d2:?}");

        let (_, d3) = parse_habit("---\ntitle: R\ntype: max\nminutes: -5\n---\n");
        assert!(errs(&d3).iter().any(|m| m.contains("`minutes` must be ≥ 0")), "{d3:?}");
    }

    #[test]
    fn task_timeouts_order_warning() {
        let good = "/*---\ntitle: T\ntimeouts: [{ \"after\": \"30m\", \"action\": { \"type\": \"points\", \"delta\": -5 } }, \
                    { \"after\": \"1h\", \"action\": { \"type\": \"notification\", \"text\": \"x\" } }]\n---*/\nbody\n";
        let (_, d) = parse_task(good);
        assert!(!warns(&d).iter().any(|m| m.contains("ascending")), "{d:?}");

        let swapped = "/*---\ntitle: T\ntimeouts: [{ \"after\": \"1h\", \"action\": { \"type\": \"points\", \"delta\": -5 } }, \
                       { \"after\": \"30m\", \"action\": { \"type\": \"points\", \"delta\": -5 } }]\n---*/\nbody\n";
        let (_, d2) = parse_task(swapped);
        assert!(warns(&d2).iter().any(|m| m.contains("ascending")));
    }

    #[test]
    fn task_missing_title_and_bad_frontmatter() {
        let (_, d) = parse_task("/*---\ndescription: x\n---*/\nbody\n");
        assert!(errs(&d).iter().any(|m| m.contains("`title` is required")), "{d:?}");

        let (t2, d2) = parse_task("---\ntitle: x\n---\nbody\n");
        assert!(t2.is_none());
        assert!(errs(&d2).iter().any(|m| m.contains("`/*---`")), "{d2:?}");
    }

    #[test]
    fn store_entry_happy_and_missing_price() {
        let good = "{ \"title\": \"Pass\", \"price\": 25, \"stock\": 3, \"restock\": \"0 0 * * 1\", \
                     \"action\": { \"type\": \"exemption\", \"duration\": \"24h\", \"scope\": \"habits\" } }";
        let (s, d) = parse_store_entry(good);
        assert!(errs(&d).is_empty(), "{d:?}");
        assert_eq!(s.expect("parsed").price, 25);

        let (_, d2) = parse_store_entry(
            "{ \"title\": \"x\", \"action\": { \"type\": \"notification\", \"text\": \"y\" } }",
        );
        assert!(errs(&d2).iter().any(|m| m.contains("`price` is required")));
    }

    #[test]
    fn template_to_path_maps_to_js() {
        assert_eq!(template_to_path("punishment-light"), "tasks/punishment-light.js");
        assert_eq!(template_to_path("tasks/x.js"), "tasks/x.js");
    }

    // ── shipped examples stay valid (dogfood) ──────────────────────────

    #[test]
    fn bundled_examples_parse_clean() {
        let routine = include_str!("../../examples/routine.js");
        let (r, d) = parse_routine(routine);
        assert!(errs(&d).is_empty(), "routine.js: {d:?}");
        assert!(warns(&d).is_empty(), "routine.js: {d:?}");
        let r = r.expect("parses");
        assert!(r.schedule.is_some());
        assert!(!r.body.trim().is_empty());

        // The on-demand example: no schedule, explicit limit, cooldown.
        let tease = include_str!("../../examples/routine-tease.js");
        let (t, td) = parse_routine(tease);
        assert!(errs(&td).is_empty(), "routine-tease.js: {td:?}");
        assert!(warns(&td).is_empty(), "routine-tease.js: {td:?}");
        let t = t.expect("parses");
        assert!(t.schedule.is_none());
        assert!(t.limit.is_some());
        assert!(t.cooldown_secs.is_some());

        let habit = include_str!("../../examples/habit.md");
        let (_, hd) = parse_habit(habit);
        assert!(errs(&hd).is_empty(), "habit.md: {hd:?}");
        assert!(warns(&hd).is_empty(), "habit.md: {hd:?}");

        let habit_time = include_str!("../../examples/habit-time.md");
        let (ht, htd) = parse_habit(habit_time);
        assert!(errs(&htd).is_empty(), "habit-time.md: {htd:?}");
        assert!(warns(&htd).is_empty(), "habit-time.md: {htd:?}");
        assert_eq!(ht.expect("parses").minutes, Some(40));

        let task = include_str!("../../examples/task.js");
        let (task, td2) = parse_task(task);
        assert!(errs(&td2).is_empty(), "task.js: {td2:?}");
        assert!(warns(&td2).is_empty(), "task.js: {td2:?}");
        assert!(!task.expect("parses").body.trim().is_empty());

        let store = include_str!("../../examples/store.json");
        let (_, sd) = parse_store_entry(store);
        assert!(errs(&sd).is_empty(), "store.json: {sd:?}");
        assert!(warns(&sd).is_empty(), "store.json: {sd:?}");
    }
}
