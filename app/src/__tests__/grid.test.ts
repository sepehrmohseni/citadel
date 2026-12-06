import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(), Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ readText: vi.fn(), writeText: vi.fn() }));

import type { DbResultSet } from "../api";

// jsdom has no layout, so no ResizeObserver either.
globalThis.ResizeObserver ??= class {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
} as unknown as typeof ResizeObserver;

const { createGrid } = await import("../grid");
const { createChart, defaultSpec } = await import("../chart");

const set: DbResultSet = {
  columns: [
    { name: "region", type_name: "text", numeric: false },
    { name: "total", type_name: "numeric", numeric: true },
    { name: "n", type_name: "int8", numeric: true },
  ],
  rows: [
    ["north", "200.5", "2"],
    ["south", "239.25", "2"],
    ["east", null, "1"],
  ],
  more: false,
  count: null,
  info: null,
};

const cells = (el: HTMLElement) => [...el.querySelectorAll(".dg-row")].map((r) => [...r.querySelectorAll(".dg-cell:not(.dg-gutter)")].map((c) => c.textContent).join(","));

describe("result grid", () => {
  it("builds, paints every row and filters them", () => {
    const changes: number[] = [];
    const grid = createGrid({ set, engine: "postgres", onChange: () => changes.push(1) });
    document.body.append(grid.el);
    grid.layout();
    expect(cells(grid.el)).toEqual(["north,200.5,2", "south,239.25,2", "east,NULL,1"]);
    grid.setQuery("SOUTH");
    expect(grid.rows()).toEqual([["south", "239.25", "2"]]);
    grid.setQuery("");
    expect(grid.rows()).toHaveLength(3);
    expect(changes.length).toBeGreaterThan(0);
    grid.destroy();
    grid.el.remove();
  });

  it("does not call onChange while it is being built", () => {
    // The query tab's handler reads the grid it is given to; calling it during construction would
    // touch the grid before it is assigned (a temporal-dead-zone ReferenceError).
    const seen: number[] = [];
    const grid = createGrid({ set, engine: "postgres", onChange: () => seen.push(grid.rows().length) });
    expect(seen).toEqual([]);
    grid.setQuery("north");
    expect(seen).toEqual([1]);
    grid.destroy();
  });

  it("shows why it is empty", () => {
    const grid = createGrid({ set: { ...set, rows: [] }, engine: "mysql" });
    document.body.append(grid.el);
    grid.layout();
    expect(grid.el.textContent).toContain("The query returned no rows.");
    grid.destroy();
    grid.el.remove();
  });
});

describe("result chart", () => {
  it("draws bars for the default spec", () => {
    const chart = createChart();
    document.body.append(chart.el);
    const spec = defaultSpec(set);
    expect(spec).not.toBeNull();
    if (spec) chart.update(set, set.rows, spec);
    expect(chart.el.querySelectorAll("svg rect, svg path").length).toBeGreaterThan(0);
    chart.destroy();
    chart.el.remove();
  });
});
