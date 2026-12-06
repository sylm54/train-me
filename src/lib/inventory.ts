/**
 * Typed item inventory — the frontend half of `src-tauri/src/inventory.rs`
 * and `item_types.rs`.
 *
 * An item is a name, a description, an item type, the tags of that type
 * it carries and a value per metadata field. The types themselves are the
 * framework's (`agent_data/item_types.json`): `fetchItemTypes` returns
 * them with inheritance applied, the implicit `other` type last. `other`
 * is the free-form catch-all — whatever tags and metadata an `other`
 * item brings are kept.
 *
 * The UI adds and edits strictly: `validateItem` mirrors the backend's
 * strict fit so a form can show what is wrong before submitting, and the
 * backend refuses anything that still slips through. Import is lenient
 * (the backend repairs and reports) and reads the CSV older versions
 * exported.
 */

import { invoke } from "@tauri-apps/api/core";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { isAndroid } from "@/lib/export";

// ── Shapes ──────────────────────────────────────────────────────────────────

export type MetaValue = number | string | boolean;
export type MetaKind = "number" | "string" | "bool";

/** One metadata field of an item type. */
export interface MetaField {
  id: string;
  /** Human label (the id when the type declares none). */
  label: string;
  type: MetaKind;
  /** Display unit of a number (`cm`, `min`, …). */
  unit?: string;
  required?: boolean;
  min?: number;
  max?: number;
  default?: MetaValue;
}

/** An item type with its parent chain's tags and fields folded in. */
export interface ItemType {
  id: string;
  name: string;
  description: string;
  parent?: string;
  /** The tags an item of this type can carry. */
  tags: string[];
  /** The metadata fields an item of this type fills in. */
  metadata: MetaField[];
}

/** An item as a form submits it — no id, no timestamps. */
export interface ItemInput {
  name: string;
  description?: string;
  type: string;
  tags?: string[];
  meta?: Record<string, MetaValue>;
}

/** An item as stored. */
export interface Item {
  id: number;
  name: string;
  description: string;
  type: string;
  tags: string[];
  meta: Record<string, MetaValue>;
  created_at: string;
  updated_at: string;
}

/** An item in an editing session: `id` is `null` until it is saved. */
export interface ItemDraft {
  id: number | null;
  name: string;
  description: string;
  type: string;
  tags: string[];
  meta: Record<string, MetaValue>;
}

/** What an import did (`inventory_import_json`). */
export interface InventoryImportResult {
  imported: number;
  updated: number;
  skipped: number;
  /** Everything that was repaired or skipped, in the file's order. */
  warnings: string[];
}

/** The implicit, free-form type's id. */
export const OTHER_TYPE = "other";

// ── Commands ────────────────────────────────────────────────────────────────

/** The framework's item types, inheritance applied, `other` last. */
export function fetchItemTypes(): Promise<ItemType[]> {
  return invoke<ItemType[]>("inventory_types");
}

/** Every item, by id. */
export function fetchItems(): Promise<Item[]> {
  return invoke<Item[]>("inventory_list_items");
}

export function addItem(item: ItemInput): Promise<Item> {
  return invoke<Item>("inventory_add_item", { item });
}

export function updateItem(id: number, item: ItemInput): Promise<Item> {
  return invoke<Item>("inventory_update_item", { id, item });
}

export function removeItem(id: number): Promise<void> {
  return invoke("inventory_remove_item", { id });
}

/**
 * Save an editing session in one transaction: drafts without an id are
 * inserted, drafts with one updated, and `removeIds` deleted. Strict and
 * all-or-nothing — one invalid draft and nothing is written. Returns the
 * inventory as it stands afterwards.
 */
export function syncItems(
  items: ItemDraft[],
  removeIds: number[],
): Promise<Item[]> {
  return invoke<Item[]>("inventory_sync_items", { items, removeIds });
}

/**
 * Export the inventory as JSON. Desktop asks where to save (returns
 * `null` when the user cancels); Android writes
 * `Downloads/train-me/inventory.json` and opens the share sheet.
 * Resolves with a warning note when sharing failed, else `null`.
 */
export async function exportInventory(): Promise<string | null | undefined> {
  let target: string | null = null;
  if (!(await isAndroid())) {
    target = await saveDialog({
      defaultPath: "inventory.json",
      filters: [{ name: "JSON", extensions: ["json"] }],
    });
    if (!target) return undefined; // cancelled
  }
  return invoke<string | null>("inventory_export_json", { outPath: target });
}

/**
 * Pick a backup and merge it into the inventory (JSON, or the CSV an
 * older version exported). `undefined` when the user cancels the dialog.
 */
export async function importInventory(): Promise<InventoryImportResult | undefined> {
  const selected = await openDialog({
    multiple: false,
    filters: [
      { name: "Inventory backup", extensions: ["json", "csv"] },
    ],
  });
  if (!selected) return undefined;
  const path = typeof selected === "string" ? selected : selected[0];
  return invoke<InventoryImportResult>("inventory_import_json", { path });
}

// ── Form helpers ────────────────────────────────────────────────────────────

/** A blank item of `type`: name and description empty, the type's field
 *  defaults filled in. */
export function blankItem(type: ItemType): ItemInput {
  const meta: Record<string, MetaValue> = {};
  for (const field of type.metadata) {
    if (field.default !== undefined && field.default !== null) {
      meta[field.id] = field.default;
    }
  }
  return { name: "", description: "", type: type.id, tags: [], meta };
}

/** A stored item as an editing session holds it. */
export function toDraft(item: Item): ItemDraft {
  return {
    id: item.id,
    name: item.name,
    description: item.description,
    type: item.type,
    tags: [...item.tags],
    meta: { ...item.meta },
  };
}

/**
 * The type an item's form edits with. A type the framework no longer
 * declares reads as `other`: the item keeps everything it carries, since
 * `other` is free-form.
 */
export function typeOf(input: { type: string }, types: ItemType[]): ItemType {
  return (
    types.find((t) => t.id === input.type) ??
    types.find((t) => t.id === OTHER_TYPE) ?? {
      id: OTHER_TYPE,
      name: "Other",
      description: "",
      tags: [],
      metadata: [],
    }
  );
}

/**
 * What is wrong with an item as measured against its type — the strict
 * rules the backend applies on add/update (`item_types::fit_item`). Empty
 * when the item can be saved.
 */
export function validateItem(input: ItemInput, types: ItemType[]): string[] {
  const problems: string[] = [];
  if (!input.name.trim()) problems.push("the item has no name");
  const type = types.find((t) => t.id === input.type);
  if (!type) {
    problems.push(`type \`${input.type}\` is not an item type`);
    return problems;
  }
  const free = type.id === OTHER_TYPE;
  const seen = new Set<string>();
  for (const raw of input.tags ?? []) {
    const tag = raw.trim();
    if (!tag) continue;
    if (seen.has(tag)) continue;
    seen.add(tag);
    if (!free && !type.tags.includes(tag)) {
      problems.push(`tag \`${tag}\` is not a tag of type \`${type.id}\``);
    }
  }
  const meta = input.meta ?? {};
  for (const key of Object.keys(meta)) {
    if (!free && !type.metadata.some((f) => f.id === key)) {
      problems.push(`\`${key}\` is not a field of type \`${type.id}\``);
    }
    const v = meta[key];
    if (v !== undefined && v !== null && typeof v === "object") {
      problems.push(`\`${key}\` must be a number, string or bool`);
    }
  }
  if (free) return problems;
  for (const field of type.metadata) {
    const v = meta[field.id];
    if (v === undefined || v === null) {
      if (field.required) problems.push(`\`${field.id}\` is required`);
      continue;
    }
    if (field.type === "number") {
      if (typeof v !== "number" || !Number.isFinite(v)) {
        problems.push(`\`${field.id}\` must be a number`);
        continue;
      }
      const range = rangeText(field);
      if (
        (field.min !== undefined && field.min !== null && v < field.min) ||
        (field.max !== undefined && field.max !== null && v > field.max)
      ) {
        problems.push(`\`${field.id}\` must be ${range} (got ${v})`);
      }
    } else if (field.type === "string") {
      if (typeof v !== "string") problems.push(`\`${field.id}\` must be a string`);
    } else if (typeof v !== "boolean") {
      problems.push(`\`${field.id}\` must be a bool`);
    }
  }
  return problems;
}

function rangeText(field: MetaField): string {
  const { min, max } = field;
  if (min !== undefined && min !== null && max !== undefined && max !== null) {
    return `between ${min} and ${max}`;
  }
  if (min !== undefined && min !== null) return `at least ${min}`;
  if (max !== undefined && max !== null) return `at most ${max}`;
  return "a finite number";
}

/** A metadata value for display: `8 cm`, `yes`, `black`. */
export function formatMetaValue(field: MetaField, value: MetaValue): string {
  if (typeof value === "boolean") return value ? "yes" : "no";
  if (field.unit) return `${value} ${field.unit}`;
  return String(value);
}

/** One item as a single line: `Name · type · tag, tag · size 8 cm`. */
export function itemSummary(
  item: Item | ItemDraft,
  types: ItemType[],
): string {
  const type = typeOf(item, types);
  const bits: string[] = [];
  for (const tag of item.tags) bits.push(tag);
  for (const field of type.metadata) {
    const v = item.meta[field.id];
    if (v === undefined || v === null || v === "") continue;
    bits.push(`${field.label} ${formatMetaValue(field, v)}`);
  }
  return [type.name !== item.name ? type.name : "", ...bits]
    .filter(Boolean)
    .join(" · ");
}
