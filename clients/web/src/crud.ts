// Form values for CrudResource's create/edit modal, kept apart from the
// component so they can be tested without React.

type FieldLike = { name: string; type?: string; default?: string };

// Editing starts from the row; a new row from each field's default, else empty.
export function initialFormValues(fields: FieldLike[], row: Record<string, any> | null): Record<string, any> {
  const out: Record<string, any> = {};
  for (const f of fields) {
    const empty = f.type === "checkbox" ? false : "";
    out[f.name] = (row ? row[f.name] : f.default) ?? empty;
  }
  return out;
}

/** Fields to PUT: only those that changed; an emptied number is null (clears it), an emptied select is left out. */
export function changedOnly(
  vals: Record<string, any>,
  fields: { name: string; type?: string; inEdit?: boolean }[],
  row: Record<string, any>,
): Record<string, any> {
  const out: Record<string, any> = {};
  for (const f of fields) {
    if (f.inEdit === false) continue;
    const now = vals[f.name] === "" || vals[f.name] === undefined ? null : vals[f.name];
    const before = row[f.name] ?? null;
    if (now === before) continue;
    if (now === null && f.type !== "number") continue;
    out[f.name] = now;
  }
  return out;
}
