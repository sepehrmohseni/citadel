// The SQL editor: CodeMirror 6 with the server's dialect, completion from the live schema, and
// marks for the statement that ran and the spot an error points at.

import { autocompletion, closeBrackets, closeBracketsKeymap, completionKeymap } from "@codemirror/autocomplete";
import { defaultKeymap, history, historyKeymap, indentWithTab, toggleComment } from "@codemirror/commands";
import { MySQL, PostgreSQL, sql, type SQLNamespace } from "@codemirror/lang-sql";
import { bracketMatching, HighlightStyle, indentOnInput, syntaxHighlighting } from "@codemirror/language";
import { highlightSelectionMatches, searchKeymap } from "@codemirror/search";
import { Compartment, EditorState, Prec, StateEffect, StateField, type Extension } from "@codemirror/state";
import {
  Decoration,
  type DecorationSet,
  drawSelection,
  dropCursor,
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder,
} from "@codemirror/view";
import { tags as t } from "@lezer/highlight";

import type { DbEngine } from "./api";

export interface SqlEditorOptions {
  doc: string;
  engine: DbEngine;
  /** Run the selection, or the statement at the cursor. */
  onRun(): void;
  /** Run the selection, or the whole script. */
  onRunAll(): void;
  onExplain(): void;
  onSave(): void;
  onChange?(): void;
}

export interface SqlEditor {
  view: EditorView;
  text(): string;
  setText(text: string): void;
  /** Replaces the selection with `text` and selects what was inserted. */
  insert(text: string): void;
  selection(): { from: number; to: number };
  cursor(): number;
  setSchema(namespace: SQLNamespace, defaultSchema: string | undefined): void;
  setEngine(engine: DbEngine): void;
  markError(at: number): void;
  flash(from: number, to: number): void;
  clearMarks(): void;
  goTo(at: number): void;
  focus(): void;
  destroy(): void;
}

const setError = StateEffect.define<number | null>();
const setFlash = StateEffect.define<{ from: number; to: number } | null>();

const errorMark = Decoration.mark({ class: "cm-sql-error" });
const errorLine = Decoration.line({ class: "cm-sql-error-line" });
const ranMark = Decoration.mark({ class: "cm-sql-ran" });

const marks = StateField.define<{ error: DecorationSet; flash: DecorationSet }>({
  create: () => ({ error: Decoration.none, flash: Decoration.none }),
  update(value, tr) {
    // Any edit makes the error position stale.
    let error = tr.docChanged ? Decoration.none : value.error;
    let flash = value.flash.map(tr.changes);
    for (const e of tr.effects) {
      if (e.is(setError)) {
        if (e.value === null) error = Decoration.none;
        else {
          const doc = tr.state.doc;
          const at = Math.max(0, Math.min(e.value, doc.length));
          const word = doc.sliceString(at, Math.min(doc.length, at + 64)).match(/^[\w$."'`]+/);
          const end = Math.min(doc.length, at + Math.max(1, word?.[0].length ?? 1));
          const line = doc.lineAt(at);
          error = Decoration.set(at < end ? [errorLine.range(line.from), errorMark.range(at, end)] : [errorLine.range(line.from)], true);
        }
      } else if (e.is(setFlash)) {
        const len = tr.state.doc.length;
        flash = e.value && e.value.from < e.value.to && e.value.to <= len ? Decoration.set([ranMark.range(e.value.from, e.value.to)]) : Decoration.none;
      }
    }
    return { error, flash };
  },
  provide: (f) => [EditorView.decorations.from(f, (v) => v.error), EditorView.decorations.from(f, (v) => v.flash)],
});

const theme = EditorView.theme(
  {
    "&": { height: "100%", fontSize: "13px", backgroundColor: "var(--bg-1)", color: "var(--fg)" },
    "&.cm-focused": { outline: "none" },
    ".cm-scroller": { fontFamily: "var(--mono)", lineHeight: "1.6" },
    ".cm-content": { caretColor: "var(--accent)", padding: "8px 0" },
    ".cm-cursor, .cm-dropCursor": { borderLeftColor: "var(--accent)", borderLeftWidth: "2px" },
    "&.cm-focused .cm-selectionBackground, .cm-selectionBackground, ::selection": { backgroundColor: "rgba(255, 176, 0, 0.22) !important" },
    ".cm-gutters": { backgroundColor: "var(--bg-1)", color: "var(--fg-3)", border: "none", borderRight: "1px solid var(--line)" },
    ".cm-activeLineGutter": { backgroundColor: "var(--bg-3)", color: "var(--fg-1)" },
    ".cm-activeLine": { backgroundColor: "rgba(255, 255, 255, 0.025)" },
    ".cm-selectionMatch": { backgroundColor: "rgba(95, 199, 234, 0.14)" },
    ".cm-matchingBracket": { backgroundColor: "rgba(255, 176, 0, 0.18)", outline: "1px solid var(--accent-line)" },
    ".cm-placeholder": { color: "var(--fg-3)" },
    ".cm-tooltip": { backgroundColor: "var(--bg-3)", border: "1px solid var(--line-3)", color: "var(--fg)" },
    ".cm-tooltip-autocomplete > ul": { fontFamily: "var(--mono)", maxHeight: "16em" },
    ".cm-tooltip-autocomplete > ul > li[aria-selected]": { backgroundColor: "var(--accent)", color: "var(--accent-ink)" },
    ".cm-completionDetail": { color: "var(--fg-3)", fontStyle: "normal", marginLeft: "0.8em" },
    ".cm-panels": { backgroundColor: "var(--bg-2)", color: "var(--fg)", borderColor: "var(--line-2)" },
    ".cm-panel.cm-search input, .cm-panel.cm-search button": { fontFamily: "var(--mono)" },
    ".cm-searchMatch": { backgroundColor: "rgba(255, 176, 0, 0.2)" },
    ".cm-searchMatch-selected": { backgroundColor: "rgba(255, 176, 0, 0.45)" },
    ".cm-sql-error": { textDecoration: "underline wavy var(--danger)", textDecorationSkipInk: "none", textUnderlineOffset: "3px" },
    ".cm-sql-error-line": { backgroundColor: "rgba(255, 95, 87, 0.08)" },
    ".cm-sql-ran": { backgroundColor: "rgba(143, 212, 104, 0.13)", transition: "background-color 0.6s" },
  },
  { dark: true },
);

const highlight = HighlightStyle.define([
  { tag: [t.keyword, t.operatorKeyword, t.modifier], color: "#ffb000", fontWeight: "600" },
  { tag: [t.string, t.special(t.string)], color: "#8fd468" },
  { tag: [t.number, t.bool, t.null], color: "#5fc7ea" },
  { tag: [t.comment, t.lineComment, t.blockComment], color: "#6e6a62", fontStyle: "italic" },
  { tag: [t.typeName, t.standard(t.name)], color: "#c899ff" },
  { tag: t.special(t.name), color: "#ffc847" },
  { tag: [t.operator, t.punctuation, t.bracket], color: "#9c978d" },
  { tag: t.variableName, color: "#eeeae1" },
]);

function language(engine: DbEngine, schema: SQLNamespace, defaultSchema: string | undefined): Extension {
  return sql({ dialect: engine === "mysql" ? MySQL : PostgreSQL, schema, defaultSchema, upperCaseKeywords: true });
}

export function createSqlEditor(parent: HTMLElement, o: SqlEditorOptions): SqlEditor {
  const lang = new Compartment();
  let engine = o.engine;
  let schema: SQLNamespace = {};
  let defaultSchema: string | undefined;
  let flashTimer: ReturnType<typeof setTimeout> | undefined;
  const run = (fn: () => void) => () => {
    fn();
    return true;
  };
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc: o.doc,
      extensions: [
        lineNumbers(),
        highlightActiveLineGutter(),
        history(),
        drawSelection(),
        dropCursor(),
        indentOnInput(),
        bracketMatching(),
        closeBrackets(),
        autocompletion({ activateOnTyping: true, icons: false, maxRenderedOptions: 80 }),
        highlightActiveLine(),
        highlightSelectionMatches(),
        EditorView.lineWrapping,
        EditorState.tabSize.of(2),
        placeholder("-- Write SQL here. Ctrl+Enter runs the statement under the cursor, Ctrl+Shift+Enter runs everything."),
        Prec.highest(
          keymap.of([
            { key: "Mod-Enter", run: run(o.onRun) },
            { key: "Mod-Shift-Enter", run: run(o.onRunAll) },
            { key: "Mod-e", run: run(o.onExplain) },
            { key: "Mod-s", run: run(o.onSave), preventDefault: true },
            { key: "Mod-/", run: toggleComment },
          ]),
        ),
        keymap.of([...closeBracketsKeymap, ...defaultKeymap, ...searchKeymap, ...historyKeymap, ...completionKeymap, indentWithTab]),
        lang.of(language(engine, schema, defaultSchema)),
        theme,
        syntaxHighlighting(highlight),
        marks,
        EditorView.contentAttributes.of({ "aria-label": "SQL editor", spellcheck: "false", autocapitalize: "off", autocorrect: "off" }),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) o.onChange?.();
        }),
      ],
    }),
  });
  const reconfigure = () => view.dispatch({ effects: lang.reconfigure(language(engine, schema, defaultSchema)) });
  const api: SqlEditor = {
    view,
    text: () => view.state.doc.toString(),
    setText(text) {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text }, selection: { anchor: 0 } });
    },
    insert(text) {
      const { from, to } = view.state.selection.main;
      view.dispatch({ changes: { from, to, insert: text }, selection: { anchor: from, head: from + text.length }, scrollIntoView: true });
      view.focus();
    },
    selection() {
      const { from, to } = view.state.selection.main;
      return { from, to };
    },
    cursor: () => view.state.selection.main.head,
    setSchema(ns, def) {
      schema = ns;
      defaultSchema = def;
      reconfigure();
    },
    setEngine(e) {
      if (e === engine) return;
      engine = e;
      reconfigure();
    },
    markError(at) {
      view.dispatch({ effects: setError.of(at), selection: { anchor: Math.min(at, view.state.doc.length) }, scrollIntoView: true });
    },
    flash(from, to) {
      if (flashTimer) clearTimeout(flashTimer);
      view.dispatch({ effects: setFlash.of({ from, to }) });
      flashTimer = setTimeout(() => view.dispatch({ effects: setFlash.of(null) }), 900);
    },
    clearMarks() {
      view.dispatch({ effects: [setError.of(null), setFlash.of(null)] });
    },
    goTo(at) {
      view.dispatch({ selection: { anchor: Math.min(at, view.state.doc.length) }, scrollIntoView: true });
      view.focus();
    },
    focus: () => view.focus(),
    destroy() {
      if (flashTimer) clearTimeout(flashTimer);
      view.destroy();
    },
  };
  // The end-to-end scenarios type into the editor through this, as they do for terminals.
  if (import.meta.env.DEV || import.meta.env.MODE === "e2e") Object.assign(parent, { __sqlEditor: api });
  return api;
}
