// A query tab: one connection, a schema browser, an SQL editor and the results of the last run.

import "./databases.css";
import {
  Channel,
  api,
  errCode,
  errText,
  type DbColumnInfo,
  type DbInfo,
  type DbOutcome,
  type DbProfile,
  type DbResultSet,
  type DbRunEvent,
  type DbScope,
  type DbScript,
  type DbStatement,
  type DbTable,
  type Id,
} from "../api";
import { createChart, defaultSpec, MAX_SERIES, type Chart, type ChartKind, type ChartSpec } from "../chart";
import {
  columnStats,
  countSql,
  ddlFromColumns,
  elapsed,
  fileSafe,
  fileStamp,
  insertTemplate,
  plural,
  qualified,
  selectColumnsSql,
  selectSql,
  toCsv,
  toHtml,
  toInserts,
  toJson,
  toMarkdown,
  toTsv,
  type ReportPart,
} from "../dbutil";
import { bytes, h, icon } from "../dom";
import { createGrid, filterChip, type Grid } from "../grid";
import { saveText } from "../savefile";
import { focusTab, listTabs, openTab, retitleTab, type Tab } from "../shell";
import type { SqlEditor } from "../sqleditor";
import { databases, dbScripts, refreshDbScripts } from "../store";
import { askText, btn, confirmBox, contextMenu, copyText, fail, input, menuPoint, modal, segmented, select, toast, type MenuItem } from "../ui";
import { editConnection, engineName, toneBadge } from "./databases";

const LIMITS = [100, 500, 1000, 5000, 10_000, 100_000];
const MAX_MESSAGES = 400;
const MAX_HISTORY = 100;
const MAX_HISTORY_TEXT = 20_000;
const narrow = () => typeof matchMedia === "function" && matchMedia("(max-width: 720px)").matches;

interface HistoryItem {
  at: number;
  text: string;
  ok: boolean;
  ms: number;
  summary: string;
}

/** What ran on each connection in this app session, newest first. Never written to disk. */
const histories = new Map<Id, HistoryItem[]>();
let seq = 0;
let sideWidth = 250;
let editorShare = 0.42;

interface ResultView {
  title: string;
  set: DbResultSet;
  stmt: DbStatement | null;
  /** The statement as it ran, to fetch more rows of it later. */
  text: string;
  index: number;
  ms: number;
  mode: "grid" | "chart" | "stats";
  el: HTMLElement | null;
  grid: Grid | null;
  chart: Chart | null;
  spec: ChartSpec | null;
  refresh: (() => void) | null;
}

type MsgKind = "ok" | "err" | "info" | "warn";

interface Message {
  at: number;
  kind: MsgKind;
  title: string;
  lines: string[];
  errorAt: number | null;
  ms: number | null;
}

interface RunCtx {
  text: string;
  fromEditor: boolean;
  doc: number;
  quiet: boolean;
  explain: boolean;
  replace: ResultView | null;
  statements: DbStatement[];
  fresh: ResultView[];
  failed: boolean;
  started: number;
  ready: boolean;
  queue: DbRunEvent[];
  summary: string[];
}

interface SchemaNode {
  name: string;
  open: boolean;
  tables: DbTable[] | null;
  loading: boolean;
  error: string | null;
}

export interface DbTabOptions {
  password?: string | null;
  script?: DbScript | null;
  restored?: boolean;
}

/** Opens a query tab, or focuses the open one for the connection unless `fresh`. */
export function openDbTab(p: DbProfile, password: string | null = null, fresh = false, script?: DbScript): void {
  if (!fresh && !script) {
    const open = listTabs().find((t) => t.key.startsWith(`db:${p.id}:`));
    if (open) {
      focusTab(open.key);
      return;
    }
  }
  openTab(dbTab(p, { password, script: script ?? null }));
}

/** A tab reopened from the last session: it connects when first shown, if it can without asking. */
export function restoreDbTab(profile: Id): Tab | null {
  const p = databases.get().find((x) => x.id === profile);
  return p ? dbTab(p, { restored: true }) : null;
}

function shortVersion(info: DbInfo): string {
  const m = info.version.match(/(PostgreSQL|MariaDB|MySQL)?\s*([\d.]+)/i);
  if (info.engine === "mysql") return /mariadb/i.test(info.version) ? `MariaDB ${m?.[2] ?? ""}`.trim() : `MySQL ${m?.[2] ?? info.version}`;
  return `PostgreSQL ${m?.[2] ?? ""}`.trim();
}

/** The table a simple SELECT reads, for naming INSERT statements copied from its result. */
function sourceTable(text: string): string | undefined {
  const m = text.match(/\bfrom\s+((?:[\w$]+|"(?:[^"]|"")+"|`(?:[^`]|``)+`)(?:\.(?:[\w$]+|"(?:[^"]|"")+"|`(?:[^`]|``)+`))?)\s*(?:$|where|order|limit|group|;|\s)/i);
  return m?.[1];
}

function dbTab(p: DbProfile, opts: DbTabOptions): Tab {
  const key = `db:${p.id}:${++seq}`;
  const profile = p;
  const engine = p.engine;
  let password: string | null = opts.password ?? null;
  let session: number | null = null;
  let info: DbInfo | null = null;
  let connecting: Promise<boolean> | null = null;
  let running = false;
  let cancelling = false;
  let inTx = false;
  let manual = p.tone === "production" && !p.read_only;
  let limit = 1000;
  let stopOnError = true;
  let disposed = false;
  let script: DbScript | null = opts.script ?? null;
  let doc = 0;
  let savedDoc = 0;
  let restored = !!opts.restored;
  let state: "idle" | "connecting" | "up" | "error" = "idle";
  let results: ResultView[] = [];
  let active: number | "messages" | "history" = "messages";
  const messages: Message[] = [];
  let schemas: SchemaNode[] = [];
  let databaseNames: string[] = [];
  const columnCache = new Map<string, DbColumnInfo[]>();
  const openTables = new Set<string>();
  let treeQuery = "";
  let current: RunCtx | null = null;

  const history = (): HistoryItem[] => {
    let list = histories.get(profile.id);
    if (!list) {
      list = [];
      histories.set(profile.id, list);
    }
    return list;
  };

  // ------------------------------------------------------------------ layout

  const root = h("div", { class: `db-tab tone-${profile.tone}` });
  const dot = h("span", { class: "dot idle" });
  const connLabel = h("span", { class: "db-conn-label" }, profile.label);
  const connBtn = h("button", { type: "button", class: "db-conn", title: profile.label }, dot, h("span", { class: `db-engine ${engine}` }, engine === "mysql" ? "MY" : "PG"), connLabel, toneBadge(profile.tone));
  const dbSel = select([], "", { class: "input db-dbsel", "aria-label": "Database", title: "Switch database" });
  const runBtn = btn("run", { icon: "play", primary: true, small: true, title: "Run the statement at the cursor, or the selection (Ctrl+Enter)" });
  const allBtn = btn("run all", { icon: "fleet", small: true, title: "Run the whole script, or the selection (Ctrl+Shift+Enter)" });
  const explainBtn = btn("explain", { icon: "chart", small: true, title: "Show the plan for the statement at the cursor, without running it (Ctrl+E)" });
  const cancelBtn = btn("cancel", { icon: "stop", danger: true, small: true, title: "Ask the server to stop the running statement" });
  cancelBtn.hidden = true;
  const commitBtn = btn("commit", { icon: "check", small: true, title: "Make the changes of the open transaction permanent" });
  const rollbackBtn = btn("roll back", { icon: "close", small: true, title: "Undo the changes of the open transaction" });
  const txBox = h("div", { class: "db-tx", hidden: true }, h("span", { class: "badge warn db-tx-badge", title: "Changes are not visible to others until you commit" }, "transaction open"), commitBtn, rollbackBtn);
  const autoBtn = h("button", { type: "button", class: "chip-btn db-auto" });
  const limitSel = select(
    LIMITS.map((n) => ({ value: String(n), label: `${n.toLocaleString("en-US")} rows` })),
    String(limit),
    { class: "input db-limit", "aria-label": "Row limit", title: "Most rows a query returns; the server stops the query after that" },
  );
  const saveBtn = btn("", { icon: "save", ghost: true, small: true, title: "Save the script to the vault (Ctrl+S)" });
  const scriptsBtn = btn("scripts", { icon: "file", ghost: true, small: true, title: "Saved scripts and history" });
  const treeBtn = btn("", { icon: "database", ghost: true, small: true, title: "Show or hide the schema" });
  // On a narrower tab these show only their icons (their titles still name them), so the toolbar
  // keeps to one line when a transaction adds its buttons.
  explainBtn.classList.add("db-collapse");
  scriptsBtn.classList.add("db-collapse");
  const runState = h("span", { class: "db-runstate dim", role: "status" });
  const toolbar = h(
    "div",
    { class: "db-bar" },
    treeBtn,
    connBtn,
    dbSel,
    h("span", { class: "db-sep" }),
    runBtn,
    allBtn,
    explainBtn,
    cancelBtn,
    runState,
    txBox,
    h("span", { class: "spacer" }),
    autoBtn,
    limitSel,
    scriptsBtn,
    saveBtn,
  );

  const treeSearch = input({ placeholder: "filter tables", "aria-label": "Filter tables", class: "input db-treesearch" });
  const treeRefresh = btn("", { icon: "refresh", ghost: true, small: true, title: "Reload the schema" });
  const tree = h("div", { class: "db-tree", role: "tree", "aria-label": "Schema" });
  const side = h("aside", { class: "db-side" }, h("div", { class: "db-side-head" }, treeSearch, treeRefresh), tree);
  const vsplit = h("div", { class: "db-vsplit", role: "separator", "aria-orientation": "vertical", title: "Drag to resize" });
  const editorHost = h("div", { class: "db-editor" });
  const hsplit = h("div", { class: "db-hsplit", role: "separator", "aria-orientation": "horizontal", title: "Drag to resize" });
  const rtabs = h("div", { class: "db-rtabs", role: "tablist" });
  const rbody = h("div", { class: "db-rbody" });
  const rfoot = h("div", { class: "db-rfoot" });
  const resultsEl = h("section", { class: "db-results" }, rtabs, rbody, rfoot);
  const main = h("div", { class: "db-main" }, editorHost, hsplit, resultsEl);
  const body = h("div", { class: "db-body" }, side, vsplit, main);
  const overlay = h("div", { class: "db-overlay" });
  root.append(toolbar, body, overlay);
  let sideOpen = !narrow();
  const applyLayout = () => {
    root.classList.toggle("side-closed", !sideOpen);
    root.style.setProperty("--db-side", `${sideWidth}px`);
    main.style.setProperty("--db-editor", `${Math.round(editorShare * 1000) / 10}%`);
  };
  applyLayout();

  // CodeMirror loads on first use, so the app starts as fast as before.
  let editor: SqlEditor | null = null;
  let schemaNs: { ns: Record<string, Record<string, { label: string; type: string; detail: string }[]>>; def: string | undefined } | null = null;
  editorHost.append(h("div", { class: "db-empty dim" }, "loading the editor…"));
  void import("../sqleditor")
    .then(({ createSqlEditor }) => {
      if (disposed) return;
      editorHost.replaceChildren();
      editor = createSqlEditor(editorHost, {
        doc: script?.body ?? "",
        engine,
        onRun: () => void run("statement"),
        onRunAll: () => void run("all"),
        onExplain: () => void run("explain"),
        onSave: () => void save(false),
        onChange: () => {
          doc++;
        },
      });
      if (schemaNs) editor.setSchema(schemaNs.ns, schemaNs.def);
      if (!root.hidden && root.isConnected) editor.focus();
    })
    .catch((e) => {
      editorHost.replaceChildren(h("div", { class: "db-empty bad" }, `The SQL editor did not load: ${errText(e)}`));
    });

  // ------------------------------------------------------------------ state display

  const title = () => (script ? `${profile.label} · ${script.label}` : profile.label);

  // Resolved whenever the tab stops running a statement; see whenIdle.
  let idleWaiters: (() => void)[] = [];
  const whenIdle = (): Promise<void> => (running ? new Promise((resolve) => idleWaiters.push(resolve)) : Promise.resolve());
  let lastFailed = false;

  const paintState = () => {
    if (!running && idleWaiters.length) {
      const waiting = idleWaiters;
      idleWaiters = [];
      for (const w of waiting) w();
    }
    if (disposed) return;
    const busy = running || state === "connecting";
    dot.className = `dot ${state === "up" ? (running ? "warn pulse" : "ok") : state === "connecting" ? "warn pulse" : state === "error" ? "err" : "idle"}`;
    connBtn.title = info
      ? `${profile.label}\n${shortVersion(info)} · database ${info.database || "(none)"}${info.schema && engine === "postgres" ? ` · schema ${info.schema}` : ""} · user ${info.user}${info.read_only ? " · read-only" : ""}\nClick for connection actions`
      : `${profile.label}\n${state === "connecting" ? "connecting…" : "not connected"}\nClick for connection actions`;
    runBtn.disabled = busy;
    allBtn.disabled = busy;
    explainBtn.disabled = busy;
    cancelBtn.hidden = !running;
    cancelBtn.disabled = cancelling;
    txBox.hidden = !inTx;
    commitBtn.disabled = running;
    rollbackBtn.disabled = running;
    dbSel.disabled = busy || inTx || state !== "up";
    autoBtn.textContent = manual ? "auto-commit off" : "auto-commit on";
    autoBtn.classList.toggle("on", manual);
    autoBtn.hidden = profile.read_only;
    autoBtn.title = manual
      ? "Manual commit: a script that changes data first opens a transaction, and nothing is permanent until you commit. Click to turn off."
      : "Every statement is permanent as soon as it runs. Click to review changes before committing.";
    if (state === "connecting") runState.textContent = "connecting…";
    else if (!running) runState.textContent = "";
    retitleTab(key, title(), state === "error" ? "err" : state === "up" ? (inTx ? "warn" : "ok") : "idle");
  };

  const log = (kind: MsgKind, titleText: string, lines: string[] = [], extra: Partial<Message> = {}) => {
    messages.push({ at: Date.now(), kind, title: titleText, lines, errorAt: null, ms: null, ...extra });
    if (messages.length > MAX_MESSAGES) messages.splice(0, messages.length - MAX_MESSAGES);
    if (active === "messages") paintResults();
    else paintTabs();
  };

  // ------------------------------------------------------------------ connection

  const connect = async (): Promise<boolean> => {
    state = "connecting";
    paintState();
    let pw = password;
    password = null;
    if (!pw && !profile.password_stored) {
      pw = await askText(`Connect to ${profile.label}`, `Password for ${profile.user}`, { secret: true, confirm: "Connect" });
      if (pw === null) {
        state = "idle";
        paintState();
        return false;
      }
    }
    for (let attempt = 0; ; attempt++) {
      try {
        const o = await api.dbOpen(profile.id, pw);
        if (disposed) {
          void api.dbClose(o.session).catch(() => undefined);
          return false;
        }
        session = o.session;
        info = o.info;
        inTx = false;
        state = "up";
        paintState();
        log("info", `Connected to ${shortVersion(o.info)}`, [`database ${o.info.database || "(none)"}${engine === "postgres" && o.info.schema ? `, schema ${o.info.schema}` : ""}, user ${o.info.user}${o.info.read_only ? ", read-only" : ""}`]);
        void loadCatalog();
        return true;
      } catch (e) {
        const code = errCode(e);
        if ((code === "db_password" || code === "db_auth") && attempt < 3 && !disposed) {
          pw = await askText(`Connect to ${profile.label}`, code === "db_auth" ? `${errText(e)}. Password for ${profile.user}` : `Password for ${profile.user}`, { secret: true, confirm: "Connect" });
          if (pw !== null) continue;
          state = "idle";
        } else {
          state = "error";
          log("err", `Could not connect to ${profile.label}`, [errText(e)]);
          fail(e, `Could not connect to ${profile.label}`);
        }
        paintState();
        return false;
      }
    }
  };

  const ensureSession = (): Promise<boolean> => {
    if (session !== null) return Promise.resolve(true);
    if (!connecting) {
      connecting = connect().finally(() => {
        connecting = null;
      });
    }
    return connecting;
  };

  const disconnect = (why?: string) => {
    const s = session;
    session = null;
    info = null;
    if (s !== null) void api.dbClose(s).catch(() => undefined);
    if (inTx) log("warn", "The open transaction was rolled back when the connection closed.");
    inTx = false;
    running = false;
    state = "idle";
    schemas = [];
    paintTree();
    paintState();
    if (why) log("info", why);
  };

  connBtn.addEventListener("click", (e) => {
    const items: (MenuItem | null)[] = [
      session === null
        ? { label: "Connect", icon: "play", run: () => void ensureSession() }
        : { label: "Reconnect", icon: "refresh", disabled: running, run: () => {
            disconnect();
            void ensureSession();
          } },
      { label: "Disconnect", icon: "close", disabled: session === null, run: () => disconnect("Disconnected.") },
      null,
      { label: "New query tab", icon: "plus", run: () => openDbTab(profile, null, true) },
      { label: "Edit connection", icon: "edit", run: () => void editConnection(databases.get().find((x) => x.id === profile.id) ?? profile) },
      { label: "Copy connection details", icon: "copy", run: () => void copyText(`${profile.user}@${profile.host}:${profile.port}${info?.database ? `/${info.database}` : ""}`, "Copied") },
    ];
    contextMenu(...menuPoint(e), items);
  });

  // ------------------------------------------------------------------ catalog

  const paintDbSel = () => {
    const cur = info?.database ?? "";
    const names = databaseNames.includes(cur) || !cur ? databaseNames : [cur, ...databaseNames];
    dbSel.replaceChildren(...(names.length ? names : [cur]).map((n) => h("option", { value: n }, n || "(no database)")));
    dbSel.value = cur;
    dbSel.hidden = !names.length && !cur;
  };

  const defaultSchema = (): string | null => (engine === "mysql" ? info?.database || null : info?.schema || null);

  const updateCompletion = () => {
    const ns: Record<string, Record<string, { label: string; type: string; detail: string }[]>> = {};
    for (const s of schemas) {
      if (!s.tables) continue;
      const tables: Record<string, { label: string; type: string; detail: string }[]> = {};
      for (const t of s.tables) {
        const cols = columnCache.get(`${s.name}\u0000${t.name}`) ?? [];
        tables[t.name] = cols.map((c) => ({ label: c.name, type: "property", detail: `${c.data_type}${c.primary_key ? " · key" : ""}` }));
      }
      ns[s.name] = tables;
    }
    schemaNs = { ns, def: defaultSchema() ?? undefined };
    editor?.setSchema(schemaNs.ns, schemaNs.def);
  };

  const loadColumns = async (schema: string, table: string | null) => {
    if (session === null) return;
    const cols = await api.dbColumns(session, schema, table);
    const by = new Map<string, DbColumnInfo[]>();
    for (const c of cols) by.set(c.table, [...(by.get(c.table) ?? []), c]);
    if (table !== null && !by.has(table)) by.set(table, []);
    for (const [t, list] of by) columnCache.set(`${schema}\u0000${t}`, list);
  };

  const loadTables = async (node: SchemaNode, withColumns: boolean) => {
    if (session === null || node.loading) return;
    node.loading = true;
    node.error = null;
    paintTree();
    try {
      node.tables = await api.dbTables(session, node.name);
      if (withColumns) await loadColumns(node.name, null);
    } catch (e) {
      node.error = errText(e);
    } finally {
      node.loading = false;
      paintTree();
      updateCompletion();
    }
  };

  const loadCatalog = async () => {
    if (session === null) return;
    try {
      const s = await api.dbSchemas(session);
      databaseNames = s.databases;
      const def = defaultSchema();
      const before = new Map(schemas.map((x) => [x.name, x.open]));
      schemas = s.schemas.map((name) => ({ name, open: before.get(name) ?? name === def, tables: null, loading: false, error: null }));
      if (!schemas.some((x) => x.open) && schemas.length === 1 && schemas[0]) schemas[0].open = true;
      columnCache.clear();
      paintDbSel();
      paintTree();
      await Promise.all(schemas.filter((x) => x.open).map((x) => loadTables(x, true)));
    } catch (e) {
      tree.replaceChildren(h("div", { class: "db-tree-note bad" }, `Could not read the schema: ${errText(e)}`));
    }
  };

  const runText = (text: string, label: string) => void execute(text, { kind: "all" }, { fromEditor: false, label });

  const tableMenu = (e: MouseEvent, schema: string, t: DbTable) => {
    e.preventDefault();
    const q = qualified(engine, schema, t.name);
    const cols = () => columnCache.get(`${schema}\u0000${t.name}`);
    const withCols = async (fn: (c: DbColumnInfo[]) => void) => {
      if (!cols()) {
        try {
          await loadColumns(schema, t.name);
        } catch (err) {
          fail(err);
          return;
        }
      }
      fn(cols() ?? []);
    };
    contextMenu(...menuPoint(e), [
      { label: "Open data", icon: "play", hint: "double-click", run: () => runText(selectSql(engine, schema, t.name, limit), `${t.name}: data`) },
      { label: "Count rows", icon: "chart", run: () => runText(countSql(engine, schema, t.name), `${t.name}: count`) },
      null,
      { label: "Write SELECT", icon: "edit", run: () => void withCols((c) => editor?.insert(`${selectColumnsSql(engine, schema, t.name, c, limit)}\n`)) },
      { label: "Write INSERT", icon: "edit", run: () => void withCols((c) => editor?.insert(`${insertTemplate(engine, schema, t.name, c)}\n`)) },
      {
        label: "Show definition",
        icon: "file",
        run: () =>
          engine === "mysql"
            ? runText(`SHOW CREATE ${t.kind === "view" ? "VIEW" : "TABLE"} ${q};`, `${t.name}: definition`)
            : void withCols((c) => showText(`${t.name}: definition`, t.kind === "table" ? ddlFromColumns(engine, schema, t.name, c) : `-- ${t.kind}: use pg_get_viewdef to see its query\nSELECT pg_get_viewdef('${q.replace(/'/g, "''")}'::regclass, true);`)),
      },
      null,
      { label: "Copy name", icon: "copy", run: () => void copyText(q, "Name copied") },
      { label: "Insert name in the editor", icon: "edit", run: () => editor?.insert(q) },
    ]);
  };

  const showText = (heading: string, text: string) => {
    const area = h("textarea", { class: "input mono dg-value", readonly: true, rows: 16, spellcheck: false }) as HTMLTextAreaElement;
    area.value = text;
    modal({
      title: heading,
      wide: true,
      body: area,
      actions: [
        { label: "Copy", kind: "ghost", run: () => copyText(text, "Copied") },
        { label: "Insert in the editor", kind: "primary", run: () => editor?.insert(`${text}\n`) },
      ],
    });
  };

  const paintTree = () => {
    if (disposed) return;
    if (session === null) {
      tree.replaceChildren(h("div", { class: "db-tree-note dim" }, state === "connecting" ? "connecting…" : "Not connected. Run a statement or use the connection menu to connect."));
      return;
    }
    const q = treeQuery.toLowerCase();
    const out: HTMLElement[] = [];
    for (const s of schemas) {
      const tables = s.tables ?? [];
      const hits = q ? tables.filter((t) => t.name.toLowerCase().includes(q)) : tables;
      if (q && !hits.length && !s.name.toLowerCase().includes(q)) continue;
      const open = s.open || (!!q && hits.length > 0);
      out.push(
        h(
          "div",
          {
            class: `db-node schema${s.name === defaultSchema() ? " current" : ""}`,
            role: "treeitem",
            "aria-expanded": String(open),
            tabindex: 0,
            "data-context": "",
            onClick: () => {
              s.open = !s.open;
              if (s.open && !s.tables) void loadTables(s, true);
              paintTree();
            },
            onContextmenu: (e: MouseEvent) => {
              e.preventDefault();
              contextMenu(...menuPoint(e), [
                { label: "Reload", icon: "refresh", run: () => void loadTables(s, true) },
                ...(engine === "mysql" ? [{ label: "Use this database", icon: "check", disabled: running || inTx, run: () => void switchDatabase(s.name) }] : []),
                { label: "Copy name", icon: "copy", run: () => void copyText(s.name, "Name copied") },
              ]);
            },
          },
          h("span", { class: `db-caret${open ? " open" : ""}` }, "▸"),
          icon("database", 13),
          h("span", { class: "db-node-name" }, s.name),
          s.loading ? h("span", { class: "dim" }, "…") : s.tables ? h("span", { class: "db-node-meta" }, String(s.tables.length)) : null,
        ),
      );
      if (!open) continue;
      if (s.error) out.push(h("div", { class: "db-tree-note bad lvl1" }, s.error));
      for (const t of hits) {
        const k = `${s.name}\u0000${t.name}`;
        const tOpen = openTables.has(k);
        const meta = [t.rows !== null && t.rows >= 0 ? `~${compactCount(t.rows)}` : "", t.bytes !== null ? bytes(t.bytes, 0) : ""].filter(Boolean).join(" · ");
        out.push(
          h(
            "div",
            {
              class: `db-node table kind-${t.kind.replace(/\s+/g, "-")}`,
              role: "treeitem",
              "aria-expanded": String(tOpen),
              tabindex: 0,
              title: `${t.name} (${t.kind})${t.comment ? `\n${t.comment}` : ""}${meta ? `\n${meta}` : ""}\nDouble-click to open its data`,
              "data-context": "",
              onClick: () => {
                if (openTables.has(k)) openTables.delete(k);
                else {
                  openTables.add(k);
                  if (!columnCache.has(k)) {
                    void loadColumns(s.name, t.name)
                      .then(() => {
                        paintTree();
                        updateCompletion();
                      })
                      .catch((e) => fail(e));
                  }
                }
                paintTree();
              },
              onDblclick: (e: MouseEvent) => {
                e.preventDefault();
                runText(selectSql(engine, s.name, t.name, limit), `${t.name}: data`);
              },
              onContextmenu: (e: MouseEvent) => tableMenu(e, s.name, t),
            },
            h("span", { class: `db-caret${tOpen ? " open" : ""}` }, "▸"),
            icon(t.kind === "table" ? "table" : t.kind === "sequence" ? "dots" : "file", 13),
            h("span", { class: "db-node-name" }, t.name),
            t.kind !== "table" ? h("span", { class: "db-node-kind" }, t.kind === "materialized view" ? "mview" : t.kind === "foreign table" ? "foreign" : t.kind) : null,
            meta ? h("span", { class: "db-node-meta" }, meta) : null,
          ),
        );
        if (!tOpen) continue;
        const cols = columnCache.get(k);
        if (!cols) {
          out.push(h("div", { class: "db-tree-note dim lvl2" }, "…"));
          continue;
        }
        for (const c of cols) {
          out.push(
            h(
              "div",
              {
                class: "db-node column",
                role: "treeitem",
                tabindex: 0,
                title: `${c.name} ${c.data_type}${c.nullable ? "" : " NOT NULL"}${c.default !== null ? ` DEFAULT ${c.default}` : ""}${c.primary_key ? "\nprimary key" : ""}\nDouble-click to insert`,
                onDblclick: () => editor?.insert(qualifiedColumn(c.name)),
              },
              h("span", { class: "db-key" }, c.primary_key ? "⚿" : ""),
              h("span", { class: "db-node-name" }, c.name),
              h("span", { class: "db-node-type" }, `${c.data_type}${c.nullable ? "" : " ·nn"}`),
            ),
          );
        }
      }
    }
    tree.replaceChildren(...(out.length ? out : [h("div", { class: "db-tree-note dim" }, q ? `Nothing matches "${treeQuery}" in the loaded schemas.` : "No schemas visible to this user.")]));
  };

  const qualifiedColumn = (name: string) => qualified(engine, null, name);

  const switchDatabase = async (name: string) => {
    if (session === null || !name || name === info?.database) return;
    if (running || inTx) {
      toast(inTx ? "Commit or roll back the open transaction first" : "Wait for the running statement", "warn");
      paintDbSel();
      return;
    }
    try {
      info = await api.dbUse(session, name);
      log("info", `Switched to database ${info.database}`);
      openTables.clear();
      paintState();
      await loadCatalog();
    } catch (e) {
      fail(e, "Could not switch database");
      paintDbSel();
    }
  };

  dbSel.addEventListener("change", () => void switchDatabase(dbSel.value));
  treeSearch.addEventListener("input", () => {
    treeQuery = treeSearch.value;
    paintTree();
  });
  treeRefresh.addEventListener("click", () => void loadCatalog());
  treeBtn.addEventListener("click", () => {
    sideOpen = !sideOpen;
    applyLayout();
  });
  overlay.addEventListener("click", () => {
    sideOpen = false;
    applyLayout();
  });

  // ------------------------------------------------------------------ running

  const confirmRun = (reasons: { index: number; preview: string; why: string }[]): Promise<boolean> =>
    new Promise((resolve) => {
      let answered = false;
      const prod = profile.tone === "production";
      modal({
        title: prod ? `Run on production: ${profile.label}?` : "Run these statements?",
        wide: true,
        body: h(
          "div",
          { class: "stack" },
          prod ? h("div", { class: "alert danger" }, icon("warn", 15), h("span", null, `${profile.label} is marked as production.${manual ? " Manual commit is on: you can still roll back before committing." : " Auto-commit is on: each change is permanent once it runs."}`)) : null,
          h(
            "div",
            { class: "db-reasons" },
            reasons.map((r) => h("div", { class: "db-reason" }, h("code", null, r.preview), h("span", { class: "bad" }, r.why))),
          ),
        ),
        onClose: () => {
          if (!answered) resolve(false);
        },
        actions: [
          { label: "Cancel", kind: "ghost", run: () => undefined },
          {
            label: prod ? "Run on production" : "Run",
            kind: "danger",
            run: () => {
              answered = true;
              resolve(true);
            },
          },
        ],
      });
    });

  const outcomeLines = (o: DbOutcome): string[] => {
    const lines: string[] = [];
    for (const s of o.sets) {
      if (s.columns.length) lines.push(`${plural(s.rows.length, "row")}${s.more ? `, cut off at the ${limit.toLocaleString("en-US")}-row limit` : ""}`);
      else if (s.info) lines.push(s.info);
      else if (s.count !== null) lines.push(`${plural(s.count, "row")} affected`);
    }
    for (const n of o.notices) lines.push(n);
    if (o.reconnected) lines.push("The connection had dropped and was reopened first.");
    return lines;
  };

  const handle = (ctx: RunCtx, ev: DbRunEvent) => {
    const st = ctx.statements;
    switch (ev.kind) {
      case "running": {
        const s = st[ev.index];
        runState.textContent = st.length > 1 ? `running ${ev.index + 1} of ${st.length}…` : "running…";
        if (s && ctx.fromEditor && doc === ctx.doc) editor?.flash(s.from, s.to);
        break;
      }
      case "result": {
        const o = ev.outcome;
        const s = st[ev.index] ?? null;
        inTx = o.in_transaction;
        const text = s ? ctx.text.slice(s.from, s.to) : ctx.text;
        o.sets.forEach((set) => {
          if (!set.columns.length) return;
          if (ctx.replace) {
            ctx.replace.set = set;
            ctx.replace.ms = o.ms;
            ctx.replace.el = null;
            ctx.replace.grid?.destroy();
            ctx.replace.grid = null;
            ctx.replace.chart?.destroy();
            ctx.replace.chart = null;
            return;
          }
          ctx.fresh.push({ title: "", set, stmt: s, text, index: ev.index, ms: o.ms, mode: "grid", el: null, grid: null, chart: null, spec: null, refresh: null });
        });
        const head = s?.preview ?? "statement";
        if (o.error) {
          ctx.failed = true;
          const e = o.error;
          const lines = [e.message, ...(e.detail ? [`detail: ${e.detail}`] : []), ...(e.hint ? [`hint: ${e.hint}`] : []), ...(e.code ? [`code ${e.code}`] : []), ...o.notices];
          log("err", head, lines, { errorAt: ctx.fromEditor ? o.error_at : null, ms: o.ms });
          if (o.error_at !== null && ctx.fromEditor && doc === ctx.doc) editor?.markError(o.error_at);
          ctx.summary.push(`error: ${e.message}`);
        } else {
          const lines = outcomeLines(o);
          log("ok", head, lines, { ms: o.ms });
          ctx.summary.push(lines[0] ?? "done");
        }
        break;
      }
      case "failed":
        ctx.failed = true;
        log("err", st[ev.index]?.preview ?? "statement", [ev.error]);
        ctx.summary.push(`error: ${ev.error}`);
        break;
      case "done": {
        running = false;
        cancelling = false;
        lastFailed = ctx.failed || ev.cancelled;
        inTx = ev.in_transaction;
        if (ev.info) {
          const changed = ev.info.database !== info?.database || ev.info.schema !== info?.schema;
          info = ev.info;
          if (changed) void loadCatalog();
        }
        if (ev.began) log("warn", "Manual commit: a transaction was opened before the first change.", ["Nothing is permanent until you commit. Roll back to undo it all."]);
        if (ev.cancelled) log("warn", "Cancelled", ev.skipped ? [`${plural(ev.skipped, "statement")} did not run.`] : []);
        else if (ev.skipped) log("warn", `Stopped after an error; ${plural(ev.skipped, "statement")} did not run.`);
        if (ctx.statements.length > 1) log("info", `Ran ${ev.ran} of ${plural(ctx.statements.length, "statement")} in ${elapsed(ev.ms)}`);
        runState.textContent = ev.cancelled ? "cancelled" : ctx.failed ? "failed" : `done in ${elapsed(ev.ms)}`;
        if (!ctx.quiet) {
          const list = history();
          list.unshift({ at: Date.now(), text: ctx.text.length > MAX_HISTORY_TEXT ? ctx.text.slice(0, MAX_HISTORY_TEXT) : ctx.text, ok: !ctx.failed && !ev.cancelled, ms: ev.ms, summary: ctx.summary.slice(0, 3).join("; ") });
          if (list.length > MAX_HISTORY) list.length = MAX_HISTORY;
        }
        if (ctx.replace) {
          const i = results.indexOf(ctx.replace);
          if (i >= 0) active = i;
        } else if (!ctx.quiet) {
          for (const r of results) {
            r.grid?.destroy();
            r.chart?.destroy();
          }
          results = ctx.fresh;
          results.forEach((r, i) => {
            r.title = `${ctx.explain ? "plan" : "result"}${results.length > 1 ? ` ${i + 1}` : ""}`;
          });
          active = results.length && !ctx.failed ? 0 : "messages";
        } else if (ctx.failed) active = "messages";
        current = null;
        paintState();
        paintResults();
        break;
      }
    }
  };

  const execute = async (
    text: string,
    scope: DbScope,
    o: { fromEditor: boolean; explain?: boolean; quiet?: boolean; replace?: ResultView; limit?: number; label?: string },
  ): Promise<void> => {
    if (running) {
      toast("A statement is still running. Cancel it or wait.", "warn");
      return;
    }
    if (!(await ensureSession()) || session === null) return;
    if (o.fromEditor) editor?.clearMarks();
    let confirmed = false;
    for (let attempt = 0; attempt < 3; attempt++) {
      const ctx: RunCtx = {
        text,
        fromEditor: o.fromEditor,
        doc,
        quiet: !!o.quiet,
        explain: !!o.explain,
        replace: o.replace ?? null,
        statements: [],
        fresh: [],
        failed: false,
        started: Date.now(),
        ready: false,
        queue: [],
        summary: [],
      };
      const feed = new Channel<DbRunEvent>();
      feed.onmessage = (ev) => {
        if (disposed || current !== ctx) return;
        if (!ctx.ready) ctx.queue.push(ev);
        else handle(ctx, ev);
      };
      current = ctx;
      running = true;
      paintState();
      const sid = session;
      if (sid === null) {
        current = null;
        running = false;
        paintState();
        return;
      }
      let reply;
      try {
        reply = await api.dbRun(sid, text, scope, { limit: o.limit ?? limit, stopOnError, confirmed, explain: !!o.explain, manual: manual && !o.quiet }, feed);
      } catch (e) {
        current = null;
        running = false;
        if (errCode(e) === "not_found" && session === sid) {
          // The backend no longer knows this connection (closed elsewhere); open a new one.
          session = null;
          state = "idle";
          paintState();
          if (await ensureSession()) continue;
          return;
        }
        paintState();
        log("err", o.label ?? "Nothing ran", [errText(e)]);
        if (active !== "messages") {
          active = "messages";
          paintResults();
        }
        toast(errText(e), "error", 6000);
        return;
      }
      if (reply.kind === "confirm") {
        current = null;
        running = false;
        paintState();
        if (!(await confirmRun(reply.reasons))) {
          log("info", "Nothing ran: the run was not confirmed.");
          return;
        }
        confirmed = true;
        if (session === null) return;
        continue;
      }
      ctx.statements = reply.statements;
      ctx.ready = true;
      if (o.label) log("info", o.label, [text.length > 300 ? `${text.slice(0, 300)}…` : text]);
      for (const ev of ctx.queue.splice(0)) handle(ctx, ev);
      return;
    }
  };

  const run = async (mode: "statement" | "all" | "explain") => {
    const e = editor;
    if (!e) {
      toast("The editor is still loading", "info", 2000);
      return;
    }
    const text = e.text();
    if (!text.trim()) {
      toast("Write a statement first", "warn");
      e.focus();
      return;
    }
    const sel = e.selection();
    const scope: DbScope = sel.from !== sel.to ? { kind: "range", from: sel.from, to: sel.to } : mode === "all" ? { kind: "all" } : { kind: "cursor", at: e.cursor() };
    await execute(text, scope, { fromEditor: true, explain: mode === "explain" });
  };

  runBtn.addEventListener("click", () => void run("statement"));
  allBtn.addEventListener("click", () => void run("all"));
  explainBtn.addEventListener("click", () => void run("explain"));
  cancelBtn.addEventListener("click", () => {
    if (session === null || !running || cancelling) return;
    cancelling = true;
    paintState();
    runState.textContent = "cancelling…";
    void api.dbCancel(session).catch((e) => {
      cancelling = false;
      paintState();
      fail(e, "Cancel");
    });
  });
  commitBtn.addEventListener("click", () => void execute("COMMIT", { kind: "all" }, { fromEditor: false, quiet: true }));
  rollbackBtn.addEventListener("click", () => void execute("ROLLBACK", { kind: "all" }, { fromEditor: false, quiet: true }));
  autoBtn.addEventListener("click", () => {
    manual = !manual;
    paintState();
    toast(manual ? "Manual commit: changes wait for Commit" : "Auto-commit: changes are permanent as they run", "info", 3000);
  });
  limitSel.addEventListener("change", () => {
    limit = Number(limitSel.value) || 1000;
  });

  // ------------------------------------------------------------------ saved scripts

  const save = async (as: boolean) => {
    const text = editor?.text() ?? "";
    if (!text.trim()) {
      toast("The editor is empty", "warn");
      return;
    }
    try {
      if (script && !as) {
        script = await api.dbScriptSave(script.id, script.label, script.database, text);
      } else {
        const first = text.trim().split("\n")[0]?.replace(/^--\s*/, "").slice(0, 60) ?? "";
        const name = await askText(as ? "Save as a new script" : "Save script", "Name", { value: first.startsWith("SELECT") || first.length < 3 ? `${profile.label} ${fileStamp()}` : first, confirm: "Save", hint: "Saved encrypted in the vault, for this connection." });
        if (name === null) return;
        if (!name.trim()) {
          toast("A name is required", "warn");
          return;
        }
        script = await api.dbScriptSave(null, name.trim(), profile.id, text);
      }
      savedDoc = doc;
      await refreshDbScripts();
      paintState();
      toast(`Saved ${script.label}`, "ok", 2000);
    } catch (e) {
      fail(e, "Could not save the script");
    }
  };

  const load = async (s: DbScript) => {
    const e = editor;
    if (!e) return;
    if (doc !== savedDoc && e.text().trim() && e.text() !== s.body) {
      if (!(await confirmBox("Replace the editor?", `The editor has unsaved changes. Open "${s.label}" in their place?`, { confirm: "Open" }))) return;
    }
    script = s;
    e.setText(s.body);
    savedDoc = doc;
    paintState();
    e.focus();
  };

  saveBtn.addEventListener("click", () => void save(false));
  scriptsBtn.addEventListener("click", (e) => {
    const mine = dbScripts.get().filter((s) => s.database === profile.id || s.database === null);
    const items: (MenuItem | null)[] = [
      { label: script ? `Save ${script.label}` : "Save", icon: "save", hint: "Ctrl+S", run: () => void save(false) },
      { label: "Save as new", icon: "plus", run: () => void save(true) },
      { label: "History", icon: "refresh", run: () => {
          active = "history";
          paintResults();
        } },
      null,
      ...(mine.length
        ? mine.slice(0, 24).map((s) => ({ label: s.label, icon: "file", hint: s.database ? "" : "any", run: () => void load(s) }))
        : [{ label: "No saved scripts yet", icon: "file", disabled: true, run: () => undefined }]),
    ];
    contextMenu(...menuPoint(e), items);
  });

  // ------------------------------------------------------------------ results

  const exportBase = (r: ResultView) => fileSafe(`${profile.label}-${sourceTable(r.text)?.replace(/["`]/g, "") ?? r.title}-${fileStamp()}`);

  const reportSubtitle = () =>
    `${profile.label} · ${info ? `${shortVersion(info)} · database ${info.database}` : engineName(engine)} · ${new Date().toLocaleString()}`;

  const exportMenu = (e: MouseEvent, r: ResultView) => {
    const rows = r.grid?.rows() ?? r.set.rows;
    const n = rows.length;
    const filtered = n !== r.set.rows.length;
    const scope = filtered ? `${plural(n, "row")} as filtered` : plural(n, "row");
    const table = sourceTable(r.text) ?? "table_name";
    const part = (): ReportPart => ({ title: r.text.length > 160 ? `${r.text.slice(0, 159)}…` : r.text, set: r.set, rows, note: r.set.more ? `Cut off at the row limit; the query has more rows.` : undefined });
    contextMenu(...menuPoint(e), [
      { label: `CSV · ${scope}`, icon: "download", run: () => void saveText("Export as CSV", exportBase(r), "csv", toCsv(r.set, rows)) },
      { label: "Tab-separated", icon: "download", run: () => void saveText("Export as TSV", exportBase(r), "tsv", `${toTsv(r.set, rows)}\n`) },
      { label: "JSON", icon: "download", run: () => void saveText("Export as JSON", exportBase(r), "json", toJson(r.set, rows)) },
      { label: "Markdown table", icon: "download", run: () => void saveText("Export as Markdown", exportBase(r), "md", toMarkdown(r.set, rows)) },
      { label: "SQL INSERT statements", icon: "download", run: () => void saveText("Export as SQL", exportBase(r), "sql", toInserts(engine, table, r.set, rows)) },
      { label: "HTML report", icon: "download", run: () => void saveText("Save report", exportBase(r), "html", toHtml(`${profile.label}: ${r.title}`, reportSubtitle(), [part()])) },
      ...(results.length > 1
        ? [{ label: `HTML report of all ${results.length} results`, icon: "download", run: () => void saveText("Save report", fileSafe(`${profile.label}-report-${fileStamp()}`), "html", toHtml(`${profile.label}: report`, reportSubtitle(), results.map((x) => ({ title: x.text.length > 160 ? `${x.text.slice(0, 159)}…` : x.text, set: x.set, rows: x.grid?.rows() ?? x.set.rows })))) }]
        : []),
      null,
      { label: "Copy as Markdown", icon: "copy", run: () => void copyText(toMarkdown(r.set, rows), "Copied as Markdown") },
      { label: "Copy as CSV", icon: "copy", run: () => void copyText(toCsv(r.set, rows), "Copied as CSV") },
      { label: "Copy as JSON", icon: "copy", run: () => void copyText(toJson(r.set, rows), "Copied as JSON") },
    ]);
  };

  const statsView = (r: ResultView): HTMLElement => {
    const rows = r.grid?.rows() ?? r.set.rows;
    const stats = columnStats(r.set, rows);
    const fmt = (v: number | null) => (v === null ? "" : Number.isInteger(v) ? v.toLocaleString("en-US") : v.toLocaleString("en-US", { maximumFractionDigits: 4 }));
    const cut = (v: string | null) => (v === null ? "" : v.length > 40 ? `${v.slice(0, 39)}…` : v);
    return h(
      "div",
      { class: "db-stats" },
      h("p", { class: "dim" }, `Summary of ${plural(rows.length, "row")}${rows.length !== r.set.rows.length ? " (as filtered)" : ""}${r.set.more ? "; the query had more rows than the limit fetched" : ""}.`),
      h(
        "table",
        { class: "db-stats-table" },
        h("thead", null, h("tr", null, ...["column", "type", "values", "empty", "distinct", "min", "max", "average", "sum", "most common"].map((x) => h("th", null, x)))),
        h(
          "tbody",
          null,
          ...stats.map((s) =>
            h(
              "tr",
              null,
              h("td", { class: "name" }, s.name),
              h("td", { class: "dim" }, s.type),
              h("td", { class: "n" }, fmt(s.count - s.nulls)),
              h("td", { class: `n${s.nulls ? " warnish" : ""}` }, fmt(s.nulls)),
              h("td", { class: "n" }, `${fmt(s.distinct)}${s.distinctCapped ? "+" : ""}`),
              h("td", { class: s.numeric ? "n" : "" }, cut(s.min)),
              h("td", { class: s.numeric ? "n" : "" }, cut(s.max)),
              h("td", { class: "n" }, fmt(s.avg)),
              h("td", { class: "n" }, fmt(s.sum)),
              h("td", { class: "top" }, s.top.map((t) => `${cut(t.value)} ×${t.n}`).join(", ")),
            ),
          ),
        ),
      ),
    );
  };

  const chartControls = (r: ResultView, redraw: () => void): HTMLElement => {
    const spec = r.spec as ChartSpec;
    const xSel = select([{ value: "-1", label: "row number" }, ...r.set.columns.map((c, i) => ({ value: String(i), label: c.name }))], String(spec.x), { class: "input db-chart-x", "aria-label": "Label column" });
    xSel.addEventListener("change", () => {
      spec.x = Number(xSel.value);
      redraw();
    });
    const kind = segmented<ChartKind>(
      [
        { value: "bar", label: "columns" },
        { value: "line", label: "lines" },
      ],
      spec.kind,
      (v) => {
        spec.kind = v;
        redraw();
      },
    );
    const ys = h(
      "div",
      { class: "db-chart-ys" },
      ...r.set.columns.flatMap((c, i) =>
        c.numeric
          ? [
              h(
                "label",
                { class: "chip db-chart-y" },
                (() => {
                  const cb = h("input", { type: "checkbox", checked: spec.ys.includes(i) }) as HTMLInputElement;
                  cb.addEventListener("change", () => {
                    if (cb.checked) {
                      if (spec.ys.length >= MAX_SERIES) {
                        cb.checked = false;
                        toast(`At most ${MAX_SERIES} series fit one chart`, "warn");
                        return;
                      }
                      spec.ys = [...spec.ys, i].sort((a, b) => a - b);
                    } else spec.ys = spec.ys.filter((x) => x !== i);
                    redraw();
                  });
                  return cb;
                })(),
                c.name,
              ),
            ]
          : [],
      ),
    );
    return h("div", { class: "db-chart-bar" }, kind, h("span", { class: "dim" }, "labels"), xSel, h("span", { class: "dim" }, "values"), ys);
  };

  const resultEl = (r: ResultView): HTMLElement => {
    const filter = input({ placeholder: "filter rows", "aria-label": "Filter rows", class: "input db-filter" });
    const chips = h("div", { class: "db-chips" });
    const content = h("div", { class: "db-rcontent" });
    const exportBtn = btn("export", { icon: "download", small: true, title: "Save or copy these rows", onClick: (e: MouseEvent) => exportMenu(e, r) });
    const grid = createGrid({
      set: r.set,
      engine,
      table: sourceTable(r.text),
      onChange: () => {
        paintChips();
        paintFoot();
        if (r.mode !== "grid") paintMode();
      },
    });
    r.grid = grid;
    const paintChips = () => {
      chips.replaceChildren(
        ...grid.filters().map((f) =>
          filterChip(`${r.set.columns[f.col]?.name ?? "?"} ${f.not ? "≠" : "="} ${f.value === null ? "NULL" : f.value.length > 18 ? `${f.value.slice(0, 17)}…` : f.value}`, () => grid.removeFilter(f.col)),
        ),
      );
    };
    const paintMode = () => {
      if (r.mode === "grid") {
        content.replaceChildren(grid.el);
        requestAnimationFrame(() => grid.layout());
        return;
      }
      if (r.mode === "stats") {
        content.replaceChildren(statsView(r));
        return;
      }
      r.spec ??= defaultSpec(r.set) ?? { kind: "bar", x: -1, ys: [] };
      r.chart ??= createChart();
      const chart = r.chart;
      const redraw = () => chart.update(r.set, grid.rows(), r.spec as ChartSpec);
      content.replaceChildren(h("div", { class: "db-chart" }, chartControls(r, redraw), chart.el));
      requestAnimationFrame(redraw);
    };
    const modes = segmented(
      [
        { value: "grid" as const, label: "grid" },
        { value: "chart" as const, label: "chart" },
        { value: "stats" as const, label: "stats" },
      ],
      r.mode,
      (v) => {
        r.mode = v;
        paintMode();
      },
    );
    filter.addEventListener("input", () => grid.setQuery(filter.value));
    filter.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && filter.value) {
        e.stopPropagation();
        filter.value = "";
        grid.setQuery("");
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        grid.focus();
      }
    });
    r.refresh = () => {
      paintChips();
      paintMode();
    };
    paintChips();
    paintMode();
    return h(
      "div",
      { class: "db-rview" },
      h("div", { class: "db-rbar" }, h("div", { class: "search db-rsearch" }, h("span", { class: "prompt" }, "/"), filter), chips, h("span", { class: "spacer" }), modes, exportBtn),
      content,
    );
  };

  const paintFoot = () => {
    if (typeof active !== "number") {
      const errs = messages.filter((m) => m.kind === "err").length;
      rfoot.replaceChildren(
        h("span", { class: "dim" }, active === "messages" ? `${plural(messages.length, "message")}${errs ? `, ${errs} error${errs === 1 ? "" : "s"}` : ""}` : `${plural(history().length, "run")} this session · not saved to disk`),
        h("span", { class: "spacer" }),
        active !== "messages" || !messages.length
          ? ""
          : btn("clear", {
              small: true,
              ghost: true,
              onClick: () => {
                messages.length = 0;
                paintResults();
              },
            })
      );
      return;
    }
    const r = results[active];
    if (!r) {
      rfoot.replaceChildren();
      return;
    }
    const shown = r.grid?.rows().length ?? r.set.rows.length;
    const total = r.set.rows.length;
    const canFetch = r.set.more && r.stmt?.kind === "query" && limit < 100_000;
    rfoot.replaceChildren(
      h("span", null, h("b", null, shown === total ? plural(total, "row") : `${shown.toLocaleString("en-US")} of ${plural(total, "row")}`), r.set.more ? h("span", { class: "warnish" }, " · more on the server") : null),
      h("span", { class: "dim" }, ` · ${elapsed(r.ms)} · ${plural(r.set.columns.length, "column")}`),
      h("span", { class: "spacer" }),
      !canFetch
        ? ""
        : btn("fetch up to 100,000", {
            small: true,
            title: "Run this statement again with the highest row limit",
            onClick: () => void execute(r.text, { kind: "all" }, { fromEditor: false, quiet: true, replace: r, limit: 100_000, label: "Fetching more rows" }),
          }),
    );
  };

  const messagesEl = (): HTMLElement => {
    if (!messages.length) return h("div", { class: "db-empty dim" }, "Results and messages of each run appear here. Ctrl+Enter runs the statement under the cursor.");
    const list = h(
      "div",
      { class: "db-msgs" },
      ...messages
        .slice()
        .reverse()
        .map((m) =>
          h(
            "div",
            { class: `db-msg ${m.kind}` },
            h("span", { class: "db-msg-g" }, m.kind === "ok" ? "✓" : m.kind === "err" ? "✗" : m.kind === "warn" ? "!" : "·"),
            h(
              "div",
              { class: "grow" },
              h("div", { class: "db-msg-title" }, m.title, m.ms !== null ? h("span", { class: "dim" }, ` · ${elapsed(m.ms)}`) : null),
              ...m.lines.map((l) => h("div", { class: "db-msg-line" }, l)),
              m.errorAt !== null ? btn("go to error", { small: true, ghost: true, onClick: () => editor?.goTo(m.errorAt as number) }) : null,
            ),
            h("span", { class: "dim db-msg-at" }, new Date(m.at).toLocaleTimeString()),
          ),
        ),
    );
    return list;
  };

  const historyEl = (): HTMLElement => {
    const list = history();
    if (!list.length) return h("div", { class: "db-empty dim" }, "Statements you run on this connection are listed here until Citadel closes. They are never written to disk; save a script to keep it.");
    return h(
      "div",
      { class: "db-msgs" },
      ...list.map((x) =>
        h(
          "div",
          { class: `db-msg ${x.ok ? "ok" : "err"}` },
          h("span", { class: "db-msg-g" }, x.ok ? "✓" : "✗"),
          h(
            "div",
            { class: "grow" },
            h("pre", { class: "db-hist-text" }, x.text.length > 600 ? `${x.text.slice(0, 600)}…` : x.text),
            h("div", { class: "dim" }, `${elapsed(x.ms)}${x.summary ? ` · ${x.summary}` : ""}`),
          ),
          h(
            "div",
            { class: "db-hist-acts" },
            h("span", { class: "dim db-msg-at" }, new Date(x.at).toLocaleTimeString()),
            btn("insert", { small: true, ghost: true, title: "Insert at the cursor", onClick: () => editor?.insert(x.text) }),
            btn("", { icon: "copy", small: true, ghost: true, title: "Copy", onClick: () => void copyText(x.text, "Copied") }),
          ),
        ),
      ),
    );
  };

  const paintTabs = () => {
    const tabBtn = (id: number | "messages" | "history", label: string, extra?: HTMLElement | null) =>
      h(
        "button",
        {
          type: "button",
          role: "tab",
          class: `db-rtab${active === id ? " on" : ""}`,
          "aria-selected": String(active === id),
          onClick: () => {
            active = id;
            paintResults();
          },
        },
        label,
        extra ?? null,
      );
    const errs = messages.filter((m) => m.kind === "err").length;
    rtabs.replaceChildren(
      ...results.map((r, i) => tabBtn(i, r.title, h("span", { class: "n" }, `${r.set.rows.length.toLocaleString("en-US")}${r.set.more ? "+" : ""}`))),
      tabBtn("messages", "messages", errs ? h("span", { class: "n bad" }, String(errs)) : messages.length ? h("span", { class: "n" }, String(messages.length)) : null),
      tabBtn("history", "history"),
    );
  };

  const paintResults = () => {
    if (disposed) return;
    paintTabs();
    if (typeof active === "number") {
      const r = results[active];
      if (!r) {
        active = "messages";
        paintResults();
        return;
      }
      r.el ??= resultEl(r);
      rbody.replaceChildren(r.el);
      requestAnimationFrame(() => r.grid?.layout());
    } else rbody.replaceChildren(active === "messages" ? messagesEl() : historyEl());
    paintFoot();
  };

  // ------------------------------------------------------------------ splitters

  const drag = (bar: HTMLElement, onMove: (e: PointerEvent) => void) => {
    bar.addEventListener("pointerdown", (e) => {
      e.preventDefault();
      bar.setPointerCapture(e.pointerId);
      bar.classList.add("on");
      const move = (ev: PointerEvent) => onMove(ev);
      const up = () => {
        bar.classList.remove("on");
        bar.removeEventListener("pointermove", move);
        bar.removeEventListener("pointerup", up);
        bar.removeEventListener("pointercancel", up);
        for (const r of results) r.grid?.layout();
      };
      bar.addEventListener("pointermove", move);
      bar.addEventListener("pointerup", up);
      bar.addEventListener("pointercancel", up);
    });
  };
  drag(vsplit, (e) => {
    const r = body.getBoundingClientRect();
    sideWidth = Math.round(Math.max(160, Math.min(r.width * 0.6, e.clientX - r.left)));
    applyLayout();
  });
  drag(hsplit, (e) => {
    const r = main.getBoundingClientRect();
    editorShare = Math.max(0.12, Math.min(0.85, (e.clientY - r.top) / r.height));
    applyLayout();
  });

  // ------------------------------------------------------------------ tab

  paintState();
  paintTree();
  paintResults();
  if (!restored) void ensureSession();

  return {
    key,
    title: title(),
    icon: "database",
    el: root,
    tone: "idle",
    onShow() {
      editor?.view.requestMeasure();
      if (typeof active === "number") results[active]?.grid?.layout();
      if (restored) {
        restored = false;
        if (profile.password_stored) void ensureSession();
      }
      editor?.focus();
    },
    snapshot: () => ({ kind: "db", profile: profile.id }),
    beforeClose() {
      if (session === null || !inTx) return true;
      return (async () => {
        const choice = await new Promise<"commit" | "rollback" | null>((resolve) => {
          let answer: "commit" | "rollback" | null = null;
          modal({
            title: `Close ${profile.label}?`,
            body: h("p", null, "A transaction is open on this tab. Its changes are not visible to anyone else, and are lost unless you commit them."),
            onClose: () => resolve(answer),
            actions: [
              { label: "Keep open", kind: "ghost", run: () => undefined },
              { label: "Roll back and close", kind: "danger", run: () => void (answer = "rollback") },
              { label: "Commit and close", kind: "primary", run: () => void (answer = "commit") },
            ],
          });
        });
        if (choice === null || disposed) return false;
        await whenIdle();
        if (session === null || !inTx) return true;
        await execute(choice === "commit" ? "COMMIT" : "ROLLBACK", { kind: "all" }, { fromEditor: false, quiet: true });
        await whenIdle();
        if (lastFailed || inTx) {
          // Show what went wrong instead of closing over it.
          active = "messages";
          paintResults();
          toast(choice === "commit" ? "The commit did not succeed; the tab stays open." : "The rollback did not finish; the tab stays open.", "error", 6000);
          return false;
        }
        return true;
      })();
    },
    dispose() {
      disposed = true;
      if (session !== null) {
        if (inTx) toast(`${profile.label}: the open transaction was rolled back when its tab closed`, "warn", 5000);
        void api.dbClose(session).catch(() => undefined);
      }
      session = null;
      for (const r of results) {
        r.grid?.destroy();
        r.chart?.destroy();
      }
      editor?.destroy();
    },
  };
}

function compactCount(n: number): string {
  return n >= 1_000_000 ? `${(n / 1_000_000).toFixed(1)}M` : n >= 10_000 ? `${Math.round(n / 1000)}k` : n.toLocaleString("en-US");
}
