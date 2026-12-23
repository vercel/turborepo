import type { Schema } from "@turbo/types";
import {
  applyEdits,
  findNodeAtLocation,
  getNodeValue,
  modify,
  parse,
  parseTree,
  printParseErrorCode,
  stripComments,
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
  /** Remove the value at `path` and the comment that documents it. */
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

function applyEdit(text: string, edit: TurboJsonEdit): string {
  if (edit.kind === "rename") {
    return renameKey(text, edit.path, edit.to);
  }

  if (edit.kind === "set" && edit.value === undefined) {
    throw editFailure(edit, "a value is required");
  }

  const changes = modify(
    text,
    edit.path,
    edit.kind === "set" ? edit.value : undefined,
    { formattingOptions: formattingOptions(text) }
  );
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
function renameKey(text: string, path: JSONPath, to: string): string {
  const from = path.at(-1);
  if (typeof from !== "string") {
    throw editFailure(
      { kind: "rename", path, to },
      "a rename needs the name of a key"
    );
  }

  const errors: Array<ParseError> = [];
  const root = parseTree(text, errors, PARSE_OPTIONS);
  const parentPath = path.slice(0, -1);
  const parent =
    root === undefined
      ? undefined
      : parentPath.length === 0
        ? root
        : findNodeAtLocation(root, parentPath);
  const properties =
    parent?.type === "object" ? (parent.children ?? []) : undefined;
  if (!properties) {
    throw editFailure(
      { kind: "rename", path, to },
      `the file has no object at ${formatPath(parentPath)}`
    );
  }

  for (const property of properties) {
    if (keyName(property) !== from) {
      continue;
    }
    if (
      properties.some((other) => other !== property && keyName(other) === to)
    ) {
      throw editFailure(
        { kind: "rename", path, to },
        `${formatPath(parentPath)} already has a key named ${JSON.stringify(to)}`
      );
    }
    const keyNode = property.children?.[0];
    if (keyNode !== undefined) {
      return applyEdits(text, [
        {
          offset: keyNode.offset,
          length: keyNode.length,
          content: JSON.stringify(to)
        }
      ]);
    }
    break;
  }

  throw editFailure(
    { kind: "rename", path, to },
    `the file has no key named ${JSON.stringify(from)} there`
  );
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
