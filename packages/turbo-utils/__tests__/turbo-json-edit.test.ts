import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it, expect, afterAll } from "@jest/globals";
import { readTurboJson } from "../src/turbo-json";
import { editTurboJson } from "../src/turbo-json-edit";

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "turbo-json-edit-"));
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

describe("editTurboJson", () => {
  it("renames a key without moving it or touching the comments", () => {
    const config = read(`{
  // The name this key had in 1.x
  "pipeline": {
    "build": {
      "dependsOn": ["^build"]
    }
  },
  "ui": "tui"
}`);

    expect(
      editTurboJson(config, [
        { kind: "rename", path: ["pipeline"], to: "tasks" }
      ])
    ).toBe(`{
  // The name this key had in 1.x
  "tasks": {
    "build": {
      "dependsOn": ["^build"]
    }
  },
  "ui": "tui"
}`);
  });

  it("renames a key inside a task", () => {
    const config = read(`{"tasks": {"build": {"outputMode": "new-only"}}}`);

    expect(
      editTurboJson(config, [
        {
          kind: "rename",
          path: ["tasks", "build", "outputMode"],
          to: "outputLogs"
        }
      ])
    ).toBe(`{"tasks": {"build": {"outputLogs": "new-only"}}}`);
  });

  it("refuses to rename a key onto a name the object already uses", () => {
    const config = read(`{"pipeline": {}, "tasks": {}}`);

    expect(() =>
      editTurboJson(config, [
        { kind: "rename", path: ["pipeline"], to: "tasks" }
      ])
    ).toThrow(/already has a key named "tasks"/);
  });

  it("refuses to rename or delete a path that is not there", () => {
    const config = read(`{"tasks": {}}`);

    expect(() =>
      editTurboJson(config, [
        { kind: "rename", path: ["pipeline"], to: "tasks" }
      ])
    ).toThrow(/no key named "pipeline"/);
    expect(() =>
      editTurboJson(config, [{ kind: "delete", path: ["pipeline"] }])
    ).toThrow(/nothing at that path/);
  });

  it("refuses a set with no value", () => {
    const config = read(`{"cache": true}`);

    expect(() =>
      editTurboJson(config, [
        { kind: "set", path: ["cache"], value: undefined }
      ])
    ).toThrow(/a value is required/);
  });

  it("deletes a key with the comment that documents it", () => {
    const config = read(`{
  // Removed in 2.0
  "outputMode": "new-only",
  "tasks": {}
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["outputMode"] }]))
      .toBe(`{
  "tasks": {}
}`);
  });

  it("keeps the comment that documents the key after the one it deletes", () => {
    const config = read(`{
  "tasks": {},
  // Variables used by all tasks
  "globalEnv": ["CI"]
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["tasks"] }])).toBe(`{
  // Variables used by all tasks
  "globalEnv": ["CI"]
}`);
  });

  it("keeps the trailing comment on the key before the one it deletes", () => {
    const config = read(`{
  "globalEnv": ["CI"], // Variables used by all tasks
  "tasks": {}
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["tasks"] }])).toBe(`{
  "globalEnv": ["CI"] // Variables used by all tasks
}`);
  });

  it("deletes the last key with the comma before it", () => {
    const config = read(`{
  "cache": false,
  "tasks": {}
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["tasks"] }])).toBe(`{
  "cache": false
}`);
  });

  it("deletes a key with its trailing line comment", () => {
    const config = read(`{
  "tasks": {},
  "experimentalUI": true // removed UI flag
}`);

    expect(
      editTurboJson(config, [{ kind: "delete", path: ["experimentalUI"] }])
    ).toBe(`{
  "tasks": {}
}`);
  });

  it("deletes a key with its trailing line comment in a CR-only file", () => {
    const config = read(
      `{\r "experimentalUI": true, // legacy\r "tasks": {}\r}\r`
    );
    const edited = editTurboJson(config, [
      { kind: "delete", path: ["experimentalUI"] }
    ]);

    expect(edited).toBe(`{\r "tasks": {}\r}\r`);
    expect(read(edited).value).toEqual({ tasks: {} });
  });

  it("deletes a middle key with a trailing comment after its comma", () => {
    const config = read(`{
  "outputMode": "new-only", // removed output mode
  "tasks": {}
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["outputMode"] }]))
      .toBe(`{
  "tasks": {}
}`);
  });

  it("deletes a key with its trailing block comment", () => {
    const config = read(`{
  "tasks": {},
  "experimentalUI": true /* removed UI flag */
}`);

    expect(
      editTurboJson(config, [{ kind: "delete", path: ["experimentalUI"] }])
    ).toBe(`{
  "tasks": {}
}`);
  });

  it("deletes a middle key without joining the lines around it", () => {
    const config = read(`{
  "cache": false,
  "tasks": {},
  "globalEnv": ["CI"]
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["tasks"] }])).toBe(`{
  "cache": false,
  "globalEnv": ["CI"]
}`);
  });

  it("deletes an element from an array", () => {
    const config = read(`{
  "globalEnv": [
    "CI",
    "UNORDERED",
    "CI_2"
  ]
}`);

    expect(editTurboJson(config, [{ kind: "delete", path: ["globalEnv", 1] }]))
      .toBe(`{
  "globalEnv": [
    "CI",
    "CI_2"
  ]
}`);
  });

  it("keeps a block comment that runs past the line before the deleted key", () => {
    const config = read(`{ "cache": false, /* retained
setting explanation */ "tasks": {} }`);

    const edited = editTurboJson(config, [{ kind: "delete", path: ["tasks"] }]);

    expect(edited).toBe(`{ "cache": false /* retained
setting explanation */ }`);
    expect(read(edited).value).toEqual({ cache: false });
  });

  it("replaces a value in place", () => {
    const config = read(`{"cache": true}`);

    expect(
      editTurboJson(config, [{ kind: "set", path: ["cache"], value: false }])
    ).toBe(`{"cache": false}`);
  });

  it("adds a key with the indentation and line endings the file uses", () => {
    const spaced = read(`{\n    "tasks": {\n        "build": {}\n    }\n}`);
    expect(
      editTurboJson(spaced, [
        { kind: "set", path: ["tasks", "build", "outputs"], value: ["dist/**"] }
      ])
    ).toBe(`{
    "tasks": {
        "build": {
            "outputs": [
                "dist/**"
            ]
        }
    }
}`);

    const tabbed = read(`{\n\t"tasks": {}\n}`);
    expect(
      editTurboJson(tabbed, [
        { kind: "set", path: ["tasks", "build"], value: {} }
      ])
    ).toBe(`{
\t"tasks": {
\t\t"build": {}
\t}
}`);

    const windows = read(`{\r\n  "tasks": {}\r\n}`);
    expect(
      editTurboJson(windows, [
        { kind: "set", path: ["tasks", "build"], value: {} }
      ])
    ).toBe(`{\r\n  "tasks": {\r\n    "build": {}\r\n  }\r\n}`);
  });

  it("applies edits in order, each to the text the one before it produced", () => {
    const config = read(`{
  "pipeline": {
    "build": {}
  }
}`);

    expect(
      editTurboJson(config, [
        { kind: "rename", path: ["pipeline"], to: "tasks" },
        { kind: "set", path: ["tasks", "build", "outputs"], value: ["dist/**"] }
      ])
    ).toBe(`{
  "tasks": {
    "build": {
      "outputs": [
        "dist/**"
      ]
    }
  }
}`);
  });

  it("deletes every duplicate key and updates the last duplicate", () => {
    const duplicates = read(`{"a": 1, "a": 2}`);

    expect(editTurboJson(duplicates, [{ kind: "delete", path: ["a"] }])).toBe(
      "{}"
    );
    expect(
      editTurboJson(duplicates, [{ kind: "set", path: ["a"], value: 3 }])
    ).toBe(`{"a": 1, "a": 3}`);
    expect(
      editTurboJson(duplicates, [{ kind: "rename", path: ["a"], to: "b" }])
    ).toBe(`{"a": 1, "b": 2}`);
  });

  it("rejects text the CLI would reject instead of editing it", () => {
    for (const text of [
      `{'tasks': {}}`,
      `{tasks: {}}`,
      `{ "tasks": [ }`,
      `[]`,
      `null`
    ]) {
      expect(() =>
        editTurboJson({ text, value: {} }, [
          { kind: "delete", path: ["tasks"] }
        ])
      ).toThrow(/JSON document/);
    }
  });
});
