//! Inventory: the user's typed items, backed by SQLite
//! (`<state_dir>/inventory.db`).
//!
//! An item is a name, a description, an item type, the type's tags it
//! carries and a value for each of the type's metadata fields — the
//! vocabulary itself is the framework's (`item_types.rs`, declared in
//! `agent_data/item_types.json`; `other`, the free-form catch-all, is
//! always available). Rows are
//! stored fitted to that vocabulary: `tags` is a JSON array, `meta` a
//! JSON object keyed by field id.
//!
//! The DB lives **outside the agent sandbox** (in `state_dir/`) and is
//! accessed exclusively via **rusqlite (host libsqlite3)**, through
//! transient connections (open → operate → close on a blocking thread).
//! WAL journal mode lets the UI and the agent read it concurrently
//! without "database is locked" errors.
//!
//! Access paths:
//! - **UI**: the Tauri commands below. Items are added and edited
//!   strictly — an item that does not fit its type is an error.
//! - **Scripts** (`tm:*`): `tm:data.items()` / `itemTypes()` read; the
//!   `items` widget is how a script lets the user edit.
//! - **Agent**: the read-only `inventory` bashkit builtin (registered in
//!   `bash.rs`). The user owns the inventory — the agent only reads it.
//! - **Files**: `inventory_export_json` / `inventory_import_json` back
//!   the items up and merge a backup back in. Import is lenient (an
//!   item is fitted to the vocabulary as best it can, and every repair
//!   is reported), and still reads the CSV exports of older versions.

use std::path::{Path, PathBuf};

use bashkit::{async_trait, Builtin, BuiltinContext, ExecResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::State;

use crate::item_types::{fit_item, Fitted, ItemInput, TypesDoc, OTHER};
use crate::AppState;

// ============================================================================
// Types
// ============================================================================

/// One inventory item as the UI, the scripts and the export see it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Item {
    pub id: i64,
    pub name: String,
    pub description: String,
    /// An item type id (`item_types.rs`); `other` for untyped items.
    #[serde(rename = "type")]
    pub item_type: String,
    /// The type's tags this item carries.
    pub tags: Vec<String>,
    /// One value per metadata field of the item's type.
    pub meta: Map<String, Value>,
    pub created_at: String,
    pub updated_at: String,
}

/// What an import did.
#[derive(Serialize, Debug, Default, Clone)]
pub struct InventoryImportResult {
    /// Items inserted.
    pub imported: usize,
    /// Existing items (same id) overwritten.
    pub updated: usize,
    /// Rows that could not be used at all (no name, unreadable).
    pub skipped: usize,
    /// Everything that was repaired or skipped, in the file's order.
    pub warnings: Vec<String>,
}

// ============================================================================
// Schema bootstrap + migration
// ============================================================================

const ITEMS_DDL: &str = "\
CREATE TABLE items (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT    NOT NULL,
    description TEXT    NOT NULL DEFAULT '',
    type        TEXT    NOT NULL DEFAULT 'other',
    tags        TEXT    NOT NULL DEFAULT '[]',
    meta        TEXT    NOT NULL DEFAULT '{}',
    created_at  TEXT    NOT NULL,
    updated_at  TEXT    NOT NULL
);";

/// Create the inventory schema, migrating an older DB in place, and pin
/// `journal_mode=WAL`. Idempotent.
///
/// The pre-typed-items schema (`category`, `quantity`, `notes` columns
/// and a `wishlist` table) is migrated once: every row becomes an
/// `other` item — the category its single tag, `quantity` its one
/// metadata value, the notes its description — under its old id. The
/// wishlist is dropped.
pub fn ensure_schema(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")
        .map_err(|e| e.to_string())?;
    migrate(&conn)?;
    Ok(())
}

/// Column names of a table, in order.
fn columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(names)
}

fn migrate(conn: &Connection) -> Result<(), String> {
    let cols = columns(conn, "items")?;
    if cols.is_empty() {
        conn.execute_batch(ITEMS_DDL).map_err(|e| e.to_string())?;
    } else if !cols.iter().any(|c| c == "type") {
        let legacy = LegacyCols::detect(&cols);
        conn.execute_batch("ALTER TABLE items RENAME TO items_legacy;")
            .map_err(|e| e.to_string())?;
        let migrated = migrate_legacy_rows(conn, &legacy);
        match migrated {
            Ok(()) => {
                conn.execute_batch("DROP TABLE items_legacy;")
                    .map_err(|e| e.to_string())?;
            }
            Err(e) => {
                // Put the old table back; the next start tries again.
                let _ = conn.execute_batch(
                    "DROP TABLE IF EXISTS items;
                     ALTER TABLE items_legacy RENAME TO items;",
                );
                return Err(e);
            }
        }
    }
    conn.execute_batch("DROP TABLE IF EXISTS wishlist;")
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Which of the pre-typed-items columns an old table has.
struct LegacyCols {
    category: bool,
    quantity: bool,
    notes: bool,
}

impl LegacyCols {
    fn detect(cols: &[String]) -> Self {
        Self {
            category: cols.iter().any(|c| c == "category"),
            quantity: cols.iter().any(|c| c == "quantity"),
            notes: cols.iter().any(|c| c == "notes"),
        }
    }
}

/// Copy the legacy rows into a fresh typed `items` table.
fn migrate_legacy_rows(conn: &Connection, legacy: &LegacyCols) -> Result<(), String> {
    let select = format!(
        "SELECT id, name, {}, {}, {}, created_at, updated_at FROM items_legacy ORDER BY id",
        if legacy.category { "category" } else { "NULL" },
        if legacy.quantity { "quantity" } else { "1" },
        if legacy.notes { "notes" } else { "NULL" },
    );
    let rows: Vec<(i64, String, Option<String>, i64, Option<String>, String, String)> = {
        let mut stmt = conn.prepare(&select).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };
    conn.execute_batch(ITEMS_DDL).map_err(|e| e.to_string())?;
    let mut insert = conn
        .prepare(
            "INSERT INTO items (id, name, description, type, tags, meta, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(|e| e.to_string())?;
    for (id, name, category, quantity, notes, created_at, updated_at) in rows {
        let tags: Vec<String> = category
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .into_iter()
            .collect();
        let meta = Map::from_iter([("quantity".to_string(), Value::from(quantity))]);
        insert
            .execute(params![
                id,
                name,
                notes.unwrap_or_default(),
                OTHER,
                serde_json::to_string(&tags).map_err(|e| e.to_string())?,
                Value::Object(meta).to_string(),
                created_at,
                updated_at,
            ])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Empty the inventory (app-data reset). The schema is ensured first so
/// a reset on a fresh install is not an error.
pub fn wipe(db_path: &Path) -> Result<(), String> {
    ensure_schema(db_path)?;
    let conn = open_db(db_path)?;
    conn.execute("DELETE FROM items", [])
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339()
}

// ============================================================================
// rusqlite helpers
// ============================================================================

/// Open a transient rusqlite connection to the inventory DB.
fn open_db(db_path: &Path) -> Result<Connection, String> {
    Connection::open(db_path).map_err(|e| e.to_string())
}

const ITEM_COLS: &str = "id, name, description, type, tags, meta, created_at, updated_at";

fn map_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let tags: String = row.get(4)?;
    let meta: String = row.get(5)?;
    Ok(Item {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        item_type: row.get(3)?,
        // A cell that does not parse is read as empty rather than
        // failing the whole listing.
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        meta: serde_json::from_str(&meta).unwrap_or_default(),
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// Every item, by id. An empty list when the DB does not exist yet.
pub fn list_items(db_path: &Path) -> Result<Vec<Item>, String> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_db(db_path)?;
    load_items(&conn)
}

fn load_items(conn: &Connection) -> Result<Vec<Item>, String> {
    let mut stmt = conn
        .prepare(&format!("SELECT {ITEM_COLS} FROM items ORDER BY id"))
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], map_item).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn item_by_id(conn: &Connection, id: i64) -> Result<Option<Item>, String> {
    conn.query_row(
        &format!("SELECT {ITEM_COLS} FROM items WHERE id=?1"),
        params![id],
        map_item,
    )
    .optional()
    .map_err(|e| e.to_string())
}

// ============================================================================
// Fitting + writing items
// ============================================================================

/// Fit a submitted item strictly: every problem is an error.
fn fit_strict(input: &ItemInput, types: &TypesDoc) -> Result<Fitted, String> {
    match fit_item(input, types, false) {
        (Some(fitted), _) => Ok(fitted),
        (None, problems) => Err(format!("Invalid item: {}", problems.join("; "))),
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_item(
    conn: &Connection,
    fitted: &Fitted,
    id: Option<i64>,
    created_at: Option<&str>,
    updated_at: Option<&str>,
) -> Result<Item, String> {
    let now = now_rfc3339();
    let (created_at, updated_at) = (created_at.unwrap_or(&now), updated_at.unwrap_or(&now));
    conn.execute(
        "INSERT INTO items (id, name, description, type, tags, meta, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id,
            fitted.name,
            fitted.description,
            fitted.item_type,
            serde_json::to_string(&fitted.tags).map_err(|e| e.to_string())?,
            Value::Object(fitted.meta.clone()).to_string(),
            created_at,
            updated_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    let id = id.unwrap_or_else(|| conn.last_insert_rowid());
    item_by_id(conn, id)?.ok_or_else(|| format!("item {id} vanished after insert"))
}

fn update_item(conn: &Connection, id: i64, fitted: &Fitted) -> Result<Item, String> {
    let changed = conn
        .execute(
            "UPDATE items SET name=?2, description=?3, type=?4, tags=?5, meta=?6, updated_at=?7 \
             WHERE id=?1",
            params![
                id,
                fitted.name,
                fitted.description,
                fitted.item_type,
                serde_json::to_string(&fitted.tags).map_err(|e| e.to_string())?,
                Value::Object(fitted.meta.clone()).to_string(),
                now_rfc3339(),
            ],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("item {id} not found"));
    }
    item_by_id(conn, id)?.ok_or_else(|| format!("item {id} not found"))
}

// ============================================================================
// Tauri commands
// ============================================================================

/// The item types the installed framework declares, inheritance applied,
/// `other` last.
#[tauri::command]
pub fn inventory_types(state: State<'_, AppState>) -> Value {
    TypesDoc::load(&state.agent_dir).to_json()
}

#[tauri::command]
pub async fn inventory_list_items(state: State<'_, AppState>) -> Result<Vec<Item>, String> {
    let db_path = state.state_dir.join("inventory.db");
    tauri::async_runtime::spawn_blocking(move || list_items(&db_path))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn inventory_add_item(
    item: ItemInput,
    state: State<'_, AppState>,
) -> Result<Item, String> {
    write_one(&state, move |conn, types| {
        let fitted = fit_strict(&item, types)?;
        insert_item(conn, &fitted, None, None, None)
    })
    .await
}

#[tauri::command]
pub async fn inventory_update_item(
    id: i64,
    item: ItemInput,
    state: State<'_, AppState>,
) -> Result<Item, String> {
    write_one(&state, move |conn, types| {
        let fitted = fit_strict(&item, types)?;
        update_item(conn, id, &fitted)
    })
    .await
}

#[tauri::command]
pub async fn inventory_remove_item(id: i64, state: State<'_, AppState>) -> Result<(), String> {
    write_one(&state, move |conn, _| {
        let changed = conn
            .execute("DELETE FROM items WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err(format!("item {id} not found"));
        }
        Ok(())
    })
    .await
}

/// Save an editing session in one transaction (the `items` widget's
/// submit): items without an id are inserted, items with one are
/// updated, and the listed ids are removed. Everything is fitted
/// strictly first — one bad item and nothing is written. Returns the
/// inventory as it stands afterwards.
#[tauri::command]
pub async fn inventory_sync_items(
    items: Vec<ItemInputWithId>,
    remove_ids: Vec<i64>,
    state: State<'_, AppState>,
) -> Result<Vec<Item>, String> {
    write_one(&state, move |conn, types| {
        // Validate everything before touching a row.
        let fitted: Vec<(Option<i64>, Fitted)> = items
            .iter()
            .map(|entry| Ok((entry.id, fit_strict(&entry.item, types)?)))
            .collect::<Result<_, String>>()?;
        for id in &remove_ids {
            conn.execute("DELETE FROM items WHERE id=?1", params![id])
                .map_err(|e| e.to_string())?;
        }
        for (id, fitted) in &fitted {
            match id {
                Some(id) => update_item(conn, *id, fitted)?,
                None => insert_item(conn, fitted, None, None, None)?,
            };
        }
        load_items(conn)
    })
    .await
}

/// An item as an editing session submits it: the item plus its id
/// (`null` for one that is new).
#[derive(Deserialize, Clone, Debug)]
pub struct ItemInputWithId {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(flatten)]
    pub item: ItemInput,
}

/// Run one write against the inventory under the installed vocabulary,
/// in a transaction.
async fn write_one<T, F>(state: &State<'_, AppState>, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Connection, &TypesDoc) -> Result<T, String> + Send + 'static,
{
    let db_path = state.state_dir.join("inventory.db");
    let agent_dir = state.agent_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_schema(&db_path)?;
        let conn = open_db(&db_path)?;
        let types = TypesDoc::load(&agent_dir);
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let out = work(&tx, &types)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ============================================================================
// Export / import
// ============================================================================

const EXPORT_FORMAT: &str = "train-me-inventory";
const EXPORT_VERSION: u32 = 1;

/// The export document: the items plus what they are.
fn export_document(items: &[Item]) -> Result<Vec<u8>, String> {
    let doc = json!({
        "format": EXPORT_FORMAT,
        "version": EXPORT_VERSION,
        "exportedAt": chrono::Local::now().to_rfc3339(),
        "items": items,
    });
    serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())
}

/// Tauri command: export the inventory as JSON. Desktop writes to the
/// chosen `out_path`; Android writes `Downloads/train-me/<name>` and
/// opens the share sheet (returning its warning note, if any).
#[tauri::command]
pub async fn inventory_export_json(
    out_path: Option<String>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let db_path = state.state_dir.join("inventory.db");
    let bytes = tauri::async_runtime::spawn_blocking(move || -> Result<Vec<u8>, String> {
        export_document(&list_items(&db_path)?)
    })
    .await
    .map_err(|e| e.to_string())??;
    crate::persist_export_artifact(
        &app,
        out_path,
        &bytes,
        "inventory.json",
        "application/json",
    )
    .await
}

/// One parsed import row, fitted to the vocabulary.
struct PendingItem {
    id: Option<i64>,
    fitted: Fitted,
    created_at: Option<String>,
    updated_at: Option<String>,
}

/// Parse an import file and fit every row (lenient). Returns the rows
/// and the report of what was skipped or repaired.
fn parse_import(bytes: &[u8], types: &TypesDoc) -> (Vec<PendingItem>, InventoryImportResult) {
    let mut report = InventoryImportResult::default();
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4)])
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_string();
    let pending = if head.starts_with('{') || head.starts_with('[') {
        parse_json_import(bytes, types, &mut report)
    } else {
        parse_legacy_csv(bytes, types, &mut report)
    };
    (pending, report)
}

/// An item as a lenient import reads it — the typed shape, or the
/// pre-typed-items one (`category`, `quantity`, `notes`).
fn input_from_value(v: &Value) -> Option<ItemInput> {
    let obj = v.as_object()?;
    let text = |key: &str| obj.get(key).and_then(text_of_scalar);
    let name = text("name")?;
    let mut tags: Vec<String> = match obj.get("tags") {
        Some(Value::Array(entries)) => entries.iter().filter_map(text_of_scalar).collect(),
        _ => Vec::new(),
    };
    if tags.is_empty() {
        tags = text("category").into_iter().collect();
    }
    let mut meta: Map<String, Value> = match obj.get("meta") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if meta.is_empty() {
        if let Some(quantity) = obj.get("quantity").filter(|q| q.is_number()) {
            meta.insert("quantity".to_string(), quantity.clone());
        }
    }
    Some(ItemInput {
        name,
        description: text("description").or_else(|| text("notes")).unwrap_or_default(),
        item_type: text("type").unwrap_or_else(|| OTHER.to_string()),
        tags,
        meta,
    })
}

/// A JSON scalar as its string form.
fn text_of_scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn parse_json_import(
    bytes: &[u8],
    types: &TypesDoc,
    report: &mut InventoryImportResult,
) -> Vec<PendingItem> {
    let root: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            report.warnings.push(format!("the file is not valid JSON: {e}"));
            return Vec::new();
        }
    };
    let entries: &[Value] = match &root {
        Value::Array(entries) => entries,
        Value::Object(map) => match map.get("items") {
            Some(Value::Array(entries)) => entries,
            _ => {
                report.warnings.push("the file has no `items` array".into());
                return Vec::new();
            }
        },
        _ => {
            report.warnings.push("the file is not an inventory export".into());
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (n, entry) in entries.iter().enumerate() {
        let label = format!("item #{}", n + 1);
        let Some(input) = input_from_value(entry) else {
            report.skipped += 1;
            report
                .warnings
                .push(format!("{label}: skipped (not an item object, or no name)"));
            continue;
        };
        let (fitted, problems) = fit_item(&input, types, true);
        let Some(fitted) = fitted else {
            report.skipped += 1;
            report.warnings.push(format!("{label}: skipped ({})", problems.join("; ")));
            continue;
        };
        let name = fitted.name.clone();
        report
            .warnings
            .extend(problems.into_iter().map(|p| format!("{label} `{name}`: {p}")));
        let stamp = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        out.push(PendingItem {
            id: entry.get("id").and_then(Value::as_i64),
            fitted,
            created_at: stamp("created_at"),
            updated_at: stamp("updated_at"),
        });
    }
    out
}

/// Read the CSV exports of older versions (`type,id,name,category,
/// quantity,priority,notes,created_at,updated_at`): the item rows
/// migrate the way the database did; wishlist rows are counted and
/// skipped — the wishlist is gone.
fn parse_legacy_csv(
    bytes: &[u8],
    types: &TypesDoc,
    report: &mut InventoryImportResult,
) -> Vec<PendingItem> {
    let mut pending = Vec::new();
    let mut wishlist = 0usize;
    let mut rdr = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(bytes);
    let headers: Vec<String> = rdr
        .headers()
        .map(|h| h.iter().map(str::to_string).collect())
        .unwrap_or_default();
    // Column by name, falling back to the fixed layout of the old format.
    let column = |name: &str, position: usize| -> Option<usize> {
        headers
            .iter()
            .position(|h| h.eq_ignore_ascii_case(name))
            .or((headers.len() > position).then_some(position))
    };
    let (kind_col, id_col, name_col, cat_col, qty_col, notes_col, created_col, updated_col) = (
        column("type", 0),
        column("id", 1),
        column("name", 2),
        column("category", 3),
        column("quantity", 4),
        column("notes", 6),
        column("created_at", 7),
        column("updated_at", 8),
    );
    for (n, record) in rdr.records().enumerate() {
        let label = format!("row {}", n + 2);
        let record = match record {
            Ok(r) => r,
            Err(e) => {
                report.skipped += 1;
                report.warnings.push(format!("{label}: skipped (parse error: {e})"));
                continue;
            }
        };
        let get = |col: Option<usize>| col.and_then(|c| record.get(c)).unwrap_or("");
        if get(kind_col) == "wishlist" {
            wishlist += 1;
            continue;
        }
        let name = get(name_col).to_string();
        let input = ItemInput {
            name,
            description: get(notes_col).to_string(),
            item_type: OTHER.to_string(),
            tags: vec![get(cat_col).to_string()]
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect(),
            meta: match get(qty_col).parse::<i64>() {
                Ok(q) => Map::from_iter([("quantity".to_string(), Value::from(q))]),
                Err(_) => Map::new(),
            },
        };
        let (fitted, problems) = fit_item(&input, types, true);
        let Some(fitted) = fitted else {
            report.skipped += 1;
            report.warnings.push(format!("{label}: skipped ({})", problems.join("; ")));
            continue;
        };
        report
            .warnings
            .extend(problems.into_iter().map(|p| format!("{label}: {p}")));
        pending.push(PendingItem {
            id: get(id_col).parse::<i64>().ok(),
            fitted,
            created_at: (!get(created_col).is_empty()).then(|| get(created_col).to_string()),
            updated_at: (!get(updated_col).is_empty()).then(|| get(updated_col).to_string()),
        });
    }
    if wishlist > 0 {
        report.skipped += wishlist;
        report.warnings.push(format!(
            "{wishlist} wishlist row(s) were not imported — the wishlist was removed"
        ));
    }
    pending
}

/// Apply parsed import rows: an item whose id exists is updated, any
/// other is inserted (keeping the id it names). Items absent from the
/// file are left alone — an import merges, it never replaces.
fn apply_import(conn: &Connection, pending: &[PendingItem]) -> (usize, usize) {
    let mut imported = 0usize;
    let mut updated = 0usize;
    for row in pending {
        let exists = row
            .id
            .and_then(|id| item_by_id(conn, id).ok().flatten())
            .is_some();
        if exists {
            if update_item(conn, row.id.unwrap(), &row.fitted).is_ok() {
                updated += 1;
            }
        } else if insert_item(
            conn,
            &row.fitted,
            row.id,
            row.created_at.as_deref(),
            row.updated_at.as_deref(),
        )
        .is_ok()
        {
            imported += 1;
        }
    }
    (imported, updated)
}

/// Tauri command: merge an inventory backup into the inventory. JSON
/// (the export format) or the CSV an older version exported. Lenient:
/// see the module docs.
#[tauri::command]
pub async fn inventory_import_json(
    path: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<InventoryImportResult, String> {
    let bytes = read_import_file_bytes(&app, &path).await?;
    let db_path = state.state_dir.join("inventory.db");
    let agent_dir = state.agent_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_schema(&db_path)?;
        let conn = open_db(&db_path)?;
        let types = TypesDoc::load(&agent_dir);
        let (pending, mut report) = parse_import(&bytes, &types);
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let (imported, updated) = apply_import(&tx, &pending);
        tx.commit().map_err(|e| e.to_string())?;
        report.imported = imported;
        report.updated = updated;
        Ok(report)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Read an imported file's bytes, transparently handling an Android
/// `content://` URI (read fully into memory via `tauri-plugin-android-fs`)
/// or a plain filesystem path (`std::fs::read`). Mirrors
/// `package_import::open_zip`.
pub(crate) async fn read_import_file_bytes(
    app: &tauri::AppHandle,
    path: &str,
) -> Result<Vec<u8>, String> {
    if path.starts_with("content://") {
        #[cfg(target_os = "android")]
        {
            use tauri_plugin_android_fs::{AndroidFsExt, FileUri};
            let uri = FileUri::from_uri(path);
            let api = app.android_fs_async();
            let file = api
                .open_file_readable(&uri)
                .await
                .map_err(|e| format!("Failed to open Android content URI '{}': {}", path, e))?;
            tauri::async_runtime::spawn_blocking(move || -> Result<Vec<u8>, std::io::Error> {
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut std::io::BufReader::new(file), &mut buf)?;
                Ok(buf)
            })
            .await
            .map_err(|e| format!("Read task panicked: {}", e))?
            .map_err(|e| format!("Failed to read content URI '{}': {}", path, e))
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = app;
            Err(format!(
                "content:// URI not supported on this platform: {}",
                path
            ))
        }
    } else {
        let p = PathBuf::from(path);
        if !p.exists() {
            return Err(format!("file not found: {}", path));
        }
        std::fs::read(&p).map_err(|e| format!("Failed to read '{}': {}", path, e))
    }
}

// ============================================================================
// Builtin (agent-facing, read-only)
// ============================================================================
//
//   inventory items            — every item
//   inventory items <id>       — one item
//   inventory types            — the item types the framework declares
//   inventory types <id>       — one item type
//
// The user owns the inventory: the agent reads it, the user (and the
// scripts' `items` widget) edits it.

pub struct InventoryBuiltin {
    db_path: PathBuf,
    agent_dir: PathBuf,
}

impl InventoryBuiltin {
    /// Register this builtin on a [`bashkit::BashBuilder`]. `agent_dir`
    /// is where `item_types.json` lives.
    pub fn register(
        builder: bashkit::BashBuilder,
        db_path: PathBuf,
        agent_dir: PathBuf,
    ) -> bashkit::BashBuilder {
        builder.builtin(
            "inventory",
            Box::new(Self {
                db_path,
                agent_dir,
            }),
        )
    }
}

fn fmt_item_row(out: &mut String, item: &Item) {
    out.push_str(&format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        item.id,
        item.name,
        item.item_type,
        item.tags.join(","),
        Value::Object(item.meta.clone()),
        item.description,
        item.updated_at,
    ));
}

/// `size:number(cm, required, 0–100, default 10)` — a field on one line.
fn fmt_field(field: &crate::item_types::MetaField) -> String {
    let mut parts = vec![field.kind.clone()];
    if let Some(unit) = &field.unit {
        parts.push(unit.clone());
    }
    if field.required {
        parts.push("required".into());
    }
    match (field.min, field.max) {
        (Some(a), Some(b)) => parts.push(format!("{a}–{b}")),
        (Some(a), None) => parts.push(format!("≥ {a}")),
        (None, Some(b)) => parts.push(format!("≤ {b}")),
        (None, None) => {}
    }
    if let Some(default) = &field.default {
        parts.push(format!("default {default}"));
    }
    if field.label != field.id {
        parts.push(format!("\"{}\"", field.label));
    }
    format!("{}:{}({})", field.id, parts[0], parts[1..].join(", "))
}

fn fmt_type_row(out: &mut String, t: &crate::item_types::ItemType) {
    out.push_str(&format!(
        "{}\t{}\t{}\t{}\t{}\n",
        t.id,
        t.name,
        t.parent.as_deref().unwrap_or("-"),
        if t.tags.is_empty() { "-".to_string() } else { t.tags.join(",") },
        if t.metadata.is_empty() {
            "-".to_string()
        } else {
            t.metadata
                .iter()
                .map(fmt_field)
                .collect::<Vec<_>>()
                .join("; ")
        },
    ));
}

#[async_trait]
impl Builtin for InventoryBuiltin {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        let usage = "Usage: inventory items [id] | types [id]";

        let group = match ctx.args.first() {
            Some(s) => s.as_str(),
            None => return Ok(ExecResult::err(usage, 1)),
        };

        if group == "types" {
            let doc = TypesDoc::load(&self.agent_dir);
            if !doc.problems.is_empty() {
                return Ok(ExecResult::err(
                    format!("item_types.json is broken:\n{}\n", doc.problems.join("\n")),
                    1,
                ));
            }
            let mut out = String::from("id\tname\tparent\ttags\tmetadata\n");
            match ctx.args.get(1) {
                Some(id) => match doc.get(id) {
                    Some(t) => fmt_type_row(&mut out, t),
                    None => {
                        return Ok(ExecResult::err(
                            format!("item type `{id}` not found\n"),
                            1,
                        ))
                    }
                },
                None => out.extend(
                    doc.types
                        .iter()
                        .map(|t| {
                            let mut row = String::new();
                            fmt_type_row(&mut row, t);
                            row
                        })
                        .collect::<Vec<_>>(),
                ),
            }
            return Ok(ExecResult::ok(out));
        }

        if group != "items" {
            return Ok(ExecResult::err(
                format!("unknown subcommand `{group}`. {usage}\n"),
                1,
            ));
        }

        let items = match list_items(&self.db_path) {
            Ok(items) => items,
            Err(e) => return Ok(ExecResult::err(format!("db: {e}\n"), 1)),
        };
        match ctx.args.get(1) {
            Some(id) => match id.parse::<i64>() {
                Ok(id) => match items.iter().find(|item| item.id == id) {
                    Some(item) => {
                        let mut out = String::from(
                            "id\tname\ttype\ttags\tmeta\tdescription\tupdated_at\n",
                        );
                        fmt_item_row(&mut out, item);
                        Ok(ExecResult::ok(out))
                    }
                    None => Ok(ExecResult::err(format!("item {id} not found\n"), 1)),
                },
                Err(_) => Ok(ExecResult::err("items <id> must be a number\n", 1)),
            },
            None => {
                let mut out = String::from("id\tname\ttype\ttags\tmeta\tdescription\tupdated_at\n");
                for item in &items {
                    fmt_item_row(&mut out, item);
                }
                Ok(ExecResult::ok(out))
            }
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_types::{ItemType, MetaField};

    fn temp() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("state").join("inventory.db");
        let agent = tmp.path().join("agent_data");
        std::fs::create_dir_all(&agent).unwrap();
        (tmp, db, agent)
    }

    fn types_doc() -> TypesDoc {
        TypesDoc::parse(
            r#"{ "types": [
                { "id": "toy", "tags": ["device"],
                  "metadata": [ { "id": "size", "type": "number", "required": true, "min": 0 },
                                { "id": "color", "type": "string", "default": "black" } ] } ] }"#,
        )
    }

    fn write_types(agent: &Path) {
        std::fs::write(
            agent.join(crate::item_types::TYPES_FILE),
            r#"{ "types": [
                { "id": "toy", "tags": ["device"],
                  "metadata": [ { "id": "size", "type": "number", "required": true, "min": 0 },
                                { "id": "color", "type": "string", "default": "black" } ] } ] }"#,
        )
        .unwrap();
    }

    fn input(name: &str, item_type: &str, tags: &[&str], meta: Value) -> ItemInput {
        ItemInput {
            name: name.into(),
            description: "a description".into(),
            item_type: item_type.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            meta: meta.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn fresh_schema_is_the_typed_items_table() {
        let (_tmp, db, _agent) = temp();
        ensure_schema(&db).unwrap();
        ensure_schema(&db).unwrap();
        let conn = open_db(&db).unwrap();
        assert_eq!(
            columns(&conn, "items").unwrap(),
            vec!["id", "name", "description", "type", "tags", "meta", "created_at", "updated_at"]
        );
        assert!(columns(&conn, "wishlist").unwrap().is_empty());
        assert!(list_items(&db).unwrap().is_empty());
        assert!(list_items(&db.with_file_name("missing.db")).unwrap().is_empty());
    }

    /// A database as an older version left it.
    fn legacy_db(db: &Path) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, category TEXT,
                quantity INTEGER NOT NULL DEFAULT 1, notes TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE INDEX idx_items_category ON items(category);
             CREATE TABLE wishlist (
                id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, category TEXT,
                priority TEXT, notes TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO items (id, name, category, quantity, notes, created_at, updated_at)
                VALUES (1, 'Rope', 'bondage', 2, 'soft cotton', 'c1', 'u1'),
                       (2, 'Candle', '', 1, NULL, 'c2', 'u2'),
                       (7, 'Gag', 'bondage', 3, 'leather', 'c7', 'u7');
             INSERT INTO wishlist (name, created_at, updated_at)
                VALUES ('Something', 'w1', 'w1');",
        )
        .unwrap();
    }

    #[test]
    fn legacy_database_migrates_in_place() {
        let (_tmp, db, _agent) = temp();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        legacy_db(&db);
        ensure_schema(&db).unwrap();

        let items = list_items(&db).unwrap();
        let by_id = |id: i64| items.iter().find(|i| i.id == id).cloned().unwrap();
        let rope = by_id(1);
        assert_eq!(rope.item_type, "other");
        assert_eq!(rope.tags, vec!["bondage"]);
        assert_eq!(rope.meta["quantity"], json!(2));
        assert_eq!(rope.description, "soft cotton");
        assert_eq!((rope.created_at.as_str(), rope.updated_at.as_str()), ("c1", "u1"));
        // An empty category is no tag; NULL notes are an empty description.
        let candle = by_id(2);
        assert!(candle.tags.is_empty());
        assert_eq!(candle.description, "");
        assert_eq!(by_id(7).name, "Gag");
        assert_eq!(items.len(), 3);

        let conn = open_db(&db).unwrap();
        assert!(columns(&conn, "items_legacy").unwrap().is_empty());
        assert!(columns(&conn, "wishlist").unwrap().is_empty());
        // New rows continue after the highest migrated id.
        let fitted = fit_strict(&input("New", "other", &[], json!({})), &types_doc()).unwrap();
        assert_eq!(insert_item(&conn, &fitted, None, None, None).unwrap().id, 8);

        // Idempotent: a second pass changes nothing.
        ensure_schema(&db).unwrap();
        assert_eq!(list_items(&db).unwrap().len(), 4);
    }

    #[test]
    fn add_update_sync_strictly() {
        let (_tmp, db, agent) = temp();
        write_types(&agent);
        ensure_schema(&db).unwrap();
        let conn = open_db(&db).unwrap();
        let types = TypesDoc::load(&agent);

        // An item that does not fit its type is refused.
        let bad = input("Plug", "toy", &["pink"], json!({ "size": -1 }));
        assert!(fit_strict(&bad, &types).is_err());
        let bad = input("Plug", "wand", &[], json!({}));
        assert!(fit_strict(&bad, &types).is_err());

        let fitted = fit_strict(
            &input("Plug", "toy", &["device"], json!({ "size": 4, "color": "red" })),
            &types,
        )
        .unwrap();
        let item = insert_item(&conn, &fitted, None, None, None).unwrap();
        assert_eq!(item.id, 1);
        assert_eq!(item.meta, json!({ "size": 4, "color": "red" }).as_object().unwrap().clone());
        assert_eq!(item.description, "a description");

        let fitted = fit_strict(&input("Plug XL", "other", &[], json!({})), &types).unwrap();
        let updated = update_item(&conn, 1, &fitted).unwrap();
        assert_eq!(updated.name, "Plug XL");
        assert_eq!(updated.item_type, "other");
        assert!(updated.tags.is_empty() && updated.meta.is_empty());
        assert!(update_item(&conn, 99, &fitted).is_err());

        // Round-trips through the DB as JSON, not strings.
        let back = list_items(&db).unwrap();
        assert_eq!(back, vec![updated.clone()]);

        // `other` is always available even without a types file.
        let bare = TypesDoc::load(&agent.with_file_name("nowhere"));
        assert!(fit_strict(&input("X", "other", &[], json!({})), &bare).is_ok());
        assert_eq!(bare.types.len(), 1);
    }

    fn with_id(id: Option<i64>, item: ItemInput) -> ItemInputWithId {
        ItemInputWithId { id, item }
    }

    #[test]
    fn sync_is_all_or_nothing() {
        let (_tmp, db, agent) = temp();
        write_types(&agent);
        ensure_schema(&db).unwrap();
        let types = TypesDoc::load(&agent);
        let tx = open_db(&db).unwrap();

        // Insert three through a sync.
        let rows = vec![
            with_id(None, input("A", "toy", &[], json!({ "size": 1 }))),
            with_id(None, input("B", "toy", &[], json!({ "size": 2 }))),
            with_id(None, input("C", "other", &[], json!({}))),
        ];
        let fitted: Vec<(Option<i64>, Fitted)> = rows
            .iter()
            .map(|r| Ok((r.id, fit_strict(&r.item, &types)?)))
            .collect::<Result<_, String>>()
            .unwrap();
        for (id, f) in &fitted {
            insert_item(&tx, f, *id, None, None).unwrap();
        }
        assert_eq!(load_items(&tx).unwrap().len(), 3);

        // One bad row refuses the batch before anything is written.
        let bad = vec![
            with_id(None, input("D", "toy", &[], json!({ "size": 3 }))),
            with_id(None, input("E", "toy", &[], json!({}))),
        ];
        let res: Result<Vec<(Option<i64>, Fitted)>, String> = bad
            .iter()
            .map(|r| Ok((r.id, fit_strict(&r.item, &types)?)))
            .collect();
        assert!(res.is_err());
        assert_eq!(load_items(&tx).unwrap().len(), 3);

        // Update, insert and remove in one pass.
        let rows = vec![
            with_id(Some(1), input("A2", "toy", &["device"], json!({ "size": 10 }))),
            with_id(None, input("D", "other", &[], json!({}))),
        ];
        let fitted: Vec<(Option<i64>, Fitted)> = rows
            .iter()
            .map(|r| Ok((r.id, fit_strict(&r.item, &types)?)))
            .collect::<Result<_, String>>()
            .unwrap();
        for id in &[2] {
            tx.execute("DELETE FROM items WHERE id=?1", params![id]).unwrap();
        }
        for (id, f) in &fitted {
            match id {
                Some(id) => update_item(&tx, *id, f).unwrap(),
                None => insert_item(&tx, f, None, None, None).unwrap(),
            };
        }
        let after = load_items(&tx).unwrap();
        assert_eq!(
            after.iter().map(|i| (i.id, i.name.as_str())).collect::<Vec<_>>(),
            vec![(1, "A2"), (3, "C"), (4, "D")]
        );
        assert_eq!(after[0].tags, vec!["device"]);
    }

    #[test]
    fn export_then_import_round_trips() {
        let (_tmp, db, agent) = temp();
        write_types(&agent);
        ensure_schema(&db).unwrap();
        let types = TypesDoc::load(&agent);
        let conn = open_db(&db).unwrap();
        for (name, size) in [("A", 1), ("B", 2)] {
            let fitted = fit_strict(
                &ItemInput {
                    description: format!("desc {name}"),
                    ..input(name, "toy", &["device"], json!({ "size": size }))
                },
                &types,
            )
            .unwrap();
            insert_item(&conn, &fitted, None, None, None).unwrap();
        }
        let doc = export_document(&list_items(&db).unwrap()).unwrap();
        let text = String::from_utf8(doc.clone()).unwrap();
        assert!(text.contains("\"format\": \"train-me-inventory\""));

        // Into an empty database: both rows land under their old ids.
        let db2 = db.with_file_name("other.db");
        std::fs::remove_file(&db2).ok();
        ensure_schema(&db2).unwrap();
        let conn2 = open_db(&db2).unwrap();
        let (pending, report) = parse_import(&doc, &types);
        assert!(report.warnings.is_empty() && report.skipped == 0, "{report:?}");
        let (imported, updated) = apply_import(&conn2, &pending);
        assert_eq!((imported, updated), (2, 0));
        assert_eq!(list_items(&db2).unwrap(), list_items(&db).unwrap());

        // Importing over existing rows updates them.
        let (imported, updated) = apply_import(&conn2, &pending);
        assert_eq!((imported, updated), (0, 2));
    }

    #[test]
    fn import_is_lenient_and_reports() {
        let (_tmp, _db, agent) = temp();
        write_types(&agent);
        let types = TypesDoc::load(&agent);
        let file = br#"[
            { "name": "Plug", "type": "toy", "tags": ["device", "pink"], "size": 4 },
            { "name": "Wand", "type": "wand", "tags": [], "meta": { "power": 3 } },
            { "name": "", "type": "toy" },
            { "type": "toy" },
            { "notes": "not an item" },
            { "name": "Rope", "category": "bondage", "quantity": 2, "notes": "cotton" },
            { "id": 5, "name": "Big", "type": "toy", "meta": { "size": "12" }, "created_at": "c5" }
        ]"#;
        let (pending, report) = parse_import(file, &types);
        assert_eq!(pending.len(), 4, "{report:?}");
        assert_eq!(report.skipped, 3);
        assert_eq!(report.imported, 0);

        let plug = &pending[0].fitted;
        assert_eq!(plug.tags, vec!["device"], "the unknown tag is dropped");
        // A required field that the row left out is filled in (no default
        // declared → 0) and reported, never silently absent.
        assert_eq!(plug.meta["size"], json!(0));
        // An unknown type falls back to `other`, which keeps what it brought.
        let wand = &pending[1].fitted;
        assert_eq!(wand.item_type, "other");
        assert_eq!(wand.meta, json!({ "power": 3 }).as_object().unwrap().clone());
        let rope = &pending[2].fitted;
        assert_eq!(rope.item_type, "other");
        assert_eq!(rope.tags, vec!["bondage"]);
        assert_eq!(rope.meta["quantity"], json!(2));
        assert_eq!(rope.description, "cotton");
        let big = &pending[3];
        assert_eq!((big.id, big.created_at.as_deref()), (Some(5), Some("c5")));
        assert_eq!(big.fitted.meta["size"], json!(12));

        let joined = report.warnings.join("\n");
        for want in [
            "item #1 `Plug`: tag `pink` is not a tag of type `toy`",
            "`size` is required",
            "item #2 `Wand`: type `wand` is not an item type — stored as `other`",
            "item #3: skipped (the item has no name)",
            "item #5: skipped (not an item object",
            "item #7 `Big`: `size` must be a number — read 12 from",
        ] {
            assert!(joined.contains(want), "missing `{want}` in:\n{joined}");
        }

        // Unreadable files are an error in the report, not a panic.
        let (_, report) = parse_import(b"{ nope", &types);
        assert!(report.warnings[0].contains("not valid JSON"));
        let (_, report) = parse_import(br#"{"nope": 1}"#, &types);
        assert!(report.warnings[0].contains("`items` array"));
        let (pending, report) = parse_import(b"[]", &types);
        assert!(pending.is_empty() && report.warnings.is_empty());
    }

    #[test]
    fn legacy_csv_exports_still_import() {
        let (_tmp, _db, agent) = temp();
        let types = TypesDoc::load(&agent);
        let csv = b"type,id,name,category,quantity,priority,notes,created_at,updated_at\r\n\
                   item,3,Rope,bondage,2,,soft cotton,c3,u3\r\n\
                   wishlist,1,Something,bondage,,high,,w1,w1\r\n\
                   item,,Candle,,1,,\"c with, comma\",,u4\r\n\
                   item,9,,bondage,1,,no name,c,u\r\n";
        let (pending, report) = parse_import(csv, &types);
        assert_eq!(pending.len(), 2, "{report:?}");
        assert_eq!((pending[0].id, pending[0].created_at.as_deref()), (Some(3), Some("c3")));
        assert_eq!(pending[0].fitted.tags, vec!["bondage"]);
        assert_eq!(pending[0].fitted.meta["quantity"], json!(2));
        assert_eq!(pending[0].fitted.description, "soft cotton");
        assert_eq!(pending[1].id, None);
        assert_eq!(pending[1].fitted.name, "Candle");
        assert!(pending[1].fitted.tags.is_empty());
        assert_eq!(pending[1].fitted.description, "c with, comma");
        assert_eq!(report.skipped, 2, "the wishlist row and the nameless row");
        let joined = report.warnings.join("\n");
        assert!(joined.contains("1 wishlist row(s) were not imported"), "{joined}");
        assert!(joined.contains("row 5: skipped"), "{joined}");
    }

    #[test]
    fn builtin_reads_items_and_types() {
        let (_tmp, db, agent) = temp();
        write_types(&agent);
        ensure_schema(&db).unwrap();
        let types = TypesDoc::load(&agent);
        let conn = open_db(&db).unwrap();
        let fitted = fit_strict(
            &input("Plug", "toy", &["device"], json!({ "size": 4 })),
            &types,
        )
        .unwrap();
        insert_item(&conn, &fitted, None, Some("c"), Some("u")).unwrap();
        drop(conn);

        let field = MetaField {
            id: "size".into(),
            label: "Size".into(),
            kind: "number".into(),
            unit: Some("cm".into()),
            required: true,
            min: Some(0.0),
            max: None,
            default: None,
        };
        let mut out = String::new();
        fmt_type_row(
            &mut out,
            &ItemType {
                id: "toy".into(),
                name: "Toy".into(),
                description: String::new(),
                parent: None,
                tags: vec!["device".into()],
                metadata: vec![field],
            },
        );
        assert_eq!(
            out,
            "toy\tToy\t-\tdevice\tsize:number(cm, required, \u{2265} 0, \"Size\")\n"
        );
        let item = list_items(&db).unwrap().remove(0);
        let mut out = String::new();
        fmt_item_row(&mut out, &item);
        assert_eq!(out, "1\tPlug\ttoy\tdevice\t{\"size\":4}\ta description\tu\n");
    }

    #[test]
    fn wipe_empties_the_inventory() {
        let (_tmp, db, agent) = temp();
        write_types(&agent);
        ensure_schema(&db).unwrap();
        let types = TypesDoc::load(&agent);
        let conn = open_db(&db).unwrap();
        insert_item(
            &conn,
            &fit_strict(&input("A", "other", &[], json!({})), &types).unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
        wipe(&db).unwrap();
        assert!(list_items(&db).unwrap().is_empty());
        // A wipe on a fresh install creates the schema and succeeds.
        let fresh = db.with_file_name("fresh.db");
        wipe(&fresh).unwrap();
        assert!(list_items(&fresh).unwrap().is_empty());
    }
}
