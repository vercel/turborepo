import type { Schema } from "@turbo/types";
import {
  applyEdits,
  createScanner,
  findNodeAtLocation,
  getNodeValue,
  modify,
  parse,
  parseTree,
  printParseErrorCode,
  stripComments,
  type Edit,
  type FormattingOptions,
  type JSONPath,
  type Node,
  type ParseError
} from "jsonc-parser";
import { readRegularFile } from "./regular-file";

/**
 * The grammar `turbo` parses `turbo.json` and `turbo.jsonc` with: JSON, with
 * comments and trailing commas allowed in either file name.
 */
const PARSE_OPTIONS = Object.freeze({
  allowTrailingComma: true,
  disallowComments: false
});

export interface TurboJson<T = Schema> {
  /**
   * The file's text, comments and formatting included, without a leading
   * byte-order mark, so it can be written back as it was read.
   */
  readonly text: string;
  /** `text` parsed with the grammar the CLI accepts, in the shape `T` names. */
  readonly value: T;
}

/**
 * Read the config file at `filePath` the way the CLI reads it. Throws when the
 * file cannot be read, when the CLI would refuse to parse its text, and when
 * its root is not an object.
 */
export function readTurboJson<T = Schema>(filePath: string): TurboJson<T> {
  const text = stripByteOrderMark(readRegularFile(filePath).toString("utf8"));
  return { text, value: parseTurboJson(text, filePath) as T };
}

export type TurboJsonEdit =
  /** Set the value at `path`, creating the path when the file does not have it. */
  | { readonly kind: "set"; readonly path: JSONPath; readonly value: unknown }
  /**
   * Remove the value at `path`, with the comment lines that sit above it.
   * Comments that belong to the keys around it stay.
   */
  | { readonly kind: "delete"; readonly path: JSONPath }
  /** Rename the key at `path` to `to`, leaving it where it is. */
  | { readonly kind: "rename"; readonly path: JSONPath; readonly to: string };

/**
 * Apply `edits` to the text of a config file that was read with
 * `readTurboJson`, and return the new text with the comments and the
 * formatting of everything the edits did not touch kept as they were.
 *
 * Edits apply in order, each to the text the one before it produced. An edit
 * that cannot apply throws rather than leaving the file half edited.
 */
export function editTurboJson(
  file: TurboJson<unknown>,
  edits: ReadonlyArray<TurboJsonEdit>
): string {
  return edits.reduce((text, edit) => applyEdit(text, edit), file.text);
}

type SetEdit = Extract<TurboJsonEdit, { kind: "set" }>;
type DeleteEdit = Extract<TurboJsonEdit, { kind: "delete" }>;
type RenameEdit = Extract<TurboJsonEdit, { kind: "rename" }>;

function applyEdit(text: string, edit: TurboJsonEdit): string {
  switch (edit.kind) {
    case "rename": {
      return renameKey(text, edit);
    }
    case "delete": {
      return deleteValue(text, edit);
    }
    case "set": {
      return setValue(text, edit);
    }
  }
}

function setValue(text: string, edit: SetEdit): string {
  if (edit.value === undefined) {
    throw editFailure(edit, "a value is required");
  }

  const changes = modify(text, edit.path, edit.value, {
    formattingOptions: formattingOptions(text)
  });
  if (changes.length === 0) {
    throw editFailure(edit, "the file has nothing at that path");
  }
  return applyEdits(text, changes);
}

/**
 * Replace the name of one key and leave everything around it, including the
 * order of the keys, as it was. `modify` would move a renamed key to the end of
 * its object, which turns a one-word change into a whole-object diff.
 */
function renameKey(text: string, edit: RenameEdit): string {
  const from = edit.path.at(-1);
  if (typeof from !== "string") {
    throw editFailure(edit, "a rename needs the name of a key");
  }

  const found = locate(text, edit.path);
  if (found === undefined) {
    throw editFailure(
      edit,
      `the file has no key named ${JSON.stringify(from)} there`
    );
  }

  const siblings = found.parent.children ?? [];
  if (
    siblings.some(
      (other) => other !== found.child && keyName(other) === edit.to
    )
  ) {
    throw editFailure(
      edit,
      `${formatPath(edit.path.slice(0, -1))} already has a key named ${JSON.stringify(edit.to)}`
    );
  }

  const keyNode = found.child.children?.[0];
  if (keyNode === undefined) {
    throw editFailure(edit, "the file has no key there");
  }

  return applyEdits(text, [
    {
      offset: keyNode.offset,
      length: keyNode.length,
      content: JSON.stringify(edit.to)
    }
  ]);
}

/**
 * Remove one value and the comment lines that sit above it, and keep every
 * comment that belongs to a key next to it. `modify` would take the whole span
 * between the two neighbouring keys, which deletes the comment above the key
 * that follows and the trailing comment on the key before.
 */
function deleteValue(text: string, edit: DeleteEdit): string {
  const found = locate(text, edit.path);
  if (found === undefined) {
    throw editFailure(edit, "the file has nothing at that path");
  }

  const previous = found.parent.children?.[found.index - 1];
  const commaBefore =
    previous === undefined
      ? undefined
      : commaAt(text, previous.offset + previous.length);
  const afterPrevious =
    previous === undefined
      ? found.parent.offset + 1
      : (commaBefore ?? previous.offset + previous.length) + 1;

  const between = text.slice(afterPrevious, found.child.offset);
  const start = afterPrevious + leadingSkip(between);

  const afterChild = found.child.offset + found.child.length;
  const commaAfter = commaAt(text, afterChild);
  const end =
    commaAfter === undefined
      ? trailingLineEnd(text, afterChild)
      : trailingLineEnd(text, commaAfter + 1);

  const edits: Array<Edit> = [
    { offset: start, length: end - start, content: "" }
  ];
  if (commaAfter === undefined && commaBefore !== undefined) {
    edits.push({ offset: commaBefore, length: 1, content: "" });
  }
  return applyEdits(text, edits);
}

/**
 * How much of the trivia above a value a deletion keeps. A line break that no
 * comment spans is a clean cut, and it leaves the previous value on its own
 * line. When every break belongs to a block comment, the cut goes after the
 * last comment instead, so the comment stays whole and its text stays readable.
 */
function leadingSkip(between: string): number {
  const lineBreak = firstLineBreakOutsideComments(between);
  if (lineBreak !== -1) {
    return (
      lineBreak +
      (between[lineBreak] === "\r" && between[lineBreak + 1] === "\n" ? 2 : 1)
    );
  }
  const commentEnd = between.lastIndexOf("*/");
  return commentEnd === -1 ? 0 : commentEnd + 2;
}

function firstLineBreakOutsideComments(text: string): number {
  let index = 0;
  while (index < text.length) {
    if (text.startsWith("//", index)) {
      while (
        index < text.length &&
        text[index] !== "\n" &&
        text[index] !== "\r"
      ) {
        index += 1;
      }
      return index < text.length ? index : -1;
    }
    if (text.startsWith("/*", index)) {
      const end = text.indexOf("*/", index + 2);
      if (end === -1) {
        return -1;
      }
      index = end + 2;
      continue;
    }
    if (text[index] === "\n" || text[index] === "\r") {
      return index;
    }
    index += 1;
  }
  return -1;
}

/** Offset of the comma that starts at `offset`, once trivia is skipped. */
function commaAt(text: string, offset: number): number | undefined {
  const scanner = createScanner(text, true);
  scanner.setPosition(offset);
  scanner.scan();
  const start = scanner.getTokenOffset();
  return text.slice(start, start + scanner.getTokenLength()) === ","
    ? start
    : undefined;
}

/**
 * End of the line that holds the deleted key, including a trailing comment on
 * that line, when no other token shares the line. Returns `offset` when the
 * line continues with another token.
 */
function trailingLineEnd(text: string, offset: number): number {
  let index = offset;
  while (text[index] === " " || text[index] === "\t") {
    index += 1;
  }
  if (text.startsWith("//", index)) {
    let end = index + 2;
    while (end < text.length && text[end] !== "\n" && text[end] !== "\r") {
      end += 1;
    }
    if (end === text.length) {
      return end;
    }
    return end + (text[end] === "\r" && text[end + 1] === "\n" ? 2 : 1);
  }
  if (text.startsWith("/*", index)) {
    const commentEnd = text.indexOf("*/", index + 2);
    if (commentEnd === -1) {
      return offset;
    }
    let after = commentEnd + 2;
    while (text[after] === " " || text[after] === "\t") {
      after += 1;
    }
    if (text.startsWith("\r\n", after)) {
      return after + 2;
    }
    if (text[after] === "\n" || text[after] === "\r") {
      return after + 1;
    }
    return offset;
  }
  if (text.startsWith("\r\n", index)) {
    return index + 2;
  }
  return text[index] === "\n" ? index + 1 : offset;
}

interface Located {
  readonly parent: Node;
  readonly child: Node;
  readonly index: number;
}

function locate(text: string, path: JSONPath): Located | undefined {
  const root = parseTree(text, [], PARSE_OPTIONS);
  if (root === undefined) {
    return undefined;
  }

  const parentPath = path.slice(0, -1);
  const parent =
    parentPath.length === 0 ? root : findNodeAtLocation(root, parentPath);
  const children = parent?.children;
  if (parent === undefined || children === undefined) {
    return undefined;
  }

  const key = path.at(-1);
  const index =
    parent.type === "object"
      ? children.findIndex((child) => keyName(child) === key)
      : typeof key === "number"
        ? key
        : -1;
  const child = children[index];
  return child === undefined ? undefined : { parent, child, index };
}

function keyName(property: Node): unknown {
  const keyNode = property.children?.[0];
  return keyNode === undefined ? undefined : getNodeValue(keyNode);
}

function formatPath(path: JSONPath): string {
  return path.length === 0 ? "(root)" : path.map(String).join(".");
}

function editFailure(edit: TurboJsonEdit, reason: string): Error {
  const target =
    edit.kind === "rename"
      ? `${formatPath(edit.path)} to ${JSON.stringify(edit.to)}`
      : formatPath(edit.path);
  return new Error(`cannot ${edit.kind} ${target}: ${reason}`);
}

function parseTurboJson(text: string, filePath: string): object {
  const errors: Array<ParseError> = [];
  const value: unknown = parse(text, errors, PARSE_OPTIONS);

  const fatal = errors.find((error) => !isTrailingTrivia(text, error));
  if (fatal !== undefined) {
    const { line, column } = locationOf(text, fatal.offset);
    throw new Error(
      `${filePath}:${line}:${column}: ${printParseErrorCode(fatal.error)}`
    );
  }

  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error(`${filePath}: the config must be a JSON object`);
  }

  return value;
}

/**
 * A comment after the closing brace is valid in the CLI's grammar, and
 * `jsonc-parser` reports it as text it did not expect. It is only that when
 * the rest of the file holds nothing but comments and whitespace.
 */
function isTrailingTrivia(text: string, error: ParseError): boolean {
  return (
    printParseErrorCode(error.error) === "EndOfFileExpected" &&
    stripComments(text.slice(error.offset)).trim() === ""
  );
}

function locationOf(
  text: string,
  offset: number
): { line: number; column: number } {
  const before = text.slice(0, offset);
  const lastLineBreak = before.lastIndexOf("\n");
  return {
    line: before.split("\n").length,
    column: offset - lastLineBreak
  };
}

/**
 * Match inserted text to the indentation and the line endings the file already
 * uses, so a codemod adding a key does not reformat the file around it.
 */
function formattingOptions(text: string): FormattingOptions {
  const indent = /^([ \t]+)[^\s]/m.exec(text)?.[1];
  if (indent === undefined) {
    return { insertSpaces: true, tabSize: 2, eol: lineEndingOf(text) };
  }
  return {
    insertSpaces: !indent.startsWith("\t"),
    tabSize: indent.startsWith("\t") ? 1 : indent.length,
    eol: lineEndingOf(text)
  };
}

function lineEndingOf(text: string): string {
  return text.includes("\r\n") ? "\r\n" : "\n";
}

function stripByteOrderMark(text: string): string {
  return text.startsWith("\uFEFF") ? text.slice(1) : text;
}
