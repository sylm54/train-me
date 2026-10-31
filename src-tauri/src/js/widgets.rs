//! Widget prop validators — the Rust port of the old webview-side
//! validators (`src/widgets/registry.tsx` + the per-type validators in
//! `src/widgets/*.tsx`), minus nothing: every existing type moved verbatim
//! (error strings included) so author-facing errors read exactly as they
//! did under the iframe runtime.
//!
//! Validation is the runtime's job now: `show`/`w.set` validate here
//! (worker thread) before a record ever exists, and the webview renders
//! records whose props are already the validated, normalized shape.
//!
//! Framework props every widget accepts (validated here, consumed by the
//! webview Stage):
//!
//!   area  "full" | preset | { col, row, cols?, rows? }   (default per type)
//!   z     integer stack order, negatives behind           (default per type)
//!
//! Audio handles passed as prop values (the beatmeter's `sync`) arrive as
//! `{ "__audioRef": "<id>" }` markers (the worker's props conversion swaps
//! live handle objects for markers — a promise-carrying object can never
//! cross the JSON boundary). [`unwrap_audio_refs`] turns them back into
//! the bare id string before per-type validation, so validators see
//! `sync: "3"` exactly as they did before.

use serde_json::{Map, Value};

// ── Framework prop types ────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum Area {
    Full,
    Top,
    Bottom,
    Center,
    Left,
    Right,
    Rect { col: i64, row: i64, cols: i64, rows: i64 },
}

impl Area {
    fn from_prop(op: &str, id: &str, raw: &Value) -> Result<Area, String> {
        let preset = |s: &str| -> Option<Area> {
            match s {
                "full" => Some(Area::Full),
                "top" => Some(Area::Top),
                "bottom" => Some(Area::Bottom),
                "center" => Some(Area::Center),
                "left" => Some(Area::Left),
                "right" => Some(Area::Right),
                _ => None,
            }
        };
        let where_ = format!("widget \"{id}\"");
        match raw {
            Value::String(s) => preset(s).ok_or_else(|| {
                format!(
                    "{op}: {where_}: props.area \"{s}\" must be a preset \
                     (full/top/bottom/center/left/right) or {{ col, row, cols, rows }}"
                )
            }),
            Value::Object(rect) => {
                let pos_int = |key: &str| -> Result<i64, String> {
                    match rect.get(key) {
                        Some(Value::Number(n)) if n.is_i64() && n.as_i64().unwrap() >= 1 => {
                            Ok(n.as_i64().unwrap())
                        }
                        _ => Err(format!(
                            "{op}: {where_}: props.area.{key} must be a positive integer"
                        )),
                    }
                };
                let span = |key: &str| -> Result<i64, String> {
                    match rect.get(key) {
                        None => Ok(1),
                        Some(Value::Number(n)) if n.is_i64() && n.as_i64().unwrap() >= 1 => {
                            Ok(n.as_i64().unwrap())
                        }
                        _ => Err(format!(
                            "{op}: {where_}: props.area.{key} must be a positive integer"
                        )),
                    }
                };
                Ok(Area::Rect {
                    col: pos_int("col")?,
                    row: pos_int("row")?,
                    cols: span("cols")?,
                    rows: span("rows")?,
                })
            }
            _ => Err(format!(
                "{op}: {where_}: props.area must be a preset \
                 (full/top/bottom/center/left/right) or {{ col, row, cols, rows }}"
            )),
        }
    }
}

/// A widget type's framework-prop defaults (`layout` in the old registry).
fn layout_defaults(type_: &str) -> (Option<Area>, i64) {
    match type_ {
        // A background layer: full-bleed behind everything.
        "media" => (Some(Area::Full), -1),
        // A thin scrolling strip along the bottom edge of the grid.
        "beatmeter" => (
            Some(Area::Rect { col: 1, row: 6, cols: 6, rows: 1 }),
            0,
        ),
        _ => (None, 0),
    }
}

pub fn registered_widget_types() -> &'static [&'static str] {
    &[
        "text", "checklist", "buttons", "slider", "input", "tierlist", "timer", "media",
        "beatmeter", "voice", "lock",
    ]
}

/// The validated record props: per-type props plus the resolved framework
/// keys, plus the script-visible initial state snapshot.
pub struct ValidatedProps {
    pub type_: String,
    /// Per-type props (framework keys stripped) + `type` itself, so
    /// `w.set` patches can round-trip through validation unchanged.
    pub props: Map<String, Value>,
    pub area: Area,
    pub z: i64,
    pub initial_state: Map<String, Value>,
}

/// Validate a widget's full props object (as sent by `show`, or merged by
/// `w.set` — pass the op for the error prefix). Errors are author-facing.
pub fn validate_widget_props(
    op: &str,
    id: &str,
    raw: &Value,
) -> Result<ValidatedProps, String> {
    let where_ = format!("widget \"{id}\"");
    let Value::Object(map) = raw else {
        return Err(format!("{op}: {where_}: props must be an object"));
    };

    let type_ = match map.get("type") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(format!(
                "{op}: {where_}: props.type must be a widget type (registered: {})",
                registered_widget_types().join(", ")
            ))
        }
    };
    if !registered_widget_types().contains(&type_.as_str()) {
        return Err(format!(
            "{op}: {where_}: unknown widget type \"{type_}\" (registered: {})",
            registered_widget_types().join(", ")
        ));
    }

    let mut area = layout_defaults(&type_).0.unwrap_or(Area::Center);
    if let Some(raw_area) = map.get("area") {
        if !raw_area.is_null() {
            area = Area::from_prop(op, id, raw_area)?;
        }
    }
    let mut z = layout_defaults(&type_).1;
    if let Some(raw_z) = map.get("z") {
        match raw_z {
            Value::Number(n) if n.is_i64() => z = n.as_i64().unwrap(),
            _ => return Err(format!("{op}: {where_}: props.z must be an integer")),
        }
    }

    // Per-type props: framework keys stripped, audio-ref markers unwrapped.
    let mut rest = Map::new();
    for (k, v) in map {
        if k == "type" || k == "area" || k == "z" {
            continue;
        }
        rest.insert(k.clone(), unwrap_audio_ref(v));
    }

    let (props, initial_state) = validate_per_type(&type_, &rest)
        .map_err(|e| format!("{op}: {where_} ({type_}): {e}"))?;

    let mut out = Map::new();
    out.insert("type".into(), Value::String(type_.clone()));
    for (k, v) in props {
        out.insert(k, v);
    }
    Ok(ValidatedProps { type_, props: out, area, z, initial_state })
}

/// `{"__audioRef": "3"}` → `"3"` (one level deep — handles only ever
/// appear as prop values). Anything else passes through untouched.
fn unwrap_audio_ref(v: &Value) -> Value {
    if let Value::Object(map) = v {
        if map.len() == 1 {
            if let Some(Value::String(id)) = map.get("__audioRef") {
                return Value::String(id.clone());
            }
        }
    }
    v.clone()
}

// ── Shared prop helpers ─────────────────────────────────────────────────────

fn want_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("props.{key} must be a string when present")),
    }
}

fn string_array(map: &Map<String, Value>, key: &str, min: usize) -> Result<Option<Vec<String>>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() < min || !items.iter().all(|i| matches!(i, Value::String(_))) {
                return Err(match min {
                    0 => "must be an array of strings".to_string(),
                    _ => format!("must be a non-empty array of strings"),
                });
            }
            Ok(Some(
                items.iter().map(|i| i.as_str().unwrap().to_string()).collect(),
            ))
        }
        Some(_) => Err(match min {
            0 => format!("props.{key} must be an array of strings"),
            _ => format!("props.{key} must be a non-empty array of strings"),
        }),
    }
}

fn want_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("props.{key} must be a boolean when present")),
    }
}

fn want_finite_f64(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite()).map(Some).ok_or_else(|| format!("props.{key} must be a number")),
        Some(_) => Err(format!("props.{key} must be a number")),
    }
}

// ── Per-type validators ─────────────────────────────────────────────────────

/// Validate the per-type props (framework keys already stripped) and
/// produce the validated props map + the initial state snapshot.
fn validate_per_type(type_: &str, p: &Map<String, Value>) -> Result<(Map<String, Value>, Map<String, Value>), String> {
    match type_ {
        "text" => {
            let text = p.get("text").and_then(Value::as_str).ok_or("props.text must be a string (markdown)")?.to_string();
            let title = want_string(p, "title")?;
            let mut out = Map::new();
            out.insert("text".into(), Value::String(text));
            if let Some(t) = title { out.insert("title".into(), Value::String(t)); }
            Ok((out, Map::new()))
        }
        "checklist" => {
            let items = string_array(p, "items", 1)?.ok_or("props.items must be a non-empty array of strings")?;
            let title = want_string(p, "title")?;
            let mut out = Map::new();
            out.insert("items".into(), Value::Array(items.iter().cloned().map(Value::String).collect()));
            if let Some(t) = title { out.insert("title".into(), Value::String(t)); }
            let mut state = Map::new();
            state.insert("checked".into(), Value::Array(vec![Value::Bool(false); items.len()]));
            Ok((out, state))
        }
        "buttons" => {
            let items = string_array(p, "items", 1)?.ok_or("props.items must be a non-empty array of strings")?;
            let prompt = want_string(p, "prompt")?;
            let mut out = Map::new();
            out.insert("items".into(), Value::Array(items.iter().cloned().map(Value::String).collect()));
            if let Some(v) = prompt { out.insert("prompt".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("picked".into(), Value::Null);
            Ok((out, state))
        }
        "slider" => {
            let min = want_finite_f64(p, "min")?.ok_or("props.min must be a number")?;
            let max = want_finite_f64(p, "max")?.ok_or("props.max must be a number")?;
            if max < min {
                return Err(format!("props.max ({max}) must be >= props.min ({min})"));
            }
            let step = match p.get("step") {
                None | Some(Value::Null) => 1.0,
                Some(_) => {
                    let s = want_finite_f64(p, "step")?.ok_or("props.step must be a positive number when present")?;
                    if s <= 0.0 {
                        return Err("props.step must be a positive number when present".into());
                    }
                    s
                }
            };
            let initial = match want_finite_f64(p, "initial")? {
                None => snap(min + (max - min) / 2.0, min, max, step),
                Some(v) => snap(v, min, max, step),
            };
            let label = want_string(p, "label")?;
            let mut out = Map::new();
            out.insert("min".into(), json_num(min));
            out.insert("max".into(), json_num(max));
            out.insert("step".into(), json_num(step));
            out.insert("initial".into(), json_num(initial));
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("value".into(), json_num(initial));
            Ok((out, state))
        }
        "input" => {
            let submit = p.get("submit").and_then(Value::as_str).filter(|s| !s.is_empty())
                .ok_or("props.submit must be a non-empty string (button text)")?.to_string();
            let label = want_string(p, "label")?;
            let placeholder = want_string(p, "placeholder")?;
            let multiline = want_bool(p, "multiline")?.unwrap_or(false);
            let mut out = Map::new();
            out.insert("submit".into(), Value::String(submit));
            out.insert("multiline".into(), Value::Bool(multiline));
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            if let Some(v) = placeholder { out.insert("placeholder".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("text".into(), Value::String(String::new()));
            Ok((out, state))
        }
        "tierlist" => {
            let unique_array = |key: &str| -> Result<Vec<String>, String> {
                let items = match p.get(key) {
                    Some(Value::Array(items)) => items,
                    _ => return Err(format!("props.{key} must be an array of at least two non-empty strings")),
                };
                if items.len() < 2 || !items.iter().all(|i| i.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false)) {
                    return Err(format!("props.{key} must be an array of at least two non-empty strings"));
                }
                let list: Vec<String> = items.iter().map(|i| i.as_str().unwrap().to_string()).collect();
                let mut seen = std::collections::HashSet::new();
                if !list.iter().all(|s| seen.insert(s.clone())) {
                    return Err(format!("props.{key} entries must be unique"));
                }
                Ok(list)
            };
            let tiers = unique_array("tiers")?;
            let items = unique_array("items")?;
            let prompt = want_string(p, "prompt")?;
            let mut out = Map::new();
            out.insert("tiers".into(), Value::Array(tiers.into_iter().map(Value::String).collect()));
            out.insert("items".into(), Value::Array(items.into_iter().map(Value::String).collect()));
            if let Some(v) = prompt { out.insert("prompt".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("placement".into(), Value::Object(Map::new()));
            Ok((out, state))
        }
        "timer" => {
            let duration = want_finite_f64(p, "duration")?.filter(|d| d > &0.0)
                .ok_or("props.duration must be a positive number of seconds")?;
            let mode = p.get("mode").and_then(Value::as_str);
            let mode = match mode {
                Some("down") => "down",
                Some("up") => "up",
                _ => return Err("props.mode must be \"down\" or \"up\"".into()),
            };
            let label = want_string(p, "label")?;
            let mut out = Map::new();
            out.insert("duration".into(), json_num(duration));
            out.insert("mode".into(), Value::String(mode.into()));
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("seconds".into(), json_num(if mode == "down" { duration } else { 0.0 }));
            Ok((out, state))
        }
        "media" => {
            let props = validate_media_props(p)?;
            Ok((props, Map::new()))
        }
        "beatmeter" => {
            let bpm = want_finite_f64(p, "bpm")?.filter(|v| v > &0.0).ok_or("props.bpm must be a positive number")?;
            let mut pattern = "x".to_string();
            if let Some(raw) = p.get("pattern") {
                let s = raw.as_str().filter(|s| !s.is_empty())
                    .ok_or("props.pattern must be a string of X (accent), x (normal), . (rest)")?;
                if !s.chars().all(|c| c == 'X' || c == 'x' || c == '.') {
                    return Err(format!(
                        "props.pattern character \"{}\" is invalid — only X (accent), x (normal), . (rest) are allowed",
                        s.chars().find(|c| *c != 'X' && *c != 'x' && *c != '.').unwrap_or('?')
                    ));
                }
                if !s.contains('X') && !s.contains('x') {
                    return Err(format!("props.pattern \"{s}\" has no X or x — every beat would be silent"));
                }
                pattern = s.to_string();
            }
            let sound = match p.get("sound") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(_) => return Err("props.sound must be a non-empty sandbox-relative path".into()),
            };
            let volume = match want_finite_f64(p, "volume")? {
                None => 0.5,
                Some(v) if (0.0..=1.5).contains(&v) => v,
                Some(_) => return Err("props.volume must be a number between 0 and 1.5".into()),
            };
            let accent_gain = match want_finite_f64(p, "accentGain")? {
                None => 1.5,
                Some(v) if v >= 0.0 => v,
                Some(_) => return Err("props.accentGain must be a non-negative number".into()),
            };
            let sync = match p.get("sync") {
                None | Some(Value::Null) => None,
                // The props conversion already unwrapped a `{ __audioRef }`
                // marker to the bare handle id; anything else here was
                // never a ScriptHandle.
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(_) => return Err("props.sync must be the audio handle returned by audio.play".into()),
            };
            let mut out = Map::new();
            out.insert("bpm".into(), json_num(bpm));
            out.insert("pattern".into(), Value::String(pattern));
            if let Some(v) = sound { out.insert("sound".into(), Value::String(v)); }
            out.insert("volume".into(), json_num(volume));
            out.insert("accentGain".into(), json_num(accent_gain));
            if let Some(v) = sync { out.insert("sync".into(), Value::String(v)); }
            Ok((out, Map::new()))
        }
        "voice" => {
            const ALL_ANALYZERS: &[&str] = &[
                "pitch", "resonance", "intonation", "weight", "loudness", "genderspace",
            ];
            let analyzers = match p.get("analyzers") {
                None | Some(Value::Null) => ALL_ANALYZERS.iter().map(|s| s.to_string()).collect(),
                Some(Value::String(s)) => {
                    let list: Vec<String> = s.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).map(String::from).collect();
                    check_analyzers(&list, ALL_ANALYZERS)?;
                    list
                }
                Some(Value::Array(items)) => {
                    let list: Vec<String> = items.iter().filter_map(Value::as_str).map(String::from).collect();
                    check_analyzers(&list, ALL_ANALYZERS)?;
                    list
                }
                Some(_) => {
                    return Err(format!(
                        "props.analyzers must be an array or a comma string ({})",
                        ALL_ANALYZERS.join(", ")
                    ))
                }
            };
            let positive = |key: &str| -> Result<Option<f64>, String> {
                want_finite_f64(p, key)?
                    .map(|v| if v > 0.0 { Ok(v) } else { Err(format!("props.{key} must be a positive number")) })
                    .transpose()
            };
            let min_hz = positive("minHz")?;
            let max_hz = positive("maxHz")?;
            if let (Some(min), Some(max)) = (min_hz, max_hz) {
                if min >= max {
                    return Err("props.minHz must be below props.maxHz".into());
                }
            }
            let target_hz = positive("targetHz")?;
            let target_centroid = positive("targetCentroid")?;
            let target_db = match p.get("targetDb") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_f64().filter(|v| v.is_finite()).ok_or("props.targetDb must be a number")?),
            };
            let duration = match p.get("duration") {
                None | Some(Value::Null) => 60.0,
                Some(v) => {
                    let d = parse_duration_secs(v, "props.duration")?;
                    if !d.is_finite() || d <= 0.0 {
                        return Err("props.duration must be a positive number of seconds".into());
                    }
                    d
                }
            };
            let unit_range = |key: &str, fallback: f64| -> Result<f64, String> {
                match p.get(key) {
                    None | Some(Value::Null) => Ok(fallback),
                    Some(v) => v.as_f64().filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                        .ok_or_else(|| format!("props.{key} must be a number between 0 and 1")),
                }
            };
            let required_score = unit_range("requiredScore", 0.75)?;
            let hold_ratio = unit_range("holdRatio", 0.0)?;
            let mut out = Map::new();
            out.insert("analyzers".into(), Value::Array(analyzers.into_iter().map(Value::String).collect()));
            if let Some(v) = min_hz { out.insert("minHz".into(), json_num(v)); }
            if let Some(v) = max_hz { out.insert("maxHz".into(), json_num(v)); }
            if let Some(v) = target_hz { out.insert("targetHz".into(), json_num(v)); }
            if let Some(v) = target_centroid { out.insert("targetCentroid".into(), json_num(v)); }
            if let Some(v) = target_db { out.insert("targetDb".into(), json_num(v)); }
            out.insert("requiredScore".into(), json_num(required_score));
            out.insert("holdRatio".into(), json_num(hold_ratio));
            out.insert("duration".into(), json_num(duration));
            let mut state = Map::new();
            state.insert("recording".into(), Value::Bool(false));
            Ok((out, state))
        }
        "lock" => {
            let state = p.get("state").and_then(Value::as_str);
            let state = match state {
                Some("locked") | Some("unlocked") => state.unwrap(),
                _ => return Err("props.state must be \"locked\" or \"unlocked\"".into()),
            };
            let mut out = Map::new();
            out.insert("state".into(), Value::String(state.into()));
            Ok((out, Map::new()))
        }
        other => Err(format!("unknown widget type \"{other}\"")),
    }
}

fn check_analyzers(list: &[String], all: &[&str]) -> Result<(), String> {
    if let Some(unknown) = list.iter().find(|id| !all.contains(&id.as_str())) {
        return Err(format!(
            "props.analyzers has unknown tracker \"{unknown}\" (known: {})",
            all.join(", ")
        ));
    }
    if list.is_empty() {
        return Err(format!(
            "props.analyzers must name at least one tracker ({})",
            all.join(", ")
        ));
    }
    Ok(())
}

/// `"90s"` / `"5m"` / `"1h"` / `"2d"` → seconds (the old grammar).
fn parse_duration_secs(raw: &Value, what: &str) -> Result<f64, String> {
    match raw {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => {
            let t = s.trim();
            let (num, unit) = t.split_at(t.len().saturating_sub(1));
            let mult = match unit {
                "s" => 1.0,
                "m" => 60.0,
                "h" => 3600.0,
                "d" => 86400.0,
                _ => return Err(format!("{what} must be seconds (number) or like \"90s\"/\"5m\"")),
            };
            match num.parse::<f64>() {
                Ok(v) if v.is_finite() => Ok(v * mult),
                _ => Err(format!("{what} must be seconds (number) or like \"90s\"/\"5m\"")),
            }
        }
        _ => Err(format!("{what} must be seconds (number) or like \"90s\"/\"5m\"")),
    }
}

/// Snap a slider value to its step grid, clamped into range (the old
/// slider's normalization, so `w.state.value` and the thumb agree).
fn snap(value: f64, min: f64, max: f64, step: f64) -> f64 {
    let clamped = value.clamp(min, max);
    let steps = ((clamped - min) / step).round();
    (min + steps * step).clamp(min, max)
}

fn json_num(v: f64) -> Value {
    serde_json::Number::from_f64(v).map(Value::Number).unwrap_or(Value::Null)
}

// ── media ───────────────────────────────────────────────────────────────────

const KNOWN_SOURCES: &[&str] = &["redgifs"];
const KNOWN_EFFECTS: &[&str] = &[
    "cut", "zoom", "pulse", "flash", "shake", "grayscale", "sepia", "contrast", "blur",
    "vignette", "scanlines",
];
const KNOWN_ORDERS: &[&str] = &["top", "top7", "top28", "latest", "score", "trending"];
const DEFAULT_EVERY_MIN: f64 = 5.0;
const DEFAULT_EVERY_MAX: f64 = 9.0;
const DEFAULT_COUNT: i64 = 16;

/// Comma-separated string or array → trimmed, lowercased, de-duplicated
/// list (mirrors `visual::parse_attr_list`).
fn attr_list(value: &Value, prop: &str) -> Result<Vec<String>, String> {
    let items: Vec<Value> = match value {
        Value::String(s) => s.split(',').map(|p| Value::String(p.to_string())).collect(),
        Value::Array(items) => items.clone(),
        _ => {
            return Err(format!(
                "props.{prop} must be a comma-separated string or an array of strings"
            ))
        }
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(format!(
                "props.{prop} must be a comma-separated string or an array of strings"
            ));
        };
        let v = s.trim().to_lowercase();
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    }
    Ok(out)
}

fn string_list(value: &Value, prop: &str) -> Result<Vec<String>, String> {
    let items: Vec<Value> = match value {
        Value::String(s) => vec![Value::String(s.clone())],
        Value::Array(items) => items.clone(),
        _ => return Err(format!("props.{prop} must be a string or an array of strings")),
    };
    let mut out = Vec::new();
    for item in items {
        match item.as_str() {
            Some(s) if !s.trim().is_empty() => out.push(s.to_string()),
            _ => return Err(format!("props.{prop} entries must be non-empty strings")),
        }
    }
    Ok(out)
}

/// `every`: a number of seconds or a `"4..8"` range string (mirrors
/// `visual::parse_every`).
fn parse_every(value: &Value) -> Result<(f64, f64), String> {
    if let Value::Number(n) = value {
        let v = n.as_f64().unwrap_or(f64::NAN);
        if !v.is_finite() || v <= 0.0 {
            return Err("props.every must be a positive number of seconds".into());
        }
        return Ok((v, v));
    }
    let Value::String(s) = value else {
        return Err("props.every must be a number of seconds or a \"min..max\" range string".into());
    };
    let parts: Vec<&str> = s.trim().split("..").collect();
    if parts.len() != 2 || parts[1].trim().is_empty() {
        return Err(format!("props.every \"{s}\" must be a number or a \"min..max\" range"));
    }
    let lo: f64 = parts[0].trim().parse().unwrap_or(f64::NAN);
    let hi: f64 = parts[1].trim().parse().unwrap_or(f64::NAN);
    if !lo.is_finite() || !hi.is_finite() || lo <= 0.0 || hi < lo {
        return Err(format!("props.every \"{s}\" must be a positive range with min ≤ max"));
    }
    Ok((lo, hi))
}

/// Validate `media` props (the full old `validateMediaProps`, verbatim
/// semantics — the normalized shape the webview component consumes).
fn validate_media_props(p: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let files = match p.get("file") {
        None | Some(Value::Null) => None,
        Some(v) => Some(string_list(v, "file")?),
    };
    let urls = match p.get("url") {
        None | Some(Value::Null) => None,
        Some(v) => Some(string_list(v, "url")?),
    };
    if files.is_some() && urls.is_some() {
        return Err("props.file and props.url are exclusive — pick one slide source".into());
    }

    let mut source = "redgifs".to_string();
    if files.is_none() && urls.is_none() {
        if let Some(v) = p.get("source") {
            let s = v.as_str().filter(|s| !s.is_empty())
                .ok_or("props.source must be a non-empty string")?;
            source = s.to_string();
            if !KNOWN_SOURCES.contains(&source.as_str()) {
                return Err(format!(
                    "props.source \"{source}\" is not a known source ({})",
                    KNOWN_SOURCES.join(", ")
                ));
            }
        }
    }

    let mut every = (DEFAULT_EVERY_MIN, DEFAULT_EVERY_MAX);
    if p.contains_key("bpm") && p.contains_key("every") {
        return Err("props.bpm and props.every are exclusive — pick one tempo".into());
    }
    if let Some(v) = p.get("bpm") {
        let bpm = v.as_f64().filter(|v| v.is_finite() && *v > 0.0)
            .ok_or("props.bpm must be a positive number")?;
        every = (60.0 / bpm, 60.0 / bpm);
    } else if let Some(v) = p.get("every") {
        if !v.is_null() {
            every = parse_every(v)?;
        }
    }

    let mut count = DEFAULT_COUNT;
    if let Some(v) = p.get("count") {
        let c = v.as_i64().filter(|c| (1..=40).contains(c))
            .ok_or("props.count must be an integer between 1 and 40")?;
        count = c;
    }

    let mut captions = "off".to_string();
    if let Some(v) = p.get("captions") {
        match v.as_str() {
            Some("off") | Some("meta") => captions = v.as_str().unwrap().to_string(),
            _ => return Err("props.captions must be \"off\" or \"meta\"".into()),
        }
    }

    let effects = match p.get("effect") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => {
            let list = attr_list(v, "effect")?;
            for e in &list {
                if !KNOWN_EFFECTS.contains(&e.as_str()) {
                    return Err(format!(
                        "props.effect \"{e}\" is not a known effect ({})",
                        KNOWN_EFFECTS.join(", ")
                    ));
                }
            }
            list
        }
    };

    let mut order = None;
    if let Some(v) = p.get("order") {
        let s = v.as_str().ok_or("props.order must be a string")?.to_string();
        if files.is_none() && urls.is_none() && !KNOWN_ORDERS.contains(&s.as_str()) {
            return Err(format!(
                "props.order \"{s}\" is not a known order ({})",
                KNOWN_ORDERS.join(", ")
            ));
        }
        order = Some(s);
    }

    let mut query = None;
    if let Some(v) = p.get("query") {
        query = Some(v.as_str().ok_or("props.query must be a string")?.to_string());
    }

    let lines = match p.get("lines") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => string_list(v, "lines")?,
    };

    let mut out = Map::new();
    out.insert("source".into(), Value::String(source));
    let attr_or_empty = |key: &str| -> Result<Value, String> {
        match p.get(key) {
            None | Some(Value::Null) => Ok(Value::Array(Vec::new())),
            Some(v) => Ok(Value::Array(attr_list(v, key)?.into_iter().map(Value::String).collect())),
        }
    };
    out.insert("niches".into(), attr_or_empty("niche")?);
    out.insert("tags".into(), attr_or_empty("tags")?);
    out.insert("block".into(), attr_or_empty("block")?);
    if let Some(q) = query { out.insert("query".into(), Value::String(q)); }
    if let Some(o) = order { out.insert("order".into(), Value::String(o)); }
    out.insert("everyMin".into(), json_num(every.0));
    out.insert("everyMax".into(), json_num(every.1));
    out.insert("count".into(), Value::Number(count.into()));
    out.insert("captions".into(), Value::String(captions));
    out.insert("effects".into(), Value::Array(effects.into_iter().map(Value::String).collect()));
    out.insert("lines".into(), Value::Array(lines.into_iter().map(Value::String).collect()));
    if let Some(f) = files { out.insert("files".into(), Value::Array(f.into_iter().map(Value::String).collect())); }
    if let Some(u) = urls { out.insert("urls".into(), Value::Array(u.into_iter().map(Value::String).collect())); }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_validates_and_defaults() {
        let v = validate_widget_props("show", "a", &json!({"type": "text", "text": "hi"})).unwrap();
        assert_eq!(v.props.get("text").unwrap(), "hi");
        assert_eq!(v.area, Area::Center);
        assert_eq!(v.z, 0);
    }

    #[test]
    fn media_layout_default_and_validation() {
        let v = validate_widget_props(
            "show",
            "bg",
            &json!({"type": "media", "niche": "A, b,b", "every": "4..8"}),
        )
        .unwrap();
        assert_eq!(v.area, Area::Full);
        assert_eq!(v.z, -1);
        assert_eq!(v.props.get("niches"), Some(&json!(["a", "b"])));
        assert_eq!(v.props.get("everyMin"), Some(&json!(4.0)));
        assert_eq!(v.props.get("everyMax"), Some(&json!(8.0)));
    }

    #[test]
    fn audio_ref_unwraps_to_bare_id() {
        let v = validate_widget_props(
            "show",
            "pace",
            &json!({"type": "beatmeter", "bpm": 100, "sync": {"__audioRef": "3"}}),
        )
        .unwrap();
        assert_eq!(v.props.get("sync"), Some(&json!("3")));
    }

    #[test]
    fn unknown_type_and_bad_props_error() {
        assert!(validate_widget_props("show", "a", &json!({"type": "nope"})).is_err());
        assert!(validate_widget_props("show", "a", &json!({"type": "text"})).is_err());
        assert!(validate_widget_props("show", "a", &json!({"type": "text", "text": "x", "area": "diagonal"})).is_err());
        assert!(validate_widget_props("show", "a", &json!({"type": "slider", "min": 5, "max": 1})).is_err());
    }

    #[test]
    fn slider_snaps_initial() {
        let v = validate_widget_props(
            "show",
            "s",
            &json!({"type": "slider", "min": 0, "max": 10, "step": 3, "initial": 4}),
        )
        .unwrap();
        assert_eq!(v.props.get("initial"), Some(&json!(3.0)));
        assert_eq!(v.initial_state.get("value"), Some(&json!(3.0)));
    }
}
