// A result grid that stays fast with 100,000 rows: only the rows and columns on screen exist in
// the DOM. Sort by clicking a header, filter by text or by a cell's value, select a block of
// cells with the mouse or the keyboard, copy it in several formats, open a value in full.

import type { DbEngine, DbResultSet } from "./api";
import { compareCells, literal, prettyValue, toCsv, toInserts, toJson, toMarkdown, toTsv } from "./dbutil";
import { h } from "./dom";
import { btn, contextMenu, copyText, menuPoint, modal, type MenuItem } from "./ui";

const ROW_H = 26;
const GUTTER = 56;
const OVERSCAN = 8;
const CHAR_W = 7.6;
const MAX_SHOWN = 240;

type Rows = (string | null)[][];

export interface GridOptions {
  set: DbResultSet;
  engine: DbEngine;
  /** The table the result comes from, when known, for "copy as INSERT". */
  table?: string;
  onChange?(): void;
}

export interface Grid {
  el: HTMLElement;
  setQuery(q: string): void;
  /** Rows after filtering and sorting, as shown. */
  rows(): Rows;
  filters(): { col: number; value: string | null; not: boolean }[];
  removeFilter(col: number): void;
  clearFilters(): void;
  focus(): void;
  layout(): void;
  destroy(): void;
}

interface Pos {
  r: number;
  c: number;
}

function shown(v: string): string {
  const one = v.length > MAX_SHOWN ? `${v.slice(0, MAX_SHOWN)}…` : v;
  return one.replace(/\r?\n/g, " ↵ ").replace(/\t/g, " ");
}

export function openValue(name: string, type: string, value: string | null): void {
  const text = value === null ? "" : prettyValue(value);
  const area = h("textarea", { class: "input mono dg-value", readonly: true, rows: 14, spellcheck: false }) as HTMLTextAreaElement;
  area.value = value === null ? "NULL" : text;
  modal({
    title: name || "Value",
    wide: true,
    body: h(
      "div",
      { class: "stack" },
      h("div", { class: "row dim" }, h("span", null, type || "value"), h("span", null, value === null ? "NULL" : `${value.length.toLocaleString("en-US")} characters`), text !== value && value !== null ? h("span", { class: "badge info" }, "JSON, formatted") : null),
      area,
    ),
    actions: [
      { label: "Close", kind: "ghost", run: () => undefined },
      { label: "Copy", kind: "primary", run: () => copyText(value ?? "", "Value copied") },
    ],
  });
}

export function createGrid(o: GridOptions): Grid {
  const { set, engine } = o;
  const cols = set.columns;
  const widths = cols.map((c, i) => {
    let longest = c.name.length + 3;
    const sample = Math.min(set.rows.length, 300);
    for (let r = 0; r < sample; r++) {
      const v = set.rows[r]?.[i];
      longest = Math.max(longest, v === null || v === undefined ? 4 : Math.min(v.length, 60));
    }
    return Math.round(Math.max(64, Math.min(440, longest * CHAR_W + 24)));
  });
  let lefts: number[] = [];
  let total = 0;
  const measure = () => {
    lefts = [];
    let x = GUTTER;
    for (const w of widths) {
      lefts.push(x);
      x += w;
    }
    total = x;
  };
  measure();

  let query = "";
  let sort: { col: number; dir: 1 | -1 } | null = null;
  let valueFilters: { col: number; value: string | null; not: boolean }[] = [];
  let order: number[] = set.rows.map((_, i) => i);
  let anchor: Pos | null = null;
  let head: Pos | null = null;
  let dragging = false;

  const el = h("div", { class: "dg", tabindex: 0, role: "grid", "aria-rowcount": String(set.rows.length), "aria-colcount": String(cols.length) });
  const scroll = h("div", { class: "dg-scroll" });
  const header = h("div", { class: "dg-head", role: "row" });
  const body = h("div", { class: "dg-body", role: "rowgroup" });
  const emptyNote = h("div", { class: "dg-empty dim" });
  scroll.append(header, body);
  el.append(scroll, emptyNote);

  // `notify` is off for the first pass: onChange is for changes made after the grid exists, and a
  // caller's handler may refer to the grid itself, which is not assigned while this runs.
  const recompute = (notify = true) => {
    const q = query.toLowerCase();
    let idx = set.rows.map((_, i) => i);
    if (valueFilters.length) {
      idx = idx.filter((i) => valueFilters.every((f) => ((set.rows[i]?.[f.col] ?? null) === f.value) !== f.not));
    }
    if (q) idx = idx.filter((i) => (set.rows[i] ?? []).some((v) => v !== null && v.toLowerCase().includes(q)));
    if (sort) {
      const { col, dir } = sort;
      const numeric = cols[col]?.numeric ?? false;
      idx.sort((a, b) => compareCells(set.rows[a]?.[col] ?? null, set.rows[b]?.[col] ?? null, numeric) * dir || a - b);
    }
    order = idx;
    anchor = head = null;
    emptyNote.textContent = order.length ? "" : set.rows.length ? "No rows match the filter." : "The query returned no rows.";
    emptyNote.hidden = order.length > 0;
    if (notify) o.onChange?.();
  };

  const renderHeader = () => {
    header.style.width = `${total}px`;
    header.replaceChildren(
      h("div", { class: "dg-hcell dg-gutter", style: { width: `${GUTTER}px` } }, "#"),
      ...cols.map((c, i) => {
        const resizer = h("span", { class: "dg-resize", title: "Drag to resize, double-click to fit" });
        resizer.addEventListener("mousedown", (e) => startResize(e, i));
        resizer.addEventListener("dblclick", (e) => {
          e.stopPropagation();
          autofit(i);
        });
        const arrow = sort?.col === i ? (sort.dir === 1 ? " ▲" : " ▼") : "";
        return h(
          "div",
          {
            class: `dg-hcell${c.numeric ? " num" : ""}${sort?.col === i ? " sorted" : ""}`,
            role: "columnheader",
            style: { left: `${lefts[i]}px`, width: `${widths[i]}px` },
            title: `${c.name}\n${c.type_name}\nClick to sort`,
            onClick: () => {
              sort = sort?.col !== i ? { col: i, dir: 1 } : sort.dir === 1 ? { col: i, dir: -1 } : null;
              recompute();
              renderHeader();
              paint(true);
            },
            onContextmenu: (e: MouseEvent) => {
              e.preventDefault();
              headerMenu(e, i);
            },
          },
          h("span", { class: "dg-hname" }, c.name || "?column?", arrow),
          h("span", { class: "dg-htype" }, c.type_name),
          resizer,
        );
      }),
    );
  };

  const startResize = (e: MouseEvent, i: number) => {
    e.preventDefault();
    e.stopPropagation();
    const x0 = e.clientX;
    const w0 = widths[i] ?? 100;
    const move = (ev: MouseEvent) => {
      widths[i] = Math.max(40, Math.min(1600, w0 + ev.clientX - x0));
      measure();
      renderHeader();
      paint(true);
    };
    const up = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
  };

  const autofit = (i: number) => {
    let longest = (cols[i]?.name.length ?? 4) + 3;
    for (const r of order.slice(0, 2000)) {
      const v = set.rows[r]?.[i];
      longest = Math.max(longest, v === null || v === undefined ? 4 : Math.min(v.length, 160));
    }
    widths[i] = Math.round(Math.max(48, Math.min(1200, longest * CHAR_W + 24)));
    measure();
    renderHeader();
    paint(true);
  };

  const inSel = (r: number, c: number): boolean => {
    if (!anchor || !head) return false;
    return r >= Math.min(anchor.r, head.r) && r <= Math.max(anchor.r, head.r) && c >= Math.min(anchor.c, head.c) && c <= Math.max(anchor.c, head.c);
  };

  let painted = "";
  const paint = (force = false) => {
    const top = scroll.scrollTop;
    const height = scroll.clientHeight || 400;
    const left = scroll.scrollLeft;
    const width = scroll.clientWidth || 800;
    const r0 = Math.max(0, Math.floor(top / ROW_H) - OVERSCAN);
    const r1 = Math.min(order.length, Math.ceil((top + height) / ROW_H) + OVERSCAN);
    let c0 = 0;
    while (c0 < cols.length - 1 && (lefts[c0 + 1] ?? total) < left) c0++;
    let c1 = c0;
    while (c1 < cols.length && (lefts[c1] ?? total) < left + width) c1++;
    c0 = Math.max(0, c0 - 2);
    c1 = Math.min(cols.length, c1 + 2);
    const key = `${r0}:${r1}:${c0}:${c1}`;
    if (!force && key === painted) return;
    painted = key;
    body.style.height = `${order.length * ROW_H}px`;
    body.style.width = `${total}px`;
    const frag = document.createDocumentFragment();
    for (let v = r0; v < r1; v++) {
      const ri = order[v] as number;
      const row = set.rows[ri] ?? [];
      const rowEl = h("div", { class: `dg-row${v % 2 ? " odd" : ""}`, role: "row", style: { top: `${v * ROW_H}px`, width: `${total}px` }, dataset: { r: String(v) } });
      rowEl.append(h("div", { class: "dg-cell dg-gutter", style: { width: `${GUTTER}px` } }, String(v + 1)));
      for (let c = c0; c < c1; c++) {
        const val = row[c] ?? null;
        const cls = ["dg-cell"];
        if (cols[c]?.numeric) cls.push("num");
        if (val === null) cls.push("null");
        if (inSel(v, c)) cls.push("sel");
        if (head && head.r === v && head.c === c) cls.push("active");
        rowEl.append(h("div", { class: cls.join(" "), role: "gridcell", style: { left: `${lefts[c]}px`, width: `${widths[c]}px` }, dataset: { c: String(c) } }, val === null ? "NULL" : shown(val)));
      }
      frag.append(rowEl);
    }
    body.replaceChildren(frag);
  };

  let raf = 0;
  scroll.addEventListener("scroll", () => {
    if (raf) return;
    raf = requestAnimationFrame(() => {
      raf = 0;
      paint();
    });
  });

  const cellAt = (e: MouseEvent): Pos | null => {
    const cell = (e.target as HTMLElement).closest<HTMLElement>(".dg-cell");
    const row = cell?.closest<HTMLElement>(".dg-row");
    if (!cell || !row) return null;
    const r = Number(row.dataset.r);
    const c = cell.classList.contains("dg-gutter") ? -1 : Number(cell.dataset.c);
    return Number.isFinite(r) ? { r, c } : null;
  };

  const select = (a: Pos, b: Pos) => {
    anchor = a;
    head = b;
    paint(true);
  };

  const reveal = (p: Pos) => {
    const top = p.r * ROW_H;
    if (top < scroll.scrollTop + ROW_H) scroll.scrollTop = Math.max(0, top - ROW_H);
    else if (top + ROW_H > scroll.scrollTop + scroll.clientHeight) scroll.scrollTop = top + ROW_H * 2 - scroll.clientHeight;
    const l = lefts[p.c] ?? GUTTER;
    const w = widths[p.c] ?? 100;
    if (l - GUTTER < scroll.scrollLeft) scroll.scrollLeft = l - GUTTER;
    else if (l + w > scroll.scrollLeft + scroll.clientWidth) scroll.scrollLeft = l + w - scroll.clientWidth;
  };

  body.addEventListener("mousedown", (e) => {
    if (e.button !== 0) return;
    const p = cellAt(e);
    if (!p) return;
    el.focus({ preventScroll: true });
    if (p.c < 0) {
      // The row number selects the whole row.
      const a = e.shiftKey && anchor ? { r: anchor.r, c: 0 } : { r: p.r, c: 0 };
      select(a, { r: p.r, c: cols.length - 1 });
      return;
    }
    if (e.shiftKey && anchor) select(anchor, p);
    else select(p, p);
    dragging = true;
  });
  body.addEventListener("mousemove", (e) => {
    if (!dragging || !anchor) return;
    const p = cellAt(e);
    if (p && p.c >= 0 && (p.r !== head?.r || p.c !== head?.c)) select(anchor, p);
  });
  const stopDrag = () => {
    dragging = false;
  };
  window.addEventListener("mouseup", stopDrag);
  body.addEventListener("dblclick", (e) => {
    const p = cellAt(e);
    if (p && p.c >= 0) openAt(p);
  });
  body.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    const p = cellAt(e);
    if (!p) return;
    if (p.c >= 0 && !inSel(p.r, p.c)) select(p, p);
    cellMenu(e, p);
  });

  const openAt = (p: Pos) => {
    const ri = order[p.r];
    if (ri === undefined) return;
    const c = cols[p.c];
    openValue(c?.name ?? "", c?.type_name ?? "", set.rows[ri]?.[p.c] ?? null);
  };

  /** The selected block: rows as shown, columns in order. */
  const block = (): { rows: Rows; cols: number[] } => {
    if (!anchor || !head) return { rows: [], cols: [] };
    const ra = Math.min(anchor.r, head.r);
    const rb = Math.max(anchor.r, head.r);
    const ca = Math.max(0, Math.min(anchor.c, head.c));
    const cb = Math.max(anchor.c, head.c);
    const which = Array.from({ length: cb - ca + 1 }, (_, i) => ca + i);
    const rows = order.slice(ra, rb + 1).map((ri) => which.map((c) => set.rows[ri]?.[c] ?? null));
    return { rows, cols: which };
  };

  const subset = (b: { rows: Rows; cols: number[] }): DbResultSet => ({ ...set, columns: b.cols.map((c) => cols[c] ?? { name: "", type_name: "", numeric: false }), rows: b.rows });

  const copySelection = (withHeader: boolean) => {
    const b = block();
    if (!b.rows.length) return;
    const single = b.rows.length === 1 && b.cols.length === 1;
    void copyText(single && !withHeader ? (b.rows[0]?.[0] ?? "NULL") : toTsv(subset(b), b.rows, withHeader), single ? "Value copied" : `Copied ${b.rows.length} row${b.rows.length === 1 ? "" : "s"}`);
  };

  const addFilter = (col: number, value: string | null, not: boolean) => {
    valueFilters = [...valueFilters.filter((f) => f.col !== col), { col, value, not }];
    recompute();
    paint(true);
  };

  const cellMenu = (e: MouseEvent, p: Pos) => {
    const b = block();
    const sub = subset(b);
    const ri = order[p.r];
    const value = ri !== undefined && p.c >= 0 ? (set.rows[ri]?.[p.c] ?? null) : null;
    const name = p.c >= 0 ? (cols[p.c]?.name ?? "") : "";
    const shortValue = value === null ? "NULL" : value.length > 24 ? `${value.slice(0, 24)}…` : value;
    const items: (MenuItem | null)[] = [
      { label: "Copy", icon: "copy", hint: "Ctrl+C", run: () => copySelection(false) },
      { label: "Copy with column names", icon: "copy", run: () => copySelection(true) },
      { label: "Copy as CSV", icon: "copy", run: () => void copyText(toCsv(sub, b.rows), "Copied as CSV") },
      { label: "Copy as JSON", icon: "copy", run: () => void copyText(toJson(sub, b.rows), "Copied as JSON") },
      { label: "Copy as Markdown", icon: "copy", run: () => void copyText(toMarkdown(sub, b.rows), "Copied as Markdown") },
      { label: "Copy as SQL INSERT", icon: "copy", run: () => void copyText(toInserts(engine, o.table ?? "table_name", sub, b.rows), "Copied as INSERT statements") },
      null,
    ];
    if (p.c >= 0) {
      items.push(
        { label: "Open value", icon: "file", hint: "Enter", run: () => openAt(p) },
        { label: `Only rows where ${name} = ${shortValue}`, icon: "search", run: () => addFilter(p.c, value, false) },
        { label: `Hide rows where ${name} = ${shortValue}`, icon: "close", run: () => addFilter(p.c, value, true) },
        { label: "Copy as WHERE condition", icon: "copy", run: () => void copyText(`${name} ${value === null ? "IS NULL" : `= ${literal(engine, value, cols[p.c]?.numeric ?? false)}`}`, "Condition copied") },
      );
    }
    contextMenu(...menuPoint(e), items);
  };

  const headerMenu = (e: MouseEvent, i: number) => {
    const c = cols[i];
    contextMenu(...menuPoint(e), [
      { label: "Sort ascending", icon: "up", run: () => setSort(i, 1) },
      { label: "Sort descending", icon: "download", run: () => setSort(i, -1) },
      { label: "Clear sort", icon: "close", disabled: !sort, run: () => setSort(i, 0) },
      null,
      { label: "Fit width to values", icon: "split", run: () => autofit(i) },
      { label: "Copy column name", icon: "copy", run: () => void copyText(c?.name ?? "", "Column name copied") },
      { label: "Copy column values", icon: "copy", run: () => void copyText(order.map((ri) => set.rows[ri]?.[i] ?? "NULL").join("\n"), "Column copied") },
      { label: "Only rows where it is NULL", icon: "search", run: () => addFilter(i, null, false) },
      { label: "Hide rows where it is NULL", icon: "close", run: () => addFilter(i, null, true) },
    ]);
  };

  const setSort = (col: number, dir: 1 | -1 | 0) => {
    sort = dir === 0 ? null : { col, dir };
    recompute();
    renderHeader();
    paint(true);
  };

  el.addEventListener("keydown", (e) => {
    const mod = e.ctrlKey || e.metaKey;
    if (mod && e.key.toLowerCase() === "c") {
      e.preventDefault();
      copySelection(e.shiftKey);
      return;
    }
    if (mod && e.key.toLowerCase() === "a") {
      e.preventDefault();
      if (order.length && cols.length) select({ r: 0, c: 0 }, { r: order.length - 1, c: cols.length - 1 });
      return;
    }
    if (!order.length || !cols.length) return;
    const cur = head ?? { r: 0, c: 0 };
    const page = Math.max(1, Math.floor(scroll.clientHeight / ROW_H) - 1);
    let next: Pos | null = null;
    switch (e.key) {
      case "ArrowDown":
        next = { r: Math.min(order.length - 1, cur.r + (mod ? order.length : 1)), c: cur.c };
        break;
      case "ArrowUp":
        next = { r: Math.max(0, cur.r - (mod ? order.length : 1)), c: cur.c };
        break;
      case "ArrowRight":
        next = { r: cur.r, c: Math.min(cols.length - 1, cur.c + (mod ? cols.length : 1)) };
        break;
      case "ArrowLeft":
        next = { r: cur.r, c: Math.max(0, cur.c - (mod ? cols.length : 1)) };
        break;
      case "PageDown":
        next = { r: Math.min(order.length - 1, cur.r + page), c: cur.c };
        break;
      case "PageUp":
        next = { r: Math.max(0, cur.r - page), c: cur.c };
        break;
      case "Home":
        next = mod ? { r: 0, c: 0 } : { r: cur.r, c: 0 };
        break;
      case "End":
        next = mod ? { r: order.length - 1, c: cols.length - 1 } : { r: cur.r, c: cols.length - 1 };
        break;
      case "Enter":
        if (head) {
          e.preventDefault();
          openAt(head);
        }
        return;
      default:
        return;
    }
    e.preventDefault();
    if (e.shiftKey && anchor) select(anchor, next);
    else select(next, next);
    reveal(next);
  });

  const ro = new ResizeObserver(() => paint(true));
  ro.observe(scroll);
  recompute(false);
  renderHeader();
  requestAnimationFrame(() => paint(true));

  return {
    el,
    setQuery(q) {
      if (q === query) return;
      query = q;
      recompute();
      scroll.scrollTop = 0;
      paint(true);
    },
    rows: () => order.map((ri) => set.rows[ri] ?? []),
    filters: () => valueFilters,
    removeFilter(col) {
      valueFilters = valueFilters.filter((f) => f.col !== col);
      recompute();
      paint(true);
    },
    clearFilters() {
      valueFilters = [];
      recompute();
      paint(true);
    },
    focus: () => el.focus({ preventScroll: true }),
    layout: () => paint(true),
    destroy() {
      ro.disconnect();
      window.removeEventListener("mouseup", stopDrag);
      if (raf) cancelAnimationFrame(raf);
    },
  };
}

/** A button that clears one value filter, for the bar above the grid. */
export function filterChip(label: string, onRemove: () => void): HTMLElement {
  return h("span", { class: "chip dg-chip" }, label, btn("", { icon: "close", ghost: true, small: true, title: "Remove filter", onClick: onRemove }));
}
