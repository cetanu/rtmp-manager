import { defaultKeymap, history, historyKeymap, isolateHistory } from "@codemirror/commands";
import { HighlightStyle, bracketMatching, syntaxHighlighting } from "@codemirror/language";
import { searchKeymap } from "@codemirror/search";
import { Compartment, EditorState, Transaction } from "@codemirror/state";
import { drawSelection, EditorView, keymap, lineNumbers } from "@codemirror/view";
import { vim } from "@replit/codemirror-vim";
import { tags } from "@lezer/highlight";
import { rhai } from "./rhai.js";

const theme = EditorView.theme({
  "&": {
    backgroundColor: "var(--background)",
    color: "var(--foreground)",
    border: "1px solid var(--border)",
    borderRadius: "0.375rem",
    overflow: "hidden",
    fontSize: "0.875rem",
  },
  "&.cm-focused": { outline: "2px solid var(--ring)", outlineOffset: "-2px" },
  ".cm-scroller": {
    minHeight: "16rem",
    maxHeight: "min(55vh, 36rem)",
    fontFamily: "inherit",
    lineHeight: "1.55",
  },
  ".cm-content, .cm-gutter": { paddingTop: "0.625rem", paddingBottom: "0.625rem" },
  ".cm-line": { padding: "0 0.625rem" },
  ".cm-gutters, .cm-panels": {
    backgroundColor: "var(--panel)",
    color: "var(--muted-foreground)",
    borderColor: "var(--border)",
  },
  ".cm-lineNumbers .cm-gutterElement": { padding: "0 0.5rem" },
}, { dark: true });

const colors = syntaxHighlighting(HighlightStyle.define([
  { tag: tags.keyword, color: "#cfabff" },
  { tag: tags.comment, color: "var(--muted-foreground)", fontStyle: "italic" },
  { tag: tags.string, color: "#9fda8a" },
  { tag: [tags.number, tags.bool], color: "#ffc58c" },
  { tag: [tags.function(tags.variableName), tags.standard(tags.variableName), tags.self], color: "var(--info)" },
  { tag: tags.operator, color: "#acc4e4" },
]));

const vimPreference = "rtmp-manager:rhai-vim";

export function mountEditor(host) {
  const field = host.querySelector("[data-handler-script]");
  const vimControl = host.querySelector("[data-rhai-vim-control]");
  const vimToggle = vimControl.querySelector("input");
  const hadFocus = document.activeElement === field;
  const { selectionStart, selectionEnd, selectionDirection } = field;
  const backward = selectionDirection === "backward";
  const selection = { anchor: backward ? selectionEnd : selectionStart, head: backward ? selectionStart : selectionEnd };
  const root = host.shadowRoot ?? host.attachShadow({ mode: "open" });
  const toolbar = document.createElement("slot");
  toolbar.name = "toolbar";
  const fallback = document.createElement("slot");
  root.replaceChildren(toolbar, fallback);

  const mode = new Compartment();
  const keybindings = () => vimToggle.checked ? vim({ status: true }) : [];
  try {
    vimToggle.checked = localStorage.getItem(vimPreference) === "true";
  } catch {
    // The toggle still works when storage is unavailable.
  }

  const view = new EditorView({
    doc: field.value,
    selection,
    root,
    parent: root,
    extensions: [
      mode.of(keybindings()),
      lineNumbers(),
      drawSelection(),
      history(),
      bracketMatching(),
      keymap.of([...searchKeymap, ...historyKeymap, ...defaultKeymap]),
      rhai,
      theme,
      colors,
      EditorState.tabSize.of(4),
      EditorView.contentAttributes.of({ "aria-label": field.getAttribute("aria-label"), spellcheck: "false" }),
      EditorState.transactionFilter.of((transaction) => {
        const limit = Math.max(field.maxLength, transaction.startState.doc.length);
        return transaction.newDoc.length <= limit ? transaction : [];
      }),
      EditorView.updateListener.of((update) => {
        if (!update.docChanged) return;
        const value = update.state.doc.toString();
        if (field.value === value) return;
        field.value = value;
        field.dispatchEvent(new Event("input", { bubbles: true }));
      }),
    ],
  });
  fallback.remove();
  vimControl.hidden = false;
  if (hadFocus) view.focus();

  // Topcoat writes the textarea's live value and its attribute when a trigger changes.
  const attributeObserver = new MutationObserver(() => {
    const { doc } = view.state;
    if (field.value === doc.toString()) return;
    view.dispatch({
      changes: { from: 0, to: doc.length, insert: field.value },
      annotations: Transaction.addToHistory.of(false),
      filter: false,
    });
  });
  attributeObserver.observe(field, { attributes: true, attributeFilter: ["value"] });

  const listeners = new AbortController();
  vimToggle.addEventListener("change", () => {
    view.dispatch({ effects: mode.reconfigure(keybindings()) });
    try {
      localStorage.setItem(vimPreference, String(vimToggle.checked));
    } catch {
      // Storage is optional.
    }
    view.focus();
  }, { signal: listeners.signal });

  return {
    inputTarget: view.contentDOM,
    get selection() {
      return view.state.selection.main;
    },
    replaceSelection(text) {
      const { from, to } = view.state.selection.main;
      view.dispatch({
        changes: { from, to, insert: text },
        selection: { anchor: from + text.length },
        annotations: isolateHistory.of("full"),
        scrollIntoView: true,
        userEvent: "input",
      });
    },
    destroy() {
      attributeObserver.disconnect();
      listeners.abort();
      view.destroy();
      root.append(fallback);
      vimControl.hidden = true;
    },
  };
}
