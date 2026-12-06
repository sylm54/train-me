//! Widget prop validators — the Rust port of the old webview-side
//! validators (`src/widgets/registry.tsx` + the per-type validators in
//! `src/widgets/*.tsx`), moved here when the runtime did, and the single
//! source of truth for the widget grammar: `show`/`w.set` validate here
//! (worker thread) before a record ever exists, and the webview renders
//! records whose props are already the validated, normalized shape. The
//! webview registry keeps only components + defensive defaults.
//!
//! Layout model: the Stage is a vertical flow of self-sizing blocks —
//! there are NO framework placement props (`area`/`z` are gone; overlay
//! composition is the `stack` widget's job). Every prop below is per-type.
//!
//! Audio handles passed as prop values (the beatmeter's `sync`) arrive as
//! `{ "__audioRef": "<id>" }` markers (the worker's props conversion swaps
//! live handle objects for markers — a promise-carrying object can never
//! cross the JSON boundary). [`unwrap_audio_ref`] turns them back into
//! the bare id string before per-type validation, so validators see
//! `sync: "3"` exactly as scripts intend.

use serde_json::{Map, Value};

pub fn registered_widget_types() -> &'static [&'static str] {
    &[
        "text", "checklist", "buttons", "slider", "input", "tierlist", "timer", "media",
        "beatmeter", "voice", "lock", "stack", "progress", "stat", "chart", "multiselect",
        "rating", "ranking", "tiergrid", "boolgrid", "items",
    ]
}

/// The validated record props plus the script-visible initial state
/// snapshot.
pub struct ValidatedProps {
    pub type_: String,
    /// Validated per-type props + `type` itself, so `w.set` patches can
    /// round-trip through validation unchanged.
    pub props: Map<String, Value>,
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

    // Per-type props: `type` stripped, audio-ref markers unwrapped.
    let mut rest = Map::new();
    for (k, v) in map {
        if k == "type" {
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
    Ok(ValidatedProps { type_, props: out, initial_state })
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
            question_extras(p, &mut out)?;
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
            let prompt = want_string(p, "prompt")?;
            let placeholder = want_string(p, "placeholder")?;
            let multiline = want_bool(p, "multiline")?.unwrap_or(false);
            let mut out = Map::new();
            out.insert("submit".into(), Value::String(submit));
            out.insert("multiline".into(), Value::Bool(multiline));
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            // `prompt` is the question shown above the field (the other
            // question widgets' key); `label` stays as the small caption.
            if let Some(v) = prompt { out.insert("prompt".into(), Value::String(v)); }
            if let Some(v) = placeholder { out.insert("placeholder".into(), Value::String(v)); }
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert("text".into(), Value::String(String::new()));
            Ok((out, state))
        }
        "tierlist" => {
            let tiers = unique_labels(p, "tiers", 2)?;
            let items = unique_labels(p, "items", 2)?;
            let prompt = want_string(p, "prompt")?;
            let mut out = Map::new();
            out.insert("tiers".into(), Value::Array(tiers.into_iter().map(Value::String).collect()));
            out.insert("items".into(), Value::Array(items.into_iter().map(Value::String).collect()));
            if let Some(v) = prompt { out.insert("prompt".into(), Value::String(v)); }
            question_extras(p, &mut out)?;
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
        "stack" => {
            let children = match p.get("children") {
                Some(Value::Array(items)) => items,
                _ => return Err("props.children must be an array of { place, widget } specs".into()),
            };
            let children = validate_stack_children(children)?;
            let min_h = match want_finite_f64(p, "minH")? {
                None => 0.0,
                Some(v) if v >= 0.0 => v,
                Some(_) => return Err("props.minH must be a non-negative number of pixels".into()),
            };
            let gap = match want_finite_f64(p, "gap")? {
                None => 0.0,
                Some(v) if v >= 0.0 => v,
                Some(_) => return Err("props.gap must be a non-negative number of pixels".into()),
            };
            let mut out = Map::new();
            out.insert("children".into(), Value::Array(children));
            out.insert("minH".into(), json_num(min_h));
            out.insert("gap".into(), json_num(gap));
            Ok((out, Map::new()))
        }
        "progress" => {
            let value = want_finite_f64(p, "value")?
                .ok_or("props.value must be a number between 0 and 1")?;
            if !(0.0..=1.0).contains(&value) {
                return Err(format!("props.value ({value}) must be between 0 and 1"));
            }
            let label = want_string(p, "label")?;
            let tone = want_tone(p, "tone")?;
            let striped = want_bool(p, "striped")?.unwrap_or(false);
            let mut out = Map::new();
            out.insert("value".into(), json_num(value));
            out.insert("tone".into(), Value::String(tone));
            out.insert("striped".into(), Value::Bool(striped));
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("value".into(), json_num(value));
            Ok((out, state))
        }
        "stat" => {
            let rows = match p.get("rows") {
                Some(Value::Array(items)) if !items.is_empty() => items,
                Some(Value::Array(_)) => {
                    return Err("props.rows must be a non-empty array of { label, value } rows".into())
                }
                _ => return Err("props.rows must be a non-empty array of { label, value } rows".into()),
            };
            let mut out_rows = Vec::with_capacity(rows.len());
            for (i, row) in rows.iter().enumerate() {
                let Value::Object(map) = row else {
                    return Err(format!("props.rows[{i}] must be a {{ label, value, hint? }} object"));
                };
                let label = match map.get("label") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => return Err(format!("props.rows[{i}].label must be a non-empty string")),
                };
                let value = match map.get("value") {
                    Some(Value::String(s)) => Value::String(s.clone()),
                    Some(Value::Number(_)) => map.get("value").unwrap().clone(),
                    _ => return Err(format!(
                        "props.rows[{i}].value must be a string or number"
                    )),
                };
                let mut out = Map::new();
                out.insert("label".into(), Value::String(label));
                out.insert("value".into(), value);
                if let Some(Value::String(h)) = map.get("hint") {
                    if !h.is_empty() {
                        out.insert("hint".into(), Value::String(h.clone()));
                    }
                } else if map.get("hint").map(|h| !h.is_null()).unwrap_or(false) {
                    return Err(format!("props.rows[{i}].hint must be a string"));
                }
                if let Some(k) = map.keys().find(|k| k.as_str() != "label" && k.as_str() != "value" && k.as_str() != "hint") {
                    return Err(format!("props.rows[{i}].{k} is not a row key (label/value/hint)"));
                }
                out_rows.push(Value::Object(out));
            }
            let title = want_string(p, "title")?;
            let mut out = Map::new();
            out.insert("rows".into(), Value::Array(out_rows));
            if let Some(t) = title { out.insert("title".into(), Value::String(t)); }
            Ok((out, Map::new()))
        }
        "chart" => {
            let kind = match p.get("kind").and_then(Value::as_str) {
                Some("sparkline") | Some("bars") => p.get("kind").unwrap().as_str().unwrap().to_string(),
                _ => return Err("props.kind must be \"sparkline\" or \"bars\"".into()),
            };
            let data = match p.get("data") {
                Some(Value::Array(items)) if !items.is_empty() => {
                    let mut nums = Vec::with_capacity(items.len());
                    for (i, item) in items.iter().enumerate() {
                        let n = item.as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
                            format!("props.data[{i}] must be a finite number")
                        })?;
                        nums.push(json_num(n));
                    }
                    nums
                }
                _ => return Err("props.data must be a non-empty array of numbers".into()),
            };
            let min = want_finite_f64(p, "min")?;
            let max = want_finite_f64(p, "max")?;
            if let (Some(min), Some(max)) = (min, max) {
                if max < min {
                    return Err(format!("props.max ({max}) must be >= props.min ({min})"));
                }
            }
            let label = want_string(p, "label")?;
            let tone = want_tone(p, "tone")?;
            let mut out = Map::new();
            out.insert("kind".into(), Value::String(kind));
            out.insert("data".into(), Value::Array(data));
            out.insert("tone".into(), Value::String(tone));
            if let Some(v) = min { out.insert("min".into(), json_num(v)); }
            if let Some(v) = max { out.insert("max".into(), json_num(v)); }
            if let Some(v) = label { out.insert("label".into(), Value::String(v)); }
            let mut state = Map::new();
            state.insert("data".into(), out.get("data").unwrap().clone());
            Ok((out, state))
        }
        "multiselect" => {
            let items = unique_labels(p, "items", 1)?;
            let min = want_count(p, "min", items.len())?.unwrap_or(0);
            let max = want_count(p, "max", items.len())?.unwrap_or(items.len());
            if max < min {
                return Err(format!("props.max ({max}) must be >= props.min ({min})"));
            }
            if min > items.len() {
                return Err(format!(
                    "props.min ({min}) is above the number of items ({})",
                    items.len()
                ));
            }
            let initial = labels_subset(p, "initial", &items)?;
            if initial.len() < min || initial.len() > max {
                return Err(format!(
                    "props.initial selects {} items — it must select between min ({min}) and max ({max})",
                    initial.len()
                ));
            }
            let mut out = Map::new();
            out.insert("items".into(), Value::Array(items.iter().cloned().map(Value::String).collect()));
            out.insert("min".into(), Value::Number((min as u64).into()));
            out.insert("max".into(), Value::Number((max as u64).into()));
            out.insert(
                "initial".into(),
                Value::Array(initial.iter().cloned().map(Value::String).collect()),
            );
            out.insert("submit".into(), Value::String(submit_label(p, "Continue")?));
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert(
                "picked".into(),
                Value::Array(initial.iter().cloned().map(Value::String).collect()),
            );
            Ok((out, state))
        }
        "rating" => {
            let min = want_int(p, "min")?.unwrap_or(1.0);
            let max = want_int(p, "max")?.unwrap_or(10.0);
            if max <= min {
                return Err(format!("props.max ({max}) must be above props.min ({min})"));
            }
            if max - min > 50.0 {
                return Err("props.min..props.max may span at most 50 steps".into());
            }
            let min_label = want_string(p, "minLabel")?;
            let max_label = want_string(p, "maxLabel")?;
            let initial = match want_int(p, "initial")? {
                None => Value::Null,
                Some(v) if v >= min && v <= max => json_num(v),
                Some(v) => {
                    return Err(format!(
                        "props.initial ({v}) must be between min ({min}) and max ({max})"
                    ))
                }
            };
            let mut out = Map::new();
            out.insert("min".into(), json_num(min));
            out.insert("max".into(), json_num(max));
            if let Some(v) = min_label { out.insert("minLabel".into(), Value::String(v)); }
            if let Some(v) = max_label { out.insert("maxLabel".into(), Value::String(v)); }
            if !initial.is_null() { out.insert("initial".into(), initial.clone()); }
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert("value".into(), initial);
            Ok((out, state))
        }
        "ranking" => {
            let items = unique_labels(p, "items", 2)?;
            // The order the board opens in: the items as given, or the
            // permutation `initial` names.
            let initial = match p.get("initial") {
                None | Some(Value::Null) => items.clone(),
                Some(Value::Array(given)) => {
                    let given: Vec<String> = given
                        .iter()
                        .map(|i| i.as_str().unwrap_or_default().to_string())
                        .collect();
                    let mut sorted_given = given.clone();
                    let mut sorted_items = items.clone();
                    sorted_given.sort();
                    sorted_items.sort();
                    if sorted_given != sorted_items {
                        return Err(
                            "props.initial must list every item of props.items exactly once".into(),
                        );
                    }
                    given
                }
                Some(_) => return Err("props.initial must be an array of the items, best first".into()),
            };
            let mut out = Map::new();
            out.insert("items".into(), Value::Array(items.iter().cloned().map(Value::String).collect()));
            out.insert("initial".into(), Value::Array(initial.iter().cloned().map(Value::String).collect()));
            out.insert("submit".into(), Value::String(submit_label(p, "Continue")?));
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert("order".into(), Value::Array(initial.iter().cloned().map(Value::String).collect()));
            Ok((out, state))
        }
        "tiergrid" => {
            let rows = unique_labels(p, "rows", 2)?;
            let cols = unique_labels(p, "cols", 2)?;
            let items = unique_labels(p, "items", 1)?;
            let row_label = want_string(p, "rowLabel")?;
            let col_label = want_string(p, "colLabel")?;
            let mut out = Map::new();
            out.insert("rows".into(), Value::Array(rows.into_iter().map(Value::String).collect()));
            out.insert("cols".into(), Value::Array(cols.into_iter().map(Value::String).collect()));
            out.insert("items".into(), Value::Array(items.into_iter().map(Value::String).collect()));
            if let Some(v) = row_label { out.insert("rowLabel".into(), Value::String(v)); }
            if let Some(v) = col_label { out.insert("colLabel".into(), Value::String(v)); }
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert("placement".into(), Value::Object(Map::new()));
            Ok((out, state))
        }
        "boolgrid" => {
            let rows = unique_labels(p, "rows", 1)?;
            let cols = unique_labels(p, "cols", 1)?;
            let row_label = want_string(p, "rowLabel")?;
            let col_label = want_string(p, "colLabel")?;
            // `initial`: `{ [row]: [col, …] }` — the boxes that open ticked.
            let mut initial = Map::new();
            match p.get("initial") {
                None | Some(Value::Null) => {}
                Some(Value::Object(given)) => {
                    for (row, ticked) in given {
                        if !rows.iter().any(|r| r == row) {
                            return Err(format!(
                                "props.initial keys must be rows (got \"{row}\")"
                            ));
                        }
                        let Value::Array(ticked) = ticked else {
                            return Err(format!(
                                "props.initial.{row} must be an array of column labels"
                            ));
                        };
                        let mut list = Vec::new();
                        for col in ticked {
                            match col.as_str().and_then(|c| cols.iter().find(|x| *x == c)) {
                                Some(c) => list.push(Value::String(c.clone())),
                                None => {
                                    return Err(format!(
                                        "props.initial.{row} names a column that is not in props.cols ({col})"
                                    ))
                                }
                            }
                        }
                        initial.insert(row.clone(), Value::Array(list));
                    }
                }
                Some(_) => {
                    return Err(
                        "props.initial must be an object { [row]: [column, …] }".into(),
                    )
                }
            }
            let mut out = Map::new();
            out.insert("rows".into(), Value::Array(rows.into_iter().map(Value::String).collect()));
            out.insert("cols".into(), Value::Array(cols.into_iter().map(Value::String).collect()));
            if let Some(v) = row_label { out.insert("rowLabel".into(), Value::String(v)); }
            if let Some(v) = col_label { out.insert("colLabel".into(), Value::String(v)); }
            out.insert("initial".into(), Value::Object(initial.clone()));
            out.insert("submit".into(), Value::String(submit_label(p, "Continue")?));
            question_extras(p, &mut out)?;
            let mut state = Map::new();
            state.insert("checked".into(), Value::Object(initial));
            Ok((out, state))
        }
        "items" => {
            // The inventory editor: `initial` prefills unsaved items (an
            // imported backup, a suggestion). Entries are checked loosely
            // here — the inventory's own validation runs when they save.
            let initial = match p.get("initial") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(given)) => {
                    let mut out = Vec::new();
                    for (i, entry) in given.iter().enumerate() {
                        let Some(map) = entry.as_object() else {
                            return Err(format!("props.initial[{i}] must be an item object"));
                        };
                        match map.get("name") {
                            Some(Value::String(name)) if !name.trim().is_empty() => {}
                            _ => {
                                return Err(format!(
                                    "props.initial[{i}].name must be a non-empty string"
                                ))
                            }
                        }
                        out.push(Value::Object(map.clone()));
                    }
                    out
                }
                Some(_) => {
                    return Err("props.initial must be an array of items ({ name, … })".into())
                }
            };
            let allow_empty = want_bool(p, "allowEmpty")?.unwrap_or(true);
            // `types` narrows the type picker to these ids.
            let types = string_array(p, "types", 1)?;
            let prompt = want_string(p, "prompt")?;
            let title = want_string(p, "title")?;
            let mut out = Map::new();
            out.insert("initial".into(), Value::Array(initial));
            out.insert("allowEmpty".into(), Value::Bool(allow_empty));
            if let Some(t) = types {
                out.insert("types".into(), Value::Array(t.into_iter().map(Value::String).collect()));
            }
            // `prompt` is the question widgets' key; `title` is accepted
            // as the same thing (an editor reads like a panel).
            if let Some(v) = prompt.or(title) { out.insert("prompt".into(), Value::String(v)); }
            out.insert("submit".into(), Value::String(submit_label(p, "Save")?));
            if let Some(v) = want_string(p, "hint")? {
                if !v.trim().is_empty() { out.insert("hint".into(), Value::String(v)); }
            }
            if let Some(v) = want_string(p, "skip")? {
                if !v.trim().is_empty() { out.insert("skip".into(), Value::String(v)); }
            }
            let mut state = Map::new();
            // The component loads the inventory and takes it from here.
            state.insert("items".into(), Value::Array(Vec::new()));
            state.insert("count".into(), Value::Number(0.into()));
            Ok((out, state))
        }
        other => Err(format!("unknown widget type \"{other}\"")),
    }
}

// ── Question widgets ─────────────────────────────────────────────────────────
//
// `buttons`, `input`, `tierlist`, `multiselect`, `rating`, `ranking`,
// `tiergrid` and `boolgrid` are how a script asks. They share three
// optional keys:
//
// - `hint` — a line under the prompt.
// - `skip` — the label of a Skip button; pressing it completes the widget
//   with `null`, so `await w.done` distinguishes "skipped" from an answer.
// - `note` — the placeholder of a notes box under the answer. When set,
//   the done value is `{ answer, note }` instead of the bare answer, and a
//   widget that would otherwise complete on its own (`buttons`, `tierlist`,
//   `rating`) grows a Continue button.

fn question_extras(p: &Map<String, Value>, out: &mut Map<String, Value>) -> Result<(), String> {
    for key in ["hint", "skip", "note"] {
        if let Some(v) = want_string(p, key)? {
            if !v.trim().is_empty() {
                out.insert(key.into(), Value::String(v));
            }
        }
    }
    Ok(())
}

/// The submit button's text: `props.submit`, or the widget's default.
fn submit_label(p: &Map<String, Value>, default: &str) -> Result<String, String> {
    Ok(want_string(p, "submit")?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string()))
}

/// A list of labels: at least `min`, every one a non-empty string, no
/// duplicates — rows, columns, items and tiers are all addressed by label.
fn unique_labels(p: &Map<String, Value>, key: &str, min: usize) -> Result<Vec<String>, String> {
    let what = match min {
        0 | 1 => format!("props.{key} must be a non-empty array of non-empty strings"),
        n => format!("props.{key} must be an array of at least {n} non-empty strings"),
    };
    let Some(Value::Array(items)) = p.get(key) else {
        return Err(what);
    };
    if items.len() < min {
        return Err(what);
    }
    let mut list = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str().map(str::trim) {
            Some(s) if !s.is_empty() => list.push(s.to_string()),
            _ => return Err(what),
        }
    }
    let mut seen = std::collections::HashSet::new();
    if !list.iter().all(|s| seen.insert(s.clone())) {
        return Err(format!("props.{key} entries must be unique"));
    }
    Ok(list)
}

/// A whole-number prop (`min`, `max`, `initial`).
fn want_int(p: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match want_finite_f64(p, key)? {
        None => Ok(None),
        Some(v) if v.fract() == 0.0 => Ok(Some(v)),
        Some(_) => Err(format!("props.{key} must be a whole number")),
    }
}

/// A non-negative whole-number prop, at most `ceiling`.
fn want_count(
    p: &Map<String, Value>,
    key: &str,
    ceiling: usize,
) -> Result<Option<usize>, String> {
    match want_int(p, key)? {
        None => Ok(None),
        Some(v) if v >= 0.0 && v <= ceiling as f64 => Ok(Some(v as usize)),
        Some(v) => Err(format!(
            "props.{key} ({v}) must be a whole number between 0 and {ceiling}"
        )),
    }
}

/// An optional array whose entries must all come from `of` (a preselected
/// subset). Absent → empty.
fn labels_subset(p: &Map<String, Value>, key: &str, of: &[String]) -> Result<Vec<String>, String> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(given)) => {
            let mut out = Vec::new();
            for entry in given {
                match entry.as_str().and_then(|s| of.iter().find(|x| *x == s)) {
                    Some(s) => {
                        if !out.contains(s) {
                            out.push(s.clone());
                        }
                    }
                    None => {
                        return Err(format!(
                            "props.{key} names \"{entry}\" — it must be an array of props.items entries"
                        ))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("props.{key} must be an array of strings")),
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

    // Block height (px) for direct flow use — absent = the component's
    // fluid default (fills its frame; in a stack `fill` slot that is the
    // whole slot).
    let h = match want_finite_f64(p, "h")? {
        None => None,
        Some(v) if v > 0.0 => Some(v),
        Some(_) => return Err("props.h must be a positive number of pixels".into()),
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
    if let Some(h) = h { out.insert("h".into(), json_num(h)); }
    Ok(out)
}

// ── stack / progress / stat / chart ─────────────────────────────────────────

/// The `stack` child-placement vocabulary (`place`), validated and
/// normalized: a string anchor, or `{ align, inset, pad }` with the inset/
/// pad boxes normalized to full `{ t, r, b, l }` numbers.
const PLACES: &[&str] = &[
    "fill", "center", "top", "bottom", "left", "right",
    "topLeft", "topRight", "bottomLeft", "bottomRight",
];

/// Validate + normalize one edge-box value: a number or `{ t?, r?, b?, l? }`
/// → `{ t, r, b, l }` (non-negative numbers, default 0).
fn edge_box(value: &Value, what: &str) -> Result<Value, String> {
    let box_err = || {
        format!(
            "{what} must be a non-negative number or an object {{ t?, r?, b?, l? }} of them"
        )
    };
    let side = |key: &str| -> Result<f64, String> {
        match value.get(key) {
            None | Some(Value::Null) => Ok(0.0),
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or_else(box_err),
            Some(_) => Err(box_err()),
        }
    };
    match value {
        Value::Number(n) => {
            let v = n.as_f64().filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(box_err)?;
            Ok(serde_json::json!({ "t": v, "r": v, "b": v, "l": v }))
        }
        Value::Object(_) => Ok(serde_json::json!({
            "t": side("t")?, "r": side("r")?, "b": side("b")?, "l": side("l")?,
        })),
        _ => Err(box_err()),
    }
}

/// Validate + normalize a stack child's `place`. Absent → `"center"`.
fn validate_place(raw: Option<&Value>) -> Result<Value, String> {
    const WHAT: &str = "props.children[].place";
    let Some(raw) = raw else {
        return Ok(Value::String("center".into()));
    };
    match raw {
        Value::String(s) => {
            if PLACES.contains(&s.as_str()) {
                Ok(Value::String(s.clone()))
            } else {
                Err(format!(
                    "{WHAT} \"{s}\" must be one of: {} — or an {{ align, inset, pad }} object",
                    PLACES.join(", ")
                ))
            }
        }
        Value::Object(map) => {
            let align = match map.get("align") {
                None | Some(Value::Null) => "center",
                Some(Value::String(s)) if matches!(s.as_str(), "start" | "center" | "end") => {
                    s.as_str()
                }
                Some(_) => {
                    return Err(format!(
                        "{WHAT}.align must be \"start\", \"center\", or \"end\""
                    ))
                }
            };
            let inset = match map.get("inset") {
                None | Some(Value::Null) => serde_json::json!({ "t": 0.0, "r": 0.0, "b": 0.0, "l": 0.0 }),
                Some(v) => edge_box(v, &format!("{WHAT}.inset"))?,
            };
            let pad = match map.get("pad") {
                None | Some(Value::Null) => serde_json::json!({ "t": 0.0, "r": 0.0, "b": 0.0, "l": 0.0 }),
                Some(v) => edge_box(v, &format!("{WHAT}.pad"))?,
            };
            let allowed = ["align", "inset", "pad"];
            if let Some(k) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
                return Err(format!("{WHAT}.{k} is not a placement key (align/inset/pad)"));
            }
            Ok(serde_json::json!({ "align": align, "inset": inset, "pad": pad }))
        }
        _ => Err(format!(
            "{WHAT} must be one of: {} — or an {{ align, inset, pad }} object",
            PLACES.join(", ")
        )),
    }
}

/// Validate the `stack` children list: each entry `{ place?, widget }`,
/// the widget validated through the shared per-type validator (stacks
/// nest arbitrarily). Returns the normalized children array.
fn validate_stack_children(children: &[Value]) -> Result<Vec<Value>, String> {
    const WHAT: &str = "props.children";
    let mut out = Vec::with_capacity(children.len());
    for (i, child) in children.iter().enumerate() {
        let at = |msg: String| format!("{WHAT}[{i}]: {msg}");
        let Value::Object(map) = child else {
            return Err(at("must be a { place, widget } object".into()));
        };
        if let Some(k) = map.keys().find(|k| k.as_str() != "place" && k.as_str() != "widget") {
            return Err(at(format!("{k} is not a child key (place/widget)")));
        }
        let place = validate_place(map.get("place")).map_err(at)?;
        let widget = match map.get("widget") {
            Some(Value::Object(w)) => w,
            _ => return Err(at("props.children[].widget must be a widget props object".into())),
        };
        let type_ = match widget.get("type") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => {
                return Err(at(
                    "props.children[].widget.type must be a widget type".into(),
                ))
            }
        };
        if !registered_widget_types().contains(&type_.as_str()) {
            return Err(at(format!(
                "props.children[].widget.type: unknown widget type \"{type_}\""
            )));
        }
        let mut rest = Map::new();
        for (k, v) in widget {
            if k == "type" {
                continue;
            }
            rest.insert(k.clone(), unwrap_audio_ref(v));
        }
        // A child `id` is a React key for the webview, not a stage address
        // (stack children have no script surface) — carry it verbatim.
        let key = match widget.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => return Err(at("props.children[].widget.id must be a non-empty string".into())),
        };
        let (props, _) = validate_per_type(&type_, &rest)
            .map_err(|e| at(format!("widget ({type_}): {e}")))?;
        let mut wprops = Map::new();
        wprops.insert("type".into(), Value::String(type_));
        if let Some(key) = key {
            wprops.insert("id".into(), Value::String(key));
        }
        for (k, v) in props {
            wprops.insert(k, v);
        }
        out.push(serde_json::json!({ "place": place, "widget": Value::Object(wprops) }));
    }
    Ok(out)
}

/// `progress`/`chart` shared tone vocabulary.
const TONES: &[&str] = &["info", "warn", "danger", "success"];

fn want_tone(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok("info".to_string()),
        Some(Value::String(s)) if TONES.contains(&s.as_str()) => Ok(s.clone()),
        Some(other) => Err(format!(
            "props.{key} must be one of: {} (got {other})",
            TONES.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_validates_and_defaults() {
        let v = validate_widget_props("show", "a", &json!({"type": "text", "text": "hi"})).unwrap();
        assert_eq!(v.props.get("text").unwrap(), "hi");
        assert_eq!(v.props.get("type").unwrap(), "text");
    }

    #[test]
    fn media_validates_and_h_block_height() {
        let v = validate_widget_props(
            "show",
            "bg",
            &json!({"type": "media", "niche": "A, b,b", "every": "4..8"}),
        )
        .unwrap();
        assert_eq!(v.props.get("niches"), Some(&json!(["a", "b"])));
        assert_eq!(v.props.get("everyMin"), Some(&json!(4.0)));
        assert_eq!(v.props.get("everyMax"), Some(&json!(8.0)));
        assert_eq!(v.props.get("h"), None);

        let v = validate_widget_props(
            "show",
            "bg",
            &json!({"type": "media", "url": "https://x/y.mp4", "h": 240}),
        )
        .unwrap();
        assert_eq!(v.props.get("h"), Some(&json!(240.0)));
        assert!(validate_widget_props("show", "bg", &json!({"type": "media", "file": "a.jpg", "h": -1})).is_err());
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
    fn question_widgets_validate() {
        // multiselect: items, min/max, preselected initial (a subset).
        let v = validate_widget_props("show", "m", &json!({
            "type": "multiselect", "items": ["a", "b", "c"], "min": 1, "max": 2,
            "initial": ["c", "a"], "prompt": "Pick", "hint": "h", "skip": "Skip", "note": "why?",
        }))
        .unwrap();
        assert_eq!(v.props.get("items"), Some(&json!(["a", "b", "c"])));
        assert_eq!((v.props.get("min"), v.props.get("max")), (Some(&json!(1)), Some(&json!(2))));
        assert_eq!(v.props.get("initial"), Some(&json!(["c", "a"])));
        assert_eq!(v.props.get("submit"), Some(&json!("Continue")));
        assert_eq!(v.props.get("note"), Some(&json!("why?")));
        assert_eq!(v.initial_state.get("picked"), Some(&json!(["c", "a"])));
        // Defaults: min 0, max every item, Continue.
        let v = validate_widget_props("show", "m", &json!({"type": "multiselect", "items": ["a"]})).unwrap();
        assert_eq!((v.props.get("min"), v.props.get("max")), (Some(&json!(0)), Some(&json!(1))));
        assert!(v.props.get("skip").is_none());
        for bad in [
            json!({"type": "multiselect", "items": ["a", "a"]}),
            json!({"type": "multiselect", "items": ["a", " "]}),
            json!({"type": "multiselect", "items": []}),
            json!({"type": "multiselect", "items": ["a"], "min": 2}),
            json!({"type": "multiselect", "items": ["a", "b", "c"], "min": 2, "max": 1}),
            json!({"type": "multiselect", "items": ["a"], "max": 2}),
            json!({"type": "multiselect", "items": ["a"], "max": 1.5}),
            json!({"type": "multiselect", "items": ["a"], "initial": ["z"]}),
            json!({"type": "multiselect", "items": ["a", "b"], "min": 1, "initial": []}),
            json!({"type": "multiselect", "items": ["a", "b"], "max": 1, "initial": ["a", "b"]}),
        ] {
            assert!(validate_widget_props("show", "m", &bad).is_err(), "{bad}");
        }

        // rating: 1..10 by default, integer ends, an in-range initial.
        let v = validate_widget_props(
            "show", "r",
            &json!({"type": "rating", "prompt": "How intense?", "minLabel": "mild", "maxLabel": "brutal", "initial": 7}),
        )
        .unwrap();
        assert_eq!((v.props.get("min"), v.props.get("max")), (Some(&json!(1.0)), Some(&json!(10.0))));
        assert_eq!(v.props.get("minLabel"), Some(&json!("mild")));
        assert_eq!(v.initial_state.get("value"), Some(&json!(7.0)));
        let v = validate_widget_props("show", "r", &json!({"type": "rating", "min": 0, "max": 5})).unwrap();
        assert_eq!(v.initial_state.get("value"), Some(&json!(null)));
        for bad in [
            json!({"type": "rating", "min": 5, "max": 5}),
            json!({"type": "rating", "initial": 11}),
            json!({"type": "rating", "max": 7.5}),
            json!({"type": "rating", "min": 0, "max": 100}),
        ] {
            assert!(validate_widget_props("show", "r", &bad).is_err(), "{bad}");
        }

        // ranking: at least two items; the opening order is the items or a
        // permutation of them.
        let v = validate_widget_props(
            "show", "k",
            &json!({"type": "ranking", "items": ["x", "y", "z"], "initial": ["z", "x", "y"]}),
        )
        .unwrap();
        assert_eq!(v.props.get("submit"), Some(&json!("Continue")));
        assert_eq!(v.initial_state.get("order"), Some(&json!(["z", "x", "y"])));
        let v = validate_widget_props("show", "k", &json!({"type": "ranking", "items": ["x", "y"]})).unwrap();
        assert_eq!(v.initial_state.get("order"), Some(&json!(["x", "y"])));
        for bad in [
            json!({"type": "ranking", "items": ["x"]}),
            json!({"type": "ranking", "items": ["x", "x"]}),
            json!({"type": "ranking", "items": ["x", "y"], "initial": ["x"]}),
            json!({"type": "ranking", "items": ["x", "y"], "initial": ["x", "z"]}),
            json!({"type": "ranking", "items": ["x", "y"], "initial": "x"}),
        ] {
            assert!(validate_widget_props("show", "k", &bad).is_err(), "{bad}");
        }

        // tiergrid: rows x columns, the items to place in exactly one cell.
        let v = validate_widget_props(
            "show", "g",
            &json!({"type": "tiergrid", "rows": ["love", "like"], "cols": ["own", "want"], "items": ["a"],
                    "rowLabel": "Feeling", "colLabel": "Status"}),
        )
        .unwrap();
        assert_eq!(v.props.get("rowLabel"), Some(&json!("Feeling")));
        assert_eq!(v.props.get("colLabel"), Some(&json!("Status")));
        assert_eq!(v.initial_state.get("placement"), Some(&json!({})));
        for bad in [
            json!({"type": "tiergrid", "rows": ["a"], "cols": ["x", "y"], "items": ["i"]}),
            json!({"type": "tiergrid", "rows": ["a", "b"], "cols": ["x"], "items": ["i"]}),
            json!({"type": "tiergrid", "rows": ["a", "b"], "cols": ["x", "y"], "items": []}),
            json!({"type": "tiergrid", "rows": ["a", "a"], "cols": ["x", "y"], "items": ["i"]}),
        ] {
            assert!(validate_widget_props("show", "g", &bad).is_err(), "{bad}");
        }

        // boolgrid: tick boxes; `initial` names ticked columns per row.
        let v = validate_widget_props(
            "show", "b",
            &json!({"type": "boolgrid", "rows": ["mon", "tue"], "cols": ["done"], "initial": {"mon": ["done"]}}),
        )
        .unwrap();
        assert_eq!(v.initial_state.get("checked"), Some(&json!({"mon": ["done"]})));
        assert_eq!(v.props.get("submit"), Some(&json!("Continue")));
        let v = validate_widget_props("show", "b", &json!({"type": "boolgrid", "rows": ["a"], "cols": ["x"], "submit": "Save days"})).unwrap();
        assert_eq!(v.props.get("submit"), Some(&json!("Save days")));
        for bad in [
            json!({"type": "boolgrid", "rows": [], "cols": ["x"]}),
            json!({"type": "boolgrid", "rows": ["a"], "cols": []}),
            json!({"type": "boolgrid", "rows": ["a"], "cols": ["x"], "initial": {"nope": ["x"]}}),
            json!({"type": "boolgrid", "rows": ["a"], "cols": ["x"], "initial": {"a": ["z"]}}),
            json!({"type": "boolgrid", "rows": ["a"], "cols": ["x"], "initial": {"a": "x"}}),
            json!({"type": "boolgrid", "rows": ["a"], "cols": ["x"], "initial": []}),
        ] {
            assert!(validate_widget_props("show", "b", &bad).is_err(), "{bad}");
        }

        // items: the inventory editor; `initial` entries need a name.
        let v = validate_widget_props(
            "show", "i",
            &json!({"type": "items", "title": "Your toys", "initial": [{"name": "Rope"}], "allowEmpty": false, "types": ["toy"]}),
        )
        .unwrap();
        assert_eq!(v.props.get("submit"), Some(&json!("Save")));
        assert_eq!(v.props.get("prompt"), Some(&json!("Your toys")));
        assert_eq!(v.props.get("allowEmpty"), Some(&json!(false)));
        assert_eq!(v.props.get("types"), Some(&json!(["toy"])));
        assert_eq!(v.initial_state.get("count"), Some(&json!(0)));
        let v = validate_widget_props("show", "i", &json!({"type": "items"})).unwrap();
        assert_eq!(v.props.get("allowEmpty"), Some(&json!(true)));
        assert!(v.props.get("prompt").is_none());
        for bad in [
            json!({"type": "items", "initial": [{"description": "no name"}]}),
            json!({"type": "items", "initial": ["Rope"]}),
            json!({"type": "items", "types": []}),
        ] {
            assert!(validate_widget_props("show", "i", &bad).is_err(), "{bad}");
        }

        // The shared question keys on the widgets that already existed.
        let v = validate_widget_props(
            "show", "q",
            &json!({"type": "buttons", "items": ["a"], "prompt": "p", "skip": "Later"}),
        )
        .unwrap();
        assert_eq!(v.props.get("skip"), Some(&json!("Later")));
        let v = validate_widget_props(
            "show", "q",
            &json!({"type": "input", "submit": "ok", "prompt": "p", "note": "anything to add?"}),
        )
        .unwrap();
        assert_eq!(v.props.get("prompt"), Some(&json!("p")));
        assert_eq!(v.props.get("note"), Some(&json!("anything to add?")));
        let v = validate_widget_props(
            "show", "q",
            &json!({"type": "tierlist", "tiers": ["a", "b"], "items": ["x", "y"], "hint": "h"}),
        )
        .unwrap();
        assert_eq!(v.props.get("hint"), Some(&json!("h")));
        assert!(validate_widget_props("show", "q", &json!({"type": "buttons", "items": ["a"], "skip": true})).is_err());
    }

    #[test]
    fn unknown_type_and_bad_props_error() {
        assert!(validate_widget_props("show", "a", &json!({"type": "nope"})).is_err());
        assert!(validate_widget_props("show", "a", &json!({"type": "text"})).is_err());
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

    // ── stack ───────────────────────────────────────────────────────────

    #[test]
    fn stack_validates_children_and_normalizes_places() {
        let v = validate_widget_props(
            "show",
            "hero",
            &json!({
                "type": "stack",
                "minH": 220,
                "gap": 12,
                "children": [
                    { "place": "fill", "widget": { "type": "media", "url": "https://x/y.mp4" } },
                    { "place": "bottom", "widget": { "type": "text", "text": "hi" } },
                    {
                        "place": { "align": "end", "inset": 16, "pad": { "t": 4 } },
                        "widget": { "type": "progress", "value": 0.5 }
                    },
                    { "widget": { "type": "timer", "duration": 60, "mode": "up" } }
                ],
            }),
        )
        .unwrap();
        let children = v.props.get("children").unwrap().as_array().unwrap();
        assert_eq!(children.len(), 4);
        assert_eq!(children[0]["place"], json!("fill"));
        assert_eq!(children[1]["place"], json!("bottom"));
        assert_eq!(children[2]["place"], json!({
            "align": "end",
            "inset": { "t": 16.0, "r": 16.0, "b": 16.0, "l": 16.0 },
            "pad": { "t": 4.0, "r": 0.0, "b": 0.0, "l": 0.0 },
        }));
        // Absent place defaults to center.
        assert_eq!(children[3]["place"], json!("center"));
        // Child props are validated + normalized (media's `every` defaults).
        assert_eq!(children[0]["widget"]["type"], json!("media"));
        assert_eq!(children[3]["widget"]["duration"], json!(60.0));
        assert_eq!(v.props.get("minH"), Some(&json!(220.0)));
        assert_eq!(v.props.get("gap"), Some(&json!(12.0)));
    }

    #[test]
    fn stack_nests_and_rejects_bad_children() {
        // A stack child may itself be a stack.
        let v = validate_widget_props(
            "show",
            "outer",
            &json!({
                "type": "stack",
                "children": [
                    { "place": "fill", "widget": {
                        "type": "stack", "minH": 80,
                        "children": [{ "widget": { "type": "text", "text": "in" } }] } }
                ],
            }),
        )
        .unwrap();
        let inner = &v.props.get("children").unwrap().as_array().unwrap()[0];
        assert_eq!(inner["widget"]["type"], json!("stack"));
        assert_eq!(inner["widget"]["minH"], json!(80.0));

        assert!(validate_widget_props(
            "show", "s",
            &json!({"type": "stack", "children": [{ "place": "diagonal", "widget": { "type": "text", "text": "x" } }]}),
        ).is_err());
        assert!(validate_widget_props(
            "show", "s",
            &json!({"type": "stack", "children": [{ "widget": { "type": "nope" } }]}),
        ).is_err());
        assert!(validate_widget_props(
            "show", "s",
            &json!({"type": "stack", "children": [{ "widget": { "type": "text" } }]}),
        ).is_err());
        assert!(validate_widget_props(
            "show", "s",
            &json!({"type": "stack", "children": [{ "place": "top", "other": 1, "widget": { "type": "text", "text": "x" } }]}),
        ).is_err());
        assert!(validate_widget_props(
            "show", "s",
            &json!({"type": "stack", "children": [{"widget": {"type": "text", "text": "x"}}], "minH": -5}),
        ).is_err());
        assert!(validate_widget_props("show", "s", &json!({"type": "stack"})).is_err());
    }

    // ── progress / stat / chart ─────────────────────────────────────────

    #[test]
    fn progress_validates_range_tone_striped() {
        let v = validate_widget_props(
            "show", "p",
            &json!({"type": "progress", "value": 0.25, "label": "Effort", "tone": "danger", "striped": true}),
        )
        .unwrap();
        assert_eq!(v.props.get("value"), Some(&json!(0.25)));
        assert_eq!(v.props.get("tone"), Some(&json!("danger")));
        assert_eq!(v.props.get("striped"), Some(&json!(true)));
        assert_eq!(v.initial_state.get("value"), Some(&json!(0.25)));
        // Defaults.
        let v = validate_widget_props("show", "p", &json!({"type": "progress", "value": 1})).unwrap();
        assert_eq!(v.props.get("tone"), Some(&json!("info")));
        assert_eq!(v.props.get("striped"), Some(&json!(false)));
        // Out of range, bad tone, non-number.
        assert!(validate_widget_props("show", "p", &json!({"type": "progress", "value": 1.5})).is_err());
        assert!(validate_widget_props("show", "p", &json!({"type": "progress", "value": "high"})).is_err());
        assert!(validate_widget_props("show", "p", &json!({"type": "progress", "value": 0, "tone": "pink"})).is_err());
    }

    #[test]
    fn stat_validates_rows() {
        let v = validate_widget_props(
            "show", "s",
            &json!({"type": "stat", "title": "Today", "rows": [
                { "label": "Edges", "value": 3 },
                { "label": "Time", "value": "40m", "hint": "goal 60m" },
            ]}),
        )
        .unwrap();
        let rows = v.props.get("rows").unwrap().as_array().unwrap();
        assert_eq!(rows[0]["label"], json!("Edges"));
        assert_eq!(rows[0]["value"], json!(3));
        assert_eq!(rows[1]["hint"], json!("goal 60m"));
        assert!(validate_widget_props("show", "s", &json!({"type": "stat", "rows": []})).is_err());
        assert!(validate_widget_props("show", "s", &json!({"type": "stat", "rows": [{"label": "", "value": 1}]})).is_err());
        assert!(validate_widget_props("show", "s", &json!({"type": "stat", "rows": [{"label": "x"}]})).is_err());
        assert!(validate_widget_props("show", "s", &json!({"type": "stat", "rows": [{"label": "x", "value": [1]}]})).is_err());
        assert!(validate_widget_props("show", "s", &json!({"type": "stat", "rows": [{"label": "x", "value": 1, "nope": 2}]})).is_err());
    }

    #[test]
    fn chart_validates_kind_data_range() {
        let v = validate_widget_props(
            "show", "c",
            &json!({"type": "chart", "kind": "bars", "data": [3, 0, 5], "label": "Week", "tone": "success", "max": 5}),
        )
        .unwrap();
        assert_eq!(v.props.get("kind"), Some(&json!("bars")));
        assert_eq!(v.props.get("data"), Some(&json!([3.0, 0.0, 5.0])));
        assert_eq!(v.props.get("max"), Some(&json!(5.0)));
        assert_eq!(v.initial_state.get("data"), Some(&json!([3.0, 0.0, 5.0])));
        assert!(validate_widget_props("show", "c", &json!({"type": "chart", "kind": "pie", "data": [1]})).is_err());
        assert!(validate_widget_props("show", "c", &json!({"type": "chart", "kind": "bars", "data": []})).is_err());
        assert!(validate_widget_props("show", "c", &json!({"type": "chart", "kind": "bars", "data": [1, null]})).is_err());
        assert!(validate_widget_props("show", "c", &json!({"type": "chart", "kind": "sparkline", "data": [1], "min": 5, "max": 2})).is_err());
    }
}
