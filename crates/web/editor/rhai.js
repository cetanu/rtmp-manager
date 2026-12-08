import { StreamLanguage } from "@codemirror/language";

const keywords = new Set([
  "as", "break", "catch", "const", "continue", "do", "else", "export", "fn", "for",
  "if", "import", "in", "let", "loop", "private", "return", "switch", "throw",
  "try", "until", "while",
]);
const builtins = new Set([
  "call", "curry", "debug", "eval", "Fn", "global", "is_def_fn", "is_def_var",
  "is_shared", "print", "type_of",
]);

function blockComment(stream, state) {
  while (!stream.eol()) {
    if (stream.match("/*")) {
      state.commentDepth++;
    } else if (stream.match("*/")) {
      if (--state.commentDepth === 0) break;
    } else {
      stream.next();
    }
  }
  return "comment";
}

function string(stream, state) {
  const { end, escapes } = state.string;
  while (!stream.eol()) {
    if (stream.match(end)) {
      state.string = null;
      return "string";
    }
    if (escapes && stream.next() === "\\") {
      if (stream.eol() && end === '"') return "string";
      stream.next();
    }
  }
  if (escapes) state.string = null;
  return "string";
}

export const rhai = StreamLanguage.define({
  name: "rhai",
  startState: () => ({ commentDepth: 0, string: null }),
  languageData: { commentTokens: { line: "//", block: { open: "/*", close: "*/" } } },
  token(stream, state) {
    if (state.commentDepth) return blockComment(stream, state);
    if (state.string) return string(stream, state);
    if (stream.eatSpace()) return null;
    if (stream.match("//")) {
      stream.skipToEnd();
      return "comment";
    }
    if (stream.match("/*")) {
      state.commentDepth = 1;
      return blockComment(stream, state);
    }
    const raw = stream.match(/^(#+)"/);
    if (raw) {
      state.string = { end: '"' + raw[1], escapes: false };
      return string(stream, state);
    }
    const quote = stream.eat(/["'`]/);
    if (quote) {
      state.string = { end: quote, escapes: quote !== "`" };
      return string(stream, state);
    }
    if (stream.match(/^(?:0x[\da-f_]+|0o[0-7_]+|0b[01_]+|\d[\d_]*(?:\.[\d_]+)?(?:e[+-]?[\d_]+)?)/i)) {
      return "number";
    }
    const identifier = stream.match(/^[\p{L}_][\p{L}\p{N}_]*/u);
    if (identifier) {
      const [word] = identifier;
      if (word === "true" || word === "false") return "bool";
      if (word === "this") return "self";
      if (keywords.has(word)) return "keyword";
      if (builtins.has(word)) return "standard(variableName)";
      if (stream.match(/^\s*\(/, false)) return "function(variableName)";
      return "variableName";
    }
    if (stream.match(/^[+\-*/%&|^~!=<>?.]+/)) return "operator";
    stream.next();
    return null;
  },
});
