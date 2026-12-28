import type { Schema } from "@turbo/types";
import {
  parse,
  printParseErrorCode,
  stripComments,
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

export type TurboJsonPath = ReadonlyArray<string | number>;

export type TurboJsonEdit =
  /** Set the value at `path`, creating the path when the file does not have it. */
  | {
      readonly kind: "set";
      readonly path: TurboJsonPath;
      readonly value: unknown;
    }
  /**
   * Remove the value at `path`, with the comment lines that sit above it.
   * Comments that belong to the keys around it stay.
   */
  | { readonly kind: "delete"; readonly path: TurboJsonPath }
  /** Rename the key at `path` to `to`, leaving it where it is. */
  | {
      readonly kind: "rename";
      readonly path: TurboJsonPath;
      readonly to: string;
    };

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

function stripByteOrderMark(text: string): string {
  return text.startsWith("\uFEFF") ? text.slice(1) : text;
}
