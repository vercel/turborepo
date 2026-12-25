import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it, expect, afterAll } from "@jest/globals";
import { readTurboJson } from "../src/turbo-json";

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-json-"));
let written = 0;

afterAll(() => {
  fs.rmSync(scratch, { recursive: true, force: true });
});

function write(text: string): string {
  const filePath = path.join(scratch, `turbo-${written++}.json`);
  fs.writeFileSync(filePath, text);
  return filePath;
}

function read(text: string) {
  return readTurboJson<Record<string, unknown>>(write(text));
}

// Every verdict below was recorded from `turbo 2.8.17` by putting the text in a
// `turbo.json` at the root of a package and running
// `turbo run build --dry=json`: the accepted ones parsed the config, and the
// rejected ones reported a `turbo_json_parse_error`.
describe("readTurboJson accepts what the CLI accepts", () => {
  it.each([
    ["a plain object", `{"tasks":{"build":{}}}`],
    ["a line comment", `{\n  // a comment\n  "tasks": {}\n}`],
    ["a block comment", `{\n  /* a comment */\n  "tasks": {}\n}`],
    ["a comment inside a value", `{"tasks": /* a comment */ {"build": {}}}`],
    ["a comment before the root value", `// a comment\n{}`],
    ["a comment after the root value", `{"tasks":{"build":{}}} // a comment`],
    [
      "a trailing comma in an object",
      `{\n  "tasks": {\n    "build": {},\n  },\n}`
    ],
    ["a trailing comma in an array", `{\n  "globalEnv": ["A", "B",]\n}`],
    ["CRLF line endings", `{\r\n  "tasks": {"build": {}}\r\n}`],
    ["a schema URL", `{"$schema":"https://turborepo.dev/schema.json"}`],
    ["an empty object", `{}`]
  ])("%s", (_name, text) => {
    expect(read(text).text).toBe(text);
  });
});

describe("readTurboJson rejects what the CLI rejects", () => {
  it.each([
    ["single-quoted keys", `{'tasks': {}}`],
    ["unquoted keys", `{tasks: {}}`],
    ["an unquoted string", `{"tasks": build}`],
    ["a NaN", `{"cache": NaN}`],
    ["an Infinity", `{"cache": Infinity}`],
    ["a hexadecimal number", `{"cache": 0x10}`],
    ["a number with a leading plus", `{"cache": +1}`],
    ["a number with a leading dot", `{"cache": .5}`],
    ["an undefined", `{"cache": undefined}`],
    ["an array with a hole", `{"globalEnv": [1,,2]}`],
    ["a missing colon", `{"tasks" {}}`],
    ["two root values", `{} {}`],
    ["an unterminated block comment", `{\n  /* nope\n  "tasks": {}\n}`],
    ["an empty file", `   `],
    ["nothing but a line comment", `// nothing`],
    ["nothing but a block comment", `/* nothing */`]
  ])("%s", (_name, text) => {
    expect(() => read(text)).toThrow(/turbo-\d+\.json:\d+:\d+: \w+/);
  });

  it.each([
    ["an array", `[]`],
    ["null", `null`]
  ])("rejects %s as the root", (_name, text) => {
    expect(() => read(text)).toThrow(/must be a JSON object/);
  });
});

describe("readTurboJson", () => {
  it("returns the text of a config that has comments, unchanged", () => {
    const filePath = path.join(__dirname, "../../turbo-types/turbo.json");
    const config = readTurboJson(filePath);

    expect(config.text).toBe(fs.readFileSync(filePath, "utf8"));
    expect(config.text).toContain("// This task exists so the docs workspace");
    expect(config.value).toHaveProperty("tasks.build");
  });

  it("accepts a byte-order mark and keeps it out of the text", () => {
    expect(read(`\uFEFF{"tasks":{}}`).text).toBe(`{"tasks":{}}`);
  });

  it("says where the CLI would refuse the text", () => {
    expect(() => read(`{\n  'tasks': {}\n}`)).toThrow(
      /turbo-\d+\.json:2:3: InvalidSymbol/
    );
  });
});
