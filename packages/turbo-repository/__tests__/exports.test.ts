import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import {
  Package,
  PackageDetails,
  PackageManager,
  StaticWorkspace,
  Workspace,
  convertFinish,
  convertStart,
  describeWorkspaceProject,
  editTurboJson,
  managerSpecs,
  managersClean,
  managersConvertLock,
  managersCreate,
  managersRemove,
  packageManagerInstallDetails,
  packageManagerInstallMeta,
  projectFromRepoDescription
} from "../js/dist/index.js";

const nativeLibExports = [
  Package,
  PackageDetails,
  PackageManager,
  StaticWorkspace,
  Workspace,
  convertFinish,
  convertStart,
  describeWorkspaceProject,
  editTurboJson,
  managerSpecs,
  managersClean,
  managersConvertLock,
  managersCreate,
  managersRemove,
  packageManagerInstallDetails,
  packageManagerInstallMeta,
  projectFromRepoDescription
];

describe("exports", () => {
  for (const nativeExport of nativeLibExports) {
    it("is defined", () => {
      assert.notEqual(nativeExport, undefined);
    });
  }
});
