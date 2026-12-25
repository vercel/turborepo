import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import { editTurboJson } from "../js/dist/index.js";

describe("editTurboJson", () => {
  it("edits a commented turbo.json fixture without reformatting it", () => {
    const before = `{
  // Task graph for this repository
  "pipeline": {
    "build": {
      "dependsOn": ["^build"],
      "outputs": ["dist/**"]
    }
  },
  "ui": "tui"
}
`;
    assert.equal(
      editTurboJson(before, [
        { kind: "rename", path: ["pipeline"], to: "tasks" },
        { kind: "set", path: ["tasks", "build", "env"], valueJson: '["CI"]' },
        { kind: "delete", path: ["ui"] }
      ]),
      `{
  // Task graph for this repository
  "tasks": {
    "build": {
      "dependsOn": ["^build"],
      "outputs": [
        "dist/**"
      ],
      "env": [
        "CI"
      ]
    }
  }
}
`
    );
  });

  it("matches the shared policy for duplicate keys and array edits", () => {
    assert.equal(
      editTurboJson(`{"a": 1, "a": 2}`, [
        { kind: "set", path: ["a"], valueJson: "3" }
      ]),
      `{"a": 1, "a": 3}`
    );
    assert.equal(
      editTurboJson(`{"a": 1, "a": 2}`, [{ kind: "delete", path: ["a"] }]),
      "{}"
    );
    assert.equal(
      editTurboJson(`{\n  "globalEnv": ["A"]\n}`, [
        { kind: "set", path: ["globalEnv", 1], valueJson: '"B"' }
      ]),
      `{\n  "globalEnv": [\n    "A",\n    "B"\n  ]\n}`
    );
  });

  it("rejects invalid input and invalid edits without changing text", () => {
    const text = `{ "tasks": [ }`;

    assert.throws(
      () => editTurboJson(text, [{ kind: "delete", path: ["tasks"] }]),
      /failed to parse/
    );
    assert.throws(
      () =>
        editTurboJson(`{'tasks': {}}`, [{ kind: "delete", path: ["tasks"] }]),
      /Single-quoted/
    );
    assert.throws(
      () =>
        editTurboJson(`{"tasks": {}}`, [
          { kind: "delete", path: ["pipeline"] }
        ]),
      /cannot delete pipeline: the file has nothing at that path/
    );
    assert.throws(
      () =>
        editTurboJson(`{"pipeline": {}, "tasks": {}}`, [
          { kind: "rename", path: ["pipeline"], to: "tasks" }
        ]),
      /already has a key named "tasks"/
    );
    assert.equal(text, `{ "tasks": [ }`);
  });
  it("keeps multiline block comments and comments before commas", () => {
    assert.equal(
      editTurboJson(`{ "tasks": {} /* note\n more */ }`, [
        { kind: "set", path: ["ui"], valueJson: '"tui"' }
      ]),
      `{\n "tasks": {},\n "ui": "tui" /* note\n more */ }`
    );
    assert.equal(
      editTurboJson(`{"experimentalUI":true /* note */, "tasks":{}}`, [
        { kind: "delete", path: ["experimentalUI"] }
      ]),
      `{ "tasks":{}}`
    );
  });
  it("keeps CR-only indentation when adding a property", () => {
    assert.equal(
      editTurboJson('{\r\t"tasks": {}\r}', [
        { kind: "set", path: ["tasks", "build"], valueJson: "{}" }
      ]),
      '{\r\t"tasks": {\r\t\t"build": {}\r\t}\r}'
    );
  });
});
