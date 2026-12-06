import "./fleet.css";
import { Channel, api, type DbColumn, type DbResultSet, type FleetEvent, type Host, type Id } from "../api";
import { fileStamp, healthCommand, healthIssues, parseHealth, toCsv, toHtml, toJson, toMarkdown, uptimeText, type Health, type Level } from "../dbutil";
import { coalesce, fuzzy, h, icon, kbd } from "../dom";
import { bindings, pretty } from "../keymap";
import { saveText } from "../savefile";
import type { Page } from "../shell";
import { hosts, links, snippets } from "../store";
import { btn, confirmBox, contextMenu, copyText, fail, input, menuPoint, select, textarea, toast, toggle } from "../ui";

type State = "queued" | "running" | "ok" | "fail" | "error";

interface Result {
  host: Id;
  label: string;
  state: State;
  status: number | null;
  ms: number;
  out: string;
  /** Standard output alone: the health report parses this, so stderr cannot split its lines. */
  stdout: string;
  truncated: boolean;
  error: string | null;
}

const DANGER =
  /\brm\s+(?:-[a-zA-Z]*[rf]|--recursive|--force)|\bmkfs\b|\bdd\s+if=|\bshutdown\b|\breboot\b|\bpoweroff\b|\bhalt\b|\binit\s+[06]\b|:\(\)\s*\{|\bch(?:mod|own)\s+(?:-[a-zA-Z]*R|--recursive)|>\s*\/dev\/[shv]d|>\s*\/etc\/|\bwipefs\b|\bdrop\s+(?:database|table|schema)\b|\btruncate\b|\bfind\b[^|;&]*\s-delete\b|\bsystemctl\s+(?:stop|disable|mask|isolate)\b|\biptables\s+-[FX]\b|\bnft\s+flush\b|\bkill(?:all)?\s+-(?:9|KILL)\b|\bpkill\b|\buserdel\b|\bdocker\s+(?:rm|rmi|system\s+prune|volume\s+(?:rm|prune))\b|\bkubectl\s+delete\b|\bterraform\s+destroy\b/i;
const MAX_OUT = 256 * 1024;
const CONFIRM_OVER = 10;

let preselected: Id[] | null = null;
let selection = new Set<Id>();
let lastCommand = "";
const results = new Map<Id, Result>();
let runId: number | null = null;
let runGen = 0;
let ended = true;
let stopping = false;
let started = 0;
let finished = 0;
let repaint: ((done: boolean) => void) | null = null;
/** What the current results are: a command's output, or a health report. */
let mode: "command" | "health" = "command";
let reportAt = 0;
let focusHealth = false;
const healthOpen = new Set<Id>();

/** Opens the fleet page with the health report button focused (the palette's action). */
export function requestHealthReport(): void {
  focusHealth = true;
}

function onEvent(ev: FleetEvent): void {
  if (ev.kind === "finished") {
    if (ended) return;
    ended = true;
    stopping = false;
    finished = Date.now() - started;
    runId = null;
    if (mode === "health") {
      const rows = healthRows();
      const need = rows.filter((x) => x.level !== "ok").length;
      toast(need ? `Health report: ${need} of ${rows.length} host${rows.length === 1 ? "" : "s"} need attention` : `Health report: ${rows.length === 1 ? "the host looks" : `all ${rows.length} hosts look`} healthy`, need ? "warn" : "ok", 3500);
    } else {
      const bad = [...results.values()].filter((r) => r.state !== "ok").length;
      toast(bad ? `Fleet run finished: ${bad} host${bad === 1 ? "" : "s"} need attention` : "Fleet run finished cleanly", bad ? "warn" : "ok", 3500);
    }
    repaint?.(true);
    return;
  }
  const r = results.get(ev.host);
  if (!r) return;
  if (ev.kind === "started") r.state = "running";
  else if (ev.kind === "output") {
    if (r.out.length < MAX_OUT) r.out += ev.text;
    if (!ev.stderr && r.stdout.length < MAX_OUT) r.stdout += ev.text;
  } else if (ev.kind === "truncated") r.truncated = true;
  else if (ev.kind === "done") {
    r.status = ev.status;
    r.ms = ev.ms;
    r.state = ev.status === 0 ? "ok" : "fail";
  } else if (ev.kind === "failed") {
    r.error = ev.error;
    r.ms = ev.ms;
    r.state = "error";
  }
  repaint?.(false);
}

export function preselectFleet(ids: Id[]): void {
  preselected = [...ids];
}

function glyph(s: State): string {
  return s === "ok" ? "✓" : s === "fail" ? "✗" : s === "error" ? "!" : s === "running" ? "⧗" : "·";
}

type HealthLevel = Level | "pending" | "down";

interface HealthRow {
  r: Result;
  x: Health | null;
  issues: { level: Level; text: string }[];
  level: HealthLevel;
}

const HEALTH_RANK: Record<HealthLevel, number> = { down: 0, bad: 1, warn: 2, pending: 3, ok: 4 };
const HEALTH_WORD: Record<HealthLevel, string> = { down: "unreachable", bad: "critical", warn: "warning", pending: "checking", ok: "healthy" };

/** The health report's rows, worst first. */
function healthRows(): HealthRow[] {
  return [...results.values()]
    .map((r): HealthRow => {
      if (r.state === "queued" || r.state === "running") return { r, x: null, issues: [], level: "pending" };
      const x = r.state === "error" ? null : parseHealth(r.stdout);
      // uname always answers, so a report without a kernel is no report at all.
      if (!x?.kernel) {
        const said = r.out.trim().split("\n")[0]?.slice(0, 160);
        const why = r.error ?? (said || (r.status === null ? "the command ended without an exit status" : `the probe exited with status ${r.status}`));
        return { r, x: null, issues: [{ level: "bad", text: why }], level: "down" };
      }
      const issues = healthIssues(x);
      return { r, x, issues, level: issues.some((i) => i.level === "bad") ? "bad" : issues.length ? "warn" : "ok" };
    })
    .sort((a, b) => HEALTH_RANK[a.level] - HEALTH_RANK[b.level] || a.r.label.localeCompare(b.r.label));
}

/** The report as a result set, for the CSV, JSON, Markdown and HTML writers. */
function healthSet(rows: HealthRow[]): DbResultSet {
  const col = (name: string, numeric = false): DbColumn => ({ name, type_name: numeric ? "numeric" : "text", numeric });
  const n = (v: number | null | undefined) => (v === null || v === undefined ? null : String(v));
  const gb = (kb: number | null | undefined) => (kb === null || kb === undefined ? null : (kb / 1048576).toFixed(1));
  const t = (v: string | undefined) => v || null;
  return {
    columns: [
      col("host"),
      col("status"),
      col("issues"),
      col("os"),
      col("kernel"),
      col("arch"),
      col("cpus", true),
      col("uptime"),
      col("uptime_seconds", true),
      col("load_1m", true),
      col("load_5m", true),
      col("load_15m", true),
      col("memory_gb", true),
      col("memory_used_pct", true),
      col("swap_used_pct", true),
      col("disk_root_gb", true),
      col("disk_root_used_pct", true),
      col("fullest_mount"),
      col("fullest_used_pct", true),
      col("failed_units", true),
      col("reboot_required"),
      col("users", true),
    ],
    rows: rows.map(({ r, x, issues, level }) => [
      r.label,
      HEALTH_WORD[level],
      issues.map((i) => i.text).join("; ") || null,
      t(x?.os),
      t(x?.kernel),
      t(x?.arch),
      n(x?.cpus),
      x ? uptimeText(x.uptimeSecs) || null : null,
      n(x?.uptimeSecs),
      n(x?.load?.[0]),
      n(x?.load?.[1]),
      n(x?.load?.[2]),
      gb(x?.memTotalKb),
      n(x?.memUsedPct),
      n(x?.swapUsedPct),
      gb(x?.diskTotalKb),
      n(x?.diskUsedPct),
      t(x?.fullest?.mount),
      n(x?.fullest?.pct),
      n(x?.failedUnits),
      x ? (x.reboot ? "yes" : "no") : null,
      n(x?.users),
    ]),
    more: false,
    count: null,
    info: null,
  };
}

/** A percentage with a small bar; the bar turns warning or critical past the thresholds. */
function meter(v: number | null, warn: number, bad: number, title?: string): HTMLElement {
  if (v === null) return h("span", { class: "dim" }, "—");
  const lvl = v >= bad ? "bad" : v >= warn ? "warn" : "ok";
  return h(
    "span",
    { class: `hm lvl-${lvl}`, title: title ?? `${v}%` },
    h("span", { class: "hm-track", "aria-hidden": "true" }, h("span", { class: "hm-fill", style: { width: `${Math.min(100, Math.max(0, v))}%` } })),
    h("span", { class: "hm-n" }, `${Math.round(v)}%`),
  );
}

function gbText(kb: number | null): string {
  if (kb === null) return "";
  const g = kb / 1048576;
  return g >= 1024 ? `${(g / 1024).toFixed(1)} TB` : `${g.toFixed(g < 10 ? 1 : 0)} GB`;
}

function healthTable(rows: HealthRow[], onToggle: () => void): HTMLElement {
  const heads = ["host", "status", "system", "uptime", "load 1 · 5 · 15 min", "memory", "swap", "disk /", "fullest", "failed units", "users"];
  const body: HTMLElement[] = [];
  for (const row of rows) {
    const { r, x, issues, level } = row;
    const open = healthOpen.has(r.host);
    const status =
      level === "pending"
        ? h("span", { class: "dim" }, "⧗ checking…")
        : level === "ok"
          ? h("span", { class: "hl-chip lvl-ok" }, "✓ healthy")
          : h(
              "span",
              { class: "hl-issues" },
              level === "down" ? h("span", { class: "hl-chip lvl-bad" }, "✗ unreachable") : null,
              ...issues.map((i) => h("span", { class: `hl-chip lvl-${i.level}`, title: i.text }, `${i.level === "bad" ? "✗" : "!"} ${i.text}`)),
            );
    const perCpu = x?.load && x.cpus ? x.load[0] / x.cpus : null;
    body.push(
      h(
        "tr",
        { class: `hl-row lv-${level}` },
        h(
          "td",
          { class: "hl-host" },
          h(
            "button",
            {
              type: "button",
              class: "hl-toggle",
              dataset: { host: r.host },
              "aria-expanded": String(open),
              title: open ? "Hide the raw output" : "Show the raw output",
              onClick: () => {
                if (healthOpen.has(r.host)) healthOpen.delete(r.host);
                else healthOpen.add(r.host);
                onToggle();
              },
            },
            h("span", { class: "caret" }, open ? "▾" : "▸"),
            h("span", { class: "name" }, r.label),
          ),
        ),
        h("td", { class: "hl-status" }, status),
        h("td", { class: "hl-sys" }, x ? [h("div", null, x.os || "unknown"), h("div", { class: "dim" }, [x.kernel, x.arch, x.cpus ? `${x.cpus} CPU${x.cpus === 1 ? "" : "s"}` : ""].filter(Boolean).join(" · "))] : ""),
        h("td", { class: "n" }, x ? uptimeText(x.uptimeSecs) : ""),
        h(
          "td",
          { class: `n${perCpu !== null && perCpu >= 1 ? (perCpu >= 2 ? " t-bad" : " t-warn") : ""}`, title: x?.cpus ? `load average over 1, 5 and 15 minutes on ${x.cpus} CPUs` : "load average over 1, 5 and 15 minutes" },
          x?.load ? x.load.map((v) => v.toFixed(2)).join("  ") : "",
        ),
        h("td", null, x ? meter(x.memUsedPct, 85, 95, x.memTotalKb !== null ? `${x.memUsedPct ?? "?"}% of ${gbText(x.memTotalKb)}` : undefined) : ""),
        h("td", null, x ? meter(x.swapUsedPct, 50, 80) : ""),
        h("td", null, x ? meter(x.diskUsedPct, 85, 95, x.diskTotalKb !== null ? `${x.diskUsedPct ?? "?"}% of ${gbText(x.diskTotalKb)}` : undefined) : ""),
        h("td", null, x?.fullest ? h("span", { class: "hl-full" }, h("span", { class: "mount", title: x.fullest.mount }, x.fullest.mount), meter(x.fullest.pct, 85, 95)) : x ? h("span", { class: "dim" }, "—") : ""),
        h("td", { class: `n${x?.failedUnits ? " t-bad" : ""}` }, x?.failedUnits === null || x === null ? "" : String(x.failedUnits)),
        h("td", { class: "n" }, x?.users === null || x === null ? "" : String(x.users)),
      ),
    );
    if (open) {
      const raw = r.error ?? r.out;
      body.push(h("tr", { class: "hl-raw" }, h("td", { colspan: String(heads.length) }, h("pre", { class: "fleet-out" }, raw || "no output"))));
    }
  }
  return h(
    "div",
    { class: "hl-wrap" },
    h("table", { class: "hl-table" }, h("thead", null, h("tr", null, ...heads.map((x) => h("th", null, x)))), h("tbody", null, ...body)),
  );
}

function secs(ms: number): string {
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
}

export function fleetPage(): Page {
  return {
    id: "fleet",
    title: "Fleet",
    icon: "fleet",
    render(root) {
      if (preselected) {
        selection = new Set(preselected);
        preselected = null;
      }
      let query = "";
      let grouped = true;
      let filter: "all" | "failed" | "ok" = "all";

      const search = input({ placeholder: "filter hosts, tags, workspaces", "aria-label": "Filter hosts" });
      const list = h("div", { class: "fleet-hosts", role: "listbox", "aria-multiselectable": "true" });
      const chips = h("div", { class: "fleet-chips" });
      const count = h("span", { class: "dim" });
      const cmd = textarea({ class: "input mono fleet-cmd", rows: 3, placeholder: "uptime && df -h / | tail -1", "aria-label": "Command" });
      cmd.value = lastCommand;
      const snippetSel = select([{ value: "", label: "insert a snippet…" }, ...snippets.get().map((s) => ({ value: s.id, label: s.label }))], "");
      const timeout = select(
        [
          { value: "10", label: "timeout 10 s" },
          { value: "30", label: "timeout 30 s" },
          { value: "60", label: "timeout 1 min" },
          { value: "300", label: "timeout 5 min" },
          { value: "900", label: "timeout 15 min" },
        ],
        "60",
      );
      const runBtn = btn("run", { primary: true, icon: "play", onClick: () => void run() });
      const cancelBtn = btn("cancel", { icon: "stop", onClick: () => void cancel() });
      const healthBtn = btn("health report", { icon: "chart", title: "Check disk, memory, load, failed services and pending reboots on the selected hosts. Read-only.", onClick: () => void health() });
      runBtn.hidden = runId !== null;
      healthBtn.hidden = runId !== null;
      cancelBtn.hidden = runId === null;
      const summary = h("div", { class: "fleet-summary" });
      const out = h("div", { class: "fleet-results" });
      const filterBar = h("div", { class: "fleet-filter" });

      const visibleHosts = (): Host[] =>
        hosts
          .get()
          .map((x) => ({ x, s: fuzzy(query, `${x.label} ${x.hostname} ${x.user} ${x.tags.join(" ")} ${x.workspace ?? ""}`) }))
          .filter((r) => r.s >= 0)
          .sort((a, b) => (query ? b.s - a.s : a.x.label.localeCompare(b.x.label)))
          .map((r) => r.x);

      const renderHosts = () => {
        const all = hosts.get();
        for (const id of [...selection]) if (!all.some((x) => x.id === id)) selection.delete(id);
        const shown = visibleHosts();
        list.replaceChildren(
          ...(shown.length
            ? shown.map((x) => {
                const on = selection.has(x.id);
                const st = links.get().get(x.id)?.state;
                return h(
                  "button",
                  {
                    type: "button",
                    class: `fleet-host${on ? " on" : ""}`,
                    role: "option",
                    "aria-selected": String(on),
                    onClick: () => {
                      if (selection.has(x.id)) selection.delete(x.id);
                      else selection.add(x.id);
                      renderHosts();
                    },
                  },
                  h("span", { class: "box" }, on ? "[■]" : "[ ]"),
                  h("span", { class: `dot ${st === "up" ? "ok" : st ? "warn" : "idle"}` }),
                  h("span", { class: "name" }, x.label),
                  h("span", { class: "dim addr" }, `${x.user}@${x.hostname}`),
                );
              })
            : [h("div", { class: "muted" }, hosts.get().length ? `nothing matches "${query}"` : "Add hosts first.")]),
        );
        const tags = new Map<string, Id[]>();
        for (const x of all) {
          for (const t of x.tags) tags.set(`#${t}`, [...(tags.get(`#${t}`) ?? []), x.id]);
          if (x.workspace) tags.set(x.workspace, [...(tags.get(x.workspace) ?? []), x.id]);
        }
        chips.replaceChildren(
          h("button", { type: "button", class: "chip-btn", onClick: () => { for (const x of shown) selection.add(x.id); renderHosts(); } }, "all shown"),
          h("button", { type: "button", class: "chip-btn", onClick: () => { selection.clear(); renderHosts(); } }, "none"),
          h(
            "button",
            {
              type: "button",
              class: "chip-btn",
              onClick: () => {
                selection = new Set(all.filter((x) => links.get().get(x.id)?.state === "up").map((x) => x.id));
                renderHosts();
              },
            },
            "connected",
          ),
          ...[...tags.entries()].slice(0, 16).map(([t, ids]) =>
            h(
              "button",
              {
                type: "button",
                class: "chip-btn",
                onClick: () => {
                  for (const id of ids) selection.add(id);
                  renderHosts();
                },
              },
              t,
              h("span", { class: "n" }, String(ids.length)),
            ),
          ),
        );
        count.textContent = `${selection.size} selected`;
        runBtn.querySelector("span")?.replaceChildren(selection.size ? `run on ${selection.size} host${selection.size === 1 ? "" : "s"}` : "run");
        runBtn.disabled = runId !== null || !selection.size;
        healthBtn.disabled = runId !== null || !selection.size;
      };

      const exportHealth = (e: MouseEvent) => {
        const rows = healthRows();
        const set = healthSet(rows);
        const base = `citadel-health-${fileStamp(new Date(reportAt || Date.now()))}`;
        const counts = (["bad", "warn", "ok", "down"] as const)
          .map((l) => [l, rows.filter((x) => x.level === l).length] as const)
          .filter(([, n]) => n)
          .map(([l, n]) => `${n} ${HEALTH_WORD[l]}`)
          .join(", ");
        const subtitle = `${rows.length} host${rows.length === 1 ? "" : "s"}${counts ? ` · ${counts}` : ""} · ${new Date(reportAt || Date.now()).toLocaleString()}`;
        contextMenu(...menuPoint(e), [
          { label: "HTML report", icon: "download", run: () => void saveText("Save health report", base, "html", toHtml("Server health report", subtitle, [{ title: "Hosts, worst first", set }])) },
          { label: "CSV", icon: "download", run: () => void saveText("Export as CSV", base, "csv", toCsv(set)) },
          { label: "JSON", icon: "download", run: () => void saveText("Export as JSON", base, "json", toJson(set)) },
          { label: "Markdown table", icon: "download", run: () => void saveText("Export as Markdown", base, "md", `# Server health report\n\n${subtitle}\n\n${toMarkdown(set)}`) },
          null,
          { label: "Copy as Markdown", icon: "copy", run: () => void copyText(toMarkdown(set), "Copied as Markdown") },
          { label: "Copy as CSV", icon: "copy", run: () => void copyText(toCsv(set), "Copied as CSV") },
        ]);
      };

      const renderHealth = () => {
        const rows = healthRows();
        const count = (l: HealthLevel) => rows.filter((x) => x.level === l).length;
        const busy = count("pending");
        const elapsed = runId !== null ? Date.now() - started : finished;
        summary.replaceChildren(
          h("span", { class: "s-bad" }, `✗ ${count("bad")} critical`),
          h("span", { class: "s-run" }, `! ${count("warn")} warning${count("warn") === 1 ? "" : "s"}`),
          h("span", { class: "s-ok" }, `✓ ${count("ok")} healthy`),
          count("down") ? h("span", { class: "s-bad" }, `${count("down")} unreachable`) : "",
          h("span", { class: "s-run", hidden: !busy }, `⧗ ${busy} checking`),
          h("span", { class: "dim" }, secs(elapsed)),
          h("span", { class: "spacer" }),
          btn("export", { small: true, icon: "download", title: "Save or copy the report", onClick: exportHealth }),
        );
        filterBar.replaceChildren(
          ...(
            [
              ["all", "all"],
              ["failed", "needs attention"],
              ["ok", "healthy"],
            ] as const
          ).map(([f, label]) => h("button", { type: "button", class: `chip-btn${filter === f ? " on" : ""}`, onClick: () => { filter = f; renderResults(); } }, label)),
        );
        filterBar.hidden = false;
        const keep = rows.filter((x) => filter === "all" || (filter === "ok" ? x.level === "ok" : x.level !== "ok" && x.level !== "pending"));
        // The table is rebuilt as results arrive: keep its horizontal scroll and the focused row.
        const scrolled = out.querySelector<HTMLElement>(".hl-wrap")?.scrollLeft ?? 0;
        const focused = document.activeElement instanceof HTMLElement && out.contains(document.activeElement) ? document.activeElement.closest<HTMLElement>(".hl-toggle")?.dataset.host : undefined;
        out.replaceChildren(keep.length ? healthTable(keep, renderResults) : h("div", { class: "muted fleet-empty" }, filter === "ok" ? "No host is healthy yet." : "Nothing needs attention."));
        const wrap = out.querySelector<HTMLElement>(".hl-wrap");
        if (wrap) wrap.scrollLeft = scrolled;
        if (focused) [...out.querySelectorAll<HTMLElement>(".hl-toggle")].find((b) => b.dataset.host === focused)?.focus();
      };

      const renderResults = () => {
        if (mode === "health" && results.size) return renderHealth();
        const all = [...results.values()];
        const ok = all.filter((r) => r.state === "ok").length;
        const bad = all.filter((r) => r.state === "fail" || r.state === "error").length;
        const busy = all.filter((r) => r.state === "running" || r.state === "queued").length;
        const elapsed = runId !== null ? Date.now() - started : finished;
        summary.replaceChildren(
          ...(all.length
            ? [
                h("span", { class: "s-ok" }, `✓ ${ok} ok`),
                h("span", { class: "s-bad" }, `✗ ${bad} failed`),
                h("span", { class: "s-run", hidden: !busy }, `⧗ ${busy} running`),
                h("span", { class: "dim" }, secs(elapsed)),
                h("span", { class: "spacer" }),
                btn("copy report", {
                  small: true,
                  icon: "copy",
                  onClick: () =>
                    void copyText(
                      all.map((r) => `## ${r.label} — ${r.state}${r.status !== null ? ` exit ${r.status}` : ""} (${secs(r.ms)})\n${r.error ?? r.out}`).join("\n\n"),
                      "Report copied",
                    ),
                }),
              ]
            : [h("span", { class: "muted" }, "Pick hosts on the left, then type a command to run on all of them, or take a read-only health report.")]),
        );
        filterBar.replaceChildren(
          ...(["all", "failed", "ok"] as const).map((f) =>
            h("button", { type: "button", class: `chip-btn${filter === f ? " on" : ""}`, onClick: () => { filter = f; renderResults(); } }, f),
          ),
          toggle(grouped, "group identical output", (v) => {
            grouped = v;
            renderResults();
          }),
        );
        filterBar.hidden = !all.length;
        const keep = all.filter((r) => filter === "all" || (filter === "ok" ? r.state === "ok" : r.state === "fail" || r.state === "error"));
        const buckets: { key: string; items: Result[] }[] = [];
        for (const r of keep) {
          const done = r.state !== "running" && r.state !== "queued";
          const key = grouped && done ? `${r.state}|${r.status}|${r.error ?? ""}|${r.out}` : r.host;
          const b = buckets.find((x) => x.key === key);
          if (b) b.items.push(r);
          else buckets.push({ key, items: [r] });
        }
        buckets.sort((a, b) => {
          const rank = (r: Result) => (r.state === "error" ? 0 : r.state === "fail" ? 1 : r.state === "running" ? 2 : r.state === "queued" ? 3 : 4);
          return rank(a.items[0] as Result) - rank(b.items[0] as Result) || b.items.length - a.items.length;
        });
        out.replaceChildren(
          ...buckets.map(({ items }) => {
            const r = items[0] as Result;
            const names = items.map((x) => x.label);
            const text = r.error ?? r.out;
            return h(
              "section",
              { class: `fleet-card st-${r.state}` },
              h(
                "header",
                null,
                h("span", { class: "g" }, glyph(r.state)),
                h("span", { class: "who", title: names.join(", ") }, names.length > 3 ? `${names.slice(0, 3).join(", ")} +${names.length - 3}` : names.join(", ")),
                items.length > 1 ? h("span", { class: "badge" }, `${items.length} hosts`) : null,
                h("span", { class: "spacer" }),
                r.status !== null ? h("span", { class: "dim" }, `exit ${r.status}`) : null,
                r.state !== "queued" ? h("span", { class: "dim" }, secs(items.length > 1 ? Math.max(...items.map((x) => x.ms)) : r.ms)) : null,
              ),
              text ? h("pre", { class: "fleet-out" }, text.length > 20000 ? `${text.slice(0, 20000)}\n…` : text) : r.state === "ok" ? h("div", { class: "dim fleet-empty" }, "no output") : null,
              r.truncated ? h("div", { class: "dim fleet-empty" }, "output truncated at 256 KiB") : null,
            );
          }),
        );
      };
      const later = coalesce(renderResults);
      let ticker: ReturnType<typeof setInterval> | undefined;

      repaint = (done) => {
        if (done) {
          runBtn.hidden = false;
          healthBtn.hidden = false;
          cancelBtn.hidden = true;
          if (ticker) clearInterval(ticker);
          ticker = undefined;
          renderHosts();
          renderResults();
        } else later();
      };
      if (runId !== null) ticker = setInterval(later, 500);

      const start = async (command: string, kind: typeof mode, targets: Host[], timeoutSecs: number) => {
        mode = kind;
        reportAt = Date.now();
        finished = 0;
        results.clear();
        healthOpen.clear();
        for (const x of targets) results.set(x.id, { host: x.id, label: x.label, state: "queued", status: null, ms: 0, out: "", stdout: "", truncated: false, error: null });
        const gen = ++runGen;
        const feed = new Channel<FleetEvent>();
        feed.onmessage = (ev) => {
          if (gen === runGen) onEvent(ev);
        };
        started = Date.now();
        ended = false;
        stopping = false;
        runBtn.hidden = true;
        healthBtn.hidden = true;
        cancelBtn.hidden = false;
        cancelBtn.disabled = false;
        if (ticker) clearInterval(ticker);
        ticker = setInterval(later, 500);
        try {
          const id = await api.fleetRun(
            targets.map((x) => x.id),
            command,
            timeoutSecs,
            feed,
          );
          if (gen === runGen && !ended) runId = id;
        } catch (e) {
          if (gen === runGen) {
            // Nothing started: put the page back the way it was rather than leave hosts "queued".
            runGen++;
            ended = true;
            runId = null;
            results.clear();
            runBtn.hidden = false;
            healthBtn.hidden = false;
            cancelBtn.hidden = true;
            if (ticker) clearInterval(ticker);
            ticker = undefined;
          }
          fail(e, kind === "health" ? "Health report" : "Fleet run");
        }
        renderHosts();
        renderResults();
      };

      const run = async () => {
        const command = cmd.value.trim();
        if (!command || !selection.size || runId !== null) return;
        const targets = hosts.get().filter((x) => selection.has(x.id));
        const risky = DANGER.test(command);
        const shown = new Set(visibleHosts().map((x) => x.id));
        const hidden = targets.filter((x) => !shown.has(x.id));
        if (risky || hidden.length || targets.length > CONFIRM_OVER) {
          const names = (list: typeof targets) => `${list.slice(0, 6).map((x) => x.label).join(", ")}${list.length > 6 ? ` and ${list.length - 6} more` : ""}`;
          const ok = await confirmBox(
            risky ? "Destructive command" : hidden.length ? "Includes hidden hosts" : "Run on many hosts",
            `${risky ? "This command looks destructive. " : ""}It will run on ${targets.length} host${targets.length === 1 ? "" : "s"} at once: ${names(targets)}.${hidden.length ? ` ${hidden.length} of them are selected but hidden by the current filter: ${names(hidden)}.` : ""}`,
            { confirm: `run on ${targets.length}`, danger: risky || hidden.length > 0 },
          );
          if (!ok || runId !== null) return;
        }
        lastCommand = command;
        await start(command, "command", targets, Number(timeout.value));
      };

      // The probe only reads (uname, /proc, df, systemctl --failed), so it skips the confirmation
      // a command gets; it does mention "reboot", which the destructive-command check would flag.
      const health = async () => {
        if (!selection.size || runId !== null) return;
        const targets = hosts.get().filter((x) => selection.has(x.id));
        if (!targets.length) return;
        filter = "all";
        await start(healthCommand(), "health", targets, Math.max(30, Number(timeout.value)));
      };

      const cancel = async () => {
        if (runId === null || stopping) return;
        stopping = true;
        cancelBtn.disabled = true;
        repaint?.(false);
        await api.fleetCancel(runId).catch((e) => {
          stopping = false;
          cancelBtn.disabled = false;
          fail(e, "Cancel");
        });
      };

      search.addEventListener("input", () => {
        query = search.value;
        renderHosts();
      });
      cmd.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
          e.preventDefault();
          void run();
        }
      });
      snippetSel.addEventListener("change", () => {
        const s = snippets.get().find((x) => x.id === snippetSel.value);
        if (s) cmd.value = s.body;
        snippetSel.value = "";
        cmd.focus();
      });

      root.append(
        h(
          "div",
          { class: "page-inner fleet-page" },
          h(
            "div",
            { class: "page-head" },
            h("div", null, h("h1", null, "Fleet run"), h("div", { class: "sub" }, "one command, many hosts, every exit code")),
            h("div", { class: "spacer" }),
            h("div", { class: "hints" }, h("span", null, kbd(...pretty(bindings("go.fleet")[0] ?? "")), " open"), h("span", null, kbd(isMacKey(), "⏎"), " run")),
          ),
          h(
            "div",
            { class: "fleet-grid" },
            h(
              "aside",
              { class: "fleet-pick ticks" },
              h("div", { class: "search" }, h("span", { class: "prompt" }, "/"), search),
              chips,
              list,
              h("div", { class: "fleet-count" }, icon("fleet", 14), count),
            ),
            h(
              "div",
              { class: "fleet-main" },
              h("div", { class: "fleet-compose ticks" }, h("div", { class: "fleet-prompt" }, h("span", { class: "prompt" }, "$"), cmd), h("div", { class: "row" }, snippetSel, timeout, h("span", { class: "spacer" }), cancelBtn, healthBtn, runBtn)),
              summary,
              filterBar,
              out,
            ),
          ),
        ),
      );
      const unsubs = [hosts.subscribe(renderHosts), links.subscribe(coalesce(renderHosts), false)];
      renderResults();
      // The palette's "Server health report" lands here, whether or not the page was already open.
      const showHealth = () => {
        if (!focusHealth) return;
        focusHealth = false;
        if (!selection.size) toast("Pick the hosts to check, then press health report", "info", 4000);
        requestAnimationFrame(() => healthBtn.focus());
      };
      root.addEventListener("page:show", showHealth);
      const wantHealth = focusHealth;
      requestAnimationFrame(() => (wantHealth ? healthBtn : cmd).focus());
      return () => {
        if (ticker) clearInterval(ticker);
        root.removeEventListener("page:show", showHealth);
        repaint = null;
        for (const u of unsubs) u();
      };
    },
  };
}

function isMacKey(): string {
  return /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent) ? "⌘" : "Ctrl";
}
