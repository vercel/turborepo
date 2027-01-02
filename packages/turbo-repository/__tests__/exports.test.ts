import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import * as nativeModule from "../js/dist/index.js";

const EXPECTED_EXPORTS = [
  "LockfileErrorKind",
  "Package",
  "PackageDetails",
  "PackageManager",
  "StaticWorkspace",
  "Workspace",
  "editTurboJson"
];

const EXPECTED_LOCKFILE_ERROR_KINDS = {
  NoLockfile: "NoLockfile",
  LockfileUnreadable: "LockfileUnreadable",
  ResolutionFailed: "ResolutionFailed",
  UnparseableEntry: "UnparseableEntry",
  UnsupportedNpmLockfileVersion: "UnsupportedNpmLockfileVersion",
  UnsupportedBunLockfile: "UnsupportedBunLockfile"
};

describe("exports", () => {
  it("loads the native binding with the documented JS export surface", () => {
    const exportedKeys = Object.keys(nativeModule)
      .filter((key) => key !== "default" && key !== "__esModule")
      .sort();
    assert.deepEqual(exportedKeys, EXPECTED_EXPORTS);

    assert.equal(typeof nativeModule.Package, "function");
    assert.equal(typeof nativeModule.PackageDetails, "function");
    assert.equal(typeof nativeModule.PackageManager, "function");
    assert.equal(typeof nativeModule.StaticWorkspace, "function");
    assert.equal(typeof nativeModule.StaticWorkspace.find, "function");
    assert.equal(typeof nativeModule.Workspace, "function");
    assert.equal(typeof nativeModule.Workspace.find, "function");
    assert.equal(typeof nativeModule.editTurboJson, "function");
    const lockfileErrorKinds = Object.fromEntries(
      Object.getOwnPropertyNames(nativeModule.LockfileErrorKind)
        .sort()
        .map((key) => [
          key,
          nativeModule.LockfileErrorKind[
            key as keyof typeof nativeModule.LockfileErrorKind
          ]
        ])
    );
    assert.deepEqual(lockfileErrorKinds, EXPECTED_LOCKFILE_ERROR_KINDS);
  });
});
