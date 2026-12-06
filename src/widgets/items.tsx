/**
 * `items` — the inventory editor: how a script lets the user list what
 * they own.
 *
 * Props: optional `prompt`, `hint`, `skip`, `submit` (default "Save"),
 * `initial` (items the script hands over, prefilled as unsaved — a
 * backup it just read, a suggestion), `types` (the type ids to offer;
 * default all), `allowEmpty` (default true — set false to require at
 * least one item before Save).
 *
 * The widget opens on the whole inventory (every stored item, editable)
 * plus the `initial` entries, and works as a form: add, edit and remove
 * entries, then Save. Saving writes the lot in one transaction
 * (`inventory_sync_items` — new items inserted, edited ones updated,
 * removed ones deleted) and completes the widget — `await w.done` resolves
 * to the inventory as it stands afterwards (`Item[]`). Skip completes with
 * `null` and writes nothing. Every edit mirrors `{ items, count }` into
 * `w.state` and emits `change`.
 *
 * Each entry is edited through the shared ItemForm (a type, a name, a
 * description, the type's tags and metadata fields).
 */

import { useEffect, useRef, useState } from "react";
import { Loader2, Pencil, Plus, Trash2 } from "lucide-react";
import { ItemForm } from "@/components/ItemForm";
import { Button } from "@/components/ui/button";
import {
  OTHER_TYPE,
  fetchItems,
  fetchItemTypes,
  itemSummary,
  syncItems,
  toDraft,
  validateItem,
  type Item,
  type ItemDraft,
  type ItemInput,
  type ItemType,
  type MetaValue,
} from "@/lib/inventory";
import {
  QuestionFooter,
  QuestionHeader,
  QuestionShell,
} from "@/widgets/question";
import type { WidgetComponentProps } from "@/widgets/registry";

export interface ItemsWidgetProps {
  prompt?: string;
  hint?: string;
  skip?: string;
  /** Items the script prefilled (unsaved). */
  initial: Array<{
    name: string;
    description?: string;
    type?: string;
    tags?: string[];
    meta?: Record<string, MetaValue>;
  }>;
  allowEmpty: boolean;
  /** The type ids to offer; absent = every declared type. */
  types?: string[];
  submit: string;
}

/** One row of the editing session: a draft plus a React key. */
interface Entry extends ItemDraft {
  key: string;
}

const iconButton =
  "grid size-7 place-items-center rounded-md text-[var(--color-muted-foreground)] hover:bg-[var(--color-pink-100)] hover:text-[var(--color-foreground)] disabled:opacity-50";

export function ItemsWidget({
  props,
  control,
}: WidgetComponentProps<ItemsWidgetProps>) {
  const [phase, setPhase] = useState<"loading" | "ready" | "error">("loading");
  const [loadError, setLoadError] = useState<string | null>(null);
  /** Every declared type (what validation measures against). */
  const [allTypes, setAllTypes] = useState<ItemType[]>([]);
  /** The types the picker offers. */
  const [offered, setOffered] = useState<ItemType[]>([]);
  const [entries, setEntries] = useState<Entry[]>([]);
  const [removedIds, setRemovedIds] = useState<number[]>([]);
  /** The entry being edited; `"new"` adds one; `null` shows the list. */
  const [editing, setEditing] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const nextKey = useRef(0);

  const report = (list: Entry[]) => {
    control.setState({ items: list, count: list.length });
  };

  useEffect(() => {
    let cancelled = false;
    Promise.all([fetchItems(), fetchItemTypes()])
      .then(([items, types]) => {
        if (cancelled) return;
        const pick = props.types
          ? types.filter((t) => props.types!.includes(t.id))
          : types;
        const stored: Entry[] = items.map((item) => {
          const draft = toDraft(item);
          return { ...draft, key: `i${draft.id}` };
        });
        const pending: Entry[] = (props.initial ?? []).map((raw, n) => ({
          key: `n${n}`,
          id: null,
          name: raw.name,
          description: raw.description ?? "",
          type: raw.type ?? OTHER_TYPE,
          tags: [...(raw.tags ?? [])],
          meta: { ...(raw.meta ?? {}) },
        }));
        const list = [...stored, ...pending];
        setAllTypes(types);
        // A `types` list naming nothing known falls back to every type.
        setOffered(pick.length > 0 ? pick : types);
        setEntries(list);
        report(list);
        setPhase("ready");
      })
      .catch((e) => {
        if (cancelled) return;
        setLoadError(e instanceof Error ? e.message : String(e));
        setPhase("error");
      });
    return () => {
      cancelled = true;
    };
    // Loads once: the session is a snapshot the user edits, not a live view.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** An entry's draft as it is saved: a type the framework no longer
   *  declares becomes `other`, which keeps everything it carries. */
  const draftOf = (entry: Entry): ItemDraft => {
    const { key: _key, ...draft } = entry;
    return allTypes.some((t) => t.id === draft.type)
      ? draft
      : { ...draft, type: OTHER_TYPE };
  };

  const put = (key: string, input: ItemInput) => {
    const at = entries.findIndex((e) => e.key === key);
    // A stored entry keeps its id (updated, not inserted); a new one
    // gets a fresh key.
    const id = at < 0 ? null : entries[at].id;
    const entry: Entry = {
      key: at < 0 ? `e${nextKey.current++}` : key,
      id,
      name: input.name,
      description: input.description ?? "",
      type: input.type,
      tags: [...(input.tags ?? [])],
      meta: { ...(input.meta ?? {}) },
    };
    const next =
      at < 0 ? [...entries, entry] : entries.map((e) => (e.key === key ? entry : e));
    setEntries(next);
    report(next);
    setEditing(null);
  };

  const remove = (entry: Entry) => {
    const id = entry.id;
    if (id !== null) setRemovedIds((prev) => [...prev, id]);
    const next = entries.filter((e) => e.key !== entry.key);
    setEntries(next);
    report(next);
    if (editing === entry.key) setEditing(null);
  };

  const save = async () => {
    if (!props.allowEmpty && entries.length === 0) {
      setError("Add at least one item before saving.");
      return;
    }
    // Every entry must fit its type — open the first one that does not.
    const drafts = entries.map(draftOf);
    for (const [i, entry] of entries.entries()) {
      const problems = validateItem(drafts[i], allTypes);
      if (problems.length > 0) {
        setEditing(entry.key);
        setError(`${entry.name.trim() || "Untitled"}: ${problems.join("; ")}`);
        return;
      }
    }
    setError(null);
    setSaving(true);
    try {
      const saved: Item[] = await syncItems(drafts, removedIds);
      control.setState({ items: saved, count: saved.length });
      control.complete(saved);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSaving(false);
    }
  };

  const editingEntry =
    editing !== null && editing !== "new"
      ? (entries.find((e) => e.key === editing) ?? null)
      : null;

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      {phase === "error" ? (
        <p className="text-xs text-[var(--color-danger)] break-words">
          Couldn’t load the inventory: {loadError}
        </p>
      ) : phase === "loading" ? (
        <div className="flex items-center gap-2 text-sm text-[var(--color-muted-foreground)]">
          <Loader2 className="size-4 animate-spin" /> Loading your items…
        </div>
      ) : editing === "new" ? (
        <ItemForm
          types={offered}
          initial={null}
          defaultType={offered[0]?.id}
          submitLabel="Add item"
          cancelLabel="Cancel"
          disabled={saving}
          onSubmit={(input) => put("new", input)}
          onCancel={() => setEditing(null)}
        />
      ) : editingEntry ? (
        <ItemForm
          key={editingEntry.key}
          types={offered}
          initial={editingEntry}
          submitLabel="Save"
          cancelLabel="Cancel"
          disabled={saving}
          onSubmit={(input) => put(editingEntry.key, input)}
          onCancel={() => setEditing(null)}
        />
      ) : (
        <>
          {entries.length === 0 ? (
            <p className="text-sm text-[var(--color-muted-foreground)]">
              Nothing listed yet.
            </p>
          ) : (
            <ul className="space-y-1.5">
              {entries.map((entry) => (
                <li
                  key={entry.key}
                  className="flex items-start gap-2 rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] p-2 pl-3"
                >
                  <div className="min-w-0 flex-1">
                    <div className="truncate text-sm font-medium">
                      {entry.name.trim() || <span className="italic">Untitled</span>}
                    </div>
                    <div className="truncate text-xs text-[var(--color-muted-foreground)]">
                      {itemSummary(entry, allTypes)}
                    </div>
                  </div>
                  <button
                    type="button"
                    aria-label={`Edit ${entry.name}`}
                    className={iconButton}
                    disabled={saving}
                    onClick={() => setEditing(entry.key)}
                  >
                    <Pencil className="size-4" />
                  </button>
                  <button
                    type="button"
                    aria-label={`Remove ${entry.name}`}
                    className={`${iconButton} hover:text-[var(--color-danger)]`}
                    disabled={saving}
                    onClick={() => remove(entry)}
                  >
                    <Trash2 className="size-4" />
                  </button>
                </li>
              ))}
            </ul>
          )}
          <div>
            <Button
              variant="outline"
              size="sm"
              disabled={saving}
              onClick={() => setEditing("new")}
            >
              <Plus /> Add item
            </Button>
            <span className="ml-3 text-xs text-[var(--color-muted-foreground)]">
              {entries.length} item{entries.length === 1 ? "" : "s"}
            </span>
          </div>
        </>
      )}
      {editing === null && (
        <>
          {error && (
            <p className="text-xs text-[var(--color-danger)] break-words">{error}</p>
          )}
          <QuestionFooter
            skip={props.skip}
            onSkip={() => control.complete(null)}
            submit={props.submit}
            submitDisabled={saving}
            onSubmit={() => void save()}
          />
        </>
      )}
    </QuestionShell>
  );
}
