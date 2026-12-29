import assert from "node:assert/strict";
import { describe, it } from "node:test";
import type { NpmSpawn } from "./npm";
import {
  releasePackageNames,
  publishOrder,
  selectReleaseVersion
} from "./release-state";

// A registry where every release package has `everywhere`, plus whatever
// `overrides` says for individual packages. `null` means never published.
function registry(
  overrides: Record<string, Array<string> | string | null> = {},
  everywhere: Array<string> = ["1.2.2"]
): NpmSpawn {
  return (_command, args) => {
    const versions = args[1] in overrides ? overrides[args[1]] : everywhere;
    return versions === null
      ? { status: 1, stdout: "", stderr: "npm error code E404" }
      : { status: 0, stdout: JSON.stringify(versions), stderr: "" };
  };
}

const noTags = () => false;

describe("releasePackageNames", () => {
  it("lists native packages first and turbo last", () => {
    const names = releasePackageNames();

    assert.equal(names.length, 15);
    assert.equal(names[0], "@turbo/darwin-64");
    assert.equal(names.at(-1), "turbo");
  });

  it("separates native, supporting, and main publish stages", () => {
    const order = publishOrder();

    assert.equal(order.main, "turbo");
    assert.equal(order.supporting.includes("turbo"), false);
    assert.deepEqual(
      [...order.native, ...order.supporting, order.main],
      releasePackageNames()
    );
  });
});

describe("selectReleaseVersion", () => {
  it("keeps a version that npm has never seen", () => {
    assert.deepEqual(
      selectReleaseVersion("1.2.3-canary.1", {
        spawn: registry(),
        tagExists: noTags
      }),
      { version: "1.2.3-canary.1", skippedVersions: [] }
    );
  });

  it("refuses to release a package that does not exist on npm", () => {
    assert.throws(
      () =>
        selectReleaseVersion("1.2.3-canary.1", {
          spawn: registry({ "@turbo/gen": null }),
          tagExists: noTags
        }),
      /Not on npm yet: @turbo\/gen\./
    );
  });

  it("skips canary versions a stopped release left on npm", () => {
    assert.deepEqual(
      selectReleaseVersion("1.2.3-canary.1", {
        spawn: registry({
          "@turbo/darwin-64": ["1.2.2", "1.2.3-canary.1", "1.2.3-canary.2"],
          "create-turbo": ["1.2.2", "1.2.3-canary.1"]
        }),
        tagExists: noTags
      }),
      {
        version: "1.2.3-canary.3",
        skippedVersions: ["1.2.3-canary.1", "1.2.3-canary.2"]
      }
    );
  });

  it("never skips a stable version", () => {
    assert.throws(
      () =>
        selectReleaseVersion("1.2.3", {
          spawn: registry({ "@turbo/darwin-64": ["1.2.2", "1.2.3"] }),
          tagExists: noTags
        }),
      /1\.2\.3 has no release tag but is already on npm for @turbo\/darwin-64\. A stable version is never skipped/
    );
  });

  it("never skips a version that was released", () => {
    assert.throws(
      () =>
        selectReleaseVersion("1.2.3-canary.1", {
          spawn: registry({}, ["1.2.2", "1.2.3-canary.1"]),
          tagExists: (tag) => tag === "v1.2.3-canary.1"
        }),
      /Tag v1\.2\.3-canary\.1 already exists/
    );
  });

  it("fails closed when npm cannot be read", () => {
    assert.throws(
      () =>
        selectReleaseVersion("1.2.3-canary.1", {
          spawn: () => ({ status: 1, stdout: "", stderr: "npm error E500" }),
          tagExists: noTags
        }),
      /Unable to read the published versions of @turbo\/darwin-64/
    );
  });

  it("reads a package that has a single version", () => {
    assert.deepEqual(
      selectReleaseVersion("1.2.3-canary.1", {
        spawn: registry({ "turbo-ignore": "1.2.3-canary.1" }),
        tagExists: noTags
      }),
      { version: "1.2.3-canary.2", skippedVersions: ["1.2.3-canary.1"] }
    );
  });

  it("stops after skipping too many versions", () => {
    const burned = Array.from(
      { length: 4 },
      (_, index) => `1.2.3-canary.${index}`
    );

    assert.throws(
      () =>
        selectReleaseVersion("1.2.3-canary.0", {
          spawn: registry({ turbo: burned }),
          tagExists: noTags
        }),
      /Refusing to skip further/
    );
  });
});
