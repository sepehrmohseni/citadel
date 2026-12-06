import "./databases.css";
import { api, errCode, errText, type DbEngine, type DbProfile, type DbProfileInput, type DbScript, type DbTls, type Id, type Tone } from "../api";
import { ago, fuzzy, h, icon, kbd } from "../dom";
import { bindings, pretty } from "../keymap";
import { listTabs, onTabsChanged, type Page } from "../shell";
import { databases, dbScripts, hosts, refreshDatabases, refreshDbScripts } from "../store";
import { btn, confirmBox, contextMenu, empty, fail, field, input, menuPoint, modal, segmented, select, toast, toggle } from "../ui";
import { openDbTab } from "./dbtab";

export const ENGINES: { value: DbEngine; label: string; port: number }[] = [
  { value: "postgres", label: "PostgreSQL", port: 5432 },
  { value: "mysql", label: "MySQL / MariaDB", port: 3306 },
];

export const TONES: { value: Tone; label: string }[] = [
  { value: "plain", label: "none" },
  { value: "development", label: "development" },
  { value: "staging", label: "staging" },
  { value: "production", label: "production" },
];

export function engineName(e: DbEngine): string {
  return e === "mysql" ? "MySQL" : "PostgreSQL";
}

export function toneBadge(t: Tone): HTMLElement | null {
  if (t === "plain") return null;
  return h("span", { class: `badge tone-badge tone-${t}` }, t === "production" ? "PROD" : t === "staging" ? "STAGE" : "DEV");
}

export function routeText(p: DbProfile): string {
  const target = `${p.user}@${p.host}:${p.port}${p.database ? `/${p.database}` : ""}`;
  if (!p.via) return target;
  const via = hosts.get().find((x) => x.id === p.via);
  return `${target} via ${via ? via.label : "a deleted SSH host"}`;
}

function openCount(id: Id): number {
  return listTabs().filter((t) => t.key.startsWith(`db:${id}:`)).length;
}

/** The connection editor. Resolves with the saved profile, or null when cancelled. */
export function editConnection(p: DbProfile | null, copy = false): Promise<DbProfile | null> {
  return new Promise((resolve) => {
    let engine: DbEngine = p?.engine ?? "postgres";
    let tone: Tone = p?.tone ?? "plain";
    const label = input({ placeholder: "orders-db (production)", value: copy && p ? `${p.label} copy` : (p?.label ?? "") });
    const host = input({ placeholder: "127.0.0.1", value: p?.host ?? "127.0.0.1", "aria-label": "Server" });
    const port = input({ type: "number", min: 1, max: 65535, value: String(p?.port ?? 5432), "aria-label": "Port" });
    const user = input({ placeholder: "postgres", value: p?.user ?? "" });
    const stored = !!p?.password_stored;
    const password = input({ type: "password", placeholder: stored ? "saved in the vault (leave empty to keep)" : "password", autocomplete: "new-password" });
    let ask = !!p && !stored;
    const askToggle = toggle(ask, "Ask for the password on every connect", (v) => {
      ask = v;
      password.disabled = v;
      if (v) password.value = "";
    });
    password.disabled = ask;
    const database = input({ placeholder: "postgres", value: p?.database ?? "" });
    const via = select(
      [{ value: "", label: "Direct from this device" }, ...hosts.get().map((x) => ({ value: x.id, label: `Through SSH host ${x.label}` }))],
      p?.via ?? "",
    );
    if (p?.via && !hosts.get().some((x) => x.id === p.via)) {
      via.append(h("option", { value: p.via }, "Through a deleted SSH host (choose another)"));
      via.value = p.via;
    }
    const tls = select(
      [
        { value: "off", label: "Off (an SSH tunnel already encrypts)" },
        { value: "encrypt", label: "Encrypt, accept any certificate" },
        { value: "verify", label: "Encrypt and verify the certificate" },
      ],
      p?.tls ?? "off",
    );
    let readOnly = p?.read_only ?? false;
    const ro = toggle(readOnly, "Read-only: the server refuses changes, and Citadel will not send them", (v) => {
      readOnly = v;
    });
    const workspace = input({ placeholder: "optional group, such as a client or a project", value: p?.workspace ?? "" });
    const result = h("div", { class: "db-test", role: "status" });
    const viaHint = h("span", { class: "field-hint" });
    const syncVia = () => {
      viaHint.textContent = via.value
        ? "Citadel opens an SSH channel to the server address below as that host sees it; 127.0.0.1 means the host itself."
        : "Citadel connects from this device straight to the server address below.";
    };
    via.addEventListener("change", syncVia);
    syncVia();
    const engineSeg = segmented(
      ENGINES.map((e) => ({ value: e.value, label: e.label })),
      engine,
      (v) => {
        const before = ENGINES.find((e) => e.value === engine)?.port;
        engine = v;
        const now = ENGINES.find((e) => e.value === v)?.port ?? 5432;
        if (!port.value || Number(port.value) === before) port.value = String(now);
        user.placeholder = v === "mysql" ? "root" : "postgres";
        database.placeholder = v === "mysql" ? "none: pick one later" : "same as the user";
      },
    );
    database.placeholder = engine === "mysql" ? "none: pick one later" : "same as the user";
    user.placeholder = engine === "mysql" ? "root" : "postgres";
    const toneSeg = segmented(TONES, tone, (v) => {
      tone = v;
      toneHint.textContent = toneText(v);
    });
    toneSeg.classList.add("tone-seg");
    const toneHint = h("span", { class: "field-hint" }, toneText(tone));

    const build = (): DbProfileInput | null => {
      const n = Number(port.value);
      if (!label.value.trim()) {
        toast("Give the connection a name", "warn");
        label.focus();
        return null;
      }
      if (!host.value.trim()) {
        toast("The server address is required", "warn");
        host.focus();
        return null;
      }
      if (!Number.isInteger(n) || n < 1 || n > 65535) {
        toast("The port must be between 1 and 65535", "warn");
        port.focus();
        return null;
      }
      if (!user.value.trim()) {
        toast("The user is required", "warn");
        user.focus();
        return null;
      }
      return {
        id: copy ? null : (p?.id ?? null),
        label: label.value.trim(),
        engine,
        via: via.value || null,
        host: host.value.trim(),
        port: n,
        user: user.value.trim(),
        password: ask ? { kind: "ask" } : password.value ? { kind: "set", password: password.value } : copy && stored ? { kind: "ask" } : { kind: "keep" },
        database: database.value.trim() || null,
        tls: tls.value as DbTls,
        read_only: readOnly,
        tone,
        workspace: workspace.value.trim() || null,
      };
    };

    let done = false;
    const save = async (connect: boolean) => {
      const inp = build();
      if (!inp) return false;
      const saved = await api.dbProfileSave(inp);
      await refreshDatabases();
      done = true;
      resolve(saved);
      toast(p && !copy ? `Saved ${saved.label}` : `Added ${saved.label}`, "ok", 2200);
      if (connect) openDbTab(saved, ask || copy ? null : password.value || null);
      return true;
    };

    modal({
      title: p && !copy ? `Edit ${p.label}` : "New database connection",
      wide: true,
      onClose: () => {
        if (!done) resolve(null);
      },
      body: h(
        "form",
        { class: "stack db-form", onSubmit: (e: Event) => e.preventDefault() },
        field("Name", label),
        field("Engine", engineSeg),
        h("div", { class: "field" }, h("span", { class: "field-label" }, "Route"), via, viaHint),
        h("div", { class: "db-pair" }, field("Server", host), field("Port", port)),
        h("div", { class: "db-pair" }, field("User", user), field("Database", database)),
        field("Password", password, stored ? "A password is saved in the vault. Type a new one to replace it." : "Saved encrypted in the vault, like SSH passwords."),
        askToggle,
        field("Encryption (TLS)", tls),
        h("div", { class: "field" }, h("span", { class: "field-label" }, "Environment"), toneSeg, toneHint),
        ro,
        field("Workspace", workspace),
        result,
      ),
      actions: [
        { label: "Cancel", kind: "ghost", run: () => undefined },
        {
          label: "Test",
          keep: true,
          run: async () => {
            const inp = build();
            if (!inp) return false;
            result.className = "db-test busy";
            result.replaceChildren(h("span", { class: "dot warn pulse" }), "connecting…");
            try {
              const info = await api.dbTest(inp, password.value || null);
              result.className = "db-test ok";
              result.replaceChildren(icon("check", 14), h("span", null, `Connected: ${info.version.split(" ").slice(0, 2).join(" ")} · database ${info.database || "(none)"} · user ${info.user}${info.read_only ? " · read-only" : ""}`));
            } catch (e) {
              result.className = "db-test bad";
              const hint =
                errCode(e) === "db_password"
                  ? " Type the password above to test (it is only saved if you save)."
                  : errCode(e) === "db_tls"
                    ? " Try another encryption setting."
                    : "";
              result.replaceChildren(icon("warn", 14), h("span", null, `${errText(e)}${hint}`));
            }
            return false;
          },
        },
        { label: "Save", run: () => save(false) },
        { label: "Save and connect", kind: "primary", run: () => save(true) },
      ],
    });
  });
}

function toneText(t: Tone): string {
  switch (t) {
    case "production":
      return "Shown in red. Every change asks first, and scripts that change data start a transaction you commit yourself.";
    case "staging":
      return "Shown in orange.";
    case "development":
      return "Shown in green.";
    default:
      return "No colour.";
  }
}

async function removeConnection(p: DbProfile): Promise<void> {
  const open = openCount(p.id);
  const ok = await confirmBox(
    "Delete connection",
    `"${p.label}" will be removed from the vault${p.password_stored ? ", with its saved password" : ""}. Scripts saved for it stay, available to every connection.${open ? ` Its ${open} open tab${open === 1 ? " keeps" : "s keep"} working until closed.` : ""}`,
    { danger: true, confirm: "Delete" },
  );
  if (!ok) return;
  try {
    await api.dbProfileDelete(p.id);
    await Promise.all([refreshDatabases(), refreshDbScripts()]);
  } catch (e) {
    fail(e);
  }
}

function row(p: DbProfile): HTMLElement {
  const open = openCount(p.id);
  const menu = (e: MouseEvent) => {
    e.preventDefault();
    contextMenu(...menuPoint(e), [
      { label: "Connect", icon: "play", run: () => openDbTab(p) },
      { label: "New query tab", icon: "plus", run: () => openDbTab(p, null, true) },
      { label: "Edit", icon: "edit", run: () => void editConnection(p) },
      { label: "Duplicate", icon: "copy", run: () => void editConnection(p, true) },
      null,
      { label: "Delete", icon: "trash", danger: true, run: () => void removeConnection(p) },
    ]);
  };
  const viaMissing = !!p.via && !hosts.get().some((x) => x.id === p.via);
  return h(
    "div",
    { class: `list-row db-row tone-${p.tone}`, "data-context": "", onContextmenu: menu, onDblclick: () => openDbTab(p) },
    h("span", { class: `db-engine ${p.engine}` }, p.engine === "mysql" ? "MY" : "PG"),
    h(
      "div",
      { class: "grow" },
      h("div", { class: "title" }, p.label, " ", toneBadge(p.tone), p.read_only ? h("span", { class: "badge info" }, "read-only") : null, open ? h("span", { class: "badge ok" }, `${open} open`) : null),
      h("div", { class: `meta${viaMissing ? " bad" : ""}` }, routeText(p), p.tls !== "off" ? ` · TLS ${p.tls === "verify" ? "verified" : "on"}` : ""),
    ),
    h(
      "div",
      { class: "actions" },
      btn("", { icon: "edit", ghost: true, small: true, title: "Edit connection", onClick: () => void editConnection(p) }),
      btn("", { icon: "dots", ghost: true, small: true, title: "More", onClick: menu }),
      btn("connect", { icon: "play", small: true, primary: true, onClick: () => openDbTab(p) }),
    ),
  );
}

function scriptRow(s: DbScript): HTMLElement {
  const owner = s.database ? databases.get().find((d) => d.id === s.database) : null;
  const lines = s.body.replace(/\s+$/, "").split("\n").length;
  const openIn = (p: DbProfile) => openDbTab(p, null, true, s);
  return h(
    "div",
    { class: "list-row db-script" },
    icon("file", 15),
    h(
      "div",
      { class: "grow" },
      h("div", { class: "title" }, s.label),
      h("div", { class: "meta" }, `${owner ? owner.label : "any connection"} · ${lines} line${lines === 1 ? "" : "s"}${s.updated_ms ? ` · saved ${ago(s.updated_ms)}` : ""}`),
    ),
    h(
      "div",
      { class: "actions" },
      btn("open", {
        icon: "play",
        small: true,
        onClick: (e: MouseEvent) => {
          if (owner) return openIn(owner);
          const all = databases.get();
          if (!all.length) return toast("Add a connection first", "warn");
          contextMenu(
            ...menuPoint(e),
            all.map((p) => ({ label: p.label, icon: "play", run: () => openIn(p) })),
          );
        },
      }),
      btn("", {
        icon: "trash",
        ghost: true,
        small: true,
        title: "Delete script",
        onClick: async () => {
          if (!(await confirmBox("Delete script", `"${s.label}" will be removed from the vault.`, { danger: true, confirm: "Delete" }))) return;
          try {
            await api.dbScriptDelete(s.id);
            await refreshDbScripts();
          } catch (e) {
            fail(e);
          }
        },
      }),
    ),
  );
}

export function databasesPage(): Page {
  return {
    id: "databases",
    title: "Databases",
    icon: "database",
    render(root: HTMLElement) {
      let query = "";
      const search = input({ placeholder: "filter connections", "aria-label": "Filter connections" });
      const list = h("div");
      const scripts = h("div");
      const draw = () => {
        const all = databases
          .get()
          .map((p) => ({ p, s: fuzzy(query, `${p.label} ${p.host} ${p.user} ${p.database ?? ""} ${p.workspace ?? ""} ${p.tone} ${p.engine}`) }))
          .filter((x) => x.s >= 0)
          .sort((a, b) => (query ? b.s - a.s : a.p.label.localeCompare(b.p.label)))
          .map((x) => x.p);
        if (!databases.get().length) {
          list.replaceChildren(
            empty(
              "No database connections yet",
              "Query PostgreSQL, MySQL and MariaDB directly or through any of your SSH hosts, with no port forwarding to set up. Passwords are kept encrypted in the vault and sync with it.",
              btn("New connection", { icon: "plus", primary: true, onClick: () => void editConnection(null) }),
            ),
          );
        } else if (!all.length) {
          list.replaceChildren(h("div", { class: "muted db-none" }, `Nothing matches "${query}".`));
        } else {
          const groups = new Map<string, DbProfile[]>();
          for (const p of all) {
            const g = p.workspace ?? "";
            groups.set(g, [...(groups.get(g) ?? []), p]);
          }
          const keys = [...groups.keys()].sort((a, b) => (a === "" ? 1 : b === "" ? -1 : a.localeCompare(b)));
          list.replaceChildren(
            ...keys.flatMap((k) => [
              groups.size > 1 ? h("div", { class: "section-title" }, k || "other") : "",
              h("div", { class: "list" }, (groups.get(k) ?? []).map(row)),
            ]),
          );
        }
        const saved = dbScripts.get();
        scripts.replaceChildren(
          ...(saved.length
            ? [h("div", { class: "section-title" }, `saved scripts · ${saved.length}`), h("div", { class: "list" }, saved.map(scriptRow))]
            : []),
        );
      };
      search.addEventListener("input", () => {
        query = search.value;
        draw();
      });
      search.addEventListener("keydown", (e) => {
        if (e.key === "Enter") {
          const first = list.querySelector<HTMLElement>(".db-row");
          first?.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
        }
      });
      root.append(
        h(
          "div",
          { class: "page-inner" },
          h(
            "div",
            { class: "page-head" },
            h("div", null, h("h1", null, "Databases"), h("div", { class: "sub" }, "PostgreSQL, MySQL and MariaDB, direct or through an SSH host")),
            h("div", { class: "spacer" }),
            h("div", { class: "hints" }, h("span", null, kbd(...pretty(bindings("go.databases")[0] ?? "")), " open")),
            btn("New connection", { icon: "plus", primary: true, onClick: () => void editConnection(null) }),
          ),
          h("div", { class: "row db-search" }, h("div", { class: "search" }, h("span", { class: "prompt" }, "/"), search)),
          list,
          scripts,
        ),
      );
      const unsubs = [databases.subscribe(draw), dbScripts.subscribe(draw, false), hosts.subscribe(draw, false), onTabsChanged(draw)];
      void Promise.all([refreshDatabases(), refreshDbScripts()]).catch((e) => fail(e));
      return () => {
        for (const u of unsubs) u();
      };
    },
  };
}
