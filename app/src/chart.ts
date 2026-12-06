// Quick charts of a result set: columns or lines of up to eight numeric columns against one label
// column. The grid next to it is the table view; the tooltip only repeats what is there.

import type { DbResultSet } from "./api";
import { h } from "./dom";

const SVG = "http://www.w3.org/2000/svg";
/** Categorical slots for the dark surface, in fixed order (validated: CVD and contrast). */
export const SERIES = ["#338ced", "#e76624", "#00a888", "#d28e05", "#e24d8b", "#0aac23", "#9887ef", "#eb6263"];
export const MAX_SERIES = SERIES.length;
const MAX_BARS = 60;
const MAX_POINTS = 5000;

export type ChartKind = "bar" | "line";

export interface ChartSpec {
  kind: ChartKind;
  /** Label column, or -1 for the row number. */
  x: number;
  ys: number[];
}

type Rows = (string | null)[][];

function el<K extends keyof SVGElementTagNameMap>(tag: K, attrs: Record<string, string | number>, text?: string): SVGElementTagNameMap[K] {
  const e = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, String(v));
  if (text !== undefined) e.textContent = text;
  return e;
}

function niceStep(span: number, ticks: number): number {
  const raw = span / Math.max(1, ticks);
  const mag = 10 ** Math.floor(Math.log10(raw || 1));
  const n = raw / mag;
  return (n <= 1 ? 1 : n <= 2 ? 2 : n <= 5 ? 5 : 10) * mag;
}

const full = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });
const compact = new Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 1 });

export function tickText(v: number, top: number): string {
  return Math.abs(top) >= 10_000 ? compact.format(v) : full.format(v);
}

/** A sensible first chart: the first text column against the numeric ones. */
export function defaultSpec(set: DbResultSet): ChartSpec | null {
  const nums = set.columns.flatMap((c, i) => (c.numeric ? [i] : []));
  if (!nums.length || !set.rows.length) return null;
  const label = set.columns.findIndex((c) => !c.numeric);
  const ys = nums.filter((i) => i !== label).slice(0, 3);
  if (!ys.length) return null;
  return { kind: set.rows.length > MAX_BARS ? "line" : "bar", x: label, ys };
}

/** A path for a column with a 4px rounded top and a square foot on the baseline. */
function column(x: number, w: number, top: number, base: number): string {
  const r = Math.min(4, w / 2, Math.abs(base - top));
  if (top <= base) {
    return `M${x},${base}V${top + r}Q${x},${top} ${x + r},${top}H${x + w - r}Q${x + w},${top} ${x + w},${top + r}V${base}Z`;
  }
  // Negative values hang below the baseline, rounded at their far end.
  return `M${x},${base}V${top - r}Q${x},${top} ${x + r},${top}H${x + w - r}Q${x + w},${top} ${x + w},${top - r}V${base}Z`;
}

export interface Chart {
  el: HTMLElement;
  update(set: DbResultSet, rows: Rows, spec: ChartSpec): void;
  destroy(): void;
}

export function createChart(): Chart {
  const root = h("div", { class: "chart" });
  const legend = h("div", { class: "chart-legend" });
  const plot = h("div", { class: "chart-plot" });
  const tip = h("div", { class: "chart-tip", role: "status", hidden: true });
  const note = h("div", { class: "chart-note dim" });
  root.append(legend, plot, note, tip);
  let current: { set: DbResultSet; rows: Rows; spec: ChartSpec } | null = null;

  const draw = () => {
    plot.replaceChildren();
    tip.hidden = true;
    if (!current) return;
    const { set, rows: all, spec } = current;
    const ys = spec.ys.filter((i) => set.columns[i]).slice(0, MAX_SERIES);
    const cap = spec.kind === "bar" ? MAX_BARS : MAX_POINTS;
    const rows = all.slice(0, cap);
    note.textContent = all.length > cap ? `Showing the first ${cap.toLocaleString("en-US")} of ${all.length.toLocaleString("en-US")} rows. Filter or aggregate in SQL to chart the rest.` : "";
    legend.replaceChildren(
      ...(ys.length > 1
        ? ys.map((c, k) =>
            h(
              "span",
              { class: "chart-key" },
              h("span", { class: `chart-swatch ${spec.kind}`, style: { background: SERIES[k] ?? "" } }),
              set.columns[c]?.name ?? "",
            ),
          )
        : []),
    );
    if (!ys.length || !rows.length) {
      plot.append(h("div", { class: "dim chart-empty" }, "Pick at least one numeric column to chart."));
      return;
    }
    const W = Math.max(320, plot.clientWidth || 640);
    const H = Math.max(200, plot.clientHeight || 300);
    const labels = rows.map((r, i) => (spec.x < 0 ? String(i + 1) : (r[spec.x] ?? "NULL")));
    const values = ys.map((c) => rows.map((r) => {
      const v = r[c];
      const n = v === null || v === undefined ? NaN : Number(v);
      return Number.isFinite(n) ? n : null;
    }));
    const flat = values.flat().filter((v): v is number => v !== null);
    let lo = Math.min(0, ...flat);
    let hi = Math.max(0, ...flat);
    if (spec.kind === "line" && flat.length) {
      lo = Math.min(...flat);
      hi = Math.max(...flat);
    }
    if (lo === hi) {
      hi += 1;
      lo -= spec.kind === "line" ? 1 : 0;
    }
    const step = niceStep(hi - lo, Math.max(2, Math.floor(H / 60)));
    const y0 = Math.floor(lo / step) * step;
    const y1 = Math.ceil(hi / step) * step;
    const ticks: number[] = [];
    for (let v = y0; v <= y1 + step / 2; v += step) ticks.push(Math.round(v / step) * step);
    const tickWidth = Math.max(...ticks.map((t) => tickText(t, y1).length)) * 7 + 12;
    const m = { l: tickWidth, r: 16, t: 12, b: 34 };
    const iw = W - m.l - m.r;
    const ih = H - m.t - m.b;
    const sy = (v: number) => m.t + ih - ((v - y0) / (y1 - y0)) * ih;
    const svg = el("svg", { viewBox: `0 0 ${W} ${H}`, width: W, height: H, role: "img", "aria-label": `${spec.kind === "bar" ? "Column" : "Line"} chart of ${ys.map((c) => set.columns[c]?.name).join(", ")}` });
    const grid = el("g", { class: "chart-grid" });
    for (const t of ticks) {
      const y = Math.round(sy(t)) + 0.5;
      grid.append(el("line", { x1: m.l, x2: W - m.r, y1: y, y2: y, class: t === 0 ? "zero" : "" }));
      grid.append(el("text", { x: m.l - 8, y: y + 4, "text-anchor": "end", class: "chart-tick" }, tickText(t, y1)));
    }
    svg.append(grid);
    const n = rows.length;
    const band = iw / n;
    const cx = (i: number) => m.l + band * i + band / 2;
    // X labels: as many as fit without touching.
    const longest = Math.min(16, Math.max(...labels.map((l) => l.length)));
    const every = Math.max(1, Math.ceil((longest * 7 + 10) / band));
    const xl = el("g", { class: "chart-xlabels" });
    for (let i = 0; i < n; i += every) {
      const l = labels[i] ?? "";
      xl.append(el("text", { x: cx(i), y: H - m.b + 18, "text-anchor": "middle", class: "chart-tick" }, l.length > 16 ? `${l.slice(0, 15)}…` : l));
    }
    svg.append(xl);
    const show = (i: number, x: number, y: number) => {
      tip.replaceChildren(
        h("div", { class: "chart-tip-head" }, labels[i] ?? ""),
        ...ys.map((c, k) =>
          h(
            "div",
            { class: "chart-tip-row" },
            h("span", { class: "chart-tip-key", style: { background: SERIES[k] ?? "" } }),
            h("b", null, values[k]?.[i] === null || values[k]?.[i] === undefined ? "NULL" : full.format(values[k]?.[i] as number)),
            h("span", { class: "dim" }, set.columns[c]?.name ?? ""),
          ),
        ),
      );
      tip.hidden = false;
      const pr = plot.getBoundingClientRect();
      const rr = root.getBoundingClientRect();
      const tw = tip.offsetWidth;
      const left = Math.min(pr.left - rr.left + x + 14, rr.width - tw - 8);
      tip.style.left = `${left < pr.left - rr.left + x && x - tw - 14 > 0 ? pr.left - rr.left + x - tw - 14 : left}px`;
      tip.style.top = `${Math.max(0, pr.top - rr.top + y - 20)}px`;
    };
    if (spec.kind === "bar") {
      const group = Math.min(band * 0.8, ys.length * 24 + (ys.length - 1) * 2);
      const w = Math.max(1, (group - (ys.length - 1) * 2) / ys.length);
      const base = sy(Math.max(y0, Math.min(0, y1)));
      const bars = el("g", { class: "chart-bars" });
      for (let i = 0; i < n; i++) {
        const gx = cx(i) - group / 2;
        ys.forEach((_, k) => {
          const v = values[k]?.[i];
          if (v === null || v === undefined) return;
          const x = gx + k * (w + 2);
          const p = el("path", { d: column(x, w, sy(v), base), fill: SERIES[k] ?? "", class: "chart-bar" });
          bars.append(p);
        });
        // The whole band is the hit target, bigger than the bars in it.
        const hit = el("rect", { x: m.l + band * i, y: m.t, width: band, height: ih, class: "chart-hit", tabindex: 0 });
        hit.addEventListener("pointermove", () => show(i, cx(i), m.t + 10));
        hit.addEventListener("focus", () => show(i, cx(i), m.t + 10));
        hit.addEventListener("pointerleave", () => (tip.hidden = true));
        hit.addEventListener("blur", () => (tip.hidden = true));
        bars.append(hit);
      }
      svg.append(bars);
    } else {
      const lines = el("g", { class: "chart-lines" });
      ys.forEach((_, k) => {
        let d = "";
        let pen = false;
        for (let i = 0; i < n; i++) {
          const v = values[k]?.[i];
          if (v === null || v === undefined) {
            pen = false;
            continue;
          }
          d += `${pen ? "L" : "M"}${cx(i).toFixed(1)},${sy(v).toFixed(1)}`;
          pen = true;
        }
        lines.append(el("path", { d, stroke: SERIES[k] ?? "", class: "chart-line" }));
      });
      const cross = el("line", { y1: m.t, y2: m.t + ih, class: "chart-cross", visibility: "hidden" });
      const dots = el("g", {});
      lines.append(cross, dots);
      const hit = el("rect", { x: m.l, y: m.t, width: iw, height: ih, class: "chart-hit", tabindex: 0 });
      let at = -1;
      const point = (i: number) => {
        at = Math.max(0, Math.min(n - 1, i));
        const x = cx(at);
        cross.setAttribute("x1", String(x));
        cross.setAttribute("x2", String(x));
        cross.setAttribute("visibility", "visible");
        dots.replaceChildren(
          ...ys.flatMap((_, k) => {
            const v = values[k]?.[at];
            return v === null || v === undefined ? [] : [el("circle", { cx: x, cy: sy(v), r: 4.5, fill: SERIES[k] ?? "", class: "chart-dot" })];
          }),
        );
        show(at, x, m.t + 10);
      };
      hit.addEventListener("pointermove", (e) => {
        const r = svg.getBoundingClientRect();
        point(Math.floor(((e.clientX - r.left) * (W / r.width) - m.l) / band));
      });
      hit.addEventListener("pointerleave", () => {
        cross.setAttribute("visibility", "hidden");
        dots.replaceChildren();
        tip.hidden = true;
      });
      hit.addEventListener("keydown", (e) => {
        if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
          e.preventDefault();
          point(at + (e.key === "ArrowRight" ? 1 : -1));
        }
      });
      hit.addEventListener("focus", () => point(Math.max(0, at)));
      hit.addEventListener("blur", () => (tip.hidden = true));
      lines.append(hit);
      svg.append(lines);
    }
    plot.append(svg);
  };

  const ro = new ResizeObserver(() => draw());
  ro.observe(plot);
  return {
    el: root,
    update(set, rows, spec) {
      current = { set, rows, spec };
      draw();
    },
    destroy: () => ro.disconnect(),
  };
}
