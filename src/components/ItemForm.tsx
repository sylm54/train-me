/**
 * The form behind every way an item gets added or edited — the Inventory
 * tab and the `items` widget — so both offer the same typed fields
 * (src-tauri/src/item_types.rs).
 *
 * Pick a type, name it, describe it, tick its tags and fill in its
 * metadata fields. `other` is the free-form catch-all: any tags and any
 * key/value metadata. Changing the type drops what the new type does not
 * know and fills its fields' defaults.
 *
 * The form validates with the same strict rules the backend applies
 * (`validateItem`) and shows what is wrong inline; a backend refusal is
 * shown the same way.
 */

import { useState } from "react";
import { Loader2, Plus, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import {
  OTHER_TYPE,
  typeOf,
  validateItem,
  type ItemInput,
  type ItemType,
  type MetaValue,
} from "@/lib/inventory";

const fieldClass =
  "w-full text-sm border border-[var(--color-border)] rounded-md px-3 py-2 bg-white focus:outline-none focus:ring-2 focus:ring-[var(--color-pink-300)] disabled:opacity-50";
const labelClass = "block text-xs font-medium mb-1";
const chipClass = (on: boolean) =>
  [
    "rounded-full border px-2.5 py-1 text-xs transition-colors disabled:opacity-50",
    on
      ? "border-[var(--color-pink-400)] bg-[var(--color-pink-50)] text-[var(--color-pink-700)]"
      : "border-[var(--color-border)] text-[var(--color-muted-foreground)] hover:bg-[var(--color-pink-50)]",
  ].join(" ");

interface ItemFormProps {
  /** The types on offer (resolved, inheritance applied). */
  types: ItemType[];
  /** The item being edited; a new one starts blank. */
  initial?: Partial<ItemInput> | null;
  /** The type a new item starts as (default: the first on offer). */
  defaultType?: string;
  submitLabel?: string;
  /** Shows a Cancel button with this label. */
  cancelLabel?: string;
  /** Disables the form while the owner is busy. */
  disabled?: boolean;
  /** Called with the validated item — reject to show the reason inline. */
  onSubmit: (input: ItemInput) => Promise<void> | void;
  onCancel?: () => void;
}

/** Metadata while editing: an unset value is `undefined` (sent as
 *  absent); on `other` a value is still the text the user typed, parsed
 *  on submit. */
type MetaState = Record<string, MetaValue | string | undefined>;

/** Read a value as the text its input shows (a bool is yes/no). */
function metaText(v: MetaValue | string | undefined): string {
  if (v === undefined || v === null) return "";
  if (typeof v === "boolean") return v ? "yes" : "no";
  return String(v);
}

/** Parse a free-form value as typed into a key/value row: a number, a
 *  yes/no, or a string. */
function parseMetaText(text: string): MetaValue {
  const t = text.trim();
  if (t !== "" && Number.isFinite(Number(t))) return Number(t);
  if (/^(yes|true)$/i.test(t)) return true;
  if (/^(no|false)$/i.test(t)) return false;
  return text;
}

/** A type's field defaults, under what `meta` already holds. */
function withDefaults(type: ItemType, meta: MetaState): MetaState {
  const out: MetaState = {};
  for (const field of type.metadata) {
    const v = meta[field.id];
    out[field.id] =
      v !== undefined && v !== null
        ? v
        : field.default !== undefined && field.default !== null
          ? field.default
          : undefined;
  }
  return out;
}

export function ItemForm({
  types,
  initial,
  defaultType,
  submitLabel = "Save",
  cancelLabel,
  disabled = false,
  onSubmit,
  onCancel,
}: ItemFormProps) {
  const startType =
    initial?.type ?? defaultType ?? types[0]?.id ?? OTHER_TYPE;
  const [typeId, setTypeId] = useState(startType);
  const [name, setName] = useState(initial?.name ?? "");
  const [description, setDescription] = useState(initial?.description ?? "");
  const [tags, setTags] = useState<string[]>([...(initial?.tags ?? [])]);
  const [meta, setMeta] = useState<MetaState>(() => {
    const start = typeOf({ type: startType }, types);
    return start.id === OTHER_TYPE
      ? { ...(initial?.meta ?? {}) }
      : withDefaults(start, { ...(initial?.meta ?? {}) });
  });
  const [tagDraft, setTagDraft] = useState("");
  const [freeKey, setFreeKey] = useState("");
  const [freeValue, setFreeValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  // A type the framework no longer declares reads as `other`.
  const type = typeOf({ type: typeId }, types);
  const free = type.id === OTHER_TYPE;

  const changeType = (nextId: string) => {
    const next = typeOf({ type: nextId }, types);
    const nextFree = next.id === OTHER_TYPE;
    setTypeId(next.id);
    // What the new type does not know is dropped — except on `other`,
    // which keeps everything; its fields without a value take their
    // defaults.
    setTags((prev) =>
      nextFree ? prev : prev.filter((t) => next.tags.includes(t)),
    );
    setMeta((prev) =>
      nextFree ? { ...prev } : withDefaults(next, prev),
    );
  };

  const toggleTag = (tag: string) =>
    setTags((prev) =>
      prev.includes(tag) ? prev.filter((t) => t !== tag) : [...prev, tag],
    );

  const addFreeTag = () => {
    const tag = tagDraft.trim();
    if (!tag || tags.includes(tag)) {
      setTagDraft("");
      return;
    }
    setTags((prev) => [...prev, tag]);
    setTagDraft("");
  };

  const addFreeMeta = () => {
    const key = freeKey.trim();
    if (!key) return;
    setMeta((prev) => ({ ...prev, [key]: freeValue }));
    setFreeKey("");
    setFreeValue("");
  };

  const submit = async () => {
    const filled: Record<string, MetaValue> = {};
    for (const [key, value] of Object.entries(meta)) {
      if (value === undefined || value === null) continue;
      // A free-form value is parsed now, while it is typed as text.
      filled[key] = free && typeof value === "string" ? parseMetaText(value) : value;
    }
    const input: ItemInput = {
      name,
      description,
      type: type.id,
      tags: tags.map((t) => t.trim()).filter(Boolean),
      meta: filled,
    };
    const problems = validateItem(input, types);
    if (problems.length > 0) {
      setError(problems.join("; "));
      return;
    }
    setError(null);
    setSubmitting(true);
    try {
      await onSubmit({
        ...input,
        name: input.name.trim(),
        description: input.description?.trim() ?? "",
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  const busy = submitting || disabled;

  return (
    <form
      className="space-y-3"
      onSubmit={(e) => {
        e.preventDefault();
        void submit();
      }}
    >
      <div className="grid gap-3 sm:grid-cols-2">
        <div>
          <label className={labelClass}>Type</label>
          <select
            value={type.id}
            onChange={(e) => changeType(e.target.value)}
            disabled={busy}
            className={fieldClass}
          >
            {types.map((t) => (
              <option key={t.id} value={t.id}>
                {t.name}
              </option>
            ))}
          </select>
          {type.description && (
            <p className="mt-1 text-xs text-[var(--color-muted-foreground)]">
              {type.description}
            </p>
          )}
        </div>
        <div>
          <label className={labelClass}>Name *</label>
          <Input
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="e.g. Silicone plug"
            disabled={busy}
          />
        </div>
      </div>

      <div>
        <label className={labelClass}>Description</label>
        <Textarea
          value={description}
          onChange={(e) => setDescription(e.target.value)}
          placeholder="What is it? What do you use it for?"
          rows={2}
          disabled={busy}
          className="min-h-0 resize-y text-sm"
        />
      </div>

      {free ? (
        <div>
          <label className={labelClass}>Tags</label>
          {tags.length > 0 && (
            <div className="mb-1.5 flex flex-wrap gap-1.5">
              {tags.map((tag) => (
                <span
                  key={tag}
                  className="inline-flex items-center gap-1 rounded-full border border-[var(--color-border)] bg-[var(--color-surface)] py-0.5 pl-2.5 pr-1 text-xs"
                >
                  {tag}
                  <button
                    type="button"
                    aria-label={`Remove tag ${tag}`}
                    disabled={busy}
                    onClick={() => toggleTag(tag)}
                    className="grid size-4 place-items-center rounded-full text-[var(--color-muted-foreground)] hover:bg-[var(--color-pink-100)] hover:text-[var(--color-danger)]"
                  >
                    <X className="size-3" />
                  </button>
                </span>
              ))}
            </div>
          )}
          <div className="flex gap-2">
            <Input
              value={tagDraft}
              onChange={(e) => setTagDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addFreeTag();
                }
              }}
              placeholder="Add a tag"
              disabled={busy}
            />
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={busy || !tagDraft.trim()}
              onClick={addFreeTag}
            >
              <Plus /> Add
            </Button>
          </div>
        </div>
      ) : (
        type.tags.length > 0 && (
          <div>
            <label className={labelClass}>Tags</label>
            <div className="flex flex-wrap gap-1.5">
              {type.tags.map((tag) => (
                <button
                  key={tag}
                  type="button"
                  aria-pressed={tags.includes(tag)}
                  disabled={busy}
                  onClick={() => toggleTag(tag)}
                  className={chipClass(tags.includes(tag))}
                >
                  {tag}
                </button>
              ))}
            </div>
          </div>
        )
      )}

      {!free && type.metadata.length > 0 && (
        <div className="grid gap-3 sm:grid-cols-2">
          {type.metadata.map((field) => (
            <div key={field.id}>
              <label className={labelClass} htmlFor={`meta-${field.id}`}>
                {field.label}
                {field.required && (
                  <span className="text-[var(--color-danger)]"> *</span>
                )}
              </label>
              {field.type === "bool" ? (
                <label className="flex h-9 items-center gap-2 text-sm">
                  <input
                    id={`meta-${field.id}`}
                    type="checkbox"
                    checked={meta[field.id] === true}
                    disabled={busy}
                    onChange={(e) =>
                      setMeta((prev) => ({ ...prev, [field.id]: e.target.checked }))
                    }
                    className="size-4 accent-[var(--color-pink-400)]"
                  />
                  <span className="text-xs text-[var(--color-muted-foreground)]">
                    {meta[field.id] === true ? "yes" : "no"}
                  </span>
                </label>
              ) : (
                <div className="relative">
                  <Input
                    id={`meta-${field.id}`}
                    type={field.type === "number" ? "number" : "text"}
                    step={field.type === "number" ? "any" : undefined}
                    min={field.type === "number" ? field.min : undefined}
                    max={field.type === "number" ? field.max : undefined}
                    value={metaText(meta[field.id])}
                    placeholder={
                      field.type === "number"
                        ? rangeHint(field)
                        : undefined
                    }
                    disabled={busy}
                    onChange={(e) =>
                      setMeta((prev) => ({
                        ...prev,
                        [field.id]:
                          field.type === "number"
                            ? e.target.value === ""
                              ? undefined
                              : Number(e.target.value)
                            : e.target.value,
                      }))
                    }
                    className={field.unit ? "pr-12" : undefined}
                  />
                  {field.unit && (
                    <span className="pointer-events-none absolute inset-y-0 right-3 flex items-center text-xs text-[var(--color-muted-foreground)]">
                      {field.unit}
                    </span>
                  )}
                </div>
              )}
            </div>
          ))}
        </div>
      )}

      {free && (
        <div>
          <label className={labelClass}>Details</label>
          {Object.entries(meta).length > 0 && (
            <div className="mb-1.5 space-y-1.5">
              {Object.entries(meta).map(([key, value]) => (
                <div key={key} className="flex items-center gap-2">
                  <Input
                    value={key}
                    readOnly
                    aria-label={`Detail name ${key}`}
                    className="max-w-32 flex-1 text-xs"
                  />
                  <Input
                    value={metaText(value)}
                    aria-label={`Detail value for ${key}`}
                    disabled={busy}
                    onChange={(e) =>
                      setMeta((prev) => ({ ...prev, [key]: e.target.value }))
                    }
                    className="flex-1 text-xs"
                  />
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-sm"
                    aria-label={`Remove detail ${key}`}
                    disabled={busy}
                    onClick={() =>
                      setMeta((prev) => {
                        const next = { ...prev };
                        delete next[key];
                        return next;
                      })
                    }
                  >
                    <X />
                  </Button>
                </div>
              ))}
            </div>
          )}
          <div className="flex gap-2">
            <Input
              value={freeKey}
              onChange={(e) => setFreeKey(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addFreeMeta();
                }
              }}
              placeholder="Detail (e.g. quantity)"
              disabled={busy}
            />
            <Input
              value={freeValue}
              onChange={(e) => setFreeValue(e.target.value)}
              placeholder="Value"
              disabled={busy}
            />
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={busy || !freeKey.trim()}
              onClick={addFreeMeta}
            >
              <Plus /> Add
            </Button>
          </div>
        </div>
      )}

      {error && (
        <p className="text-xs text-[var(--color-danger)] break-words">{error}</p>
      )}

      <div className="flex justify-end gap-2">
        {cancelLabel && (
          <Button type="button" variant="outline" onClick={onCancel} disabled={busy}>
            {cancelLabel}
          </Button>
        )}
        <Button type="submit" disabled={busy}>
          {submitting && <Loader2 className="animate-spin" />}
          {submitLabel}
        </Button>
      </div>
    </form>
  );
}

function rangeHint(field: ItemType["metadata"][number]): string {
  const { min, max, default: def } = field;
  const range =
    min != null && max != null
      ? `${min}–${max}`
      : min != null
        ? `≥ ${min}`
        : max != null
          ? `≤ ${max}`
          : null;
  if (def != null) return range ? `${def} (${range})` : String(def);
  return range ?? "";
}
