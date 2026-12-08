// Pure logic of the drop copy admin page.
import type { CreateDropCopy, DropCopyRow, UpdateDropCopy } from "./api/types.ts";

export const DROP_COPY_PATH = "/admin/drop-copy";
export const dropCopyPath = (code: string): string => `${DROP_COPY_PATH}/${encodeURIComponent(code)}`;

export type DropCopyForm = {
  code: string;
  senderCompId: string;
  targetCompId: string;
  addresses: string;
  enabled: boolean;
  /** Empty means every portfolio. */
  portfolioIds: string[];
};

export const EMPTY_FORM: DropCopyForm = { code: "", senderCompId: "", targetCompId: "", addresses: "", enabled: true, portfolioIds: [] };

/** Addresses typed one per line or comma separated; blanks and repeats are dropped. */
export function parseAddresses(text: string): string[] {
  return [...new Set(text.split(/[\s,]+/).filter((a) => a !== ""))];
}

export function formProblem(f: DropCopyForm, creating: boolean): string | null {
  if (creating && f.code.trim() === "") return "Enter a code.";
  if (creating && f.senderCompId.trim() === "") return "Enter the sender CompID.";
  if (creating && f.targetCompId.trim() === "") return "Enter the target CompID.";
  return null;
}

export function createBody(f: DropCopyForm): CreateDropCopy {
  return {
    code: f.code.trim(),
    sender_comp_id: f.senderCompId.trim(),
    target_comp_id: f.targetCompId.trim(),
    allowed_addresses: parseAddresses(f.addresses),
    ...(f.portfolioIds.length > 0 ? { portfolio_ids: f.portfolioIds } : {}),
  };
}

export function updateBody(f: DropCopyForm): UpdateDropCopy {
  return {
    allowed_addresses: parseAddresses(f.addresses),
    enabled: f.enabled,
    portfolio_ids: f.portfolioIds.length > 0 ? f.portfolioIds : null,
  };
}

export const formFrom = (r: DropCopyRow): DropCopyForm => ({
  code: r.code,
  senderCompId: r.sender_comp_id,
  targetCompId: r.target_comp_id,
  addresses: r.allowed_addresses.join("\n"),
  enabled: r.enabled,
  portfolioIds: r.portfolio_ids ?? [],
});

export function portfoliosText(r: DropCopyRow, nameOf: (id: string) => string): string {
  return r.portfolio_ids ? r.portfolio_ids.map(nameOf).join(", ") : "All portfolios";
}

export const connectedText = (r: DropCopyRow): string => (!r.enabled ? "Disabled" : r.connected ? "Connected" : "Not connected");

export const queueText = (r: DropCopyRow): string => String(r.queued);
