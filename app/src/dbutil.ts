// Pure helpers for the database client: SQL text, exports and column statistics. No DOM here, so
// all of it is unit-tested.

import type { DbColumn, DbColumnInfo, DbEngine, DbResultSet } from "./api";

// Words that must be quoted to be used as names. A short list of the reserved words that tables
// and columns most often collide with; anything unusual is quoted anyway.
const RESERVED = new Set(
  (
    "all analyse analyze and any array as asc asymmetric both case cast check collate column constraint create current_date current_role current_time current_timestamp current_user " +
    "default deferrable desc distinct do else end except false fetch for foreign from grant group having in initially intersect into lateral leading limit localtime localtimestamp " +
    "not null offset on only or order placing primary references returning select session_user some symmetric table then to trailing true union unique user using variadic when where window with " +
    "key keys index range rank row rows status interval read write match change condition delete insert update replace usage values database schema"
  ).split(" "),
);

/** A name as SQL: bare when that is unambiguous, quoted otherwise. */
export function ident(engine: DbEngine, name: string): string {
  const bare = engine === "postgres" ? /^[a-z_][a-z0-9_]*$/ : /^[A-Za-z_][A-Za-z0-9_]*$/;
  if (bare.test(name) && !RESERVED.has(name.toLowerCase())) return name;
  return engine === "postgres" ? `"${name.replace(/"/g, '""')}"` : `\`${name.replace(/`/g, "``")}\``;
}

export function qualified(engine: DbEngine, schema: string | null, table: string): string {
  return schema ? `${ident(engine, schema)}.${ident(engine, table)}` : ident(engine, table);
}

const NUMBER = /^-?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?$/;

/** A value as an SQL literal. Numbers stay bare only when the column is numeric. */
export function literal(engine: DbEngine, value: string | null, numeric: boolean): string {
  if (value === null) return "NULL";
  if (numeric && NUMBER.test(value)) return value;
  let v = value.replace(/'/g, "''");
  // MySQL treats a backslash in a string as an escape unless NO_BACKSLASH_ESCAPES is set.
  if (engine === "mysql") v = v.replace(/\\/g, "\\\\");
  return `'${v}'`;
}

export function selectSql(engine: DbEngine, schema: string | null, table: string, limit: number): string {
  return `SELECT *\nFROM ${qualified(engine, schema, table)}\nLIMIT ${limit};`;
}

export function countSql(engine: DbEngine, schema: string | null, table: string): string {
  return `SELECT COUNT(*) AS rows\nFROM ${qualified(engine, schema, table)};`;
}

export function selectColumnsSql(engine: DbEngine, schema: string | null, table: string, cols: DbColumnInfo[], limit: number): string {
  const list = cols.length ? cols.map((c) => `  ${ident(engine, c.name)}`).join(",\n") : "  *";
  return `SELECT\n${list}\nFROM ${qualified(engine, schema, table)}\nLIMIT ${limit};`;
}

export function insertTemplate(engine: DbEngine, schema: string | null, table: string, cols: DbColumnInfo[]): string {
  const names = cols.map((c) => ident(engine, c.name));
  const values = cols.map((c) => (c.default !== null ? "DEFAULT" : c.nullable ? "NULL" : `/* ${c.data_type} */`));
  return `INSERT INTO ${qualified(engine, schema, table)}\n  (${names.join(", ")})\nVALUES\n  (${values.join(", ")});`;
}

/** A CREATE TABLE statement rebuilt from the catalog: columns, defaults and the primary key. */
export function ddlFromColumns(engine: DbEngine, schema: string | null, table: string, cols: DbColumnInfo[]): string {
  const lines = cols.map((c) => {
    let line = `  ${ident(engine, c.name)} ${c.data_type}`;
    if (!c.nullable) line += " NOT NULL";
    if (c.default !== null) line += ` DEFAULT ${c.default}`;
    return line;
  });
  const pk = cols.filter((c) => c.primary_key).map((c) => ident(engine, c.name));
  if (pk.length) lines.push(`  PRIMARY KEY (${pk.join(", ")})`);
  return `-- Rebuilt from the catalog: indexes, constraints other than the primary key, and storage options are not shown.\nCREATE TABLE ${qualified(engine, schema, table)} (\n${lines.join(",\n")}\n);`;
}

/** Column names made unique, for formats keyed by name. */
export function uniqueNames(cols: DbColumn[]): string[] {
  const seen = new Map<string, number>();
  return cols.map((c) => {
    const base = c.name || "column";
    const n = (seen.get(base) ?? 0) + 1;
    seen.set(base, n);
    return n === 1 ? base : `${base}_${n}`;
  });
}

function csvField(v: string | null, sep: string): string {
  if (v === null) return "";
  return v.includes(sep) || /["\r\n]/.test(v) || v !== v.trim() ? `"${v.replace(/"/g, '""')}"` : v;
}

export function toCsv(set: DbResultSet, rows: (string | null)[][] = set.rows, sep = ","): string {
  const head = set.columns.map((c) => csvField(c.name, sep)).join(sep);
  const body = rows.map((r) => r.map((v) => csvField(v, sep)).join(sep));
  return `${[head, ...body].join("\r\n")}\r\n`;
}

export function toTsv(set: DbResultSet, rows: (string | null)[][] = set.rows, header = true): string {
  const clean = (v: string | null) => (v === null ? "" : v.replace(/\t/g, " ").replace(/\r?\n/g, " "));
  const lines = rows.map((r) => r.map(clean).join("\t"));
  if (header) lines.unshift(set.columns.map((c) => clean(c.name)).join("\t"));
  return lines.join("\n");
}

/** A number as JSON when it survives the trip exactly; otherwise the original text. */
function jsonValue(v: string | null, numeric: boolean): unknown {
  if (v === null) return null;
  if (numeric && NUMBER.test(v)) {
    const n = Number(v);
    if (Number.isFinite(n) && (Number.isInteger(n) ? Number.isSafeInteger(n) : String(n) === v)) return n;
  }
  return v;
}

export function toJson(set: DbResultSet, rows: (string | null)[][] = set.rows): string {
  const names = uniqueNames(set.columns);
  const out = rows.map((r) => Object.fromEntries(names.map((n, i) => [n, jsonValue(r[i] ?? null, set.columns[i]?.numeric ?? false)])));
  return `${JSON.stringify(out, null, 2)}\n`;
}

function mdCell(v: string | null): string {
  if (v === null) return "*NULL*";
  return v.replace(/\\/g, "\\\\").replace(/\|/g, "\\|").replace(/\r?\n/g, "<br>") || " ";
}

export function toMarkdown(set: DbResultSet, rows: (string | null)[][] = set.rows): string {
  const head = `| ${set.columns.map((c) => mdCell(c.name)).join(" | ")} |`;
  const rule = `| ${set.columns.map((c) => (c.numeric ? "---:" : "---")).join(" | ")} |`;
  return `${[head, rule, ...rows.map((r) => `| ${r.map(mdCell).join(" | ")} |`)].join("\n")}\n`;
}

export function toInserts(engine: DbEngine, table: string, set: DbResultSet, rows: (string | null)[][] = set.rows, batch = 100): string {
  if (!rows.length) return "";
  const cols = set.columns.map((c) => ident(engine, c.name)).join(", ");
  const out: string[] = [];
  for (let i = 0; i < rows.length; i += batch) {
    const values = rows
      .slice(i, i + batch)
      .map((r) => `  (${r.map((v, j) => literal(engine, v, set.columns[j]?.numeric ?? false)).join(", ")})`)
      .join(",\n");
    out.push(`INSERT INTO ${table} (${cols}) VALUES\n${values};`);
  }
  return `${out.join("\n\n")}\n`;
}

export function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;").replace(/'/g, "&#39;");
}

export interface ReportPart {
  title: string;
  set: DbResultSet;
  rows?: (string | null)[][];
  note?: string;
}

/** A self-contained HTML report: no scripts, no outside resources, every value escaped. */
export function toHtml(title: string, subtitle: string, parts: ReportPart[]): string {
  const sections = parts
    .map((p) => {
      const rows = p.rows ?? p.set.rows;
      const head = p.set.columns.map((c) => `<th${c.numeric ? ' class="n"' : ""}>${escapeHtml(c.name)}</th>`).join("");
      const body = rows
        .map(
          (r) =>
            `<tr>${r
              .map((v, i) => (v === null ? '<td class="null">NULL</td>' : `<td${p.set.columns[i]?.numeric ? ' class="n"' : ""}>${escapeHtml(v)}</td>`))
              .join("")}</tr>`,
        )
        .join("\n");
      return `<section><h2>${escapeHtml(p.title)}</h2>${p.note ? `<p class="note">${escapeHtml(p.note)}</p>` : ""}<p class="note">${rows.length.toLocaleString("en-US")} row${rows.length === 1 ? "" : "s"}</p><div class="wrap"><table><thead><tr>${head}</tr></thead><tbody>\n${body}\n</tbody></table></div></section>`;
    })
    .join("\n");
  return `<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<title>${escapeHtml(title)}</title>
<style>
body{font:14px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;margin:32px;color:#1d1d1f;background:#fff}
h1{font-size:22px;margin:0 0 4px}h2{font-size:16px;margin:28px 0 6px}.sub,.note{color:#6e6e73;margin:0 0 8px}
.wrap{overflow:auto;border:1px solid #d2d2d7;border-radius:6px}table{border-collapse:collapse;width:100%;font:12.5px/1.4 ui-monospace,Menlo,Consolas,monospace}
th,td{padding:6px 10px;border-bottom:1px solid #e5e5ea;text-align:left;vertical-align:top;white-space:pre-wrap;word-break:break-word}
th{background:#f5f5f7;position:sticky;top:0}td.n,th.n{text-align:right}td.null{color:#aeaeb2;font-style:italic}tr:nth-child(even) td{background:#fafafa}
@media (prefers-color-scheme: dark){body{background:#111;color:#eee}.wrap{border-color:#333}th{background:#1c1c1e}td,th{border-color:#2c2c2e}tr:nth-child(even) td{background:#161616}.sub,.note{color:#98989d}}
</style></head><body>
<h1>${escapeHtml(title)}</h1><p class="sub">${escapeHtml(subtitle)}</p>
${sections}
</body></html>
`;
}

export interface ColumnStats {
  name: string;
  type: string;
  numeric: boolean;
  count: number;
  nulls: number;
  distinct: number;
  /** True when there were more distinct values than were counted. */
  distinctCapped: boolean;
  min: string | null;
  max: string | null;
  sum: number | null;
  avg: number | null;
  top: { value: string; n: number }[];
}

const DISTINCT_CAP = 100_000;

export function columnStats(set: DbResultSet, rows: (string | null)[][] = set.rows): ColumnStats[] {
  return set.columns.map((c, i) => {
    const counts = new Map<string, number>();
    let nulls = 0;
    let capped = false;
    let min: string | null = null;
    let max: string | null = null;
    let lo = Infinity;
    let hi = -Infinity;
    let sum = 0;
    let nums = 0;
    for (const r of rows) {
      const v = r[i] ?? null;
      if (v === null) {
        nulls++;
        continue;
      }
      if (counts.has(v)) counts.set(v, (counts.get(v) ?? 0) + 1);
      else if (counts.size < DISTINCT_CAP) counts.set(v, 1);
      else capped = true;
      if (c.numeric && NUMBER.test(v)) {
        const n = Number(v);
        nums++;
        sum += n;
        if (n < lo) {
          lo = n;
          min = v;
        }
        if (n > hi) {
          hi = n;
          max = v;
        }
      } else if (!c.numeric) {
        if (min === null || v < min) min = v;
        if (max === null || v > max) max = v;
      }
    }
    const top = [...counts.entries()]
      .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
      .slice(0, 5)
      .map(([value, n]) => ({ value, n }));
    return {
      name: c.name,
      type: c.type_name,
      numeric: c.numeric,
      count: rows.length,
      nulls,
      distinct: counts.size,
      distinctCapped: capped,
      min,
      max,
      sum: c.numeric && nums ? sum : null,
      avg: c.numeric && nums ? sum / nums : null,
      top,
    };
  });
}

/** Compares cell values for sorting: numbers by value when the column is numeric, NULL last. */
export function compareCells(a: string | null, b: string | null, numeric: boolean): number {
  if (a === b) return 0;
  if (a === null) return 1;
  if (b === null) return -1;
  if (numeric) {
    const x = Number(a);
    const y = Number(b);
    if (Number.isFinite(x) && Number.isFinite(y) && x !== y) return x - y;
  }
  return a < b ? -1 : a > b ? 1 : 0;
}

export function plural(n: number, one: string, many = `${one}s`): string {
  return `${n.toLocaleString("en-US")} ${n === 1 ? one : many}`;
}

export function elapsed(ms: number): string {
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
  const m = Math.floor(ms / 60_000);
  return `${m} min ${Math.round((ms % 60_000) / 1000)} s`;
}

export function fileStamp(d = new Date()): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}`;
}

/** A name safe to suggest for a saved file. */
export function fileSafe(s: string): string {
  return s.replace(/[^\w.-]+/g, "_").replace(/^[._]+/, "").slice(0, 60) || "export";
}

/** Pretty-prints a cell that holds JSON, for the value viewer; anything else comes back as is. */
export function prettyValue(v: string): string {
  const t = v.trim();
  if ((t.startsWith("{") && t.endsWith("}")) || (t.startsWith("[") && t.endsWith("]"))) {
    try {
      return JSON.stringify(JSON.parse(t), null, 2);
    } catch {
      return v;
    }
  }
  return v;
}

// ---------------------------------------------------------------------------------------------
// Server health report (fleet)

/** Read-only probe for the fleet health report: prints `key=value` lines and changes nothing. */
export const HEALTH_PROBE = [
  "LC_ALL=C; export LC_ALL",
  "k() { printf '%s=%s\\n' \"$1\" \"$2\"; }",
  'k name "$(hostname 2>/dev/null || uname -n)"',
  'if [ -r /etc/os-release ]; then k os "$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-$NAME $VERSION}")"; else k os "$(uname -s) $(uname -r)"; fi',
  'k kernel "$(uname -r)"',
  'k arch "$(uname -m)"',
  'k cpus "$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null)"',
  "[ -r /proc/uptime ] && k uptime \"$(cut -d' ' -f1 /proc/uptime)\"",
  "if [ -r /proc/loadavg ]; then k load \"$(cut -d' ' -f1-3 /proc/loadavg)\"; else k load \"$(uptime | sed 's/.*load average[s]*: *//; s/,//g')\"; fi",
  "[ -r /proc/meminfo ] && k mem \"$(awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{print t, a}' /proc/meminfo)\"",
  "[ -r /proc/meminfo ] && k swap \"$(awk '/^SwapTotal:/{t=$2} /^SwapFree:/{f=$2} END{print t, f}' /proc/meminfo)\"",
  "k disk \"$(df -Pk / 2>/dev/null | awk 'NR==2{print $2, $3}')\"",
  "k fullest \"$(df -Pk 2>/dev/null | awk 'NR>1 && $1 ~ /^\\/dev\\// {u=$5; sub(/%/,\"\",u); if (u+0 > m+0) {m=u; f=$6}} END{if (f != \"\") print m, f}')\"",
  "command -v systemctl >/dev/null 2>&1 && k failed \"$(systemctl --failed --no-legend --plain 2>/dev/null | grep -c .)\"",
  '[ -f /var/run/reboot-required ] && k reboot yes',
  'k users "$(who 2>/dev/null | wc -l | tr -d " ")"',
  "true",
].join("\n");

/** The probe wrapped for whatever login shell the host runs (fish and csh included). */
export function healthCommand(): string {
  return `sh -c '${HEALTH_PROBE.replace(/'/g, "'\\''")}'`;
}

export interface Health {
  name: string;
  os: string;
  kernel: string;
  arch: string;
  cpus: number | null;
  uptimeSecs: number | null;
  load: [number, number, number] | null;
  memTotalKb: number | null;
  memUsedPct: number | null;
  swapUsedPct: number | null;
  diskTotalKb: number | null;
  diskUsedPct: number | null;
  fullest: { pct: number; mount: string } | null;
  failedUnits: number | null;
  reboot: boolean;
  users: number | null;
}

function num(s: string | undefined): number | null {
  if (s === undefined || s.trim() === "") return null;
  const n = Number(s.trim());
  return Number.isFinite(n) ? n : null;
}

function pct(used: number | null, total: number | null): number | null {
  return used !== null && total ? Math.round((used / total) * 1000) / 10 : null;
}

export function parseHealth(out: string): Health {
  const kv = new Map<string, string>();
  for (const line of out.split("\n")) {
    const i = line.indexOf("=");
    if (i > 0) kv.set(line.slice(0, i).trim(), line.slice(i + 1).trim());
  }
  const pair = (k: string): [number | null, number | null] => {
    const [a, b] = (kv.get(k) ?? "").split(/\s+/);
    return [num(a), num(b)];
  };
  const [memTotal, memAvail] = pair("mem");
  const [swapTotal, swapFree] = pair("swap");
  const [diskTotal, diskUsed] = pair("disk");
  const loads = (kv.get("load") ?? "").split(/\s+/).map((x) => num(x));
  const [fullPct, ...mount] = (kv.get("fullest") ?? "").split(" ");
  const fp = num(fullPct);
  const uptime = num(kv.get("uptime"));
  return {
    name: kv.get("name") ?? "",
    os: kv.get("os") ?? "",
    kernel: kv.get("kernel") ?? "",
    arch: kv.get("arch") ?? "",
    cpus: num(kv.get("cpus")),
    uptimeSecs: uptime === null ? null : Math.floor(uptime),
    load: loads.length >= 3 && loads.slice(0, 3).every((x) => x !== null) ? [loads[0] as number, loads[1] as number, loads[2] as number] : null,
    memTotalKb: memTotal,
    memUsedPct: memTotal !== null && memAvail !== null ? pct(memTotal - memAvail, memTotal) : null,
    swapUsedPct: swapTotal ? pct(swapTotal - (swapFree ?? 0), swapTotal) : null,
    diskTotalKb: diskTotal,
    diskUsedPct: pct(diskUsed, diskTotal),
    fullest: fp !== null && mount.length ? { pct: fp, mount: mount.join(" ") } : null,
    failedUnits: num(kv.get("failed")),
    reboot: kv.get("reboot") === "yes",
    users: num(kv.get("users")),
  };
}

export type Level = "ok" | "warn" | "bad";

/** What needs attention on a host, worst first. */
export function healthIssues(x: Health): { level: Level; text: string }[] {
  const out: { level: Level; text: string }[] = [];
  const over = (v: number | null, warn: number, bad: number, what: string) => {
    if (v === null) return;
    if (v >= bad) out.push({ level: "bad", text: `${what} ${v}%` });
    else if (v >= warn) out.push({ level: "warn", text: `${what} ${v}%` });
  };
  over(x.diskUsedPct, 85, 95, "disk /");
  if (x.fullest && x.fullest.mount !== "/") over(x.fullest.pct, 85, 95, `disk ${x.fullest.mount}`);
  over(x.memUsedPct, 85, 95, "memory");
  over(x.swapUsedPct, 50, 80, "swap");
  if (x.load && x.cpus) {
    const per = x.load[0] / x.cpus;
    if (per >= 2) out.push({ level: "bad", text: `load ${x.load[0]} on ${x.cpus} CPU${x.cpus === 1 ? "" : "s"}` });
    else if (per >= 1) out.push({ level: "warn", text: `load ${x.load[0]} on ${x.cpus} CPU${x.cpus === 1 ? "" : "s"}` });
  }
  if (x.failedUnits) out.push({ level: "bad", text: `${x.failedUnits} failed unit${x.failedUnits === 1 ? "" : "s"}` });
  if (x.reboot) out.push({ level: "warn", text: "reboot required" });
  return out.sort((a, b) => (a.level === b.level ? 0 : a.level === "bad" ? -1 : 1));
}

export function uptimeText(secs: number | null): string {
  if (secs === null) return "";
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  return d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : `${m}m`;
}
