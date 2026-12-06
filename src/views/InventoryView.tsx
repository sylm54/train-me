/**
 * Inventory view: the user's typed items (backed by SQLite).
 *
 * An item is a name, a description, an item type, the tags of that type
 * it carries and a value per metadata field. The types are the
 * framework's (`agent_data/item_types.json`); `other` is the free-form
 * catch-all. Data lives in `<state_dir>/inventory.db` — outside the
 * agent sandbox — and is reached only through the `inventory_*` Tauri
 * commands (src-tauri/src/inventory.rs).
 *
 * The user edits here through the shared ItemForm; the agent only reads
 * the inventory (`inventory` builtin, `tm:data.items()`) and adds to it
 * through the `items` widget. The inventory exports as JSON, and a
 * backup merges back in — including the CSV an older version exported.
 */

import { useCallback, useEffect, useState } from "react";
import {
  AlertCircle,
  Check,
  Download,
  Loader2,
  PackageOpen,
  Pencil,
  Plus,
  RefreshCw,
  Trash2,
  Upload,
} from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ItemForm } from "@/components/ItemForm";
import { tauriErrorToString } from "@/lib/types";
import { logActivity } from "@/lib/activity";
import {
  addItem,
  exportInventory,
  fetchItems,
  fetchItemTypes,
  formatMetaValue,
  importInventory,
  OTHER_TYPE,
  removeItem,
  updateItem,
  type Item,
  type ItemInput,
  type ItemType,
} from "@/lib/inventory";

type FileStatus =
  | { kind: "ok"; text: string }
  | { kind: "warn"; text: string }
  | { kind: "error"; text: string };

export function InventoryView() {
  const [items, setItems] = useState<Item[]>([]);
  const [types, setTypes] = useState<ItemType[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);

  // JSON import/export state
  const [fileBusy, setFileBusy] = useState(false);
  const [fileStatus, setFileStatus] = useState<FileStatus | null>(null);

  const refresh = useCallback(async () => {
    setError(null);
    try {
      const [it, ty] = await Promise.all([fetchItems(), fetchItemTypes()]);
      setItems(it);
      setTypes(ty);
    } catch (e) {
      setError(tauriErrorToString(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const handleRefresh = useCallback(async () => {
    setRefreshing(true);
    try {
      await refresh();
    } finally {
      setRefreshing(false);
    }
  }, [refresh]);

  const handleAdd = useCallback(
    async (input: ItemInput) => {
      const item = await addItem(input);
      await logActivity("inventory", "add_item", `#${item.id} ${item.name}`);
      await refresh();
    },
    [refresh],
  );

  const handleUpdate = useCallback(
    async (id: number, input: ItemInput) => {
      await updateItem(id, input);
      await logActivity("inventory", "update_item", `#${id} ${input.name}`);
      await refresh();
    },
    [refresh],
  );

  const handleRemove = useCallback(
    async (id: number) => {
      await removeItem(id);
      await logActivity("inventory", "remove_item", `#${id}`);
      await refresh();
    },
    [refresh],
  );

  /** Export the inventory as JSON (a save dialog on desktop, the share
   *  sheet on Android). */
  const handleExport = useCallback(async () => {
    setFileBusy(true);
    setFileStatus(null);
    try {
      const note = await exportInventory();
      if (note === undefined) return; // cancelled
      await logActivity("inventory", "export_json", `${items.length} items`);
      setFileStatus({
        kind: "ok",
        text: note ?? `Exported ${items.length} item(s).`,
      });
    } catch (e) {
      setFileStatus({ kind: "error", text: tauriErrorToString(e) });
    } finally {
      setFileBusy(false);
    }
  }, [items.length]);

  /** Merge a backup in (JSON, or the CSV an older version exported). */
  const handleImport = useCallback(async () => {
    setFileBusy(true);
    setFileStatus(null);
    try {
      const res = await importInventory();
      if (!res) return; // cancelled
      await logActivity(
        "inventory",
        "import",
        `${res.imported} new, ${res.updated} updated`,
      );
      await refresh();
      const skipped = res.skipped > 0 ? `, ${res.skipped} skipped` : "";
      const shown = res.warnings.slice(0, 5).join("\n");
      const more = res.warnings.length - 5;
      setFileStatus({
        kind: res.warnings.length > 0 ? "warn" : "ok",
        text:
          `Imported ${res.imported} new, updated ${res.updated}${skipped}.` +
          (shown ? `\n${shown}` : "") +
          (more > 0 ? `\n… and ${more} more` : ""),
      });
    } catch (e) {
      setFileStatus({ kind: "error", text: tauriErrorToString(e) });
    } finally {
      setFileBusy(false);
    }
  }, [refresh]);

  const busy = loading || refreshing || fileBusy;

  return (
    <div className="flex-1 overflow-y-auto">
      <div className="max-w-5xl mx-auto p-4 sm:p-6 space-y-6">
        <header className="flex items-start justify-between gap-4">
          <div className="flex items-start gap-3">
            <div className="size-10 rounded-xl bg-[var(--color-pink-100)] grid place-items-center text-[var(--color-pink-600)]">
              <PackageOpen size={18} />
            </div>
            <div>
              <h1 className="text-2xl font-semibold tracking-tight">
                Inventory
              </h1>
              <p className="text-xs text-[var(--color-muted-foreground)] mt-1">
                What you own, typed by the framework's item types. Backup
                and restore as JSON.
              </p>
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-2 shrink-0">
            <Button
              variant="outline"
              size="sm"
              onClick={() => void handleExport()}
              disabled={busy}
            >
              {fileBusy ? (
                <Loader2 className="animate-spin" />
              ) : (
                <Download />
              )}
              <span className="hidden sm:inline">Export</span>
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void handleImport()}
              disabled={busy}
            >
              {fileBusy ? (
                <Loader2 className="animate-spin" />
              ) : (
                <Upload />
              )}
              <span className="hidden sm:inline">Import</span>
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void handleRefresh()}
              disabled={busy}
            >
              {refreshing ? <Loader2 className="animate-spin" /> : <RefreshCw />}
              Refresh
            </Button>
          </div>
        </header>

        {fileStatus && !fileBusy && (
          <div
            className={`flex items-start gap-2 rounded-lg border p-3 text-sm whitespace-pre-line ${
              fileStatus.kind === "ok"
                ? "border-[var(--color-success)] text-[var(--color-success)]"
                : "border-[var(--color-warning)] bg-[var(--color-surface-muted)] text-[var(--color-foreground)]"
            }`}
          >
            {fileStatus.kind === "ok" ? (
              <Check size={16} className="mt-0.5 shrink-0" />
            ) : (
              <AlertCircle size={16} className="mt-0.5 shrink-0" />
            )}
            <span className="break-words">{fileStatus.text}</span>
          </div>
        )}

        {error && (
          <div className="flex items-start gap-2 rounded-lg border border-[var(--color-danger)] bg-[var(--color-pink-50)] p-3 text-sm text-[var(--color-danger)]">
            <AlertCircle size={16} className="mt-0.5 shrink-0" />
            <div className="flex-1">
              <div className="font-medium">Couldn't load inventory</div>
              <div className="text-xs opacity-90 break-words">{error}</div>
            </div>
          </div>
        )}

        {loading ? (
          <div className="flex items-center justify-center gap-2 text-sm text-[var(--color-muted-foreground)] py-12">
            <Loader2 size={16} className="animate-spin" />
            Loading…
          </div>
        ) : (
          <>
            <ItemsSection
              items={items}
              types={types}
              onAdd={handleAdd}
              onUpdate={handleUpdate}
              onRemove={handleRemove}
              disabled={busy}
            />
            <TypesLegend types={types} />
          </>
        )}
      </div>
    </div>
  );
}

// ──────────────────────────────────────────────────────────────────────────
// Items
// ──────────────────────────────────────────────────────────────────────────

interface ItemsSectionProps {
  items: Item[];
  types: ItemType[];
  onAdd: (input: ItemInput) => Promise<void>;
  onUpdate: (id: number, input: ItemInput) => Promise<void>;
  onRemove: (id: number) => Promise<void>;
  disabled: boolean;
}

function ItemsSection({
  items,
  types,
  onAdd,
  onUpdate,
  onRemove,
  disabled,
}: ItemsSectionProps) {
  const [showAdd, setShowAdd] = useState(false);
  const [editing, setEditing] = useState<number | null>(null);
  /** Type filter: `null` = every type. */
  const [filter, setFilter] = useState<string | null>(null);

  const shown =
    filter === null ? items : items.filter((item) => item.type === filter);
  // Types worth a filter chip: the declared ones plus any type an item
  // still carries that the framework has since dropped.
  const dropped = items
    .map((i) => i.type)
    .filter((id) => !types.some((t) => t.id === id))
    .filter((id, i, all) => all.indexOf(id) === i);
  const filterable = [
    ...types.filter((t) => t.id !== OTHER_TYPE).map((t) => t.id),
    ...dropped,
    OTHER_TYPE,
  ];

  const remove = async (item: Item) => {
    if (!window.confirm(`Remove "${item.name}" from the inventory?`)) return;
    setEditing(null);
    await onRemove(item.id);
  };

  return (
    <section className="border border-[var(--color-border)] rounded-lg bg-[var(--color-surface)] overflow-hidden">
      <header className="flex items-baseline justify-between gap-3 px-5 py-3 border-b border-[var(--color-border)] bg-[var(--color-pink-50)]">
        <div className="min-w-0 flex items-baseline gap-2">
          <h2 className="text-base font-semibold">Items</h2>
          <span className="text-xs text-[var(--color-muted-foreground)]">
            {items.length} {items.length === 1 ? "item" : "items"}
          </span>
        </div>
        <Button
          variant="outline"
          size="sm"
          onClick={() => {
            setShowAdd((v) => !v);
            setEditing(null);
          }}
          disabled={disabled}
        >
          <Plus />
          Add
        </Button>
      </header>

      <div className="p-4 space-y-3">
        {showAdd && (
          <div className="rounded-lg border border-[var(--color-border)] bg-[var(--color-background)] p-3">
            <ItemForm
              types={types}
              initial={null}
              defaultType={filter ?? undefined}
              submitLabel="Add item"
              cancelLabel="Cancel"
              disabled={disabled}
              onSubmit={async (input) => {
                await onAdd(input);
                setShowAdd(false);
              }}
              onCancel={() => setShowAdd(false)}
            />
          </div>
        )}

        {items.length === 0 ? (
          <div className="text-center py-6 text-sm text-[var(--color-muted-foreground)]">
            Nothing listed yet. Click <strong>Add</strong> — or let the
            framework's setup ask.
          </div>
        ) : (
          <>
            {filterable.length > 1 && (
              <div className="flex flex-wrap gap-1.5">
                <FilterChip
                  label="All"
                  on={filter === null}
                  onClick={() => setFilter(null)}
                />
                {filterable.map((id) => {
                  const type = types.find((t) => t.id === id);
                  return (
                    <FilterChip
                      key={id}
                      label={type?.name ?? `${id} (removed type)`}
                      on={filter === id}
                      onClick={() => setFilter((f) => (f === id ? null : id))}
                    />
                  );
                })}
              </div>
            )}
            <div className="overflow-x-auto">
              <table className="w-full border-collapse text-sm">
                <thead>
                  <tr>
                    {["Item", "Type", "Tags", "Details", ""].map((h, i) => (
                      <th
                        key={i}
                        className="border-b border-[var(--color-border)] px-3 py-2 text-left font-medium text-[var(--color-muted-foreground)] whitespace-nowrap"
                      >
                        {h}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {shown.map((item, ri) => {
                    const type = types.find((t) => t.id === item.type);
                    const meta = metaEntries(item, types);
                    const zebra =
                      ri % 2 === 0
                        ? "bg-transparent"
                        : "bg-[var(--color-surface-muted)]";
                    return (
                      <tr key={item.id} className={zebra}>
                        {editing === item.id ? (
                          <td
                            colSpan={5}
                            className="border-b border-[var(--color-border)] px-3 py-3"
                          >
                            <ItemForm
                              types={types}
                              initial={item}
                              submitLabel="Save"
                              cancelLabel="Cancel"
                              disabled={disabled}
                              onSubmit={async (input) => {
                                await onUpdate(item.id, input);
                                setEditing(null);
                              }}
                              onCancel={() => setEditing(null)}
                            />
                          </td>
                        ) : (
                          <>
                            <td className="border-b border-[var(--color-border)] px-3 py-2 align-top">
                              <div className="font-medium">{item.name}</div>
                              {item.description && (
                                <div className="max-w-xs text-xs text-[var(--color-muted-foreground)] whitespace-normal">
                                  {item.description}
                                </div>
                              )}
                            </td>
                            <td className="border-b border-[var(--color-border)] px-3 py-2 align-top whitespace-nowrap">
                              <Badge variant="secondary">
                                {type?.name ?? `${item.type} (removed type)`}
                              </Badge>
                            </td>
                            <td className="border-b border-[var(--color-border)] px-3 py-2 align-top">
                              <div className="flex flex-wrap gap-1">
                                {item.tags.length === 0 ? (
                                  <span className="text-[var(--color-muted-foreground)]">
                                    —
                                  </span>
                                ) : (
                                  item.tags.map((tag) => (
                                    <span
                                      key={tag}
                                      className="rounded-full border border-[var(--color-border)] px-2 py-0.5 text-xs"
                                    >
                                      {tag}
                                    </span>
                                  ))
                                )}
                              </div>
                            </td>
                            <td className="border-b border-[var(--color-border)] px-3 py-2 align-top">
                              <div className="flex flex-wrap gap-x-3 gap-y-1 text-xs">
                                {meta.length === 0 ? (
                                  <span className="text-[var(--color-muted-foreground)]">
                                    —
                                  </span>
                                ) : (
                                  meta.map(([key, entry]) => (
                                    <span key={key} className="whitespace-nowrap">
                                      <span className="text-[var(--color-muted-foreground)]">
                                        {entry.label}
                                      </span>{" "}
                                      {entry.value}
                                    </span>
                                  ))
                                )}
                              </div>
                            </td>
                            <td className="border-b border-[var(--color-border)] px-3 py-2 align-top whitespace-nowrap">
                              <div className="flex gap-1">
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  className="h-7 w-7 p-0"
                                  onClick={() => {
                                    setEditing(item.id);
                                    setShowAdd(false);
                                  }}
                                  disabled={disabled}
                                  aria-label="Edit"
                                >
                                  <Pencil size={14} />
                                </Button>
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  className="h-7 w-7 p-0 text-[var(--color-danger)] hover:text-[var(--color-danger)]"
                                  onClick={() => void remove(item)}
                                  disabled={disabled}
                                  aria-label="Remove"
                                >
                                  <Trash2 size={14} />
                                </Button>
                              </div>
                            </td>
                          </>
                        )}
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {shown.length === 0 && (
              <p className="text-center text-xs text-[var(--color-muted-foreground)]">
                No items of this type.
              </p>
            )}
          </>
        )}
      </div>
    </section>
  );
}

function FilterChip({
  label,
  on,
  onClick,
}: {
  label: string;
  on: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      aria-pressed={on}
      onClick={onClick}
      className={[
        "rounded-full border px-2.5 py-0.5 text-xs transition-colors",
        on
          ? "border-[var(--color-pink-400)] bg-[var(--color-pink-50)] text-[var(--color-pink-700)]"
          : "border-[var(--color-border)] text-[var(--color-muted-foreground)] hover:bg-[var(--color-pink-50)]",
      ].join(" ")}
    >
      {label}
    </button>
  );
}

/** An item's metadata as `(key, {label, value})` — in its type's field
 *  order where the type is known. */
function metaEntries(
  item: Item,
  types: ItemType[],
): [string, { label: string; value: string }][] {
  const type = types.find((t) => t.id === item.type);
  if (!type || type.id === OTHER_TYPE) {
    return Object.entries(item.meta).map(([key, value]) => [
      key,
      { label: `${key}:`, value: String(value) },
    ]);
  }
  return type.metadata
    .filter((field) => {
      const v = item.meta[field.id];
      return v !== undefined && v !== null && v !== "";
    })
    .map((field) => [
      field.id,
      {
        label: `${field.label}:`,
        value: formatMetaValue(field, item.meta[field.id]),
      },
    ]);
}

// ──────────────────────────────────────────────────────────────────────────
// Types legend
// ──────────────────────────────────────────────────────────────────────────

/** What the framework's item types are — each one's tags and fields.
 *  Collapsed: reference, not a workflow. */
function TypesLegend({ types }: { types: ItemType[] }) {
  const declared = types.filter((t) => t.id !== OTHER_TYPE);
  if (declared.length === 0) return null;

  return (
    <details className="border border-[var(--color-border)] rounded-lg bg-[var(--color-surface)]">
      <summary className="cursor-pointer select-none px-5 py-3 text-sm font-medium">
        Item types{" "}
        <span className="text-xs font-normal text-[var(--color-muted-foreground)]">
          {declared.length} declared by the framework
        </span>
      </summary>
      <div className="space-y-3 border-t border-[var(--color-border)] p-4">
        {declared.map((type) => (
          <div key={type.id} className="text-sm">
            <div className="font-medium">
              {type.name}
              {type.parent && (
                <span className="ml-2 text-xs font-normal text-[var(--color-muted-foreground)]">
                  a kind of{" "}
                  {types.find((t) => t.id === type.parent)?.name ?? type.parent}
                </span>
              )}
            </div>
            {type.description && (
              <p className="text-xs text-[var(--color-muted-foreground)]">
                {type.description}
              </p>
            )}
            <p className="text-xs text-[var(--color-muted-foreground)]">
              Tags: {type.tags.length > 0 ? type.tags.join(", ") : "—"}
              {type.metadata.length > 0 && (
                <>
                  {" · "}
                  {type.metadata
                    .map(
                      (f) =>
                        `${f.label} (${f.type}${f.unit ? ` ${f.unit}` : ""}${f.required ? ", required" : ""})`,
                    )
                    .join(", ")}
                </>
              )}
            </p>
          </div>
        ))}
        <p className="text-xs text-[var(--color-muted-foreground)]">
          Every item also fits <strong>Other</strong> — untyped, with free
          tags and details.
        </p>
      </div>
    </details>
  );
}
