// Currency form rules, mirroring the server (src/currencies_api.rs), so the
// dialog can say what's wrong before saving.

export type Currency = {
  code: string;
  name: string;
  numeric_code: string | null;
  minor_units: number | null;
  is_active: boolean;
};

export type CurrencyDraft = { code: string; name: string; numeric: string; decimals: string };

export function emptyDraft(code = ""): CurrencyDraft {
  return { code: code.toUpperCase(), name: "", numeric: "", decimals: "" };
}

export function draftOf(c: Currency): CurrencyDraft {
  return {
    code: c.code,
    name: c.name,
    numeric: c.numeric_code ?? "",
    decimals: c.minor_units === null ? "" : String(c.minor_units),
  };
}

/** The first problem with a draft, or null when it can be saved. */
export function draftError(d: CurrencyDraft): string | null {
  const code = d.code.trim().toUpperCase();
  if (!/^[A-Z0-9]{1,12}$/.test(code)) return "Code: 1 to 12 letters or digits";
  if (!d.name.trim()) return "Name is required";
  if (d.numeric.trim() && !/^\d{3}$/.test(d.numeric.trim())) return "Numeric code: 3 digits, or leave empty";
  if (d.decimals.trim()) {
    const n = Number(d.decimals);
    if (!Number.isInteger(n) || n < 0 || n > 18) return "Decimals: a whole number from 0 to 18";
  }
  return null;
}

/** The request body for a draft (assumes draftError is null). */
export function draftBody(d: CurrencyDraft) {
  return {
    code: d.code.trim().toUpperCase(),
    name: d.name.trim(),
    numeric_code: d.numeric.trim() || null,
    minor_units: d.decimals.trim() ? Number(d.decimals) : null,
  };
}

/** Currency codes a universe-load report skipped as unknown (`unknown currency X`),
 *  so the task list can offer to add them. Junk codes the form would refuse are left out. */
export function unknownCurrencies(skippedReasons: unknown): string[] {
  if (!Array.isArray(skippedReasons)) return [];
  const out: string[] = [];
  for (const r of skippedReasons) {
    const m = typeof r === "string" ? /^unknown currency (.+)$/.exec(r.trim()) : null;
    const code = m?.[1].trim().toUpperCase();
    if (code && /^[A-Z0-9]{1,12}$/.test(code) && /[A-Z]/.test(code) && !out.includes(code)) out.push(code);
  }
  return out;
}
