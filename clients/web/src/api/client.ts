// Thin typed fetch wrapper over the OMS admin API.
// In dev, requests go to "/api/*" which Vite proxies to the OMS (see vite.config.ts).
//
// Authentication is the session cookie, nothing else.

import { APP_HOME } from "../login/api";
import { accessFromMe, type AccessState, type SessionInfo } from "../access";
import { isApprovalPending, isPasswordChangeRequired, loginHref } from "../login";

// Dev runs behind Vite's proxy, which strips this prefix (see vite.config.ts).
// A production bundle is served by the OMS itself at /cockpit/, so it is
// same-origin and calls the API with no prefix at all.
export const API_BASE = import.meta.env.DEV ? "/api" : "";

export class ApiError extends Error {
  constructor(public status: number, message: string) {
    super(message);
  }
}

// Opens the authenticator prompt for a 403 mfa_required; resolves true once
// the session has passed it. Installed by the app shell.
type MfaPrompt = () => Promise<boolean>;
let mfaPrompt: MfaPrompt | null = null;

export function onMfaRequired(prompt: MfaPrompt): () => void {
  mfaPrompt = prompt;
  return () => {
    if (mfaPrompt === prompt) mfaPrompt = null;
  };
}

/** Send the browser to the sign-in page, coming back here afterwards. */
let navigatingToLogin = false;

export function goToLogin(): void {
  // Several requests can see the same 401; navigate once.
  if (navigatingToLogin) return;
  navigatingToLogin = true;
  window.location.href = loginHref(APP_HOME, window.location.pathname + window.location.search);
}

function send(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<Response> {
  return fetch(`${API_BASE}${path}`, {
    method,
    signal,
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

/** Is this a 403 asking for a fresh authenticator code? */
async function isMfaRequired(res: Response): Promise<boolean> {
  if (res.status !== 403) return false;
  const text = await res.clone().text().catch(() => "");
  try {
    return JSON.parse(text)?.error === "mfa_required";
  } catch {
    return false;
  }
}

async function request<T>(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
  let res = await send(method, path, body, signal);

  if (mfaPrompt && (await isMfaRequired(res)) && (await mfaPrompt())) {
    res = await send(method, path, body, signal);
  }

  if (!res.ok) {
    if (res.status === 401) {
      goToLogin();
      // Never resolves: the page is navigating away.
      return new Promise<T>(() => {});
    }
    const text = await res.text().catch(() => "");
    throw new ApiError(res.status, text || `${method} ${path} failed (${res.status})`);
  }
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  return text ? (JSON.parse(text) as T) : (undefined as T);
}

/** GET a file as a blob. A non-2xx answer throws an ApiError, like the JSON calls. */
async function fetchBlob(path: string): Promise<Blob> {
  let res = await send("GET", path);
  if (mfaPrompt && (await isMfaRequired(res)) && (await mfaPrompt())) res = await send("GET", path);
  if (res.status === 401) {
    goToLogin();
    return new Promise<Blob>(() => {});
  }
  if (!res.ok) throw new ApiError(res.status, (await res.text().catch(() => "")) || `GET ${path} failed (${res.status})`);
  return res.blob();
}

/**
 * Who may open the console: "admin", "pending" (account waiting for
 * approval), "change_password" (on a host-CLI password), "forbidden" (signed in, but no admin capability),
 * "signed_out", or "unavailable" (server error). Does not redirect.
 */
export async function consoleAccess(): Promise<"admin" | "pending" | "change_password" | "forbidden" | "signed_out" | "unavailable"> {
  const res = await send("GET", "/admin/users");
  if (res.ok) return "admin";
  if (res.status === 403) {
    const text = await res.text().catch(() => "");
    if (isApprovalPending(res.status, text)) return "pending";
    return isPasswordChangeRequired(res.status, text) ? "change_password" : "forbidden";
  }
  return res.status === 401 ? "signed_out" : "unavailable";
}

export const api = {
  get: <T>(path: string, signal?: AbortSignal) => request<T>("GET", path, undefined, signal),
  post: <T>(path: string, body: unknown) => request<T>("POST", path, body),
  put: <T>(path: string, body: unknown) => request<T>("PUT", path, body),
  patch: <T>(path: string, body: unknown) => request<T>("PATCH", path, body),
  del: (path: string) => request<void>("DELETE", path),
  blob: fetchBlob,
};

/** Where this browser session stands, and who it is. Does not redirect. */
export async function sessionAccess(): Promise<{ state: AccessState; me: SessionInfo | null }> {
  try {
    const res = await send("GET", "/auth/me");
    const text = await res.text().catch(() => "");
    let me: SessionInfo | null = null;
    if (res.ok) {
      try {
        me = text ? (JSON.parse(text) as SessionInfo) : null;
      } catch {
        me = null;
      }
    }
    return { state: accessFromMe(res.status, me, text), me };
  } catch {
    return { state: "unavailable", me: null };
  }
}
