import { describe, expect, it } from "vitest";

import type { DbResultSet } from "../api";
import { defaultSpec, tickText } from "../chart";
import {
  columnStats,
  compareCells,
  ddlFromColumns,
  escapeHtml,
  healthCommand,
  healthIssues,
  ident,
  literal,
  parseHealth,
  prettyValue,
  qualified,
  toCsv,
  toHtml,
  toInserts,
  toJson,
  toMarkdown,
  toTsv,
  uniqueNames,
  uptimeText,
} from "../dbutil";

const set: DbResultSet = {
  columns: [
    { name: "id", type_name: "int8", numeric: true },
    { name: "name", type_name: "text", numeric: false },
    { name: "price", type_name: "numeric", numeric: true },
  ],
  rows: [
    ["1", "plain", "9.50"],
    ["2", 'with "quotes", commas\nand a line', null],
    ["12345678901234567890", "it's <b>", "0.1"],
  ],
  more: false,
  count: null,
  info: null,
};

describe("SQL text", () => {
  it("quotes names only when it must", () => {
    expect(ident("postgres", "users")).toBe("users");
    expect(ident("postgres", "Users")).toBe('"Users"');
    expect(ident("postgres", "order")).toBe('"order"');
    expect(ident("postgres", 'we"ird')).toBe('"we""ird"');
    expect(ident("mysql", "Users")).toBe("Users");
    expect(ident("mysql", "select")).toBe("`select`");
    expect(ident("mysql", "a`b")).toBe("`a``b`");
    expect(qualified("postgres", "public", "my table")).toBe('public."my table"');
  });

  it("writes literals that round-trip", () => {
    expect(literal("postgres", null, true)).toBe("NULL");
    expect(literal("postgres", "42", true)).toBe("42");
    expect(literal("postgres", "42", false)).toBe("'42'");
    expect(literal("postgres", "1; drop", true)).toBe("'1; drop'");
    expect(literal("postgres", "it's \\n", false)).toBe("'it''s \\n'");
    expect(literal("mysql", "it's \\n", false)).toBe("'it''s \\\\n'");
  });

  it("rebuilds a table definition from the catalog", () => {
    const ddl = ddlFromColumns("postgres", "public", "t", [
      { table: "t", name: "id", data_type: "bigint", nullable: false, default: "nextval('t_id_seq'::regclass)", primary_key: true },
      { table: "t", name: "note", data_type: "text", nullable: true, default: null, primary_key: false },
    ]);
    expect(ddl).toContain("CREATE TABLE public.t (");
    expect(ddl).toContain("id bigint NOT NULL DEFAULT nextval('t_id_seq'::regclass)");
    expect(ddl).toContain("PRIMARY KEY (id)");
  });
});

describe("exports", () => {
  it("writes RFC 4180 CSV", () => {
    const csv = toCsv(set);
    expect(csv.split("\r\n")[0]).toBe("id,name,price");
    expect(csv).toContain('2,"with ""quotes"", commas\nand a line",\r\n');
    expect(csv.endsWith("\r\n")).toBe(true);
  });

  it("keeps TSV on one line per row", () => {
    expect(toTsv(set).split("\n")).toHaveLength(4);
  });

  it("writes JSON numbers only when they survive", () => {
    const out = JSON.parse(toJson(set)) as Record<string, unknown>[];
    expect(out[0]).toEqual({ id: 1, name: "plain", price: "9.50" });
    expect(out[1]?.price).toBeNull();
    // Too big for a double: stays text rather than silently changing.
    expect(out[2]?.id).toBe("12345678901234567890");
    expect(out[2]?.price).toBe(0.1);
  });

  it("names duplicate columns apart", () => {
    expect(uniqueNames([{ name: "a", type_name: "", numeric: false }, { name: "a", type_name: "", numeric: false }, { name: "", type_name: "", numeric: false }])).toEqual(["a", "a_2", "column"]);
  });

  it("escapes Markdown tables", () => {
    const md = toMarkdown({ ...set, rows: [["1", "a|b", null]] });
    expect(md).toContain("| 1 | a\\|b | *NULL* |");
    expect(md.split("\n")[1]).toBe("| ---: | --- | ---: |");
  });

  it("batches INSERT statements", () => {
    const sql = toInserts("postgres", "public.items", set, set.rows, 2);
    expect(sql.match(/INSERT INTO/g)).toHaveLength(2);
    expect(sql).toContain("(1, 'plain', 9.50)");
    expect(sql).toContain("'it''s <b>'");
  });

  it("escapes every value in HTML reports and loads nothing from outside", () => {
    const html = toHtml("<title>", "sub", [{ title: "q", set }]);
    expect(html).not.toContain("<b>");
    expect(html).toContain("it&#39;s &lt;b&gt;");
    expect(html).toContain("&lt;title&gt;");
    expect(html).toContain("default-src 'none'");
    expect(html).not.toMatch(/<script|https?:\/\//);
    expect(escapeHtml(`"&'`)).toBe("&quot;&amp;&#39;");
  });
});

describe("statistics and sorting", () => {
  it("summarises columns", () => {
    const [id, name, price] = columnStats(set);
    expect(id?.min).toBe("1");
    expect(id?.max).toBe("12345678901234567890");
    expect(name?.nulls).toBe(0);
    expect(price?.nulls).toBe(1);
    expect(price?.sum).toBeCloseTo(9.6);
    expect(price?.avg).toBeCloseTo(4.8);
    expect(name?.distinct).toBe(3);
  });

  it("sorts numbers by value and NULL last", () => {
    const vals = ["10", null, "9", "-1"];
    expect([...vals].sort((a, b) => compareCells(a, b, true))).toEqual(["-1", "9", "10", null]);
    expect([...vals].sort((a, b) => compareCells(a, b, false))).toEqual(["-1", "10", "9", null]);
  });

  it("formats JSON values for reading", () => {
    expect(prettyValue('{"a":1}')).toBe('{\n  "a": 1\n}');
    expect(prettyValue("{not json")).toBe("{not json");
  });
});

describe("charts", () => {
  it("picks a label column and numeric values", () => {
    expect(defaultSpec(set)).toEqual({ kind: "bar", x: 1, ys: [0, 2] });
    expect(defaultSpec({ ...set, rows: [] })).toBeNull();
  });

  it("writes compact ticks on large axes only", () => {
    expect(tickText(2500, 5000)).toBe("2,500");
    expect(tickText(20000, 50000)).toBe("20K");
  });
});

describe("server health report", () => {
  it("parses the probe's output", () => {
    const x = parseHealth(
      ["name=web-1", "os=Debian GNU/Linux 13 (trixie)", "kernel=6.12.0", "arch=x86_64", "cpus=4", "uptime=93784.12", "load=5.20 1.00 0.50", "mem=8000000 400000", "swap=1000000 100000", "disk=100000 97000", "fullest=99 /var", "failed=2", "reboot=yes", "users=1", "noise without equals"].join("\n"),
    );
    expect(x.name).toBe("web-1");
    expect(x.uptimeSecs).toBe(93784);
    expect(uptimeText(x.uptimeSecs)).toBe("1d 2h");
    expect(x.memUsedPct).toBe(95);
    expect(x.diskUsedPct).toBe(97);
    expect(x.fullest).toEqual({ pct: 99, mount: "/var" });
    const issues = healthIssues(x).map((i) => `${i.level}:${i.text}`);
    expect(issues[0]?.startsWith("bad:")).toBe(true);
    expect(issues).toContain("bad:disk / 97%");
    expect(issues).toContain("bad:disk /var 99%");
    expect(issues).toContain("bad:memory 95%");
    expect(issues).toContain("warn:load 5.2 on 4 CPUs");
    expect(issues).toContain("bad:2 failed units");
    expect(issues).toContain("warn:reboot required");
  });

  it("copes with hosts that report little", () => {
    const x = parseHealth("name=tiny\n");
    expect(x.load).toBeNull();
    expect(x.memUsedPct).toBeNull();
    expect(healthIssues(x)).toEqual([]);
  });

  it("runs under sh and prints the keys it promises", async () => {
    // The app's tsconfig has no Node types, so the module is loaded by a name TS does not resolve.
    const name = "node:child_process";
    const { spawnSync } = (await import(/* @vite-ignore */ name)) as {
      spawnSync(cmd: string, args: string[], o: { encoding: "utf8"; timeout: number }): { status: number | null; stdout: string };
    };
    const r = spawnSync("/bin/sh", ["-c", healthCommand()], { encoding: "utf8", timeout: 15_000 });
    expect(r.status).toBe(0);
    const x = parseHealth(r.stdout);
    expect(x.name).not.toBe("");
    expect(x.kernel).not.toBe("");
    expect(x.cpus).toBeGreaterThan(0);
  });
});
