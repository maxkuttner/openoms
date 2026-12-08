import { toast } from "sonner";
import { api, ApiError } from "../api/client";

/** Fetch a CSV through the API (with the session) and save it. A refusal shows as a message, nothing is saved. */
export async function downloadCsv(path: string, filename: string) {
  try {
    const url = URL.createObjectURL(await api.blob(path));
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    a.click();
    URL.revokeObjectURL(url);
  } catch (e) {
    toast.error(`Could not download the file. ${e instanceof ApiError ? `${e.status}: ${e.message}` : String(e)}`);
  }
}
