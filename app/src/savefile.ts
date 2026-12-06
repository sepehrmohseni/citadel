import { api } from "./api";
import { bytes } from "./dom";
import { fail, toast } from "./ui";

const ANDROID = /Android/i.test(navigator.userAgent);

export const FORMATS = {
  csv: "CSV",
  tsv: "Tab-separated values",
  json: "JSON",
  md: "Markdown",
  sql: "SQL",
  html: "HTML report",
  txt: "Text",
} as const;

export type Format = keyof typeof FORMATS;

/** Saves text the user exported: a save dialog on the desktop, Downloads on Android. */
export async function saveText(title: string, base: string, ext: Format, body: string): Promise<void> {
  const name = `${base}.${ext}`;
  try {
    if (ANDROID) {
      const where = await api.saveDownload(name, body);
      toast(`Saved to ${where}`, "ok", 6000);
      return;
    }
    const target = await api.pickSave(title, name, [{ name: FORMATS[ext], extensions: [ext] }]);
    if (!target) return;
    const n = await api.exportSave(target.token, body);
    toast(`Saved ${bytes(n)} to ${target.name}`, "ok", 4000);
  } catch (e) {
    fail(e, "Could not save");
  }
}
