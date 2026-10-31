//! Worker-side audio handle state: the nominal-timeline math ported from
//! `src/lib/runtime/scriptTree.ts` (`segment_duration`,
//! `collect_node_names`, `find_node_path`, `nominal_offset_of`) over the
//! backend's own `manifest::Segment` tree, plus the per-handle cache that
//! backs the `AudioHandle` getters (`position`/`duration`/`playing`) and
//! the `end`/`mark`/`zone` waiters.
//!
//! All numbers are NOMINAL seconds — the manifest's declared durations,
//! the same timeline the webview player's media time reports — so Rust's
//! cached math stays aligned with live playback at any speed. Documented
//! approximations (same as the TS original): a `random` counts its first
//! option, a `scramble` sums its options, `background` layers are
//! parallel and extend nothing.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use boa_engine::builtins::promise::ResolvingFunctions;

use crate::manifest::Segment;

// ── Nominal math (port of scriptTree.ts) ────────────────────────────────────

/// Container children in playback order (leaves → empty).
pub(crate) fn children_of(seg: &Segment) -> Vec<&Segment> {
    match seg {
        Segment::Sequence { children } => children.iter().collect(),
        Segment::Random { options } | Segment::Scramble { options } => options.iter().collect(),
        Segment::Loop { child, .. } => vec![child],
        Segment::Background { layer, .. } => vec![layer],
        Segment::Overlay { parts, .. } => parts.iter().map(|p| &p.segment).collect(),
        Segment::Zone { child, .. } => vec![child],
        Segment::Static { .. } | Segment::Mark { .. } | Segment::Import { .. } => Vec::new(),
    }
}

/// Nominal duration of a segment in seconds (see module doc).
pub fn segment_duration(seg: &Segment) -> f64 {
    match seg {
        Segment::Sequence { children } => children.iter().map(segment_duration).sum(),
        Segment::Static { duration, .. } => *duration as f64,
        Segment::Random { options } => options.first().map(segment_duration).unwrap_or(0.0),
        Segment::Scramble { options } => options.iter().map(segment_duration).sum(),
        Segment::Loop { loops, child } => segment_duration(child) * *loops as f64,
        // Background layers are parallel — they extend nothing.
        Segment::Background { .. } => 0.0,
        Segment::Overlay { duration, parts } => {
            if let Some(d) = duration {
                return *d as f64;
            }
            // Ends when every part has: the max part span. A looped part
            // with no bounding duration never ends on its own.
            parts
                .iter()
                .map(|p| {
                    if p.looped == Some(true) {
                        f64::INFINITY
                    } else {
                        segment_duration(&p.segment)
                    }
                })
                .fold(0.0_f64, f64::max)
        }
        Segment::Zone { child, .. } => segment_duration(child),
        Segment::Mark { .. } | Segment::Import { .. } => 0.0,
    }
}

/// Every zone/mark name in the tree (they share one namespace).
pub fn collect_node_names(root: &Segment) -> HashSet<String> {
    let mut names = HashSet::new();
    fn walk(seg: &Segment, names: &mut HashSet<String>) {
        match seg {
            Segment::Zone { name, .. } | Segment::Mark { name } => {
                names.insert(name.clone());
            }
            _ => {}
        }
        for child in children_of(seg) {
            walk(child, names);
        }
    }
    walk(root, &mut names);
    names
}

/// Root-first chain of nodes ending at the zone/mark with this name, or
/// `None` when the script declares no such boundary.
pub fn find_node_path<'a>(root: &'a Segment, name: &str) -> Option<Vec<&'a Segment>> {
    match root {
        Segment::Zone { name: n, .. } | Segment::Mark { name: n } if n == name => {
            return Some(vec![root]);
        }
        _ => {}
    }
    for child in children_of(root) {
        if let Some(mut path) = find_node_path(child, name) {
            path.insert(0, root);
            return Some(path);
        }
    }
    None
}

/// Nominal start offset of the node a path ends at: the durations of
/// every spine sibling that plays before it, accumulated down the path.
/// Alternatives and parallel layers contribute nothing before the
/// on-path child; a loop ancestor counts only the first iteration.
pub fn nominal_offset_of(path: &[&Segment]) -> f64 {
    let mut offset = 0.0;
    for pair in path.windows(2) {
        let (parent, child) = (pair[0], pair[1]);
        if let Segment::Sequence { children } = parent {
            for before in children {
                if std::ptr::eq(before, child) {
                    break;
                }
                offset += segment_duration(before);
            }
        }
    }
    offset
}

/// Offset of a named boundary, or an author-facing error when the script
/// declares no such zone/mark.
pub fn offset_of_name(root: &Segment, src: &str, name: &str) -> Result<f64, String> {
    match find_node_path(root, name) {
        Some(path) => Ok(nominal_offset_of(&path)),
        None => Err(format!("no zone or mark named \"{name}\" in {src}")),
    }
}

// ── Worker-side handle cache ────────────────────────────────────────────────

/// A resolved, import-spliced script tree ready to play (produced by the
/// op dispatcher's manifest pipeline). `tree_json` is the same tree in
/// the JSON shape the webview `ManifestPlayer` consumes (absolute `file`
/// paths, imports spliced) — it rides the `tm-audio-op play` payload.
#[derive(Clone)]
pub struct PreparedScript {
    pub src: String,
    pub root: Segment,
    pub tree_json: Value,
    pub duration: f64,
    pub names: HashSet<String>,
}

impl PreparedScript {
    pub fn new(src: String, root: Segment, tree_json: Value) -> Self {
        let duration = segment_duration(&root);
        let names = collect_node_names(&root);
        Self { src, root, tree_json, duration, names }
    }

    /// Build from the spliced JSON tree (deserializing the Rust enum for
    /// the nominal math).
    pub fn from_json(src: String, tree_json: Value) -> Result<Self, String> {
        let root: Segment = serde_json::from_value(tree_json.clone())
            .map_err(|e| e.to_string())?;
        Ok(Self::new(src, root, tree_json))
    }
}

/// What a handle's `end` promise does when playback finishes.
#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Playing,
    Paused,
    Ended,
}

/// One live `audio.play` handle. Entries outlive their audio: after the
/// walk ends (naturally, via `stop`, or teardown) they stay registered
/// with `phase == Ended` so late RPCs (`await s.end` after the fact,
/// `s.mark` post-hoc) still answer instead of "no such handle".
pub struct AudioEntry {
    pub id: String,
    pub src: String,
    pub tree: PreparedScript,
    pub phase: Phase,
    /// Live nominal position (media seconds — rate-independent).
    pub position: f64,
    /// Zone/mark names crossed at least once this handle.
    pub passed: HashSet<String>,
    /// `await mark/zone` waiters per name (promise resolvers), resolved
    /// when the name fires (or null on end).
    pub waiters: HashMap<String, Vec<ResolvingFunctions>>,
    /// Resolvers for the eagerly-created `end` promise. Resolves on
    /// natural end / `stop()`; rejects on playback error.
    pub end: Option<ResolvingFunctions>,
    pub end_settled: bool,
}

impl AudioEntry {
    pub fn new(id: String, tree: PreparedScript) -> Self {
        Self {
            id,
            src: tree.src.clone(),
            tree,
            phase: Phase::Playing,
            position: 0.0,
            passed: HashSet::new(),
            waiters: HashMap::new(),
            end: None,
            end_settled: false,
        }
    }

    /// `s.timeUntil(name)` — nominal seconds until the boundary (≥ 0).
    pub fn time_until(&self, name: &str) -> Result<f64, String> {
        let offset = offset_of_name(&self.tree.root, &self.src, name)?;
        Ok((offset - self.position).max(0.0))
    }
}

/// The run's audio handle table. Entries are created when the play op
/// completes (before the webview reports `started`), so the handle object
/// the script receives always lands on a registered entry.
#[derive(Default)]
pub struct AudioCache {
    order: Vec<String>,
    entries: HashMap<String, AudioEntry>,
}

impl AudioCache {
    pub fn insert(&mut self, entry: AudioEntry) {
        if !self.entries.contains_key(&entry.id) {
            self.order.push(entry.id.clone());
        }
        self.entries.insert(entry.id.clone(), entry);
    }

    pub fn get(&self, id: &str) -> Option<&AudioEntry> {
        self.entries.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut AudioEntry> {
        self.entries.get_mut(id)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Snapshot for `tm_attach_run`: one row per non-ended handle.
    pub fn rows(&self) -> Vec<serde_json::Value> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .filter(|e| e.phase != Phase::Ended)
            .map(|e| {
                serde_json::json!({
                    "handle": e.id,
                    "src": e.src,
                    "phase": match e.phase { Phase::Playing => "playing", Phase::Paused => "paused", Phase::Ended => "ended" },
                    "position": e.position,
                    "duration": if e.tree.duration.is_finite() { serde_json::json!(e.tree.duration) } else { serde_json::json!(null) },
                })
            })
            .collect()
    }
}

/// Bounded event-queue sizing shared with the widget store.
pub(crate) const MAX_QUEUED_EVENTS: usize = 64;
