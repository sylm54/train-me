//! The widget store behind the Stage — the Rust port of the old
//! `src/widgets/store.ts`, now worker-owned (the webview renders records
//! fed by `tm-widget-op` events and reports back through the
//! `tm_widget_*` invokes).
//!
//! One store per running script. The `show` op validates props through
//! [`crate::js::widgets`] and creates a record here; everything
//! script-facing flows back out as promise settlements / callback jobs:
//!
//!   - `await w.done`  → the record's completion promise; the first
//!                       `complete()` wins, removal settles `null`
//!   - `w.state`       → the latest state snapshot (worker-side cache,
//!                       fed by `tm_widget_state` invokes)
//!   - `w.set(patch)`  → `apply_patch` — merged into props, re-validated
//!   - `w.on` / `await w.once(event)` → the per-widget event queue
//!
//! The event queue keeps unconsumed events (change / pick / custom) so a
//! `w.once(event)` registered after the fact still sees one; each `once`
//! consumes a single queued event or waits for the next live one.
//! Removal resolves pending waiters with `null` — gone is an answer, not
//! an error.
//!
//! Settling a promise means calling its resolver function, which needs
//! the engine context — the mutating entry points that settle take
//! `&mut Context` and the worker loop (their only caller) has it.

use std::collections::VecDeque;

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::builtins::JsFunction;
use boa_engine::{Context, JsValue};
use serde_json::{Map, Value};

use super::audio::MAX_QUEUED_EVENTS;
use super::widgets::{validate_widget_props, Area, ValidatedProps};

/// One widget event as queued for `once` (payload is JSON-safe).
#[derive(Clone, Debug)]
pub struct WidgetEvent {
    pub name: String,
    pub payload: Value,
}

/// The Stage-visible widget record (serialized in `tm-widget-op` /
/// `tm_attach_run` payloads).
#[derive(Clone, Debug)]
pub struct WidgetRecord {
    pub id: String,
    pub type_: String,
    /// Validated per-type props plus the framework `area` / `z`.
    pub props: Map<String, Value>,
    /// Script-visible state snapshot (what `w.state` reads).
    pub state: Map<String, Value>,
    pub visible: bool,
}

impl WidgetRecord {
    /// `tm-widget-op`'s `record` shape (field names match the old webview
    /// `WidgetRecord`: `id`, `type`, `props`, `state`).
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "type": self.type_,
            "props": Value::Object(self.props.clone()),
            "state": Value::Object(self.state.clone()),
        })
    }
}

/// A pending `w.on(event, cb)` subscription (fired for every matching
/// event, `once` consumption notwithstanding).
pub struct OnSub {
    pub widget: String,
    pub event: String,
    pub callback: JsFunction,
}

struct Entry {
    record: WidgetRecord,
    /// Resolver for the `w.done` promise. Created eagerly with the
    /// handle; absent once settled or for headless stub handles.
    done: Option<ResolvingFunctions>,
    done_settled: bool,
    /// Unconsumed events, oldest first (bounded).
    queue: VecDeque<WidgetEvent>,
    /// Pending `once` waiters; resolved with null when the widget is
    /// removed.
    waiters: Vec<OnceWaiter>,
}

struct OnceWaiter {
    name: String,
    resolve: ResolvingFunctions,
}

#[derive(Default)]
pub struct WidgetStore {
    order: Vec<String>,
    entries: Vec<Entry>,
    on_subs: Vec<OnSub>,
}

fn call_resolve(resolvers: &ResolvingFunctions, value: Value, ctx: &mut Context) {
    let js_value = JsValue::from_json(&value, ctx)
        .unwrap_or_else(|_| JsValue::null());
    let _ = resolvers
        .resolve
        .call(&JsValue::undefined(), &[js_value], ctx);
}

impl WidgetStore {
    /// `show(id, props)` — validate and mount. Errors are author-facing.
    pub fn create(&mut self, id: &str, raw_props: &Value) -> Result<WidgetRecord, String> {
        if id.is_empty() {
            return Err("show: widget id must be a non-empty string".into());
        }
        if id.contains(':') {
            return Err(format!("show: widget id \"{id}\" must not contain \":\""));
        }
        if self.entries.iter().any(|e| e.record.id == id) {
            return Err(format!(
                "show: widget \"{id}\" is already on the stage — hide it first or use another id"
            ));
        }
        let validated = validate_widget_props("show", id, raw_props)?;
        let props = with_framework_props(&validated);
        let record = WidgetRecord {
            id: id.to_string(),
            type_: validated.type_,
            props,
            state: validated.initial_state,
            visible: true,
        };
        self.order.push(record.id.clone());
        self.entries.push(Entry {
            record: record.clone(),
            done: None,
            done_settled: false,
            queue: VecDeque::new(),
            waiters: Vec::new(),
        });
        Ok(record)
    }

    /// Attach the `w.done` promise resolver to a widget's entry (the
    /// handle creates the promise eagerly at `show` resolution). No-op
    /// when the widget was removed meanwhile (removal already settled).
    pub fn attach_done(&mut self, id: &str, resolvers: ResolvingFunctions) {
        if let Some(entry) = self.entry_mut(id) {
            if !entry.done_settled && entry.done.is_none() {
                entry.done = Some(resolvers);
            }
        }
    }

    /// Mark a headless stub's done promise as already settled (born
    /// removed) so a later attach or completion is a no-op.
    pub fn mark_done_settled(&mut self, id: &str) {
        if let Some(entry) = self.entry_mut(id) {
            entry.done_settled = true;
        }
    }

    /// `hide(id)` / `w.remove()` — idempotent. Returns the removed record
    /// (for the remove event); resolves `done` and any pending `once`
    /// waiters with null and drops the record.
    pub fn remove(&mut self, id: &str, ctx: &mut Context) -> Option<WidgetRecord> {
        let idx = self.entries.iter().position(|e| e.record.id == id)?;
        let mut entry = self.entries.remove(idx);
        self.order.retain(|o| o != id);
        entry.settle_done(Value::Null, ctx);
        for waiter in entry.waiters.drain(..) {
            call_resolve(&waiter.resolve, Value::Null, ctx);
        }
        self.on_subs.retain(|s| s.widget != id);
        Some(entry.record)
    }

    /// Drop every widget (teardown) — settles everything with null.
    pub fn clear(&mut self, ctx: &mut Context) {
        for id in self.order.clone() {
            self.remove(&id, ctx);
        }
    }

    /// `w.set(patch)` — merge into the live widget's props, re-validate.
    /// Returns the new full record (the `patch` event payload).
    pub fn apply_patch(&mut self, id: &str, patch: &Value) -> Result<WidgetRecord, String> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.record.id == id)
            .ok_or_else(|| format!("set on widget \"{id}\": not on the stage"))?;
        let Value::Object(patch_map) = patch else {
            return Err(format!("set on widget \"{id}\": patch must be an object"));
        };
        if patch_map.contains_key("type") {
            return Err(format!(
                "set on widget \"{id}\": props.type cannot be changed — hide and show again"
            ));
        }
        let mut merged = entry.record.props.clone();
        for (k, v) in patch_map {
            merged.insert(k.clone(), v.clone());
        }
        let validated = validate_widget_props("set", id, &Value::Object(merged))?;
        entry.record.props = with_framework_props(&validated);
        Ok(entry.record.clone())
    }

    /// Widget component state update (`tm_widget_state`): merge into the
    /// script-visible snapshot. No event fires for state pushes (`w.state`
    /// is a getter over this cache, not a subscription).
    pub fn update_state(&mut self, id: &str, patch: Map<String, Value>) {
        if let Some(entry) = self.entry_mut(id) {
            for (k, v) in patch {
                entry.record.state.insert(k, v);
            }
        }
    }

    /// Widget completion (`tm_widget_done`) — resolve `await w.done` with
    /// value. First wins.
    pub fn complete(&mut self, id: &str, value: Value, ctx: &mut Context) {
        if let Some(entry) = self.entry_mut(id) {
            entry.settle_done(value, ctx);
        }
    }

    /// `w.once(event)` — consume a queued event of that name or register a
    /// waiter. Returns `Some(payload)` when a queued event answered
    /// immediately.
    pub fn take_queued(&mut self, id: &str, name: &str) -> Option<Value> {
        let entry = self.entry_mut(id)?;
        let pos = entry.queue.iter().position(|e| e.name == name)?;
        Some(entry.queue.remove(pos).unwrap().payload)
    }

    /// Register a `once` waiter (no queued event was available).
    pub fn push_waiter(&mut self, id: &str, name: &str, resolve: ResolvingFunctions) {
        if let Some(entry) = self.entry_mut(id) {
            entry.waiters.push(OnceWaiter { name: name.to_string(), resolve });
        }
    }

    /// `w.on(event, cb)` — register a live subscription.
    pub fn push_on_sub(&mut self, widget: &str, event: &str, callback: JsFunction) {
        self.on_subs.push(OnSub { widget: widget.to_string(), event: event.to_string(), callback });
    }

    /// A widget event (`tm_widget_event`): hand it to the oldest matching
    /// `once` waiter (settling its promise), else queue it (bounded). The
    /// matching `on` callbacks are returned for the worker to fire (their
    /// JS invocation must run between message-drain steps).
    pub fn enqueue_event(
        &mut self,
        id: &str,
        name: &str,
        payload: Value,
        ctx: &mut Context,
    ) -> Vec<JsFunction> {
        let Some(entry) = self.entry_mut(id) else {
            return Vec::new();
        };
        if let Some(pos) = entry.waiters.iter().position(|w| w.name == name) {
            let waiter = entry.waiters.remove(pos);
            call_resolve(&waiter.resolve, payload.clone(), ctx);
        } else {
            entry.queue.push_back(WidgetEvent { name: name.to_string(), payload: payload.clone() });
            if entry.queue.len() > MAX_QUEUED_EVENTS {
                entry.queue.pop_front();
            }
        }
        self.on_subs
            .iter()
            .filter(|s| s.widget == id && s.event == name)
            .map(|s| s.callback.clone())
            .collect()
    }

    /// Drop an `on` subscription (the unsubscribe function's work).
    /// Identity is by JsFunction pointer equality.
    pub fn remove_on_sub(&mut self, callback: &JsFunction) {
        self.on_subs.retain(|s| !std::ptr::eq(
            s.callback.as_ref(),
            callback.as_ref(),
        ));
    }

    /// Live records in creation order (snapshot for `tm_attach_run` and
    /// the Stage).
    pub fn records(&self) -> Vec<WidgetRecord> {
        self.order
            .iter()
            .filter_map(|id| self.entries.iter().find(|e| e.record.id.as_str() == id.as_str()))
            .map(|e| e.record.clone())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&WidgetRecord> {
        self.entries.iter().find(|e| e.record.id == id).map(|e| &e.record)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.record.id == id)
    }

    fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.record.id == id)
    }
}

impl Entry {
    fn settle_done(&mut self, value: Value, ctx: &mut Context) {
        if self.done_settled {
            return;
        }
        self.done_settled = true;
        if let Some(resolvers) = self.done.take() {
            call_resolve(&resolvers, value, ctx);
        }
    }
}

/// Resolved framework props folded back into the record's props map (the
/// webview Stage still reads `area`/`z` from there).
fn with_framework_props(validated: &ValidatedProps) -> Map<String, Value> {
    let mut props = validated.props.clone();
    let area = match &validated.area {
        Area::Full => serde_json::json!("full"),
        Area::Top => serde_json::json!("top"),
        Area::Bottom => serde_json::json!("bottom"),
        Area::Center => serde_json::json!("center"),
        Area::Left => serde_json::json!("left"),
        Area::Right => serde_json::json!("right"),
        Area::Rect { col, row, cols, rows } => {
            serde_json::json!({ "col": col, "row": row, "cols": cols, "rows": rows })
        }
    };
    props.insert("area".into(), area);
    props.insert("z".into(), serde_json::json!(validated.z));
    props
}
